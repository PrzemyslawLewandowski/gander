use anyhow::{Context, Result};
use bytes::Bytes;
use gander_core::codec::{Capabilities, Codec, CodecChoice};
use gander_core::config::{AppConfig, load_or_create_secret_key};
use gander_core::net::{ConnState, NetEvent, P2pConfig, P2pNode, PeerDialSpec, frame_flags};
use gander_core::paths::AppPaths;
use gander_core::storage::ChatStore;
use gander_core::{EndpointAddr, EndpointId, RelayMode};
use serde_json::json;
use std::collections::HashMap;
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
    let local_id = secret_key.public();
    let mut config = AppConfig::load_or_init(&paths)?;

    let mut peers: Vec<PeerDialSpec> = Vec::new();
    let mut stores: HashMap<EndpointId, ChatStore> = HashMap::new();
    let mut conn_states: HashMap<EndpointId, ConnState> = HashMap::new();

    for (peer_id, entry) in config.parsed_contacts() {
        peers.push(PeerDialSpec {
            peer_id,
            invite_token: entry.pending_invite_token.clone(),
        });
        let store = ChatStore::open_for_peer(&paths, peer_id)?;
        stores.insert(peer_id, store);
        conn_states.insert(peer_id, ConnState::Offline);
    }

    let mut active_peer = config
        .active_contact_id()
        .filter(|id| stores.contains_key(id))
        .or_else(|| peers.first().map(|p| p.peer_id));

    let blocked_peers = config.parsed_blocked_peers();

    // Advertise synthetic SW/HW-capable codecs in headless mode so video transport
    // negotiation and synthetic frame streaming can be tested without GStreamer.
    let local_caps = Capabilities {
        hw_encoders: vec![Codec::Hevc, Codec::H264],
        hw_decoders: vec![Codec::Hevc, Codec::H264],
        sw_encoders: vec![Codec::H264],
        sw_decoders: vec![Codec::H264],
        ..Default::default()
    };

    let (p2p, mut net_rx) = P2pNode::spawn(P2pConfig {
        secret_key,
        peers,
        blocked_peers,
        display_name: config.display_name.clone(),
        local_caps,
        video_config: config.video.clone(),
        use_n0_preset: opts.use_n0_preset,
        relay_mode: opts.relay_mode,
        enable_mdns: opts.enable_mdns,
        invite_verifier: None,
    })
    .await?;

    let active_outbox = active_peer
        .and_then(|id| stores.get(&id))
        .map(|s| s.outbox_len())
        .unwrap_or(0);
    let active_messages = active_peer
        .and_then(|id| stores.get(&id))
        .map(|s| s.messages().len())
        .unwrap_or(0);

    emit(json!({
        "event": "ready",
        "id": p2p.local_id().to_string(),
        "active_peer": active_peer.map(|p| p.to_string()),
        "contacts": config.contacts.len(),
        "outbox": active_outbox,
        "messages": active_messages,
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

    loop {
        tokio::select! {
            Some(ev) = net_rx.recv() => {
                match ev {
                    NetEvent::ConnStateChanged { peer_id, state } => {
                        conn_states.insert(peer_id, state);
                        emit(json!({
                            "event": "conn_state",
                            "peer_id": peer_id.to_string(),
                            "state": state.to_string(),
                        }));
                    }
                    NetEvent::SessionReady {
                        peer_id,
                        codecs,
                        remote_caps: _,
                        display_name,
                    } => {
                        let _ = config.clear_pending_invite_token(&paths, peer_id);
                        if let Some(store) = stores.get(&peer_id) {
                            for pending in store.pending_outbox() {
                                let _ = p2p.send_chat(peer_id, pending.id, pending.ts, pending.body);
                            }
                        }
                        emit(json!({
                            "event": "session_ready",
                            "peer_id": peer_id.to_string(),
                            "codecs": codecs.status_label(),
                            "display_name": display_name,
                        }));
                    }
                    NetEvent::IncomingChat {
                        peer_id,
                        id,
                        ts,
                        body,
                    } => {
                        let store_res = match stores.get_mut(&peer_id) {
                            Some(s) => Ok(s),
                            None => match ChatStore::open_for_peer(&paths, peer_id) {
                                Ok(s) => Ok(stores.entry(peer_id).or_insert(s)),
                                Err(e) => Err(e),
                            },
                        };
                        match store_res {
                            Ok(store) => match store.receive_incoming(id, ts, body.clone()) {
                                Ok((is_new, ack_ts)) => {
                                    let _ = p2p.send_ack(peer_id, id, ack_ts);
                                    emit(json!({
                                        "event": "incoming_chat",
                                        "peer_id": peer_id.to_string(),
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
                            },
                            Err(e) => {
                                emit(json!({ "event": "error", "message": format!("{e:#}") }));
                            }
                        }
                    }
                    NetEvent::AckReceived { peer_id, id, ts } => {
                        if let Some(store) = stores.get_mut(&peer_id) {
                            match store.mark_acked(id, ts) {
                                Ok(newly_acked) => {
                                    emit(json!({
                                        "event": "ack",
                                        "peer_id": peer_id.to_string(),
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
                    }
                    NetEvent::PeerOfferedShare {
                        peer_id,
                        codec,
                        fps,
                    } => {
                        emit(json!({
                            "event": "peer_offered_share",
                            "peer_id": peer_id.to_string(),
                            "codec": codec.to_string(),
                            "fps": fps,
                        }));
                    }
                    NetEvent::PeerAcceptedShare { peer_id } => {
                        emit(json!({
                            "event": "peer_accepted_share",
                            "peer_id": peer_id.to_string(),
                        }));
                    }
                    NetEvent::PeerDeclinedShare { peer_id } => {
                        emit(json!({
                            "event": "peer_declined_share",
                            "peer_id": peer_id.to_string(),
                        }));
                    }
                    NetEvent::PeerStartedShare {
                        peer_id,
                        codec,
                        fps,
                        ..
                    } => {
                        p2p.reset_stats(peer_id);
                        emit(json!({
                            "event": "peer_started_share",
                            "peer_id": peer_id.to_string(),
                            "codec": codec.to_string(),
                            "fps": fps,
                        }));
                    }
                    NetEvent::PeerStoppedShare { peer_id } => {
                        emit(json!({
                            "event": "peer_stopped_share",
                            "peer_id": peer_id.to_string(),
                        }));
                    }
                    NetEvent::PeerRxCodecFailed { .. } => {}
                    NetEvent::KeyframeRequested { peer_id } => {
                        emit(json!({
                            "event": "keyframe_requested",
                            "peer_id": peer_id.to_string(),
                        }));
                    }
                    NetEvent::PeerRequestedTuning {
                        peer_id,
                        quality,
                        fps,
                    } => {
                        emit(json!({
                            "event": "peer_requested_tuning",
                            "peer_id": peer_id.to_string(),
                            "quality": quality.map(|q| q.as_str()),
                            "fps": fps,
                        }));
                    }
                    NetEvent::IncomingVideoFrame { peer_id, frame } => {
                        emit(json!({
                            "event": "incoming_video_frame",
                            "peer_id": peer_id.to_string(),
                            "seq": frame.seq,
                            "bytes": frame.data.len(),
                            "keyframe": frame.is_keyframe(),
                        }));
                    }
                    NetEvent::ContactRequest {
                        peer_id,
                        display_name,
                    } => {
                        emit(json!({
                            "event": "contact_request",
                            "peer_id": peer_id.to_string(),
                            "display_name": display_name,
                        }));
                    }
                    NetEvent::InviteRedeemed {
                        peer_id,
                        label,
                        display_name,
                    } => {
                        emit(json!({
                            "event": "invite_redeemed",
                            "peer_id": peer_id.to_string(),
                            "label": label,
                            "display_name": display_name,
                        }));
                    }
                    NetEvent::BlockedAttempt(remote) => {
                        emit(json!({
                            "event": "blocked_attempt",
                            "peer_id": remote.to_string(),
                        }));
                    }
                    NetEvent::StatusNotice { peer_id, message } => {
                        emit(json!({
                            "event": "status_notice",
                            "peer_id": peer_id.map(|p| p.to_string()),
                            "message": message,
                        }));
                    }
                }
            }

            cmd_opt = cmd_rx.recv() => {
                let Some(line) = cmd_opt else {
                    // Stdin EOF: exit headless loop cleanly instead of hanging.
                    break;
                };
                let mut parts = line.splitn(2, char::is_whitespace);
                let cmd = parts.next().unwrap_or("");
                let arg = parts.next().map(str::trim).unwrap_or("");

                match cmd {
                    "quit" | "exit" => {
                        break;
                    }
                    "add" => {
                        let mut tokens = arg.split_whitespace();
                        let Some(id_str) = tokens.next() else {
                            emit(json!({ "event": "error", "message": "usage: add <endpoint_id> [alias]" }));
                            continue;
                        };
                        let alias_opt = tokens.next();
                        match EndpointId::from_str(id_str) {
                            Ok(pid) => {
                                if pid == local_id {
                                    emit(json!({ "event": "error", "message": "cannot add your own EndpointId as a contact" }));
                                    continue;
                                }
                                if config.find_contact(pid).is_some() {
                                    emit(json!({ "event": "error", "message": format!("contact {pid} is already in your contact list") }));
                                    continue;
                                }
                                let store = match ChatStore::open_for_peer(&paths, pid) {
                                    Ok(s) => s,
                                    Err(e) => {
                                        emit(json!({ "event": "error", "message": format!("{e:#}") }));
                                        continue;
                                    }
                                };
                                match config.add_contact(&paths, local_id, pid, alias_opt, None) {
                                    Ok(entry) => {
                                        stores.insert(pid, store);
                                        conn_states.entry(pid).or_insert(ConnState::Offline);
                                        if active_peer.is_none() {
                                            active_peer = Some(pid);
                                        }
                                        p2p.add_peer(pid, None);
                                        emit(json!({
                                            "event": "contact_added",
                                            "peer_id": pid.to_string(),
                                            "alias": entry.alias,
                                        }));
                                    }
                                    Err(e) => {
                                        emit(json!({ "event": "error", "message": format!("{e:#}") }));
                                    }
                                }
                            }
                            Err(e) => {
                                emit(json!({ "event": "error", "message": format!("invalid peer id: {e}") }));
                            }
                        }
                    }
                    "to" => {
                        if let Some(pid) = config.resolve_contact(arg) {
                            active_peer = Some(pid);
                            let _ = config.set_active_contact(&paths, Some(pid));
                            emit(json!({
                                "event": "active_peer_changed",
                                "peer_id": pid.to_string(),
                            }));
                        } else {
                            emit(json!({ "event": "error", "message": format!("unknown contact '{arg}'") }));
                        }
                    }
                    "chat" => {
                        let Some(peer_id) = active_peer else {
                            emit(json!({ "event": "error", "message": "no active contact selected" }));
                            continue;
                        };
                        let Some(store) = stores.get_mut(&peer_id) else {
                            emit(json!({ "event": "error", "message": "active contact store missing" }));
                            continue;
                        };
                        match store.append_outgoing(arg.to_string()) {
                            Ok(msg) => {
                                if conn_states.get(&peer_id).copied().unwrap_or(ConnState::Offline)
                                    != ConnState::Offline
                                {
                                    let _ = p2p.send_chat(peer_id, msg.id, msg.ts, msg.body);
                                }
                                emit(json!({
                                    "event": "queued",
                                    "peer_id": peer_id.to_string(),
                                    "id": msg.id.to_string(),
                                    "outbox": store.outbox_len(),
                                }));
                            }
                            Err(e) => {
                                emit(json!({ "event": "error", "message": format!("{e:#}") }));
                            }
                        }
                    }
                    "offer-share" => {
                        let Some(peer_id) = active_peer else {
                            emit(json!({ "event": "error", "message": "no active contact selected" }));
                            continue;
                        };
                        let _ = p2p.send_offer_share(peer_id, CodecChoice::hw(Codec::H264), 30);
                        emit(json!({ "event": "share_offered", "peer_id": peer_id.to_string() }));
                    }
                    "accept-share" => {
                        let Some(peer_id) = active_peer else {
                            emit(json!({ "event": "error", "message": "no active contact selected" }));
                            continue;
                        };
                        let _ = p2p.send_accept_share(peer_id);
                        emit(json!({ "event": "share_accepted", "peer_id": peer_id.to_string() }));
                    }
                    "decline-share" => {
                        let Some(peer_id) = active_peer else {
                            emit(json!({ "event": "error", "message": "no active contact selected" }));
                            continue;
                        };
                        let _ = p2p.send_decline_share(peer_id);
                        emit(json!({ "event": "share_declined", "peer_id": peer_id.to_string() }));
                    }
                    "block" => {
                        match EndpointId::from_str(arg) {
                            Ok(pid) => {
                                if let Err(e) = config.block_peer(&paths, local_id, pid) {
                                    emit(json!({
                                        "event": "error",
                                        "message": format!("failed blocking peer: {e}"),
                                    }));
                                    continue;
                                }
                                stores.remove(&pid);
                                conn_states.remove(&pid);
                                if active_peer == Some(pid) {
                                    active_peer = config.active_contact_id();
                                }
                                p2p.block_peer(pid);
                                emit(json!({ "event": "peer_blocked", "peer_id": pid.to_string() }));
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
                        let (count, messages) = active_peer
                            .and_then(|id| stores.get(&id))
                            .map(|s| (s.outbox_len(), s.messages().len()))
                            .unwrap_or((0, 0));
                        emit(json!({
                            "event": "outbox",
                            "peer_id": active_peer.map(|p| p.to_string()),
                            "count": count,
                            "messages": messages,
                        }));
                    }
                    "stats" => {
                        let s = active_peer
                            .map(|pid| p2p.stats(pid))
                            .unwrap_or_default();
                        emit(json!({
                            "event": "stats",
                            "peer_id": active_peer.map(|p| p.to_string()),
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
                        let Some(peer_id) = active_peer else {
                            emit(json!({ "event": "error", "message": "no active contact selected" }));
                            continue;
                        };
                        let nums: Vec<u64> = arg
                            .split_whitespace()
                            .filter_map(|t| t.parse::<u64>().ok())
                            .collect();
                        let count = nums.first().copied().unwrap_or(60);
                        let size = nums.get(1).copied().unwrap_or(16_384) as usize;
                        let interval_ms = nums.get(2).copied().unwrap_or(16);

                        let _ = p2p.send_start_share(
                            peer_id,
                            CodecChoice::hw(Codec::H264),
                            60,
                            1920,
                            1080,
                        );
                        let p2p_clone = p2p.clone();
                        tokio::spawn(async move {
                            let payload = Bytes::from(vec![0x5Au8; size]);
                            for i in 0..count {
                                let is_kf = i == 0;
                                p2p_clone
                                    .send_video_frame(
                                        peer_id,
                                        i * 16_666_666,
                                        frame_flags(is_kf),
                                        payload.clone(),
                                    )
                                    .await;
                                if interval_ms > 0 {
                                    tokio::time::sleep(Duration::from_millis(interval_ms)).await;
                                }
                            }
                            let _ = p2p_clone.send_stop_share(peer_id);
                            emit(json!({
                                "event": "stream_done",
                                "peer_id": peer_id.to_string(),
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
