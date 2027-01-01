mod bench;
mod common;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
mod probe;
#[cfg(target_os = "windows")]
mod windows;

use anyhow::{Context, Result, bail};
use common::{MonitorRect, WorkerArgs, WorkerMode, X11CaptureTarget};
use gander_core::bitrate::{QualityPreset, TransportPath};
use gander_core::codec::{Codec, CodecChoice, HevcProfile};
use gander_core::paths::AppPaths;
use std::fs::OpenOptions;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Mutex;
use tracing_subscriber::EnvFilter;

fn init_worker_logging() {
    let Ok(paths) = AppPaths::resolve() else {
        return;
    };
    if paths.ensure_dirs().is_err() {
        return;
    }
    let Ok(file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths.worker_log_path())
    else {
        return;
    };
    let filter = EnvFilter::try_from_env("GANDER_LOG")
        .or_else(|_| EnvFilter::try_from_env("RUST_LOG"))
        .unwrap_or_else(|_| EnvFilter::new("gander_video_worker=info,gander_core=info,warn"));
    let _ = tracing_subscriber::fmt()
        .with_writer(Mutex::new(file))
        .with_ansi(false)
        .with_env_filter(filter)
        .try_init();
}

fn print_help() {
    println!(
        "gander-video-worker - GStreamer hardware/software video worker for gander\n\
         \n\
         USAGE:\n\
           gander-video-worker --probe\n\
           gander-video-worker --list-monitors\n\
           gander-video-worker --bench [--duration <secs>]\n\
           gander-video-worker --mode <tx|rx> --codec <av1|hevc|h264> --hw <true|false> --socket <path> [OPTIONS]"
    );
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();

    if args.is_empty() || args.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        return Ok(());
    }

    if args.len() == 1 && args[0] == "--probe" {
        let caps = probe::probe_capabilities()?;
        println!("{}", serde_json::to_string(&caps)?);
        return Ok(());
    }

    if args.len() == 1 && args[0] == "--list-monitors" {
        #[cfg(target_os = "linux")]
        let monitors = linux::list_x11_monitors();
        #[cfg(not(target_os = "linux"))]
        let monitors: Vec<()> = Vec::new();
        println!("{}", serde_json::to_string(&monitors)?);
        return Ok(());
    }

    if args.first().map(String::as_str) == Some("--bench") {
        let mut duration = 5u64;
        if let Some(idx) = args.iter().position(|a| a == "--duration") {
            let val = args.get(idx + 1).context("--duration requires seconds")?;
            duration = val.parse().context("invalid --duration value")?;
        }
        return bench::run_bench(duration);
    }

    let worker_args = parse_worker_args(&args)?;
    init_worker_logging();
    tracing::info!(
        "video-worker starting: mode={:?} codec={} fps={} path={} quality={} socket={}",
        worker_args.mode,
        worker_args.choice,
        worker_args.fps,
        worker_args.transport_path,
        worker_args.quality,
        worker_args.socket.display()
    );

    let res = {
        #[cfg(target_os = "linux")]
        {
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(linux::run_linux(worker_args))
        }

        #[cfg(target_os = "macos")]
        {
            macos::run_macos(worker_args)
        }

        #[cfg(target_os = "windows")]
        {
            windows::run_windows(worker_args)
        }

        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            let _ = worker_args;
            bail!("gander-video-worker only supports Linux (Wayland/X11), macOS, and Windows 11");
        }
    };

    if let Err(ref e) = res {
        tracing::error!("video-worker exited with error: {e:#}");
    }
    res
}

fn parse_bool_flag(flag: &str, val: &str) -> Result<bool> {
    match val {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        other => bail!("invalid {flag} '{other}' (expected true or false)"),
    }
}

fn parse_x11_capture(val: &str) -> Result<X11CaptureTarget> {
    if val.eq_ignore_ascii_case("auto") {
        return Ok(X11CaptureTarget::Auto);
    }
    if val.eq_ignore_ascii_case("full") {
        return Ok(X11CaptureTarget::Full);
    }
    let parts: Vec<&str> = val.split(',').collect();
    if parts.len() != 4 {
        bail!("invalid --x11-capture '{val}' (expected auto, full, or x,y,w,h)");
    }
    let x: i32 = parts[0].parse().context("invalid --x11-capture x")?;
    let y: i32 = parts[1].parse().context("invalid --x11-capture y")?;
    let width: u32 = parts[2].parse().context("invalid --x11-capture width")?;
    let height: u32 = parts[3].parse().context("invalid --x11-capture height")?;
    if width < 2 || height < 2 {
        bail!("--x11-capture width and height must be at least 2");
    }
    if width > i32::MAX as u32 || height > i32::MAX as u32 {
        bail!("--x11-capture width and height exceed maximum X11 dimension");
    }
    Ok(X11CaptureTarget::Rect(MonitorRect {
        x,
        y,
        width,
        height,
    }))
}

fn parse_worker_args(args: &[String]) -> Result<WorkerArgs> {
    let mut mode: Option<WorkerMode> = None;
    let mut codec: Option<Codec> = None;
    let mut hw: Option<bool> = None;
    let mut tx_hw: Option<bool> = None;
    let mut rx_hw: Option<bool> = None;
    let mut socket: Option<PathBuf> = None;
    let mut fps: u32 = 30;
    let mut transport_path = TransportPath::DirectP2p;
    let mut quality = QualityPreset::Auto;
    let mut max_height: Option<u32> = None;
    let mut threads: u32 = 2;
    let mut hevc_profile: Option<HevcProfile> = None;
    let mut x11_capture = X11CaptureTarget::Auto;

    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        let next = args
            .get(i + 1)
            .with_context(|| format!("{flag} requires an argument"))?;
        match flag {
            "--mode" => {
                mode = Some(match next.as_str() {
                    "tx" => WorkerMode::Tx,
                    "rx" => WorkerMode::Rx,
                    other => bail!("invalid --mode '{other}' (expected tx or rx)"),
                });
            }
            "--codec" => codec = Some(Codec::from_str(next)?),
            "--hw" => hw = Some(parse_bool_flag(flag, next)?),
            "--tx-hw" => tx_hw = Some(parse_bool_flag(flag, next)?),
            "--rx-hw" => rx_hw = Some(parse_bool_flag(flag, next)?),
            "--socket" => socket = Some(PathBuf::from(next)),
            "--fps" => {
                fps = next.parse().context("invalid --fps")?;
                if fps == 0 {
                    bail!("--fps must be at least 1");
                }
            }
            "--path" => transport_path = TransportPath::from_str(next)?,
            "--quality" => quality = QualityPreset::from_str(next)?,
            "--max-height" => max_height = Some(next.parse().context("invalid --max-height")?),
            "--threads" => threads = next.parse().context("invalid --threads")?,
            "--hevc-profile" => hevc_profile = Some(HevcProfile::from_str(next)?),
            "--x11-capture" => x11_capture = parse_x11_capture(next)?,
            other => bail!("unknown argument '{other}'"),
        }
        i += 2;
    }

    let tx_hw = tx_hw.or(hw).unwrap_or(true);
    let rx_hw = rx_hw.or(hw).unwrap_or(true);
    let max_height = max_height.unwrap_or(if !tx_hw || !rx_hw { 1080 } else { 0 });

    Ok(WorkerArgs {
        mode: mode.context("--mode is required")?,
        choice: CodecChoice::new(codec.context("--codec is required")?, tx_hw, rx_hw),
        socket: socket.context("--socket is required")?,
        fps,
        transport_path,
        quality,
        max_height,
        threads,
        hevc_profile,
        x11_capture,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|x| (*x).to_string()).collect()
    }

    #[test]
    fn parse_args_supports_asymmetric_tx_rx_hw_and_max_height_defaults() {
        let a = parse_worker_args(&s(&[
            "--mode", "tx", "--codec", "h264", "--tx-hw", "true", "--rx-hw", "false", "--socket", "s",
        ]))
        .unwrap();
        assert!(a.choice.tx_hw);
        assert!(!a.choice.rx_hw);
        assert_eq!(a.max_height, 1080);

        let b = parse_worker_args(&s(&[
            "--mode", "tx", "--codec", "av1", "--hw", "true", "--socket", "s",
        ]))
        .unwrap();
        assert!(b.choice.tx_hw);
        assert!(b.choice.rx_hw);
        assert_eq!(b.max_height, 0);

        let c = parse_worker_args(&s(&[
            "--mode", "tx", "--codec", "h264", "--hw", "false", "--max-height", "0", "--socket", "s",
        ]))
        .unwrap();
        assert!(!c.choice.tx_hw);
        assert!(!c.choice.rx_hw);
        assert_eq!(c.max_height, 0);

        let err = parse_worker_args(&s(&[
            "--mode", "tx", "--codec", "h264", "--fps", "0", "--socket", "s",
        ]))
        .unwrap_err();
        assert!(
            err.to_string().contains("--fps must be at least 1"),
            "unexpected error: {err:#}"
        );
    }
}
