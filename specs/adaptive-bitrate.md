# Adaptive Screen-Share Bitrate & Crispness

- **Status**: `Investigating`
- **Related Crates**: `gander-core`, `gander-tui`, `gander-video-worker`

## Problem / Challenge

A static default target bitrate does not scale across different display resolutions, refresh rates, or codecs. What looks acceptable on a standard display becomes visibly soft on high-resolution or high-DPI screens—especially on sharp UI text and status bars—while blindly raising the static bitrate wastes bandwidth and risks congestion on lower-resolution displays or relayed connections.

Key challenges:
1. **Late Resolution Discovery**: Capture dimensions and actual framerate are not known in the TUI at launch (e.g., Wayland portal selection or multi-monitor setups); they are only negotiated inside `gander-video-worker` once the capture pipeline resolves caps.
2. **Non-Linear Scaling**: Screen-sharing bitrate does not scale linearly with pixel count × framerate—mostly static desktop frames behave differently from full-motion video, and codec efficiency varies across AV1, HEVC, H.264, and software fallback.
3. **Transport & Encoder Constraints**: Hardware encoders differ in rate-control behavior (CBR vs. VBR/quality-targeted modes) and chroma handling (4:2:0 subsampling on thin colored text), and P2P vs. relayed connections have different bandwidth ceilings.

## Goals / Non-Goals

- **Goals**:
  - Automatically scale target bitrate from negotiated capture resolution, framerate, codec, and connection path when no explicit manual override is set.
  - Preserve explicit user overrides in `config.toml` and keep software fallback CPU/bandwidth bounded.
  - Identify whether encoder rate-control or chroma format also contribute to text softness.
- **Non-Goals**:
  - Replacing GStreamer or building a custom congestion-control protocol outside `iroh` QUIC.

## Open Questions

- How should target bitrate scale across resolution, framerate, and codec family (AV1 vs. HEVC vs. H.264) for desktop text?
- How should `config.toml` represent automatic vs. manual bitrate without breaking existing configs?
- Do hardware encoders on Linux (VA-API), macOS (VideoToolbox), and Windows (D3D12/NVENC/QSV/AMF) support dynamic `bitrate` updates after caps negotiation, or must the property be set before `State::Playing`?
- Should relayed connections (`ConnState::Relay`) enforce a lower bitrate ceiling than direct P2P connections?
- How much of the perceived text softness comes from bitrate vs. rate-control mode (CBR vs. VBR/CQP) vs. 4:2:0 chroma subsampling?

## Proposed Design

*TBD — to be filled in after investigation.*

## Verification

- Compare visual crispness of desktop text/status bars across resolutions and framerates on Linux, macOS, and Windows.
- Measure encoded bitrate, frame drops, and `/stats` transport metrics under both P2P and relayed connections.
- Add unit tests in `gander-core` for bitrate calculation and config parsing/override behavior.
