use anyhow::{Context, Result};
use bytes::Bytes;
use gander_core::codec::{Capabilities, Codec, CodecChoice};
use gander_core::config::{AppConfig, load_or_create_secret_key};
use gander_core::net::{ConnState, NetEvent, P2pConfig, P2pNode, frame_flags};
use gander_core::paths::AppPaths;
use gander_core::storage::ChatStore;
use gander_core::{EndpointAddr, EndpointId, RelayMode};
use serde_json::json;
use std::str::FromStr;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;

pub struct HeadlessOptions {
    pub relay_mode: Option<RelayMode>,
    pub use_n0_preset: bool,
    pub enable_mdns: bool,
}

fn emit(val: serde_json::Value) {
    println!("{val}");
}

pub async fn run_headless(paths: AppPaths, opts: HeadlessOptions) -> Result<()> {
    paths.ensure_dirs()?;
    let secret_key = load_or_create_secret_key(&paths)?;
    let mut config = AppConfig::load_or_init(&paths)?;
    let peer_id = config.peer_id()?;
    let mut store = ChatStore::open(paths.history_jsonl_path())?;

    // Advertise synthetic SW/HW-capable codecs in headless mode so video transport
    // negotiation and synthetic frame streaming can be tested without GStreamer.
    let local_caps = Capabilities {
        hw_encoders: vec![Codec::Hevc, Codec::H264],
        hw_decoders: vec![Codec::Hevc, Codec::H264],
        sw_encoders: vec![Codec::H264],
        sw_decoders: vec![Codec::H264],
        ..Capabilities::default()
    };

    let (p2p, mut net_rx) = P2pNode::spawn(P2pConfig {
        secret_key,
        peer_id,
        local_caps,
        video_config: config.video.clone(),
        use_n0_preset: opts.use_n0_preset,
        relay_mode: opts.relay_mode,
        enable_mdns: opts.enable_mdns,
    })
    .await?;

    emit(json!({
        "event": "ready",
        "id": p2p.local_id().to_string(),
        "peer_id": peer_id.map(|p| p.to_string()),
        "outbox": store.outbox_len(),
        "messages": store.messages().len(),
    }));

    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim().to_string();
            if !trimmed.is_empty() && cmd_tx.send(trimmed).is_err() {
                break;
            }
        }
    });

    let mut conn_state = ConnState::Offline;

    loop {
        tokio::select! {
            Some(ev) = net_rx.recv() => {
                match ev {
                    NetEvent::ConnStateChanged(state) => {
                        conn_state = state;
                        emit(json!({
                            "event": "conn_state",
                            "state": state.to_string(),
                        }));
                    }
                    NetEvent::PeerCapabilities {
                        supports_share_tuning,
                    } => {
                        emit(json!({
                            "event": "peer_capabilities",
                            "supports_share_tuning": supports_share_tuning,
                        }));
                    }
                    NetEvent::SessionReady(codecs) => {
                        for pending in store.pending_outbox() {
                            let _ = p2p.send_chat(pending.id, pending.ts, pending.body);
                        }
                        emit(json!({
                            "event": "session_ready",
                            "codecs": codecs.status_label(),
                        }));
                    }
                    NetEvent::IncomingChat { id, ts, body } => {
                        match store.receive_incoming(id, ts, body.clone()) {
                            Ok((is_new, ack_ts)) => {
                                let _ = p2p.send_ack(id, ack_ts);
                                emit(json!({
                                    "event": "incoming_chat",
                                    "id": id.to_string(),
                                    "ts": ts,
                                    "body": body,
                                    "is_new": is_new,
                                    "total_messages": store.messages().len(),
                                }));
                            }
                            Err(e) => {
                                emit(json!({ "event": "error", "message": format!("{e:#}") }));
                            }
                        }
                    }
                    NetEvent::AckReceived { id, ts } => {
                        match store.mark_acked(id, ts) {
                            Ok(newly_acked) => {
                                emit(json!({
                                    "event": "ack",
                                    "id": id.to_string(),
                                    "ts": ts,
                                    "newly_acked": newly_acked,
                                    "outbox": store.outbox_len(),
                                }));
                            }
                            Err(e) => {
                                emit(json!({ "event": "error", "message": format!("{e:#}") }));
                            }
                        }
                    }
                    NetEvent::PeerStartedShare { codec, fps, .. } => {
                        p2p.reset_stats();
                        emit(json!({
                            "event": "peer_started_share",
                            "codec": codec.to_string(),
                            "fps": fps,
                        }));
                    }
                    NetEvent::PeerStoppedShare => {
                        emit(json!({ "event": "peer_stopped_share" }));
                    }
                    NetEvent::KeyframeRequested => {
                        emit(json!({ "event": "keyframe_requested" }));
                    }
                    NetEvent::PeerRequestedTuning { quality, fps } => {
                        emit(json!({
                            "event": "peer_requested_tuning",
                            "quality": quality.map(|q| q.as_str()),
                            "fps": fps,
                        }));
                    }
                    NetEvent::IncomingVideoFrame(frame) => {
                        emit(json!({
                            "event": "incoming_video_frame",
                            "seq": frame.seq,
                            "bytes": frame.data.len(),
                            "keyframe": frame.is_keyframe(),
                        }));
                    }
                    NetEvent::UnauthorizedAttempt(remote) => {
                        emit(json!({
                            "event": "status_notice",
                            "message": format!("Rejected unauthorized connection from {remote}"),
                        }));
                    }
                    NetEvent::StatusNotice(message) => {
                        emit(json!({
                            "event": "status_notice",
                            "message": message,
                        }));
                    }
                }
            }

            Some(line) = cmd_rx.recv() => {
                let mut parts = line.splitn(2, char::is_whitespace);
                let cmd = parts.next().unwrap_or("");
                let arg = parts.next().map(str::trim).unwrap_or("");

                match cmd {
                    "quit" | "exit" => {
                        break;
                    }
                    "chat" => {
                        match store.append_outgoing(arg.to_string()) {
                            Ok(msg) => {
                                if conn_state != ConnState::Offline {
                                    let _ = p2p.send_chat(msg.id, msg.ts, msg.body);
                                }
                                emit(json!({
                                    "event": "queued",
                                    "id": msg.id.to_string(),
                                    "outbox": store.outbox_len(),
                                }));
                            }
                            Err(e) => {
                                emit(json!({ "event": "error", "message": format!("{e:#}") }));
                            }
                        }
                    }
                    "add-peer" => {
                        match EndpointId::from_str(arg) {
                            Ok(pid) => {
                                config.set_peer_id(&paths, pid)?;
                                p2p.set_peer(Some(pid));
                                emit(json!({
                                    "event": "peer_updated",
                                    "peer_id": pid.to_string(),
                                }));
                            }
                            Err(e) => {
                                emit(json!({ "event": "error", "message": format!("invalid peer id: {e}") }));
                            }
                        }
                    }
                    "addr" => {
                        let addr = p2p.local_addr();
                        emit(json!({
                            "event": "local_addr",
                            "addr": addr,
                        }));
                    }
                    "connect-addr" => {
                        match serde_json::from_str::<EndpointAddr>(arg)
                            .context("invalid EndpointAddr JSON")
                        {
                            Ok(addr) => {
                                p2p.connect_addr(addr);
                                emit(json!({ "event": "dial_hint_applied" }));
                            }
                            Err(e) => {
                                emit(json!({ "event": "error", "message": format!("{e:#}") }));
                            }
                        }
                    }
                    "outbox" => {
                        emit(json!({
                            "event": "outbox",
                            "count": store.outbox_len(),
                            "messages": store.messages().len(),
                        }));
                    }
                    "stats" => {
                        let s = p2p.stats();
                        emit(json!({
                            "event": "stats",
                            "tx_stream": s.frames_tx_stream,
                            "tx_dgram": s.frames_tx_datagram,
                            "tx_dropped": s.frames_tx_dropped,
                            "rx_stream": s.frames_rx_stream,
                            "rx_dgram": s.frames_rx_datagram,
                            "bytes_tx": s.bytes_tx,
                            "bytes_rx": s.bytes_rx,
                            "max_dgram": s.max_datagram_size,
                        }));
                    }
                    "stream-video" => {
                        // Usage: stream-video <count> <size_bytes> <interval_ms>
                        let nums: Vec<u64> = arg
                            .split_whitespace()
                            .filter_map(|t| t.parse::<u64>().ok())
                            .collect();
                        let count = nums.first().copied().unwrap_or(60);
                        let size = nums.get(1).copied().unwrap_or(16_384) as usize;
                        let interval_ms = nums.get(2).copied().unwrap_or(16);

                        let _ = p2p.send_start_share(CodecChoice::hw(Codec::H264), 60, 1920, 1080);
                        let p2p_clone = p2p.clone();
                        tokio::spawn(async move {
                            let payload = Bytes::from(vec![0x5Au8; size]);
                            for i in 0..count {
                                let is_kf = i == 0;
                                p2p_clone
                                    .send_video_frame(i * 16_666_666, frame_flags(is_kf), payload.clone())
                                    .await;
                                if interval_ms > 0 {
                                    tokio::time::sleep(Duration::from_millis(interval_ms)).await;
                                }
                            }
                            let _ = p2p_clone.send_stop_share();
                            emit(json!({
                                "event": "stream_done",
                                "sent_attempts": count,
                                "size_bytes": size,
                            }));
                        });
                    }
                    other => {
                        emit(json!({ "event": "error", "message": format!("unknown headless command '{other}'") }));
                    }
                }
            }
        }
    }

    p2p.shutdown().await;
    Ok(())
}
