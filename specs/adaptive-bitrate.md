# Adaptive Screen-Share Bitrate & Crispness

- **Status**: `Implemented`
- **Related Crates**: `gander-core`, `gander-tui`, `gander-video-worker`

## Problem / Challenge

A static default target bitrate (`4000 kbps`) combined with hardware encoder `CBR` defaults does not scale across different display resolutions, refresh rates, or codecs. On high-resolution/high-DPI screens (1440p, 4K), dense UI text and status bars become visibly soft, while CBR pads static desktop frames with megabits of wasted filler bytes.

## Investigation Findings

Empirical measurements on Intel VA-API (`vah265enc`/`vah264enc`) and `x264enc` using a synthetic dark-theme terminal frame with 1px colored text strokes (`NV12` 4:2:0 uncompressed ceiling = **45.76 dB luma / 29.61 dB RGB**):

1. **Both bitrate and rate-control mode (`CBR` vs. `QVBR`/`VBR`) drive text crispness**:
   - Current `HEVC CBR 4000` scored **27.5 dB** luma at 1080p, **21.6 dB** at 1440p, and **20.9 dB** at 4K while wasting **~2,025 kbps** padding static frames.
   - Switching to `QVBR` (`qpi=20`) with sub-linear resolution scaling scored **43.2 dB** (1080p @ 8 Mbps), **42.8 dB** (1440p @ 12 Mbps), and **43.1 dB** (4K @ 22 Mbps) — within ~1.3 dB of uncompressed NV12 — while dropping static desktop bandwidth to **~72–140 kbps** (14–125× lower).
   - Even at a fixed `4000 kbps` ceiling, switching `CBR` → `QVBR` boosted luma PSNR by **+9.5 to +10.1 dB** across all three resolutions.
2. **4:2:0 chroma ceiling**: Intel VA-API encoders only accept `NV12` (4:2:0), so HW 4:4:4 is unavailable; closing the luma quantization gap recovers nearly all achievable text sharpness.
3. **Late binding & live updates**: A `GST_EVENT_CAPS` downstream pad probe on `enc`'s `sink` pad runs synchronously before `GstVideoEncoder::set_format()`, setting resolution-scaled `bitrate` + `max-bitrate` before frame #1 on all backends (Linux VA-API, macOS VideoToolbox, Windows D3D12/NVENC/QSV/AMF, SW H.264). Live `PLAYING` updates (`GST_PARAM_MUTABLE_PLAYING`) work on VA-API, `x264enc`, and D3D12/NVENC encoders.

## Goals / Non-Goals

- **Goals**:
  - Automatically scale target & peak bitrate from negotiated capture resolution, framerate, codec, connection path (`DirectP2p` vs. `Relay`), and optional session quality preset.
  - Switch HW encoders from `CBR` to quality-targeted VBR (`QVBR` → `VBR` → `ABR`) and set `max-bitrate` + 2-second GOP (`fps * 2`) across Linux, macOS, and Windows.
  - Switch default HW framerate to `30 fps` (lower battery/upload cost; unthrottled 1080p30 sharpness over Relay) and provide bidirectional session commands `/quality <low|auto|high>` and `/fps <15|30|60|auto>`.
  - Expose active encode geometry, target/peak bitrate, rate-control mode, and transport path in `/stats`.
- **Non-Goals**:
  - Manual static `bitrate_kbps` knobs in `config.toml` (legacy keys are ignored cleanly for backwards compatibility).
  - Automatic congestion-reactive throttling (candidate follow-up using `frames_tx_dropped` in `gander-core`).

## Implemented Design

1. **`gander-core::bitrate`**:
   - Sub-linear scaling formula: `base * (pixels / pixels_1080p)^0.75 * (fps / ref_fps)^0.5 * codec_factor * quality_multiplier` (`HW base = 8000 kbps` @ 1080p60 HEVC; `AV1 = 0.80`, `HEVC = 1.00`, `H264 = 1.30`; `QualityPreset`: `Low = 0.5×`, `Auto = 1.0×`, `High = 1.5×`).
   - Path ceilings: HW `DirectP2p` `[1500, 30000]` kbps (`max_kbps = 1.25×` capped at ceiling), HW `Relay` `[1500, 6000]` kbps; SW H.264 `DirectP2p` `[1000, 6000]` kbps, `Relay` `[1000, 3000]` kbps.
   - `gop_size_for_fps(fps) = (fps * 2).clamp(24, 240)`.
2. **Config, Protocol & IPC**:
   - `VideoConfig` defaults to `fps = 30` and removes static `bitrate_kbps`/`sw_bitrate_kbps` (legacy TOML files deserialize cleanly without error).
   - `Capabilities::supports_share_tuning` gates `ControlMessage::ShareTuning { quality, fps }` (`TAG_SHARE_TUNING = 0x07`) so viewer `/quality` and `/fps` requests work bidirectionally without breaking older peers.
   - Worker IPC adds `SetTransportPath`, `SetQuality`, and `StreamInfo`.
3. **Worker & TUI**:
   - Shared `AdaptiveBitrateController` in `crates/video-worker/src/common.rs` attaches a `CAPS` sink-pad probe (handling Wayland `0/1` variable-framerate fallback to configured `fps`) and updates `bitrate`/`max-bitrate` live on `SetTransportPath` and `SetQuality`.
   - `VideoWorkerManager` guards worker events with a monotonic `worker_gen` so `/fps` restarts only the local TX worker seamlessly (keeping the peer's viewer window open).
   - `/stats` reports `TX encode: <W>x<H> @ <fps> fps | <quality> <target> kbps (peak <max>, <rc>, <path>)`.

## Verification

- Unit tests in `crates/core/tests/m1_unit.rs` (`compute_bitrate`, `gop_size_for_fps`, legacy `config.toml` parsing, `ShareTuning` and IPC round-trips).
- Unit tests in `crates/video-worker/src/common.rs` (`AdaptiveBitrateController` caps scaling, `0/1` variable-framerate fallback, live IPC updates).
- Unit tests in `crates/tui/src/app.rs` & `main.rs` (`/quality`, `/fps`, capability gating, stale worker generation filtering, `/stats` output).
- `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, `cargo build --release --workspace`, and `gander-video-worker --bench --duration 5`.
