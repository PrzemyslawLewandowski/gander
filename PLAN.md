# Implementation Plan: `gander` Ultra-Lightweight P2P Messenger

## Goal Description

Build `gander`, an ultra-lightweight 1-on-1 P2P terminal messenger and native fullscreen screen-sharing tool in Rust targeting **Linux (Intel + Wayland)**, **macOS (Apple Silicon)**, and **Windows 11**.

The workspace is split into three crates to keep idle memory and startup overhead minimal:
- **`crates/core` (`gander-core`)**: Wire protocol, `iroh` 1.x P2P networking (N0 relay + LAN mDNS discovery), append-only `JSONL` chat log with offline outbox queue, config/key persistence, and directional hardware+software codec negotiation.
- **`crates/tui` (`gander-tui`, binary `gander`)**: Minimalist `ratatui` + `crossterm` + `tokio` terminal UI managing the `iroh` connection, chat viewport, desktop notifications, clipboard copy, CLI setup flags (`--id`, `--add-peer`), interactive `/` command matcher, and on-demand lifecycle of `gander-video-worker` over a Unix Domain Socket (Linux/macOS) or Named Pipe (Windows). Does **not** link GStreamer.
- **`crates/video-worker` (`gander-video-worker`, binary `gander-video-worker`)**: Ephemeral GStreamer 1.28+ helper process spawned only for `--probe` (startup), `--bench` (codec benchmarking), or active TX/RX screen-sharing sessions, handling hardware-first encoding/decoding (with CPU-friendly software H.264 fallback) and native fullscreen rendering.

---

## Architecture Overview

```mermaid
flowchart LR
    subgraph Local["Local Machine"]
        TUI["gander (crates/tui)<br/>ratatui + tokio"]
        CORE["gander-core (crates/core)<br/>iroh 1.x + JSONL + Outbox + Codecs"]
        DISK[("Config & Data<br/>secret.key, config.toml, history.jsonl")]
        VW["gander-video-worker (crates/video-worker)<br/>At most 1 active (TX or RX)"]
        TUI --> CORE
        CORE --> DISK
        TUI <-->|"UDS (Unix) / Named Pipe (Windows)<br/>(Frames / ForceKeyframe / Stop)"| VW
    end

    subgraph Network["iroh 1.x QUIC (ALPN: gander/1)"]
        CONN["Single iroh::Connection<br/>(N0 Relay + Local mDNS)"]
    end

    CORE <-->|"Bi-stream #1: Handshake, Chat, Ack, Control<br/>Bi-stream #2 + Datagrams: Video frames"| CONN
    CONN <-->|"Authenticated 1-on-1 Peer"| REMOTE["Remote gander peer"]
```

---

## Agreed Design Decisions

1. **HW-First Codec Negotiation + CPU-Saving Software Fallback + Benchmarking**:
   - Priority order: `AV1-HW > HEVC-HW > H264-HW > H264-SW` (when `allow_sw_fallback = true`).
   - Software fallback caps resolution (`sw_max_height = 1080`), framerate (`sw_fps = 24`), threads (`sw_threads = 2`), and bitrate (`sw_bitrate_kbps = 2500`) using `x264enc speed-preset=ultrafast tune=zerolatency bframes=0` (or `openh264enc`) → `avdec_h264 max-threads=2` (or `openh264dec`).
   - **Startup HW warning**: If `--probe` finds missing HW encoders or decoders, `gander` displays a prominent warning in the TUI with exact platform install hints (`gst-plugin-va` + Intel VA driver on Linux; GStreamer VideoToolbox plugins on macOS; GStreamer MSVC complete runtime + GPU drivers on Windows).
   - **Benchmarking & measurement**:
     - `gander-video-worker --bench [--duration 5]` runs synthetic 1080p test loops across all available HW and SW codecs and prints FPS, avg frame latency, encoded bitrate, and CPU%.
     - Live `/stats` command in TUI displays active transport metrics (datagram vs stream frames, drop count, avg frame size, effective bitrate, FPS).
2. **Linux Wayland RX**: Pure `waylandsink fullscreen=true` (zero extra GUI deps; compositor handles window close/fullscreen toggle, plus TUI `/stop` or `Ctrl+S` stops viewing/sharing).
3. **macOS RX**: Hosts `osxvideosink` inside a minimal Cocoa `NSWindow` (`gst::macos_main` + `objc2-app-kit` + `GstVideoOverlay`) to enter fullscreen immediately and capture `F` (toggle fullscreen) and `Esc` (close viewer & send `StopShare`).
4. **Windows 11 TX & RX**: Captures via `d3d12screencapturesrc` / `d3d11screencapturesrc` with HW-first encoders (`d3d12*`, `nv*`, `qsv*`, `amf*`, `mf*`) and SW H.264 fallback; RX hosts `d3d12videosink` / `d3d11videosink` inside a native Win32 borderless fullscreen window (`windows-sys` + `GstVideoOverlay`) with `F` (toggle fullscreen) and `Esc` (close viewer & send `StopShare`). Communicates with `gander` over a local Windows Named Pipe (`\\.\pipe\gander-<pid>-<seq>`).
4. **Two Streams + Datagrams on Single `iroh::Connection`**:
   - Stream #1 (reliable `bi` stream): `Capabilities`, `ChatMsg`, `Ack`, `StartShare`, `StopShare`, `RequestKeyframe`.
   - Stream #2 (dedicated video stream) + QUIC Datagram fast-path for small frames (`<= max_datagram_size()`): avoids QUIC-level head-of-line blocking on chat while collecting live transport metrics.
5. **One-Way Screen Sharing with Automatic Takeover**:
   - At most **one** active screen share at a time (at most one `gander-video-worker` process per machine).
   - If Peer A is sharing and Peer B is watching, triggering share on Peer B closes B's RX viewer, starts B's TX worker, and sends `StartShare`; Peer A automatically stops its TX worker and spawns its RX viewer.
6. **CLI & TUI Slash Commands (with live matching)**:
   - Shell CLI: `gander --id` prints local `EndpointId` and exits; `gander --add-peer <endpoint_id>` validates & saves `peer_endpoint_id` to `~/.config/gander/config.toml` and exits cleanly.
   - Inside the TUI, typing `/` opens a compact inline command matcher directly above the input box (live prefix/substring filtering, `Up`/`Down` to select, `Tab` to complete, `Enter` to run, `Esc` to dismiss):
     - `/share` — start / stop screen sharing (takeover if currently viewing)
     - `/stop` — stop sharing or close active viewer
     - `/id` — display local `EndpointId`
     - `/add-peer <id>` — save peer `EndpointId` to `config.toml` and connect live
     - `/copy` — copy latest message (or URL in it) to clipboard
     - `/stats` — show live video transport metrics (datagram vs stream, FPS, bitrate, drops)
     - `/help` — show commands & shortcuts
     - `/quit` — exit cleanly
   - Keyboard shortcuts (`Ctrl+S`, `Ctrl+Y`, `Ctrl+Q`/`Ctrl+C`) remain active as fast aliases.

---

## Incremental Milestones

| Status | Milestone | Scope | Verification Gate |
| :--- | :--- | :--- | :--- |
| `[x]` | **M1: Core Foundation** | Workspace `Cargo.toml`, `.gitignore`, `gander-core` (`paths`, `config`, `storage` JSONL + Outbox, `codec` HW/SW negotiation + HW warning, `protocol`, `ipc`). | `cargo test -p gander-core` passes unit tests for JSONL/Outbox, deduplication, codec negotiation, and framing. |
| `[x]` | **M2: `iroh` 1.x P2P Layer** | `gander-core/src/net.rs` (`presets::N0`, `MdnsAddressLookup`, `ALPN = b"gander/1"`, 1-on-1 auth, tie-breaking, control stream + dedicated video stream/datagrams, live `TransportStats`, auto-flush Outbox). | Real local 2-endpoint `iroh` loopback integration test passes (auth rejection, handshake, offline Outbox flush + Ack, video transport stats). |
| `[x]` | **M3: Minimalist TUI + P2P Chat** | `crates/tui` (`gander` binary: `--id`, `--add-peer`, 3-row UI, `/` live-matching command palette, `Ctrl+Y` clipboard, focus-aware notifications, missing-HW warning). | Run two live `gander` instances locally to verify P2P chat, offline queueing (`…` → `✓`), `/` commands, clipboard, and notifications. |
| `[x]` | **M4: Video Worker + Benchmarking + Takeover** | `crates/video-worker` (`--probe`, `--bench`, Linux Wayland `ashpd`+VA/SW+`waylandsink`, macOS `macos_main`+VT/SW+fullscreen `osxvideosink`) + UDS bridge in `crates/tui` with one-way takeover & `/stats`. | `--probe` & `--bench` run cleanly; end-to-end screen sharing, one-way takeover, and `/stats` verified. |

---

## Crate Layout

### Workspace Root
- `Cargo.toml` — workspace root (`edition = "2024"`, `rust-version = "1.91"`).
- `.gitignore` — ignores `/target`, `*.sock`, `.DS_Store`.

### `crates/core` (`gander-core`)
- `src/paths.rs` — `~/.config/gander/...` & `~/.local/share/gander/...` (Unix) or `%APPDATA%\gander` & `%LOCALAPPDATA%\gander` (Windows), plus runtime UDS / Named Pipe path.
- `src/config.rs` — `AppConfig`, `VideoConfig` (`fps`, `bitrate_kbps`, `allow_sw_fallback`, `sw_fps`, `sw_max_height`, `sw_bitrate_kbps`, `sw_threads`, `force_codec`), `secret.key` load/generate.
- `src/codec.rs` — `Codec`, `CodecChoice`, `Capabilities`, directional `negotiate`, `missing_hw_warning`.
- `src/storage.rs` — append-only JSONL `ChatStore` + UUIDv7 + `Outbox` reconstruction + deduplication + `Ack`.
- `src/protocol.rs` — `ALPN = b"gander/1"`, `ControlMessage`, binary `VideoFrame` stream & datagram framing.
- `src/ipc.rs` — binary UDS / Named Pipe `IpcMessage` framing.
- `src/net.rs` *(M2)* — `P2pNode` over `iroh` 1.x (`presets::N0` + `MdnsAddressLookup`), 1-on-1 auth, tie-breaking, dual stream + datagrams, `TransportStats`.

### `crates/tui` (`gander-tui`, binary `gander`) *(M3)*
- `src/main.rs` — CLI (`--id`, `--add-peer <id>`) + TUI bootstrap.
- `src/app.rs` — event loop (`crossterm` + `P2pNode` + `VideoWorkerHandle`), `/` live-matching command palette, one-way takeover logic.
- `src/ui.rs` — minimalist 3-row `ratatui` layout + inline `/` matcher popup.
- `src/platform.rs` — clipboard (`wl-copy`/`pbcopy`) + focus-aware notifications (`notify-send`/`osascript`).
- `src/worker.rs` *(M4)* — `--probe` runner + single active `gander-video-worker` UDS lifecycle manager.

### `crates/video-worker` (`gander-video-worker`, binary `gander-video-worker`) *(M4)*
- `src/main.rs` — CLI (`--probe`, `--bench`, `--mode tx|rx`).
- `src/probe.rs` — GStreamer HW & SW codec probing (`gst::ElementFactory::find`).
- `src/bench.rs` — synthetic 1080p HW/SW codec benchmark table.
- `src/linux.rs` — Wayland `ashpd` portal + `restore_token`, `pipewiresrc` + VA/SW TX, `waylandsink fullscreen=true` RX.
- `src/macos.rs` — `gst::macos_main`, `macosscreencapturesrc` + VT/SW TX, fullscreen `NSWindow` + `osxvideosink` (`F`/`Esc`) RX.
- `src/windows.rs` — `d3d12screencapturesrc`/`d3d11screencapturesrc` + D3D12/NVENC/QSV/AMF/MF/SW TX, borderless fullscreen Win32 `HWND` + `d3d12videosink`/`d3d11videosink` (`F`/`Esc`) RX.
