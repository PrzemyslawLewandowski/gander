use crate::bitrate::QualityPreset;
use crate::codec::{Capabilities, CodecChoice, NegotiatedCodecs, negotiate};
use crate::config::VideoConfig;
use crate::protocol::{
    ALPN, ControlMessage, FRAME_FLAG_KEYFRAME, MAX_UNAUTH_HELLO_LEN, PeerHello, STREAM_CONTROL,
    STREAM_VIDEO, VideoFrame, read_control_msg, read_control_msg_bounded, read_video_frame,
    write_control_msg, write_video_frame,
};
use anyhow::{Context, Result, bail};
use bytes::Bytes;
use iroh::endpoint::{Connection, RecvStream, SendStream, VarInt, presets};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, SecretKey};
use iroh_mdns_address_lookup::{DiscoveryEvent, MdnsAddressLookup};
use n0_future::StreamExt;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, Notify, Semaphore, mpsc, watch};
use tracing::{debug, info, warn};
use uuid::Uuid;

/// Maximum number of queued outgoing video frames per peer before stale delta frames are dropped.
const VIDEO_TX_QUEUE_CAP: usize = 32;

/// Maximum number of queued outgoing control messages per peer session.
const CONTROL_TX_QUEUE_CAP: usize = 256;

/// Global cap on concurrent incoming QUIC handshakes accepted before policy checks.
const MAX_CONCURRENT_INCOMING_CONNS: usize = 128;

/// Global cap on concurrent unknown-peer bounded `PeerHello` peeks (Sybil protection).
const MAX_CONCURRENT_UNAUTH_PEEKS: usize = 32;

/// Maximum entries tracked in the unknown-peer peek cooldown map.
const MAX_PEEK_LIMITER_ENTRIES: usize = 1024;

/// Timeout applied to the authenticated `run_session` control + video stream handshake.
const SESSION_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

type VideoSinkSlot = Arc<RwLock<Option<mpsc::Sender<(EndpointId, VideoFrame)>>>>;

/// Timeout applied when peeking `PeerHello` from an unknown peer.
const UNAUTH_PEEK_TIMEOUT: Duration = Duration::from_secs(3);

/// Minimum spacing between unknown-peer peek tasks for the same `EndpointId`.
const UNAUTH_PEEK_COOLDOWN: Duration = Duration::from_millis(200);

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

/// Last ~1s rolling transport + QUIC telemetry window for a peer session.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RecentTransportStats {
    pub window_secs: f64,
    pub tx_fps: f64,
    pub tx_kbps: f64,
    pub tx_dropped: u64,
    pub tx_keyframes: u64,
    pub tx_max_frame_bytes: u64,
    pub tx_max_write_ms: u64,
    pub tx_max_queue_depth: u64,
    pub rx_fps: f64,
    pub rx_kbps: f64,
    pub rx_seq_gaps: u64,
    pub rx_ipc_dropped: u64,
    pub rx_keyframes: u64,
    pub rx_max_frame_bytes: u64,
    pub rx_max_pts_gap_ms: u64,
    pub rx_max_arrival_gap_ms: u64,
    /// Selected QUIC path metrics sampled at end of window.
    pub quic_is_p2p: Option<bool>,
    pub quic_rtt_ms: Option<f64>,
    pub quic_cwnd_bytes: Option<u64>,
    pub quic_sent_packets: u64,
    pub quic_lost_packets: u64,
    pub quic_congestion_events: u64,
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
    pub rx_seq_gaps: u64,
    pub rx_ipc_dropped: u64,
    pub avg_tx_frame_bytes: u64,
    pub avg_rx_frame_bytes: u64,
    pub tx_fps: f64,
    pub rx_fps: f64,
    pub tx_kbps: f64,
    pub rx_kbps: f64,
    pub max_datagram_size: Option<usize>,
    pub elapsed_secs: f64,
    pub recent: RecentTransportStats,
}

#[derive(Debug, Default)]
struct RxFrameTracker {
    last_seq: Option<u64>,
    last_pts_ns: Option<u64>,
    last_rx_at: Option<Instant>,
}

/// Gaps longer than this between incoming frames are treated as idle breaks between share
/// sessions rather than intra-stream stalls.
const RX_IDLE_SESSION_GAP_MS: u64 = 5_000;

#[derive(Debug)]
struct TransportStatsInner {
    frames_tx_stream: AtomicU64,
    frames_tx_datagram: AtomicU64,
    frames_tx_dropped: AtomicU64,
    frames_tx_keyframes: AtomicU64,
    bytes_tx: AtomicU64,
    frames_rx_stream: AtomicU64,
    frames_rx_datagram: AtomicU64,
    frames_rx_keyframes: AtomicU64,
    bytes_rx: AtomicU64,
    rx_seq_gaps: AtomicU64,
    rx_ipc_dropped: AtomicU64,
    rx_needs_keyframe: AtomicBool,
    max_datagram_size: AtomicU64,
    // Per-1s window maxes (swapped to 0 on each telemetry tick)
    win_tx_max_frame_bytes: AtomicU64,
    win_tx_max_write_ms: AtomicU64,
    win_tx_max_queue_depth: AtomicU64,
    win_rx_max_frame_bytes: AtomicU64,
    win_rx_max_pts_gap_ms: AtomicU64,
    win_rx_max_arrival_gap_ms: AtomicU64,
    rx_tracker: std::sync::Mutex<RxFrameTracker>,
    recent: std::sync::Mutex<RecentTransportStats>,
    started_at: std::sync::Mutex<Instant>,
}

#[derive(Debug, Clone, Copy)]
struct QuicPathSample {
    is_p2p: Option<bool>,
    rtt_ms: Option<f64>,
    cwnd_bytes: Option<u64>,
    sent_packets: u64,
    lost_packets: u64,
    congestion_events: u64,
}

#[derive(Debug, Clone, Copy)]
struct TelemetryBaseline {
    tick_at: Instant,
    tx_frames: u64,
    tx_dropped: u64,
    tx_keyframes: u64,
    tx_bytes: u64,
    rx_frames: u64,
    rx_keyframes: u64,
    rx_bytes: u64,
    rx_seq_gaps: u64,
    rx_ipc_dropped: u64,
    quic_sent_packets: u64,
    quic_lost_packets: u64,
    quic_congestion_events: u64,
}

impl TelemetryBaseline {
    fn from_now(stats: &TransportStatsInner, quic: QuicPathSample) -> Self {
        Self {
            tick_at: Instant::now(),
            tx_frames: stats.frames_tx_stream.load(Ordering::Relaxed)
                + stats.frames_tx_datagram.load(Ordering::Relaxed),
            tx_dropped: stats.frames_tx_dropped.load(Ordering::Relaxed),
            tx_keyframes: stats.frames_tx_keyframes.load(Ordering::Relaxed),
            tx_bytes: stats.bytes_tx.load(Ordering::Relaxed),
            rx_frames: stats.frames_rx_stream.load(Ordering::Relaxed)
                + stats.frames_rx_datagram.load(Ordering::Relaxed),
            rx_keyframes: stats.frames_rx_keyframes.load(Ordering::Relaxed),
            rx_bytes: stats.bytes_rx.load(Ordering::Relaxed),
            rx_seq_gaps: stats.rx_seq_gaps.load(Ordering::Relaxed),
            rx_ipc_dropped: stats.rx_ipc_dropped.load(Ordering::Relaxed),
            quic_sent_packets: quic.sent_packets,
            quic_lost_packets: quic.lost_packets,
            quic_congestion_events: quic.congestion_events,
        }
    }
}

fn counter_delta(current: u64, prev: u64) -> u64 {
    if current >= prev {
        current - prev
    } else {
        // Counter was reset between ticks.
        current
    }
}

impl TransportStatsInner {
    fn new() -> Self {
        Self {
            frames_tx_stream: AtomicU64::new(0),
            frames_tx_datagram: AtomicU64::new(0),
            frames_tx_dropped: AtomicU64::new(0),
            frames_tx_keyframes: AtomicU64::new(0),
            bytes_tx: AtomicU64::new(0),
            frames_rx_stream: AtomicU64::new(0),
            frames_rx_datagram: AtomicU64::new(0),
            frames_rx_keyframes: AtomicU64::new(0),
            bytes_rx: AtomicU64::new(0),
            rx_seq_gaps: AtomicU64::new(0),
            rx_ipc_dropped: AtomicU64::new(0),
            rx_needs_keyframe: AtomicBool::new(false),
            max_datagram_size: AtomicU64::new(0),
            win_tx_max_frame_bytes: AtomicU64::new(0),
            win_tx_max_write_ms: AtomicU64::new(0),
            win_tx_max_queue_depth: AtomicU64::new(0),
            win_rx_max_frame_bytes: AtomicU64::new(0),
            win_rx_max_pts_gap_ms: AtomicU64::new(0),
            win_rx_max_arrival_gap_ms: AtomicU64::new(0),
            rx_tracker: std::sync::Mutex::new(RxFrameTracker::default()),
            recent: std::sync::Mutex::new(RecentTransportStats::default()),
            started_at: std::sync::Mutex::new(Instant::now()),
        }
    }

    fn reset(&self) {
        self.frames_tx_stream.store(0, Ordering::Relaxed);
        self.frames_tx_datagram.store(0, Ordering::Relaxed);
        self.frames_tx_dropped.store(0, Ordering::Relaxed);
        self.frames_tx_keyframes.store(0, Ordering::Relaxed);
        self.bytes_tx.store(0, Ordering::Relaxed);
        self.frames_rx_stream.store(0, Ordering::Relaxed);
        self.frames_rx_datagram.store(0, Ordering::Relaxed);
        self.frames_rx_keyframes.store(0, Ordering::Relaxed);
        self.bytes_rx.store(0, Ordering::Relaxed);
        self.rx_seq_gaps.store(0, Ordering::Relaxed);
        self.rx_ipc_dropped.store(0, Ordering::Relaxed);
        self.rx_needs_keyframe.store(false, Ordering::Relaxed);
        self.win_tx_max_frame_bytes.store(0, Ordering::Relaxed);
        self.win_tx_max_write_ms.store(0, Ordering::Relaxed);
        self.win_tx_max_queue_depth.store(0, Ordering::Relaxed);
        self.win_rx_max_frame_bytes.store(0, Ordering::Relaxed);
        self.win_rx_max_pts_gap_ms.store(0, Ordering::Relaxed);
        self.win_rx_max_arrival_gap_ms.store(0, Ordering::Relaxed);
        if let Ok(mut guard) = self.rx_tracker.lock() {
            *guard = RxFrameTracker::default();
        }
        if let Ok(mut guard) = self.recent.lock() {
            *guard = RecentTransportStats::default();
        }
        if let Ok(mut guard) = self.started_at.lock() {
            *guard = Instant::now();
        }
    }

    fn record_tx_queue_depth(&self, depth: u64) {
        self.win_tx_max_queue_depth
            .fetch_max(depth, Ordering::Relaxed);
    }

    fn record_tx_sent(&self, encoded_len: u64, is_keyframe: bool, write_ms: u64) {
        self.frames_tx_stream.fetch_add(1, Ordering::Relaxed);
        self.bytes_tx.fetch_add(encoded_len, Ordering::Relaxed);
        if is_keyframe {
            self.frames_tx_keyframes.fetch_add(1, Ordering::Relaxed);
        }
        self.win_tx_max_frame_bytes
            .fetch_max(encoded_len, Ordering::Relaxed);
        self.win_tx_max_write_ms
            .fetch_max(write_ms, Ordering::Relaxed);
    }

    fn record_rx_frame(
        &self,
        seq: u64,
        pts_ns: u64,
        is_keyframe: bool,
        encoded_len: u64,
        is_datagram: bool,
    ) {
        if is_datagram {
            self.frames_rx_datagram.fetch_add(1, Ordering::Relaxed);
        } else {
            self.frames_rx_stream.fetch_add(1, Ordering::Relaxed);
        }
        self.bytes_rx.fetch_add(encoded_len, Ordering::Relaxed);
        if is_keyframe {
            self.frames_rx_keyframes.fetch_add(1, Ordering::Relaxed);
        }
        self.win_rx_max_frame_bytes
            .fetch_max(encoded_len, Ordering::Relaxed);

        let now = Instant::now();
        if let Ok(mut tracker) = self.rx_tracker.lock() {
            let arr_gap_ms = tracker
                .last_rx_at
                .map(|prev| now.saturating_duration_since(prev).as_millis() as u64);
            let within_active_stream = arr_gap_ms.is_some_and(|ms| ms < RX_IDLE_SESSION_GAP_MS);
            if within_active_stream && let Some(gap_ms) = arr_gap_ms {
                self.win_rx_max_arrival_gap_ms
                    .fetch_max(gap_ms, Ordering::Relaxed);
            }

            if let Some(prev_seq) = tracker.last_seq
                && let Some(expected_next) = prev_seq.checked_add(1)
            {
                if seq > expected_next {
                    self.rx_seq_gaps
                        .fetch_add(seq - expected_next, Ordering::Relaxed);
                    self.rx_needs_keyframe.store(true, Ordering::Relaxed);
                } else if seq == expected_next
                    && within_active_stream
                    && let Some(prev_pts) = tracker.last_pts_ns
                    && pts_ns > prev_pts
                {
                    let pts_gap_ms = (pts_ns - prev_pts) / 1_000_000;
                    self.win_rx_max_pts_gap_ms
                        .fetch_max(pts_gap_ms, Ordering::Relaxed);
                }
            }

            tracker.last_seq = Some(seq);
            tracker.last_pts_ns = (pts_ns > 0).then_some(pts_ns);
            tracker.last_rx_at = Some(now);
        }
    }

    fn record_rx_ipc_drop(&self) {
        self.rx_ipc_dropped.fetch_add(1, Ordering::Relaxed);
        self.rx_needs_keyframe.store(true, Ordering::Relaxed);
    }

    fn take_rx_needs_keyframe(&self) -> bool {
        self.rx_needs_keyframe.swap(false, Ordering::Relaxed)
    }

    fn roll_window(
        &self,
        baseline: &mut TelemetryBaseline,
        quic: QuicPathSample,
    ) -> (RecentTransportStats, u64, u64) {
        let now = Instant::now();
        let window_secs = now
            .saturating_duration_since(baseline.tick_at)
            .as_secs_f64()
            .max(0.001);

        let tx_frames = self.frames_tx_stream.load(Ordering::Relaxed)
            + self.frames_tx_datagram.load(Ordering::Relaxed);
        let tx_dropped = self.frames_tx_dropped.load(Ordering::Relaxed);
        let tx_keyframes = self.frames_tx_keyframes.load(Ordering::Relaxed);
        let tx_bytes = self.bytes_tx.load(Ordering::Relaxed);
        let rx_frames = self.frames_rx_stream.load(Ordering::Relaxed)
            + self.frames_rx_datagram.load(Ordering::Relaxed);
        let rx_keyframes = self.frames_rx_keyframes.load(Ordering::Relaxed);
        let rx_bytes = self.bytes_rx.load(Ordering::Relaxed);
        let rx_seq_gaps = self.rx_seq_gaps.load(Ordering::Relaxed);
        let rx_ipc_dropped = self.rx_ipc_dropped.load(Ordering::Relaxed);

        let d_tx_frames = counter_delta(tx_frames, baseline.tx_frames);
        let d_tx_dropped = counter_delta(tx_dropped, baseline.tx_dropped);
        let d_tx_kf = counter_delta(tx_keyframes, baseline.tx_keyframes);
        let d_tx_bytes = counter_delta(tx_bytes, baseline.tx_bytes);
        let d_rx_frames = counter_delta(rx_frames, baseline.rx_frames);
        let d_rx_kf = counter_delta(rx_keyframes, baseline.rx_keyframes);
        let d_rx_bytes = counter_delta(rx_bytes, baseline.rx_bytes);
        let d_rx_seq_gaps = counter_delta(rx_seq_gaps, baseline.rx_seq_gaps);
        let d_rx_ipc_dropped = counter_delta(rx_ipc_dropped, baseline.rx_ipc_dropped);
        let d_quic_sent = counter_delta(quic.sent_packets, baseline.quic_sent_packets);
        let d_quic_lost = counter_delta(quic.lost_packets, baseline.quic_lost_packets);
        let d_quic_cong = counter_delta(quic.congestion_events, baseline.quic_congestion_events);

        *baseline = TelemetryBaseline {
            tick_at: now,
            tx_frames,
            tx_dropped,
            tx_keyframes,
            tx_bytes,
            rx_frames,
            rx_keyframes,
            rx_bytes,
            rx_seq_gaps,
            rx_ipc_dropped,
            quic_sent_packets: quic.sent_packets,
            quic_lost_packets: quic.lost_packets,
            quic_congestion_events: quic.congestion_events,
        };

        let recent = RecentTransportStats {
            window_secs,
            tx_fps: d_tx_frames as f64 / window_secs,
            tx_kbps: (d_tx_bytes as f64 * 8.0 / 1000.0) / window_secs,
            tx_dropped: d_tx_dropped,
            tx_keyframes: d_tx_kf,
            tx_max_frame_bytes: self.win_tx_max_frame_bytes.swap(0, Ordering::Relaxed),
            tx_max_write_ms: self.win_tx_max_write_ms.swap(0, Ordering::Relaxed),
            tx_max_queue_depth: self.win_tx_max_queue_depth.swap(0, Ordering::Relaxed),
            rx_fps: d_rx_frames as f64 / window_secs,
            rx_kbps: (d_rx_bytes as f64 * 8.0 / 1000.0) / window_secs,
            rx_seq_gaps: d_rx_seq_gaps,
            rx_ipc_dropped: d_rx_ipc_dropped,
            rx_keyframes: d_rx_kf,
            rx_max_frame_bytes: self.win_rx_max_frame_bytes.swap(0, Ordering::Relaxed),
            rx_max_pts_gap_ms: self.win_rx_max_pts_gap_ms.swap(0, Ordering::Relaxed),
            rx_max_arrival_gap_ms: self.win_rx_max_arrival_gap_ms.swap(0, Ordering::Relaxed),
            quic_is_p2p: quic.is_p2p,
            quic_rtt_ms: quic.rtt_ms,
            quic_cwnd_bytes: quic.cwnd_bytes,
            quic_sent_packets: d_quic_sent,
            quic_lost_packets: d_quic_lost,
            quic_congestion_events: d_quic_cong,
        };

        if let Ok(mut guard) = self.recent.lock() {
            *guard = recent;
        }
        (recent, d_tx_frames, d_rx_frames)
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
        let rx_seq_gaps = self.rx_seq_gaps.load(Ordering::Relaxed);
        let rx_ipc_dropped = self.rx_ipc_dropped.load(Ordering::Relaxed);

        let total_tx_frames = frames_tx_stream + frames_tx_datagram;
        let total_rx_frames = frames_rx_stream + frames_rx_datagram;
        let elapsed_secs = self
            .started_at
            .lock()
            .map(|t| t.elapsed().as_secs_f64())
            .unwrap_or(0.0);
        let denom = elapsed_secs.max(0.001);

        let max_dgram = self.max_datagram_size.load(Ordering::Relaxed);
        let recent = self.recent.lock().map(|g| *g).unwrap_or_default();

        TransportStatsSnapshot {
            frames_tx_stream,
            frames_tx_datagram,
            frames_tx_dropped,
            bytes_tx,
            frames_rx_stream,
            frames_rx_datagram,
            bytes_rx,
            rx_seq_gaps,
            rx_ipc_dropped,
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
            recent,
        }
    }
}

/// Metadata returned when an incoming unknown peer redeems a valid single-use invite token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedeemedInvite {
    pub label: Option<String>,
}

/// Verifier seam plugged into `P2pConfig` to validate & atomically consume single-use invite tokens.
pub trait InviteVerifier: Send + Sync + fmt::Debug {
    fn verify_and_consume(&self, token: &str) -> Option<RedeemedInvite>;
}

/// Initial peer specification passed to `P2pConfig`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerDialSpec {
    pub peer_id: EndpointId,
    pub invite_token: Option<String>,
}

impl PeerDialSpec {
    pub fn new(peer_id: EndpointId) -> Self {
        Self {
            peer_id,
            invite_token: None,
        }
    }

    pub fn with_invite_token(peer_id: EndpointId, token: impl Into<String>) -> Self {
        Self {
            peer_id,
            invite_token: Some(token.into()),
        }
    }
}

/// Configuration used to spawn a multi-peer `P2pNode`.
#[derive(Debug, Clone)]
pub struct P2pConfig {
    pub secret_key: SecretKey,
    pub peers: Vec<PeerDialSpec>,
    pub blocked_peers: HashSet<EndpointId>,
    pub display_name: Option<String>,
    pub local_caps: Capabilities,
    pub video_config: VideoConfig,
    /// Use `iroh::endpoint::presets::N0` (public N0 relays + DNS/Pkarr lookup).
    /// Set to `false` in offline loopback or isolated Docker tests (`presets::Minimal`).
    pub use_n0_preset: bool,
    /// Optional explicit relay mode override (e.g., `RelayMode::Disabled` or a local `iroh-relay`).
    pub relay_mode: Option<RelayMode>,
    /// Enable local LAN mDNS peer discovery without internet access.
    pub enable_mdns: bool,
    /// Optional invite verifier hook (wired in Spec 4).
    pub invite_verifier: Option<Arc<dyn InviteVerifier>>,
}

/// Events emitted by `P2pNode` to the TUI or application controller.
#[derive(Debug, Clone)]
pub enum NetEvent {
    ConnStateChanged {
        peer_id: EndpointId,
        state: ConnState,
    },
    /// Emitted once per established peer connection immediately after the `PeerHello` handshake.
    /// The caller should flush that peer's pending `Outbox` messages upon receiving this event.
    SessionReady {
        peer_id: EndpointId,
        codecs: NegotiatedCodecs,
        remote_caps: Capabilities,
        display_name: Option<String>,
    },
    IncomingChat {
        peer_id: EndpointId,
        id: Uuid,
        ts: u64,
        body: String,
    },
    AckReceived {
        peer_id: EndpointId,
        id: Uuid,
        ts: u64,
    },
    PeerOfferedShare {
        peer_id: EndpointId,
        codec: CodecChoice,
        fps: u32,
    },
    PeerAcceptedShare {
        peer_id: EndpointId,
    },
    PeerDeclinedShare {
        peer_id: EndpointId,
    },
    PeerStartedShare {
        peer_id: EndpointId,
        codec: CodecChoice,
        fps: u32,
        width: u32,
        height: u32,
    },
    PeerStoppedShare {
        peer_id: EndpointId,
    },
    KeyframeRequested {
        peer_id: EndpointId,
    },
    /// Remote peer requested a session quality and/or framerate change for the active share.
    /// `fps == Some(0)` means reset to `auto`.
    PeerRequestedTuning {
        peer_id: EndpointId,
        quality: Option<QualityPreset>,
        fps: Option<u32>,
    },
    /// Remote receiver's hardware decoder failed at startup so the local sender can step down.
    PeerRxCodecFailed {
        peer_id: EndpointId,
        codec: CodecChoice,
    },
    IncomingVideoFrame {
        peer_id: EndpointId,
        frame: VideoFrame,
    },
    /// Unknown non-blocked peer attempted to connect without redeeming an invite.
    ContactRequest {
        peer_id: EndpointId,
        display_name: Option<String>,
    },
    /// Unknown non-blocked peer presented a valid single-use invite token and was promoted live.
    InviteRedeemed {
        peer_id: EndpointId,
        label: Option<String>,
        display_name: Option<String>,
    },
    /// Permanently blocked peer was dropped immediately at the QUIC accept layer.
    BlockedAttempt(EndpointId),
    StatusNotice {
        peer_id: Option<EndpointId>,
        message: String,
    },
}

enum SessionCommand {
    Control {
        peer_id: EndpointId,
        msg: ControlMessage,
    },
    AddPeer {
        peer_id: EndpointId,
        invite_token: Option<String>,
    },
    RemovePeer(EndpointId),
    BlockPeer(EndpointId),
    UnblockPeer(EndpointId),
    SetDisplayName(Option<String>),
    DialHint(EndpointAddr),
    Shutdown,
}

/// Result of attempting to enqueue a video frame on a peer's bounded TX queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendVideoOutcome {
    /// Frame was accepted into the peer's outgoing video queue.
    Enqueued,
    /// Frame was dropped due to queue pressure and the stream entered keyframe-recovery mode;
    /// caller should request a debounced IDR keyframe from the local encoder.
    DroppedNeedsKeyframe,
    /// Non-keyframe dropped cleanly because an earlier frame in the current GOP was already
    /// dropped and we are waiting for the next keyframe.
    DroppedAwaitingKeyframe,
    /// Peer is not currently connected.
    Disconnected,
}

struct PeerFastPath {
    video_tx: Option<mpsc::Sender<VideoFrame>>,
    video_seq: Arc<AtomicU64>,
    tx_awaiting_keyframe: Arc<AtomicBool>,
    stats: Arc<TransportStatsInner>,
}

impl PeerFastPath {
    fn new(stats: Arc<TransportStatsInner>) -> Self {
        Self {
            video_tx: None,
            video_seq: Arc::new(AtomicU64::new(0)),
            tx_awaiting_keyframe: Arc::new(AtomicBool::new(false)),
            stats,
        }
    }
}

/// Handle to a running multi-peer `iroh` 1.x P2P node.
#[derive(Clone)]
pub struct P2pHandle {
    endpoint: Endpoint,
    cmd_tx: mpsc::UnboundedSender<SessionCommand>,
    fast_paths: Arc<RwLock<HashMap<EndpointId, PeerFastPath>>>,
    video_sink: VideoSinkSlot,
}

impl P2pHandle {
    /// Route incoming video frames to a dedicated bounded channel instead of the unbounded
    /// `NetEvent` stream. When the channel is full, overflow frames are dropped immediately and
    /// `rx_needs_keyframe` is latched so the receiver requests a recovery IDR without OOM.
    pub fn set_video_sink(&self, tx: mpsc::Sender<(EndpointId, VideoFrame)>) {
        *self.video_sink.write().expect("video_sink lock poisoned") = Some(tx);
    }

    pub fn local_id(&self) -> EndpointId {
        self.endpoint.id()
    }

    pub fn local_addr(&self) -> EndpointAddr {
        self.endpoint.addr()
    }

    fn send_control(&self, peer_id: EndpointId, msg: ControlMessage) -> Result<()> {
        self.cmd_tx
            .send(SessionCommand::Control { peer_id, msg })
            .map_err(|_| anyhow::anyhow!("P2P node has shut down"))
    }

    pub fn send_chat(&self, peer_id: EndpointId, id: Uuid, ts: u64, body: String) -> Result<()> {
        self.send_control(peer_id, ControlMessage::ChatMsg { id, ts, body })
    }

    pub fn send_ack(&self, peer_id: EndpointId, id: Uuid, ts: u64) -> Result<()> {
        self.send_control(peer_id, ControlMessage::Ack { id, ts })
    }

    pub fn send_offer_share(
        &self,
        peer_id: EndpointId,
        codec: CodecChoice,
        fps: u32,
    ) -> Result<()> {
        self.send_control(peer_id, ControlMessage::OfferShare { codec, fps })
    }

    pub fn send_accept_share(&self, peer_id: EndpointId) -> Result<()> {
        self.reset_stats(peer_id);
        self.send_control(peer_id, ControlMessage::AcceptShare)
    }

    pub fn send_decline_share(&self, peer_id: EndpointId) -> Result<()> {
        self.send_control(peer_id, ControlMessage::DeclineShare)
    }

    pub fn send_start_share(
        &self,
        peer_id: EndpointId,
        codec: CodecChoice,
        fps: u32,
        width: u32,
        height: u32,
    ) -> Result<()> {
        self.reset_stats(peer_id);
        self.send_control(
            peer_id,
            ControlMessage::StartShare {
                codec,
                fps,
                width,
                height,
            },
        )
    }

    pub fn send_stop_share(&self, peer_id: EndpointId) -> Result<()> {
        self.send_control(peer_id, ControlMessage::StopShare)
    }

    pub fn send_request_keyframe(&self, peer_id: EndpointId) -> Result<()> {
        self.send_control(peer_id, ControlMessage::RequestKeyframe)
    }

    pub fn send_rx_codec_failed(&self, peer_id: EndpointId, codec: CodecChoice) -> Result<()> {
        self.send_control(peer_id, ControlMessage::RxCodecFailed { codec })
    }

    pub fn send_share_tuning(
        &self,
        peer_id: EndpointId,
        quality: Option<QualityPreset>,
        fps: Option<u32>,
    ) -> Result<()> {
        self.send_control(peer_id, ControlMessage::ShareTuning { quality, fps })
    }

    /// Enqueue an encoded video frame for low-latency transmission to `peer_id`.
    ///
    /// Uses a bounded per-peer queue. Under congestion, stale non-keyframe packets are dropped
    /// immediately rather than accumulating latency, and remaining delta frames in the broken GOP
    /// are skipped until the next keyframe is enqueued cleanly.
    pub async fn send_video_frame(
        &self,
        peer_id: EndpointId,
        pts_ns: u64,
        flags: u8,
        data: Bytes,
    ) -> SendVideoOutcome {
        let target = {
            let guard = self.fast_paths.read().expect("fast_paths lock poisoned");
            guard.get(&peer_id).and_then(|fp| {
                fp.video_tx.clone().map(|tx| {
                    (
                        tx,
                        Arc::clone(&fp.video_seq),
                        Arc::clone(&fp.tx_awaiting_keyframe),
                        Arc::clone(&fp.stats),
                    )
                })
            })
        };
        let Some((tx, seq_counter, awaiting_kf, stats)) = target else {
            return SendVideoOutcome::Disconnected;
        };

        let seq = seq_counter.fetch_add(1, Ordering::Relaxed);
        let frame = VideoFrame {
            seq,
            pts_ns,
            flags,
            data,
        };

        enqueue_video_frame(&tx, &awaiting_kf, &stats, frame).await
    }

    /// Authorize and begin dialing a peer concurrently.
    pub fn add_peer(&self, peer_id: EndpointId, invite_token: Option<String>) {
        let _ = self.cmd_tx.send(SessionCommand::AddPeer {
            peer_id,
            invite_token,
        });
    }

    /// Disconnect and stop dialing a peer.
    pub fn remove_peer(&self, peer_id: EndpointId) {
        let _ = self.cmd_tx.send(SessionCommand::RemovePeer(peer_id));
    }

    /// Permanently block a peer (disconnects immediately and drops future QUIC connections).
    pub fn block_peer(&self, peer_id: EndpointId) {
        let _ = self.cmd_tx.send(SessionCommand::BlockPeer(peer_id));
    }

    /// Remove a peer from the QUIC-level blocklist.
    pub fn unblock_peer(&self, peer_id: EndpointId) {
        let _ = self.cmd_tx.send(SessionCommand::UnblockPeer(peer_id));
    }

    /// Update the local display name advertised in future `PeerHello` handshakes.
    pub fn set_display_name(&self, display_name: Option<String>) {
        let _ = self
            .cmd_tx
            .send(SessionCommand::SetDisplayName(display_name));
    }

    /// Provide a direct `EndpointAddr` hint for a specific peer (local tests or manual LAN peering).
    pub fn connect_addr(&self, addr: EndpointAddr) {
        let _ = self.cmd_tx.send(SessionCommand::DialHint(addr));
    }

    pub fn stats(&self, peer_id: EndpointId) -> TransportStatsSnapshot {
        let guard = self.fast_paths.read().expect("fast_paths lock poisoned");
        guard
            .get(&peer_id)
            .map(|fp| fp.stats.snapshot())
            .unwrap_or_default()
    }

    pub fn reset_stats(&self, peer_id: EndpointId) {
        let guard = self.fast_paths.read().expect("fast_paths lock poisoned");
        if let Some(fp) = guard.get(&peer_id) {
            fp.tx_awaiting_keyframe.store(false, Ordering::Relaxed);
            fp.stats.reset();
        }
    }

    /// Record that the local RX TUI -> video-worker IPC queue dropped an incoming video frame.
    pub fn record_rx_ipc_drop(&self, peer_id: EndpointId) {
        let guard = self.fast_paths.read().expect("fast_paths lock poisoned");
        if let Some(fp) = guard.get(&peer_id) {
            fp.stats.record_rx_ipc_drop();
        }
    }

    /// Return `true` (and clear the flag) if an RX `seq` gap or RX IPC drop occurred since the
    /// last check, indicating the receiver should request a recovery keyframe from the sender.
    pub fn take_rx_needs_keyframe(&self, peer_id: EndpointId) -> bool {
        let guard = self.fast_paths.read().expect("fast_paths lock poisoned");
        guard
            .get(&peer_id)
            .is_some_and(|fp| fp.stats.take_rx_needs_keyframe())
    }

    pub async fn shutdown(&self) {
        let _ = self.cmd_tx.send(SessionCommand::Shutdown);
        self.endpoint.close().await;
    }
}

#[cfg(all(feature = "crypto-ring", feature = "crypto-openssl"))]
compile_error!(
    "features `crypto-ring` and `crypto-openssl` are mutually exclusive; \
     pass `--no-default-features --features crypto-openssl`"
);

#[cfg(not(any(feature = "crypto-ring", feature = "crypto-openssl")))]
compile_error!("enable one of `crypto-ring` (default) or `crypto-openssl`");

/// Build an `iroh` endpoint configured with the active crypto provider feature.
///
/// When `use_n0_preset` is true, mirrors `iroh::endpoint::presets::N0` (public N0 relays +
/// DNS/Pkarr lookup); when false, uses minimal local-only settings without public relays.
pub fn endpoint_builder(use_n0_preset: bool) -> iroh::endpoint::Builder {
    #[cfg(feature = "crypto-ring")]
    {
        if use_n0_preset {
            Endpoint::builder(presets::N0)
        } else {
            Endpoint::builder(presets::Minimal)
        }
    }

    #[cfg(feature = "crypto-openssl")]
    {
        let provider = crate::openssl_crypto::openssl_crypto_provider();
        // Install globally as defense-in-depth if any caller uses reqwest without preconfigured TLS.
        let _ = rustls::crypto::CryptoProvider::install_default((*provider).clone());

        let mut builder = Endpoint::builder(presets::Empty).crypto_provider(provider);
        if use_n0_preset {
            use iroh::address_lookup::{DnsAddressLookup, PkarrPublisher, PkarrResolver};
            builder = builder
                .address_lookup(PkarrPublisher::n0_dns())
                .address_lookup(PkarrResolver::n0_dns())
                .relay_mode(iroh::endpoint::default_relay_mode());
            #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
            {
                builder = builder.address_lookup(DnsAddressLookup::n0_dns());
            }
        }
        builder
    }
}

/// Running multi-peer `iroh` 1.x P2P node managing endpoint binding, LAN mDNS discovery,
/// concurrent per-peer dialers, QUIC-level blocking, unknown-peer handshake peeking, and
/// dual-stream + datagram sessions.
pub struct P2pNode;

impl P2pNode {
    pub async fn spawn(
        config: P2pConfig,
    ) -> Result<(P2pHandle, mpsc::UnboundedReceiver<NetEvent>)> {
        let mut builder = endpoint_builder(config.use_n0_preset);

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
        let fast_paths = Arc::new(RwLock::new(HashMap::new()));
        let video_sink: VideoSinkSlot = Arc::new(RwLock::new(None));

        let handle = P2pHandle {
            endpoint: endpoint.clone(),
            cmd_tx,
            fast_paths: Arc::clone(&fast_paths),
            video_sink: Arc::clone(&video_sink),
        };

        tokio::spawn(run_node_supervisor(
            endpoint,
            mdns,
            config.peers,
            config.blocked_peers,
            config.display_name,
            config.local_caps,
            config.video_config,
            config.invite_verifier,
            cmd_rx,
            event_tx,
            fast_paths,
            video_sink,
        ));

        Ok((handle, event_rx))
    }
}

struct PeerPolicy {
    allowed: HashSet<EndpointId>,
    blocked: HashSet<EndpointId>,
    display_name: Option<String>,
}

struct PreHandshake {
    ctrl_send: SendStream,
    ctrl_recv: RecvStream,
    remote_hello: PeerHello,
}

enum IncomingConn {
    Outbound {
        peer_id: EndpointId,
        conn: Connection,
    },
    InboundAllowed {
        peer_id: EndpointId,
        conn: Connection,
        pre: Option<PreHandshake>,
    },
    InboundInviteRedeemed {
        peer_id: EndpointId,
        conn: Connection,
        pre: PreHandshake,
        label: Option<String>,
    },
}

struct ActiveSession {
    session_id: u64,
    conn: Connection,
    is_initiator: bool,
    ready: bool,
    started_at: Instant,
    ctrl_tx: mpsc::Sender<ControlMessage>,
    task: tokio::task::JoinHandle<()>,
}

struct PeerEntry {
    invite_token: Option<String>,
    connected_tx: watch::Sender<bool>,
    dial_wake: Arc<Notify>,
    dial_hint: Arc<Mutex<Option<EndpointAddr>>>,
    dial_task: tokio::task::JoinHandle<()>,
    stats: Arc<TransportStatsInner>,
    active: Option<ActiveSession>,
}

struct SessionEnded {
    peer_id: EndpointId,
    session_id: u64,
}

#[allow(clippy::too_many_arguments)]
async fn run_node_supervisor(
    endpoint: Endpoint,
    mdns: Option<MdnsAddressLookup>,
    initial_peers: Vec<PeerDialSpec>,
    initial_blocked: HashSet<EndpointId>,
    initial_display_name: Option<String>,
    local_caps: Capabilities,
    video_config: VideoConfig,
    invite_verifier: Option<Arc<dyn InviteVerifier>>,
    mut cmd_rx: mpsc::UnboundedReceiver<SessionCommand>,
    event_tx: mpsc::UnboundedSender<NetEvent>,
    fast_paths: Arc<RwLock<HashMap<EndpointId, PeerFastPath>>>,
    video_sink: VideoSinkSlot,
) {
    let local_id = endpoint.id();
    let policy = Arc::new(RwLock::new(PeerPolicy {
        allowed: HashSet::new(),
        blocked: initial_blocked,
        display_name: initial_display_name,
    }));

    let (conn_in_tx, mut conn_in_rx) = mpsc::unbounded_channel::<IncomingConn>();
    let (session_done_tx, mut session_done_rx) = mpsc::unbounded_channel::<SessionEnded>();
    let (ready_tx, mut ready_rx) = mpsc::unbounded_channel::<(EndpointId, u64)>();
    let (mdns_tx, mut mdns_rx) = mpsc::unbounded_channel::<EndpointId>();

    // 1. Accept loop: QUIC-level blocklist drop, fast-path allowed peers, bounded peek for unknowns.
    let accept_task = {
        let endpoint = endpoint.clone();
        let policy = Arc::clone(&policy);
        let conn_tx = conn_in_tx.clone();
        let event_tx = event_tx.clone();
        let verifier = invite_verifier.clone();
        let peek_limiter: Arc<Mutex<HashMap<EndpointId, Instant>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let active_peeks: Arc<Mutex<HashSet<EndpointId>>> = Arc::new(Mutex::new(HashSet::new()));
        let incoming_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_INCOMING_CONNS));
        let unauth_peek_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_UNAUTH_PEEKS));

        tokio::spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                let Ok(incoming_permit) = Arc::clone(&incoming_sem).try_acquire_owned() else {
                    debug!("incoming connection accept queue saturated; dropping connection");
                    continue;
                };
                let policy = Arc::clone(&policy);
                let conn_tx = conn_tx.clone();
                let event_tx = event_tx.clone();
                let verifier = verifier.clone();
                let peek_limiter = Arc::clone(&peek_limiter);
                let active_peeks = Arc::clone(&active_peeks);
                let unauth_peek_sem = Arc::clone(&unauth_peek_sem);

                tokio::spawn(async move {
                    let _incoming_permit = incoming_permit;
                    let conn = match incoming.await {
                        Ok(c) => c,
                        Err(e) => {
                            debug!("incoming connection handshake failed: {e}");
                            return;
                        }
                    };

                    let remote = conn.remote_id();
                    let (is_blocked, is_allowed) = {
                        let guard = policy.read().expect("policy lock poisoned");
                        (
                            guard.blocked.contains(&remote),
                            guard.allowed.contains(&remote),
                        )
                    };

                    if is_blocked {
                        warn!("dropping QUIC connection from blocked peer {remote}");
                        conn.close(VarInt::from_u32(1), b"blocked");
                        let _ = event_tx.send(NetEvent::BlockedAttempt(remote));
                        return;
                    }

                    if is_allowed {
                        let _ = conn_tx.send(IncomingConn::InboundAllowed {
                            peer_id: remote,
                            conn,
                            pre: None,
                        });
                        return;
                    }

                    let Ok(_peek_permit) = unauth_peek_sem.try_acquire_owned() else {
                        debug!("global unknown-peer peek cap reached; dropping {remote}");
                        conn.close(VarInt::from_u32(5), b"busy");
                        return;
                    };

                    // Rate-limit bounded peeks per unknown peer with bounded map eviction.
                    {
                        let mut active = active_peeks.lock().await;
                        if active.contains(&remote) {
                            conn.close(VarInt::from_u32(4), b"pending-approval");
                            return;
                        }
                        let mut limiter = peek_limiter.lock().await;
                        let now = Instant::now();
                        if limiter.len() >= MAX_PEEK_LIMITER_ENTRIES {
                            limiter.retain(|_, t| now.duration_since(*t) < Duration::from_secs(60));
                            if limiter.len() >= MAX_PEEK_LIMITER_ENTRIES
                                && let Some(oldest) =
                                    limiter.iter().min_by_key(|(_, t)| *t).map(|(k, _)| *k)
                            {
                                limiter.remove(&oldest);
                            }
                        }
                        if let Some(prev) = limiter.get(&remote)
                            && now.duration_since(*prev) < UNAUTH_PEEK_COOLDOWN
                        {
                            conn.close(VarInt::from_u32(4), b"pending-approval");
                            return;
                        }
                        limiter.insert(remote, now);
                        active.insert(remote);
                    }

                    let peek_res = tokio::time::timeout(
                        UNAUTH_PEEK_TIMEOUT,
                        peek_unknown_peer_hello(&conn),
                    )
                    .await;

                    active_peeks.lock().await.remove(&remote);

                    match peek_res {
                        Ok(Ok((ctrl_send, ctrl_recv, remote_hello))) => {
                            // Re-check policy in case the peer was allowed or blocked while peeking.
                            let (now_blocked, now_allowed) = {
                                let guard = policy.read().expect("policy lock poisoned");
                                (
                                    guard.blocked.contains(&remote),
                                    guard.allowed.contains(&remote),
                                )
                            };
                            if now_blocked {
                                conn.close(VarInt::from_u32(1), b"blocked");
                                let _ = event_tx.send(NetEvent::BlockedAttempt(remote));
                                return;
                            }
                            if now_allowed {
                                let _ = conn_tx.send(IncomingConn::InboundAllowed {
                                    peer_id: remote,
                                    conn,
                                    pre: Some(PreHandshake {
                                        ctrl_send,
                                        ctrl_recv,
                                        remote_hello,
                                    }),
                                });
                                return;
                            }

                            if let (Some(token), Some(ver)) =
                                (remote_hello.invite_token.as_deref(), verifier.as_ref())
                            {
                                let ver = Arc::clone(ver);
                                let token = token.to_string();
                                let redeemed = tokio::task::spawn_blocking(move || {
                                    ver.verify_and_consume(&token)
                                })
                                .await
                                .ok()
                                .flatten();
                                if let Some(redeemed) = redeemed {
                                    let blocked_concurrently = {
                                        let mut guard =
                                            policy.write().expect("policy lock poisoned");
                                        if guard.blocked.contains(&remote) {
                                            true
                                        } else {
                                            guard.allowed.insert(remote);
                                            false
                                        }
                                    };
                                    if blocked_concurrently {
                                        conn.close(VarInt::from_u32(1), b"blocked");
                                        let _ = event_tx.send(NetEvent::BlockedAttempt(remote));
                                        return;
                                    }
                                    let _ = conn_tx.send(IncomingConn::InboundInviteRedeemed {
                                        peer_id: remote,
                                        conn,
                                        pre: PreHandshake {
                                            ctrl_send,
                                            ctrl_recv,
                                            remote_hello,
                                        },
                                        label: redeemed.label,
                                    });
                                    return;
                                }
                            }

                            conn.close(VarInt::from_u32(4), b"pending-approval");
                            let _ = event_tx.send(NetEvent::ContactRequest {
                                peer_id: remote,
                                display_name: remote_hello.display_name,
                            });
                        }
                        Ok(Err(e)) => {
                            debug!("unknown peer {remote} failed bounded hello peek: {e}");
                            conn.close(VarInt::from_u32(1), b"unauthorized");
                        }
                        Err(_) => {
                            debug!("unknown peer {remote} timed out during bounded hello peek");
                            conn.close(VarInt::from_u32(1), b"unauthorized");
                        }
                    }
                });
            }
        })
    };

    // 2. mDNS discovery listener: forwards discovered peers to supervisor to wake matching dialers.
    let mdns_task = mdns.map(|mdns| {
        let mdns_tx = mdns_tx.clone();
        tokio::spawn(async move {
            let mut events = mdns.subscribe().await;
            while let Some(event) = events.next().await {
                if let DiscoveryEvent::Discovered { endpoint_info, .. } = event {
                    let _ = mdns_tx.send(endpoint_info.endpoint_id);
                }
            }
        })
    });

    let mut peers: HashMap<EndpointId, PeerEntry> = HashMap::new();
    let mut pending_hints: HashMap<EndpointId, EndpointAddr> = HashMap::new();
    let mut next_session_id: u64 = 1;

    let spawn_peer_entry = |peer_id: EndpointId,
                            invite_token: Option<String>,
                            initial_hint: Option<EndpointAddr>,
                            endpoint: &Endpoint,
                            conn_in_tx: &mpsc::UnboundedSender<IncomingConn>,
                            fast_paths: &Arc<RwLock<HashMap<EndpointId, PeerFastPath>>>|
     -> PeerEntry {
        let (connected_tx, connected_rx) = watch::channel(false);
        let dial_wake = Arc::new(Notify::new());
        let dial_hint = Arc::new(Mutex::new(initial_hint));
        let stats = Arc::new(TransportStatsInner::new());

        {
            let mut guard = fast_paths.write().expect("fast_paths lock poisoned");
            guard.insert(peer_id, PeerFastPath::new(Arc::clone(&stats)));
        }

        let dial_task = spawn_peer_dialer(
            endpoint.clone(),
            peer_id,
            connected_rx,
            Arc::clone(&dial_wake),
            Arc::clone(&dial_hint),
            conn_in_tx.clone(),
        );

        PeerEntry {
            invite_token,
            connected_tx,
            dial_wake,
            dial_hint,
            dial_task,
            stats,
            active: None,
        }
    };

    // Seed initial peers.
    for spec in initial_peers {
        if spec.peer_id == local_id {
            continue;
        }
        {
            let mut guard = policy.write().expect("policy lock poisoned");
            if guard.blocked.contains(&spec.peer_id) {
                continue;
            }
            guard.allowed.insert(spec.peer_id);
        }
        if peers.contains_key(&spec.peer_id) {
            continue;
        }
        let entry = spawn_peer_entry(
            spec.peer_id,
            spec.invite_token,
            None,
            &endpoint,
            &conn_in_tx,
            &fast_paths,
        );
        peers.insert(spec.peer_id, entry);
        let _ = event_tx.send(NetEvent::ConnStateChanged {
            peer_id: spec.peer_id,
            state: ConnState::Offline,
        });
    }

    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(SessionCommand::Control { peer_id, msg }) => {
                        if let Some(entry) = peers.get(&peer_id)
                            && let Some(sess) = entry.active.as_ref()
                            && let Err(e) = sess.ctrl_tx.try_send(msg)
                        {
                            warn!("dropping outgoing control message for {peer_id}: {e}");
                        }
                    }
                    Some(SessionCommand::AddPeer { peer_id, invite_token }) => {
                        if peer_id == local_id {
                            continue;
                        }
                        {
                            let mut guard = policy.write().expect("policy lock poisoned");
                            guard.blocked.remove(&peer_id);
                            guard.allowed.insert(peer_id);
                        }
                        if let Some(entry) = peers.get_mut(&peer_id) {
                            if invite_token.is_some() {
                                entry.invite_token = invite_token;
                            }
                            entry.dial_wake.notify_one();
                        } else {
                            let hint = pending_hints.remove(&peer_id);
                            let entry = spawn_peer_entry(
                                peer_id,
                                invite_token,
                                hint,
                                &endpoint,
                                &conn_in_tx,
                                &fast_paths,
                            );
                            peers.insert(peer_id, entry);
                            let _ = event_tx.send(NetEvent::ConnStateChanged {
                                peer_id,
                                state: ConnState::Offline,
                            });
                        }
                    }
                    Some(SessionCommand::RemovePeer(peer_id)) => {
                        {
                            let mut guard = policy.write().expect("policy lock poisoned");
                            guard.allowed.remove(&peer_id);
                        }
                        if let Some(mut entry) = peers.remove(&peer_id) {
                            entry.dial_task.abort();
                            if let Some(sess) = entry.active.take() {
                                sess.task.abort();
                                sess.conn.close(VarInt::from_u32(3), b"peer-removed");
                            }
                            fast_paths.write().expect("fast_paths lock poisoned").remove(&peer_id);
                            let _ = event_tx.send(NetEvent::ConnStateChanged {
                                peer_id,
                                state: ConnState::Offline,
                            });
                        }
                    }
                    Some(SessionCommand::BlockPeer(peer_id)) => {
                        if peer_id == local_id {
                            continue;
                        }
                        {
                            let mut guard = policy.write().expect("policy lock poisoned");
                            guard.allowed.remove(&peer_id);
                            guard.blocked.insert(peer_id);
                        }
                        if let Some(mut entry) = peers.remove(&peer_id) {
                            entry.dial_task.abort();
                            if let Some(sess) = entry.active.take() {
                                sess.task.abort();
                                sess.conn.close(VarInt::from_u32(1), b"blocked");
                            }
                            fast_paths.write().expect("fast_paths lock poisoned").remove(&peer_id);
                            let _ = event_tx.send(NetEvent::ConnStateChanged {
                                peer_id,
                                state: ConnState::Offline,
                            });
                        }
                    }
                    Some(SessionCommand::UnblockPeer(peer_id)) => {
                        policy
                            .write()
                            .expect("policy lock poisoned")
                            .blocked
                            .remove(&peer_id);
                    }
                    Some(SessionCommand::SetDisplayName(name)) => {
                        policy.write().expect("policy lock poisoned").display_name = name;
                    }
                    Some(SessionCommand::DialHint(addr)) => {
                        let peer_id = addr.id;
                        if let Some(entry) = peers.get(&peer_id) {
                            *entry.dial_hint.lock().await = Some(addr);
                            entry.dial_wake.notify_one();
                        } else {
                            pending_hints.insert(peer_id, addr);
                        }
                    }
                    Some(SessionCommand::Shutdown) | None => {
                        for (_, mut entry) in peers.drain() {
                            entry.dial_task.abort();
                            if let Some(sess) = entry.active.take() {
                                sess.task.abort();
                                sess.conn.close(VarInt::from_u32(0), b"shutdown");
                            }
                        }
                        break;
                    }
                }
            }

            Some(discovered_id) = mdns_rx.recv() => {
                if let Some(entry) = peers.get(&discovered_id) {
                    debug!("mDNS discovered configured peer {discovered_id}");
                    entry.dial_wake.notify_one();
                }
            }

            Some((ready_peer, ready_session_id)) = ready_rx.recv() => {
                if let Some(entry) = peers.get_mut(&ready_peer) {
                    entry.invite_token = None;
                    if let Some(sess) = entry.active.as_mut()
                        && sess.session_id == ready_session_id
                    {
                        sess.ready = true;
                    }
                }
            }

            Some(incoming) = conn_in_rx.recv() => {
                let (peer_id, conn, is_initiator, pre) = match incoming {
                    IncomingConn::Outbound { peer_id, conn } => (peer_id, conn, true, None),
                    IncomingConn::InboundAllowed { peer_id, conn, pre } => (peer_id, conn, false, pre),
                    IncomingConn::InboundInviteRedeemed {
                        peer_id,
                        conn,
                        pre,
                        label,
                    } => {
                        let advertised = pre.remote_hello.display_name.clone();
                        peers.entry(peer_id).or_insert_with(|| {
                            let hint = pending_hints.remove(&peer_id);
                            spawn_peer_entry(
                                peer_id,
                                None,
                                hint,
                                &endpoint,
                                &conn_in_tx,
                                &fast_paths,
                            )
                        });
                        let _ = event_tx.send(NetEvent::InviteRedeemed {
                            peer_id,
                            label,
                            display_name: advertised,
                        });
                        (peer_id, conn, false, Some(pre))
                    }
                };

                let is_allowed = policy
                    .read()
                    .expect("policy lock poisoned")
                    .allowed
                    .contains(&peer_id);
                if !is_allowed {
                    conn.close(VarInt::from_u32(1), b"unauthorized");
                    continue;
                }

                let Some(entry) = peers.get_mut(&peer_id) else {
                    conn.close(VarInt::from_u32(1), b"unauthorized");
                    continue;
                };

                // Per-peer deterministic tie-breaking on simultaneous dial collisions.
                // Never preempt an already-established (`ready`) session with a late duplicate
                // from the opposite direction (which would drop queued control/video traffic).
                if let Some(existing) = entry.active.as_ref()
                    && existing.is_initiator != is_initiator
                {
                    if existing.ready {
                        debug!(
                            "keeping established session {} with {peer_id}; closing late duplicate",
                            existing.session_id
                        );
                        conn.close(VarInt::from_u32(2), b"duplicate");
                        continue;
                    }
                    let prefer_initiator = local_id.as_bytes() < peer_id.as_bytes();
                    if is_initiator != prefer_initiator {
                        debug!("closing duplicate simultaneous connection with {peer_id} (tie-break)");
                        conn.close(VarInt::from_u32(2), b"duplicate");
                        continue;
                    }
                }

                if let Some(old) = entry.active.take() {
                    old.task.abort();
                    old.conn.close(VarInt::from_u32(2), b"superseded");
                }
                entry.stats.reset();

                let session_id = next_session_id;
                next_session_id += 1;

                let (ctrl_tx, ctrl_rx) = mpsc::channel(CONTROL_TX_QUEUE_CAP);
                let (vid_tx, vid_rx) = mpsc::channel(VIDEO_TX_QUEUE_CAP);
                {
                    let mut guard = fast_paths.write().expect("fast_paths lock poisoned");
                    if let Some(fp) = guard.get_mut(&peer_id) {
                        fp.tx_awaiting_keyframe.store(false, Ordering::Relaxed);
                        fp.video_tx = Some(vid_tx);
                    }
                }
                let _ = entry.connected_tx.send(true);

                let local_display_name = policy
                    .read()
                    .expect("policy lock poisoned")
                    .display_name
                    .clone();
                let outbound_invite_token = if is_initiator {
                    entry.invite_token.clone()
                } else {
                    None
                };

                let conn_clone = conn.clone();
                let caps_clone = local_caps.clone();
                let vcfg_clone = video_config.clone();
                let ev_clone = event_tx.clone();
                let video_sink_clone = Arc::clone(&video_sink);
                let stats_clone = Arc::clone(&entry.stats);
                let done_tx = session_done_tx.clone();
                let ready_tx = ready_tx.clone();

                let task = tokio::spawn(async move {
                    if let Err(e) = run_session(
                        peer_id,
                        session_id,
                        conn_clone,
                        is_initiator,
                        pre,
                        PeerHello {
                            caps: caps_clone,
                            display_name: local_display_name,
                            invite_token: outbound_invite_token,
                        },
                        vcfg_clone,
                        ctrl_rx,
                        vid_rx,
                        ev_clone,
                        video_sink_clone,
                        stats_clone,
                        ready_tx,
                    )
                    .await
                    {
                        debug!("session {session_id} with {peer_id} ended: {e:#}");
                    }
                    let _ = done_tx.send(SessionEnded {
                        peer_id,
                        session_id,
                    });
                });

                entry.active = Some(ActiveSession {
                    session_id,
                    conn,
                    is_initiator,
                    ready: false,
                    started_at: Instant::now(),
                    ctrl_tx,
                    task,
                });
            }

            Some(ended) = session_done_rx.recv() => {
                if let Some(entry) = peers.get_mut(&ended.peer_id)
                    && entry.active.as_ref().is_some_and(|s| s.session_id == ended.session_id)
                {
                    let lived = entry
                        .active
                        .as_ref()
                        .map(|s| s.started_at.elapsed())
                        .unwrap_or_default();
                    entry.active = None;
                    {
                        let mut guard = fast_paths.write().expect("fast_paths lock poisoned");
                        if let Some(fp) = guard.get_mut(&ended.peer_id) {
                            fp.video_tx = None;
                        }
                    }
                    entry.stats.set_max_datagram_size(None);
                    let _ = entry.connected_tx.send(false);
                    let _ = event_tx.send(NetEvent::ConnStateChanged {
                        peer_id: ended.peer_id,
                        state: ConnState::Offline,
                    });
                    if lived >= Duration::from_secs(2) {
                        entry.dial_wake.notify_one();
                    }
                }
            }
        }
    }

    accept_task.abort();
    if let Some(t) = mdns_task {
        t.abort();
    }
    fast_paths.write().expect("fast_paths lock poisoned").clear();
}

fn spawn_peer_dialer(
    endpoint: Endpoint,
    peer_id: EndpointId,
    mut connected_rx: watch::Receiver<bool>,
    wake: Arc<Notify>,
    hint: Arc<Mutex<Option<EndpointAddr>>>,
    conn_tx: mpsc::UnboundedSender<IncomingConn>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut backoff = Duration::from_millis(500);
        let mut last_attempt = Instant::now() - Duration::from_secs(60);

        loop {
            // Wait while connected.
            while *connected_rx.borrow() {
                let connected_at = Instant::now();
                if connected_rx.changed().await.is_err() {
                    return;
                }
                if connected_at.elapsed() >= Duration::from_secs(2) {
                    backoff = Duration::from_millis(500);
                }
            }

            // Enforce backoff if the previous dial/session ended in < 2s (e.g. pending approval).
            if last_attempt.elapsed() < Duration::from_secs(2) {
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    res = connected_rx.changed() => {
                        if res.is_err() {
                            return;
                        }
                    }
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
                res = connected_rx.changed() => {
                    if res.is_err() {
                        return;
                    }
                    None
                }
            };

            match dial_res {
                Some(Ok(Ok(conn))) => {
                    info!("connected outbound to peer {}", conn.remote_id());
                    let _ = conn_tx.send(IncomingConn::Outbound { peer_id, conn });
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
                        _ = connected_rx.changed() => {}
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(10));
                }
                Some(Err(_elapsed)) => {
                    debug!("dial to {peer_id} timed out");
                    tokio::select! {
                        _ = tokio::time::sleep(backoff) => {}
                        _ = wake.notified() => {}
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
}

async fn peek_unknown_peer_hello(conn: &Connection) -> Result<(SendStream, RecvStream, PeerHello)> {
    let (ctrl_send, mut ctrl_recv) = conn
        .accept_bi()
        .await
        .context("failed to accept control bi-stream from unknown peer")?;
    let mut tag = [0u8; 1];
    ctrl_recv
        .read_exact(&mut tag)
        .await
        .context("failed reading stream tag from unknown peer")?;
    if tag[0] != STREAM_CONTROL {
        bail!(
            "expected STREAM_CONTROL (0x{:02x}) first from unknown peer, got 0x{:02x}",
            STREAM_CONTROL,
            tag[0]
        );
    }
    let first = read_control_msg_bounded(&mut ctrl_recv, MAX_UNAUTH_HELLO_LEN).await?;
    let remote_hello = match first {
        Some(ControlMessage::Hello(hello)) => hello,
        other => bail!("expected PeerHello first from unknown peer, got {other:?}"),
    };
    Ok((ctrl_send, ctrl_recv, remote_hello))
}

enum SessionTaskOutcome {
    /// Task ended cleanly without implying the QUIC session/control channel should close
    /// (e.g. peer finished `STREAM_VIDEO`).
    Continue,
    /// Task ended and the session should tear down (e.g. `STREAM_CONTROL` closed).
    Terminate,
}

fn deliver_incoming_video(
    peer_id: EndpointId,
    frame: VideoFrame,
    video_sink: &VideoSinkSlot,
    event_tx: &mpsc::UnboundedSender<NetEvent>,
    stats: &TransportStatsInner,
) {
    let sink = video_sink
        .read()
        .expect("video_sink lock poisoned")
        .clone();
    if let Some(tx) = sink {
        if let Err(mpsc::error::TrySendError::Full(_)) = tx.try_send((peer_id, frame)) {
            stats.record_rx_ipc_drop();
        }
    } else {
        let _ = event_tx.send(NetEvent::IncomingVideoFrame { peer_id, frame });
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_session(
    peer_id: EndpointId,
    session_id: u64,
    conn: Connection,
    is_initiator: bool,
    pre: Option<PreHandshake>,
    local_hello: PeerHello,
    video_config: VideoConfig,
    mut ctrl_out_rx: mpsc::Receiver<ControlMessage>,
    mut vid_out_rx: mpsc::Receiver<VideoFrame>,
    event_tx: mpsc::UnboundedSender<NetEvent>,
    video_sink: VideoSinkSlot,
    stats: Arc<TransportStatsInner>,
    ready_tx: mpsc::UnboundedSender<(EndpointId, u64)>,
) -> Result<()> {
    stats.set_max_datagram_size(conn.max_datagram_size());

    // 1. Auth-before-video handshake on STREAM_CONTROL, then open/accept STREAM_VIDEO (bounded).
    let (mut ctrl_send, mut ctrl_recv, mut vid_send, mut vid_recv, remote_hello) =
        tokio::time::timeout(SESSION_HANDSHAKE_TIMEOUT, async {
            if is_initiator {
                let (mut cs, mut cr) = conn
                    .open_bi()
                    .await
                    .context("failed to open control bi-stream")?;
                cs.write_all(&[STREAM_CONTROL]).await?;
                write_control_msg(&mut cs, &ControlMessage::Hello(local_hello.clone())).await?;

                let remote_hello = match read_control_msg(&mut cr).await? {
                    Some(ControlMessage::Hello(hello)) => hello,
                    other => bail!("expected PeerHello response, got {other:?}"),
                };

                let (mut vs, vr) = conn
                    .open_bi()
                    .await
                    .context("failed to open video bi-stream")?;
                vs.write_all(&[STREAM_VIDEO]).await?;
                vs.flush().await?;

                Ok((cs, cr, vs, vr, remote_hello))
            } else {
                let (mut cs, cr, remote_hello) = match pre {
                    Some(PreHandshake {
                        ctrl_send,
                        ctrl_recv,
                        remote_hello,
                    }) => (ctrl_send, ctrl_recv, remote_hello),
                    None => {
                        let (cs, mut cr) = conn
                            .accept_bi()
                            .await
                            .context("failed to accept control bi-stream")?;
                        let mut tag = [0u8; 1];
                        cr.read_exact(&mut tag)
                            .await
                            .context("failed reading control stream tag")?;
                        if tag[0] != STREAM_CONTROL {
                            bail!(
                                "expected STREAM_CONTROL (0x{:02x}) first, got 0x{:02x}",
                                STREAM_CONTROL,
                                tag[0]
                            );
                        }
                        let remote_hello = match read_control_msg(&mut cr).await? {
                            Some(ControlMessage::Hello(hello)) => hello,
                            other => bail!("expected PeerHello first, got {other:?}"),
                        };
                        (cs, cr, remote_hello)
                    }
                };

                write_control_msg(&mut cs, &ControlMessage::Hello(local_hello.clone())).await?;

                let (vs, mut vr) = conn
                    .accept_bi()
                    .await
                    .context("failed to accept video bi-stream")?;
                let mut tag = [0u8; 1];
                vr.read_exact(&mut tag)
                    .await
                    .context("failed reading video stream tag")?;
                if tag[0] != STREAM_VIDEO {
                    bail!(
                        "expected STREAM_VIDEO (0x{:02x}), got 0x{:02x}",
                        STREAM_VIDEO,
                        tag[0]
                    );
                }

                Ok((cs, cr, vs, vr, remote_hello))
            }
        })
        .await
        .context("session handshake timed out")??;

    let negotiated = negotiate(&local_hello.caps, &remote_hello.caps, &video_config);
    let _ = ready_tx.send((peer_id, session_id));

    // Emit initial connection state (DirectP2p vs Relay) and SessionReady.
    let initial_state = classify_conn_state(&conn);
    let _ = event_tx.send(NetEvent::ConnStateChanged {
        peer_id,
        state: initial_state,
    });
    let _ = event_tx.send(NetEvent::SessionReady {
        peer_id,
        codecs: negotiated,
        remote_caps: remote_hello.caps.clone(),
        display_name: remote_hello.display_name,
    });

    // 2–8. Run all session I/O tasks in a JoinSet so every task is aborted cleanly on exit.
    let mut tasks: tokio::task::JoinSet<Result<SessionTaskOutcome>> = tokio::task::JoinSet::new();

    // 2. Live path monitor task (Relay <-> Connected P2P transitions).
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
                    let _ = event_tx.send(NetEvent::ConnStateChanged {
                        peer_id,
                        state: next_state,
                    });
                }
            }
            Ok(SessionTaskOutcome::Continue)
        });
    }

    // 3. Control writer task (high-priority chat, acks, share signaling).
    tasks.spawn(async move {
        while let Some(msg) = ctrl_out_rx.recv().await {
            write_control_msg(&mut ctrl_send, &msg).await?;
        }
        let _ = ctrl_send.finish();
        Ok(SessionTaskOutcome::Terminate)
    });

    // 4. Control reader task.
    {
        let event_tx = event_tx.clone();
        tasks.spawn(async move {
            while let Some(msg) = read_control_msg(&mut ctrl_recv).await? {
                match msg {
                    ControlMessage::Hello(_) => {}
                    ControlMessage::ChatMsg { id, ts, body } => {
                        let _ = event_tx.send(NetEvent::IncomingChat {
                            peer_id,
                            id,
                            ts,
                            body,
                        });
                    }
                    ControlMessage::Ack { id, ts } => {
                        let _ = event_tx.send(NetEvent::AckReceived { peer_id, id, ts });
                    }
                    ControlMessage::OfferShare { codec, fps } => {
                        let _ = event_tx.send(NetEvent::PeerOfferedShare {
                            peer_id,
                            codec,
                            fps,
                        });
                    }
                    ControlMessage::AcceptShare => {
                        let _ = event_tx.send(NetEvent::PeerAcceptedShare { peer_id });
                    }
                    ControlMessage::DeclineShare => {
                        let _ = event_tx.send(NetEvent::PeerDeclinedShare { peer_id });
                    }
                    ControlMessage::StartShare {
                        codec,
                        fps,
                        width,
                        height,
                    } => {
                        let _ = event_tx.send(NetEvent::PeerStartedShare {
                            peer_id,
                            codec,
                            fps,
                            width,
                            height,
                        });
                    }
                    ControlMessage::StopShare => {
                        let _ = event_tx.send(NetEvent::PeerStoppedShare { peer_id });
                    }
                    ControlMessage::RequestKeyframe => {
                        let _ = event_tx.send(NetEvent::KeyframeRequested { peer_id });
                    }
                    ControlMessage::ShareTuning { quality, fps } => {
                        let _ = event_tx.send(NetEvent::PeerRequestedTuning {
                            peer_id,
                            quality,
                            fps,
                        });
                    }
                    ControlMessage::RxCodecFailed { codec } => {
                        let _ = event_tx.send(NetEvent::PeerRxCodecFailed { peer_id, codec });
                    }
                }
            }
            Ok(SessionTaskOutcome::Terminate)
        });
    }

    // 5. Video writer task on dedicated STREAM_VIDEO.
    {
        let stats = Arc::clone(&stats);
        tasks.spawn(async move {
            while let Some(frame) = vid_out_rx.recv().await {
                let encoded_len = frame.encoded_len() as u64;
                let is_kf = frame.is_keyframe();
                let started = Instant::now();
                write_video_frame(&mut vid_send, &frame).await?;
                let write_ms = started.elapsed().as_millis() as u64;
                stats.record_tx_sent(encoded_len, is_kf, write_ms);
            }
            let _ = vid_send.finish();
            Ok(SessionTaskOutcome::Continue)
        });
    }

    // 6. Video stream reader task.
    {
        let event_tx = event_tx.clone();
        let video_sink = Arc::clone(&video_sink);
        let stats = Arc::clone(&stats);
        tasks.spawn(async move {
            while let Some(frame) = read_video_frame(&mut vid_recv).await? {
                let len = frame.encoded_len() as u64;
                stats.record_rx_frame(frame.seq, frame.pts_ns, frame.is_keyframe(), len, false);
                deliver_incoming_video(peer_id, frame, &video_sink, &event_tx, &stats);
            }
            Ok(SessionTaskOutcome::Continue)
        });
    }

    // 7. Video datagram reader task.
    {
        let conn = conn.clone();
        let event_tx = event_tx.clone();
        let video_sink = Arc::clone(&video_sink);
        let stats = Arc::clone(&stats);
        tasks.spawn(async move {
            loop {
                let raw = conn.read_datagram().await?;
                let len = raw.len() as u64;
                match VideoFrame::decode_bytes(raw) {
                    Ok(frame) => {
                        stats.record_rx_frame(
                            frame.seq,
                            frame.pts_ns,
                            frame.is_keyframe(),
                            len,
                            true,
                        );
                        deliver_incoming_video(peer_id, frame, &video_sink, &event_tx, &stats);
                    }
                    Err(e) => {
                        debug!("ignoring invalid video datagram from {peer_id}: {e}");
                    }
                }
            }
        });
    }

    // 8. 1-second video transport + QUIC telemetry reporter (logs only when video is active).
    {
        let conn = conn.clone();
        let stats = Arc::clone(&stats);
        tasks.spawn(async move {
            let mut baseline = TelemetryBaseline::from_now(&stats, sample_quic_path(&conn));
            let mut ticker = tokio::time::interval(Duration::from_secs(1));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // Skip immediate first tick at t=0.
            ticker.tick().await;
            let short_peer = peer_id.fmt_short();

            loop {
                ticker.tick().await;
                let quic = sample_quic_path(&conn);
                let (recent, d_tx_frames, d_rx_frames) = stats.roll_window(&mut baseline, quic);

                let path_str = match recent.quic_is_p2p {
                    Some(true) => "p2p",
                    Some(false) => "relay",
                    None => "unknown",
                };
                let rtt_str = recent
                    .quic_rtt_ms
                    .map(|ms| format!("{ms:.1}ms"))
                    .unwrap_or_else(|| "n/a".to_string());
                let cwnd_str = recent
                    .quic_cwnd_bytes
                    .map(|b| format!("{}KB", b / 1024))
                    .unwrap_or_else(|| "n/a".to_string());

                if d_tx_frames > 0 || recent.tx_dropped > 0 {
                    info!(
                        "video TX 1s [peer={short_peer}]: fps={:.1} drop={} qmax={}/{} kf={} kbps={:.0} max_kb={:.1} write_max={}ms | quic path={path_str} rtt={rtt_str} cwnd={cwnd_str} loss={}/{} cong={}",
                        recent.tx_fps,
                        recent.tx_dropped,
                        recent.tx_max_queue_depth,
                        VIDEO_TX_QUEUE_CAP,
                        recent.tx_keyframes,
                        recent.tx_kbps,
                        recent.tx_max_frame_bytes as f64 / 1024.0,
                        recent.tx_max_write_ms,
                        recent.quic_lost_packets,
                        recent.quic_sent_packets,
                        recent.quic_congestion_events,
                    );
                }

                if d_rx_frames > 0 || recent.rx_ipc_dropped > 0 {
                    info!(
                        "video RX 1s [peer={short_peer}]: fps={:.1} seq_gap={} ipc_drop={} kf={} kbps={:.0} max_kb={:.1} pts_gap_max={}ms arr_gap_max={}ms | quic path={path_str} rtt={rtt_str} cwnd={cwnd_str} loss={}/{} cong={}",
                        recent.rx_fps,
                        recent.rx_seq_gaps,
                        recent.rx_ipc_dropped,
                        recent.rx_keyframes,
                        recent.rx_kbps,
                        recent.rx_max_frame_bytes as f64 / 1024.0,
                        recent.rx_max_pts_gap_ms,
                        recent.rx_max_arrival_gap_ms,
                        recent.quic_lost_packets,
                        recent.quic_sent_packets,
                        recent.quic_congestion_events,
                    );
                }
            }
        });
    }

    let res = loop {
        tokio::select! {
            maybe_res = tasks.join_next() => {
                match maybe_res {
                    Some(Ok(Ok(SessionTaskOutcome::Continue))) => continue,
                    Some(Ok(Ok(SessionTaskOutcome::Terminate))) => break Ok(()),
                    Some(Ok(Err(e))) => break Err(e),
                    Some(Err(join_err)) => break Err(join_err.into()),
                    None => break Ok(()),
                }
            }
            err = conn.closed() => break Err(err.into()),
        }
    };

    tasks.abort_all();
    res
}

fn sample_quic_path(conn: &Connection) -> QuicPathSample {
    let paths = conn.paths();
    let selected = paths
        .iter()
        .find(|p| p.is_selected())
        .or_else(|| paths.iter().next());

    if let Some(path) = selected {
        let pstats = path.stats();
        QuicPathSample {
            is_p2p: Some(path.is_ip()),
            rtt_ms: Some(pstats.rtt.as_secs_f64() * 1000.0),
            cwnd_bytes: Some(pstats.cwnd),
            sent_packets: pstats.sent_packets,
            lost_packets: pstats.lost_packets,
            congestion_events: pstats.congestion_events,
        }
    } else {
        let cstats = conn.stats();
        QuicPathSample {
            is_p2p: None,
            rtt_ms: None,
            cwnd_bytes: None,
            sent_packets: cstats.sent_packets,
            lost_packets: cstats.lost_packets,
            congestion_events: 0,
        }
    }
}

fn classify_conn_state(conn: &Connection) -> ConnState {
    let paths = conn.paths();
    for path in paths.iter() {
        if path.is_selected() {
            return if path.is_ip() {
                ConnState::DirectP2p
            } else {
                ConnState::Relay
            };
        }
    }
    ConnState::Relay
}

async fn enqueue_video_frame(
    tx: &mpsc::Sender<VideoFrame>,
    awaiting_kf: &AtomicBool,
    stats: &TransportStatsInner,
    frame: VideoFrame,
) -> SendVideoOutcome {
    if !frame.is_keyframe() && awaiting_kf.load(Ordering::Relaxed) {
        stats.frames_tx_dropped.fetch_add(1, Ordering::Relaxed);
        return SendVideoOutcome::DroppedAwaitingKeyframe;
    }

    let depth_before = VIDEO_TX_QUEUE_CAP.saturating_sub(tx.capacity()) as u64;
    if frame.is_keyframe() {
        match tokio::time::timeout(Duration::from_millis(50), tx.send(frame)).await {
            Ok(Ok(())) => {
                awaiting_kf.store(false, Ordering::Relaxed);
                stats.record_tx_queue_depth(
                    depth_before.saturating_add(1).min(VIDEO_TX_QUEUE_CAP as u64),
                );
                SendVideoOutcome::Enqueued
            }
            _ => {
                awaiting_kf.store(true, Ordering::Relaxed);
                stats.record_tx_queue_depth(VIDEO_TX_QUEUE_CAP as u64);
                stats.frames_tx_dropped.fetch_add(1, Ordering::Relaxed);
                SendVideoOutcome::DroppedNeedsKeyframe
            }
        }
    } else if tx.try_send(frame).is_err() {
        awaiting_kf.store(true, Ordering::Relaxed);
        stats.record_tx_queue_depth(VIDEO_TX_QUEUE_CAP as u64);
        stats.frames_tx_dropped.fetch_add(1, Ordering::Relaxed);
        SendVideoOutcome::DroppedNeedsKeyframe
    } else {
        stats.record_tx_queue_depth(depth_before.saturating_add(1).min(VIDEO_TX_QUEUE_CAP as u64));
        SendVideoOutcome::Enqueued
    }
}

/// Helper for constructing a keyframe flag bitmask.
pub fn frame_flags(is_keyframe: bool) -> u8 {
    if is_keyframe { FRAME_FLAG_KEYFRAME } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn gop_clean_tx_drop_skips_broken_delta_frames_until_keyframe() {
        let (tx, mut rx) = mpsc::channel(1);
        let awaiting = AtomicBool::new(false);
        let stats = TransportStatsInner::new();

        let mk = |seq: u64, kf: bool| VideoFrame {
            seq,
            pts_ns: seq * 16_666_666,
            flags: frame_flags(kf),
            data: Bytes::from_static(b"au"),
        };

        // Fill the 1-slot queue with a keyframe.
        assert_eq!(
            enqueue_video_frame(&tx, &awaiting, &stats, mk(1, true)).await,
            SendVideoOutcome::Enqueued
        );
        // Queue is full -> delta frame drops and triggers keyframe recovery mode.
        assert_eq!(
            enqueue_video_frame(&tx, &awaiting, &stats, mk(2, false)).await,
            SendVideoOutcome::DroppedNeedsKeyframe
        );
        assert!(awaiting.load(Ordering::Relaxed));

        // Even after queue drains, subsequent delta frames in the broken GOP are skipped cleanly.
        let popped = rx.recv().await.unwrap();
        assert_eq!(popped.seq, 1);
        assert_eq!(
            enqueue_video_frame(&tx, &awaiting, &stats, mk(3, false)).await,
            SendVideoOutcome::DroppedAwaitingKeyframe
        );
        assert!(rx.try_recv().is_err());

        // Next keyframe clears recovery mode and allows normal delta frames again.
        assert_eq!(
            enqueue_video_frame(&tx, &awaiting, &stats, mk(4, true)).await,
            SendVideoOutcome::Enqueued
        );
        assert!(!awaiting.load(Ordering::Relaxed));
        assert_eq!(rx.recv().await.unwrap().seq, 4);
        assert_eq!(
            enqueue_video_frame(&tx, &awaiting, &stats, mk(5, false)).await,
            SendVideoOutcome::Enqueued
        );
        assert_eq!(rx.recv().await.unwrap().seq, 5);
        assert_eq!(stats.frames_tx_dropped.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn rx_needs_keyframe_triggers_on_seq_gap_and_ipc_drop() {
        let stats = TransportStatsInner::new();
        stats.record_rx_frame(1, 100_000_000, true, 1000, false);
        stats.record_rx_frame(2, 116_000_000, false, 500, false);
        assert!(!stats.take_rx_needs_keyframe());

        // Seq gap 2 -> 4 sets flag once.
        stats.record_rx_frame(4, 150_000_000, false, 500, false);
        assert!(stats.take_rx_needs_keyframe());
        assert!(!stats.take_rx_needs_keyframe());

        // RX IPC drop sets flag once.
        stats.record_rx_ipc_drop();
        assert!(stats.take_rx_needs_keyframe());
        assert!(!stats.take_rx_needs_keyframe());

        // Peer-controlled seq = u64::MAX must not overflow or corrupt rx_seq_gaps.
        let overflow_stats = TransportStatsInner::new();
        overflow_stats.record_rx_frame(u64::MAX, 200_000_000, true, 500, false);
        overflow_stats.record_rx_frame(0, 216_000_000, false, 500, false);
        assert!(!overflow_stats.take_rx_needs_keyframe());
        assert_eq!(overflow_stats.rx_seq_gaps.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn transport_stats_tracks_seq_gaps_pts_gaps_and_rolling_window() {
        let stats = TransportStatsInner::new();
        let initial_quic = QuicPathSample {
            is_p2p: Some(true),
            rtt_ms: Some(2.5),
            cwnd_bytes: Some(256 * 1024),
            sent_packets: 100,
            lost_packets: 0,
            congestion_events: 0,
        };
        let mut baseline = TelemetryBaseline::from_now(&stats, initial_quic);

        // TX activity in window
        stats.record_tx_queue_depth(9);
        stats.record_tx_sent(40_000, true, 12);
        stats.record_tx_sent(80_000, false, 45);
        stats.frames_tx_dropped.fetch_add(2, Ordering::Relaxed);

        // RX activity:
        // seq 1 -> seq 2 (contiguous, pts jump 50ms => upstream drop/stall before send_video_frame)
        // seq 2 -> seq 5 (seq gap of 2 => dropped in TX queue; pts jump ignored since seq non-contiguous)
        stats.record_rx_frame(1, 100_000_000, true, 50_000, false);
        stats.record_rx_frame(2, 150_000_000, false, 20_000, false);
        stats.record_rx_frame(5, 500_000_000, false, 70_000, false);
        stats.record_rx_ipc_drop();

        let next_quic = QuicPathSample {
            is_p2p: Some(true),
            rtt_ms: Some(4.0),
            cwnd_bytes: Some(128 * 1024),
            sent_packets: 350,
            lost_packets: 5,
            congestion_events: 1,
        };
        let (recent, d_tx, d_rx) = stats.roll_window(&mut baseline, next_quic);
        assert_eq!(d_tx, 2);
        assert_eq!(d_rx, 3);
        assert_eq!(recent.tx_dropped, 2);
        assert_eq!(recent.tx_keyframes, 1);
        assert_eq!(recent.tx_max_frame_bytes, 80_000);
        assert_eq!(recent.tx_max_write_ms, 45);
        assert_eq!(recent.tx_max_queue_depth, 9);
        assert_eq!(recent.rx_seq_gaps, 2);
        assert_eq!(recent.rx_ipc_dropped, 1);
        assert_eq!(recent.rx_keyframes, 1);
        assert_eq!(recent.rx_max_frame_bytes, 70_000);
        assert_eq!(recent.rx_max_pts_gap_ms, 50);
        assert_eq!(recent.quic_is_p2p, Some(true));
        assert_eq!(recent.quic_rtt_ms, Some(4.0));
        assert_eq!(recent.quic_cwnd_bytes, Some(128 * 1024));
        assert_eq!(recent.quic_sent_packets, 250);
        assert_eq!(recent.quic_lost_packets, 5);
        assert_eq!(recent.quic_congestion_events, 1);

        let snap = stats.snapshot();
        assert_eq!(snap.rx_seq_gaps, 2);
        assert_eq!(snap.rx_ipc_dropped, 1);
        assert_eq!(snap.recent.rx_max_pts_gap_ms, 50);

        // Next window with no new frames zeroes out window maxes & deltas.
        let (recent2, d_tx2, d_rx2) = stats.roll_window(&mut baseline, next_quic);
        assert_eq!(d_tx2, 0);
        assert_eq!(d_rx2, 0);
        assert_eq!(recent2.tx_max_write_ms, 0);
        assert_eq!(recent2.rx_max_pts_gap_ms, 0);
        assert_eq!(recent2.quic_lost_packets, 0);

        // Reset clears cumulative and recent state.
        stats.reset();
        let after_reset = stats.snapshot();
        assert_eq!(after_reset.rx_seq_gaps, 0);
        assert_eq!(after_reset.rx_ipc_dropped, 0);
        assert_eq!(after_reset.recent, RecentTransportStats::default());
    }
}
