use crate::common::{
    AdaptiveBitrateController, MonitorRect, PipelineRunOpts, PipelineStopReason, PipelineTelemetry,
    TX_PRE_ENC_QUEUE, WorkerArgs, WorkerMode, X11CaptureTarget, attach_appsink_counted_telemetry,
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
use std::ffi::OsStr;
use std::os::fd::AsRawFd;
use std::process::Command;
use std::sync::atomic::{AtomicPtr, AtomicU8, Ordering};
use std::sync::{Arc, Once};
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LinuxDisplaySession {
    Wayland,
    X11,
    None,
}

pub(crate) fn detect_display_session(
    wayland_display: Option<&OsStr>,
    display: Option<&OsStr>,
) -> LinuxDisplaySession {
    if wayland_display.is_some_and(|v| !v.is_empty()) {
        LinuxDisplaySession::Wayland
    } else if display.is_some_and(|v| !v.is_empty()) {
        LinuxDisplaySession::X11
    } else {
        LinuxDisplaySession::None
    }
}

fn current_display_session() -> LinuxDisplaySession {
    let wl = std::env::var_os("WAYLAND_DISPLAY");
    let x11 = std::env::var_os("DISPLAY");
    detect_display_session(wl.as_deref(), x11.as_deref())
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct X11Monitor {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

fn parse_signed_coord(s: &str) -> Option<(i32, &str)> {
    // Some XRandR versions emit `+-1920+0` for negative offsets.
    let s = s.strip_prefix('+').filter(|r| r.starts_with('-')).unwrap_or(s);
    let (sign, rest) = match s.as_bytes().first()? {
        b'+' => (1i32, &s[1..]),
        b'-' => (-1i32, &s[1..]),
        _ => return None,
    };
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    let mag: i32 = rest[..end].parse().ok()?;
    Some((sign.saturating_mul(mag), &rest[end..]))
}

fn parse_xrandr_geometry(geom: &str) -> Option<(i32, i32, u32, u32)> {
    let (w_part, rest) = geom.split_once('x')?;
    let w_digits_end = w_part
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(w_part.len());
    let width: u32 = w_part[..w_digits_end].parse().ok()?;

    let h_end = rest.find(['+', '-']).unwrap_or(rest.len());
    let h_part = &rest[..h_end];
    let h_digits_end = h_part
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(h_part.len());
    let height: u32 = h_part[..h_digits_end].parse().ok()?;
    if width == 0 || height == 0 {
        return None;
    }

    let (x, after_x) = parse_signed_coord(&rest[h_end..])?;
    let (y, after_y) = parse_signed_coord(after_x)?;
    if !after_y.is_empty() {
        return None;
    }
    Some((x, y, width, height))
}

pub(crate) fn parse_xrandr_listmonitors(output: &str) -> Vec<X11Monitor> {
    let mut monitors = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        let Some((idx_part, rest)) = trimmed.split_once(':') else {
            continue;
        };
        if idx_part.is_empty() || !idx_part.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let tokens: Vec<&str> = rest.split_whitespace().collect();
        if tokens.len() < 3 {
            continue;
        }
        let flags = tokens[0];
        let geom = tokens[1];
        let name = tokens[2];
        let Some((x, y, width, height)) = parse_xrandr_geometry(geom) else {
            continue;
        };
        monitors.push(X11Monitor {
            name: name.to_string(),
            x,
            y,
            width,
            height,
            primary: flags.contains('*'),
        });
    }
    monitors
}

pub(crate) fn pick_default_monitor_index(monitors: &[X11Monitor]) -> Option<usize> {
    if monitors.is_empty() {
        return None;
    }
    monitors
        .iter()
        .position(|m| m.primary)
        .or_else(|| monitors.iter().position(|m| m.x == 0 && m.y == 0))
        .or(Some(0))
}

pub fn list_x11_monitors() -> Vec<X11Monitor> {
    if current_display_session() != LinuxDisplaySession::X11 {
        return Vec::new();
    }
    let Ok(out) = Command::new("xrandr").arg("--listmonitors").output() else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_xrandr_listmonitors(&stdout)
}

fn resolve_x11_capture_rect(
    target: X11CaptureTarget,
    monitors: &[X11Monitor],
) -> Result<Option<MonitorRect>> {
    match target {
        X11CaptureTarget::Full => Ok(None),
        X11CaptureTarget::Rect(rect) => {
            if monitors.is_empty() {
                return Ok(Some(rect));
            }
            let max_x = monitors
                .iter()
                .map(|m| (m.x as i64).saturating_add(m.width as i64))
                .max()
                .unwrap_or(0);
            let max_y = monitors
                .iter()
                .map(|m| (m.y as i64).saturating_add(m.height as i64))
                .max()
                .unwrap_or(0);
            let x0 = (rect.x as i64).max(0);
            let y0 = (rect.y as i64).max(0);
            let x1 = (rect.x as i64)
                .saturating_add(rect.width as i64)
                .min(max_x);
            let y1 = (rect.y as i64)
                .saturating_add(rect.height as i64)
                .min(max_y);
            // Refuse completely off-desktop rects instead of letting `ximagesrc` silently fall
            // back to capturing the entire root desktop when a chosen monitor is unplugged.
            if x1 - x0 < 2 || y1 - y0 < 2 {
                bail!(
                    "selected X11 monitor region {}x{}@({},{}) is outside the active desktop ({}x{}); run /pick-screen",
                    rect.width,
                    rect.height,
                    rect.x,
                    rect.y,
                    max_x,
                    max_y
                );
            }
            Ok(Some(MonitorRect {
                x: x0.min(i32::MAX as i64) as i32,
                y: y0.min(i32::MAX as i64) as i32,
                width: (x1 - x0).min(i32::MAX as i64) as u32,
                height: (y1 - y0).min(i32::MAX as i64) as u32,
            }))
        }
        X11CaptureTarget::Auto => {
            if monitors.len() < 2 {
                return Ok(None);
            }
            Ok(pick_default_monitor_index(monitors).map(|idx| {
                let m = &monitors[idx];
                MonitorRect {
                    x: m.x,
                    y: m.y,
                    width: m.width,
                    height: m.height,
                }
            }))
        }
    }
}

fn format_ximagesrc(rect: Option<MonitorRect>) -> Result<String> {
    let Some(r) = rect else {
        return Ok("ximagesrc name=capsrc use-damage=false show-pointer=true".to_string());
    };
    let startx = (r.x as i64).clamp(0, i32::MAX as i64);
    let starty = (r.y as i64).clamp(0, i32::MAX as i64);
    let endx = (r.x as i64)
        .saturating_add(r.width as i64)
        .saturating_sub(1);
    let endy = (r.y as i64)
        .saturating_add(r.height as i64)
        .saturating_sub(1);
    // `ximagesrc` treats endx=0 / endy=0 as "bottom right of screen", so reject regions that
    // collapse to 0 or 1 pixel instead of silently sharing the full desktop.
    if endx <= startx || endy <= starty {
        bail!(
            "X11 capture rect {}x{}@({},{}) collapses to an invalid/empty region",
            r.width,
            r.height,
            r.x,
            r.y
        );
    }
    let endx = endx.min(i32::MAX as i64);
    let endy = endy.min(i32::MAX as i64);
    Ok(format!(
        "ximagesrc name=capsrc use-damage=false show-pointer=true startx={startx} starty={starty} endx={endx} endy={endy}"
    ))
}

pub(crate) fn x11_rx_sink_candidates(has_xv: bool, has_ximage: bool) -> Result<Vec<&'static str>> {
    let mut sinks = Vec::with_capacity(2);
    if has_xv {
        sinks.push("xvimagesink");
    }
    if has_ximage {
        sinks.push("ximagesink");
    }
    if sinks.is_empty() {
        bail!("neither xvimagesink nor ximagesink GStreamer plugin is installed");
    }
    Ok(sinks)
}

pub(crate) fn is_xv_unavailable_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    if lower.contains("could not open") || lower.contains("failed to open") {
        return false;
    }
    lower.contains("no xv port available")
        || lower.contains("could not initialise xv output")
        || lower.contains("could not initialize xv output")
        || (lower.contains("xvimagesink") && lower.contains("no xv"))
}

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

fn format_linux_hw_tx_pre_enc(
    enc: &str,
    max_height: u32,
    has_cuda_convertscale: bool,
    raw_format: Option<&str>,
) -> String {
    if enc.starts_with("va") {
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
    let pre_enc = format_linux_hw_tx_pre_enc(enc, max_height, has_cuda_convertscale, raw_format);
    let cap_str = format_pipewire_fps_cap(fps_cap);

    format!(
        "pipewiresrc name=pwsrc fd={fd} path={node_id} always-copy=true do-timestamp=true ! \
         {cap_str}{pre_enc} ! {TX_PRE_ENC_QUEUE} ! \
         {enc} name=enc ! {parse} name=parse ! appsink name=sink sync=false drop=true max-buffers=8"
    )
}

#[allow(clippy::too_many_arguments)]
fn format_x11_hw_tx_pipeline(
    rect: Option<MonitorRect>,
    fps: u32,
    enc: &str,
    parse: &str,
    max_height: u32,
    has_cuda_convertscale: bool,
    raw_format: Option<&str>,
) -> Result<String> {
    let src = format_ximagesrc(rect)?;
    let pre_enc = format_linux_hw_tx_pre_enc(enc, max_height, has_cuda_convertscale, raw_format);
    Ok(format!(
        "{src} ! video/x-raw,framerate={fps}/1 ! {pre_enc} ! {TX_PRE_ENC_QUEUE} ! \
         {enc} name=enc ! {parse} name=parse ! appsink name=sink sync=false drop=true max-buffers=8"
    ))
}

fn format_x11_sw_tx_pipeline(
    rect: Option<MonitorRect>,
    fps: u32,
    max_height: u32,
    enc: &str,
    parse: &str,
) -> Result<String> {
    let src = format_ximagesrc(rect)?;
    let scale_caps = sw_scale_caps(max_height);
    Ok(format!(
        "{src} ! video/x-raw,framerate={fps}/1 ! videoscale ! {scale_caps} ! videoconvert ! \
         {TX_PRE_ENC_QUEUE} ! {enc} ! {parse} name=parse ! appsink name=sink sync=false drop=true max-buffers=2"
    ))
}

async fn run_x11_tx(args: WorkerArgs) -> Result<()> {
    if !has_element("ximagesrc") {
        bail!("ximagesrc GStreamer plugin is not installed (needed for X11 screen capture)");
    }
    let current_path = args.transport_path;
    let current_quality = args.quality;
    let monitors = list_x11_monitors();
    let rect = resolve_x11_capture_rect(args.x11_capture, &monitors)?;
    tracing::info!("X11 capture rect: {rect:?} (requested={:?})", args.x11_capture);

    let parse = parser_element(args.choice.codec);
    let pipeline_str = if args.choice.tx_hw {
        let enc = pick_linux_hw_encoder(args.choice.codec)
            .ok_or_else(|| anyhow::anyhow!("no Linux HW encoder found for {}", args.choice.codec))?;
        let effective_max_height = if !args.choice.rx_hw {
            if args.max_height > 0 {
                args.max_height
            } else {
                1080
            }
        } else {
            args.max_height
        };
        let has_cuda_convertscale = has_element("cudaupload") && has_element("cudaconvertscale");
        let raw_format = if enc.starts_with("va") {
            preferred_va_tx_raw_format(args.choice.codec, args.hevc_profile)
        } else {
            preferred_tx_raw_format(args.choice.codec, args.hevc_profile)
        };
        format_x11_hw_tx_pipeline(
            rect,
            args.fps,
            enc,
            parse,
            effective_max_height,
            has_cuda_convertscale,
            raw_format,
        )?
    } else {
        let initial_plan = compute_bitrate(BitrateInput {
            width: rect.map(|r| r.width).unwrap_or(0),
            height: rect.map(|r| r.height).unwrap_or(0),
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
        format_x11_sw_tx_pipeline(rect, args.fps, sw_max_height, &enc, parse)?
    };

    let (pipeline, bitrate_controller, stream_info_rx) =
        build_tx_pipeline(&args, current_path, current_quality, &pipeline_str)?;
    let telemetry = Arc::new(PipelineTelemetry::new_tx());
    attach_tx_probes(&pipeline, &telemetry);
    let (tx, rx) = mpsc::channel(32);
    let appsink =
        attach_appsink_telemetry(&pipeline, args.choice.codec, tx, Arc::clone(&telemetry))?;
    run_ipc_pipeline_loop_with_telemetry(
        &args.socket,
        pipeline,
        Some(appsink),
        None,
        rx,
        None,
        bitrate_controller,
        stream_info_rx,
        Some(telemetry),
    )
    .await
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

    match current_display_session() {
        LinuxDisplaySession::Wayland => {}
        LinuxDisplaySession::X11 => return run_x11_tx(args).await,
        LinuxDisplaySession::None => {
            bail!("neither WAYLAND_DISPLAY nor DISPLAY is set; cannot capture Linux screen")
        }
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

#[cfg(test)]
fn format_linux_rx_pipeline(parse: &str, dec: &str, has_vapostproc: bool) -> String {
    format_linux_rx_pipeline_with_sink(parse, dec, has_vapostproc, "waylandsink")
}

fn format_linux_rx_pipeline_with_sink(
    parse: &str,
    dec: &str,
    has_vapostproc: bool,
    sink: &str,
) -> String {
    let post_dec = if dec.starts_with("va") && has_vapostproc {
        if sink == "waylandsink" {
            "vapostproc"
        } else {
            "vapostproc ! videoconvert"
        }
    } else {
        "videoconvert"
    };
    format!(
        "appsrc name=src ! {parse} name=parse ! {dec} name=dec ! {post_dec} ! {sink} name=vsink sync=false"
    )
}

const X11_BAD_VALUE: u8 = 2;
const XINPUT_MINOR_SELECT_EVENTS: u8 = 46;

/// Returns true for GStreamer releases affected by the upstream `ximagesink` bug where
/// `XISelectEvents` receives an uninitialized mask (fixed in 1.22.12 and 1.24.3).
pub(crate) fn needs_ximagesink_xi2_error_guard(version: (u32, u32, u32, u32)) -> bool {
    let (major, minor, micro, _) = version;
    major == 1 && ((minor == 22 && micro < 12) || (minor == 24 && micro < 3))
}

pub(crate) fn should_ignore_xi2_select_events_error(
    error_code: u8,
    request_code: u8,
    minor_code: u8,
    xi_major_opcode: u8,
) -> bool {
    xi_major_opcode != 0
        && error_code == X11_BAD_VALUE
        && request_code == xi_major_opcode
        && minor_code == XINPUT_MINOR_SELECT_EVENTS
}

#[repr(C)]
struct XErrorEvent {
    type_: libc::c_int,
    display: *mut libc::c_void,
    resourceid: libc::c_ulong,
    serial: libc::c_ulong,
    error_code: libc::c_uchar,
    request_code: libc::c_uchar,
    minor_code: libc::c_uchar,
}

type XErrorHandler = unsafe extern "C" fn(*mut libc::c_void, *mut XErrorEvent) -> libc::c_int;
type XOpenDisplayFn = unsafe extern "C" fn(*const libc::c_char) -> *mut libc::c_void;
type XQueryExtensionFn = unsafe extern "C" fn(
    *mut libc::c_void,
    *const libc::c_char,
    *mut libc::c_int,
    *mut libc::c_int,
    *mut libc::c_int,
) -> libc::c_int;
type XCloseDisplayFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;
type XSetErrorHandlerFn = unsafe extern "C" fn(XErrorHandler) -> Option<XErrorHandler>;

static XI_MAJOR_OPCODE: AtomicU8 = AtomicU8::new(0);
static PREV_X_ERROR_HANDLER: AtomicPtr<libc::c_void> = AtomicPtr::new(std::ptr::null_mut());
static INSTALL_XI2_GUARD: Once = Once::new();

unsafe extern "C" fn x11_xi2_error_handler(
    display: *mut libc::c_void,
    event: *mut XErrorEvent,
) -> libc::c_int {
    if !event.is_null() {
        let ev = unsafe { &*event };
        if should_ignore_xi2_select_events_error(
            ev.error_code,
            ev.request_code,
            ev.minor_code,
            XI_MAJOR_OPCODE.load(Ordering::Acquire),
        ) {
            return 0;
        }
    }
    let prev = PREV_X_ERROR_HANDLER.load(Ordering::Acquire);
    if !prev.is_null() {
        let handler: XErrorHandler = unsafe { std::mem::transmute(prev) };
        return unsafe { handler(display, event) };
    }
    0
}

/// Installs a narrow process-global `XSetErrorHandler` (via lazy `dlopen("libX11.so.6")`)
/// so unpatched GStreamer `ximagesink` (`1.22.0..1.22.11`, `1.24.0..1.24.2`) does not abort
/// the RX worker with `BadValue` on `XISelectEvents`, while preserving `WM_DELETE_WINDOW`
/// and `Expose` handling via core X11.
fn install_ximagesink_xi2_error_guard(version: (u32, u32, u32, u32)) {
    INSTALL_XI2_GUARD.call_once(|| unsafe {
        let lib = libc::dlopen(c"libX11.so.6".as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
        if lib.is_null() {
            return;
        }
        // Intentionally leak `lib` for process lifetime so `PREV_X_ERROR_HANDLER` stays valid.
        let open_sym = libc::dlsym(lib, c"XOpenDisplay".as_ptr());
        let query_sym = libc::dlsym(lib, c"XQueryExtension".as_ptr());
        let close_sym = libc::dlsym(lib, c"XCloseDisplay".as_ptr());
        let set_sym = libc::dlsym(lib, c"XSetErrorHandler".as_ptr());
        if open_sym.is_null() || query_sym.is_null() || close_sym.is_null() || set_sym.is_null() {
            return;
        }

        let x_open_display: XOpenDisplayFn = std::mem::transmute(open_sym);
        let x_query_extension: XQueryExtensionFn = std::mem::transmute(query_sym);
        let x_close_display: XCloseDisplayFn = std::mem::transmute(close_sym);
        let x_set_error_handler: XSetErrorHandlerFn = std::mem::transmute(set_sym);

        let dpy = x_open_display(std::ptr::null());
        if dpy.is_null() {
            return;
        }
        let mut major = 0;
        let mut first_event = 0;
        let mut first_error = 0;
        let present = x_query_extension(
            dpy,
            c"XInputExtension".as_ptr(),
            &mut major,
            &mut first_event,
            &mut first_error,
        );
        x_close_display(dpy);
        if present == 0 || major <= 0 || major > u8::MAX as libc::c_int {
            return;
        }

        XI_MAJOR_OPCODE.store(major as u8, Ordering::Release);
        if let Some(prev) = x_set_error_handler(x11_xi2_error_handler) {
            PREV_X_ERROR_HANDLER.store(prev as *mut libc::c_void, Ordering::Release);
        }
        tracing::warn!(
            "installed narrow XISelectEvents BadValue guard (opcode {major}) for GStreamer {}.{}.{} ximagesink bug (fixed in 1.22.12 / 1.24.3)",
            version.0,
            version.1,
            version.2
        );
    });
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

    let sinks = match current_display_session() {
        LinuxDisplaySession::Wayland => vec!["waylandsink"],
        LinuxDisplaySession::X11 => {
            x11_rx_sink_candidates(has_element("xvimagesink"), has_element("ximagesink"))?
        }
        LinuxDisplaySession::None => {
            bail!("neither WAYLAND_DISPLAY nor DISPLAY is set; cannot open Linux viewer")
        }
    };
    let has_vapostproc = has_element("vapostproc");
    let gst_ver = gst::version();
    if sinks.contains(&"ximagesink") && needs_ximagesink_xi2_error_guard(gst_ver) {
        install_ximagesink_xi2_error_guard(gst_ver);
    }

    let stream = UnixStream::connect(&args.socket)
        .await
        .with_context(|| format!("failed to connect to UDS {}", args.socket.display()))?;
    let (read_half, mut writer) = stream.into_split();
    let mut reader = IpcReader::new(read_half);

    for (idx, sink) in sinks.iter().enumerate() {
        let pipeline_str = format_linux_rx_pipeline_with_sink(parse, &dec, has_vapostproc, sink);
        tracing::info!("linux RX pipeline: {pipeline_str}");
        let pipeline = gst::parse::launch(&pipeline_str)?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow::anyhow!("expected GstPipeline"))?;

        let telemetry = Arc::new(PipelineTelemetry::new_rx());
        attach_rx_probes(&pipeline, &telemetry);
        let appsrc = get_appsrc(&pipeline, args.choice.codec)?;
        let (_tx, rx) = mpsc::channel(1);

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
            let has_fallback = idx + 1 < sinks.len();
            if *sink == "xvimagesink" && has_fallback && is_xv_unavailable_error(&message) {
                tracing::warn!(
                    "xvimagesink unavailable ({message}); falling back to {}",
                    sinks[idx + 1]
                );
                continue;
            }
            if is_wayland_window_closed_error(&message) {
                tracing::info!("viewer window closed by user");
                let _ = write_ipc_msg(&mut writer, &IpcMessage::ViewerClosed).await;
            } else {
                tracing::error!("{message}");
                let _ = write_ipc_msg(&mut writer, &IpcMessage::Error(message)).await;
            }
        }
        break;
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

    #[test]
    fn detects_linux_display_session_without_xwayland_fallback() {
        assert_eq!(
            detect_display_session(Some(OsStr::new("wayland-0")), Some(OsStr::new(":0"))),
            LinuxDisplaySession::Wayland
        );
        assert_eq!(
            detect_display_session(Some(OsStr::new("")), Some(OsStr::new(":0"))),
            LinuxDisplaySession::X11
        );
        assert_eq!(
            detect_display_session(None, Some(OsStr::new(":0"))),
            LinuxDisplaySession::X11
        );
        assert_eq!(
            detect_display_session(None, Some(OsStr::new(""))),
            LinuxDisplaySession::None
        );
        assert_eq!(
            detect_display_session(None, None),
            LinuxDisplaySession::None
        );
    }

    #[test]
    fn parses_xrandr_listmonitors_and_picks_primary() {
        let dual = "\
Monitors: 2
 0: +*DP-1 1920/527x1080/296+1920+0  DP-1
 1: +HDMI-1 1280/340x1024/270+0+0  HDMI-1
";
        let monitors = parse_xrandr_listmonitors(dual);
        assert_eq!(monitors.len(), 2);
        assert_eq!(
            monitors[0],
            X11Monitor {
                name: "DP-1".into(),
                x: 1920,
                y: 0,
                width: 1920,
                height: 1080,
                primary: true,
            }
        );
        assert_eq!(
            monitors[1],
            X11Monitor {
                name: "HDMI-1".into(),
                x: 0,
                y: 0,
                width: 1280,
                height: 1024,
                primary: false,
            }
        );
        assert_eq!(pick_default_monitor_index(&monitors), Some(0));
        assert_eq!(
            resolve_x11_capture_rect(X11CaptureTarget::Auto, &monitors).unwrap(),
            Some(MonitorRect {
                x: 1920,
                y: 0,
                width: 1920,
                height: 1080,
            })
        );
        assert_eq!(
            resolve_x11_capture_rect(X11CaptureTarget::Full, &monitors).unwrap(),
            None
        );
        // Out-of-bounds monitor rect (e.g., unplugged monitor) must fail instead of leaking root.
        assert!(
            resolve_x11_capture_rect(
                X11CaptureTarget::Rect(MonitorRect {
                    x: 4000,
                    y: 0,
                    width: 1280,
                    height: 720,
                }),
                &monitors
            )
            .is_err()
        );
        // Partially out-of-bounds rect clamps to the active desktop bounding box (3840x1080).
        assert_eq!(
            resolve_x11_capture_rect(
                X11CaptureTarget::Rect(MonitorRect {
                    x: 3500,
                    y: 500,
                    width: 640,
                    height: 800,
                }),
                &monitors
            )
            .unwrap(),
            Some(MonitorRect {
                x: 3500,
                y: 500,
                width: 340,
                height: 580,
            })
        );

        let plus_minus = "\
Monitors: 1
 0: +*DP-1 1920/527x1080/296+-1920+0  DP-1
";
        let pm = parse_xrandr_listmonitors(plus_minus);
        assert_eq!(pm.len(), 1);
        assert_eq!(pm[0].x, -1920);
        assert_eq!(pm[0].y, 0);

        let no_primary = "\
Monitors: 2
 0: +VGA-0 1024x768+1280+0  VGA-0
 1: +DVI-0 1280x1024+0+0  DVI-0
";
        let parsed = parse_xrandr_listmonitors(no_primary);
        assert_eq!(parsed.len(), 2);
        assert_eq!(pick_default_monitor_index(&parsed), Some(1));

        let single = "\
Monitors: 1
 0: +*eDP-1 1920/344x1080/193+0+0  eDP-1
";
        assert_eq!(
            resolve_x11_capture_rect(X11CaptureTarget::Auto, &parse_xrandr_listmonitors(single))
                .unwrap(),
            None
        );
        assert!(parse_xrandr_listmonitors("Can't open display\n").is_empty());
    }

    #[test]
    fn formats_x11_tx_and_rx_pipelines_and_picks_sink() {
        let rect = MonitorRect {
            x: 1920,
            y: 0,
            width: 1280,
            height: 1024,
        };
        let sw_tx = format_x11_sw_tx_pipeline(Some(rect), 15, 720, "x264enc", "h264parse").unwrap();
        assert!(sw_tx.starts_with(
            "ximagesrc name=capsrc use-damage=false show-pointer=true startx=1920 starty=0 endx=3199 endy=1023 ! video/x-raw,framerate=15/1 !"
        ));
        assert!(sw_tx.contains("x264enc ! h264parse name=parse ! appsink name=sink sync=false drop=true max-buffers=2"));

        let full_tx =
            format_x11_hw_tx_pipeline(None, 30, "vah264enc", "h264parse", 0, false, Some("NV12"))
                .unwrap();
        assert!(full_tx.starts_with(
            "ximagesrc name=capsrc use-damage=false show-pointer=true ! video/x-raw,framerate=30/1 ! videoconvert ! vapostproc !"
        ));
        assert!(!full_tx.contains("startx="));

        // 1x1 and u32::MAX must be rejected rather than wrapping to endx=0 (full screen).
        assert!(
            format_ximagesrc(Some(MonitorRect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            }))
            .is_err()
        );
        let huge = format_ximagesrc(Some(MonitorRect {
            x: 0,
            y: 0,
            width: u32::MAX,
            height: 480,
        }))
        .unwrap();
        assert!(huge.contains("endx=2147483647"));

        assert_eq!(
            x11_rx_sink_candidates(true, true).unwrap(),
            vec!["xvimagesink", "ximagesink"]
        );
        assert_eq!(
            x11_rx_sink_candidates(false, true).unwrap(),
            vec!["ximagesink"]
        );
        assert_eq!(
            x11_rx_sink_candidates(true, false).unwrap(),
            vec!["xvimagesink"]
        );
        assert!(x11_rx_sink_candidates(false, false).is_err());

        assert!(is_xv_unavailable_error(
            "GStreamer error: Could not initialise Xv output (../sys/xvimage/xvimagesink.c(1947): gst_xv_image_sink_open (): No Xv Port available)"
        ));
        assert!(is_xv_unavailable_error("Could not initialize Xv output"));
        assert!(!is_xv_unavailable_error("Output window was closed"));
        assert!(!is_xv_unavailable_error("Could not open X display for reading"));

        let va_x11_rx = format_linux_rx_pipeline_with_sink("h264parse", "vah264dec", true, "xvimagesink");
        assert_eq!(
            va_x11_rx,
            "appsrc name=src ! h264parse name=parse ! vah264dec name=dec ! vapostproc ! videoconvert ! xvimagesink name=vsink sync=false"
        );
        let sw_x11_rx = format_linux_rx_pipeline_with_sink("h264parse", "avdec_h264", true, "ximagesink");
        assert_eq!(
            sw_x11_rx,
            "appsrc name=src ! h264parse name=parse ! avdec_h264 name=dec ! videoconvert ! ximagesink name=vsink sync=false"
        );
    }

    #[test]
    fn ximagesink_xi2_error_guard_matches_affected_versions_and_event() {
        assert!(needs_ximagesink_xi2_error_guard((1, 22, 0, 0)));
        assert!(needs_ximagesink_xi2_error_guard((1, 22, 11, 0)));
        assert!(!needs_ximagesink_xi2_error_guard((1, 22, 12, 0)));
        assert!(!needs_ximagesink_xi2_error_guard((1, 22, 13, 0)));
        assert!(needs_ximagesink_xi2_error_guard((1, 24, 0, 0)));
        assert!(needs_ximagesink_xi2_error_guard((1, 24, 2, 0)));
        assert!(!needs_ximagesink_xi2_error_guard((1, 24, 3, 0)));
        assert!(!needs_ximagesink_xi2_error_guard((1, 26, 0, 0)));
        assert!(!needs_ximagesink_xi2_error_guard((1, 20, 5, 0)));

        assert!(should_ignore_xi2_select_events_error(2, 131, 46, 131));
        assert!(!should_ignore_xi2_select_events_error(2, 131, 46, 0));
        assert!(!should_ignore_xi2_select_events_error(3, 131, 46, 131)); // BadWindow
        assert!(!should_ignore_xi2_select_events_error(2, 132, 46, 131)); // different extension
        assert!(!should_ignore_xi2_select_events_error(2, 131, 47, 131)); // different minor opcode
    }

    #[test]
    fn x11_window_closed_error_matches_xv_and_ximage_sinks() {
        assert!(is_wayland_window_closed_error(
            "GStreamer error: Output window was closed (xvimagesink)"
        ));
        assert!(is_wayland_window_closed_error(
            "Output window was closed (gstximagesink.c)"
        ));
    }

    #[test]
    fn x11_sw_tx_and_rx_pipelines_parse_when_plugins_exist() {
        gst::init().unwrap();
        if !has_element("ximagesrc") || !has_element("ximagesink") || !has_element("x264enc") {
            return;
        }
        let enc = sw_encoder_element(1200, 15, 2).unwrap();
        let tx = format_x11_sw_tx_pipeline(
            Some(MonitorRect {
                x: 0,
                y: 0,
                width: 640,
                height: 480,
            }),
            15,
            480,
            &enc,
            "h264parse",
        )
        .unwrap();
        gst::parse::launch(&tx).expect("X11 SW TX pipeline must parse");

        if has_element("avdec_h264") {
            let rx_ximage =
                format_linux_rx_pipeline_with_sink("h264parse", "avdec_h264", true, "ximagesink");
            gst::parse::launch(&rx_ximage).expect("X11 ximagesink RX pipeline must parse");
            if has_element("xvimagesink") {
                let rx_xv = format_linux_rx_pipeline_with_sink(
                    "h264parse",
                    "avdec_h264",
                    true,
                    "xvimagesink",
                );
                gst::parse::launch(&rx_xv).expect("X11 xvimagesink RX pipeline must parse");
            }
        }
    }
}
