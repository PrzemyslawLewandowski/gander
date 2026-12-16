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
use common::{WorkerArgs, WorkerMode};
use gander_core::bitrate::{QualityPreset, TransportPath};
use gander_core::codec::{Codec, CodecChoice};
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
            bail!("gander-video-worker only supports Linux (Wayland), macOS, and Windows 11");
        }
    };

    if let Err(ref e) = res {
        tracing::error!("video-worker exited with error: {e:#}");
    }
    res
}

fn parse_worker_args(args: &[String]) -> Result<WorkerArgs> {
    let mut mode: Option<WorkerMode> = None;
    let mut codec: Option<Codec> = None;
    let mut hw: bool = true;
    let mut socket: Option<PathBuf> = None;
    let mut fps: u32 = 30;
    let mut transport_path = TransportPath::DirectP2p;
    let mut quality = QualityPreset::Auto;
    let mut max_height: u32 = 1080;
    let mut threads: u32 = 2;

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
            "--hw" => {
                hw = match next.as_str() {
                    "true" | "1" => true,
                    "false" | "0" => false,
                    other => bail!("invalid --hw '{other}' (expected true or false)"),
                };
            }
            "--socket" => socket = Some(PathBuf::from(next)),
            "--fps" => fps = next.parse().context("invalid --fps")?,
            "--path" => transport_path = TransportPath::from_str(next)?,
            "--quality" => quality = QualityPreset::from_str(next)?,
            "--max-height" => max_height = next.parse().context("invalid --max-height")?,
            "--threads" => threads = next.parse().context("invalid --threads")?,
            other => bail!("unknown argument '{other}'"),
        }
        i += 2;
    }

    Ok(WorkerArgs {
        mode: mode.context("--mode is required")?,
        choice: CodecChoice {
            codec: codec.context("--codec is required")?,
            hw,
        },
        socket: socket.context("--socket is required")?,
        fps,
        transport_path,
        quality,
        max_height,
        threads,
    })
}
