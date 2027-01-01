use crate::probe::{pick_sw_h264_decoder, pick_sw_h264_encoder};
use anyhow::{Context, Result, bail};
use bytes::Bytes;
use gander_core::bitrate::{
    BitrateInput, BitratePlan, QualityPreset, TransportPath, compute_bitrate, gop_size_for_fps,
};
use gander_core::codec::{Codec, CodecChoice, HevcProfile};
use gander_core::ipc::{IpcMessage, IpcReader, StreamInfo, WorkerStats, write_ipc_msg};
use gander_core::protocol::FRAME_FLAG_KEYFRAME;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::{AppSink, AppSinkCallbacks, AppSrc};
use gstreamer_video::UpstreamForceKeyUnitEvent;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite};
#[cfg(unix)]
use tokio::net::UnixStream;
#[cfg(windows)]
use tokio::net::windows::named_pipe::ClientOptions;
use tokio::sync::mpsc;

/// Outcome of running a single GStreamer pipeline against an active UDS IPC stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PipelineStopReason {
    Stopped,
    Eos,
    ViewerClosed,
    Error {
        message: String,
        tx_frames_sent: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerMode {
    Tx,
    Rx,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitorRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum X11CaptureTarget {
    /// Default to the primary XRandR monitor when multiple monitors are detected, else full root desktop.
    #[default]
    Auto,
    /// Capture the entire X11 root desktop.
    Full,
    /// Capture a specific rectangle in root-window coordinates.
    Rect(MonitorRect),
}

#[derive(Debug, Clone)]
pub struct WorkerArgs {
    pub mode: WorkerMode,
    pub choice: CodecChoice,
    pub socket: PathBuf,
    pub fps: u32,
    pub transport_path: TransportPath,
    pub quality: QualityPreset,
    pub max_height: u32,
    pub threads: u32,
    /// Negotiated HEVC profile for HW TX encoding (defaults to `Main` / 4:2:0 when unset).
    pub hevc_profile: Option<HevcProfile>,
    /// Optional X11 capture region (ignored on Wayland, macOS, and Windows).
    pub x11_capture: X11CaptureTarget,
}

/// Preferred raw pixel format before a HW encoder for a given codec + negotiated HEVC profile.
///
/// - `Codec::H264` and `Codec::Av1` are clamped to `NV12` (8-bit 4:2:0) so CPU-upload NVENC
///   paths cannot accidentally emit H.264 `high-4:4:4` (rejected by `openh264dec`, non-NVIDIA HW
///   decoders, and 4:2:0 sinks) and HDR desktops cannot silently escalate AV1 to 10-bit `P010_10LE`.
/// - `Codec::Hevc` maps `Main` -> `NV12`, `Main10` -> `P010_10LE`, and leaves `Main444` /
///   `Main444_10` unconstrained (`None`) for cross-vendor encoders (VA-API uses
///   [`preferred_va_tx_raw_format`] to pin `VUYA` / `Y410` explicitly).
pub fn preferred_tx_raw_format(
    codec: Codec,
    hevc_profile: Option<HevcProfile>,
) -> Option<&'static str> {
    match codec {
        Codec::Hevc => match hevc_profile.unwrap_or(HevcProfile::Main) {
            HevcProfile::Main => Some("NV12"),
            HevcProfile::Main10 => Some("P010_10LE"),
            HevcProfile::Main444 | HevcProfile::Main444_10 => None,
        },
        Codec::H264 | Codec::Av1 => Some("NV12"),
    }
}

/// Preferred raw pixel format before a Linux VA-API HW encoder (`vah264enc`, `vah265enc`, `vaav1enc`).
///
/// Pins `VUYA` for HEVC `main-444` and `Y410` for `main-444-10` so a 10-bit capture source cannot
/// silently escalate a negotiated 8-bit `main-444` session to `main-444-10`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn preferred_va_tx_raw_format(
    codec: Codec,
    hevc_profile: Option<HevcProfile>,
) -> Option<&'static str> {
    match codec {
        Codec::Hevc => match hevc_profile.unwrap_or(HevcProfile::Main) {
            HevcProfile::Main => Some("NV12"),
            HevcProfile::Main10 => Some("P010_10LE"),
            HevcProfile::Main444 => Some("VUYA"),
            HevcProfile::Main444_10 => Some("Y410"),
        },
        Codec::H264 | Codec::Av1 => Some("NV12"),
    }
}

/// Even-stepped `videoscale` output caps for software H.264 encoders.
///
/// `x264enc` in `I420` (4:2:0) fails to initialize on ANY odd width or odd height (including odd
/// widths produced by aspect-preserving downscaling of odd-aspect windows). Using step-2 ranges
/// stays passthrough for even inputs within `max_height` while guaranteeing even dimensions on
/// startup, downscale, and mid-stream window resizes.
pub fn sw_scale_caps(max_height: u32) -> String {
    let even_max_h = (max_height & !1).max(2);
    format!("video/x-raw,width=[2,8192,2],height=[2,{even_max_h},2],pixel-aspect-ratio=1/1")
}

pub const TX_PRE_ENC_QUEUE: &str =
    "queue max-size-buffers=2 max-size-bytes=0 max-size-time=0 leaky=downstream";

pub fn parser_element(codec: Codec) -> &'static str {
    match codec {
        Codec::Av1 => "av1parse",
        Codec::Hevc => "h265parse",
        Codec::H264 => "h264parse",
    }
}

pub fn codec_caps(codec: Codec) -> gst::Caps {
    match codec {
        Codec::Av1 => gst::Caps::builder("video/x-av1")
            .field("stream-format", "obu-stream")
            .field("alignment", "frame")
            .build(),
        Codec::Hevc => gst::Caps::builder("video/x-h265")
            .field("stream-format", "byte-stream")
            .field("alignment", "au")
            .build(),
        Codec::H264 => gst::Caps::builder("video/x-h264")
            .field("stream-format", "byte-stream")
            .field("alignment", "au")
            .build(),
    }
}

pub fn sw_encoder_element(bitrate_kbps: u32, fps: u32, threads: u32) -> Result<String> {
    let gop = gop_size_for_fps(fps);
    match pick_sw_h264_encoder() {
        Some("x264enc") => Ok(format!(
            "video/x-raw,format=I420 ! x264enc name=enc speed-preset=ultrafast tune=zerolatency bframes=0 threads={threads} bitrate={bitrate_kbps} key-int-max={gop}"
        )),
        Some("openh264enc") => Ok(format!(
            "video/x-raw,format=I420 ! openh264enc name=enc bitrate={} complexity=low gop-size={gop}",
            bitrate_kbps.saturating_mul(1000)
        )),
        _ => bail!("no software H.264 encoder (x264enc or openh264enc) installed"),
    }
}

pub fn set_u32_prop_if_matching(el: &gst::Element, name: &str, value: u32) -> bool {
    if let Some(pspec) = el.find_property(name)
        && pspec.value_type() == u32::static_type()
    {
        el.set_property(name, value);
        return true;
    }
    false
}

pub fn set_i32_prop_if_matching(el: &gst::Element, name: &str, value: i32) -> bool {
    if let Some(pspec) = el.find_property(name)
        && pspec.value_type() == i32::static_type()
    {
        el.set_property(name, value);
        return true;
    }
    false
}

pub fn set_f64_prop_if_matching(el: &gst::Element, name: &str, value: f64) -> bool {
    if let Some(pspec) = el.find_property(name)
        && pspec.value_type() == f64::static_type()
    {
        el.set_property(name, value);
        return true;
    }
    false
}

pub fn set_bool_prop_if_matching(el: &gst::Element, name: &str, value: bool) -> bool {
    if let Some(pspec) = el.find_property(name)
        && pspec.value_type() == bool::static_type()
    {
        el.set_property(name, value);
        return true;
    }
    false
}

fn try_set_enum_nick(el: &gst::Element, prop_name: &str, preferred_nicks: &[&str]) -> Option<String> {
    let pspec = el.find_property(prop_name)?;
    let enum_pspec = pspec.downcast_ref::<gst::glib::ParamSpecEnum>()?;
    let enum_class = enum_pspec.enum_class();
    for nick in preferred_nicks {
        if enum_class.value_by_nick(nick).is_some() {
            el.set_property_from_str(prop_name, nick);
            return Some((*nick).to_string());
        }
    }
    None
}

fn is_mutable_in_playing(pspec: &gst::glib::ParamSpec) -> bool {
    let flags_bits = pspec.flags().bits();
    (flags_bits & (gst::ffi::GST_PARAM_MUTABLE_PLAYING as u32)) != 0
}

fn is_bps_bitrate_encoder(enc_el: &gst::Element) -> bool {
    enc_el
        .factory()
        .map(|f| f.name() == "openh264enc")
        .unwrap_or(false)
}

/// Configure low-latency GOP, zero B-frames, and quality-targeted VBR (`QVBR` → `VBR` → `ABR`)
/// on a hardware encoder element without panicking on platform/driver property differences.
///
/// Returns a short label describing the selected rate-control mode (e.g. `"qvbr"`, `"vbr"`).
pub fn configure_hw_rate_control(enc_el: &gst::Element, fps: u32) -> String {
    let gop = gop_size_for_fps(fps);
    set_u32_prop_if_matching(enc_el, "b-frames", 0);
    set_u32_prop_if_matching(enc_el, "bframes", 0);
    // `vaav1enc` has no `b-frames` property and defaults to `hierarchical-level=6` / 32-frame
    // golden-frame lookahead, which buffers/reorders frames and ignores `ForceKeyUnit` until the
    // group finishes. Setting `hierarchical-level=1` disables all future references (0 lookahead
    // and immediate `ForceKeyUnit` keyframe recovery).
    set_u32_prop_if_matching(enc_el, "hierarchical-level", 1);
    set_u32_prop_if_matching(enc_el, "key-int-max", gop);
    set_u32_prop_if_matching(enc_el, "gop-size", gop);
    set_i32_prop_if_matching(enc_el, "gop-size", gop as i32);
    set_i32_prop_if_matching(enc_el, "max-keyframe-interval", gop as i32);
    set_bool_prop_if_matching(enc_el, "low-latency", true);
    set_bool_prop_if_matching(enc_el, "zerolatency", true);
    set_bool_prop_if_matching(enc_el, "repeat-sequence-header", true);
    // NVENC low-latency tuning (safe no-ops on non-NVENC encoders where enum nicks do not exist).
    let _ = try_set_enum_nick(enc_el, "tune", &["low-latency", "ultra-low-latency"]);
    let _ = try_set_enum_nick(enc_el, "preset", &["p3", "low-latency-hq", "low-latency"]);
    let _ = try_set_enum_nick(enc_el, "multi-pass", &["disabled"]);
    // VideoToolbox `vtenc_*` uses `quality` (0.0..1.0) alongside target `bitrate`.
    set_f64_prop_if_matching(enc_el, "quality", 0.75);

    if let Some(mode) = try_set_enum_nick(enc_el, "rate-control", &["qvbr", "vbr", "abr"]) {
        if mode == "qvbr" {
            // Empirical Intel VA-API sweet spot: ~43 dB luma across 1080p/1440p/4K, ~70-140 kbps idle.
            set_u32_prop_if_matching(enc_el, "qpi", 20);
        }
        return mode;
    }

    if let Some(mode) = try_set_enum_nick(enc_el, "rc-mode", &["vbr", "vbr-minqp"]) {
        return mode;
    }

    "default".to_string()
}

/// Apply a computed [`BitratePlan`] to an encoder element (`bitrate` and optional `max-bitrate`).
///
/// When `is_playing` is `true`, updates are skipped cleanly if the encoder property does not
/// advertise `GST_PARAM_MUTABLE_PLAYING`.
pub fn apply_encoder_bitrate(enc_el: &gst::Element, plan: BitratePlan, is_playing: bool) -> bool {
    let bps = is_bps_bitrate_encoder(enc_el);
    let target_val = if bps {
        plan.target_kbps.saturating_mul(1000)
    } else {
        plan.target_kbps
    };
    let max_val = if bps {
        plan.max_kbps.saturating_mul(1000)
    } else {
        plan.max_kbps
    };

    let Some(pspec) = enc_el.find_property("bitrate") else {
        return false;
    };
    if is_playing && !is_mutable_in_playing(&pspec) {
        tracing::debug!(
            "encoder {} `bitrate` is not PLAYING-mutable; skipping live update to {} kbps",
            enc_el.name(),
            plan.target_kbps
        );
        return false;
    }

    let applied = if pspec.value_type() == u32::static_type() {
        enc_el.set_property("bitrate", target_val);
        true
    } else if pspec.value_type() == i32::static_type() {
        enc_el.set_property("bitrate", target_val.min(i32::MAX as u32) as i32);
        true
    } else {
        false
    };

    if applied
        && let Some(max_pspec) = enc_el.find_property("max-bitrate")
        && (!is_playing || is_mutable_in_playing(&max_pspec))
    {
        if max_pspec.value_type() == u32::static_type() {
            enc_el.set_property("max-bitrate", max_val);
        } else if max_pspec.value_type() == i32::static_type() {
            enc_el.set_property("max-bitrate", max_val.min(i32::MAX as u32) as i32);
        }
    }

    // Clamp NVENC VBV/HRD buffer (~167ms of target bitrate) so scene cuts & IDRs do not burst
    // multi-hundred-KB spikes that overflow Wi-Fi AP queues when `vbv-buffer-size` defaults to 0.
    if applied
        && let Some(vbv_pspec) = enc_el.find_property("vbv-buffer-size")
        && (!is_playing || is_mutable_in_playing(&vbv_pspec))
    {
        let vbv_kbits = (plan.target_kbps / 6).max(500);
        if vbv_pspec.value_type() == u32::static_type() {
            enc_el.set_property("vbv-buffer-size", vbv_kbits);
        } else if vbv_pspec.value_type() == i32::static_type() {
            enc_el.set_property("vbv-buffer-size", vbv_kbits.min(i32::MAX as u32) as i32);
        }
    }

    applied
}

struct AdaptiveBitrateState {
    enc_el: gst::Element,
    codec: CodecChoice,
    configured_fps: u32,
    width: u32,
    height: u32,
    fps: u32,
    path: TransportPath,
    quality: QualityPreset,
    rate_control: String,
    info_tx: mpsc::UnboundedSender<StreamInfo>,
}

/// Manages caps-driven and live IPC-driven adaptive bitrate updates for a TX encoder element.
#[derive(Clone)]
pub struct AdaptiveBitrateController {
    state: Arc<Mutex<AdaptiveBitrateState>>,
}

fn effective_caps_fps(s: &gst::StructureRef, configured_fps: u32) -> u32 {
    let parse_fps = |field: &str| {
        s.get::<gst::Fraction>(field).ok().and_then(|f| {
            if f.numer() > 0 && f.denom() > 0 {
                let v = (f.numer() as f64 / f.denom() as f64).round() as u32;
                (v > 0).then_some(v)
            } else {
                None
            }
        })
    };
    parse_fps("framerate")
        .or_else(|| parse_fps("max-framerate"))
        .map(|f| f.min(configured_fps))
        .unwrap_or(configured_fps)
}

impl AdaptiveBitrateController {
    pub fn attach(
        pipeline: &gst::Pipeline,
        choice: CodecChoice,
        configured_fps: u32,
        initial_path: TransportPath,
        initial_quality: QualityPreset,
        rate_control: String,
    ) -> Option<(Self, mpsc::UnboundedReceiver<StreamInfo>)> {
        let enc_el = pipeline.by_name("enc")?;
        let initial_plan = compute_bitrate(BitrateInput {
            width: 0,
            height: 0,
            fps: configured_fps,
            codec: choice,
            path: initial_path,
            quality: initial_quality,
        });
        apply_encoder_bitrate(&enc_el, initial_plan, false);

        let (info_tx, info_rx) = mpsc::unbounded_channel();
        let ctrl = Self {
            state: Arc::new(Mutex::new(AdaptiveBitrateState {
                enc_el: enc_el.clone(),
                codec: choice,
                configured_fps: configured_fps.max(1),
                width: 0,
                height: 0,
                fps: configured_fps.max(1),
                path: initial_path,
                quality: initial_quality,
                rate_control,
                info_tx,
            })),
        };
        ctrl.attach_caps_probe(&enc_el);
        Some((ctrl, info_rx))
    }

    fn attach_caps_probe(&self, enc_el: &gst::Element) {
        let Some(pad) = enc_el.static_pad("sink") else {
            return;
        };
        let state = Arc::clone(&self.state);
        pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_pad, info| {
            if let Some(gst::PadProbeData::Event(ref ev)) = info.data
                && let gst::EventView::Caps(caps_ev) = ev.view()
                && let Some(s) = caps_ev.caps().structure(0)
            {
                let width = s.get::<i32>("width").ok().filter(|&w| w > 0).unwrap_or(0) as u32;
                let height = s.get::<i32>("height").ok().filter(|&h| h > 0).unwrap_or(0) as u32;

                let update = if let Ok(mut guard) = state.lock() {
                    let is_initial_caps = guard.width == 0 && guard.height == 0;
                    let configured_fps = guard.configured_fps;
                    let effective_fps = effective_caps_fps(s, configured_fps);
                    guard.width = width;
                    guard.height = height;
                    guard.fps = effective_fps;

                    let plan = compute_bitrate(BitrateInput {
                        width,
                        height,
                        fps: effective_fps,
                        codec: guard.codec,
                        path: guard.path,
                        quality: guard.quality,
                    });
                    Some((
                        guard.enc_el.clone(),
                        guard.codec,
                        guard.path,
                        guard.quality,
                        guard.rate_control.clone(),
                        guard.info_tx.clone(),
                        configured_fps,
                        effective_fps,
                        is_initial_caps,
                        plan,
                    ))
                } else {
                    None
                };

                // Invoke `apply_encoder_bitrate` strictly AFTER releasing `state.lock()` to avoid
                // AB-BA lock-order inversions between `state` and GStreamer pad/element locks.
                if let Some((
                    enc_el,
                    codec,
                    path,
                    quality,
                    rate_control,
                    info_tx,
                    configured_fps,
                    effective_fps,
                    is_initial_caps,
                    plan,
                )) = update
                {
                    if effective_fps < configured_fps {
                        tracing::warn!(
                            "negotiated capture max-framerate ({effective_fps} fps) is lower than requested ({configured_fps} fps)"
                        );
                    }
                    // Initial sink-pad CAPS fires synchronously before `GstVideoEncoder::set_format()`,
                    // so every encoder accepts resolution-scaled bitrate before session init.
                    // Any subsequent CAPS event (even while Paused/transitioning) must honor
                    // `GST_PARAM_MUTABLE_PLAYING`.
                    let check_playing = !is_initial_caps;
                    let applied = apply_encoder_bitrate(&enc_el, plan, check_playing);
                    tracing::info!(
                        "adaptive bitrate (caps): {}x{} @ {} fps ({}, {}, {}, {}) -> target={} kbps, peak={} kbps (applied={applied})",
                        width,
                        height,
                        effective_fps,
                        codec,
                        path,
                        quality,
                        rate_control,
                        plan.target_kbps,
                        plan.max_kbps
                    );
                    let _ = info_tx.send(StreamInfo {
                        width,
                        height,
                        fps: effective_fps,
                        target_bitrate_kbps: plan.target_kbps,
                        max_bitrate_kbps: plan.max_kbps,
                        path,
                        quality,
                        rate_control,
                    });
                }
            }
            gst::PadProbeReturn::Ok
        });
    }

    pub fn update_transport_path(&self, path: TransportPath, is_playing: bool) {
        let snapshot = if let Ok(mut guard) = self.state.lock() {
            if guard.path == path {
                return;
            }
            guard.path = path;
            Some(Self::snapshot_locked(&guard))
        } else {
            None
        };
        if let Some(snap) = snapshot {
            Self::apply_snapshot(snap, is_playing, "path");
        }
    }

    pub fn update_quality(&self, quality: QualityPreset, is_playing: bool) {
        let snapshot = if let Ok(mut guard) = self.state.lock() {
            if guard.quality == quality {
                return;
            }
            guard.quality = quality;
            Some(Self::snapshot_locked(&guard))
        } else {
            None
        };
        if let Some(snap) = snapshot {
            Self::apply_snapshot(snap, is_playing, "quality");
        }
    }

    fn snapshot_locked(
        guard: &AdaptiveBitrateState,
    ) -> (
        gst::Element,
        CodecChoice,
        BitratePlan,
        StreamInfo,
        mpsc::UnboundedSender<StreamInfo>,
    ) {
        let plan = compute_bitrate(BitrateInput {
            width: guard.width,
            height: guard.height,
            fps: guard.fps,
            codec: guard.codec,
            path: guard.path,
            quality: guard.quality,
        });
        let info = StreamInfo {
            width: guard.width,
            height: guard.height,
            fps: guard.fps,
            target_bitrate_kbps: plan.target_kbps,
            max_bitrate_kbps: plan.max_kbps,
            path: guard.path,
            quality: guard.quality,
            rate_control: guard.rate_control.clone(),
        };
        (
            guard.enc_el.clone(),
            guard.codec,
            plan,
            info,
            guard.info_tx.clone(),
        )
    }

    fn apply_snapshot(
        (enc_el, codec, plan, info, info_tx): (
            gst::Element,
            CodecChoice,
            BitratePlan,
            StreamInfo,
            mpsc::UnboundedSender<StreamInfo>,
        ),
        is_playing: bool,
        trigger: &str,
    ) {
        let applied = apply_encoder_bitrate(&enc_el, plan, is_playing);
        tracing::info!(
            "adaptive bitrate ({trigger}): {}x{} @ {} fps ({}, {}, {}, {}) -> target={} kbps, peak={} kbps (applied={applied})",
            info.width,
            info.height,
            info.fps,
            codec,
            info.path,
            info.quality,
            info.rate_control,
            plan.target_kbps,
            plan.max_kbps
        );
        if applied {
            let _ = info_tx.send(info);
        }
    }
}

pub fn format_sw_decoder_element(factory: &str, threads: u32) -> String {
    if factory == "avdec_h264" {
        format!("avdec_h264 max-threads={threads}")
    } else {
        "openh264dec".to_string()
    }
}

pub fn sw_decoder_element(threads: u32) -> Result<String> {
    match pick_sw_h264_decoder() {
        Some(factory) => Ok(format_sw_decoder_element(factory, threads)),
        _ => bail!("no software H.264 decoder (avdec_h264 or openh264dec) installed"),
    }
}

const IPC_QUEUE_CAPACITY: usize = 32;
const MAX_TRACKED_GAP_MS: u128 = 5000;
const MAX_PENDING_CODEC_FRAMES: usize = 32;

#[derive(Default)]
struct CodecLatencyTracker {
    pending: VecDeque<(u64, Instant)>,
    pts_offset_ns: Option<u64>,
    candidate_shifts: Vec<u64>,
    consecutive_misses: u32,
    sum_us: u64,
    samples: u32,
    max_us: u32,
}

/// Per-stage GStreamer pipeline telemetry collected over 1-second windows.
pub struct PipelineTelemetry {
    is_tx: bool,
    pub stage_in_frames: AtomicU32,
    pub codec_in_frames: AtomicU32,
    pub codec_out_frames: AtomicU32,
    pub sink_frames: AtomicU32,
    pub drop_count: AtomicU32,
    pub keyframes: AtomicU32,
    pub bytes: AtomicU64,
    pub max_frame_bytes: AtomicU32,
    pub max_gap_ms: AtomicU32,
    pub max_io_ms: AtomicU32,
    pub ipc_queue_max: AtomicU16,
    last_gap_at: Mutex<Option<Instant>>,
    latency: Mutex<CodecLatencyTracker>,
}

impl PipelineTelemetry {
    fn new(is_tx: bool) -> Self {
        Self {
            is_tx,
            stage_in_frames: AtomicU32::new(0),
            codec_in_frames: AtomicU32::new(0),
            codec_out_frames: AtomicU32::new(0),
            sink_frames: AtomicU32::new(0),
            drop_count: AtomicU32::new(0),
            keyframes: AtomicU32::new(0),
            bytes: AtomicU64::new(0),
            max_frame_bytes: AtomicU32::new(0),
            max_gap_ms: AtomicU32::new(0),
            max_io_ms: AtomicU32::new(0),
            ipc_queue_max: AtomicU16::new(0),
            last_gap_at: Mutex::new(None),
            latency: Mutex::new(CodecLatencyTracker::default()),
        }
    }

    pub fn new_tx() -> Self {
        Self::new(true)
    }

    pub fn new_rx() -> Self {
        Self::new(false)
    }

    pub fn record_gap(&self) {
        let now = Instant::now();
        let mut guard = self.last_gap_at.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = *guard {
            let gap_ms = now.saturating_duration_since(prev).as_millis();
            if gap_ms < MAX_TRACKED_GAP_MS {
                self.max_gap_ms.fetch_max(gap_ms as u32, Ordering::Relaxed);
            }
        }
        *guard = Some(now);
    }

    pub fn record_codec_in(&self, pts_ns: Option<u64>) {
        let Some(pts) = pts_ns else {
            return;
        };
        let mut guard = self.latency.lock().unwrap_or_else(|e| e.into_inner());
        if guard.pending.len() >= MAX_PENDING_CODEC_FRAMES {
            guard.pending.pop_front();
        }
        guard.pending.push_back((pts, Instant::now()));
    }

    pub fn record_codec_out(&self, pts_ns: Option<u64>) {
        let Some(pts) = pts_ns else {
            return;
        };
        let now = Instant::now();
        let mut guard = self.latency.lock().unwrap_or_else(|e| e.into_inner());
        let offset = guard.pts_offset_ns.unwrap_or(0);
        let mut matched_pos = guard
            .pending
            .iter()
            .position(|(p, _)| p.checked_add(offset) == Some(pts));

        if matched_pos.is_none() && guard.pts_offset_ns.is_none() {
            // GstVideoEncoder subclasses (such as NVENC) commonly shift output PTS by a large
            // constant min-PTS offset (e.g. +1000h = 3.6e15 ns). Disambiguate the true constant
            // shift even if frame 0 was dropped by intersecting candidate shifts across frames.
            if !guard.candidate_shifts.is_empty() {
                let mut confirmed: Option<(u64, usize)> = None;
                for &cand in &guard.candidate_shifts {
                    if let Some(pos) = guard
                        .pending
                        .iter()
                        .position(|(p, _)| p.checked_add(cand) == Some(pts))
                    {
                        confirmed = Some((cand, pos));
                        break;
                    }
                }
                if let Some((shift, pos)) = confirmed {
                    guard.pts_offset_ns = Some(shift);
                    guard.candidate_shifts.clear();
                    matched_pos = Some(pos);
                }
            }

            if matched_pos.is_none() {
                let cands: Vec<u64> = guard
                    .pending
                    .iter()
                    .filter_map(|(p, _)| pts.checked_sub(*p).filter(|&s| s >= 1_000_000_000))
                    .collect();
                if cands.len() == 1 && guard.pending.len() == 1 {
                    guard.pts_offset_ns = Some(cands[0]);
                    guard.candidate_shifts.clear();
                    matched_pos = Some(0);
                } else if !cands.is_empty() {
                    guard.candidate_shifts = cands;
                }
            }
        }

        if let Some(pos) = matched_pos {
            guard.consecutive_misses = 0;
            if guard.pts_offset_ns.is_none() {
                guard.pts_offset_ns = Some(0);
            }
            guard.candidate_shifts.clear();
            for _ in 0..pos {
                guard.pending.pop_front();
            }
            if let Some((_, started)) = guard.pending.pop_front() {
                let us = now
                    .saturating_duration_since(started)
                    .as_micros()
                    .min(u32::MAX as u128) as u32;
                guard.sum_us += us as u64;
                guard.samples += 1;
                guard.max_us = guard.max_us.max(us);
            }
        } else if guard.pts_offset_ns.is_some() {
            guard.consecutive_misses = guard.consecutive_misses.saturating_add(1);
            if guard.consecutive_misses >= 8 {
                guard.pts_offset_ns = None;
                guard.candidate_shifts.clear();
                guard.consecutive_misses = 0;
            }
        }
    }

    pub fn snapshot_and_reset(&self, window_ms: u32) -> WorkerStats {
        let stage_in_frames = self.stage_in_frames.swap(0, Ordering::Relaxed);
        let codec_in_frames = self.codec_in_frames.swap(0, Ordering::Relaxed);
        let codec_out_frames = self.codec_out_frames.swap(0, Ordering::Relaxed);
        let sink_frames = self.sink_frames.swap(0, Ordering::Relaxed);
        let drop_count = self.drop_count.swap(0, Ordering::Relaxed);
        let keyframes = self.keyframes.swap(0, Ordering::Relaxed);
        let bytes = self.bytes.swap(0, Ordering::Relaxed);
        let max_frame_bytes = self.max_frame_bytes.swap(0, Ordering::Relaxed);
        let max_gap_ms = self.max_gap_ms.swap(0, Ordering::Relaxed);
        let max_io_ms = self.max_io_ms.swap(0, Ordering::Relaxed);
        let ipc_queue_max = self.ipc_queue_max.swap(0, Ordering::Relaxed);

        let (codec_avg_ms_x10, codec_max_ms_x10) = {
            let mut guard = self.latency.lock().unwrap_or_else(|e| e.into_inner());
            let sum_us = std::mem::take(&mut guard.sum_us);
            let samples = std::mem::take(&mut guard.samples);
            let max_us = std::mem::take(&mut guard.max_us);
            let avg = if samples > 0 {
                (((sum_us / samples as u64) + 50) / 100) as u32
            } else {
                0
            };
            let max = (max_us + 50) / 100;
            (avg, max)
        };

        WorkerStats {
            is_tx: self.is_tx,
            window_ms,
            stage_in_frames,
            codec_in_frames,
            codec_out_frames,
            sink_frames,
            drop_count,
            keyframes,
            bytes,
            max_frame_bytes,
            codec_avg_ms_x10,
            codec_max_ms_x10,
            max_gap_ms,
            max_io_ms,
            ipc_queue_max,
        }
    }
}

fn buffer_pts_ns(info: &gst::PadProbeInfo<'_>) -> Option<u64> {
    match info.data {
        Some(gst::PadProbeData::Buffer(ref buf)) => buf.pts().map(|t| t.nseconds()),
        _ => None,
    }
}

fn attach_caps_log_probe(pad: &gst::Pad, label: &'static str) {
    let last_caps = std::sync::Mutex::new(None::<String>);
    pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        if let Some(gst::PadProbeData::Event(ev)) = info.data.as_ref()
            && let gst::EventView::Caps(caps_ev) = ev.view()
        {
            let rendered = caps_ev.caps().to_string();
            let should_log = match last_caps.lock() {
                Ok(mut guard) => {
                    if guard.as_deref() == Some(rendered.as_str()) {
                        false
                    } else {
                        *guard = Some(rendered.clone());
                        true
                    }
                }
                Err(_) => false,
            };
            if should_log {
                tracing::info!("{label} caps: {rendered}");
            }
        }
        gst::PadProbeReturn::Ok
    });
}

fn log_pipeline_caps(pipeline: &gst::Pipeline) {
    let mut parts = Vec::new();
    for (el_name, pad_name) in [
        ("src", "src"),
        ("pwsrc", "src"),
        ("capsrc", "src"),
        ("parse", "sink"),
        ("parse", "src"),
        ("enc", "sink"),
        ("enc", "src"),
        ("dec", "sink"),
        ("dec", "src"),
        ("vsink", "sink"),
        ("sink", "sink"),
    ] {
        if let Some(el) = pipeline.by_name(el_name)
            && let Some(pad) = el.static_pad(pad_name)
        {
            let caps_str = pad
                .current_caps()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "<none>".to_string());
            parts.push(format!("{el_name}.{pad_name}={caps_str}"));
        }
    }
    if !parts.is_empty() {
        tracing::warn!("pipeline pad caps at error: {}", parts.join(" | "));
    }
}

/// Attach TX pipeline pad probes on capture source (`pwsrc`/`capsrc`), encoder (`enc`), and parser (`parse`).
pub fn attach_tx_probes(pipeline: &gst::Pipeline, telemetry: &Arc<PipelineTelemetry>) {
    if let Some(cap) = pipeline
        .by_name("pwsrc")
        .or_else(|| pipeline.by_name("capsrc"))
    {
        if let Some(pad) = cap.static_pad("src") {
            let t = Arc::clone(telemetry);
            pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                t.stage_in_frames.fetch_add(1, Ordering::Relaxed);
                t.record_gap();
                gst::PadProbeReturn::Ok
            });
            attach_caps_log_probe(&pad, "TX capture.src");
        } else {
            tracing::debug!("TX probe: capture element `{}` missing `src` pad", cap.name());
        }
    } else {
        tracing::debug!("TX probe: neither `pwsrc` nor `capsrc` element found");
    }

    if let Some(enc) = pipeline.by_name("enc") {
        if let Some(pad) = enc.static_pad("sink") {
            let t = Arc::clone(telemetry);
            pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                t.codec_in_frames.fetch_add(1, Ordering::Relaxed);
                t.record_codec_in(buffer_pts_ns(info));
                gst::PadProbeReturn::Ok
            });
            attach_caps_log_probe(&pad, "TX enc.sink");
        } else {
            tracing::debug!("TX probe: `enc` missing `sink` pad");
        }

        if let Some(pad) = enc.static_pad("src") {
            let t = Arc::clone(telemetry);
            pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                t.codec_out_frames.fetch_add(1, Ordering::Relaxed);
                t.record_codec_out(buffer_pts_ns(info));
                gst::PadProbeReturn::Ok
            });
            attach_caps_log_probe(&pad, "TX enc.src");
        } else {
            tracing::debug!("TX probe: `enc` missing `src` pad");
        }
    } else {
        tracing::debug!("TX probe: `enc` element not found");
    }

    if let Some(parse) = pipeline.by_name("parse")
        && let Some(pad) = parse.static_pad("src")
    {
        attach_caps_log_probe(&pad, "TX parse.src");
    }
}

/// Attach RX pipeline pad probes on source (`src`), parser (`parse`), and decoder (`dec`).
pub fn attach_rx_probes(pipeline: &gst::Pipeline, telemetry: &Arc<PipelineTelemetry>) {
    if let Some(src) = pipeline.by_name("src")
        && let Some(pad) = src.static_pad("src")
    {
        attach_caps_log_probe(&pad, "RX src.src");
    }

    if let Some(parse) = pipeline.by_name("parse")
        && let Some(pad) = parse.static_pad("src")
    {
        attach_caps_log_probe(&pad, "RX parse.src");
    }

    if let Some(dec) = pipeline.by_name("dec") {
        if let Some(pad) = dec.static_pad("sink") {
            let t = Arc::clone(telemetry);
            pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                t.codec_in_frames.fetch_add(1, Ordering::Relaxed);
                t.record_codec_in(buffer_pts_ns(info));
                gst::PadProbeReturn::Ok
            });
            attach_caps_log_probe(&pad, "RX dec.sink");
        } else {
            tracing::debug!("RX probe: `dec` missing `sink` pad");
        }

        if let Some(pad) = dec.static_pad("src") {
            let t = Arc::clone(telemetry);
            pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                t.codec_out_frames.fetch_add(1, Ordering::Relaxed);
                t.record_codec_out(buffer_pts_ns(info));
                t.record_gap();
                gst::PadProbeReturn::Ok
            });
            attach_caps_log_probe(&pad, "RX dec.src");
        } else {
            tracing::debug!("RX probe: `dec` missing `src` pad");
        }
    } else {
        tracing::debug!("RX probe: `dec` element not found");
    }
}

/// Test-only helper for raw-video `appsink` pipelines without codec caps.
#[cfg(test)]
fn attach_raw_appsink_counted(
    pipeline: &gst::Pipeline,
    tx: mpsc::Sender<IpcMessage>,
) -> Result<(AppSink, Arc<AtomicU64>)> {
    attach_appsink_counted_with_telemetry(pipeline, None, tx, None)
}

/// Wire an `appsink` named `"sink"` with wire-format [`codec_caps`] and [`PipelineTelemetry`]
/// tracking, returning both the sink and an atomic counter of emitted frames.
pub fn attach_appsink_counted_telemetry(
    pipeline: &gst::Pipeline,
    codec: Codec,
    tx: mpsc::Sender<IpcMessage>,
    telemetry: Arc<PipelineTelemetry>,
) -> Result<(AppSink, Arc<AtomicU64>)> {
    attach_appsink_counted_with_telemetry(pipeline, Some(codec), tx, Some(telemetry))
}

fn attach_appsink_counted_with_telemetry(
    pipeline: &gst::Pipeline,
    codec: Option<Codec>,
    tx: mpsc::Sender<IpcMessage>,
    telemetry: Option<Arc<PipelineTelemetry>>,
) -> Result<(AppSink, Arc<AtomicU64>)> {
    let sink_el = pipeline
        .by_name("sink")
        .context("pipeline missing `appsink name=sink`")?;
    let appsink = sink_el
        .downcast::<AppSink>()
        .map_err(|_| anyhow::anyhow!("element `sink` is not an AppSink"))?;
    if let Some(codec) = codec {
        // Force the upstream parser (`h265parse`/`h264parse`/`av1parse`) to emit the exact
        // self-contained wire format expected by `get_appsrc` (Annex-B `byte-stream` for
        // H.264/HEVC, `obu-stream` for AV1). Without this, encoders that natively emit
        // container formats like `hvc1`/`avc` (e.g., macOS VideoToolbox) pass through
        // length-prefixed NALUs with out-of-band `codec_data` that is lost over QUIC.
        appsink.set_caps(Some(&codec_caps(codec)));
    }

    let frame_counter = Arc::new(AtomicU64::new(0));
    let counter_cb = Arc::clone(&frame_counter);
    appsink.set_callbacks(
        AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
                let map = buffer.map_readable().map_err(|_| gst::FlowError::Error)?;
                let pts_ns = buffer.pts().map(|t| t.nseconds()).unwrap_or(0);
                let is_kf = !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT);
                let flags = if is_kf { FRAME_FLAG_KEYFRAME } else { 0 };
                let frame_len = map.len();
                let sample_count = counter_cb.fetch_add(1, Ordering::Relaxed) + 1;
                if sample_count == 1 {
                    tracing::info!(
                        "TX appsink frame #{sample_count}: {frame_len} bytes, keyframe={is_kf}"
                    );
                } else if sample_count.is_multiple_of(120) {
                    tracing::debug!(
                        "TX appsink frame #{sample_count}: {frame_len} bytes, keyframe={is_kf}"
                    );
                }
                if let Some(ref t) = telemetry {
                    t.sink_frames.fetch_add(1, Ordering::Relaxed);
                    t.bytes.fetch_add(frame_len as u64, Ordering::Relaxed);
                    t.max_frame_bytes
                        .fetch_max(frame_len as u32, Ordering::Relaxed);
                    if is_kf {
                        t.keyframes.fetch_add(1, Ordering::Relaxed);
                    }
                }
                let msg = IpcMessage::VideoFrame {
                    pts_ns,
                    flags,
                    data: Bytes::copy_from_slice(map.as_slice()),
                };
                match tx.try_send(msg) {
                    Ok(()) => {
                        if let Some(ref t) = telemetry {
                            let q = IPC_QUEUE_CAPACITY
                                .saturating_sub(tx.capacity())
                                .max(1) as u16;
                            t.ipc_queue_max.fetch_max(q, Ordering::Relaxed);
                        }
                    }
                    Err(_) => {
                        if let Some(ref t) = telemetry {
                            t.drop_count.fetch_add(1, Ordering::Relaxed);
                            t.ipc_queue_max
                                .fetch_max(IPC_QUEUE_CAPACITY as u16, Ordering::Relaxed);
                        }
                    }
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );

    Ok((appsink, frame_counter))
}

/// Wire an `appsink` named `"sink"` with wire-format [`codec_caps`] and [`PipelineTelemetry`]
/// tracking.
pub fn attach_appsink_telemetry(
    pipeline: &gst::Pipeline,
    codec: Codec,
    tx: mpsc::Sender<IpcMessage>,
    telemetry: Arc<PipelineTelemetry>,
) -> Result<AppSink> {
    let (appsink, _) = attach_appsink_counted_telemetry(pipeline, codec, tx, telemetry)?;
    Ok(appsink)
}

/// Send an upstream `ForceKeyUnit` event on `appsink` so the encoder emits an IDR frame.
pub fn force_keyframe(appsink: &AppSink) {
    let ev = UpstreamForceKeyUnitEvent::builder().all_headers(true).build();
    let _ = appsink.send_event(ev);
}

/// Retrieve and configure `appsrc name=src` for low-latency live frame injection.
pub fn get_appsrc(pipeline: &gst::Pipeline, codec: Codec) -> Result<AppSrc> {
    let src_el = pipeline
        .by_name("src")
        .context("pipeline missing `appsrc name=src`")?;
    let appsrc = src_el
        .downcast::<AppSrc>()
        .map_err(|_| anyhow::anyhow!("element `src` is not an AppSrc"))?;
    appsrc.set_is_live(true);
    appsrc.set_format(gst::Format::Time);
    appsrc.set_do_timestamp(true);
    appsrc.set_caps(Some(&codec_caps(codec)));
    Ok(appsrc)
}

pub fn push_frame_to_appsrc(
    appsrc: &AppSrc,
    pts_ns: u64,
    data: &[u8],
) -> Result<(), gst::FlowError> {
    let mut buf = gst::Buffer::with_size(data.len()).map_err(|_| gst::FlowError::Error)?;
    {
        let buf_ref = buf.get_mut().ok_or(gst::FlowError::Error)?;
        buf_ref.set_pts(gst::ClockTime::from_nseconds(pts_ns));
        let mut map = buf_ref.map_writable().map_err(|_| gst::FlowError::Error)?;
        map.as_mut_slice().copy_from_slice(data);
    }
    appsrc.push_buffer(buf).map(|_| ())
}

/// Configuration for running a single GStreamer pipeline over an already-connected IPC pair.
pub struct PipelineRunOpts {
    pub appsink: Option<AppSink>,
    pub appsrc: Option<AppSrc>,
    pub out_rx: mpsc::Receiver<IpcMessage>,
    pub extra_stop_rx: Option<mpsc::UnboundedReceiver<()>>,
    pub tx_frame_counter: Option<Arc<AtomicU64>>,
    /// Optional adaptive bitrate controller updated dynamically on IPC path/quality changes.
    pub bitrate_controller: Option<AdaptiveBitrateController>,
    /// Optional stream-info notifications from `AdaptiveBitrateController` sent back over IPC.
    pub stream_info_rx: Option<mpsc::UnboundedReceiver<StreamInfo>>,
    /// If set, enter `State::Paused` and hold for this duration before entering `State::Playing`,
    /// while continuing to honor `Stop` and GStreamer bus errors.
    pub paused_settle: Option<Duration>,
    /// Optional 1-second pipeline telemetry collector reported over IPC.
    pub telemetry: Option<Arc<PipelineTelemetry>>,
}

async fn set_pipeline_state(
    pipeline: &gst::Pipeline,
    state: gst::State,
) -> std::result::Result<gst::StateChangeSuccess, gst::StateChangeError> {
    let p = pipeline.clone();
    match tokio::task::spawn_blocking(move || p.set_state(state)).await {
        Ok(res) => res,
        Err(_) => Err(gst::StateChangeError),
    }
}

async fn collect_bus_error_or_default(
    bus_err_rx: &mut mpsc::UnboundedReceiver<String>,
    fallback: String,
) -> String {
    match tokio::time::timeout(Duration::from_millis(100), bus_err_rx.recv()).await {
        Ok(Some(msg)) if !msg.is_empty() => msg,
        _ => fallback,
    }
}

fn tx_frames_count(counter: &Option<Arc<AtomicU64>>) -> u64 {
    counter
        .as_ref()
        .map(|c| c.load(Ordering::Relaxed))
        .unwrap_or(0)
}

/// Run a GStreamer pipeline against an already-connected IPC stream and return why it stopped.
/// Unlike [`run_ipc_pipeline_loop`], bus errors are returned to the caller instead of immediately
/// writing `IpcMessage::Error` so Linux TX can transparently retry transient portal startup races.
pub async fn run_pipeline_on_ipc<R, W>(
    reader: &mut IpcReader<R>,
    writer: &mut W,
    pipeline: gst::Pipeline,
    mut opts: PipelineRunOpts,
) -> Result<PipelineStopReason>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let bus = pipeline
        .bus()
        .ok_or_else(|| anyhow::anyhow!("pipeline has no GStreamer bus"))?;
    let bus_for_cleanup = bus.clone();

    struct PipelineCleanupGuard {
        pipeline: gst::Pipeline,
        bus: gst::Bus,
        armed: bool,
    }
    impl Drop for PipelineCleanupGuard {
        fn drop(&mut self) {
            if self.armed {
                self.bus.set_flushing(true);
                let p = self.pipeline.clone();
                std::thread::spawn(move || {
                    let _ = p.set_state(gst::State::Null);
                });
            }
        }
    }
    let mut cleanup_guard = PipelineCleanupGuard {
        pipeline: pipeline.clone(),
        bus: bus_for_cleanup.clone(),
        armed: true,
    };

    let (bus_err_tx, mut bus_err_rx) = mpsc::unbounded_channel::<String>();
    let bus_pipeline_weak = pipeline.downgrade();
    std::thread::spawn(move || {
        while let Some(msg) = bus.timed_pop(gst::ClockTime::NONE) {
            use gst::MessageView;
            match msg.view() {
                MessageView::Eos(..) => {
                    let _ = bus_err_tx.send(String::new());
                    break;
                }
                MessageView::Error(err) => {
                    if let Some(p) = bus_pipeline_weak.upgrade() {
                        log_pipeline_caps(&p);
                    }
                    let _ = bus_err_tx.send(format!(
                        "GStreamer error: {} ({})",
                        err.error(),
                        err.debug().as_deref().unwrap_or("")
                    ));
                    break;
                }
                _ => {}
            }
        }
    });

    let reason = async {
        if let Some(settle) = opts.paused_settle {
            if let Err(err) = set_pipeline_state(&pipeline, gst::State::Paused).await {
                let message = collect_bus_error_or_default(
                    &mut bus_err_rx,
                    format!("GStreamer failed entering Paused state: {err}"),
                )
                .await;
                return PipelineStopReason::Error {
                    message,
                    tx_frames_sent: tx_frames_count(&opts.tx_frame_counter),
                };
            }

            let deadline = tokio::time::Instant::now() + settle;
            loop {
                tokio::select! {
                    _ = tokio::time::sleep_until(deadline) => break,
                    ipc_res = reader.read_msg() => {
                        match ipc_res {
                            Ok(Some(IpcMessage::Stop)) | Ok(None) | Err(_) => {
                                return PipelineStopReason::Stopped;
                            }
                            Ok(Some(IpcMessage::RequestKeyframe)) => {
                                // Frame #1 after Playing is an IDR anyway; avoid disturbing Paused.
                            }
                            Ok(Some(IpcMessage::SetTransportPath(path))) => {
                                if let Some(ref ctrl) = opts.bitrate_controller {
                                    ctrl.update_transport_path(path, false);
                                }
                            }
                            Ok(Some(IpcMessage::SetQuality(preset))) => {
                                if let Some(ref ctrl) = opts.bitrate_controller {
                                    ctrl.update_quality(preset, false);
                                }
                            }
                            Ok(Some(_)) => {}
                        }
                    }
                    Some(err_msg) = bus_err_rx.recv() => {
                        if err_msg.is_empty() {
                            return PipelineStopReason::Eos;
                        }
                        return PipelineStopReason::Error {
                            message: err_msg,
                            tx_frames_sent: tx_frames_count(&opts.tx_frame_counter),
                        };
                    }
                    maybe_stop = async {
                        match opts.extra_stop_rx.as_mut() {
                            Some(rx) => rx.recv().await,
                            None => std::future::pending::<Option<()>>().await,
                        }
                    } => {
                        match maybe_stop {
                            Some(()) => {
                                let _ = write_ipc_msg(writer, &IpcMessage::ViewerClosed).await;
                                return PipelineStopReason::ViewerClosed;
                            }
                            None => {
                                opts.extra_stop_rx = None;
                            }
                        }
                    }
                }
            }
        }

        if let Err(err) = set_pipeline_state(&pipeline, gst::State::Playing).await {
            let message = collect_bus_error_or_default(
                &mut bus_err_rx,
                format!("GStreamer failed entering Playing state: {err}"),
            )
            .await;
            return PipelineStopReason::Error {
                message,
                tx_frames_sent: tx_frames_count(&opts.tx_frame_counter),
            };
        }

        let mut rx_frames: u64 = 0;
        let mut stats_interval = tokio::time::interval(Duration::from_secs(1));
        stats_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        stats_interval.tick().await;
        let mut last_stats_tick = tokio::time::Instant::now();

        loop {
            tokio::select! {
                maybe_out = opts.out_rx.recv() => {
                    match maybe_out {
                        Some(msg) => {
                            let is_video = matches!(msg, IpcMessage::VideoFrame { .. });
                            let t0 = Instant::now();
                            let write_res = write_ipc_msg(writer, &msg).await;
                            if is_video && let Some(ref telemetry) = opts.telemetry {
                                let io_ms = t0.elapsed().as_millis().min(u32::MAX as u128) as u32;
                                telemetry.max_io_ms.fetch_max(io_ms, Ordering::Relaxed);
                            }
                            if write_res.is_err() {
                                return PipelineStopReason::Stopped;
                            }
                        }
                        None => return PipelineStopReason::Stopped,
                    }
                }
                _ = stats_interval.tick(), if opts.telemetry.is_some() => {
                    if let Some(ref telemetry) = opts.telemetry {
                        let now = tokio::time::Instant::now();
                        let window_ms = now
                            .saturating_duration_since(last_stats_tick)
                            .as_millis()
                            .clamp(1, u32::MAX as u128) as u32;
                        last_stats_tick = now;
                        let stats = telemetry.snapshot_and_reset(window_ms);
                        let has_activity = stats.stage_in_frames > 0
                            || stats.codec_in_frames > 0
                            || stats.codec_out_frames > 0
                            || stats.sink_frames > 0
                            || stats.drop_count > 0;
                        if has_activity {
                            let kbps = (stats.bytes as f64 * 8.0) / (stats.window_ms as f64);
                            let max_kb = stats.max_frame_bytes as f64 / 1024.0;
                            let avg_ms = stats.codec_avg_ms_x10 as f64 / 10.0;
                            let max_ms = stats.codec_max_ms_x10 as f64 / 10.0;
                            if stats.is_tx {
                                tracing::info!(
                                    "TX worker 1s: cap={} enc_in={} enc_out={} sink={} ipc_drop={} enc_ms=avg{:.1}/max{:.1} cap_gap_max={}ms ipc_qmax={}/32 ipc_wmax={}ms kbps={:.0} max_kb={:.1} kf={}",
                                    stats.stage_in_frames,
                                    stats.codec_in_frames,
                                    stats.codec_out_frames,
                                    stats.sink_frames,
                                    stats.drop_count,
                                    avg_ms,
                                    max_ms,
                                    stats.max_gap_ms,
                                    stats.ipc_queue_max,
                                    stats.max_io_ms,
                                    kbps,
                                    max_kb,
                                    stats.keyframes,
                                );
                            } else {
                                tracing::info!(
                                    "RX worker 1s: in={} dec_in={} dec_out={} push_ok={} push_err={} dec_ms=avg{:.1}/max{:.1} dec_gap_max={}ms push_max={}ms kbps={:.0} max_kb={:.1} kf={}",
                                    stats.stage_in_frames,
                                    stats.codec_in_frames,
                                    stats.codec_out_frames,
                                    stats.sink_frames,
                                    stats.drop_count,
                                    avg_ms,
                                    max_ms,
                                    stats.max_gap_ms,
                                    stats.max_io_ms,
                                    kbps,
                                    max_kb,
                                    stats.keyframes,
                                );
                            }
                            if write_ipc_msg(writer, &IpcMessage::WorkerStats(stats))
                                .await
                                .is_err()
                            {
                                return PipelineStopReason::Stopped;
                            }
                        }
                    }
                }
                maybe_info = async {
                    match opts.stream_info_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending::<Option<StreamInfo>>().await,
                    }
                } => {
                    match maybe_info {
                        Some(info) => {
                            if write_ipc_msg(writer, &IpcMessage::StreamInfo(info)).await.is_err() {
                                return PipelineStopReason::Stopped;
                            }
                        }
                        None => {
                            opts.stream_info_rx = None;
                        }
                    }
                }
                ipc_res = reader.read_msg() => {
                    match ipc_res {
                        Ok(Some(IpcMessage::Stop)) | Ok(None) | Err(_) => {
                            return PipelineStopReason::Stopped;
                        }
                        Ok(Some(IpcMessage::RequestKeyframe)) => {
                            if let Some(ref sink) = opts.appsink {
                                force_keyframe(sink);
                            }
                        }
                        Ok(Some(IpcMessage::SetTransportPath(path))) => {
                            if let Some(ref ctrl) = opts.bitrate_controller {
                                ctrl.update_transport_path(path, true);
                            }
                        }
                        Ok(Some(IpcMessage::SetQuality(preset))) => {
                            if let Some(ref ctrl) = opts.bitrate_controller {
                                ctrl.update_quality(preset, true);
                            }
                        }
                        Ok(Some(IpcMessage::VideoFrame { pts_ns, flags, data })) => {
                            if let Some(ref src) = opts.appsrc {
                                rx_frames += 1;
                                let is_kf = (flags & FRAME_FLAG_KEYFRAME) != 0;
                                if rx_frames == 1 {
                                    tracing::info!(
                                        "RX appsrc frame #{rx_frames}: {} bytes, keyframe={is_kf}",
                                        data.len(),
                                    );
                                } else if rx_frames.is_multiple_of(120) {
                                    tracing::debug!(
                                        "RX appsrc frame #{rx_frames}: {} bytes, keyframe={is_kf}",
                                        data.len(),
                                    );
                                }
                                if let Some(ref telemetry) = opts.telemetry {
                                    telemetry.stage_in_frames.fetch_add(1, Ordering::Relaxed);
                                    telemetry.bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
                                    telemetry
                                        .max_frame_bytes
                                        .fetch_max(data.len() as u32, Ordering::Relaxed);
                                    if is_kf {
                                        telemetry.keyframes.fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                                let t0 = Instant::now();
                                let push_res = push_frame_to_appsrc(src, pts_ns, &data);
                                let io_ms = t0.elapsed().as_millis().min(u32::MAX as u128) as u32;
                                if let Some(ref telemetry) = opts.telemetry {
                                    telemetry.max_io_ms.fetch_max(io_ms, Ordering::Relaxed);
                                    match push_res {
                                        Ok(()) => {
                                            telemetry.sink_frames.fetch_add(1, Ordering::Relaxed);
                                        }
                                        Err(err) => {
                                            telemetry.drop_count.fetch_add(1, Ordering::Relaxed);
                                            tracing::warn!("RX appsrc.push_buffer error: {err:?}");
                                        }
                                    }
                                } else if let Err(err) = push_res {
                                    tracing::warn!("RX appsrc.push_buffer error: {err:?}");
                                }
                            }
                        }
                        Ok(Some(_)) => {}
                    }
                }
                Some(err_msg) = bus_err_rx.recv() => {
                    if err_msg.is_empty() {
                        return PipelineStopReason::Eos;
                    }
                    return PipelineStopReason::Error {
                        message: err_msg,
                        tx_frames_sent: tx_frames_count(&opts.tx_frame_counter),
                    };
                }
                maybe_stop = async {
                    match opts.extra_stop_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending::<Option<()>>().await,
                    }
                } => {
                    match maybe_stop {
                        Some(()) => {
                            let _ = write_ipc_msg(writer, &IpcMessage::ViewerClosed).await;
                            return PipelineStopReason::ViewerClosed;
                        }
                        None => {
                            opts.extra_stop_rx = None;
                        }
                    }
                }
            }
        }
    }
    .await;

    cleanup_guard.armed = false;
    let _ = set_pipeline_state(&pipeline, gst::State::Null).await;
    bus_for_cleanup.set_flushing(true);
    Ok(reason)
}

/// Connect to the worker IPC endpoint (UDS on Unix, Named Pipe on Windows) and run the
/// shared IPC + GStreamer bus loop for TX or RX pipelines.
#[allow(dead_code)]
#[allow(clippy::too_many_arguments)]
pub async fn run_ipc_pipeline_loop(
    socket_path: &PathBuf,
    pipeline: gst::Pipeline,
    appsink: Option<AppSink>,
    appsrc: Option<AppSrc>,
    out_rx: mpsc::Receiver<IpcMessage>,
    extra_stop_rx: Option<mpsc::UnboundedReceiver<()>>,
    bitrate_controller: Option<AdaptiveBitrateController>,
    stream_info_rx: Option<mpsc::UnboundedReceiver<StreamInfo>>,
) -> Result<()> {
    run_ipc_pipeline_loop_with_telemetry(
        socket_path,
        pipeline,
        appsink,
        appsrc,
        out_rx,
        extra_stop_rx,
        bitrate_controller,
        stream_info_rx,
        None,
    )
    .await
}

/// Connect to the worker IPC endpoint (UDS on Unix, Named Pipe on Windows) and run the
/// shared IPC + GStreamer bus loop for TX or RX pipelines with optional [`PipelineTelemetry`].
#[allow(clippy::too_many_arguments)]
pub async fn run_ipc_pipeline_loop_with_telemetry(
    socket_path: &PathBuf,
    pipeline: gst::Pipeline,
    appsink: Option<AppSink>,
    appsrc: Option<AppSrc>,
    out_rx: mpsc::Receiver<IpcMessage>,
    extra_stop_rx: Option<mpsc::UnboundedReceiver<()>>,
    bitrate_controller: Option<AdaptiveBitrateController>,
    stream_info_rx: Option<mpsc::UnboundedReceiver<StreamInfo>>,
    telemetry: Option<Arc<PipelineTelemetry>>,
) -> Result<()> {
    #[cfg(unix)]
    let (reader, mut writer) = {
        let stream = UnixStream::connect(socket_path)
            .await
            .with_context(|| format!("failed to connect to UDS {}", socket_path.display()))?;
        stream.into_split()
    };

    #[cfg(windows)]
    let (reader, mut writer) = {
        let client = connect_named_pipe(socket_path).await?;
        tokio::io::split(client)
    };

    let mut ipc_reader = IpcReader::new(reader);
    let reason = run_pipeline_on_ipc(
        &mut ipc_reader,
        &mut writer,
        pipeline,
        PipelineRunOpts {
            appsink,
            appsrc,
            out_rx,
            extra_stop_rx,
            tx_frame_counter: None,
            bitrate_controller,
            stream_info_rx,
            paused_settle: None,
            telemetry,
        },
    )
    .await?;

    if let PipelineStopReason::Error { message, .. } = reason {
        tracing::error!("{message}");
        let _ = write_ipc_msg(&mut writer, &IpcMessage::Error(message)).await;
    }
    Ok(())
}

#[cfg(windows)]
async fn connect_named_pipe(
    pipe_path: &PathBuf,
) -> Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    const ERROR_PIPE_BUSY: i32 = 231;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        match ClientOptions::new().open(pipe_path) {
            Ok(client) => return Ok(client),
            Err(e)
                if (e.raw_os_error() == Some(ERROR_PIPE_BUSY)
                    || e.kind() == std::io::ErrorKind::NotFound)
                    && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("failed to connect to named pipe {}", pipe_path.display())
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gander_core::ipc::read_ipc_msg;

    #[test]
    fn force_keyframe_sends_upstream_on_appsink() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        gst::init().unwrap();
        let pipeline = gst::parse::launch("videotestsrc name=src num-buffers=5 ! appsink name=sink")
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
        let src = pipeline.by_name("src").unwrap();
        let sink = pipeline
            .by_name("sink")
            .unwrap()
            .downcast::<AppSink>()
            .unwrap();

        let saw_upstream = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&saw_upstream);
        src.static_pad("src")
            .unwrap()
            .add_probe(gst::PadProbeType::EVENT_UPSTREAM, move |_, info| {
                if let Some(gst::PadProbeData::Event(ref ev)) = info.data
                    && ev.type_() == gst::EventType::CustomUpstream
                {
                    flag.store(true, Ordering::Relaxed);
                }
                gst::PadProbeReturn::Ok
            });

        pipeline.set_state(gst::State::Playing).unwrap();
        let _ = pipeline.state(gst::ClockTime::from_mseconds(500));
        force_keyframe(&sink);
        assert!(
            saw_upstream.load(Ordering::Relaxed),
            "ForceKeyUnit event should travel upstream from appsink to source"
        );
        let _ = pipeline.set_state(gst::State::Null);
    }

    #[test]
    fn rx_appsrc_to_parser_accepts_hevc_without_unfixed_caps_error() {
        gst::init().unwrap();
        let pipeline = gst::parse::launch("appsrc name=src ! h265parse ! fakesink sync=false")
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
        let appsrc = get_appsrc(&pipeline, Codec::Hevc).unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();

        // Minimal HEVC Annex-B AUD/VPS-like byte-stream buffer to exercise caps negotiation.
        push_frame_to_appsrc(&appsrc, 0, &[0x00, 0x00, 0x00, 0x01, 0x46, 0x01, 0x50]).unwrap();
        let _ = appsrc.end_of_stream();

        let bus = pipeline.bus().unwrap();
        while let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(500)) {
            use gst::MessageView;
            match msg.view() {
                MessageView::Error(err) => {
                    panic!(
                        "unexpected GStreamer error on RX appsrc->h265parse: {} ({:?})",
                        err.error(),
                        err.debug()
                    );
                }
                MessageView::Eos(..) => break,
                _ => {}
            }
        }
        let _ = pipeline.set_state(gst::State::Null);
    }

    #[tokio::test]
    async fn paused_settle_waits_full_duration_despite_request_keyframe_then_streams() {
        gst::init().unwrap();
        let (peer_stream, worker_stream) = tokio::io::duplex(64 * 1024);
        let (mut peer_reader, mut peer_writer) = tokio::io::split(peer_stream);
        let (worker_reader, mut worker_writer) = tokio::io::split(worker_stream);

        let pipeline = gst::parse::launch(
            "videotestsrc is-live=true ! video/x-raw,width=160,height=120,framerate=60/1 ! \
             appsink name=sink sync=false drop=true max-buffers=4",
        )
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let (tx, rx) = mpsc::channel(8);
        let (appsink, counter) = attach_raw_appsink_counted(&pipeline, tx).unwrap();

        let settle = Duration::from_millis(120);
        let started = tokio::time::Instant::now();

        let worker_task = tokio::spawn(async move {
            let mut worker_reader = IpcReader::new(worker_reader);
            run_pipeline_on_ipc(
                &mut worker_reader,
                &mut worker_writer,
                pipeline,
                PipelineRunOpts {
                    appsink: Some(appsink),
                    appsrc: None,
                    out_rx: rx,
                    extra_stop_rx: None,
                    tx_frame_counter: Some(counter),
                    bitrate_controller: None,
                    stream_info_rx: None,
                    paused_settle: Some(settle),
                    telemetry: None,
                },
            )
            .await
            .unwrap()
        });

        // Simulate peer immediately sending RequestKeyframe during the Paused settle window.
        write_ipc_msg(&mut peer_writer, &IpcMessage::RequestKeyframe)
            .await
            .unwrap();

        let first = tokio::time::timeout(Duration::from_secs(3), read_ipc_msg(&mut peer_reader))
            .await
            .expect("timed out waiting for first frame")
            .unwrap();
        let elapsed = started.elapsed();

        assert!(
            matches!(first, Some(IpcMessage::VideoFrame { .. })),
            "expected VideoFrame after paused settle, got {first:?}"
        );
        assert!(
            elapsed >= Duration::from_millis(100),
            "first frame arrived too early ({elapsed:?}); RequestKeyframe must not cut paused_settle short"
        );

        write_ipc_msg(&mut peer_writer, &IpcMessage::Stop)
            .await
            .unwrap();
        let reason = tokio::time::timeout(Duration::from_secs(2), worker_task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reason, PipelineStopReason::Stopped);
    }

    #[tokio::test]
    async fn paused_settle_exits_immediately_on_stop() {
        gst::init().unwrap();
        let (peer_stream, worker_stream) = tokio::io::duplex(64 * 1024);
        let (_peer_reader, mut peer_writer) = tokio::io::split(peer_stream);
        let (worker_reader, mut worker_writer) = tokio::io::split(worker_stream);

        let pipeline = gst::parse::launch(
            "videotestsrc is-live=true ! video/x-raw,width=160,height=120,framerate=60/1 ! \
             appsink name=sink sync=false drop=true max-buffers=4",
        )
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let (tx, rx) = mpsc::channel(8);
        let (appsink, counter) = attach_raw_appsink_counted(&pipeline, tx).unwrap();

        let started = tokio::time::Instant::now();
        let worker_task = tokio::spawn(async move {
            let mut worker_reader = IpcReader::new(worker_reader);
            run_pipeline_on_ipc(
                &mut worker_reader,
                &mut worker_writer,
                pipeline,
                PipelineRunOpts {
                    appsink: Some(appsink),
                    appsrc: None,
                    out_rx: rx,
                    extra_stop_rx: None,
                    tx_frame_counter: Some(counter),
                    bitrate_controller: None,
                    stream_info_rx: None,
                    paused_settle: Some(Duration::from_secs(5)),
                    telemetry: None,
                },
            )
            .await
            .unwrap()
        });

        tokio::time::sleep(Duration::from_millis(30)).await;
        write_ipc_msg(&mut peer_writer, &IpcMessage::Stop)
            .await
            .unwrap();

        let reason = tokio::time::timeout(Duration::from_secs(1), worker_task)
            .await
            .expect("worker did not stop promptly during paused_settle")
            .unwrap();
        assert_eq!(reason, PipelineStopReason::Stopped);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "Stop should interrupt paused_settle immediately"
        );
    }

    #[tokio::test]
    async fn adaptive_bitrate_controller_scales_on_caps_and_updates_live_over_ipc() {
        gst::init().unwrap();
        let Some(sw_enc) = pick_sw_h264_encoder() else {
            return;
        };
        let enc_desc = if sw_enc == "x264enc" {
            "x264enc name=enc speed-preset=ultrafast tune=zerolatency bframes=0 bitrate=1000"
        } else {
            "openh264enc name=enc bitrate=1000000 complexity=low"
        };
        let pipeline = gst::parse::launch(&format!(
            "videotestsrc is-live=true ! video/x-raw,width=1280,height=720,framerate=24/1 ! \
             videoconvert ! {enc_desc} ! h264parse ! appsink name=sink sync=false drop=true max-buffers=4"
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();

        let (ctrl, info_rx) = AdaptiveBitrateController::attach(
            &pipeline,
            CodecChoice::sw(Codec::H264),
            24,
            TransportPath::DirectP2p,
            QualityPreset::Auto,
            "sw".into(),
        )
        .expect("controller should attach to `enc`");

        let (peer_stream, worker_stream) = tokio::io::duplex(256 * 1024);
        let (mut peer_reader, mut peer_writer) = tokio::io::split(peer_stream);
        let (worker_reader, mut worker_writer) = tokio::io::split(worker_stream);
        let (tx, rx) = mpsc::channel(16);
        let telemetry = Arc::new(PipelineTelemetry::new_tx());
        let appsink = attach_appsink_telemetry(&pipeline, Codec::H264, tx, telemetry).unwrap();
        let enc_el = pipeline.by_name("enc").unwrap();

        let worker_task = tokio::spawn(async move {
            let mut worker_reader = IpcReader::new(worker_reader);
            run_pipeline_on_ipc(
                &mut worker_reader,
                &mut worker_writer,
                pipeline,
                PipelineRunOpts {
                    appsink: Some(appsink),
                    appsrc: None,
                    out_rx: rx,
                    extra_stop_rx: None,
                    tx_frame_counter: None,
                    bitrate_controller: Some(ctrl),
                    stream_info_rx: Some(info_rx),
                    paused_settle: None,
                    telemetry: None,
                },
            )
            .await
            .unwrap()
        });

        let expected_p2p = compute_bitrate(BitrateInput {
            width: 1280,
            height: 720,
            fps: 24,
            codec: CodecChoice::sw(Codec::H264),
            path: TransportPath::DirectP2p,
            quality: QualityPreset::Auto,
        });

        // Wait for initial StreamInfo emitted by the CAPS probe.
        let initial_info = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match read_ipc_msg(&mut peer_reader).await.unwrap() {
                    Some(IpcMessage::StreamInfo(info)) => return info,
                    Some(_) => continue,
                    None => panic!("IPC closed before StreamInfo"),
                }
            }
        })
        .await
        .expect("timed out waiting for initial StreamInfo");

        assert_eq!(initial_info.width, 1280);
        assert_eq!(initial_info.height, 720);
        assert_eq!(initial_info.fps, 24);
        assert_eq!(initial_info.target_bitrate_kbps, expected_p2p.target_kbps);

        // Send live QualityPreset::Low and verify encoder bitrate updates dynamically.
        write_ipc_msg(&mut peer_writer, &IpcMessage::SetQuality(QualityPreset::Low))
            .await
            .unwrap();
        let expected_low = compute_bitrate(BitrateInput {
            width: 1280,
            height: 720,
            fps: 24,
            codec: CodecChoice::sw(Codec::H264),
            path: TransportPath::DirectP2p,
            quality: QualityPreset::Low,
        });

        let low_info = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match read_ipc_msg(&mut peer_reader).await.unwrap() {
                    Some(IpcMessage::StreamInfo(info))
                        if info.quality == QualityPreset::Low =>
                    {
                        return info;
                    }
                    Some(_) => continue,
                    None => panic!("IPC closed before Low StreamInfo"),
                }
            }
        })
        .await
        .expect("timed out waiting for Low StreamInfo");

        assert_eq!(low_info.target_bitrate_kbps, expected_low.target_kbps);
        if sw_enc == "x264enc" {
            assert_eq!(enc_el.property::<u32>("bitrate"), expected_low.target_kbps);
        }

        write_ipc_msg(&mut peer_writer, &IpcMessage::Stop)
            .await
            .unwrap();
        let reason = tokio::time::timeout(Duration::from_secs(2), worker_task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reason, PipelineStopReason::Stopped);
    }

    #[test]
    fn variable_framerate_caps_fall_back_to_configured_fps() {
        gst::init().unwrap();
        let Some(sw_enc) = pick_sw_h264_encoder() else {
            return;
        };
        let enc_desc = if sw_enc == "x264enc" {
            "x264enc name=enc speed-preset=ultrafast tune=zerolatency bframes=0 bitrate=1000"
        } else {
            "openh264enc name=enc bitrate=1000000 complexity=low"
        };
        let pipeline = gst::parse::launch(&format!(
            "appsrc name=src ! videoconvert ! {enc_desc} ! fakesink sync=false"
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();

        let (_ctrl, mut info_rx) = AdaptiveBitrateController::attach(
            &pipeline,
            CodecChoice::sw(Codec::H264),
            30,
            TransportPath::DirectP2p,
            QualityPreset::Auto,
            "sw".into(),
        )
        .unwrap();

        let src = pipeline
            .by_name("src")
            .unwrap()
            .downcast::<AppSrc>()
            .unwrap();
        let caps = gst::Caps::builder("video/x-raw")
            .field("format", "I420")
            .field("width", 640i32)
            .field("height", 360i32)
            .field("framerate", gst::Fraction::new(0, 1))
            .build();
        src.set_caps(Some(&caps));
        pipeline.set_state(gst::State::Playing).unwrap();
        let buf = gst::Buffer::with_size(640 * 360 * 3 / 2).unwrap();
        let _ = src.push_buffer(buf);
        let _ = src.end_of_stream();

        let info = info_rx
            .blocking_recv()
            .expect("expected StreamInfo on 0/1 framerate caps");
        assert_eq!(info.width, 640);
        assert_eq!(info.height, 360);
        assert_eq!(info.fps, 30);

        let _ = pipeline.set_state(gst::State::Null);
    }

    #[test]
    fn pipeline_telemetry_tracks_latency_drops_and_resets() {
        let t = PipelineTelemetry::new_tx();
        t.stage_in_frames.fetch_add(10, Ordering::Relaxed);
        t.codec_in_frames.fetch_add(10, Ordering::Relaxed);
        t.codec_out_frames.fetch_add(8, Ordering::Relaxed);
        t.sink_frames.fetch_add(7, Ordering::Relaxed);
        t.drop_count.fetch_add(1, Ordering::Relaxed);
        t.keyframes.fetch_add(2, Ordering::Relaxed);
        t.bytes.fetch_add(50_000, Ordering::Relaxed);
        t.max_frame_bytes.fetch_max(12_345, Ordering::Relaxed);
        t.max_gap_ms.fetch_max(42, Ordering::Relaxed);
        t.max_io_ms.fetch_max(7, Ordering::Relaxed);
        t.ipc_queue_max.fetch_max(5, Ordering::Relaxed);

        // Simulate dropped frame pts=100 before matched pts=200.
        t.record_codec_in(Some(100));
        t.record_codec_in(Some(200));
        std::thread::sleep(Duration::from_millis(2));
        t.record_codec_out(Some(200));
        // Unmatched pts should not panic or corrupt state.
        t.record_codec_out(Some(999));

        let stats = t.snapshot_and_reset(1000);
        assert!(stats.is_tx);
        assert_eq!(stats.window_ms, 1000);
        assert_eq!(stats.stage_in_frames, 10);
        assert_eq!(stats.codec_in_frames, 10);
        assert_eq!(stats.codec_out_frames, 8);
        assert_eq!(stats.sink_frames, 7);
        assert_eq!(stats.drop_count, 1);
        assert_eq!(stats.keyframes, 2);
        assert_eq!(stats.bytes, 50_000);
        assert_eq!(stats.max_frame_bytes, 12_345);
        assert_eq!(stats.max_gap_ms, 42);
        assert_eq!(stats.max_io_ms, 7);
        assert_eq!(stats.ipc_queue_max, 5);
        assert!(stats.codec_avg_ms_x10 >= 10);
        assert!(stats.codec_max_ms_x10 >= stats.codec_avg_ms_x10);

        // Second snapshot must be zeroed.
        let empty = t.snapshot_and_reset(1000);
        assert_eq!(empty.stage_in_frames, 0);
        assert_eq!(empty.bytes, 0);
        assert_eq!(empty.codec_avg_ms_x10, 0);
        assert_eq!(empty.codec_max_ms_x10, 0);
    }

    #[test]
    fn pipeline_telemetry_tracks_latency_across_constant_encoder_pts_shift() {
        const SHIFT_1000H_NS: u64 = 3_600_000_000_000_000;
        let t = PipelineTelemetry::new_tx();
        t.record_codec_in(Some(0));
        std::thread::sleep(Duration::from_millis(2));
        t.record_codec_out(Some(SHIFT_1000H_NS));

        // Second frame with a skipped intermediate frame still matches exact shifted PTS.
        t.record_codec_in(Some(16_666_666));
        t.record_codec_in(Some(33_333_333));
        std::thread::sleep(Duration::from_millis(2));
        t.record_codec_out(Some(SHIFT_1000H_NS + 33_333_333));

        let stats = t.snapshot_and_reset(1000);
        assert!(stats.codec_avg_ms_x10 >= 10);
        assert!(stats.codec_max_ms_x10 >= stats.codec_avg_ms_x10);
    }

    #[test]
    fn pipeline_telemetry_recovers_constant_pts_shift_when_frame_zero_is_dropped() {
        const SHIFT_1000H_NS: u64 = 3_600_000_000_000_000;
        let t = PipelineTelemetry::new_tx();
        // Frame 0 (pts=0) is enqueued and dropped by the encoder before any output arrives.
        t.record_codec_in(Some(0));
        t.record_codec_in(Some(16_666_666));
        t.record_codec_in(Some(33_333_333));
        std::thread::sleep(Duration::from_millis(2));
        // First output corresponds to frame 1 (frame 0 was dropped).
        t.record_codec_out(Some(SHIFT_1000H_NS + 16_666_666));
        // Second output corresponds to frame 2, disambiguating the true constant shift.
        t.record_codec_out(Some(SHIFT_1000H_NS + 33_333_333));

        let stats = t.snapshot_and_reset(1000);
        assert!(
            stats.codec_avg_ms_x10 >= 10,
            "expected latency matching to recover after dropped frame 0, got {}",
            stats.codec_avg_ms_x10
        );
    }

    #[test]
    fn hw_rate_control_and_bitrate_configure_nvenc_properties_when_available() {
        gst::init().unwrap();
        let Ok(enc) = gst::ElementFactory::make("nvd3d11h265enc").build() else {
            return;
        };
        let rc = configure_hw_rate_control(&enc, 60);
        assert_eq!(rc, "vbr");
        assert!(enc.property::<bool>("zerolatency"));
        assert!(enc.property::<bool>("repeat-sequence-header"));
        assert_eq!(enc.property::<i32>("gop-size"), 120);

        let plan = BitratePlan {
            target_kbps: 22_600,
            max_kbps: 28_300,
        };
        assert!(apply_encoder_bitrate(&enc, plan, false));
        assert_eq!(enc.property::<u32>("bitrate"), 22_600);
        assert_eq!(enc.property::<u32>("max-bitrate"), 28_300);
        assert_eq!(enc.property::<u32>("vbv-buffer-size"), 22_600 / 6);

        // PLAYING-mutable update should also succeed cleanly.
        let low_plan = BitratePlan {
            target_kbps: 11_300,
            max_kbps: 14_100,
        };
        assert!(apply_encoder_bitrate(&enc, low_plan, true));
        assert_eq!(enc.property::<u32>("bitrate"), 11_300);
        assert_eq!(enc.property::<u32>("max-bitrate"), 14_100);
        assert_eq!(enc.property::<u32>("vbv-buffer-size"), 11_300 / 6);
    }

    #[test]
    fn sw_decoder_element_formats_avdec_with_threads_and_prefers_it() {
        assert_eq!(
            format_sw_decoder_element("avdec_h264", 4),
            "avdec_h264 max-threads=4"
        );
        assert_eq!(
            format_sw_decoder_element("avdec_h264", 8),
            "avdec_h264 max-threads=8"
        );
        assert_eq!(format_sw_decoder_element("openh264dec", 8), "openh264dec");
        gst::init().unwrap();
        if crate::probe::has_element("avdec_h264") {
            assert_eq!(pick_sw_h264_decoder(), Some("avdec_h264"));
            assert_eq!(sw_decoder_element(4).unwrap(), "avdec_h264 max-threads=4");
        }
    }

    fn has_annex_b_start_code(data: &[u8]) -> bool {
        data.starts_with(&[0x00, 0x00, 0x00, 0x01]) || data.starts_with(&[0x00, 0x00, 0x01])
    }

    /// Check that an AV1 `obu-stream` access unit begins with a valid OBU header
    /// (`obu_forbidden_bit == 0`, `obu_has_size_field == 1`, and a non-zero `obu_type`).
    fn has_av1_obu_stream_header(data: &[u8]) -> bool {
        let Some(&hdr) = data.first() else {
            return false;
        };
        let forbidden = (hdr & 0x80) != 0;
        let obu_type = (hdr >> 3) & 0x0f;
        let has_size_field = (hdr & 0x02) != 0;
        !forbidden && obu_type != 0 && has_size_field
    }

    fn wait_for_pipeline_eos(pipeline: &gst::Pipeline, timeout: Duration, label: &str) {
        let bus = pipeline.bus().expect("pipeline missing GStreamer bus");
        let gst_timeout = gst::ClockTime::from_nseconds(timeout.as_nanos() as u64);
        let mut got_eos = false;
        while let Some(msg) = bus.timed_pop(gst_timeout) {
            match msg.view() {
                gst::MessageView::Eos(..) => {
                    got_eos = true;
                    break;
                }
                gst::MessageView::Error(err) => {
                    let _ = pipeline.set_state(gst::State::Null);
                    panic!("{label} failed: {} ({:?})", err.error(), err.debug());
                }
                _ => {}
            }
        }
        let _ = pipeline.set_state(gst::State::Null);
        assert!(got_eos, "{label} timed out after {timeout:?} before EOS");
    }

    fn capture_tx_wire_frames(tx_str: &str, codec: Codec, label: &str) -> Vec<(u64, Bytes)> {
        let tx_pipeline = gst::parse::launch(tx_str)
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
        if let Some(parse_el) = tx_pipeline.by_name("parse") {
            set_i32_prop_if_matching(&parse_el, "config-interval", -1);
        }
        let (tx, mut rx) = mpsc::channel(32);
        let telemetry = Arc::new(PipelineTelemetry::new_tx());
        let _appsink = attach_appsink_telemetry(&tx_pipeline, codec, tx, telemetry).unwrap();

        tx_pipeline.set_state(gst::State::Playing).unwrap();
        wait_for_pipeline_eos(&tx_pipeline, Duration::from_secs(5), label);

        let mut frames = Vec::new();
        while let Ok(IpcMessage::VideoFrame { pts_ns, data, .. }) = rx.try_recv() {
            frames.push((pts_ns, data));
        }
        frames
    }

    fn assert_rx_decodes_wire_frames(codec: Codec, dec: &str, frames: &[(u64, Bytes)]) {
        let parse = parser_element(codec);
        let rx_str = format!("appsrc name=src ! {parse} ! {dec} name=dec ! fakesink sync=false");
        let rx_pipeline = gst::parse::launch(&rx_str)
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
        let rx_telemetry = Arc::new(PipelineTelemetry::new_rx());
        attach_rx_probes(&rx_pipeline, &rx_telemetry);
        let appsrc = get_appsrc(&rx_pipeline, codec).unwrap();

        rx_pipeline.set_state(gst::State::Playing).unwrap();
        for (pts_ns, data) in frames {
            push_frame_to_appsrc(&appsrc, *pts_ns, data).unwrap();
        }
        let _ = appsrc.end_of_stream();

        wait_for_pipeline_eos(
            &rx_pipeline,
            Duration::from_secs(5),
            &format!("RX {codec} decode ({dec})"),
        );
        assert!(
            rx_telemetry.codec_out_frames.load(Ordering::Relaxed) > 0,
            "expected RX {codec} decoder `{dec}` to output decoded frames"
        );
    }

    #[test]
    fn tx_appsink_converts_hvc1_to_annex_b_byte_stream_for_rx_decoder() {
        gst::init().unwrap();
        if !crate::probe::has_element("h265parse") {
            return;
        }
        let enc_stage = if crate::probe::has_element("vah265enc")
            && crate::probe::has_element("vapostproc")
        {
            "vapostproc ! vah265enc"
        } else if crate::probe::has_element("vtenc_h265") {
            "videoconvert ! vtenc_h265 realtime=true allow-frame-reordering=false"
        } else if let Some(enc) = [
            "nvautogpuh265enc",
            "nvh265enc",
            "d3d12h265enc",
            "nvd3d11h265enc",
            "qsvh265enc",
            "amfh265enc",
            "mfh265enc",
            "x265enc",
        ]
        .into_iter()
        .find(|e| crate::probe::has_element(e))
        {
            return run_hevc_hvc1_roundtrip(&format!("videoconvert ! {enc}"));
        } else {
            return;
        };

        run_hevc_hvc1_roundtrip(enc_stage);
    }

    fn run_hevc_hvc1_roundtrip(enc_stage: &str) {
        // Force `hvc1` (length-prefixed + out-of-band `codec_data`, matching macOS `vtenc_h265`)
        // before the TX parser so this test fails unless `attach_appsink_telemetry` constrains
        // `appsink` caps to `codec_caps(Codec::Hevc)` (`stream-format=byte-stream,alignment=au`).
        let tx_str = format!(
            "videotestsrc num-buffers=8 ! video/x-raw,format=I420,width=320,height=240,framerate=30/1 ! \
             {enc_stage} ! h265parse ! video/x-h265,stream-format=hvc1,alignment=au ! \
             h265parse name=parse ! appsink name=sink sync=false"
        );
        let frames = capture_tx_wire_frames(&tx_str, Codec::Hevc, "TX hvc1->byte-stream");
        assert!(!frames.is_empty(), "expected TX appsink to emit HEVC frames");
        for (idx, (_, data)) in frames.iter().enumerate() {
            assert!(
                has_annex_b_start_code(data),
                "expected Annex-B start code on HEVC frame #{}, got {:02x?}",
                idx + 1,
                &data[..data.len().min(8)]
            );
        }

        let Some(dec) = [
            "vah265dec",
            "vtdec_hw",
            "nvh265dec",
            "d3d12h265dec",
            "d3d11h265dec",
            "avdec_h265",
        ]
        .into_iter()
        .find(|d| crate::probe::has_element(d))
        else {
            return;
        };
        assert_rx_decodes_wire_frames(Codec::Hevc, dec, &frames);
    }

    #[test]
    fn tx_appsink_converts_avc_to_annex_b_byte_stream_for_rx_decoder() {
        gst::init().unwrap();
        let Some(enc) = pick_sw_h264_encoder() else {
            return;
        };
        if !crate::probe::has_element("h264parse") {
            return;
        }
        let decoders: Vec<&str> = ["avdec_h264", "openh264dec"]
            .into_iter()
            .filter(|d| crate::probe::has_element(d))
            .collect();
        if decoders.is_empty() {
            return;
        }

        let tx_str = format!(
            "videotestsrc num-buffers=8 ! video/x-raw,format=I420,width=320,height=240,framerate=30/1 ! \
             videoconvert ! {enc} ! h264parse ! video/x-h264,stream-format=avc,alignment=au ! \
             h264parse name=parse ! appsink name=sink sync=false"
        );
        let frames = capture_tx_wire_frames(&tx_str, Codec::H264, "TX avc->byte-stream");
        assert!(!frames.is_empty(), "expected TX appsink to emit H.264 frames");
        for (idx, (_, data)) in frames.iter().enumerate() {
            assert!(
                has_annex_b_start_code(data),
                "expected Annex-B start code on H.264 frame #{}, got {:02x?}",
                idx + 1,
                &data[..data.len().min(8)]
            );
        }

        for dec in decoders {
            assert_rx_decodes_wire_frames(Codec::H264, dec, &frames);
        }
    }

    #[test]
    fn sw_encoder_element_bgrx_capture_decodes_on_hw_and_openh264_rx() {
        gst::init().unwrap();
        if !crate::probe::has_element("h264parse") {
            return;
        }
        let Ok(enc) = sw_encoder_element(1500, 30, 2) else {
            return;
        };
        let decoders: Vec<&str> = [
            "vah264dec",
            "vtdec_hw",
            "nvh264dec",
            "d3d12h264dec",
            "d3d11h264dec",
            "openh264dec",
            "avdec_h264",
        ]
        .into_iter()
        .filter(|d| crate::probe::has_element(d))
        .collect();
        if decoders.is_empty() {
            return;
        }

        let tx_str = format!(
            "videotestsrc num-buffers=8 ! video/x-raw,format=BGRx,width=320,height=240,framerate=30/1 ! \
             videoconvert ! {TX_PRE_ENC_QUEUE} ! {enc} ! h264parse name=parse ! \
             appsink name=sink sync=false"
        );
        let frames = capture_tx_wire_frames(&tx_str, Codec::H264, "SW TX from BGRx");
        assert!(!frames.is_empty(), "expected SW TX appsink to emit frames");
        for (idx, (_, data)) in frames.iter().enumerate() {
            assert!(
                has_annex_b_start_code(data),
                "expected Annex-B start code on SW H.264 frame #{}, got {:02x?}",
                idx + 1,
                &data[..data.len().min(8)]
            );
        }

        for dec in decoders {
            assert_rx_decodes_wire_frames(Codec::H264, dec, &frames);
        }
    }

    #[test]
    fn tx_appsink_converts_av1_annexb_to_obu_stream_for_rx_decoder() {
        gst::init().unwrap();
        if !crate::probe::has_element("av1parse") {
            return;
        }
        let enc_stage = if crate::probe::has_element("vaav1enc")
            && crate::probe::has_element("vapostproc")
        {
            "vapostproc ! vaav1enc".to_string()
        } else if let Some(enc) = [
            "nvautogpuav1enc",
            "nvav1enc",
            "d3d12av1enc",
            "nvd3d11av1enc",
            "qsvav1enc",
            "amfav1enc",
            "mfav1enc",
            "av1enc",
            "svtav1enc",
        ]
        .into_iter()
        .find(|e| crate::probe::has_element(e))
        {
            format!("videoconvert ! {enc}")
        } else {
            return;
        };

        // Force `annexb` (length-prefixed temporal/frame units) before the TX parser so this test
        // fails unless `attach_appsink_telemetry` constrains `appsink` caps to
        // `codec_caps(Codec::Av1)` (`stream-format=obu-stream,alignment=frame`).
        let tx_str = format!(
            "videotestsrc num-buffers=8 ! video/x-raw,format=I420,width=320,height=240,framerate=30/1 ! \
             {enc_stage} ! av1parse ! video/x-av1,stream-format=annexb,alignment=tu ! \
             av1parse name=parse ! appsink name=sink sync=false"
        );
        let frames = capture_tx_wire_frames(&tx_str, Codec::Av1, "TX av1 annexb->obu-stream");
        assert!(!frames.is_empty(), "expected TX appsink to emit AV1 frames");
        for (idx, (_, data)) in frames.iter().enumerate() {
            assert!(
                has_av1_obu_stream_header(data),
                "expected AV1 obu-stream header on frame #{}, got {:02x?}",
                idx + 1,
                &data[..data.len().min(8)]
            );
        }

        let Some(dec) = [
            "vaav1dec",
            "nvav1dec",
            "d3d12av1dec",
            "d3d11av1dec",
            "dav1ddec",
            "av1dec",
        ]
        .into_iter()
        .find(|d| crate::probe::has_element(d))
        else {
            return;
        };
        assert_rx_decodes_wire_frames(Codec::Av1, dec, &frames);
    }

    #[test]
    fn effective_caps_fps_prefers_framerate_falls_back_to_max_and_clamps() {
        gst::init().unwrap();
        let fixed = gst::Caps::builder("video/x-raw")
            .field("framerate", gst::Fraction::new(30, 1))
            .field("max-framerate", gst::Fraction::new(60, 1))
            .build();
        assert_eq!(effective_caps_fps(fixed.structure(0).unwrap(), 120), 30);

        let vfr_lower = gst::Caps::builder("video/x-raw")
            .field("framerate", gst::Fraction::new(0, 1))
            .field("max-framerate", gst::Fraction::new(60, 1))
            .build();
        assert_eq!(effective_caps_fps(vfr_lower.structure(0).unwrap(), 120), 60);

        let vfr_higher = gst::Caps::builder("video/x-raw")
            .field("framerate", gst::Fraction::new(0, 1))
            .field("max-framerate", gst::Fraction::new(144, 1))
            .build();
        assert_eq!(
            effective_caps_fps(vfr_higher.structure(0).unwrap(), 120),
            120
        );

        let missing = gst::Caps::builder("video/x-raw").build();
        assert_eq!(effective_caps_fps(missing.structure(0).unwrap(), 60), 60);
    }

    #[test]
    fn preferred_raw_formats_clamp_h264_av1_and_va_hevc_tiers() {
        assert_eq!(preferred_tx_raw_format(Codec::H264, None), Some("NV12"));
        assert_eq!(preferred_tx_raw_format(Codec::Av1, None), Some("NV12"));
        assert_eq!(
            preferred_tx_raw_format(Codec::Hevc, Some(HevcProfile::Main)),
            Some("NV12")
        );
        assert_eq!(
            preferred_tx_raw_format(Codec::Hevc, Some(HevcProfile::Main10)),
            Some("P010_10LE")
        );
        assert_eq!(
            preferred_tx_raw_format(Codec::Hevc, Some(HevcProfile::Main444)),
            None
        );
        assert_eq!(
            preferred_tx_raw_format(Codec::Hevc, Some(HevcProfile::Main444_10)),
            None
        );

        assert_eq!(preferred_va_tx_raw_format(Codec::H264, None), Some("NV12"));
        assert_eq!(preferred_va_tx_raw_format(Codec::Av1, None), Some("NV12"));
        assert_eq!(
            preferred_va_tx_raw_format(Codec::Hevc, Some(HevcProfile::Main444)),
            Some("VUYA")
        );
        assert_eq!(
            preferred_va_tx_raw_format(Codec::Hevc, Some(HevcProfile::Main444_10)),
            Some("Y410")
        );

        assert_eq!(
            sw_scale_caps(1080),
            "video/x-raw,width=[2,8192,2],height=[2,1080,2],pixel-aspect-ratio=1/1"
        );
        assert_eq!(
            sw_scale_caps(1081),
            "video/x-raw,width=[2,8192,2],height=[2,1080,2],pixel-aspect-ratio=1/1"
        );
        assert_eq!(
            sw_scale_caps(1),
            "video/x-raw,width=[2,8192,2],height=[2,2,2],pixel-aspect-ratio=1/1"
        );
    }

    #[test]
    fn sw_x264_survives_odd_dimensions_downscale_and_midstream_resize() {
        gst::init().unwrap();
        if !crate::probe::has_element("x264enc") || !crate::probe::has_element("h264parse") {
            return;
        }
        let Ok(enc) = sw_encoder_element(1500, 30, 2) else {
            return;
        };
        let scale_caps = sw_scale_caps(1080);

        // 1. Odd startup resolutions and odd-aspect >1080p downscale (previously crashed x264enc).
        for (w, h) in [(1279, 721), (1919, 1079), (2561, 1441)] {
            let tx_str = format!(
                "videotestsrc num-buffers=4 ! video/x-raw,format=BGRx,width={w},height={h},framerate=30/1 ! \
                 videoscale ! {scale_caps} ! videoconvert ! {TX_PRE_ENC_QUEUE} ! {enc} ! \
                 h264parse name=parse ! appsink name=sink sync=false"
            );
            let frames = capture_tx_wire_frames(
                &tx_str,
                Codec::H264,
                &format!("SW x264 odd {w}x{h}"),
            );
            assert!(
                !frames.is_empty(),
                "expected SW x264 to encode {w}x{h} without error"
            );
            if let Some(dec) = ["openh264dec", "avdec_h264"]
                .into_iter()
                .find(|d| crate::probe::has_element(d))
            {
                assert_rx_decodes_wire_frames(Codec::H264, dec, &frames);
            }
        }

        // 2. Mid-stream window resize to odd dimensions (640x360 -> 801x451).
        let tx_str = format!(
            "appsrc name=rawsrc format=time ! videoscale ! {scale_caps} ! videoconvert ! \
             {TX_PRE_ENC_QUEUE} ! {enc} ! h264parse name=parse ! appsink name=sink sync=false"
        );
        let pipeline = gst::parse::launch(&tx_str)
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
        if let Some(parse_el) = pipeline.by_name("parse") {
            set_i32_prop_if_matching(&parse_el, "config-interval", -1);
        }
        let rawsrc = pipeline
            .by_name("rawsrc")
            .unwrap()
            .downcast::<AppSrc>()
            .unwrap();
        let (tx, mut rx) = mpsc::channel(32);
        let telemetry = Arc::new(PipelineTelemetry::new_tx());
        let _appsink = attach_appsink_telemetry(&pipeline, Codec::H264, tx, telemetry).unwrap();

        pipeline.set_state(gst::State::Playing).unwrap();
        let mut pts_ns: u64 = 0;
        for (w, h) in [(640i32, 360i32), (801i32, 451i32)] {
            let caps = gst::Caps::builder("video/x-raw")
                .field("format", "BGRx")
                .field("width", w)
                .field("height", h)
                .field("framerate", gst::Fraction::new(30, 1))
                .build();
            rawsrc.set_caps(Some(&caps));
            let frame_bytes = vec![0u8; (w * h * 4) as usize];
            for _ in 0..5 {
                let mut buf = gst::Buffer::from_slice(frame_bytes.clone());
                {
                    let b = buf.get_mut().unwrap();
                    b.set_pts(gst::ClockTime::from_nseconds(pts_ns));
                    b.set_duration(gst::ClockTime::from_nseconds(33_333_333));
                }
                pts_ns += 33_333_333;
                rawsrc.push_buffer(buf).unwrap();
            }
        }
        rawsrc.end_of_stream().unwrap();
        wait_for_pipeline_eos(&pipeline, Duration::from_secs(5), "SW x264 odd midstream resize");

        let mut frames = Vec::new();
        while let Ok(IpcMessage::VideoFrame { pts_ns, data, .. }) = rx.try_recv() {
            frames.push((pts_ns, data));
        }
        assert!(
            frames.len() >= 8,
            "expected >=8 frames across odd midstream resize, got {}",
            frames.len()
        );
    }

    #[test]
    fn vaav1enc_configure_hw_rate_control_enables_immediate_force_keyframe_recovery() {
        gst::init().unwrap();
        if !crate::probe::has_element("vaav1enc")
            || !crate::probe::has_element("vapostproc")
            || !crate::probe::has_element("av1parse")
        {
            return;
        }
        let Some(dec) = ["vaav1dec", "av1dec"]
            .into_iter()
            .find(|d| crate::probe::has_element(d))
        else {
            return;
        };

        let tx_str = "appsrc name=rawsrc format=time ! videoconvert ! vapostproc ! \
             video/x-raw(ANY),format=NV12,pixel-aspect-ratio=1/1 ! queue ! \
             vaav1enc name=enc ! av1parse name=parse ! appsink name=sink sync=false";
        let pipeline = gst::parse::launch(tx_str)
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
        let enc_el = pipeline.by_name("enc").unwrap();
        configure_hw_rate_control(&enc_el, 30);
        // `configure_hw_rate_control` must set `hierarchical-level=1` on `vaav1enc`.
        if enc_el.find_property("hierarchical-level").is_some() {
            assert_eq!(enc_el.property::<u32>("hierarchical-level"), 1);
        }

        let rawsrc = pipeline
            .by_name("rawsrc")
            .unwrap()
            .downcast::<AppSrc>()
            .unwrap();
        rawsrc.set_caps(Some(
            &gst::Caps::builder("video/x-raw")
                .field("format", "BGRx")
                .field("width", 640i32)
                .field("height", 360i32)
                .field("framerate", gst::Fraction::new(30, 1))
                .build(),
        ));

        let (tx, mut rx) = mpsc::channel(64);
        let telemetry = Arc::new(PipelineTelemetry::new_tx());
        let appsink =
            attach_appsink_telemetry(&pipeline, Codec::Av1, tx, Arc::clone(&telemetry)).unwrap();

        pipeline.set_state(gst::State::Playing).unwrap();
        let frame_bytes = vec![0u8; 640 * 360 * 4];
        let mut forced_kf = false;
        let mut total_pushed = 0u64;
        for i in 0..30u64 {
            if !forced_kf && telemetry.sink_frames.load(Ordering::Relaxed) >= 5 {
                force_keyframe(&appsink);
                forced_kf = true;
            }
            let mut buf = gst::Buffer::from_slice(frame_bytes.clone());
            {
                let b = buf.get_mut().unwrap();
                b.set_pts(gst::ClockTime::from_nseconds(i * 33_333_333));
                b.set_duration(gst::ClockTime::from_nseconds(33_333_333));
            }
            rawsrc.push_buffer(buf).unwrap();
            total_pushed += 1;
            if !forced_kf {
                // Wait briefly on early frames so at least 5 encoded frames exit appsink before
                // we request the mid-stream keyframe (avoids VA-API init race).
                let deadline = Instant::now() + Duration::from_millis(50);
                while telemetry.sink_frames.load(Ordering::Relaxed) < (i as u32 + 1).min(5)
                    && Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
        }
        assert!(forced_kf, "expected >=5 encoded AV1 frames before ForceKeyUnit");
        rawsrc.end_of_stream().unwrap();
        wait_for_pipeline_eos(&pipeline, Duration::from_secs(5), "vaav1enc ForceKeyUnit TX");

        let mut frames = Vec::new();
        let mut kf_indices = Vec::new();
        while let Ok(IpcMessage::VideoFrame { pts_ns, flags, data }) = rx.try_recv() {
            if (flags & FRAME_FLAG_KEYFRAME) != 0 {
                kf_indices.push(frames.len());
            }
            frames.push((pts_ns, data));
        }
        assert_eq!(
            frames.len() as u64,
            total_pushed,
            "hierarchical-level=1 should emit 1:1 AV1 frames without extra altref/show_existing buffers"
        );
        assert!(
            kf_indices.iter().any(|&idx| idx >= 5),
            "expected ForceKeyUnit to trigger a mid-stream AV1 keyframe at idx >= 5, got kf_indices={kf_indices:?} across {} frames",
            frames.len()
        );
        // Drop the first 5 frames (including frame 0 IDR + sequence header) and verify RX recovers.
        assert_rx_decodes_wire_frames(Codec::Av1, dec, &frames[5..]);
    }

    #[test]
    fn vah265enc_vuya_pin_prevents_10bit_escalation_and_decodes_through_vapostproc() {
        gst::init().unwrap();
        if !crate::probe::has_element("vah265enc")
            || !crate::probe::has_element("vah265dec")
            || !crate::probe::has_element("vapostproc")
            || !crate::probe::has_element("h265parse")
        {
            return;
        }
        // Check whether local Intel GPU supports main-444 before asserting VUYA path.
        let enc_profiles = crate::probe::probe_capabilities()
            .map(|c| c.hevc_enc_profiles)
            .unwrap_or_default();
        if !enc_profiles.contains(&HevcProfile::Main444) {
            return;
        }

        // 1. Feeding 10-bit Y410 with VA Main444 raw_format (`VUYA`) must stay on 8-bit `main-444`.
        let tx_str = format!(
            "videotestsrc num-buffers=6 ! video/x-raw,format=Y410,width=640,height=360,framerate=30/1 ! \
             videoconvert ! vapostproc ! video/x-raw(ANY),format=VUYA,pixel-aspect-ratio=1/1 ! \
             {TX_PRE_ENC_QUEUE} ! vah265enc name=enc b-frames=0 ! video/x-h265,profile=main-444 ! \
             h265parse name=parse ! appsink name=sink sync=false"
        );
        let frames = capture_tx_wire_frames(&tx_str, Codec::Hevc, "vah265enc Y410->VUYA main-444");
        assert!(!frames.is_empty(), "expected main-444 frames from Y410 input");

        // 2. Decoding main-444 through `vah265dec ! vapostproc` into `waylandsink`-like system-memory
        //    caps (which omit `VUYA` and `Y410`) must succeed cleanly.
        let rx_str = "appsrc name=src ! h265parse name=parse ! vah265dec name=dec ! vapostproc ! \
                      video/x-raw,format={BGR10A2_LE,RGB10A2_LE,AYUV,RGBA,BGRA,P010_10LE,Y444,BGRx,I420,NV12} ! \
                      fakesink sync=false";
        let rx_pipeline = gst::parse::launch(rx_str)
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
        let rx_telemetry = Arc::new(PipelineTelemetry::new_rx());
        attach_rx_probes(&rx_pipeline, &rx_telemetry);
        let appsrc = get_appsrc(&rx_pipeline, Codec::Hevc).unwrap();
        rx_pipeline.set_state(gst::State::Playing).unwrap();
        for (pts_ns, data) in &frames {
            push_frame_to_appsrc(&appsrc, *pts_ns, data).unwrap();
        }
        let _ = appsrc.end_of_stream();
        wait_for_pipeline_eos(
            &rx_pipeline,
            Duration::from_secs(5),
            "RX vah265dec+vapostproc waylandsink-caps",
        );
        assert!(rx_telemetry.codec_out_frames.load(Ordering::Relaxed) > 0);
    }

    #[test]
    fn va_tx_videoconvert_rescues_hdr_formats_and_par_preserves_5k_aspect() {
        gst::init().unwrap();
        if !crate::probe::has_element("vah264enc")
            || !crate::probe::has_element("vapostproc")
            || !crate::probe::has_element("h264parse")
        {
            return;
        }

        // 1. HDR formats rejected by raw `vapostproc` (`RGB10A2_LE`, `RGBA64_LE`) succeed via `videoconvert ! vapostproc`.
        for fmt in ["RGB10A2_LE", "RGBA64_LE"] {
            let tx_str = format!(
                "videotestsrc num-buffers=4 ! video/x-raw,format={fmt},width=640,height=360,framerate=30/1 ! \
                 videoconvert ! vapostproc ! video/x-raw(ANY),format=NV12,pixel-aspect-ratio=1/1 ! \
                 {TX_PRE_ENC_QUEUE} ! vah264enc name=enc b-frames=0 ! h264parse name=parse ! \
                 appsink name=sink sync=false"
            );
            let frames = capture_tx_wire_frames(&tx_str, Codec::H264, &format!("VA HDR {fmt}"));
            assert!(!frames.is_empty(), "expected VA TX to encode {fmt} via videoconvert");
        }

        // 2. 5K (`5120x2880`) into `vah264enc` (max 4096) preserves 16:9 square pixels (`4096x2304`, PAR 1/1).
        let tx_str = format!(
            "videotestsrc num-buffers=3 ! video/x-raw,format=BGRx,width=5120,height=2880,framerate=30/1 ! \
             videoconvert ! vapostproc ! video/x-raw(ANY),format=NV12,pixel-aspect-ratio=1/1 ! \
             {TX_PRE_ENC_QUEUE} ! vah264enc name=enc b-frames=0 ! h264parse name=parse ! \
             appsink name=sink sync=false"
        );
        let pipeline = gst::parse::launch(&tx_str)
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
        let (tx, _rx) = mpsc::channel(16);
        let telemetry = Arc::new(PipelineTelemetry::new_tx());
        let _appsink = attach_appsink_telemetry(&pipeline, Codec::H264, tx, telemetry).unwrap();
        let enc_sink_caps = Arc::new(Mutex::new(None::<gst::Caps>));
        let cap_store = Arc::clone(&enc_sink_caps);
        pipeline
            .by_name("enc")
            .unwrap()
            .static_pad("sink")
            .unwrap()
            .add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
                if let Some(gst::PadProbeData::Event(ev)) = info.data.as_ref()
                    && let gst::EventView::Caps(c) = ev.view()
                {
                    *cap_store.lock().unwrap() = Some(c.caps().to_owned());
                }
                gst::PadProbeReturn::Ok
            });
        pipeline.set_state(gst::State::Playing).unwrap();
        wait_for_pipeline_eos(&pipeline, Duration::from_secs(5), "VA 5K aspect-ratio check");
        let caps = enc_sink_caps
            .lock()
            .unwrap()
            .clone()
            .expect("expected enc.sink caps");
        let s = caps.structure(0).unwrap();
        assert_eq!(s.get::<i32>("width").unwrap(), 4096);
        assert_eq!(s.get::<i32>("height").unwrap(), 2304);
        assert_eq!(
            s.get::<gst::Fraction>("pixel-aspect-ratio").unwrap(),
            gst::Fraction::new(1, 1)
        );
    }

    #[test]
    fn vaav1enc_nv12_clamp_keeps_hdr_input_8bit_for_8bit_rx_sinks() {
        gst::init().unwrap();
        if !crate::probe::has_element("vaav1enc")
            || !crate::probe::has_element("vaav1dec")
            || !crate::probe::has_element("vapostproc")
            || !crate::probe::has_element("av1parse")
        {
            return;
        }
        let tx_str = format!(
            "videotestsrc num-buffers=5 ! video/x-raw,format=BGR10A2_LE,width=640,height=360,framerate=30/1 ! \
             videoconvert ! vapostproc ! video/x-raw(ANY),format=NV12,pixel-aspect-ratio=1/1 ! \
             {TX_PRE_ENC_QUEUE} ! vaav1enc name=enc hierarchical-level=1 ! av1parse name=parse ! \
             appsink name=sink sync=false"
        );
        let frames = capture_tx_wire_frames(&tx_str, Codec::Av1, "vaav1enc HDR->NV12");
        assert!(!frames.is_empty());

        let rx_str = "appsrc name=src ! av1parse name=parse ! vaav1dec name=dec ! \
                      video/x-raw,format={NV12,I420,BGRA,RGBA} ! fakesink sync=false";
        let rx_pipeline = gst::parse::launch(rx_str)
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
        let rx_telemetry = Arc::new(PipelineTelemetry::new_rx());
        attach_rx_probes(&rx_pipeline, &rx_telemetry);
        let appsrc = get_appsrc(&rx_pipeline, Codec::Av1).unwrap();
        rx_pipeline.set_state(gst::State::Playing).unwrap();
        for (pts_ns, data) in &frames {
            push_frame_to_appsrc(&appsrc, *pts_ns, data).unwrap();
        }
        let _ = appsrc.end_of_stream();
        wait_for_pipeline_eos(&rx_pipeline, Duration::from_secs(5), "RX vaav1dec 8-bit sink");
        assert!(rx_telemetry.codec_out_frames.load(Ordering::Relaxed) > 0);
    }
}
