use anyhow::{Context, Result};
use bytes::Bytes;
use gander_core::bitrate::{QualityPreset, TransportPath};
use gander_core::codec::{Capabilities, Codec, CodecChoice, HevcProfile};
use gander_core::config::VideoConfig;
use gander_core::ipc::{IpcMessage, StreamInfo, WorkerStats, read_ipc_msg, write_ipc_msg};
use gander_core::paths::AppPaths;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
#[cfg(unix)]
use tokio::net::UnixListener;
#[cfg(windows)]
use tokio::net::windows::named_pipe::ServerOptions;
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tracing::{debug, warn};

static SOCKET_SEQ: AtomicU64 = AtomicU64::new(1);

/// Current one-way screen-sharing state (at most one worker active per machine).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareMode {
    Idle,
    Sharing,
    Viewing,
}

/// Events coming back from the active `gander-video-worker` subprocess over IPC.
/// Lifecycle events carry `worker_gen` so stale events from a restarted worker are ignored.
#[derive(Debug)]
pub enum WorkerEvent {
    CapturedFrame {
        worker_gen: u64,
        pts_ns: u64,
        flags: u8,
        data: Bytes,
    },
    StreamInfo {
        worker_gen: u64,
        info: StreamInfo,
    },
    WorkerStats {
        worker_gen: u64,
        stats: WorkerStats,
    },
    ViewerClosed {
        worker_gen: u64,
    },
    Error {
        worker_gen: u64,
        message: String,
    },
    Exited {
        worker_gen: u64,
    },
}

/// Resolve the path to the companion `gander-video-worker` binary:
/// first look beside our own executable, then fall back to `$PATH`.
pub fn resolve_worker_binary() -> PathBuf {
    let bin_name = format!("gander-video-worker{}", std::env::consts::EXE_SUFFIX);
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(&bin_name);
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from(bin_name)
}

/// On Windows, ensure the GStreamer `bin` directory from `GSTREAMER_1_0_ROOT_*` is on `PATH`
/// for the `gander-video-worker` subprocess so DLL loading succeeds even in terminals whose
/// `PATH` hasn't been refreshed.
fn apply_worker_env(cmd: &mut Command) {
    #[cfg(target_os = "windows")]
    {
        for var in [
            "GSTREAMER_1_0_ROOT_MSVC_X86_64",
            "GSTREAMER_1_0_ROOT_MINGW_X86_64",
        ] {
            if let Some(root) = std::env::var_os(var).filter(|v| !v.is_empty()) {
                let gst_bin = PathBuf::from(root).join("bin");
                if gst_bin.is_dir() {
                    let existing = std::env::var_os("PATH").unwrap_or_default();
                    let mut paths = vec![gst_bin];
                    paths.extend(std::env::split_paths(&existing));
                    if let Ok(joined) = std::env::join_paths(paths) {
                        cmd.env("PATH", joined);
                    }
                    break;
                }
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = cmd;
}

/// Probe hardware & software GStreamer codecs once at startup by invoking
/// `gander-video-worker --probe`. Keeps `gander` (TUI) completely free of GStreamer linkage.
pub async fn probe_capabilities() -> Capabilities {
    let bin = resolve_worker_binary();
    let mut cmd = Command::new(&bin);
    cmd.arg("--probe")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    apply_worker_env(&mut cmd);

    match tokio::time::timeout(Duration::from_secs(10), cmd.output()).await {
        Ok(Ok(output)) if output.status.success() => {
            match serde_json::from_slice::<Capabilities>(&output.stdout) {
                Ok(caps) => caps,
                Err(e) => {
                    warn!("gander-video-worker --probe returned non-JSON output: {e}");
                    Capabilities::default()
                }
            }
        }
        Ok(Ok(output)) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            warn!(
                "gander-video-worker --probe exited with {}: {}",
                output.status,
                stderr.trim()
            );
            Capabilities::default()
        }
        Ok(Err(e)) => {
            warn!("could not execute {}: {e}", bin.display());
            Capabilities::default()
        }
        Err(_) => {
            warn!("gander-video-worker --probe timed out after 10s");
            Capabilities::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct X11Monitor {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum X11CaptureTarget {
    Full,
    Rect {
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    },
}

impl X11CaptureTarget {
    pub fn as_cli_arg(&self) -> String {
        match self {
            Self::Full => "full".to_string(),
            Self::Rect {
                x,
                y,
                width,
                height,
            } => format!("{x},{y},{width},{height}"),
        }
    }
}

#[cfg(not(test))]
pub fn is_x11_session() -> bool {
    #[cfg(target_os = "linux")]
    {
        let has_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        let has_x11 = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
        !has_wayland && has_x11
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

pub fn default_x11_monitor_index(monitors: &[X11Monitor]) -> usize {
    monitors
        .iter()
        .position(|m| m.primary)
        .or_else(|| monitors.iter().position(|m| m.x == 0 && m.y == 0))
        .unwrap_or(0)
}

/// Query X11 monitors via `gander-video-worker --list-monitors` (3s timeout).
/// Returns an empty list on non-X11 sessions or when discovery fails.
#[cfg(not(test))]
pub async fn list_x11_monitors() -> Vec<X11Monitor> {
    if !is_x11_session() {
        return Vec::new();
    }
    let bin = resolve_worker_binary();
    let mut cmd = Command::new(&bin);
    cmd.arg("--list-monitors")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    apply_worker_env(&mut cmd);

    match tokio::time::timeout(Duration::from_secs(3), cmd.output()).await {
        Ok(Ok(output)) if output.status.success() => {
            match serde_json::from_slice::<Vec<X11Monitor>>(&output.stdout) {
                Ok(monitors) => monitors,
                Err(e) => {
                    warn!("failed to parse gander-video-worker --list-monitors JSON: {e}");
                    Vec::new()
                }
            }
        }
        Ok(Ok(output)) => {
            warn!(
                "gander-video-worker --list-monitors exited with {}",
                output.status
            );
            Vec::new()
        }
        Ok(Err(e)) => {
            warn!("failed to run gander-video-worker --list-monitors: {e}");
            Vec::new()
        }
        Err(_) => {
            warn!("gander-video-worker --list-monitors timed out after 3s");
            Vec::new()
        }
    }
}

/// Manages at most one ephemeral `gander-video-worker` process communicating over a private IPC channel.
pub struct VideoWorkerManager {
    paths: AppPaths,
    mode: ShareMode,
    active_choice: Option<CodecChoice>,
    active_fps: Option<u32>,
    active_gen: u64,
    x11_capture: Option<X11CaptureTarget>,
    socket_path: Option<PathBuf>,
    child: Option<Child>,
    ipc_tx: Option<mpsc::Sender<IpcMessage>>,
    bridge_task: Option<tokio::task::JoinHandle<()>>,
    event_tx: mpsc::UnboundedSender<WorkerEvent>,
}

impl VideoWorkerManager {
    pub fn new(paths: AppPaths) -> (Self, mpsc::UnboundedReceiver<WorkerEvent>) {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        (
            Self {
                paths,
                mode: ShareMode::Idle,
                active_choice: None,
                active_fps: None,
                active_gen: 0,
                x11_capture: None,
                socket_path: None,
                child: None,
                ipc_tx: None,
                bridge_task: None,
                event_tx,
            },
            event_rx,
        )
    }

    pub fn mode(&self) -> ShareMode {
        self.mode
    }

    pub fn active_choice(&self) -> Option<CodecChoice> {
        self.active_choice
    }

    pub fn active_fps(&self) -> Option<u32> {
        self.active_fps
    }

    pub fn active_gen(&self) -> u64 {
        self.active_gen
    }

    #[cfg(test)]
    pub fn set_mode_for_test(&mut self, mode: ShareMode, choice: Option<CodecChoice>) {
        self.mode = mode;
        self.active_choice = choice;
    }

    #[cfg(test)]
    pub fn set_fps_for_test(&mut self, fps: Option<u32>) {
        self.active_fps = fps;
    }

    pub fn is_current_gen(&self, worker_gen: u64) -> bool {
        self.active_gen == worker_gen
    }

    pub fn set_x11_capture(&mut self, target: Option<X11CaptureTarget>) {
        self.x11_capture = target;
    }

    #[cfg(test)]
    pub fn x11_capture_for_test(&self) -> Option<&X11CaptureTarget> {
        self.x11_capture.as_ref()
    }

    /// Spawn `gander-video-worker` in TX or RX mode, automatically stopping any existing worker
    /// first (enforcing one-way screen-sharing takeover semantics).
    #[allow(clippy::too_many_arguments)]
    pub async fn start(
        &mut self,
        mode: ShareMode,
        choice: CodecChoice,
        fps_override: Option<u32>,
        video_cfg: &VideoConfig,
        path: TransportPath,
        quality: QualityPreset,
        hevc_profile: Option<HevcProfile>,
    ) -> Result<()> {
        if mode == ShareMode::Idle {
            self.stop().await;
            return Ok(());
        }

        // One-way takeover: always stop any active worker before launching the new mode.
        self.stop().await;
        self.paths.ensure_dirs()?;

        let seq = SOCKET_SEQ.fetch_add(1, Ordering::Relaxed);
        let worker_gen = seq;
        let sock_path = self.paths.worker_socket_path(std::process::id(), seq);

        #[cfg(unix)]
        let listener = {
            if sock_path.exists() {
                let _ = std::fs::remove_file(&sock_path);
            }
            let listener = UnixListener::bind(&sock_path)
                .with_context(|| format!("failed to bind worker socket {}", sock_path.display()))?;
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600));
            listener
        };

        #[cfg(windows)]
        let pipe_server = ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .create(&sock_path)
            .with_context(|| format!("failed to create worker named pipe {}", sock_path.display()))?;

        let mode_arg = match mode {
            ShareMode::Sharing => "tx",
            ShareMode::Viewing => "rx",
            ShareMode::Idle => unreachable!(),
        };

        let fps = fps_override.unwrap_or(if choice.tx_hw {
            video_cfg.fps
        } else {
            video_cfg.sw_fps
        });
        let max_height = if !choice.tx_hw || !choice.rx_hw {
            video_cfg.sw_max_height
        } else {
            0
        };
        let threads = if mode == ShareMode::Viewing {
            video_cfg.effective_sw_decode_threads()
        } else {
            video_cfg.sw_threads
        };

        let bin = resolve_worker_binary();
        let worker_stderr = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.paths.worker_log_path())
            .map(Stdio::from)
            .unwrap_or_else(|_| Stdio::null());
        tracing::info!(
            "spawning {} --mode {} --codec {} --tx-hw {} --rx-hw {} --fps {} --path {} --quality {} --max-height {} --threads {}",
            bin.display(),
            mode_arg,
            choice.codec.as_str(),
            choice.tx_hw,
            choice.rx_hw,
            fps,
            path,
            quality,
            max_height,
            threads
        );
        let mut cmd = Command::new(&bin);
        cmd.args([
                "--mode",
                mode_arg,
                "--codec",
                choice.codec.as_str(),
                "--tx-hw",
                if choice.tx_hw { "true" } else { "false" },
                "--rx-hw",
                if choice.rx_hw { "true" } else { "false" },
                "--socket",
                &sock_path.to_string_lossy(),
                "--fps",
                &fps.to_string(),
                "--path",
                path.as_str(),
                "--quality",
                quality.as_str(),
                "--max-height",
                &max_height.to_string(),
                "--threads",
                &threads.to_string(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(worker_stderr)
            .kill_on_drop(true);
        if mode == ShareMode::Sharing && choice.codec == Codec::Hevc && choice.tx_hw {
            let profile = hevc_profile.unwrap_or(HevcProfile::Main);
            cmd.args(["--hevc-profile", profile.as_str()]);
            tracing::info!("negotiated HEVC TX profile: {profile}");
        }
        if mode == ShareMode::Sharing
            && let Some(target) = &self.x11_capture
        {
            cmd.args(["--x11-capture", &target.as_cli_arg()]);
        }
        apply_worker_env(&mut cmd);
        let child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                #[cfg(unix)]
                let _ = std::fs::remove_file(&sock_path);
                return Err(e).with_context(|| format!("failed to spawn {}", bin.display()));
            }
        };

        let accept_timeout = if mode == ShareMode::Sharing {
            Duration::from_secs(60)
        } else {
            Duration::from_secs(5)
        };
        let (ipc_tx, ipc_rx) = mpsc::channel::<IpcMessage>(32);
        let event_tx = self.event_tx.clone();
        let bridge_task = tokio::spawn(async move {
            #[cfg(unix)]
            {
                match tokio::time::timeout(accept_timeout, listener.accept()).await {
                    Ok(Ok((stream, _))) => {
                        run_ipc_bridge(worker_gen, stream, ipc_rx, event_tx.clone()).await;
                    }
                    Ok(Err(e)) => {
                        let _ = event_tx.send(WorkerEvent::Error {
                            worker_gen,
                            message: format!("video worker socket accept failed: {e}"),
                        });
                    }
                    Err(_) => {
                        let _ = event_tx.send(WorkerEvent::Error {
                            worker_gen,
                            message: "video worker did not connect to Unix socket in time".into(),
                        });
                    }
                }
            }
            #[cfg(windows)]
            {
                match tokio::time::timeout(accept_timeout, pipe_server.connect()).await {
                    Ok(Ok(())) => {
                        run_ipc_bridge(worker_gen, pipe_server, ipc_rx, event_tx.clone()).await;
                    }
                    Ok(Err(e)) => {
                        let _ = event_tx.send(WorkerEvent::Error {
                            worker_gen,
                            message: format!("video worker named pipe accept failed: {e}"),
                        });
                    }
                    Err(_) => {
                        let _ = event_tx.send(WorkerEvent::Error {
                            worker_gen,
                            message: "video worker did not connect to named pipe in time".into(),
                        });
                    }
                }
            }
            let _ = event_tx.send(WorkerEvent::Exited { worker_gen });
        });

        self.mode = mode;
        self.active_choice = Some(choice);
        self.active_fps = Some(fps);
        self.active_gen = worker_gen;
        self.socket_path = Some(sock_path);
        self.child = Some(child);
        self.ipc_tx = Some(ipc_tx);
        self.bridge_task = Some(bridge_task);
        Ok(())
    }

    pub async fn send_frame_to_viewer(&self, pts_ns: u64, flags: u8, data: Bytes) -> bool {
        if self.mode != ShareMode::Viewing {
            return true;
        }
        if let Some(tx) = &self.ipc_tx {
            return tx
                .try_send(IpcMessage::VideoFrame { pts_ns, flags, data })
                .is_ok();
        }
        true
    }

    pub async fn request_keyframe(&self) {
        if self.mode != ShareMode::Sharing {
            return;
        }
        if let Some(tx) = &self.ipc_tx {
            let _ = tx.try_send(IpcMessage::RequestKeyframe);
        }
    }

    pub fn set_transport_path(&self, path: TransportPath) {
        if self.mode != ShareMode::Sharing {
            return;
        }
        if let Some(tx) = &self.ipc_tx {
            let _ = tx.try_send(IpcMessage::SetTransportPath(path));
        }
    }

    pub fn set_quality(&self, preset: QualityPreset) {
        if self.mode != ShareMode::Sharing {
            return;
        }
        if let Some(tx) = &self.ipc_tx {
            let _ = tx.try_send(IpcMessage::SetQuality(preset));
        }
    }

    /// Gracefully stop the active worker, wait briefly for exit, kill if needed, and remove `.sock`.
    pub async fn stop(&mut self) {
        if let Some(tx) = self.ipc_tx.take() {
            let _ = tokio::time::timeout(Duration::from_millis(100), tx.send(IpcMessage::Stop))
                .await;
            drop(tx);
        }
        if let Some(mut child) = self.child.take()
            && tokio::time::timeout(Duration::from_millis(800), child.wait())
                .await
                .is_err()
        {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        if let Some(task) = self.bridge_task.take() {
            task.abort();
        }
        if let Some(path) = self.socket_path.take() {
            #[cfg(unix)]
            let _ = std::fs::remove_file(path);
            #[cfg(not(unix))]
            let _ = path;
        }
        self.mode = ShareMode::Idle;
        self.active_choice = None;
        self.active_fps = None;
        self.active_gen = SOCKET_SEQ.fetch_add(1, Ordering::Relaxed);
    }
}

impl Drop for VideoWorkerManager {
    fn drop(&mut self) {
        if let Some(task) = self.bridge_task.take() {
            task.abort();
        }
        if let Some(path) = self.socket_path.take() {
            #[cfg(unix)]
            let _ = std::fs::remove_file(path);
            #[cfg(not(unix))]
            let _ = path;
        }
    }
}

async fn run_ipc_bridge<S>(
    worker_gen: u64,
    stream: S,
    mut ipc_rx: mpsc::Receiver<IpcMessage>,
    event_tx: mpsc::UnboundedSender<WorkerEvent>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    struct AbortOnDrop(tokio::task::JoinHandle<()>);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    let (mut reader, mut writer) = tokio::io::split(stream);

    let mut write_task = AbortOnDrop(tokio::spawn(async move {
        while let Some(msg) = ipc_rx.recv().await {
            let is_stop = matches!(msg, IpcMessage::Stop);
            if write_ipc_msg(&mut writer, &msg).await.is_err() || is_stop {
                break;
            }
        }
    }));

    let mut read_task = AbortOnDrop(tokio::spawn(async move {
        loop {
            match read_ipc_msg(&mut reader).await {
                Ok(Some(IpcMessage::VideoFrame {
                    pts_ns,
                    flags,
                    data,
                })) => {
                    let _ = event_tx.send(WorkerEvent::CapturedFrame {
                        worker_gen,
                        pts_ns,
                        flags,
                        data,
                    });
                }
                Ok(Some(IpcMessage::StreamInfo(info))) => {
                    let _ = event_tx.send(WorkerEvent::StreamInfo { worker_gen, info });
                }
                Ok(Some(IpcMessage::WorkerStats(stats))) => {
                    let _ = event_tx.send(WorkerEvent::WorkerStats { worker_gen, stats });
                }
                Ok(Some(IpcMessage::ViewerClosed)) => {
                    let _ = event_tx.send(WorkerEvent::ViewerClosed { worker_gen });
                    break;
                }
                Ok(Some(IpcMessage::Error(err))) => {
                    tracing::error!("video-worker reported error: {err}");
                    let _ = event_tx.send(WorkerEvent::Error {
                        worker_gen,
                        message: err,
                    });
                }
                Ok(Some(IpcMessage::Stop)) | Ok(None) => break,
                Ok(Some(
                    IpcMessage::RequestKeyframe
                    | IpcMessage::SetTransportPath(_)
                    | IpcMessage::SetQuality(_),
                )) => {}
                Err(e) => {
                    debug!("video worker IPC read ended: {e}");
                    break;
                }
            }
        }
    }));

    tokio::select! {
        _ = &mut write_task.0 => {}
        _ = &mut read_task.0 => {}
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn worker_stop_cleans_up_socket_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = AppPaths::from_roots(
            tmp.path().join("cfg"),
            tmp.path().join("data"),
            tmp.path().join("run"),
        );
        paths.ensure_dirs().unwrap();

        let sock = paths.worker_socket_path(9999, 1);
        std::fs::write(&sock, b"").unwrap();
        assert!(sock.exists());

        let (mut mgr, _rx) = VideoWorkerManager::new(paths);
        mgr.socket_path = Some(sock.clone());
        mgr.mode = ShareMode::Viewing;
        mgr.stop().await;

        assert!(!sock.exists());
        assert_eq!(mgr.mode(), ShareMode::Idle);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn worker_drop_cleans_up_socket_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = AppPaths::from_roots(
            tmp.path().join("cfg"),
            tmp.path().join("data"),
            tmp.path().join("run"),
        );
        paths.ensure_dirs().unwrap();

        let sock = paths.worker_socket_path(9999, 2);
        std::fs::write(&sock, b"").unwrap();
        assert!(sock.exists());

        {
            let (mut mgr, _rx) = VideoWorkerManager::new(paths);
            mgr.socket_path = Some(sock.clone());
            mgr.mode = ShareMode::Viewing;
        }
        assert!(!sock.exists(), "Drop must remove lingering worker socket");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn worker_stop_resets_mode_and_uses_named_pipe_path() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = AppPaths::from_roots(
            tmp.path().join("cfg"),
            tmp.path().join("data"),
            tmp.path().join("run"),
        );
        let pipe = paths.worker_socket_path(9999, 1);
        assert_eq!(pipe.to_string_lossy(), r"\\.\pipe\gander-9999-1");

        let (mut mgr, _rx) = VideoWorkerManager::new(paths);
        mgr.socket_path = Some(pipe);
        mgr.mode = ShareMode::Viewing;
        mgr.stop().await;
        assert_eq!(mgr.mode(), ShareMode::Idle);
    }

    #[tokio::test]
    async fn worker_stop_and_request_keyframe_do_not_deadlock_on_full_ipc_tx() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = AppPaths::from_roots(
            tmp.path().join("cfg"),
            tmp.path().join("data"),
            tmp.path().join("run"),
        );
        let (mut mgr, _ev_rx) = VideoWorkerManager::new(paths);

        // Create a 1-slot ipc_tx and saturate it while keeping the receiver alive and unread.
        let (tx, _stuck_rx) = mpsc::channel(1);
        tx.try_send(IpcMessage::RequestKeyframe).unwrap();
        mgr.ipc_tx = Some(tx);
        mgr.mode = ShareMode::Sharing;

        tokio::time::timeout(Duration::from_millis(200), mgr.request_keyframe())
            .await
            .expect("request_keyframe must not block on full ipc_tx");

        tokio::time::timeout(Duration::from_millis(500), mgr.stop())
            .await
            .expect("stop must not deadlock on full ipc_tx");
        assert_eq!(mgr.mode(), ShareMode::Idle);
    }

    #[tokio::test]
    async fn worker_stop_invalidates_active_gen_and_aborts_bridge_tasks() {
        use tokio::io::AsyncReadExt;

        let tmp = tempfile::TempDir::new().unwrap();
        let paths = AppPaths::from_roots(
            tmp.path().join("cfg"),
            tmp.path().join("data"),
            tmp.path().join("run"),
        );
        let (mut mgr, ev_tx_rx) = VideoWorkerManager::new(paths);
        let _ev_rx = ev_tx_rx;

        let prev_gen = mgr.active_gen();
        let (mut peer, worker_side) = tokio::io::duplex(1024);
        let (_ipc_tx, ipc_rx) = mpsc::channel(4);
        let (ev_tx, _ev_rx2) = mpsc::unbounded_channel();
        let bridge = tokio::spawn(run_ipc_bridge(prev_gen, worker_side, ipc_rx, ev_tx));
        mgr.bridge_task = Some(bridge);
        mgr.mode = ShareMode::Viewing;

        // Give run_ipc_bridge a tick to spawn inner read/write tasks.
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        mgr.stop().await;
        assert!(
            !mgr.is_current_gen(prev_gen),
            "stop() must invalidate previous worker_gen so trailing events are ignored"
        );

        // Once bridge_task aborts, both inner read/write tasks must also abort and close the duplex.
        let mut buf = [0u8; 8];
        let n = tokio::time::timeout(Duration::from_millis(500), peer.read(&mut buf))
            .await
            .expect("inner bridge tasks leaked and kept stream open")
            .unwrap();
        assert_eq!(n, 0);
    }
}
