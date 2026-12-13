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
use tokio::net::UnixStream;
use tokio::sync::mpsc;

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

/// Wire an `appsink` named `"sink"` to forward encoded access units over `tx`.
pub fn attach_appsink(pipeline: &gst::Pipeline, tx: mpsc::Sender<IpcMessage>) -> Result<AppSink> {
    let sink_el = pipeline
        .by_name("sink")
        .context("pipeline missing `appsink name=sink`")?;
    let appsink = sink_el
        .downcast::<AppSink>()
        .map_err(|_| anyhow::anyhow!("element `sink` is not an AppSink"))?;

    let mut sample_count: u64 = 0;
    appsink.set_callbacks(
        AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
                let map = buffer.map_readable().map_err(|_| gst::FlowError::Error)?;
                let pts_ns = buffer.pts().map(|t| t.nseconds()).unwrap_or(0);
                let is_kf = !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT);
                let flags = if is_kf { FRAME_FLAG_KEYFRAME } else { 0 };
                sample_count += 1;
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

/// Run the shared UDS IPC + GStreamer bus loop for TX or RX pipelines.
pub async fn run_ipc_pipeline_loop(
    socket_path: &PathBuf,
    pipeline: gst::Pipeline,
    appsink: Option<AppSink>,
    appsrc: Option<AppSrc>,
    mut out_rx: mpsc::Receiver<IpcMessage>,
    extra_stop_rx: Option<mpsc::UnboundedReceiver<()>>,
) -> Result<()> {
    let stream = UnixStream::connect(socket_path)
        .await
        .with_context(|| format!("failed to connect to UDS {}", socket_path.display()))?;
    let (mut reader, mut writer) = stream.into_split();

    pipeline.set_state(gst::State::Playing)?;
    let bus = pipeline
        .bus()
        .ok_or_else(|| anyhow::anyhow!("pipeline has no GStreamer bus"))?;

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

    let mut extra_stop_rx = extra_stop_rx;
    let mut rx_frames: u64 = 0;

    loop {
        tokio::select! {
            maybe_out = out_rx.recv() => {
                match maybe_out {
                    Some(msg) => {
                        if write_ipc_msg(&mut writer, &msg).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                }
            }
            ipc_res = read_ipc_msg(&mut reader) => {
                match ipc_res {
                    Ok(Some(IpcMessage::Stop)) | Ok(None) => break,
                    Ok(Some(IpcMessage::RequestKeyframe)) => {
                        if let Some(ref sink) = appsink {
                            force_keyframe(sink);
                        }
                    }
                    Ok(Some(IpcMessage::VideoFrame { pts_ns, flags, data })) => {
                        if let Some(ref src) = appsrc {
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
                    Err(_) => break,
                }
            }
            Some(err_msg) = bus_err_rx.recv() => {
                if !err_msg.is_empty() {
                    tracing::error!("{err_msg}");
                    let _ = write_ipc_msg(&mut writer, &IpcMessage::Error(err_msg)).await;
                }
                break;
            }
            Some(()) = async {
                match extra_stop_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending::<Option<()>>().await,
                }
            } => {
                let _ = write_ipc_msg(&mut writer, &IpcMessage::ViewerClosed).await;
                break;
            }
        }
    }

    let _ = pipeline.set_state(gst::State::Null);
    Ok(())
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
}
