use crate::codec::{Capabilities, CodecChoice, NegotiatedCodecs, negotiate};
use crate::config::VideoConfig;
use crate::protocol::{
    ALPN, ControlMessage, FRAME_FLAG_KEYFRAME, STREAM_CONTROL, STREAM_VIDEO, VideoFrame,
    read_control_msg, read_video_frame, write_control_msg, write_video_frame,
};
use anyhow::{Context, Result, bail};
use bytes::Bytes;
use iroh::endpoint::{Connection, RecvStream, SendDatagramError, SendStream, VarInt, presets};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, SecretKey};
use iroh_mdns_address_lookup::{DiscoveryEvent, MdnsAddressLookup};
use n0_future::StreamExt;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Notify, mpsc, watch};
use tracing::{debug, info, warn};
use uuid::Uuid;

/// Maximum number of queued outgoing video frames before stale delta frames are dropped.
const VIDEO_TX_QUEUE_CAP: usize = 2;

/// Connection status displayed in the TUI top bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnState {
    Offline,
    Relay,
    DirectP2p,
}

impl fmt::Display for ConnState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConnState::Offline => f.write_str("Offline"),
            ConnState::Relay => f.write_str("Relay"),
            ConnState::DirectP2p => f.write_str("Connected P2P"),
        }
    }
}

/// Snapshot of live video transport metrics (shown by `/stats` and used for benchmarking).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TransportStatsSnapshot {
    pub frames_tx_stream: u64,
    pub frames_tx_datagram: u64,
    pub frames_tx_dropped: u64,
    pub bytes_tx: u64,
    pub frames_rx_stream: u64,
    pub frames_rx_datagram: u64,
    pub bytes_rx: u64,
    pub avg_tx_frame_bytes: u64,
    pub avg_rx_frame_bytes: u64,
    pub tx_fps: f64,
    pub rx_fps: f64,
    pub tx_kbps: f64,
    pub rx_kbps: f64,
    pub max_datagram_size: Option<usize>,
    pub elapsed_secs: f64,
}

#[derive(Debug)]
struct TransportStatsInner {
    frames_tx_stream: AtomicU64,
    frames_tx_datagram: AtomicU64,
    frames_tx_dropped: AtomicU64,
    bytes_tx: AtomicU64,
    frames_rx_stream: AtomicU64,
    frames_rx_datagram: AtomicU64,
    bytes_rx: AtomicU64,
    max_datagram_size: AtomicU64,
    started_at: std::sync::Mutex<Instant>,
}

impl TransportStatsInner {
    fn new() -> Self {
        Self {
            frames_tx_stream: AtomicU64::new(0),
            frames_tx_datagram: AtomicU64::new(0),
            frames_tx_dropped: AtomicU64::new(0),
            bytes_tx: AtomicU64::new(0),
            frames_rx_stream: AtomicU64::new(0),
            frames_rx_datagram: AtomicU64::new(0),
            bytes_rx: AtomicU64::new(0),
            max_datagram_size: AtomicU64::new(0),
            started_at: std::sync::Mutex::new(Instant::now()),
        }
    }

    fn reset(&self) {
        self.frames_tx_stream.store(0, Ordering::Relaxed);
        self.frames_tx_datagram.store(0, Ordering::Relaxed);
        self.frames_tx_dropped.store(0, Ordering::Relaxed);
        self.bytes_tx.store(0, Ordering::Relaxed);
        self.frames_rx_stream.store(0, Ordering::Relaxed);
        self.frames_rx_datagram.store(0, Ordering::Relaxed);
        self.bytes_rx.store(0, Ordering::Relaxed);
        if let Ok(mut guard) = self.started_at.lock() {
            *guard = Instant::now();
        }
    }

    fn set_max_datagram_size(&self, size: Option<usize>) {
        self.max_datagram_size
            .store(size.unwrap_or(0) as u64, Ordering::Relaxed);
    }

    fn snapshot(&self) -> TransportStatsSnapshot {
        let frames_tx_stream = self.frames_tx_stream.load(Ordering::Relaxed);
        let frames_tx_datagram = self.frames_tx_datagram.load(Ordering::Relaxed);
        let frames_tx_dropped = self.frames_tx_dropped.load(Ordering::Relaxed);
        let bytes_tx = self.bytes_tx.load(Ordering::Relaxed);
        let frames_rx_stream = self.frames_rx_stream.load(Ordering::Relaxed);
        let frames_rx_datagram = self.frames_rx_datagram.load(Ordering::Relaxed);
        let bytes_rx = self.bytes_rx.load(Ordering::Relaxed);

        let total_tx_frames = frames_tx_stream + frames_tx_datagram;
        let total_rx_frames = frames_rx_stream + frames_rx_datagram;
        let elapsed_secs = self
            .started_at
            .lock()
            .map(|t| t.elapsed().as_secs_f64())
            .unwrap_or(0.0);
        let denom = elapsed_secs.max(0.001);

        let max_dgram = self.max_datagram_size.load(Ordering::Relaxed);

        TransportStatsSnapshot {
            frames_tx_stream,
            frames_tx_datagram,
            frames_tx_dropped,
            bytes_tx,
            frames_rx_stream,
            frames_rx_datagram,
            bytes_rx,
            avg_tx_frame_bytes: bytes_tx.checked_div(total_tx_frames).unwrap_or(0),
            avg_rx_frame_bytes: bytes_rx.checked_div(total_rx_frames).unwrap_or(0),
            tx_fps: total_tx_frames as f64 / denom,
            rx_fps: total_rx_frames as f64 / denom,
            tx_kbps: (bytes_tx as f64 * 8.0 / 1000.0) / denom,
            rx_kbps: (bytes_rx as f64 * 8.0 / 1000.0) / denom,
            max_datagram_size: if max_dgram > 0 {
                Some(max_dgram as usize)
            } else {
                None
            },
            elapsed_secs,
        }
    }
}

/// Configuration used to spawn a `P2pNode`.
#[derive(Debug, Clone)]
pub struct P2pConfig {
    pub secret_key: SecretKey,
    pub peer_id: Option<EndpointId>,
    pub local_caps: Capabilities,
    pub video_config: VideoConfig,
    /// Use `iroh::endpoint::presets::N0` (public N0 relays + DNS/Pkarr lookup).
    /// Set to `false` in offline loopback or isolated Docker tests (`presets::Minimal`).
    pub use_n0_preset: bool,
    /// Optional explicit relay mode override (e.g., `RelayMode::Disabled` or a local `iroh-relay`).
    pub relay_mode: Option<RelayMode>,
    /// Enable local LAN mDNS peer discovery without internet access.
    pub enable_mdns: bool,
}

/// Events emitted by `P2pNode` to the TUI or application controller.
#[derive(Debug, Clone)]
pub enum NetEvent {
    ConnStateChanged(ConnState),
    /// Emitted once per established connection immediately after the `Capabilities` handshake.
    /// The caller should flush its pending `Outbox` messages upon receiving this event.
    SessionReady(NegotiatedCodecs),
    IncomingChat {
        id: Uuid,
        ts: u64,
        body: String,
    },
    AckReceived {
        id: Uuid,
        ts: u64,
    },
    PeerStartedShare {
        codec: CodecChoice,
        fps: u32,
        width: u32,
        height: u32,
    },
    PeerStoppedShare,
    KeyframeRequested,
    IncomingVideoFrame(VideoFrame),
    UnauthorizedAttempt(EndpointId),
    StatusNotice(String),
}

enum SessionCommand {
    Control(ControlMessage),
    SetPeer(Option<EndpointId>),
    DialHint(EndpointAddr),
    Shutdown,
}

/// Handle to a running `iroh` 1.x P2P node.
#[derive(Clone)]
pub struct P2pHandle {
    endpoint: Endpoint,
    cmd_tx: mpsc::UnboundedSender<SessionCommand>,
    video_tx: Arc<Mutex<Option<mpsc::Sender<VideoFrame>>>>,
    video_seq: Arc<AtomicU64>,
    stats: Arc<TransportStatsInner>,
}

impl P2pHandle {
    pub fn local_id(&self) -> EndpointId {
        self.endpoint.id()
    }

    pub fn local_addr(&self) -> EndpointAddr {
        self.endpoint.addr()
    }

    pub fn send_chat(&self, id: Uuid, ts: u64, body: String) -> Result<()> {
        let _ = self
            .cmd_tx
            .send(SessionCommand::Control(ControlMessage::ChatMsg {
                id,
                ts,
                body,
            }));
        Ok(())
    }

    pub fn send_ack(&self, id: Uuid, ts: u64) -> Result<()> {
        let _ = self
            .cmd_tx
            .send(SessionCommand::Control(ControlMessage::Ack { id, ts }));
        Ok(())
    }

    pub fn send_start_share(
        &self,
        codec: CodecChoice,
        fps: u32,
        width: u32,
        height: u32,
    ) -> Result<()> {
        self.stats.reset();
        let _ = self
            .cmd_tx
            .send(SessionCommand::Control(ControlMessage::StartShare {
                codec,
                fps,
                width,
                height,
            }));
        Ok(())
    }

    pub fn send_stop_share(&self) -> Result<()> {
        let _ = self
            .cmd_tx
            .send(SessionCommand::Control(ControlMessage::StopShare));
        Ok(())
    }

    pub fn send_request_keyframe(&self) -> Result<()> {
        let _ = self
            .cmd_tx
            .send(SessionCommand::Control(ControlMessage::RequestKeyframe));
        Ok(())
    }

    /// Enqueue an encoded video frame for low-latency transmission.
    ///
    /// Uses a bounded queue (`VIDEO_TX_QUEUE_CAP = 2`). Under congestion, stale non-keyframe
    /// packets are dropped immediately rather than accumulating latency.
    pub async fn send_video_frame(&self, pts_ns: u64, flags: u8, data: Bytes) {
        let tx_opt = { self.video_tx.lock().await.clone() };
        let Some(tx) = tx_opt else {
            return;
        };

        let seq = self.video_seq.fetch_add(1, Ordering::Relaxed);
        let frame = VideoFrame {
            seq,
            pts_ns,
            flags,
            data,
        };

        if frame.is_keyframe() {
            // Give keyframes a brief send window so IDR frames aren't needlessly lost.
            if tokio::time::timeout(Duration::from_millis(50), tx.send(frame))
                .await
                .is_err()
            {
                self.stats.frames_tx_dropped.fetch_add(1, Ordering::Relaxed);
            }
        } else if tx.try_send(frame).is_err() {
            self.stats.frames_tx_dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Update the authorized 1-on-1 peer dynamically (e.g. from `/add-peer <id>`).
    pub fn set_peer(&self, peer_id: Option<EndpointId>) {
        let _ = self.cmd_tx.send(SessionCommand::SetPeer(peer_id));
    }

    /// Provide a direct `EndpointAddr` hint (useful in local tests or manual LAN peering).
    pub fn connect_addr(&self, addr: EndpointAddr) {
        let _ = self.cmd_tx.send(SessionCommand::DialHint(addr));
    }

    pub fn stats(&self) -> TransportStatsSnapshot {
        self.stats.snapshot()
    }

    pub fn reset_stats(&self) {
        self.stats.reset();
    }

    pub async fn shutdown(&self) {
        let _ = self.cmd_tx.send(SessionCommand::Shutdown);
        self.endpoint.close().await;
    }
}

/// Running `iroh` 1.x P2P node managing endpoint binding, mDNS discovery, 1-on-1 authentication,
/// reconnects, and dual-stream + datagram sessions.
pub struct P2pNode;

impl P2pNode {
    pub async fn spawn(
        config: P2pConfig,
    ) -> Result<(P2pHandle, mpsc::UnboundedReceiver<NetEvent>)> {
        let mut builder = if config.use_n0_preset {
            Endpoint::builder(presets::N0)
        } else {
            Endpoint::builder(presets::Minimal)
        };

        if let Some(relay_mode) = config.relay_mode {
            builder = builder.relay_mode(relay_mode);
        }

        let endpoint = builder
            .secret_key(config.secret_key)
            .alpns(vec![ALPN.to_vec()])
            .bind()
            .await
            .context("failed to bind iroh endpoint")?;

        let mdns = if config.enable_mdns {
            match MdnsAddressLookup::builder().build(endpoint.id()) {
                Ok(m) => {
                    if let Ok(services) = endpoint.address_lookup() {
                        services.add(m.clone());
                    }
                    Some(m)
                }
                Err(e) => {
                    warn!("failed to initialize mDNS local discovery: {e}");
                    None
                }
            }
        } else {
            None
        };

        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let video_tx = Arc::new(Mutex::new(None));
        let stats = Arc::new(TransportStatsInner::new());

        let handle = P2pHandle {
            endpoint: endpoint.clone(),
            cmd_tx,
            video_tx: Arc::clone(&video_tx),
            video_seq: Arc::new(AtomicU64::new(0)),
            stats: Arc::clone(&stats),
        };

        tokio::spawn(run_node_supervisor(
            endpoint,
            mdns,
            config.peer_id,
            config.local_caps,
            config.video_config,
            cmd_rx,
            event_tx,
            video_tx,
            stats,
        ));

        Ok((handle, event_rx))
    }
}

struct ActiveSession {
    conn: Connection,
    is_initiator: bool,
    started_at: Instant,
    ctrl_tx: mpsc::UnboundedSender<ControlMessage>,
    task: tokio::task::JoinHandle<()>,
}

#[allow(clippy::too_many_arguments)]
async fn run_node_supervisor(
    endpoint: Endpoint,
    mdns: Option<MdnsAddressLookup>,
    initial_peer: Option<EndpointId>,
    local_caps: Capabilities,
    video_config: VideoConfig,
    mut cmd_rx: mpsc::UnboundedReceiver<SessionCommand>,
    event_tx: mpsc::UnboundedSender<NetEvent>,
    shared_video_tx: Arc<Mutex<Option<mpsc::Sender<VideoFrame>>>>,
    stats: Arc<TransportStatsInner>,
) {
    let local_id = endpoint.id();
    let (peer_watch_tx, peer_watch_rx) = watch::channel(initial_peer);
    let dial_wake = Arc::new(Notify::new());
    let dial_hint: Arc<Mutex<Option<EndpointAddr>>> = Arc::new(Mutex::new(None));
    let (conn_in_tx, mut conn_in_rx) = mpsc::unbounded_channel::<(Connection, bool)>();
    let (session_done_tx, mut session_done_rx) = mpsc::unbounded_channel::<u64>();
    let (connected_watch_tx, connected_watch_rx) = watch::channel(false);

    // 1. Accept loop: strictly enforces 1-on-1 peer authentication.
    let accept_task = {
        let endpoint = endpoint.clone();
        let peer_rx = peer_watch_rx.clone();
        let conn_tx = conn_in_tx.clone();
        let event_tx = event_tx.clone();
        tokio::spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                let expected = *peer_rx.borrow();
                let conn_tx = conn_tx.clone();
                let event_tx = event_tx.clone();
                tokio::spawn(async move {
                    match incoming.await {
                        Ok(conn) => {
                            let remote = conn.remote_id();
                            if expected != Some(remote) {
                                warn!("rejecting unauthorized peer connection from {remote}");
                                conn.close(VarInt::from_u32(1), b"unauthorized");
                                let _ = event_tx.send(NetEvent::UnauthorizedAttempt(remote));
                                return;
                            }
                            let _ = conn_tx.send((conn, false));
                        }
                        Err(e) => {
                            debug!("incoming connection handshake failed: {e}");
                        }
                    }
                });
            }
        })
    };

    // 2. mDNS discovery listener: wakes dialer immediately when configured peer appears on LAN.
    let mdns_task = mdns.map(|mdns| {
        let peer_rx = peer_watch_rx.clone();
        let wake = Arc::clone(&dial_wake);
        tokio::spawn(async move {
            let mut events = mdns.subscribe().await;
            while let Some(event) = events.next().await {
                if let DiscoveryEvent::Discovered { endpoint_info, .. } = event
                    && *peer_rx.borrow() == Some(endpoint_info.endpoint_id)
                {
                    debug!("mDNS discovered configured peer {}", endpoint_info.endpoint_id);
                    wake.notify_one();
                }
            }
        })
    });

    // 3. Background dial loop: reconnects with backoff whenever offline and peer is configured.
    let dial_task = {
        let endpoint = endpoint.clone();
        let mut peer_rx = peer_watch_rx.clone();
        let mut connected_rx = connected_watch_rx.clone();
        let wake = Arc::clone(&dial_wake);
        let hint = Arc::clone(&dial_hint);
        let conn_tx = conn_in_tx.clone();
        tokio::spawn(async move {
            let mut backoff = Duration::from_millis(500);
            let mut last_attempt = Instant::now() - Duration::from_secs(60);
            loop {
                // Wait until a peer is configured AND we are not currently connected.
                let peer_id = loop {
                    if *connected_rx.borrow() {
                        let connected_at = Instant::now();
                        tokio::select! {
                            res = connected_rx.changed() => {
                                if res.is_err() { return; }
                            }
                            res = peer_rx.changed() => {
                                if res.is_err() { return; }
                                backoff = Duration::from_millis(500);
                            }
                        }
                        if connected_at.elapsed() >= Duration::from_secs(2) {
                            backoff = Duration::from_millis(500);
                        }
                        continue;
                    }
                    if let Some(pid) = *peer_rx.borrow() {
                        break pid;
                    }
                    if peer_rx.changed().await.is_err() {
                        return;
                    }
                };

                // Enforce backoff if the previous dial/session ended in < 2s (e.g. rejected by unpaired peer).
                if last_attempt.elapsed() < Duration::from_secs(2) {
                    tokio::select! {
                        _ = tokio::time::sleep(backoff) => {}
                        _ = peer_rx.changed() => { backoff = Duration::from_millis(500); }
                        _ = connected_rx.changed(), if *connected_rx.borrow() => {}
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(10));
                    if *connected_rx.borrow() {
                        continue;
                    }
                }
                last_attempt = Instant::now();

                let target: EndpointAddr = {
                    let guard = hint.lock().await;
                    match guard.as_ref() {
                        Some(addr) if addr.id == peer_id => addr.clone(),
                        _ => EndpointAddr::from(peer_id),
                    }
                };

                debug!("dialing peer {peer_id}");
                let dial_fut = endpoint.connect(target, ALPN);
                let dial_res = tokio::select! {
                    res = tokio::time::timeout(Duration::from_secs(10), dial_fut) => Some(res),
                    _ = peer_rx.changed() => None,
                    _ = connected_rx.changed(), if *connected_rx.borrow() => None,
                };

                match dial_res {
                    Some(Ok(Ok(conn))) => {
                        info!("connected outbound to peer {}", conn.remote_id());
                        let _ = conn_tx.send((conn, true));
                        // Give supervisor a moment to flip connected_watch before looping.
                        tokio::select! {
                            _ = connected_rx.changed() => {}
                            _ = tokio::time::sleep(Duration::from_millis(200)) => {}
                        }
                    }
                    Some(Ok(Err(e))) => {
                        debug!("dial to {peer_id} failed: {e}");
                        tokio::select! {
                            _ = tokio::time::sleep(backoff) => {}
                            _ = wake.notified() => {}
                            _ = peer_rx.changed() => { backoff = Duration::from_millis(500); }
                            _ = connected_rx.changed() => {}
                        }
                        backoff = (backoff * 2).min(Duration::from_secs(10));
                    }
                    Some(Err(_elapsed)) => {
                        debug!("dial to {peer_id} timed out");
                        tokio::select! {
                            _ = tokio::time::sleep(backoff) => {}
                            _ = wake.notified() => {}
                            _ = peer_rx.changed() => { backoff = Duration::from_millis(500); }
                            _ = connected_rx.changed() => {}
                        }
                        backoff = (backoff * 2).min(Duration::from_secs(10));
                    }
                    None => {
                        backoff = Duration::from_millis(500);
                    }
                }
            }
        })
    };

    let mut active: Option<(u64, ActiveSession)> = None;
    let mut next_session_id: u64 = 1;
    let _ = event_tx.send(NetEvent::ConnStateChanged(ConnState::Offline));

    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(SessionCommand::Control(msg)) => {
                        if let Some((_, sess)) = active.as_ref() {
                            let _ = sess.ctrl_tx.send(msg);
                        }
                    }
                    Some(SessionCommand::SetPeer(new_peer)) => {
                        let _ = peer_watch_tx.send(new_peer);
                        if let Some((_, sess)) = active.take() {
                            sess.task.abort();
                            sess.conn.close(VarInt::from_u32(3), b"peer-changed");
                            *shared_video_tx.lock().await = None;
                            let _ = connected_watch_tx.send(false);
                            let _ = event_tx.send(NetEvent::ConnStateChanged(ConnState::Offline));
                        }
                        dial_wake.notify_one();
                    }
                    Some(SessionCommand::DialHint(addr)) => {
                        *dial_hint.lock().await = Some(addr);
                        dial_wake.notify_one();
                    }
                    Some(SessionCommand::Shutdown) | None => {
                        if let Some((_, sess)) = active.take() {
                            sess.task.abort();
                            sess.conn.close(VarInt::from_u32(0), b"shutdown");
                        }
                        break;
                    }
                }
            }

            Some((conn, is_initiator)) = conn_in_rx.recv() => {
                let expected = *peer_watch_rx.borrow();
                let remote_id = conn.remote_id();
                if expected != Some(remote_id) {
                    conn.close(VarInt::from_u32(1), b"unauthorized");
                    continue;
                }

                // Deterministic tie-breaking on simultaneous dial collisions:
                // - If an active session already exists in the *opposite* direction, the peer with
                //   the lexicographically smaller EndpointId is the canonical initiator.
                // - If the new connection is in the *same* direction (reconnect after drop), replace.
                if let Some((_, existing)) = active.as_ref()
                    && existing.is_initiator != is_initiator
                {
                    let prefer_initiator = local_id.as_bytes() < remote_id.as_bytes();
                    if is_initiator != prefer_initiator {
                        debug!("closing duplicate simultaneous connection (tie-break)");
                        conn.close(VarInt::from_u32(2), b"duplicate");
                        continue;
                    }
                }

                if let Some((_, old)) = active.take() {
                    old.task.abort();
                    old.conn.close(VarInt::from_u32(2), b"superseded");
                }

                let session_id = next_session_id;
                next_session_id += 1;

                let (ctrl_tx, ctrl_rx) = mpsc::unbounded_channel();
                let (vid_tx, vid_rx) = mpsc::channel(VIDEO_TX_QUEUE_CAP);
                *shared_video_tx.lock().await = Some(vid_tx);
                let _ = connected_watch_tx.send(true);

                let conn_clone = conn.clone();
                let caps_clone = local_caps.clone();
                let vcfg_clone = video_config.clone();
                let ev_clone = event_tx.clone();
                let stats_clone = Arc::clone(&stats);
                let done_tx = session_done_tx.clone();

                let task = tokio::spawn(async move {
                    if let Err(e) = run_session(
                        conn_clone,
                        is_initiator,
                        caps_clone,
                        vcfg_clone,
                        ctrl_rx,
                        vid_rx,
                        ev_clone.clone(),
                        stats_clone,
                    )
                    .await
                    {
                        debug!("session {session_id} ended: {e:#}");
                    }
                    let _ = done_tx.send(session_id);
                });

                active = Some((
                    session_id,
                    ActiveSession {
                        conn,
                        is_initiator,
                        started_at: Instant::now(),
                        ctrl_tx,
                        task,
                    },
                ));
            }

            Some(ended_id) = session_done_rx.recv() => {
                if let Some((id, sess)) = active.as_ref()
                    && *id == ended_id
                {
                    let lived = sess.started_at.elapsed();
                    active = None;
                    *shared_video_tx.lock().await = None;
                    stats.set_max_datagram_size(None);
                    let _ = connected_watch_tx.send(false);
                    let _ = event_tx.send(NetEvent::ConnStateChanged(ConnState::Offline));
                    if lived >= Duration::from_secs(2) {
                        dial_wake.notify_one();
                    }
                }
            }
        }
    }

    accept_task.abort();
    dial_task.abort();
    if let Some(t) = mdns_task {
        t.abort();
    }
    *shared_video_tx.lock().await = None;
}

#[allow(clippy::too_many_arguments)]
async fn run_session(
    conn: Connection,
    is_initiator: bool,
    local_caps: Capabilities,
    video_config: VideoConfig,
    mut ctrl_out_rx: mpsc::UnboundedReceiver<ControlMessage>,
    mut vid_out_rx: mpsc::Receiver<VideoFrame>,
    event_tx: mpsc::UnboundedSender<NetEvent>,
    stats: Arc<TransportStatsInner>,
) -> Result<()> {
    stats.set_max_datagram_size(conn.max_datagram_size());

    // 1. Open or accept the two dedicated streams on the single iroh::Connection.
    let (mut ctrl_send, mut ctrl_recv, mut vid_send, mut vid_recv) =
        open_or_accept_streams(&conn, is_initiator).await?;

    // 2. Exchange Capabilities concurrently to avoid any half-duplex stall.
    let local_msg = ControlMessage::Capabilities(local_caps.clone());
    let (_, first_remote) = tokio::try_join!(
        write_control_msg(&mut ctrl_send, &local_msg),
        read_control_msg(&mut ctrl_recv),
    )?;

    let remote_caps = match first_remote {
        Some(ControlMessage::Capabilities(caps)) => caps,
        other => bail!("expected Capabilities handshake first, got {other:?}"),
    };

    let negotiated = negotiate(&local_caps, &remote_caps, &video_config);

    // Emit initial connection state (DirectP2p vs Relay) and SessionReady.
    let initial_state = classify_conn_state(&conn);
    let _ = event_tx.send(NetEvent::ConnStateChanged(initial_state));
    let _ = event_tx.send(NetEvent::SessionReady(negotiated));

    // 3–8. Run all session I/O tasks in a JoinSet so every task is aborted cleanly on exit.
    let mut tasks: tokio::task::JoinSet<Result<()>> = tokio::task::JoinSet::new();

    // 3. Live path monitor task (Relay <-> Connected P2P transitions).
    {
        let conn = conn.clone();
        let event_tx = event_tx.clone();
        tasks.spawn(async move {
            let mut last_state = initial_state;
            let mut path_events = conn.path_events();
            while path_events.next().await.is_some() {
                let next_state = classify_conn_state(&conn);
                if next_state != last_state {
                    last_state = next_state;
                    let _ = event_tx.send(NetEvent::ConnStateChanged(next_state));
                }
            }
            // Path stream ending does not mean control failed; wait forever until session aborts.
            std::future::pending::<()>().await;
            Ok(())
        });
    }

    // 4. Control writer task (high-priority chat, acks, share signals).
    tasks.spawn(async move {
        while let Some(msg) = ctrl_out_rx.recv().await {
            write_control_msg(&mut ctrl_send, &msg).await?;
        }
        let _ = ctrl_send.finish();
        Ok(())
    });

    // 5. Control reader task.
    {
        let event_tx = event_tx.clone();
        tasks.spawn(async move {
            while let Some(msg) = read_control_msg(&mut ctrl_recv).await? {
                match msg {
                    ControlMessage::Capabilities(_) => {}
                    ControlMessage::ChatMsg { id, ts, body } => {
                        let _ = event_tx.send(NetEvent::IncomingChat { id, ts, body });
                    }
                    ControlMessage::Ack { id, ts } => {
                        let _ = event_tx.send(NetEvent::AckReceived { id, ts });
                    }
                    ControlMessage::StartShare {
                        codec,
                        fps,
                        width,
                        height,
                    } => {
                        let _ = event_tx.send(NetEvent::PeerStartedShare {
                            codec,
                            fps,
                            width,
                            height,
                        });
                    }
                    ControlMessage::StopShare => {
                        let _ = event_tx.send(NetEvent::PeerStoppedShare);
                    }
                    ControlMessage::RequestKeyframe => {
                        let _ = event_tx.send(NetEvent::KeyframeRequested);
                    }
                }
            }
            Ok(())
        });
    }

    // 6. Video writer task: QUIC datagram fast-path for small frames, stream fallback for larger frames.
    {
        let conn = conn.clone();
        let stats = Arc::clone(&stats);
        tasks.spawn(async move {
            let mut datagrams_enabled = conn.max_datagram_size().is_some();
            while let Some(frame) = vid_out_rx.recv().await {
                let encoded_len = frame.encoded_len();
                let mut sent_via_dgram = false;

                if datagrams_enabled
                    && let Some(max_dgram) = conn.max_datagram_size()
                    && encoded_len <= max_dgram
                {
                    let raw = frame.encode_bytes();
                    match conn.send_datagram(raw) {
                        Ok(()) => {
                            stats.frames_tx_datagram.fetch_add(1, Ordering::Relaxed);
                            stats.bytes_tx.fetch_add(encoded_len as u64, Ordering::Relaxed);
                            sent_via_dgram = true;
                        }
                        Err(SendDatagramError::UnsupportedByPeer | SendDatagramError::Disabled) => {
                            datagrams_enabled = false;
                        }
                        Err(SendDatagramError::TooLarge) => {
                            // Fall through to reliable video stream below.
                        }
                        Err(SendDatagramError::ConnectionLost(e)) => {
                            return Err(e.into());
                        }
                    }
                }

                if !sent_via_dgram {
                    write_video_frame(&mut vid_send, &frame).await?;
                    stats.frames_tx_stream.fetch_add(1, Ordering::Relaxed);
                    stats.bytes_tx.fetch_add(encoded_len as u64, Ordering::Relaxed);
                }
            }
            let _ = vid_send.finish();
            Ok(())
        });
    }

    // 7. Video stream reader task.
    {
        let event_tx = event_tx.clone();
        let stats = Arc::clone(&stats);
        tasks.spawn(async move {
            while let Some(frame) = read_video_frame(&mut vid_recv).await? {
                let len = frame.encoded_len() as u64;
                stats.frames_rx_stream.fetch_add(1, Ordering::Relaxed);
                stats.bytes_rx.fetch_add(len, Ordering::Relaxed);
                let _ = event_tx.send(NetEvent::IncomingVideoFrame(frame));
            }
            Ok(())
        });
    }

    // 8. Video datagram reader task.
    {
        let conn = conn.clone();
        let event_tx = event_tx.clone();
        let stats = Arc::clone(&stats);
        tasks.spawn(async move {
            loop {
                let raw = conn.read_datagram().await?;
                let len = raw.len() as u64;
                match VideoFrame::decode_bytes(raw) {
                    Ok(frame) => {
                        stats.frames_rx_datagram.fetch_add(1, Ordering::Relaxed);
                        stats.bytes_rx.fetch_add(len, Ordering::Relaxed);
                        let _ = event_tx.send(NetEvent::IncomingVideoFrame(frame));
                    }
                    Err(e) => {
                        debug!("ignoring invalid video datagram: {e}");
                    }
                }
            }
        });
    }

    // Wait until any critical task exits or the connection closes; dropping `tasks` aborts the rest.
    let res = tokio::select! {
        maybe_res = tasks.join_next() => {
            match maybe_res {
                Some(Ok(r)) => r,
                Some(Err(join_err)) => Err(join_err.into()),
                None => Ok(()),
            }
        }
        err = conn.closed() => Err(err.into()),
    };

    tasks.abort_all();
    res
}

async fn open_or_accept_streams(
    conn: &Connection,
    is_initiator: bool,
) -> Result<(SendStream, RecvStream, SendStream, RecvStream)> {
    if is_initiator {
        let (mut ctrl_send, ctrl_recv) = conn
            .open_bi()
            .await
            .context("failed to open control bi-stream")?;
        ctrl_send.write_all(&[STREAM_CONTROL]).await?;

        let (mut vid_send, vid_recv) = conn
            .open_bi()
            .await
            .context("failed to open video bi-stream")?;
        vid_send.write_all(&[STREAM_VIDEO]).await?;

        Ok((ctrl_send, ctrl_recv, vid_send, vid_recv))
    } else {
        let mut ctrl: Option<(SendStream, RecvStream)> = None;
        let mut vid: Option<(SendStream, RecvStream)> = None;

        while ctrl.is_none() || vid.is_none() {
            let (send, mut recv) = conn
                .accept_bi()
                .await
                .context("failed to accept peer bi-stream")?;
            let mut tag = [0u8; 1];
            recv.read_exact(&mut tag)
                .await
                .context("failed reading stream type tag")?;
            match tag[0] {
                STREAM_CONTROL => ctrl = Some((send, recv)),
                STREAM_VIDEO => vid = Some((send, recv)),
                other => bail!("unexpected stream tag 0x{other:02x}"),
            }
        }

        let (cs, cr) = ctrl.expect("checked Some");
        let (vs, vr) = vid.expect("checked Some");
        Ok((cs, cr, vs, vr))
    }
}

fn classify_conn_state(conn: &Connection) -> ConnState {
    let paths = conn.paths();
    if paths.is_empty() {
        return ConnState::Relay;
    }
    for path in paths.iter() {
        if path.is_selected() {
            return if path.is_ip() {
                ConnState::DirectP2p
            } else {
                ConnState::Relay
            };
        }
    }
    if paths.iter().any(|p| p.is_ip()) {
        ConnState::DirectP2p
    } else {
        ConnState::Relay
    }
}

/// Helper for constructing a keyframe flag bitmask.
pub fn frame_flags(is_keyframe: bool) -> u8 {
    if is_keyframe { FRAME_FLAG_KEYFRAME } else { 0 }
}
