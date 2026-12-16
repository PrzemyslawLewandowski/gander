# gander

An ultra-lightweight, 1-on-1 peer-to-peer terminal messenger and native fullscreen screen-sharing tool written in Rust, supporting **Linux (Wayland)**, **macOS (Apple Silicon)**, and **Windows 11**.

## Features

- **Direct 1-on-1 P2P Networking**: Powered by `iroh` 1.x (QUIC) with automatic LAN mDNS discovery and N0 relay fallback—no central server or account required.
- **Offline Outbox & Local History**: Append-only `history.jsonl` log with automatic outbox queuing (`…`) and delivery acknowledgements (`✓`) when your peer reconnects.
- **HW-First Screen Sharing**: Directional codec negotiation (`AV1-HW > HEVC-HW > H264-HW > H264-SW`) via an ephemeral `gander-video-worker` process so the TUI stays lightweight when idle.
- **One-Way Takeover**: At most one active share at a time; starting a share while viewing automatically closes the viewer and switches direction.
- **Native Fullscreen Viewing**:
  - **Linux (Wayland)**: `xdg-desktop-portal` + PipeWire TX, `waylandsink` RX.
  - **macOS**: `macosscreencapturesrc` + VideoToolbox TX, Cocoa `NSWindow` + `osxvideosink` RX (`F` fullscreen, `Esc` close).
  - **Windows 11**: `d3d12screencapturesrc` / `d3d11screencapturesrc` TX, DPI-aware Win32 fullscreen window + `d3d12videosink` / `d3d11videosink` RX (`F` fullscreen, `Esc` close).
- **Clipboard & Focus-Aware Notifications**: Copy latest message or URL (`Ctrl+Y` / `/copy`) and native desktop notifications when the terminal is unfocused.

## Workspace Layout

- `crates/core` (`gander-core`): Wire protocol, `iroh` P2P transport, JSONL storage/outbox, config/key persistence, codec negotiation, and IPC framing.
- `crates/tui` (`gander-tui` → `gander`): `ratatui` + `crossterm` terminal UI, `/` command palette, clipboard/notifications, and `gander-video-worker` lifecycle manager (does **not** link GStreamer).
- `crates/video-worker` (`gander-video-worker`): Ephemeral GStreamer helper for `--probe`, `--bench`, and TX/RX screen sharing over UDS (Unix) or Named Pipes (Windows).

## Dependencies

### Common
- **Rust**: `1.91+` (edition `2024`)
- **GStreamer**: `1.28+` (`gstreamer`, `gstreamer-app`, `gstreamer-video` + `pkg-config` at build time)

### Linux (Wayland)
- GStreamer base/good/bad/VA-API plugins + Intel media driver (e.g. on Arch: `gst-plugin-va`, `intel-media-driver`, plus `gst-plugins-ugly` / `gst-libav` for software H.264 fallback)
- `pipewire` + `xdg-desktop-portal`
- Optional for clipboard & notifications: `wl-copy` (or `xclip`/`xsel`) and `notify-send`

### macOS (Apple Silicon)
- GStreamer with VideoToolbox plugins (e.g. `brew install gstreamer` + `pkg-config`)

### Windows 11 (MSVC)
- Visual Studio Build Tools (*Desktop development with C++* workload)
- Official **GStreamer MSVC (x86_64)** **Runtime** and **Development** installers (**Complete** installation) from <https://gstreamer.freedesktop.org/download/>
- `pkg-config` on `PATH`, plus environment variables:
  ```powershell
  $gstRoot = $env:GSTREAMER_1_0_ROOT_MSVC_X86_64
  $env:PATH = "$gstRoot\bin;$env:PATH"
  $env:PKG_CONFIG_PATH = "$gstRoot\lib\pkgconfig"
  ```

## Building

```bash
cargo build --release --workspace
```

This builds both `gander` and `gander-video-worker` in `target/release/` (keep both binaries together or on `PATH`).

## Quick Start

1. Print your local `EndpointId` and share it with your peer:
   ```bash
   ./target/release/gander --id
   ```
2. Pair with your peer's `EndpointId`:
   ```bash
   ./target/release/gander --add-peer <PEER_ENDPOINT_ID>
   ```
3. Launch `gander`:
   ```bash
   ./target/release/gander
   ```

### Controls & Commands
- Type `/` for the inline command palette: `/share`, `/view`, `/stop`, `/pick-screen`, `/quality <low|auto|high>`, `/fps <15|30|60|auto>`, `/id`, `/add-peer <id>`, `/copy`, `/stats`, `/help`, `/quit`
- Shortcuts: `Ctrl+S` (share/takeover/stop), `Ctrl+Y` (copy latest message/URL), `Ctrl+Q` / `Ctrl+C` (quit)
- Video viewer (macOS / Windows): `F` toggles fullscreen, `Esc` closes the viewer

### Video Probe & Benchmarks

```bash
./target/release/gander-video-worker --probe
./target/release/gander-video-worker --bench --duration 5
```

## Configuration & Data Paths

- **Linux / macOS**:
  - Config & keys: `~/.config/gander/` (`$XDG_CONFIG_HOME/gander`)
  - Chat history & logs: `~/.local/share/gander/` (`$XDG_DATA_HOME/gander`)
- **Windows 11**:
  - Config & keys: `%APPDATA%\gander\` (also honors `XDG_CONFIG_HOME`)
  - Chat history & logs: `%LOCALAPPDATA%\gander\` (also honors `XDG_DATA_HOME`)

## Documentation & Testing

- [TESTING.md](TESTING.md) — Automated tests, local two-instance testing, Windows 11 setup, and Docker network scenarios
- [PLAN.md](PLAN.md) — Implemented architecture and design decisions
- [specs/](specs/) — Active feature and investigation specs

## License

[MIT](LICENSE)
