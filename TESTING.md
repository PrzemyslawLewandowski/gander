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
XDG_CONFIG_HOME=/tmp/gander-a XDG_DATA_HOME=/tmp/gander-a ./target/release/gander --add-peer "$ID_B"
```
```bash
XDG_CONFIG_HOME=/tmp/gander-b XDG_DATA_HOME=/tmp/gander-b ./target/release/gander --add-peer "$ID_A"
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
- **Offline Outbox Queue**: Start only Terminal 1, send messages while Terminal 2 is closed (shows `○ Offline │ Outbox: N` and `…`), then start Terminal 2 and watch them auto-deliver (`● Connected P2P │ Outbox: 0` and `✓`).
- **Slash-Command Matcher**: Type `/` to filter (`/share`, `/stop`, `/id`, `/add-peer <id>`, `/copy`, `/stats`, `/help`, `/quit`), navigate with `Up`/`Down`, `Tab` to complete, `Enter` to run, `Esc` to dismiss.
- **Screen Sharing & One-Way Takeover**: Press `Ctrl+S` (or `/share`) on Peer A to share (Wayland portal picker saves `wayland_token` on first run), verify Peer B opens fullscreen `waylandsink`, press `Ctrl+S` on Peer B to take over, and check `/stats`.
- **Clipboard (`Ctrl+Y` / `/copy`)**: Copies the first URL in the latest message (or the full message if no URL) via `wl-copy` (Linux) or `pbcopy` (macOS).
- **Desktop Notifications**: Unfocus Terminal 1 and send a message from Terminal 2 (`notify-send` on Linux, `osascript` on macOS).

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
