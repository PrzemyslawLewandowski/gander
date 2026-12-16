use crate::probe::{pick_sw_h264_decoder, pick_sw_h264_encoder};
use anyhow::{Context, Result, bail};
use bytes::Bytes;
use gander_core::bitrate::{
    BitrateInput, BitratePlan, QualityPreset, TransportPath, compute_bitrate, gop_size_for_fps,
};
use gander_core::codec::{Codec, CodecChoice};
use gander_core::ipc::{IpcMessage, StreamInfo, read_ipc_msg, write_ipc_msg};
use gander_core::protocol::FRAME_FLAG_KEYFRAME;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::{AppSink, AppSinkCallbacks, AppSrc};
use gstreamer_video::UpstreamForceKeyUnitEvent;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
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
}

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
            "x264enc name=enc speed-preset=ultrafast tune=zerolatency bframes=0 threads={threads} bitrate={bitrate_kbps} key-int-max={gop}"
        )),
        Some("openh264enc") => Ok(format!(
            "openh264enc name=enc bitrate={} complexity=low gop-size={gop}",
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
    set_u32_prop_if_matching(enc_el, "key-int-max", gop);
    set_u32_prop_if_matching(enc_el, "gop-size", gop);
    set_i32_prop_if_matching(enc_el, "gop-size", gop as i32);
    set_i32_prop_if_matching(enc_el, "max-keyframe-interval", gop as i32);
    set_bool_prop_if_matching(enc_el, "low-latency", true);
    set_bool_prop_if_matching(enc_el, "zerolatency", true);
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
                let caps_fps = s.get::<gst::Fraction>("framerate").ok().and_then(|f| {
                    if f.numer() > 0 && f.denom() > 0 {
                        let v = (f.numer() as f64 / f.denom() as f64).round() as u32;
                        (v > 0).then_some(v)
                    } else {
                        None
                    }
                });

                if let Ok(mut guard) = state.lock() {
                    let is_initial_caps = guard.width == 0 && guard.height == 0;
                    let effective_fps = caps_fps.unwrap_or(guard.configured_fps);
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
                    // Initial sink-pad CAPS fires synchronously before `GstVideoEncoder::set_format()`,
                    // so every encoder accepts resolution-scaled bitrate before session init.
                    let check_playing =
                        !is_initial_caps && guard.enc_el.current_state() == gst::State::Playing;
                    let applied = apply_encoder_bitrate(&guard.enc_el, plan, check_playing);
                    tracing::info!(
                        "adaptive bitrate (caps): {}x{} @ {} fps ({}, {}, {}, {}) -> target={} kbps, peak={} kbps (applied={applied})",
                        width,
                        height,
                        effective_fps,
                        guard.codec,
                        guard.path,
                        guard.quality,
                        guard.rate_control,
                        plan.target_kbps,
                        plan.max_kbps
                    );
                    let _ = guard.info_tx.send(StreamInfo {
                        width,
                        height,
                        fps: effective_fps,
                        target_bitrate_kbps: plan.target_kbps,
                        max_bitrate_kbps: plan.max_kbps,
                        path: guard.path,
                        quality: guard.quality,
                        rate_control: guard.rate_control.clone(),
                    });
                }
            }
            gst::PadProbeReturn::Ok
        });
    }

    pub fn update_transport_path(&self, path: TransportPath, is_playing: bool) {
        if let Ok(mut guard) = self.state.lock() {
            if guard.path == path {
                return;
            }
            guard.path = path;
            Self::reapply_locked(&mut guard, is_playing, "path");
        }
    }

    pub fn update_quality(&self, quality: QualityPreset, is_playing: bool) {
        if let Ok(mut guard) = self.state.lock() {
            if guard.quality == quality {
                return;
            }
            guard.quality = quality;
            Self::reapply_locked(&mut guard, is_playing, "quality");
        }
    }

    fn reapply_locked(guard: &mut AdaptiveBitrateState, is_playing: bool, trigger: &str) {
        let plan = compute_bitrate(BitrateInput {
            width: guard.width,
            height: guard.height,
            fps: guard.fps,
            codec: guard.codec,
            path: guard.path,
            quality: guard.quality,
        });
        let applied = apply_encoder_bitrate(&guard.enc_el, plan, is_playing);
        tracing::info!(
            "adaptive bitrate ({trigger}): {}x{} @ {} fps ({}, {}, {}, {}) -> target={} kbps, peak={} kbps (applied={applied})",
            guard.width,
            guard.height,
            guard.fps,
            guard.codec,
            guard.path,
            guard.quality,
            guard.rate_control,
            plan.target_kbps,
            plan.max_kbps
        );
        if applied {
            let _ = guard.info_tx.send(StreamInfo {
                width: guard.width,
                height: guard.height,
                fps: guard.fps,
                target_bitrate_kbps: plan.target_kbps,
                max_bitrate_kbps: plan.max_kbps,
                path: guard.path,
                quality: guard.quality,
                rate_control: guard.rate_control.clone(),
            });
        }
    }
}

pub fn sw_decoder_element(threads: u32) -> Result<String> {
    match pick_sw_h264_decoder() {
        Some("avdec_h264") => Ok(format!("avdec_h264 max-threads={threads}")),
        Some("openh264dec") => Ok("openh264dec".to_string()),
        _ => bail!("no software H.264 decoder (avdec_h264 or openh264dec) installed"),
    }
}

/// Wire an `appsink` named `"sink"` to forward encoded access units over `tx` and return both the
/// sink and an atomic counter of emitted frames.
pub fn attach_appsink_counted(
    pipeline: &gst::Pipeline,
    tx: mpsc::Sender<IpcMessage>,
) -> Result<(AppSink, Arc<AtomicU64>)> {
    let sink_el = pipeline
        .by_name("sink")
        .context("pipeline missing `appsink name=sink`")?;
    let appsink = sink_el
        .downcast::<AppSink>()
        .map_err(|_| anyhow::anyhow!("element `sink` is not an AppSink"))?;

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
                let sample_count = counter_cb.fetch_add(1, Ordering::Relaxed) + 1;
                if sample_count == 1 || sample_count.is_multiple_of(120) {
                    tracing::info!(
                        "TX appsink frame #{sample_count}: {} bytes, keyframe={is_kf}",
                        map.len()
                    );
                }
                let msg = IpcMessage::VideoFrame {
                    pts_ns,
                    flags,
                    data: Bytes::copy_from_slice(map.as_slice()),
                };
                let _ = tx.try_send(msg);
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );

    Ok((appsink, frame_counter))
}

/// Wire an `appsink` named `"sink"` to forward encoded access units over `tx`.
pub fn attach_appsink(pipeline: &gst::Pipeline, tx: mpsc::Sender<IpcMessage>) -> Result<AppSink> {
    let (appsink, _) = attach_appsink_counted(pipeline, tx)?;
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

pub fn push_frame_to_appsrc(appsrc: &AppSrc, pts_ns: u64, data: &[u8]) {
    let mut buf = gst::Buffer::with_size(data.len()).expect("allocate gst buffer");
    {
        let buf_ref = buf.get_mut().expect("mutable gst buffer");
        if pts_ns > 0 {
            buf_ref.set_pts(gst::ClockTime::from_nseconds(pts_ns));
        }
        if let Ok(mut map) = buf_ref.map_writable() {
            map.as_mut_slice().copy_from_slice(data);
        }
    }
    let _ = appsrc.push_buffer(buf);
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
    reader: &mut R,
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

    let (bus_err_tx, mut bus_err_rx) = mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        while let Some(msg) = bus.timed_pop(gst::ClockTime::NONE) {
            use gst::MessageView;
            match msg.view() {
                MessageView::Eos(..) => {
                    let _ = bus_err_tx.send(String::new());
                    break;
                }
                MessageView::Error(err) => {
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
                    ipc_res = read_ipc_msg(reader) => {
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
                    Some(()) = async {
                        match opts.extra_stop_rx.as_mut() {
                            Some(rx) => rx.recv().await,
                            None => std::future::pending::<Option<()>>().await,
                        }
                    } => {
                        let _ = write_ipc_msg(writer, &IpcMessage::ViewerClosed).await;
                        return PipelineStopReason::ViewerClosed;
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

        loop {
            tokio::select! {
                maybe_out = opts.out_rx.recv() => {
                    match maybe_out {
                        Some(msg) => {
                            if write_ipc_msg(writer, &msg).await.is_err() {
                                return PipelineStopReason::Stopped;
                            }
                        }
                        None => return PipelineStopReason::Stopped,
                    }
                }
                Some(info) = async {
                    match opts.stream_info_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending::<Option<StreamInfo>>().await,
                    }
                } => {
                    if write_ipc_msg(writer, &IpcMessage::StreamInfo(info)).await.is_err() {
                        return PipelineStopReason::Stopped;
                    }
                }
                ipc_res = read_ipc_msg(reader) => {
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
                                if rx_frames == 1 || rx_frames.is_multiple_of(120) {
                                    tracing::info!(
                                        "RX appsrc frame #{rx_frames}: {} bytes, keyframe={}",
                                        data.len(),
                                        (flags & FRAME_FLAG_KEYFRAME) != 0
                                    );
                                }
                                push_frame_to_appsrc(src, pts_ns, &data);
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
                Some(()) = async {
                    match opts.extra_stop_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending::<Option<()>>().await,
                    }
                } => {
                    let _ = write_ipc_msg(writer, &IpcMessage::ViewerClosed).await;
                    return PipelineStopReason::ViewerClosed;
                }
            }
        }
    }
    .await;

    let _ = pipeline.set_state(gst::State::Null);
    bus_for_cleanup.set_flushing(true);
    Ok(reason)
}

/// Connect to the worker IPC endpoint (UDS on Unix, Named Pipe on Windows) and run the
/// shared IPC + GStreamer bus loop for TX or RX pipelines.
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
    #[cfg(unix)]
    let (mut reader, mut writer) = {
        let stream = UnixStream::connect(socket_path)
            .await
            .with_context(|| format!("failed to connect to UDS {}", socket_path.display()))?;
        stream.into_split()
    };

    #[cfg(windows)]
    let (mut reader, mut writer) = {
        let client = connect_named_pipe(socket_path).await?;
        tokio::io::split(client)
    };

    let reason = run_pipeline_on_ipc(
        &mut reader,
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
        push_frame_to_appsrc(&appsrc, 0, &[0x00, 0x00, 0x00, 0x01, 0x46, 0x01, 0x50]);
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
        let (mut worker_reader, mut worker_writer) = tokio::io::split(worker_stream);

        let pipeline = gst::parse::launch(
            "videotestsrc is-live=true ! video/x-raw,width=160,height=120,framerate=60/1 ! \
             appsink name=sink sync=false drop=true max-buffers=4",
        )
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let (tx, rx) = mpsc::channel(8);
        let (appsink, counter) = attach_appsink_counted(&pipeline, tx).unwrap();

        let settle = Duration::from_millis(120);
        let started = tokio::time::Instant::now();

        let worker_task = tokio::spawn(async move {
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
        let (mut worker_reader, mut worker_writer) = tokio::io::split(worker_stream);

        let pipeline = gst::parse::launch(
            "videotestsrc is-live=true ! video/x-raw,width=160,height=120,framerate=60/1 ! \
             appsink name=sink sync=false drop=true max-buffers=4",
        )
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let (tx, rx) = mpsc::channel(8);
        let (appsink, counter) = attach_appsink_counted(&pipeline, tx).unwrap();

        let started = tokio::time::Instant::now();
        let worker_task = tokio::spawn(async move {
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
        let (mut worker_reader, mut worker_writer) = tokio::io::split(worker_stream);
        let (tx, rx) = mpsc::channel(16);
        let appsink = attach_appsink(&pipeline, tx).unwrap();
        let enc_el = pipeline.by_name("enc").unwrap();

        let worker_task = tokio::spawn(async move {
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
}
