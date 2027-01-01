# Pre-SSE2 32-bit Linux Support (`crypto-openssl` + `i586` QEMU Harness)

- **Status**: `In Progress`
- **Related Crates**: `gander-core`, `gander-tui`, `gander-video-worker`

## Problem / Challenge

Gander's default `iroh` configuration enables `tls-ring-ml-kem`, which pulls in `ring 0.17.14`. On 32-bit x86 without SSE2 (e.g., AMD Athlon XP / Thunderbird), `ring` fails to compile (`src/cpu/intel.rs` compile-time assertions, `crypto/internal.h` `#error "SSE2 is required."`, and unconditional `-msse2` in `build.rs`), and Rust's `i686-unknown-linux-gnu` target defaults to a `pentium4` baseline that emits SSE2 across ordinary code.

## Goals / Non-Goals

- **Goals**:
  - Keep `crypto-ring` (`iroh/tls-ring-ml-kem`) as the unchanged default for mainstream targets.
  - Provide an opt-in `crypto-openssl` feature that removes `ring` completely from the dependency tree, builds for `i586-unknown-linux-gnu`, and interoperates with default `crypto-ring` peers.
  - Prefer `ChaCha20-Poly1305` for 1-RTT traffic and QUIC retry tokens on CPUs without AES-NI/SSE2 while retaining `TLS13_AES_128_GCM_SHA256` for QUIC Initial packets (RFC 9001).
  - Verify execution under strict non-SSE2/non-SSE1 emulation via a self-contained Docker + `qemu-i386-static` integration harness with negative `SIGILL` canaries.
- **Non-Goals**:
  - Supporting Windows XP (blocked independently by GStreamer 1.6.4 ceiling, `d3d11`/`d3d12` capture, and post-XP Win32/Tokio APIs).
  - Patching or vendoring a fork of `ring`.
  - X11 screen capture / video-worker cross-compilation (tracked separately in `specs/x11-and-legacy-linux-gpu.md`).

## Design

- **Feature wiring (`Cargo.toml`, `crates/{core,tui,video-worker}/Cargo.toml`)**:
  - Set `iroh` to `default-features = false` with non-TLS defaults `["metrics", "fast-apple-datapath", "portmapper"]`.
  - Expose mutually exclusive `crypto-ring` (default, enables `iroh/tls-ring-ml-kem`) and `crypto-openssl` (`rustls-openssl = "0.4"` without `prefer-post-quantum`, `rustls`, `openssl`), enforced with `compile_error!`.
- **Endpoint builder (`crates/core/src/net.rs`)**:
  - `endpoint_builder(use_n0_preset: bool)` uses `presets::N0`/`presets::Minimal` under `crypto-ring`, and `presets::Empty` + `.crypto_provider(...)` (mirroring `N0`'s DNS/Pkarr/relay setup when `use_n0_preset` is true) under `crypto-openssl`, since `iroh`'s presets are gated behind `#[cfg(with_crypto_provider)]`.
- **Multipath QUIC wrapper (`crates/core/src/openssl_crypto.rs`)**:
  - `rustls-openssl 0.4.2` omits `PacketKey::{encrypt,decrypt}_in_place_for_path`, whose defaults return `Err(EncryptError)` / `Err(DecryptError)`. Because `noq-proto 1.7.0` always calls `*_for_path` (even for `path_id = 0`), TLS 1.3 suites' `quic::Algorithm` is wrapped to derive per-path nonces via `Nonce::for_path` while delegating all other crypto and header protection to `rustls-openssl`.
  - Sorts `TLS13_CHACHA20_POLY1305_SHA256` before `TLS13_AES_128_GCM_SHA256` and `TLS13_AES_256_GCM_SHA384`.
- **QEMU `i586` integration harness (`tests/docker/{i586.Dockerfile,compose.i586.yml,run_i586_scenarios.sh,driver.py}`)**:
  - Cross-compiles `gander-tui` for `i586-unknown-linux-gnu` against `libssl-dev:i386` and runs `peer-a` inside `i386/debian:bookworm-slim` via `qemu-i386-static`, while `peer-b`, `rogue-peer`, and `relay` remain `x86_64` `crypto-ring` (testing mixed-provider interop across all 6 scenarios).
  - Runs raw-opcode `canary-sse2` (`xorpd`) and `canary-sse1` (`xorps`) checks before the suite. Defaults to `athlon,-sse,-sse2` (and supports `QEMU_CPU=both` with `pentium2`) because Debian Bookworm's QEMU 7.2 lets `xorpd` execute on `-cpu pentium3` / `-cpu athlon` unless `-sse` is explicitly disabled.
  - Falls back to plain `docker build`/`network`/`run` automatically when `docker compose` is unavailable.

## Verification

- **Completed**:
  - `cargo tree -p gander-tui --no-default-features --features crypto-openssl -i ring` and `cargo tree -p gander-video-worker --no-default-features --features crypto-openssl -i ring` are empty.
  - `cargo test -p gander-core --no-default-features --features crypto-openssl` passes (including unit tests for cipher order and multipath `*_for_path` round-trip / `path_id` binding).
  - `cargo clippy -p gander-core -p gander-tui --no-default-features --features crypto-openssl --all-targets -- -D warnings` passes.
  - `QEMU_CPU=both ./tests/docker/run_i586_scenarios.sh` passes all 6 mixed-provider scenarios on both `athlon,-sse,-sse2` and `pentium2` with both `SIGILL` canaries exiting `132` (re-verified post-rebase on `6fb251b`).
  - Public `n0` smoke test under `qemu-i386-static -cpu athlon,-sse,-sse2` (`gander --headless --no-mdns`, no `--no-n0`): acquired `https://use1-1.relay.n0.iroh.link./`, discovered an `x86_64` `crypto-ring` peer purely by `EndpointId`, and exchanged bidirectional chat messages with zero TLS/DNS/relay errors.
  - `./tests/docker/run_i586_xvfb.sh` cross-compiles `gander-video-worker` for `i586-unknown-linux-gnu` (`crypto-openssl`), passes both `SIGILL (132)` canaries (with `--init`), and passes live `Xvfb` `crop` (`640x480`) and `full` (`1280x720`) round-trips plus `WM_DELETE_WINDOW` → `ViewerClosed` under `-cpu athlon,-sse,-sse2` with zero `SIGILL`. (Includes a narrow `XSetErrorHandler` guard in `crates/video-worker/src/linux.rs` for Debian 12's GStreamer `1.22.0` `ximagesink` `XISelectEvents` bug, fixed upstream in `1.22.12` / `1.24.3`.)
- **Remaining**:
  - Verify on real pre-SSE2 Athlon hardware (Debian 12 i386 or antiX 32-bit; check `/proc/cpuinfo`, OpenSSL soname / `vendored` option if deploying to antiX, real-GPU `xvimagesink`, and `x264enc`/`avdec_h264` CPU load for Phase 2 MPEG-2 evaluation).
  - Report the missing `PacketKey::{encrypt,decrypt}_in_place_for_path` methods upstream to `tofay/rustls-openssl`.
