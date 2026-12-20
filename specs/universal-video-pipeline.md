# Universal Video Pipeline & Asymmetric Codec Negotiation

- **Status**: `Proposed`
- **Related Crates**: `gander-core`, `gander-tui`, `gander-video-worker`

## Problem / Challenge

`gander`'s current codec negotiation and video-worker setup assumes symmetric hardware or software capabilities across peers, relies on static `gst::ElementFactory::find` probing (which does not verify whether a GPU/driver can actually initialize at runtime), and has per-OS pipeline gaps (e.g., Linux NVIDIA NVENC/NVDEC probing, Windows Intel QSV/AMD AMF zero-copy pairing, macOS pre-encoder leaky `queue` and telemetry parity). As a result, heterogeneous OS/GPU/CPU pairs — such as a modern desktop sharing 4K to an older laptop or CPU-only host, or a machine where a probed HW plugin fails to open its device — can fall back poorly, stall the receiver on 4K software decode, or fail to start the share.

## Empirical Findings

Benchmarks collected across two representative machines highlight the asymmetry between HW and SW encode/decode at 4K vs. 1080p:

1. **Windows Desktop (20-thread Intel + RTX 4070 SUPER)**:
   - **4K zero-copy HW TX (`snow`, high-entropy)**:
     - `AV1-HW` (`nvd3d11av1enc p3 ll`): **204.1 fps** (`4.90 ms/f`); `p1 ull`: **244.4 fps** (`4.09 ms/f`)
     - `HEVC-HW` (`nvd3d11h265enc p3 ll`): **141.9 fps** (`7.05 ms/f`)
     - `H264-HW` (`nvd3d11h264enc p3 ll`): **129.2 fps** (`7.74 ms/f`); `d3d12h264enc qvbr`: **122.3 fps** (`8.18 ms/f`)
   - **SW TX (`x264enc`)**:
     - 4K (`auto`, `ball`): **35.8 fps** (cannot sustain 4K60 even on 20 threads)
     - 1080p (`2t`): **140.7 fps**
   - **4K RX Decode Worst-Case (`snow`)**:
     - HW: `d3d12av1dec` **128.5 fps**, `d3d12h265dec` **283.6 fps**, `d3d12h264dec` **256.2 fps**
     - SW `dav1ddec`: collapsed to **17.6–19.0 fps** (stuck on 1 core because `nvd3d11av1enc` emits 1×1 tile without tile options in GStreamer)
     - SW `avdec_h265`: **63.5 / 122.3 / 255.6 fps** (`2t` / `4t` / `auto`)
     - SW `avdec_h264`: **121.9 / 156.0 / 271.3 fps** (`2t` / `4t` / `auto`)
     - SW `openh264dec`: **41.6 fps** (single-threaded)

2. **Linux Laptop (Intel Core i7-6820HQ 4c/8t + Intel HD 530 Skylake)**:
   - **4K RX HW VA-API**: `vah265dec` **268.7 fps**, `vah264dec` **319.4 fps** (`~3.5 ms/f`)
   - **4K RX SW high-bitrate (`snow`)**:
     - `avdec_h265`: **15.9 / 30.1 / 35.8 fps** (`2t` / `4t` / `auto`)
     - `avdec_h264`: **16.7 / 24.8 / 31.3 fps** (`2t` / `4t` / `auto`) — cannot sustain 4K60 in SW on older laptops
   - **1080p RX SW (`ball`)**:
     - `avdec_h264`: **287.4 / 430.2 / 543.6 fps** (`2t` / `4t` / `auto`)
     - `avdec_h265`: **152.8 / 254.1 / 354.4 fps** (`2t` / `4t` / `auto`)
   - **1080p SW TX (`x264enc`)**: **25.2 fps** (`2t`) / **26.8 fps** (`auto`) — validates existing `sw_fps = 24` and 1080p SW TX cap.

## Goals / Non-Goals

- **Goals**:
  - Automatically deliver smooth screen sharing across arbitrary OS/GPU/CPU pairs without manual codec or resolution tuning.
  - Decouple TX and RX hardware capability negotiation so HW encoders can feed SW decoders (and vice versa) when only one side has HW support, while preventing catastrophic pairings such as 4K `AV1-HW TX -> dav1ddec SW RX`.
  - Keep SW receivers in the high-throughput 1080p zone via GPU-side downscaling on the sender when `rx_hw == false`.
  - Improve SW decode headroom on multi-core laptops/desktops and recover gracefully when a probed HW plugin fails at worker startup.
  - Achieve pipeline parity across Linux (VA-API + NVIDIA), Windows (D3D11/D3D12/NVENC/QSV/AMF), and macOS (VideoToolbox + bounded queue + telemetry).
- **Non-Goals**:
  - Requiring users to manually select codecs or thread counts in `config.toml` for normal operation.
  - Shipping custom out-of-tree GStreamer plugins.

## Proposed Design

1. **Asymmetric HW/SW Negotiation (`tx_hw` and `rx_hw` negotiated independently)**:
   - Negotiate sender encode (`tx_hw`) and receiver decode (`rx_hw`) independently instead of requiring symmetric HW/HW or SW/SW:
     - Prefer HW-to-HW (`AV1-HW > HEVC-HW > H264-HW`).
     - Next, prefer asymmetric `H264` (`H264-HW TX -> H264-SW RX` or `H264-SW TX -> H264-HW RX`), preferring `avdec_h264` over `openh264dec`.
     - Fall back to `H264-SW TX -> H264-SW RX` when neither side has compatible HW.
     - Never auto-select `AV1-HW TX -> AV1-SW RX` at `>1080p` (due to 1×1 tiling collapsing `dav1ddec` to ~18 fps).

2. **GPU-Side 1080p Downscale for SW Receivers (`rx_hw == false`)**:
   - When the negotiated RX path is software (`rx_hw == false`) and the sender's capture height exceeds 1080p, insert a GPU-side downscale to 1080p (`d3d11scale` / `d3d12scale` / `vapostproc` / `vt`) before encoding.
   - This keeps SW receivers in the **280–430+ fps** 1080p decode zone instead of stalling at **16–35 fps** on 4K frames, while also reducing bandwidth and encode cost.

3. **Higher Default SW Decode Thread Budget**:
   - Raise default `avdec_h264` / `avdec_h265` thread count from `2` threads to `4` threads (or half of logical cores, bounded appropriately) based on the **+50–90%** decode speedup observed on 4c/8t Skylake (`2t -> 4t`).

4. **Runtime Codec Fallback on Worker Startup Failure**:
   - If a probed HW encoder or decoder passes `ElementFactory::find` at startup but fails to initialize its GPU/driver when starting a session, step down automatically to the next compatible codec (or `H264-SW`) instead of aborting the screen share.

5. **Platform Pipeline Parity**:
   - **Linux**: Probe NVIDIA `nv*enc` / `nv*dec` alongside VA-API (`va*`), with appropriate priority and zero-copy/memory-caps handling.
   - **Windows**: Pair Intel QSV (`qsv*`) and AMD AMF (`amf*`) encoders with zero-copy D3D11/D3D12 capture/convert paths where supported.
   - **macOS**: Add the bounded pre-encoder leaky `queue` (`max-size-buffers=2 leaky=downstream`) and 1-second GStreamer pad-probe telemetry (`WorkerStats` / `video-worker.log`) to match Windows and Linux.

## Open Questions

1. **Wire-protocol compatibility**: Should asymmetric `tx_hw`/`rx_hw` and `rx_max_height` hints be carried via additive capability flags in `PeerHello` (preserving `gander/2` backwards compatibility with existing peers) or require a protocol version bump?
2. **Asymmetric SW HEVC decode**: On modern multi-core CPUs (`255.6 fps` @ 4K `auto`, `354.4 fps` @ 1080p `auto` on Skylake), should `HEVC-HW TX -> HEVC-SW RX` (with 1080p downscale) ever be preferred over `H264-HW TX -> H264-SW RX`, or is `H264` always safer for older/low-core laptops?
3. **Cheap runtime GPU usability probing**: How can `--probe` (or a cached startup check) verify actual device/driver usability without adding noticeable startup latency or triggering unwanted OS permission/GPU wakeups?

## Verification

- Unit tests in `gander-core` (`codec.rs` / `protocol.rs`) covering asymmetric `tx_hw`/`rx_hw` negotiation matrix, `AV1-HW -> AV1-SW` >1080p exclusion, and backwards-compatible capability negotiation.
- Unit tests in `gander-video-worker` covering GPU-side 1080p downscale insertion when `rx_hw == false`, SW decode thread scaling, and runtime fallback on simulated HW element startup failure.
- Cross-platform manual/CI matrix verification across Linux (Intel VA-API + NVIDIA), Windows (RTX/D3D11/D3D12/QSV/AMF), and macOS (Apple Silicon VideoToolbox), including heterogeneous pairs (e.g., 4K Windows desktop sharing to 4c/8t Linux laptop or SW-only VM).
