use crate::probe::{pick_sw_h264_decoder, pick_sw_h264_encoder};
use anyhow::{Context, Result, bail};
use bytes::Bytes;
use gander_core::codec::{Codec, CodecChoice};
use gander_core::ipc::{IpcMessage, read_ipc_msg, write_ipc_msg};
use gander_core::protocol::FRAME_FLAG_KEYFRAME;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::{AppSink, AppSinkCallbacks, AppSrc};
use gstreamer_video::UpstreamForceKeyUnitEvent;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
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
    pub bitrate_kbps: u32,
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

pub fn sw_encoder_element(bitrate_kbps: u32, threads: u32) -> Result<String> {
    match pick_sw_h264_encoder() {
        Some("x264enc") => Ok(format!(
            "x264enc speed-preset=ultrafast tune=zerolatency bframes=0 threads={threads} bitrate={bitrate_kbps} key-int-max=120"
        )),
        Some("openh264enc") => Ok(format!(
            "openh264enc bitrate={} complexity=low",
            bitrate_kbps.saturating_mul(1000)
        )),
        _ => bail!("no software H.264 encoder (x264enc or openh264enc) installed"),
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

/// Configuration for running a single GStreamer pipeline over an already-connected UDS IPC pair.
pub struct PipelineRunOpts {
    pub appsink: Option<AppSink>,
    pub appsrc: Option<AppSrc>,
    pub out_rx: mpsc::Receiver<IpcMessage>,
    pub extra_stop_rx: Option<mpsc::UnboundedReceiver<()>>,
    pub tx_frame_counter: Option<Arc<AtomicU64>>,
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
pub async fn run_ipc_pipeline_loop(
    socket_path: &PathBuf,
    pipeline: gst::Pipeline,
    appsink: Option<AppSink>,
    appsrc: Option<AppSrc>,
    out_rx: mpsc::Receiver<IpcMessage>,
    extra_stop_rx: Option<mpsc::UnboundedReceiver<()>>,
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
}
