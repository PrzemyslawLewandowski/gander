# Implementation Plan: `gander` Ultra-Lightweight P2P Messenger

## Goal Description

Build `gander`, an ultra-lightweight P2P terminal messenger and native fullscreen screen-sharing tool in Rust targeting **Linux (Wayland & X11)**, **macOS (Apple Silicon)**, and **Windows 11**.

The workspace is split into three crates to keep idle memory and startup overhead minimal:
- **`crates/core` (`gander-core`)**: `gander/3` wire protocol (`PeerHello` auth-before-video handshake + call-style screen-share signaling), concurrent multi-peer `iroh` 1.x P2P networking (N0 relay + LAN mDNS discovery + QUIC-level blocklist), per-contact append-only `JSONL` chat logs (`chats/<endpoint_id>.jsonl`) with independent offline outbox queues, multi-contact `config.toml` / key persistence, and directional asymmetric hardware+software codec negotiation.
- **`crates/tui` (`gander-tui`, binary `gander`)**: Minimalist `ratatui` + `crossterm` + `tokio` terminal UI managing the `iroh` connection, chat viewport, desktop notifications, clipboard copy, CLI setup flags (`--id`, `--add <id> [alias]`, `--contacts`), interactive `/` command matcher, and on-demand lifecycle of `gander-video-worker` over a Unix Domain Socket (Linux/macOS) or Named Pipe (Windows). Does **not** link GStreamer.
- **`crates/video-worker` (`gander-video-worker`, binary `gander-video-worker`)**: Ephemeral GStreamer 1.28+ helper process spawned only for `--probe` (startup), `--bench` (codec benchmarking), or active TX/RX screen-sharing sessions, handling hardware-first encoding/decoding (with CPU-friendly software H.264 fallback) and native fullscreen rendering.

---

## Architecture Overview

```mermaid
flowchart LR
    subgraph Local["Local Machine"]
        TUI["gander (crates/tui)<br/>ratatui + tokio"]
        CORE["gander-core (crates/core)<br/>iroh 1.x + JSONL + Outbox + Codecs"]
        DISK[("Config & Data<br/>secret.key, config.toml, chats/<id>.jsonl")]
        VW["gander-video-worker (crates/video-worker)<br/>At most 1 active (TX or RX)"]
        TUI --> CORE
        CORE --> DISK
        TUI <-->|"UDS (Unix) / Named Pipe (Windows)<br/>(Frames / ForceKeyframe / Stop)"| VW
    end

    subgraph Network["iroh 1.x QUIC (ALPN: gander/3)"]
        CONN["Single iroh::Endpoint<br/>(Concurrent Peer Sessions + N0 Relay + LAN mDNS)"]
    end

    CORE <-->|"Bi-stream #1: PeerHello, Chat, Ack, Share Offer/Accept/Decline/Control<br/>Bi-stream #2 (post-auth) + Datagrams: Video frames"| CONN
    CONN <-->|"Authenticated P2P Contacts"| REMOTE["Remote gander peers"]
```

---

## Agreed Design Decisions

1. **Asymmetric HW/SW Codec Negotiation (`CodecChoice { codec, tx_hw, rx_hw }`) + Adaptive Bitrate (`QVBR`/`VBR`) + Runtime Fallback + Benchmarking**:
   - Priority order: HW-to-HW (`AV1 > HEVC > H264`), then asymmetric `H264` (`H264-HW->SW` and `H264-SW->HW`), then symmetric `H264-SW` (when `allow_sw_fallback = true`); asymmetric `AV1`/`HEVC` is never auto-selected.
   - **Adaptive bitrate & rate control**: Default HW framerate is `30 fps` (with 2-second GOP scaling `fps * 2`). Target & peak bitrates scale automatically from negotiated capture resolution (`pixels^0.75`), framerate (`fps^0.5`), codec efficiency (`AV1: 0.80×`, `HEVC: 1.00×`, `H264: 1.30×`), transport path (`DirectP2p` up to `30 Mbps` vs. `Relay` capped at `6 Mbps`, updated live over IPC on path changes), and optional session quality multiplier (`/quality low|auto|high`). Hardware encoders prefer quality-targeted VBR (`QVBR` → `VBR` → `ABR`) with `max-bitrate` configured so static screens drop to ~70–140 kbps while text stays crisp. NVENC uses low-latency tuning (`tune=low-latency`, `preset=p3`, `multi-pass=disabled`, `repeat-sequence-header=true`) with PLAYING-mutable VBV burst clamping (`vbv-buffer-size = (target_kbps / 6).max(500)` kbits, ~167ms) so scene cuts/IDRs do not overshoot target bitrate or spike Wi-Fi queues.
   - **SW encode/decode & GPU-side 1080p downscale**: Whenever `rx_hw == false` (or SW TX), the sender inserts a GPU-side aspect-preserving 1080p downscale (`pixel-aspect-ratio=1/1`) via `d3d11convert` / `d3d12convert` / `vapostproc` (`video/x-raw(ANY)`) / `cudaconvertscale` / `videoscale`. Software TX caps resolution (`sw_max_height = 1080`), framerate (`sw_fps = 24`), threads (`sw_threads = 2`), and adaptive bitrate (`1000–6000 kbps` P2P / `1000–3000 kbps` Relay) using `x264enc speed-preset=ultrafast tune=zerolatency bframes=0` (or `openh264enc`). Software RX decode uses `VideoConfig::sw_decode_threads` (default `0` = auto: half logical cores, floor 4 capped by core count and 8) with `avdec_h264 max-threads=...` (preferred over `openh264dec`).
   - **Runtime codec step-down fallback**: If a probed HW element fails at worker startup, TX HW encoder failure steps down locally and sends a new `StartShare`, while RX HW decoder failure sends `ControlMessage::RxCodecFailed` (tag `0x0B`) so the sender steps down and sends a new `StartShare` (with user-cancel filtering and stale `StartShare` protection).
   - **Startup HW warning**: If `--probe` finds missing HW encoders or decoders, `gander` displays a prominent warning in the TUI with exact platform install hints (`gst-plugin-va` + Intel VA driver on Linux; GStreamer VideoToolbox plugins on macOS; GStreamer MSVC complete runtime + GPU drivers on Windows).
   - **Benchmarking & measurement**:
     - `gander-video-worker --bench [--duration 5]` runs synthetic 1080p test loops across all available HW and SW codecs using production adaptive bitrate + rate-control settings and prints FPS, encoded bitrate, and CPU%.
     - Live 1-second rolling TX/RX transport + QUIC path telemetry (`rtt`, `cwnd`, `loss/sent`, `cong`, `tx_dropped`, `qmax`, `write_max`, `seq_gap`, `pts_gap_max`, `arr_gap_max`, `ipc_drop`) logs to `gander.log`, and per-stage GStreamer pipeline pad probes (`cap/enc_in/enc_out/sink/ipc_drop/enc_ms` with constant PTS-shift learning for NVENC, `in/dec_in/dec_out/push_err/dec_ms`) log to `video-worker.log`, forwarded over IPC `WorkerStats`.
     - Live `/stats` command in TUI displays active transport metrics (datagram vs stream frames, drop count, avg frame size, effective bitrate, FPS), active TX encode details (`<W>x<H> @ <fps> fps | <quality> <target> kbps (peak <max>, <rc>, <path>)`), and worker pipeline stage stats (`WorkerStats`).
2. **Linux Wayland & X11 TX & RX**: Probing and pipelines support both Intel VA-API (`va*`) and NVIDIA (`nvautogpu*enc`/`nv*enc`/`nv*dec`). Session selection prefers Wayland when `WAYLAND_DISPLAY` is set (never falling back to XWayland capture) and selects X11 only when `WAYLAND_DISPLAY` is unset and `DISPLAY` is set. Wayland RX uses `waylandsink sync=false` (zero extra GUI deps; compositor handles window close/fullscreen toggle). X11 TX captures via `ximagesrc use-damage=false show-pointer=true` with optional `--x11-capture <auto|full|x,y,w,h>` (monitor discovery via `gander-video-worker --list-monitors` running `xrandr --listmonitors`, defaulting to the primary monitor when 2+ are present or full root desktop otherwise), and X11 RX prefers `xvimagesink` → `ximagesink` (automatically falling back on the same IPC socket if `xvimagesink` reports no Xv port available, with `vapostproc ! videoconvert` for VA-API decoders and `videoconvert` otherwise). TUI `/stop` or `Ctrl+S` stops viewing/sharing.
3. **macOS TX & RX**: TX includes a bounded pre-encoder leaky `queue` (`max-size-buffers=2 leaky=downstream`) and 1-second `PipelineTelemetry` probes. RX hosts `osxvideosink` inside a minimal Cocoa `NSWindow` (`gst::macos_main` + `objc2-app-kit` + `GstVideoOverlay`) to enter fullscreen immediately and capture `F` (toggle fullscreen) and `Esc` (close viewer & send `StopShare`).
4. **Windows 11 TX & RX**: Encoder-aware zero-copy TX capture selection pairs `d3d11screencapturesrc ! d3d11convert (NV12)` with `nvd3d11*` (including `nvd3d11av1enc`) as well as QSV/AMF (`qsv*`/`amf*`), and `d3d12screencapturesrc ! d3d12convert` with `d3d12*`, falling back to `mf*` and SW H.264, with a bounded pre-encoder leaky `queue` (`max-size-buffers=2 leaky=downstream`) on Windows, Linux, and macOS TX to decouple capture from encoding. RX hosts `d3d12videosink` / `d3d11videosink` inside a native Win32 borderless fullscreen window (`windows-sys` + `GstVideoOverlay`) with `F` (toggle fullscreen) and `Esc` (close viewer & send `StopShare`). Communicates with `gander` over a local Windows Named Pipe (`\\.\pipe\gander-<pid>-<seq>`).
5. **Two Streams + Datagrams per Peer (`ALPN = b"gander/3"`)**:
   - Stream #1 (reliable `bi` stream, opened first): `PeerHello` (`caps`, optional `display_name`, optional `invite_token`), `ChatMsg`, `Ack`, `OfferShare`, `AcceptShare`, `DeclineShare`, `StartShare`, `StopShare`, `RequestKeyframe`, `ShareTuning`, `RxCodecFailed` (tag `0x0B`).
   - Stream #2 (dedicated video stream, opened/accepted only **after** peer authorization) + QUIC Datagram fast-path for small frames: avoids QUIC-level head-of-line blocking on chat while isolating per-peer `TransportStats`.
   - GOP-clean TX drop recovery (`tx_awaiting_keyframe` drops trailing P-frames after a queue drop until the next IDR) + 500ms-debounced keyframe requests on TX drop, RX `seq_gap > 0`, or RX IPC drop.
   - Blocked peers are dropped immediately at the QUIC accept layer (`BlockedAttempt`); unknown non-blocked peers undergo a rate-limited bounded `PeerHello` peek without leaking local `PeerHello` or opening `STREAM_VIDEO`.
6. **Call-Style Screen Sharing with Multi-Contact Isolation**:
   - At most **one** active screen share at a time (at most one `gander-video-worker` process per machine, strictly bound to `active_video_peer`).
   - Screen sharing requires explicit recipient consent (`OfferShare` → `AcceptShare`/`DeclineShare` → `StartShare`) with a 60-second ring timeout — no video capture or fullscreen viewer starts until accepted.
   - Incoming share offers show `[CALL: <alias>]` in the status bar, fire unfocused desktop notifications, and pop an `agy`-style bottom call prompt (`[Accept & View]` / `[Decline]`) when focused with an empty input box without interrupting typing or hijacking background chats.
   - Once accepted, closing the viewer window keeps the share alive so `/view` reopens it immediately without re-ringing; `/stop` ends the share cleanly.
7. **CLI & TUI Slash Commands (with live matching & bottom modals)**:
   - Shell CLI: `gander --id` prints local `EndpointId`; `gander --add <endpoint_id> [alias]` adds a contact; `gander --contacts` lists saved contacts; `gander --invite [alias] [email]` mints a single-use `gander://invite/...` URI; `gander --join <uri>` joins an invite; `gander --register-handler` / `--unregister-handler` manages the OS `gander://` URL scheme handler; `gander <gander://invite/...>` forwards clicked links to the running TUI (or queues for next launch) for interactive confirmation.
   - Inside the TUI, typing `/` opens a compact inline command matcher directly above the input box (live prefix/substring filtering, `Up`/`Down` to select, `Tab` to complete, `Enter` to run, `Esc` to dismiss):
     - `/to [name|-]` — open `agy`-style bottom fuzzy contact modal (urgency-sorted: calls → requests → active shares → unreads → previous → online → offline), jump directly on exact/unambiguous match, or bounce back to previous contact with `/to -`
     - `/unread` — jump straight to next contact with an incoming share offer or unread messages
     - `/share` — offer screen share to active contact, or cancel/stop active share
     - `/view [alias]` — accept an incoming screen-share offer or reopen peer's active screen viewer
     - `/decline [alias]` — decline an incoming screen-share offer
     - `/stop` — cancel outgoing share ring, stop sharing, or end peer's screen share
     - `/pick-screen` — clear saved Wayland screen selection and re-prompt picker (or reopen the X11 monitor picker when 2+ monitors are detected)
     - `/quality [low|auto|high]` — adjust share bitrate quality multiplier (`0.5×` / `1.0×` / `1.5×`, bidirectional; opens interactive option picker with live bitrate estimates when omitted)
     - `/fps [15|30|60|auto]` — adjust share framerate for the session (bidirectional; seamless TX worker restart; opens option picker when omitted)
     - `/theme [auto|nordic-dark|nordic-light|ansi|high-contrast]` — switch color theme persisted under `[tui]` in `config.toml` (opens live-preview picker when omitted; `Esc` reverts)
     - `/settings` — open interactive `[video]` & `[tui]` settings toggle/cycle modal (persists automatically to `config.toml`, including live status-bar bitrate toggle)
     - `/id` — display and copy local `EndpointId`
     - `/add [id] [alias]` — add a contact by `EndpointId` and connect live (opens inline validation form when omitted)
     - `/invite [alias] [email]` / `/invite list` / `/invite revoke <id>` — mint single-use 7-day `gander://invite/...` tokens (BLAKE3 hashed on disk, 1-step auto-accept on sender, copies snippet to clipboard, opens `mailto:` draft if email provided; opens inline form when omitted)
     - `/join <gander://invite/...>` — join a peer via a single-use invite URI
     - `/register-handler` / `/unregister-handler` — register/remove the user-scoped OS `gander://` URI handler (clicked email links always prompt for confirmation in the TUI before adding)
     - `/name [your_name|clear]` — view, set, or clear your self-advertised display name
     - `/rename [old] [new]` — rename active contact (or specify old & new alias; opens inline form when omitted; local alias always wins over peer-advertised names)
     - `/accept [alias]` / `/reject` — accept or session-mute pending contact requests (bounded inbox of 20 surfaced at top of `/to` with interactive action modal)
     - `/block [contact|id]` / `/unblock [id]` / `/blocked` — manage persistent QUIC-level blocklist
     - `/remove [contact]` — remove a contact with an interactive bottom confirmation modal (`Keep history` / `Delete history` / `Cancel`)
     - `/copy` — copy latest message (or URL in it) to clipboard
     - `/stats` — show live video transport & TX encode metrics (datagram vs stream, FPS, bitrate, drops, caps)
     - `/help` — show commands & shortcuts
     - `/quit` — exit cleanly
   - Existing keyboard shortcuts (`Ctrl+S`, `Ctrl+Y`, `Ctrl+U`, `Ctrl+Q`/`Ctrl+C`) remain active without adding extra keybinding clutter.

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
- `src/bitrate.rs` — `TransportPath`, `QualityPreset`, `BitrateInput`, `BitratePlan`, `compute_bitrate`, `gop_size_for_fps`.
- `src/paths.rs` — `~/.config/gander/...` & `~/.local/share/gander/chats/<endpoint_id>.jsonl` (Unix) or `%APPDATA%\gander` & `%LOCALAPPDATA%\gander\chats\<endpoint_id>.jsonl` (Windows), plus runtime UDS / Named Pipe path.
- `src/config.rs` — Multi-contact `AppConfig` (`display_name`, `active_contact`, `blocked_peers`, `[[contacts]]`, drops & recreates fresh default template if missing/incompatible), `VideoConfig`, `TuiConfig` (`ThemeName`, `show_live_bitrate`), `secret.key` load/generate.
- `src/codec.rs` — `Codec`, `CodecChoice`, `Capabilities`, directional `negotiate`, `missing_hw_warning`.
- `src/storage.rs` — per-contact append-only JSONL `ChatStore::open_for_peer` + `delete_peer_history` + UUIDv7 + `Outbox` reconstruction + deduplication + `Ack`.
- `src/protocol.rs` — `ALPN = b"gander/2"`, `PeerHello`, `ControlMessage` (including `OfferShare`/`AcceptShare`/`DeclineShare`), bounded unauthenticated hello reader, binary `VideoFrame` stream & datagram framing.
- `src/invite.rs` — single-use expiring `gander://invite/...` URI codec, BLAKE3-hashed `InviteStore` (`invites.toml`, `0o600`), `SharedInviteStore` (`InviteVerifier`), and `pending_uri_invites.json` queue.
- `src/control_ipc.rs` — single-instance local control socket (`control.sock` `0o600` / profile-scoped Windows Named Pipe) forwarding OS `gander://` clicks to a running TUI.
- `src/ipc.rs` — binary UDS / Named Pipe `IpcMessage` framing (including `WorkerStats`, `StreamInfo`, `SetTransportPath`, `SetQuality`).
- `src/net.rs` — Multi-peer `P2pNode` over a single `iroh` 1.x `Endpoint` (`presets::N0` + `MdnsAddressLookup`), per-peer concurrent dialers/sessions/tie-breaking/stats, GOP-clean `tx_awaiting_keyframe` drop recovery & 500ms-debounced keyframe requests, 1-second rolling QUIC/transport telemetry in `gander.log`, QUIC-level blocklist drop, bounded unknown-peer `PeerHello` peek, `InviteVerifier` 1-step invite redemption.

### `crates/tui` (`gander-tui`, binary `gander`)
- `src/main.rs` — CLI (`--id`, `--add`, `--contacts`, `--invite`, `--join`, `--register-handler`, `--unregister-handler`, positional `gander://invite/...` handoff, `--headless`) + TUI bootstrap.
- `src/app/` (`mod.rs`, `commands.rs`, `modals.rs`, `media.rs`, `events.rs`, `tests.rs`) — event loop (`crossterm` + `P2pNode` + `VideoWorkerManager` + `ControlIpcServer`), per-contact `ContactViewState` & drafts, `/to` & `/unread` switching, contact lifecycle, call-style screen-share state machine & `active_video_peer` isolation, `WorkerStats` / `/stats` reporting, invite commands & confirmation gate.
- `src/ds/` — TUI controls design system: semantic `Theme` presets (`NordicDark`, `NordicLight`, `Ansi` fallback, `HighContrast`), `TextInputState` (UTF-8 + word editing + horizontal scroll), responsive bottom-anchored rounded-card `ModalFrame` with symbol keycap hints, tinted `Badge` pills (with ANSI bracket fallback), `SelectableListState`, `OptionPickerState`, `ConfirmDialogState`, `ToggleListState`, and inline `FormModalState`.
- `src/modal.rs` — domain modal wrappers (`ContactPickerState` with fuzzy subsequence scoring & urgency sort, `ConfirmModalState`, `DomainOptionPicker`, `DomainFormModal`, `ActiveModal`).
- `src/ui.rs` — theme-driven 4-row `ratatui` layout with tinted pill badges (plus optional live 1s bitrate), `● alias › ` prompt, padded alias columns, rounded-card `/` matcher, and bottom-anchored modal controls.
- `src/platform.rs` — clipboard (`wl-copy`/`pbcopy`/Win32), titled focus-aware notifications (`gander · <alias>`), RFC 6068 `mailto:` launcher, and Linux/macOS/Windows `gander://` URI handler registration.
- `src/worker.rs` — `--probe` runner + single active `gander-video-worker` UDS/Named Pipe lifecycle manager.

### `crates/video-worker` (`gander-video-worker`, binary `gander-video-worker`) *(M4)*
- `src/main.rs` — CLI (`--probe`, `--bench`, `--mode tx|rx`).
- `src/probe.rs` — GStreamer HW & SW codec probing (`gst::ElementFactory::find`, including `nvd3d11av1enc`).
- `src/bench.rs` — synthetic 1080p HW/SW codec benchmark table.
- `src/common.rs` — shared `AdaptiveBitrateController` (VBV burst clamping + NVENC low-latency tuning), 1-second GStreamer pad-probe telemetry (`video-worker.log` + `WorkerStats` IPC), and PTS-shift learning.
- `src/linux.rs` — Wayland `ashpd` portal + `restore_token`, `pipewiresrc` + bounded leaky `queue` + VA/SW TX, `waylandsink fullscreen=true` RX.
- `src/macos.rs` — `gst::macos_main`, `macosscreencapturesrc` + VT/SW TX, fullscreen `NSWindow` + `osxvideosink` (`F`/`Esc`) RX.
- `src/windows.rs` — encoder-aware zero-copy `d3d11screencapturesrc`/`d3d12screencapturesrc` + bounded leaky `queue` + D3D11/D3D12/NVENC/QSV/AMF/MF/SW TX, borderless fullscreen Win32 `HWND` + `d3d12videosink`/`d3d11videosink` (`F`/`Esc`) RX.
