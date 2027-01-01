# Testing `gander`

## 1. Automated Tests & Lints

Run the full workspace checks:

```bash
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Run tests for a single crate:

```bash
cargo test -p gander-core
cargo test -p gander-tui
```

---

## 2. Two-Instance Local P2P Chat & Screen Sharing (Same Machine)

Use isolated `XDG_CONFIG_HOME` and `XDG_DATA_HOME` directories so local test runs never touch `~/.config/gander` or `~/.local/share/gander`.

### Build once (builds both `gander` and `gander-video-worker`)

```bash
cargo build --release --workspace
```

### Generate IDs & pair both local test profiles (one command per line)

```bash
ID_A=$(XDG_CONFIG_HOME=/tmp/gander-a XDG_DATA_HOME=/tmp/gander-a ./target/release/gander --id)
```
```bash
ID_B=$(XDG_CONFIG_HOME=/tmp/gander-b XDG_DATA_HOME=/tmp/gander-b ./target/release/gander --id)
```
```bash
XDG_CONFIG_HOME=/tmp/gander-a XDG_DATA_HOME=/tmp/gander-a ./target/release/gander --add "$ID_B" bob
```
```bash
XDG_CONFIG_HOME=/tmp/gander-b XDG_DATA_HOME=/tmp/gander-b ./target/release/gander --add "$ID_A" alice
```

### Launch in two separate terminals

Terminal 1 (Peer A):
```bash
XDG_CONFIG_HOME=/tmp/gander-a XDG_DATA_HOME=/tmp/gander-a ./target/release/gander
```

Terminal 2 (Peer B):
```bash
XDG_CONFIG_HOME=/tmp/gander-b XDG_DATA_HOME=/tmp/gander-b ./target/release/gander
```

### What to verify
- **Offline Outbox Queue**: Start only Terminal 1, send messages while Terminal 2 is closed (shows `○ bob (Offline) │ Outbox: N` and `…`), then start Terminal 2 and watch them auto-deliver (`● bob (P2P) │ Outbox: 0` and `✓`).
- **Multi-Contact Switching (`/to`, `/to -`, `/unread`)**: Add a third profile (`/tmp/gander-c`) to Terminal 1 (`gander --add "$ID_C" carol` or `/add <id> carol`), message from both Terminal 2 and Terminal 3, verify `[+N: alias]` top-bar badge + transient toast, test `/to` fuzzy modal, `/to <query>`, `/to -`, and `/unread`.
- **Slash-Command Matcher**: Type `/` to filter (`/to`, `/unread`, `/add`, `/invite`, `/join`, `/register-handler`, `/unregister-handler`, `/name`, `/rename`, `/accept`, `/reject`, `/block`, `/unblock`, `/blocked`, `/remove`, `/share`, `/view`, `/decline`, `/stop`, `/id`, `/copy`, `/stats`, `/help`, `/quit`), navigate with `Up`/`Down`, `Tab` to complete, `Enter` to run, `Esc` to dismiss.
- **Contact Lifecycle (`/name`, `/rename`, Requests, Blocklist, `/remove`)**: Set your nickname with `/name Alice`, rename a contact with `/rename`, connect an unknown profile to verify `[? 1 req]` + `?` row in `/to` with Accept/Reject/Block modal, verify `/block` & `/unblock` persistence, and verify `/remove` prompts to keep vs. delete `chats/<id>.jsonl`.
- **Single-Use P2P Invites & `gander://` URI Confirmation**: Run `/invite bob bob@example.com` (copies invite snippet to clipboard + opens `mailto:` draft), verify `/invite list` & `/invite revoke`, run `gander --register-handler`, click or invoke `gander "<gander://invite/...>"` on another profile to verify the bottom confirmation modal appears without auto-adding, confirm, and watch both profiles pair in one step.
- **Call-Style Screen Sharing**: Press `Ctrl+S` (or `/share`) on Peer A to ring Peer B (`[RINGING bob]`), verify Peer B sees `[CALL: alice]` + bottom `[Accept & View]`/`[Decline]` prompt (without hijacking fullscreen or background chats), accept or decline, test closing viewer + `/view` reopen without re-ringing, and check `/stats`.
- **Clipboard (`Ctrl+Y` / `/copy`)**: Copies the first URL in the latest message (or the full message if no URL) via `wl-copy` (Linux), `pbcopy` (macOS), or the Win32 clipboard API (Windows).
- **Desktop Notifications**: Unfocus Terminal 1 and send a message or share offer from Terminal 2 (`gander · bob` via `notify-send` on Linux, `osascript` on macOS, Windows Toast notifications on Windows 11).

### Clean up local test profiles

```bash
rm -rf /tmp/gander-a /tmp/gander-b
```

---

## 3. Docker Compose Network Integration Tests

Runs 6 multi-container network scenarios against `gander --headless` and a local `iroh-relay` container:
1. Air-gapped LAN (no internet, mDNS only)
2. Strict firewall / forced local relay
3. Live `Relay` → `Connected P2P` upgrade mid-session
4. Congested cellular link (`tc netem` 15% loss, 180ms ± 40ms jitter, 1 Mbps)
5. Mid-session blackout + process restart `Outbox` recovery
6. Rogue peer spoof / unauthorized rejection

```bash
./tests/docker/run_scenarios.sh
```

---

## 4. Video Probe & Codec Benchmarks

```bash
# Inspect detected hardware & software GStreamer codecs
./target/release/gander-video-worker --probe

# Benchmark all available HW and SW codecs (synthetic 1080p loop)
./target/release/gander-video-worker --bench --duration 5
```

### Installing Missing Codecs on Arch Linux
- **Hardware (Intel VA-API)**: `sudo pacman -S gst-plugin-va intel-media-driver`
- **Software H.264 Fallback**: `sudo pacman -S gst-plugins-ugly gst-libav`

---

## 5. Building & Testing on Windows 11 (MSVC + GStreamer MSVC)

### Prerequisites
1. **Rust (MSVC toolchain)**: Install via `winget install Rustlang.Rustup` (requires Visual Studio Build Tools with the *Desktop development with C++* workload) and ensure Rust `1.91+` (`rustup update stable`).
2. **GStreamer MSVC (x86_64)**: Download and install **both** the **Runtime** and **Development** installers (choose **Complete** installation) from <https://gstreamer.freedesktop.org/download/>.
3. **Environment variables** (in PowerShell, or configured persistently in System Environment Variables):
   ```powershell
   $gstRoot = $env:GSTREAMER_1_0_ROOT_MSVC_X86_64
   $env:PATH = "$gstRoot\bin;$env:PATH"
   $env:PKG_CONFIG_PATH = "$gstRoot\lib\pkgconfig"
   ```
   (If `pkg-config` is not on `PATH`, install `pkg-config` via MSYS2/Chocolatey/Scoop or add `C:\msys64\ucrt64\bin` to `PATH`.)

### Build, Lint, and Test
```powershell
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release --workspace
```

### Video Probe & Benchmarks (Windows 11)
```powershell
.\target\release\gander-video-worker.exe --probe
.\target\release\gander-video-worker.exe --bench --duration 5
```

### Two-Instance Local P2P Chat & Screen Sharing (PowerShell)
`gander` defaults to `%APPDATA%\gander` (config) and `%LOCALAPPDATA%\gander` (data) on Windows, while still honoring `XDG_CONFIG_HOME` and `XDG_DATA_HOME` for isolated test profiles:
```powershell
$env:XDG_CONFIG_HOME = "$env:TEMP\gander-a"; $env:XDG_DATA_HOME = "$env:TEMP\gander-a"
$ID_A = (.\target\release\gander.exe --id).Trim()

$env:XDG_CONFIG_HOME = "$env:TEMP\gander-b"; $env:XDG_DATA_HOME = "$env:TEMP\gander-b"
$ID_B = (.\target\release\gander.exe --id).Trim()

$env:XDG_CONFIG_HOME = "$env:TEMP\gander-a"; $env:XDG_DATA_HOME = "$env:TEMP\gander-a"
.\target\release\gander.exe --add $ID_B bob

$env:XDG_CONFIG_HOME = "$env:TEMP\gander-b"; $env:XDG_DATA_HOME = "$env:TEMP\gander-b"
.\target\release\gander.exe --add $ID_A alice
```
Then launch each profile in its own Windows Terminal window and verify chat, offline outbox, clipboard (`Ctrl+Y`), Windows Toast notifications, screen sharing (`Ctrl+S`), and fullscreen toggle (`F`) / close (`Esc`) in the Win32 viewer.

---

## 5. Live X11 `Xvfb` Video Round-Trip (Docker)

Runs a real `gander-video-worker` TX → Unix-socket IPC → RX session against a headless `Xvfb :99` display (`1280x720x24`, `WAYLAND_DISPLAY` unset) inside a self-contained Debian Bookworm container (no host `xvfb` install required):

```bash
./tests/docker/run_xvfb.sh
```

Covers `--list-monitors` on `Xvfb`, cropped `0,0,640,480` capture, full `1280x720` capture, automatic `xvimagesink` → `ximagesink` fallback when no Xv port is available, `StreamInfo` / `WorkerStats` verification, and ICCCM `WM_DELETE_WINDOW` → `IpcMessage::ViewerClosed`.

---

## 6. Pre-SSE2 32-bit Linux (`i586` + `crypto-openssl` + QEMU)

Default builds use `crypto-ring` (`iroh/tls-ring-ml-kem`), which requires SSE2 on x86. An opt-in `crypto-openssl` feature replaces `ring` with `rustls-openssl` (`0.4`, wrapped in `crates/core/src/openssl_crypto.rs` to add multipath QUIC `*_for_path` packet-key support missing in `0.4.2` and prefer `ChaCha20-Poly1305` for 1-RTT traffic while keeping `TLS13_AES_128_GCM_SHA256` for QUIC Initial packets).

Host verification (no `ring` in dependency tree):

```bash
cargo tree -p gander-tui --no-default-features --features crypto-openssl -i ring
cargo test -p gander-core --no-default-features --features crypto-openssl
cargo clippy -p gander-core -p gander-tui --no-default-features --features crypto-openssl --all-targets -- -D warnings
```

Self-contained Docker + `qemu-i386-static` integration suite (`peer-a` cross-compiled for `i586-unknown-linux-gnu` with `crypto-openssl` inside `i386/debian:bookworm-slim` under QEMU; `peer-b`, `rogue-peer`, and `relay` remain `x86_64` `crypto-ring` to test mixed-provider interop):

```bash
# Default CPU profile: athlon,-sse,-sse2
./tests/docker/run_i586_scenarios.sh

# Run both verified strict pre-SSE1/pre-SSE2 profiles
QEMU_CPU=both ./tests/docker/run_i586_scenarios.sh
```

- Uses `docker compose -f tests/docker/compose.yml -f tests/docker/compose.i586.yml` when the Compose plugin is installed, and automatically falls back to plain `docker build`/`network`/`run` otherwise.
- Runs negative `SIGILL` canary binaries (`canary-sse2` and `canary-sse1`) under the exact same `qemu-i386-static -cpu` invocation before running the 6 network scenarios in `tests/docker/driver.py`.
- Note: on Debian Bookworm's QEMU 7.2, `-cpu pentium3` / `-cpu athlon` let `xorpd` execute unless `-sse` is explicitly disabled; `athlon,-sse,-sse2` and `pentium2` both trap SSE1 and SSE2 with `SIGILL` (exit code `132`).
- Headless only: `i586.Dockerfile` uses a placeholder `gander-video-worker` and does not measure real Athlon CPU performance or XVideo (`xvimagesink`).

For `gander-video-worker` (`i586` + `crypto-openssl` + live `Xvfb` TX/RX round-trip under `qemu-i386-static`, including `SIGILL (132)` canaries run with `--init` so QEMU is not PID 1):

```bash
./tests/docker/run_i586_xvfb.sh
```

- Verifies `ximagesrc`, `x264enc`, `h264parse`, `avdec_h264`, `ximagesink`, and ICCCM `WM_DELETE_WINDOW` → `ViewerClosed` under `-cpu athlon,-sse,-sse2` with `GST_REGISTRY_FORK=no`.
- Debian 12 ships `gstreamer1.0-x 1.22.0`, which has an upstream uninitialized `XISelectEvents` mask bug (fixed in `1.22.12` / `1.24.3`); `crates/video-worker/src/linux.rs` installs a narrow `XSetErrorHandler` guard for affected versions (lazy `dlopen("libX11.so.6")`) so `ximagesink` does not abort while preserving `WM_DELETE_WINDOW` and `Expose`.
- Does not measure real Athlon CPU performance or test XVideo (`xvimagesink`).
