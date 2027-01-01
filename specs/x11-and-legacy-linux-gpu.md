# X11 Screen Sharing & Legacy 32-bit Linux GPU Support (GeForce4 MX 440 / VPE 1)

- **Status**: `In Progress` (Phase 1 X11 TX/RX + monitor picker implemented; Phase 2 32-bit/MPEG-2 and Phase 3 `nouveau` VPE 1 remain)
- **Related Crates**: `gander-core`, `gander-tui`, `gander-video-worker` (plus external Linux kernel `nouveau` / VA-API work for VPE 1)

## Problem / Challenge

On Linux, `gander-video-worker` currently requires Wayland (`xdg-desktop-portal` Screencast + `pipewiresrc` for TX and `waylandsink` for RX). This prevents screen sharing on X11 desktops and on legacy 32-bit Linux hardware such as a Pentium 4 / Athlon XP paired with an NVIDIA GeForce4 MX 440 (NV17, VPE 1).

On legacy GPUs like the GeForce4 MX 440:
- Hardware H.264/HEVC/AV1 encode and decode do not exist; VPE 1 only provides MPEG-2 iDCT and motion-compensation assist.
- OpenGL 2.0+ shader sinks (`glimagesink`) fail at runtime because NV17 is fixed-function OpenGL 1.2, whereas XVideo (`xvimagesink`) works and offloads YUV-to-RGB conversion and scaling in hardware.
- Software H.264 decoding (`avdec_h264`) and encoding (`x264enc`) can overwhelm era-accurate single-core 32-bit CPUs at default fallback resolutions and framerates, whereas MPEG-2 software decode (`avdec_mpeg2video`) is substantially lighter on CPU.
- Hardware VPE 1 MPEG-2 decode is currently inaccessible on modern Linux: NVIDIA's legacy 96.43.xx driver requires an obsolete kernel/Xorg stack, `nouveau` never implemented NV17 `PMPEG`, and upstream Mesa/FFmpeg/GStreamer no longer support XvMC.

## Goals / Non-Goals

- **Goals**:
  - Support native X11 screen capture (TX) and viewing (RX) on Linux when running outside Wayland, without regressing Wayland or triggering broken XWayland capture.
  - Ensure X11 RX sink selection works cleanly on legacy fixed-function GPUs (preferring XVideo / software X11 fallback over shader-dependent GL sinks).
  - Support building and running on modern 32-bit Linux (`i686` / `i586` without SSE2 if needed).
  - Evaluate an optional ultra-lightweight MPEG-2 RX tier (`avenc_mpeg2video` TX -> `avdec_mpeg2video` / `vampeg2dec` RX over `xvimagesink`) for CPU-constrained retro receivers on high-bandwidth local links.
  - Document the end-to-end path for optional hardware VPE 1 MPEG-2 decode on modern Linux via a `nouveau` kernel `PMPEG` engine and a VA-API userspace backend rather than deprecated XvMC.
- **Non-Goals**:
  - Supporting XvMC directly in Gander or targeting obsolete kernel/Xorg stacks (NVIDIA 96.43.xx).
  - Replacing H.264/HEVC/AV1 as the primary codecs or degrading Relay bandwidth behavior for modern peers.
  - Hardware TX encoding on VPE 1 (the engine is decode-assist only).

## Open Questions

1. **X11 screen/window selection UX (resolved for Phase 1)**: On `/share` and `/pick-screen` under X11 (`WAYLAND_DISPLAY` unset, `DISPLAY` set), Gander queries monitors via `gander-video-worker --list-monitors` (`xrandr --listmonitors` CLI, zero new deps). When 2+ monitors exist, it opens an `OptionPickerState` modal with the primary monitor pre-selected (falling back to `(0,0)` or index `0` if unmarked) plus `"All monitors"` (full root desktop). With 1 monitor or when `xrandr` is unavailable (e.g., `Xvfb`), it skips the picker and defaults directly to that monitor or the full root desktop.
2. **X11 sink preference (resolved for Phase 1)**: X11 RX uses `xvimagesink` → `ximagesink` (with `vapostproc ! videoconvert` for VA-API decoders and `videoconvert` otherwise), avoiding OpenGL 2.0+ shader failures on legacy GPUs.
3. **Receiver-side resolution caps**: Should receivers on very weak CPUs be able to advertise or request a lower max decode height over the wire (e.g., via `Capabilities` or `ShareTuning`), or rely on manual sender configuration?
4. **MPEG-2 tier wire compatibility**: If a lightweight MPEG-2 fallback tier is added, should it be negotiated as an opt-in capability extension or via a breaking ALPN bump?
5. **Non-SSE2 32-bit CPUs**: Do target retro machines include non-SSE2 CPUs (Pentium III / Athlon XP, requiring `i586` / `-sse2` builds and verifying crypto/SIMD crate support) or SSE2-capable 32-bit CPUs (Pentium 4+)?
6. **External `nouveau` VPE 1 track**: Is the upstream/out-of-tree `nouveau` NV17 `PMPEG` + VA-API driver worth pursuing beyond software `avdec_mpeg2video ! xvimagesink`, given historical benchmarks showing roughly 40-60% MPEG-2 CPU reduction (mainly benefiting sub-2 GHz CPUs)?

## Proposed Design

### Phase 1: Native X11 TX/RX in `gander-video-worker`
- **Display session detection**: Select Wayland when `WAYLAND_DISPLAY` is set; select X11 only when `WAYLAND_DISPLAY` is unset and `DISPLAY` is set (preventing XWayland fallback on Wayland sessions).
- **X11 TX**: Capture via `ximagesrc` (with cursor enabled and damage-free capture to avoid static-screen stalls), feeding into the existing Linux HW (`videoconvert ! vapostproc`, CUDA, CPU upload) and SW (`sw_scale_caps` + `x264enc`/`openh264enc`) encoder pipelines.
- **X11 RX**: Link `{parse} ! {dec} !` through a post-decoder converter (`vapostproc` for VA-API, `videoconvert` / `videoscale` as required by the sink) into an X11 sink (`xvimagesink` preferred for YUV hardware overlay + scaling, falling back to `ximagesink` when XVideo is unavailable). Reuse window-close bus error detection so closing the X11 viewer matches Wayland behavior.

### Phase 2: 32-bit Linux & Retro-CPU MPEG-2 Tier (Optional)
- Verify cross-compilation and runtime behavior on 32-bit Linux (`i686-unknown-linux-gnu`, plus optional non-SSE2 target check for PIII/Athlon XP).
- Allow constrained receivers to avoid overwhelming single-core CPUs when paired with modern HW senders (lower FPS via existing `/fps` tuning and optionally receiver-advertised max height).
- Optionally add a low-priority MPEG-2 fallback codec tier for DirectP2P/LAN sessions (`avenc_mpeg2video` + `mpegvideoparse` on TX; `avdec_mpeg2video` or `vampeg2dec` into `xvimagesink` on RX), trading higher LAN bitrate for drastically lower receiver CPU decode cost.

### Phase 3 (External Driver Track): Hardware NV17 VPE 1 Decode in `nouveau`
- **Kernel DRM**: Reverse-engineer/verify NV17 VPE 1 (`PMPEG`) initialization and pushbuf methods against NVIDIA 96.43.xx (`mmiotrace` / `envytools`) and add an NV17 `PMPEG` engine under `drivers/gpu/drm/nouveau/nvkm/engine/mpeg/`.
- **Userspace VA-API backend**: Implement a standalone `libva` driver talking to `libdrm_nouveau` that performs MPEG-2 VLD/Huffman parsing on the CPU, submits iDCT and motion-compensation work to NV17 `PMPEG`, and exposes decoded YUV surfaces through standard `VAEntrypointVLD`. This plugs directly into GStreamer (`vampeg2dec`), FFmpeg, and `mpv` without reviving deprecated XvMC.

## Verification

- **Phase 1 (X11)**:
  - Unit tests for Linux session detection (Wayland vs. X11 vs. XWayland guard) and X11 TX/RX pipeline formatting.
  - Automated GStreamer integration test verifying X11 pipeline caps negotiation and round-trip encode/decode (e.g., under `Xvfb` with `ximagesrc` and `xvimagesink`/`ximagesink`).
  - Manual verification on an X11 desktop (including window close, `/fps`, and `/quality`).
- **Phase 2 (32-bit & MPEG-2)**:
  - 32-bit Linux build (`i686-unknown-linux-gnu`) and workspace test suite pass.
  - GStreamer round-trip test for `avenc_mpeg2video` -> `mpegvideoparse` -> `avdec_mpeg2video` wire framing and mid-stream keyframe recovery.
  - Real-hardware RX/TX test on a 32-bit Linux machine with a GeForce4 MX 440 under `nouveau` X11 (`xvimagesink`).
- **Phase 3 (External VPE 1 Driver)**:
  - Kernel DRM `PMPEG` channel init and MPEG-2 test stream decode on NV17 hardware via `vampeg2dec` with CPU utilization benchmarked against `avdec_mpeg2video ! xvimagesink`.
