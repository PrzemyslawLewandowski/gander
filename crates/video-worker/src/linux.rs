use crate::common::{
    AdaptiveBitrateController, PipelineRunOpts, PipelineStopReason, PipelineTelemetry,
    TX_PRE_ENC_QUEUE, WorkerArgs, WorkerMode, attach_appsink_counted_telemetry,
    attach_appsink_telemetry, attach_rx_probes, attach_tx_probes, configure_hw_rate_control,
    get_appsrc, parser_element, preferred_tx_raw_format, preferred_va_tx_raw_format,
    run_ipc_pipeline_loop_with_telemetry, run_pipeline_on_ipc, set_i32_prop_if_matching,
    sw_decoder_element, sw_encoder_element, sw_scale_caps,
};
use crate::probe::{has_element, pick_linux_hw_decoder, pick_linux_hw_encoder};
use anyhow::{Context, Result, bail};
use ashpd::desktop::PersistMode;
use ashpd::desktop::screencast::{CursorMode, Screencast, SourceType};
use gander_core::bitrate::{BitrateInput, QualityPreset, TransportPath, compute_bitrate};
use gander_core::codec::Codec;
use gander_core::ipc::{IpcMessage, IpcReader, StreamInfo, write_ipc_msg};
use gander_core::paths::{AppPaths, write_private_file};
use gstreamer as gst;
use gstreamer::prelude::*;
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::mpsc;

/// Hold `pipewiresrc` briefly in `State::Paused` before `State::Playing` so Sway/wlroots finishes
/// the initial `ext-image-copy-capture-v1` frame while the stream is paused. Works around an
/// upstream `xdg-desktop-portal-wlr` 0.8.4 bug where `STREAMING -> PAUSED` clears `pw_buffer`
/// without destroying the in-flight `ext_frame`, crashing the portal if `PAUSED -> STREAMING`
/// arrives before the first vblank completes.
const PIPEWIRE_PAUSED_SETTLE: Duration = Duration::from_millis(120);
const PIPEWIRE_STARTUP_RETRY_DELAY: Duration = Duration::from_millis(300);
const MAX_PIPEWIRE_STARTUP_RETRIES: usize = 2;

pub async fn run_linux(args: WorkerArgs) -> Result<()> {
    gst::init()?;
    match args.mode {
        WorkerMode::Tx => run_tx(args).await,
        WorkerMode::Rx => run_rx(args).await,
    }
}

pub(crate) fn is_transient_pipewire_startup_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("pipewiresrc") && lower.contains("target not found")
}

pub(crate) fn is_pipewire_format_negotiation_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("pipewiresrc")
        && (lower.contains("no more input formats") || lower.contains("no more output formats"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinuxFpsCap {
    /// Request `max-framerate={fps}/1` directly from `pipewiresrc` so the compositor skips
    /// extra frames before copying them.
    PipeWireMaxFps(u32),
    /// Omit the strict `max-framerate` filter on `pipewiresrc` (after PipeWire rejects
    /// `max-framerate={fps}/1`) and cap downstream with `videorate` drop-only.
    VideoRateDropOnly(u32),
    /// Fallback when `videorate` is not installed.
    Unconstrained,
}

fn format_pipewire_fps_cap(cap: LinuxFpsCap) -> String {
    match cap {
        LinuxFpsCap::PipeWireMaxFps(fps) => format!("video/x-raw,max-framerate={fps}/1 ! "),
        LinuxFpsCap::VideoRateDropOnly(fps) => {
            format!("video/x-raw ! videorate drop-only=true max-rate={fps} ! ")
        }
        LinuxFpsCap::Unconstrained => "video/x-raw ! ".to_string(),
    }
}

async fn sleep_or_stop(
    reader: &mut IpcReader<OwnedReadHalf>,
    delay: Duration,
    current_path: &mut TransportPath,
    current_quality: &mut QualityPreset,
) -> bool {
    let deadline = tokio::time::Instant::now() + delay;
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => return false,
            ipc_res = reader.read_msg() => {
                match ipc_res {
                    Ok(Some(IpcMessage::Stop)) | Ok(None) | Err(_) => return true,
                    Ok(Some(IpcMessage::SetTransportPath(path))) => *current_path = path,
                    Ok(Some(IpcMessage::SetQuality(preset))) => *current_quality = preset,
                    Ok(Some(_)) => {}
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn format_linux_hw_tx_pipeline(
    fd: i32,
    node_id: u32,
    enc: &str,
    parse: &str,
    fps_cap: LinuxFpsCap,
    max_height: u32,
    has_cuda_convertscale: bool,
    raw_format: Option<&str>,
) -> String {
    let pre_enc = if enc.starts_with("va") {
        let mut fields = Vec::new();
        if let Some(fmt) = raw_format {
            fields.push(format!("format={fmt}"));
        }
        if max_height > 0 {
            fields.push(format!("height=[1,{max_height}]"));
        }
        fields.push("pixel-aspect-ratio=1/1".to_string());
        // `videoconvert` stays zero-copy passthrough on `BGRx`/`BGR10A2_LE` while rescuing HDR
        // compositor formats (`RGB10A2_LE`/`RGBA64_LE`) that `vapostproc` rejects.
        format!("videoconvert ! vapostproc ! video/x-raw(ANY),{}", fields.join(","))
    } else if has_cuda_convertscale {
        let mut fields = Vec::new();
        if let Some(fmt) = raw_format {
            fields.push(format!("format={fmt}"));
        }
        if max_height > 0 {
            fields.push(format!("height=[1,{max_height}]"));
        }
        fields.push("pixel-aspect-ratio=1/1".to_string());
        format!(
            "cudaupload ! cudaconvertscale ! video/x-raw(memory:CUDAMemory),{}",
            fields.join(",")
        )
    } else {
        let scale_caps = if max_height > 0 {
            format!("video/x-raw,height=[1,{max_height}],pixel-aspect-ratio=1/1")
        } else {
            "video/x-raw,pixel-aspect-ratio=1/1".to_string()
        };
        let base = format!("videoscale ! {scale_caps} ! videoconvert");
        if let Some(fmt) = raw_format {
            format!("{base} ! video/x-raw,format={fmt}")
        } else {
            base
        }
    };
    let cap_str = format_pipewire_fps_cap(fps_cap);

    format!(
        "pipewiresrc name=pwsrc fd={fd} path={node_id} always-copy=true do-timestamp=true ! \
         {cap_str}{pre_enc} ! {TX_PRE_ENC_QUEUE} ! \
         {enc} name=enc ! {parse} name=parse ! appsink name=sink sync=false drop=true max-buffers=8"
    )
}

async fn run_tx(args: WorkerArgs) -> Result<()> {
    let mut current_path = args.transport_path;
    let mut current_quality = args.quality;

    if std::env::var_os("GANDER_FAKE_VIDEO").is_some() {
        let parse = parser_element(args.choice.codec);
        let (pre_enc, enc_part) = if args.choice.tx_hw {
            let enc = pick_linux_hw_encoder(args.choice.codec).ok_or_else(|| {
                anyhow::anyhow!("no Linux HW encoder found for {}", args.choice.codec)
            })?;
            let pre = if enc.starts_with("va") {
                "vapostproc"
            } else {
                "videoconvert"
            };
            (pre, format!("{enc} name=enc"))
        } else {
            let initial_plan = compute_bitrate(BitrateInput {
                width: 1280,
                height: 720,
                fps: args.fps,
                codec: args.choice,
                path: current_path,
                quality: current_quality,
            });
            (
                "videoconvert",
                sw_encoder_element(initial_plan.target_kbps, args.fps, args.threads)?,
            )
        };
        let pipeline_str = format!(
            "videotestsrc name=capsrc is-live=true pattern=ball ! video/x-raw,width=1280,height=720,framerate={}/1 ! \
             {pre_enc} ! {TX_PRE_ENC_QUEUE} ! \
             {enc_part} ! {parse} name=parse ! \
             appsink name=sink sync=false drop=true max-buffers=8",
            args.fps
        );
        let (pipeline, ctrl, info_rx) =
            build_tx_pipeline(&args, current_path, current_quality, &pipeline_str)?;
        let telemetry = Arc::new(PipelineTelemetry::new_tx());
        attach_tx_probes(&pipeline, &telemetry);
        let (tx, rx) = mpsc::channel(32);
        let appsink =
            attach_appsink_telemetry(&pipeline, args.choice.codec, tx, Arc::clone(&telemetry))?;
        return run_ipc_pipeline_loop_with_telemetry(
            &args.socket,
            pipeline,
            Some(appsink),
            None,
            rx,
            None,
            ctrl,
            info_rx,
            Some(telemetry),
        )
        .await;
    }

    let paths = AppPaths::resolve()?;
    let token_path = paths.wayland_token_path();
    let mut ipc_pair: Option<(IpcReader<OwnedReadHalf>, OwnedWriteHalf)> = None;
    let mut fps_cap = LinuxFpsCap::PipeWireMaxFps(args.fps);
    let mut used_fps_fallback = false;

    for attempt in 0..=MAX_PIPEWIRE_STARTUP_RETRIES {
        let saved_token = std::fs::read_to_string(&token_path)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let portal_res: Result<_> = async {
            let proxy = Screencast::new()
                .await
                .context("failed to connect to xdg-desktop-portal Screencast")?;
            let session = proxy
                .create_session()
                .await
                .context("failed to create Wayland screencast session")?;

            let stream_res: Result<_> = async {
                proxy
                    .select_sources(
                        &session,
                        CursorMode::Embedded,
                        SourceType::Monitor | SourceType::Window,
                        false,
                        saved_token.as_deref(),
                        PersistMode::ExplicitlyRevoked,
                    )
                    .await
                    .context("Wayland portal select_sources failed")?;

                let response = proxy
                    .start(&session, None)
                    .await
                    .context("Wayland portal start failed")?
                    .response()
                    .context("Wayland portal screencast cancelled or denied")?;

                if let Some(new_token) = response.restore_token() {
                    let _ = write_private_file(&token_path, format!("{new_token}\n").as_bytes());
                }

                let stream = response
                    .streams()
                    .first()
                    .context("Wayland portal returned no video streams")?;
                let node_id = stream.pipe_wire_node_id();
                let pw_fd = proxy
                    .open_pipe_wire_remote(&session)
                    .await
                    .context("failed to open PipeWire remote fd")?;
                Ok((node_id, pw_fd))
            }
            .await;

            match stream_res {
                Ok((node_id, pw_fd)) => Ok((proxy, session, node_id, pw_fd)),
                Err(err) => {
                    let _ = session.close().await;
                    Err(err)
                }
            }
        }
        .await;

        let (_proxy, session, node_id, pw_fd) = match portal_res {
            Ok(v) => v,
            Err(err) => {
                if attempt > 0 && attempt < MAX_PIPEWIRE_STARTUP_RETRIES {
                    tracing::warn!(
                        "Wayland portal reconnect failed on retry attempt {}/{}: {err:#}; retrying...",
                        attempt + 1,
                        MAX_PIPEWIRE_STARTUP_RETRIES + 1
                    );
                    if let Some((reader, _)) = ipc_pair.as_mut()
                        && sleep_or_stop(
                            reader,
                            PIPEWIRE_STARTUP_RETRY_DELAY,
                            &mut current_path,
                            &mut current_quality,
                        )
                        .await
                    {
                        return Ok(());
                    }
                    continue;
                }
                if let Some((_, writer)) = ipc_pair.as_mut() {
                    let _ = write_ipc_msg(writer, &IpcMessage::Error(format!("{err:#}"))).await;
                }
                return Err(err);
            }
        };

        if ipc_pair.is_none() {
            let stream = UnixStream::connect(&args.socket)
                .await
                .with_context(|| format!("failed to connect to UDS {}", args.socket.display()))?;
            let (read_half, write_half) = stream.into_split();
            ipc_pair = Some((IpcReader::new(read_half), write_half));
        }
        let (reader, writer) = ipc_pair.as_mut().expect("ipc_pair initialized above");

        let setup_res: Result<_> = (|| {
            let parse = parser_element(args.choice.codec);
            let pipeline_str = if args.choice.tx_hw {
                let enc = pick_linux_hw_encoder(args.choice.codec).ok_or_else(|| {
                    anyhow::anyhow!("no Linux HW encoder found for {}", args.choice.codec)
                })?;
                let effective_max_height = if !args.choice.rx_hw {
                    if args.max_height > 0 {
                        args.max_height
                    } else {
                        1080
                    }
                } else {
                    args.max_height
                };
                let has_cuda_convertscale =
                    has_element("cudaupload") && has_element("cudaconvertscale");
                let raw_format = if enc.starts_with("va") {
                    preferred_va_tx_raw_format(args.choice.codec, args.hevc_profile)
                } else {
                    preferred_tx_raw_format(args.choice.codec, args.hevc_profile)
                };
                format_linux_hw_tx_pipeline(
                    pw_fd.as_raw_fd(),
                    node_id,
                    enc,
                    parse,
                    fps_cap,
                    effective_max_height,
                    has_cuda_convertscale,
                    raw_format,
                )
            } else {
                let initial_plan = compute_bitrate(BitrateInput {
                    width: 0,
                    height: 0,
                    fps: args.fps,
                    codec: args.choice,
                    path: current_path,
                    quality: current_quality,
                });
                let sw_max_height = if args.max_height > 0 {
                    args.max_height
                } else {
                    1080
                };
                let enc = sw_encoder_element(initial_plan.target_kbps, args.fps, args.threads)?;
                let cap_str = format_pipewire_fps_cap(fps_cap);
                let scale_caps = sw_scale_caps(sw_max_height);
                format!(
                    "pipewiresrc name=pwsrc fd={} path={node_id} always-copy=true do-timestamp=true ! \
                     {cap_str}videoscale ! \
                     {scale_caps} ! videoconvert ! \
                     {TX_PRE_ENC_QUEUE} ! \
                     {enc} ! \
                     {parse} name=parse ! appsink name=sink sync=false drop=true max-buffers=2",
                    pw_fd.as_raw_fd(),
                )
            };

            let (pipeline, bitrate_controller, stream_info_rx) =
                build_tx_pipeline(&args, current_path, current_quality, &pipeline_str)?;
            // PipeWire + xdg-desktop-portal-wlr stamps buffer PTS with raw CLOCK_MONOTONIC uptime;
            // after our Paused settle, GstPipeline's base_time is also CLOCK_MONOTONIC, which would
            // cause GstBaseSrc::do_sync to wait for `base_time + pts` (~system uptime). Since
            // pipewiresrc is already paced live by PipeWire and appsink uses sync=false, disable
            // pipeline clock synchronization on this capture pipeline.
            pipeline.use_clock(None::<&gst::Clock>);
            attach_corrupted_buffer_drop_probe(&pipeline);
            let telemetry = Arc::new(PipelineTelemetry::new_tx());
            attach_tx_probes(&pipeline, &telemetry);
            let (tx, rx) = mpsc::channel(32);
            let (appsink, frame_counter) = attach_appsink_counted_telemetry(
                &pipeline,
                args.choice.codec,
                tx,
                Arc::clone(&telemetry),
            )?;
            Ok((
                pipeline,
                bitrate_controller,
                stream_info_rx,
                telemetry,
                rx,
                appsink,
                frame_counter,
            ))
        })();

        let (pipeline, bitrate_controller, stream_info_rx, telemetry, rx, appsink, frame_counter) =
            match setup_res {
                Ok(v) => v,
                Err(err) => {
                    tracing::error!("Linux TX pipeline setup failed: {err:#}");
                    let _ = write_ipc_msg(writer, &IpcMessage::Error(format!("{err:#}"))).await;
                    drop(pw_fd);
                    let _ = session.close().await;
                    return Err(err);
                }
            };

        let reason = run_pipeline_on_ipc(
            reader,
            writer,
            pipeline,
            PipelineRunOpts {
                appsink: Some(appsink),
                appsrc: None,
                out_rx: rx,
                extra_stop_rx: None,
                tx_frame_counter: Some(frame_counter),
                bitrate_controller,
                stream_info_rx,
                paused_settle: Some(PIPEWIRE_PAUSED_SETTLE),
                telemetry: Some(telemetry),
            },
        )
        .await?;

        drop(pw_fd);
        let _ = session.close().await;

        match reason {
            PipelineStopReason::Error {
                message,
                tx_frames_sent: 0,
            } if !used_fps_fallback
                && is_pipewire_format_negotiation_error(&message)
                && attempt < MAX_PIPEWIRE_STARTUP_RETRIES =>
            {
                used_fps_fallback = true;
                fps_cap = if has_element("videorate") {
                    LinuxFpsCap::VideoRateDropOnly(args.fps)
                } else {
                    LinuxFpsCap::Unconstrained
                };
                tracing::warn!(
                    "PipeWire rejected max-framerate={}/1 before first frame ({message}); retrying with {fps_cap:?} on a fresh portal stream",
                    args.fps
                );
            }
            PipelineStopReason::Error {
                message,
                tx_frames_sent: 0,
            } if is_transient_pipewire_startup_error(&message)
                && attempt < MAX_PIPEWIRE_STARTUP_RETRIES =>
            {
                tracing::warn!(
                    "PipeWire/portal startup error before first frame (attempt {}/{}): {message}; retrying after {:?}...",
                    attempt + 1,
                    MAX_PIPEWIRE_STARTUP_RETRIES + 1,
                    PIPEWIRE_STARTUP_RETRY_DELAY
                );
                if sleep_or_stop(
                    reader,
                    PIPEWIRE_STARTUP_RETRY_DELAY,
                    &mut current_path,
                    &mut current_quality,
                )
                .await
                {
                    break;
                }
            }
            PipelineStopReason::Error { message, .. } => {
                tracing::error!("{message}");
                let _ = write_ipc_msg(writer, &IpcMessage::Error(message)).await;
                break;
            }
            PipelineStopReason::Stopped
            | PipelineStopReason::Eos
            | PipelineStopReason::ViewerClosed => break,
        }
    }

    Ok(())
}

/// Drop empty or `CORRUPTED` buffers emitted by `pipewiresrc` (e.g. the aborted initial frame
/// returned by `xdg-desktop-portal-wlr` across `STREAMING -> PAUSED`) before they reach VA-API.
fn attach_corrupted_buffer_drop_probe(pipeline: &gst::Pipeline) {
    let Some(pwsrc) = pipeline.by_name("pwsrc") else {
        return;
    };
    let Some(pad) = pwsrc.static_pad("src") else {
        return;
    };
    pad.add_probe(gst::PadProbeType::BUFFER, |_pad, info| {
        if let Some(gst::PadProbeData::Buffer(ref buf)) = info.data
            && (buf.flags().contains(gst::BufferFlags::CORRUPTED) || buf.size() == 0)
        {
            tracing::debug!(
                "dropping corrupted/empty PipeWire startup buffer (size={}, flags={:?})",
                buf.size(),
                buf.flags()
            );
            return gst::PadProbeReturn::Drop;
        }
        gst::PadProbeReturn::Ok
    });
}

fn build_tx_pipeline(
    args: &WorkerArgs,
    path: TransportPath,
    quality: QualityPreset,
    pipeline_str: &str,
) -> Result<(
    gst::Pipeline,
    Option<AdaptiveBitrateController>,
    Option<mpsc::UnboundedReceiver<StreamInfo>>,
)> {
    tracing::info!("linux TX pipeline: {pipeline_str}");
    let pipeline = gst::parse::launch(pipeline_str)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow::anyhow!("expected GstPipeline"))?;

    let rate_control = if args.choice.tx_hw {
        pipeline
            .by_name("enc")
            .map(|enc_el| configure_hw_rate_control(&enc_el, args.fps))
            .unwrap_or_else(|| "default".to_string())
    } else {
        "sw".to_string()
    };

    if let Some(parse_el) = pipeline.by_name("parse") {
        set_i32_prop_if_matching(&parse_el, "config-interval", -1);
    }

    let (controller, info_rx) = AdaptiveBitrateController::attach(
        &pipeline,
        args.choice,
        args.fps,
        path,
        quality,
        rate_control,
    )
    .map(|(c, rx)| (Some(c), Some(rx)))
    .unwrap_or((None, None));

    Ok((pipeline, controller, info_rx))
}

pub(crate) fn is_wayland_window_closed_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("output window was closed") || lower.contains("on_window_closed")
}

fn format_linux_rx_pipeline(parse: &str, dec: &str, has_vapostproc: bool) -> String {
    let post_dec = if dec.starts_with("va") && has_vapostproc {
        "vapostproc"
    } else {
        "videoconvert"
    };
    format!(
        "appsrc name=src ! {parse} name=parse ! {dec} name=dec ! {post_dec} ! waylandsink name=vsink sync=false"
    )
}

async fn run_rx(args: WorkerArgs) -> Result<()> {
    let parse = parser_element(args.choice.codec);
    let dec = if args.choice.rx_hw {
        pick_linux_hw_decoder(args.choice.codec)
            .ok_or_else(|| anyhow::anyhow!("no Linux HW decoder found for {}", args.choice.codec))?
            .to_string()
    } else {
        if args.choice.codec != Codec::H264 {
            bail!("software RX fallback only supports H.264");
        }
        sw_decoder_element(args.threads)?
    };

    let pipeline_str = format_linux_rx_pipeline(parse, &dec, has_element("vapostproc"));
    tracing::info!("linux RX pipeline: {pipeline_str}");
    let pipeline = gst::parse::launch(&pipeline_str)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow::anyhow!("expected GstPipeline"))?;

    let telemetry = Arc::new(PipelineTelemetry::new_rx());
    attach_rx_probes(&pipeline, &telemetry);
    let appsrc = get_appsrc(&pipeline, args.choice.codec)?;
    let (_tx, rx) = mpsc::channel(1);
    let stream = UnixStream::connect(&args.socket)
        .await
        .with_context(|| format!("failed to connect to UDS {}", args.socket.display()))?;
    let (read_half, mut writer) = stream.into_split();
    let mut reader = IpcReader::new(read_half);

    let reason = run_pipeline_on_ipc(
        &mut reader,
        &mut writer,
        pipeline,
        PipelineRunOpts {
            appsink: None,
            appsrc: Some(appsrc),
            out_rx: rx,
            extra_stop_rx: None,
            tx_frame_counter: None,
            bitrate_controller: None,
            stream_info_rx: None,
            paused_settle: None,
            telemetry: Some(telemetry),
        },
    )
    .await?;

    if let PipelineStopReason::Error { message, .. } = reason {
        if is_wayland_window_closed_error(&message) {
            tracing::info!("Wayland viewer window closed by user");
            let _ = write_ipc_msg(&mut writer, &IpcMessage::ViewerClosed).await;
        } else {
            tracing::error!("{message}");
            let _ = write_ipc_msg(&mut writer, &IpcMessage::Error(message)).await;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_wayland_viewer_window_closed_error() {
        let real_err = "GStreamer error: Output window was closed \
                        (../gstreamer/subprojects/gst-plugins-bad/ext/wayland/gstwaylandsink.c(959): \
                        on_window_closed (): /GstPipeline:pipeline0/GstWaylandSink:waylandsink0)";
        assert!(is_wayland_window_closed_error(real_err));
        assert!(!is_wayland_window_closed_error(
            "GStreamer error: stream error: target not found (gstpipewiresrc.c)"
        ));
    }

    #[test]
    fn detects_transient_pipewire_target_not_found_startup_error() {
        let real_err = "GStreamer error: stream error: target not found \
                        (../pipewire/src/gst/gstpipewiresrc.c(933): on_state_changed (): \
                        /GstPipeline:pipeline0/GstPipeWireSrc:pipewiresrc0)";
        assert!(is_transient_pipewire_startup_error(real_err));
        assert!(!is_transient_pipewire_startup_error(
            "GStreamer error: Output window was closed (gstwaylandsink.c)"
        ));
        assert!(!is_transient_pipewire_startup_error(
            "GStreamer error: Internal data stream error (not-negotiated)"
        ));
    }

    #[test]
    fn corrupted_buffer_probe_drops_corrupted_and_empty_keeps_valid() {
        use gstreamer_app::{AppSink, AppSrc};

        gst::init().unwrap();
        let pipeline = gst::parse::launch("appsrc name=pwsrc ! appsink name=sink sync=false")
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
        attach_corrupted_buffer_drop_probe(&pipeline);

        let src = pipeline
            .by_name("pwsrc")
            .unwrap()
            .downcast::<AppSrc>()
            .unwrap();
        let sink = pipeline
            .by_name("sink")
            .unwrap()
            .downcast::<AppSink>()
            .unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();

        // 1. Corrupted non-empty buffer -> dropped
        let mut corrupted = gst::Buffer::from_slice(vec![1u8, 2, 3, 4]);
        corrupted
            .get_mut()
            .unwrap()
            .set_flags(gst::BufferFlags::CORRUPTED);
        src.push_buffer(corrupted).unwrap();

        // 2. Empty buffer -> dropped
        src.push_buffer(gst::Buffer::new()).unwrap();

        // 3. Valid buffer -> passes through
        src.push_buffer(gst::Buffer::from_slice(vec![9u8, 8, 7]))
            .unwrap();
        src.end_of_stream().unwrap();

        let sample = sink
            .try_pull_sample(gst::ClockTime::from_seconds(1))
            .expect("expected valid buffer to pass probe");
        let map = sample.buffer().unwrap().map_readable().unwrap();
        assert_eq!(map.as_slice(), &[9u8, 8, 7]);
        assert!(sink.try_pull_sample(gst::ClockTime::from_mseconds(50)).is_none());

        let _ = pipeline.set_state(gst::State::Null);
    }

    #[test]
    fn detects_pipewire_format_negotiation_errors() {
        let gnome_err = "GStreamer error: stream error: no more output formats \
                         (../src/gst/gstpipewiresrc.c(929): on_state_changed (): \
                         /GstPipeline:pipeline0/GstPipeWireSrc:pwsrc)";
        let wlr_err = "GStreamer error: stream error: no more input formats \
                       (../pipewire/src/gst/gstpipewiresrc.c(933): on_state_changed (): \
                       /GstPipeline:pipeline0/GstPipeWireSrc:pwsrc)";
        assert!(is_pipewire_format_negotiation_error(gnome_err));
        assert!(is_pipewire_format_negotiation_error(wlr_err));
        assert!(!is_pipewire_format_negotiation_error(
            "GStreamer error: stream error: target not found (gstpipewiresrc.c)"
        ));
        assert!(!is_pipewire_format_negotiation_error(
            "GStreamer error: not-negotiated (vah265dec)"
        ));
    }

    #[test]
    fn hw_tx_pipeline_formats_vaapi_and_nvidia_paths() {
        let va_native = format_linux_hw_tx_pipeline(
            7,
            42,
            "vah264enc",
            "h264parse",
            LinuxFpsCap::PipeWireMaxFps(60),
            0,
            true,
            Some("NV12"),
        );
        assert!(va_native.contains(
            "video/x-raw,max-framerate=60/1 ! videoconvert ! vapostproc ! video/x-raw(ANY),format=NV12,pixel-aspect-ratio=1/1 ! queue max-size-buffers=2"
        ));
        assert!(!va_native.contains("height=[1,"));

        let va_videorate = format_linux_hw_tx_pipeline(
            7,
            42,
            "vah265enc",
            "h265parse",
            LinuxFpsCap::VideoRateDropOnly(120),
            0,
            true,
            Some("NV12"),
        );
        assert!(va_videorate.contains(
            "video/x-raw ! videorate drop-only=true max-rate=120 ! videoconvert ! vapostproc !"
        ));
        assert!(!va_videorate.contains("max-framerate="));

        let va_unconstrained = format_linux_hw_tx_pipeline(
            7,
            42,
            "vah265enc",
            "h265parse",
            LinuxFpsCap::Unconstrained,
            0,
            true,
            Some("NV12"),
        );
        assert!(
            va_unconstrained
                .contains("do-timestamp=true ! video/x-raw ! videoconvert ! vapostproc !")
        );
        assert!(!va_unconstrained.contains("max-framerate="));
        assert!(!va_unconstrained.contains("videorate"));

        let va_downscale = format_linux_hw_tx_pipeline(
            7,
            42,
            "vah265enc",
            "h265parse",
            LinuxFpsCap::PipeWireMaxFps(60),
            1080,
            true,
            Some("NV12"),
        );
        assert!(va_downscale.contains(
            "videoconvert ! vapostproc ! video/x-raw(ANY),format=NV12,height=[1,1080],pixel-aspect-ratio=1/1 !"
        ));

        let va_444 = format_linux_hw_tx_pipeline(
            7,
            42,
            "vah265enc",
            "h265parse",
            LinuxFpsCap::PipeWireMaxFps(60),
            0,
            true,
            Some("VUYA"),
        );
        assert!(va_444.contains(
            "videoconvert ! vapostproc ! video/x-raw(ANY),format=VUYA,pixel-aspect-ratio=1/1 ! queue max-size-buffers=2"
        ));
        assert!(!va_444.contains("format=NV12"));

        let nv_cuda_native = format_linux_hw_tx_pipeline(
            7,
            42,
            "nvh264enc",
            "h264parse",
            LinuxFpsCap::PipeWireMaxFps(60),
            0,
            true,
            Some("NV12"),
        );
        assert!(nv_cuda_native.contains(
            "cudaupload ! cudaconvertscale ! video/x-raw(memory:CUDAMemory),format=NV12,pixel-aspect-ratio=1/1 !"
        ));
        assert!(!nv_cuda_native.contains("height=[1,"));

        let nv_cuda_hevc_444 = format_linux_hw_tx_pipeline(
            7,
            42,
            "nvh265enc",
            "h265parse",
            LinuxFpsCap::PipeWireMaxFps(60),
            0,
            true,
            None,
        );
        assert!(nv_cuda_hevc_444.contains(
            "cudaupload ! cudaconvertscale ! video/x-raw(memory:CUDAMemory),pixel-aspect-ratio=1/1 !"
        ));
        assert!(!nv_cuda_hevc_444.contains("format=NV12"));

        let nv_cuda_downscale = format_linux_hw_tx_pipeline(
            7,
            42,
            "nvautogpuh265enc",
            "h265parse",
            LinuxFpsCap::PipeWireMaxFps(60),
            1080,
            true,
            Some("NV12"),
        );
        assert!(nv_cuda_downscale.contains(
            "cudaupload ! cudaconvertscale ! video/x-raw(memory:CUDAMemory),format=NV12,height=[1,1080],pixel-aspect-ratio=1/1 !"
        ));

        let nv_cpu_fallback = format_linux_hw_tx_pipeline(
            7,
            42,
            "nvh264enc",
            "h264parse",
            LinuxFpsCap::PipeWireMaxFps(30),
            1080,
            false,
            Some("NV12"),
        );
        assert!(nv_cpu_fallback.contains(
            "videoscale ! video/x-raw,height=[1,1080],pixel-aspect-ratio=1/1 ! videoconvert ! video/x-raw,format=NV12 !"
        ));
        assert!(!nv_cpu_fallback.contains("cudaupload"));

        let nv_cpu_hevc_main = format_linux_hw_tx_pipeline(
            7,
            42,
            "nvh265enc",
            "h265parse",
            LinuxFpsCap::PipeWireMaxFps(30),
            0,
            false,
            Some("NV12"),
        );
        assert!(nv_cpu_hevc_main.contains(
            "videoscale ! video/x-raw,pixel-aspect-ratio=1/1 ! videoconvert ! video/x-raw,format=NV12 !"
        ));
    }

    #[test]
    fn rx_pipeline_inserts_post_decoder_converter_for_va_and_sw() {
        let va_rx = format_linux_rx_pipeline("h265parse", "vah265dec", true);
        assert_eq!(
            va_rx,
            "appsrc name=src ! h265parse name=parse ! vah265dec name=dec ! vapostproc ! waylandsink name=vsink sync=false"
        );

        let va_no_vpp = format_linux_rx_pipeline("h265parse", "vah265dec", false);
        assert!(va_no_vpp.contains("vah265dec name=dec ! videoconvert ! waylandsink"));

        let sw_rx = format_linux_rx_pipeline("h264parse", "avdec_h264 max-threads=4", true);
        assert!(sw_rx.contains("avdec_h264 max-threads=4 name=dec ! videoconvert ! waylandsink"));

        let nv_rx = format_linux_rx_pipeline("h265parse", "nvh265dec", true);
        assert!(nv_rx.contains("nvh265dec name=dec ! videoconvert ! waylandsink"));
    }
}
