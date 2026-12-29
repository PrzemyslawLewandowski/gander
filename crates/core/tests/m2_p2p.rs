use bytes::Bytes;
use gander_core::bitrate::QualityPreset;
use gander_core::codec::{Capabilities, Codec, CodecChoice};
use gander_core::config::VideoConfig;
use gander_core::net::{
    ConnState, InviteVerifier, NetEvent, P2pConfig, P2pNode, PeerDialSpec, RedeemedInvite,
    frame_flags,
};
use gander_core::paths::AppPaths;
use gander_core::protocol::{
    ALPN, ControlMessage, MAX_UNAUTH_HELLO_LEN, PeerHello, STREAM_CONTROL, read_control_msg,
    write_control_msg,
};
use gander_core::Uuid;
use gander_core::storage::ChatStore;
use iroh::endpoint::presets;
use iroh::{Endpoint, SecretKey};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc::UnboundedReceiver;

async fn recv_until<F, T>(rx: &mut UnboundedReceiver<NetEvent>, timeout_secs: u64, mut pred: F) -> T
where
    F: FnMut(NetEvent) -> Option<T>,
{
    tokio::time::timeout(Duration::from_secs(timeout_secs), async {
        while let Some(ev) = rx.recv().await {
            if let Some(val) = pred(ev) {
                return val;
            }
        }
        panic!("event channel closed before expected event arrived");
    })
    .await
    .expect("timed out waiting for expected NetEvent")
}

#[derive(Debug)]
struct OneTimeTestVerifier {
    expected_token: Mutex<Option<String>>,
    label: Option<String>,
}

impl InviteVerifier for OneTimeTestVerifier {
    fn verify_and_consume(&self, token: &str) -> Option<RedeemedInvite> {
        let mut guard = self.expected_token.lock().unwrap();
        if guard.as_deref() == Some(token) {
            *guard = None;
            Some(RedeemedInvite {
                label: self.label.clone(),
            })
        } else {
            None
        }
    }
}

#[tokio::test]
async fn multi_peer_concurrent_sessions_outbox_and_call_share_signaling() {
    let tmp = TempDir::new().unwrap();
    let paths_a = AppPaths::from_roots(
        tmp.path().join("a/cfg"),
        tmp.path().join("a/data"),
        tmp.path().join("a/run"),
    );
    let paths_b = AppPaths::from_roots(
        tmp.path().join("b/cfg"),
        tmp.path().join("b/data"),
        tmp.path().join("b/run"),
    );
    let paths_c = AppPaths::from_roots(
        tmp.path().join("c/cfg"),
        tmp.path().join("c/data"),
        tmp.path().join("c/run"),
    );

    let key_a = SecretKey::generate();
    let key_b = SecretKey::generate();
    let key_c = SecretKey::generate();
    let id_a = key_a.public();
    let id_b = key_b.public();
    let id_c = key_c.public();

    // Queue separate offline messages on A for B and C before connecting.
    let mut store_a_b = ChatStore::open_for_peer(&paths_a, id_b).unwrap();
    let mut store_a_c = ChatStore::open_for_peer(&paths_a, id_c).unwrap();
    let mut store_b_a = ChatStore::open_for_peer(&paths_b, id_a).unwrap();
    let mut store_c_a = ChatStore::open_for_peer(&paths_c, id_a).unwrap();

    let mb1 = store_a_b.append_outgoing("offline for bob").unwrap();
    let mc1 = store_a_c.append_outgoing("offline for carol").unwrap();
    assert_eq!(store_a_b.outbox_len(), 1);
    assert_eq!(store_a_c.outbox_len(), 1);

    let caps_intel = Capabilities {
        hw_encoders: vec![Codec::Av1, Codec::Hevc, Codec::H264],
        hw_decoders: vec![Codec::Av1, Codec::Hevc, Codec::H264],
        sw_encoders: vec![Codec::H264],
        sw_decoders: vec![Codec::H264],
        ..Default::default()
    };
    let caps_mac_m3 = Capabilities {
        hw_encoders: vec![Codec::Hevc, Codec::H264],
        hw_decoders: vec![Codec::Av1, Codec::Hevc, Codec::H264],
        sw_encoders: vec![Codec::H264],
        sw_decoders: vec![Codec::H264],
        ..Default::default()
    };
    let caps_sw = Capabilities {
        hw_encoders: vec![],
        hw_decoders: vec![],
        sw_encoders: vec![Codec::H264],
        sw_decoders: vec![Codec::H264],
        ..Default::default()
    };

    // Node A supervises BOTH B and C concurrently on one Endpoint.
    let (node_a, mut rx_a) = P2pNode::spawn(P2pConfig {
        secret_key: key_a,
        peers: vec![PeerDialSpec::new(id_b), PeerDialSpec::new(id_c)],
        blocked_peers: HashSet::new(),
        display_name: Some("Alice".into()),
        local_caps: caps_intel,
        video_config: VideoConfig::default(),
        use_n0_preset: false,
        relay_mode: None,
        enable_mdns: false,
        invite_verifier: None,
    })
    .await
    .unwrap();

    let (node_b, mut rx_b) = P2pNode::spawn(P2pConfig {
        secret_key: key_b,
        peers: vec![PeerDialSpec::new(id_a)],
        blocked_peers: HashSet::new(),
        display_name: Some("Bob".into()),
        local_caps: caps_mac_m3,
        video_config: VideoConfig::default(),
        use_n0_preset: false,
        relay_mode: None,
        enable_mdns: false,
        invite_verifier: None,
    })
    .await
    .unwrap();

    let (node_c, mut rx_c) = P2pNode::spawn(P2pConfig {
        secret_key: key_c,
        peers: vec![PeerDialSpec::new(id_a)],
        blocked_peers: HashSet::new(),
        display_name: Some("Carol".into()),
        local_caps: caps_sw,
        video_config: VideoConfig::default(),
        use_n0_preset: false,
        relay_mode: None,
        enable_mdns: false,
        invite_verifier: None,
    })
    .await
    .unwrap();

    // Direct loopback hints on both ends (exercises simultaneous-dial tie-breaking for both peers).
    node_a.connect_addr(node_b.local_addr());
    node_a.connect_addr(node_c.local_addr());
    node_b.connect_addr(node_a.local_addr());
    node_c.connect_addr(node_a.local_addr());

    // 1. A reaches SessionReady with BOTH B and C independently with distinct codecs & names.
    let mut ready_b = None;
    let mut ready_c = None;
    while ready_b.is_none() || ready_c.is_none() {
        let (pid, codecs, name) = recv_until(&mut rx_a, 10, |ev| match ev {
            NetEvent::SessionReady {
                peer_id,
                codecs,
                remote_caps: _,
                display_name,
            } => Some((peer_id, codecs, display_name)),
            _ => None,
        })
        .await;
        if pid == id_b {
            ready_b = Some((codecs, name));
        } else if pid == id_c {
            ready_c = Some((codecs, name));
        }
    }
    let (codecs_ab, name_b) = ready_b.unwrap();
    let (codecs_ac, name_c) = ready_c.unwrap();
    assert_eq!(codecs_ab.status_label(), "TX: AV1-HW | RX: HEVC-HW");
    assert_eq!(name_b.as_deref(), Some("Bob"));
    assert_eq!(codecs_ac.status_label(), "TX: H264-HW->SW | RX: H264-SW->HW");
    assert_eq!(name_c.as_deref(), Some("Carol"));

    let name_a_on_b = recv_until(&mut rx_b, 10, |ev| match ev {
        NetEvent::SessionReady {
            peer_id,
            display_name,
            ..
        } if peer_id == id_a => Some(display_name),
        _ => None,
    })
    .await;
    assert_eq!(name_a_on_b.as_deref(), Some("Alice"));

    recv_until(&mut rx_c, 10, |ev| match ev {
        NetEvent::SessionReady { peer_id, .. } if peer_id == id_a => Some(()),
        _ => None,
    })
    .await;

    // 2. Flush both outboxes independently — B only gets Bob's msg, C only gets Carol's msg.
    for msg in store_a_b.pending_outbox() {
        node_a.send_chat(id_b, msg.id, msg.ts, msg.body).unwrap();
    }
    for msg in store_a_c.pending_outbox() {
        node_a.send_chat(id_c, msg.id, msg.ts, msg.body).unwrap();
    }

    let (rx_mb_id, rx_mb_ts, rx_mb_body) = recv_until(&mut rx_b, 10, |ev| match ev {
        NetEvent::IncomingChat {
            peer_id,
            id,
            ts,
            body,
        } if peer_id == id_a => Some((id, ts, body)),
        _ => None,
    })
    .await;
    assert_eq!(rx_mb_id, mb1.id);
    assert_eq!(rx_mb_body, "offline for bob");
    let (_, ack_ts_b) = store_b_a
        .receive_incoming(rx_mb_id, rx_mb_ts, rx_mb_body)
        .unwrap();
    node_b.send_ack(id_a, rx_mb_id, ack_ts_b).unwrap();

    let (rx_mc_id, rx_mc_ts, rx_mc_body) = recv_until(&mut rx_c, 10, |ev| match ev {
        NetEvent::IncomingChat {
            peer_id,
            id,
            ts,
            body,
        } if peer_id == id_a => Some((id, ts, body)),
        _ => None,
    })
    .await;
    assert_eq!(rx_mc_id, mc1.id);
    assert_eq!(rx_mc_body, "offline for carol");
    let (_, ack_ts_c) = store_c_a
        .receive_incoming(rx_mc_id, rx_mc_ts, rx_mc_body)
        .unwrap();
    node_c.send_ack(id_a, rx_mc_id, ack_ts_c).unwrap();

    for _ in 0..2 {
        let (pid, ack_id, ack_ts) = recv_until(&mut rx_a, 10, |ev| match ev {
            NetEvent::AckReceived { peer_id, id, ts } => Some((peer_id, id, ts)),
            _ => None,
        })
        .await;
        if pid == id_b {
            assert!(store_a_b.mark_acked(ack_id, ack_ts).unwrap());
        } else if pid == id_c {
            assert!(store_a_c.mark_acked(ack_id, ack_ts).unwrap());
        }
    }
    assert_eq!(store_a_b.outbox_len(), 0);
    assert_eq!(store_a_c.outbox_len(), 0);

    // 3. Call-style OfferShare -> AcceptShare -> StartShare + video frames with B,
    //    and OfferShare -> DeclineShare with C.
    node_a
        .send_offer_share(id_b, CodecChoice::hw(Codec::Av1), 30)
        .unwrap();
    let offer_b = recv_until(&mut rx_b, 10, |ev| match ev {
        NetEvent::PeerOfferedShare {
            peer_id,
            codec,
            fps,
        } if peer_id == id_a => Some((codec, fps)),
        _ => None,
    })
    .await;
    assert_eq!(offer_b, (CodecChoice::hw(Codec::Av1), 30));

    node_b.send_accept_share(id_a).unwrap();
    recv_until(&mut rx_a, 10, |ev| match ev {
        NetEvent::PeerAcceptedShare { peer_id } if peer_id == id_b => Some(()),
        _ => None,
    })
    .await;

    node_a
        .send_start_share(id_b, CodecChoice::hw(Codec::Av1), 30, 1920, 1080)
        .unwrap();
    recv_until(&mut rx_b, 10, |ev| match ev {
        NetEvent::PeerStartedShare { peer_id, .. } if peer_id == id_a => Some(()),
        _ => None,
    })
    .await;

    let keyframe = Bytes::from(vec![0xABu8; 32 * 1024]);
    node_a
        .send_video_frame(id_b, 1_000_000, frame_flags(true), keyframe.clone())
        .await;
    let rx_frame = recv_until(&mut rx_b, 10, |ev| match ev {
        NetEvent::IncomingVideoFrame { peer_id, frame } if peer_id == id_a => Some(frame),
        _ => None,
    })
    .await;
    assert!(rx_frame.is_keyframe());
    assert_eq!(rx_frame.data, keyframe);
    let stats_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while node_a.stats(id_b).frames_tx_stream < 1 && tokio::time::Instant::now() < stats_deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(node_a.stats(id_b).frames_tx_stream, 1);
    assert_eq!(node_a.stats(id_c).frames_tx_stream, 0);

    // Meanwhile A offers share to C, and C declines.
    node_a
        .send_offer_share(id_c, CodecChoice::sw(Codec::H264), 24)
        .unwrap();
    recv_until(&mut rx_c, 10, |ev| match ev {
        NetEvent::PeerOfferedShare { peer_id, .. } if peer_id == id_a => Some(()),
        _ => None,
    })
    .await;
    node_c.send_decline_share(id_a).unwrap();
    recv_until(&mut rx_a, 10, |ev| match ev {
        NetEvent::PeerDeclinedShare { peer_id } if peer_id == id_c => Some(()),
        _ => None,
    })
    .await;

    node_a.shutdown().await;
    node_b.shutdown().await;
    node_c.shutdown().await;
}

#[tokio::test]
async fn unknown_peer_peek_does_not_leak_hello_and_blocked_peer_drops_at_quic() {
    let key_a = SecretKey::generate();
    let blocked_key = SecretKey::generate();
    let blocked_id = blocked_key.public();

    let mut blocked_set = HashSet::new();
    blocked_set.insert(blocked_id);

    let (node_a, mut rx_a) = P2pNode::spawn(P2pConfig {
        secret_key: key_a,
        peers: Vec::new(),
        blocked_peers: blocked_set,
        display_name: Some("SecretLocalName".into()),
        local_caps: Capabilities::default(),
        video_config: VideoConfig::default(),
        use_n0_preset: false,
        relay_mode: None,
        enable_mdns: false,
        invite_verifier: None,
    })
    .await
    .unwrap();

    // 1. Permanently blocked peer is dropped immediately at QUIC accept with zero streams read.
    let blocked_ep = Endpoint::builder(presets::Minimal)
        .secret_key(blocked_key)
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await
        .unwrap();
    let blocked_conn = blocked_ep.connect(node_a.local_addr(), ALPN).await.unwrap();
    let got_blocked = recv_until(&mut rx_a, 10, |ev| match ev {
        NetEvent::BlockedAttempt(id) => Some(id),
        NetEvent::ContactRequest { .. } => panic!("blocked peer must not produce ContactRequest"),
        NetEvent::SessionReady { .. } => panic!("blocked peer must never reach SessionReady"),
        _ => None,
    })
    .await;
    assert_eq!(got_blocked, blocked_id);
    assert!(
        tokio::time::timeout(Duration::from_secs(5), blocked_conn.closed())
            .await
            .is_ok()
    );
    blocked_ep.close().await;

    // 2. Unknown non-blocked peer sends PeerHello -> A emits ContactRequest with display_name
    //    and closes connection WITHOUT ever sending its own PeerHello back.
    let stranger_ep = Endpoint::builder(presets::Minimal)
        .secret_key(SecretKey::generate())
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await
        .unwrap();
    let conn = stranger_ep.connect(node_a.local_addr(), ALPN).await.unwrap();
    let (mut cs, mut cr) = conn.open_bi().await.unwrap();
    cs.write_all(&[STREAM_CONTROL]).await.unwrap();
    write_control_msg(
        &mut cs,
        &ControlMessage::Hello(PeerHello {
            caps: Capabilities::default(),
            display_name: Some("Stranger".into()),
            invite_token: None,
        }),
    )
    .await
    .unwrap();

    let (req_id, req_name) = recv_until(&mut rx_a, 10, |ev| match ev {
        NetEvent::ContactRequest {
            peer_id,
            display_name,
        } => Some((peer_id, display_name)),
        NetEvent::SessionReady { .. } => panic!("unknown peer must never reach SessionReady"),
        _ => None,
    })
    .await;
    assert_eq!(req_id, stranger_ep.id());
    assert_eq!(req_name.as_deref(), Some("Stranger"));

    // Verify stranger never receives our PeerHello before closure.
    let reply = tokio::time::timeout(Duration::from_secs(5), read_control_msg(&mut cr))
        .await
        .expect("stranger stream should close promptly");
    assert!(
        !matches!(reply, Ok(Some(ControlMessage::Hello(_)))),
        "must not leak local PeerHello to unknown peer"
    );

    stranger_ep.close().await;
    node_a.shutdown().await;
}

#[tokio::test]
async fn invite_verifier_promotes_unknown_peer_on_first_connection_and_rejects_replay() {
    let key_a = SecretKey::generate();
    let key_b = SecretKey::generate();
    let key_c = SecretKey::generate();
    let id_a = key_a.public();
    let id_b = key_b.public();
    let id_c = key_c.public();

    let verifier = Arc::new(OneTimeTestVerifier {
        expected_token: Mutex::new(Some("one-time-secret-token".into())),
        label: Some("bob-work".into()),
    });

    let (node_a, mut rx_a) = P2pNode::spawn(P2pConfig {
        secret_key: key_a,
        peers: Vec::new(),
        blocked_peers: HashSet::new(),
        display_name: Some("Alice".into()),
        local_caps: Capabilities::default(),
        video_config: VideoConfig::default(),
        use_n0_preset: false,
        relay_mode: None,
        enable_mdns: false,
        invite_verifier: Some(verifier),
    })
    .await
    .unwrap();

    // B connects to A presenting the valid single-use invite token.
    let (node_b, mut rx_b) = P2pNode::spawn(P2pConfig {
        secret_key: key_b,
        peers: vec![PeerDialSpec::with_invite_token(id_a, "one-time-secret-token")],
        blocked_peers: HashSet::new(),
        display_name: Some("Bob".into()),
        local_caps: Capabilities::default(),
        video_config: VideoConfig::default(),
        use_n0_preset: false,
        relay_mode: None,
        enable_mdns: false,
        invite_verifier: None,
    })
    .await
    .unwrap();
    node_b.connect_addr(node_a.local_addr());

    let (redeemed_id, redeemed_label, redeemed_name) = recv_until(&mut rx_a, 10, |ev| match ev {
        NetEvent::InviteRedeemed {
            peer_id,
            label,
            display_name,
        } => Some((peer_id, label, display_name)),
        _ => None,
    })
    .await;
    assert_eq!(redeemed_id, id_b);
    assert_eq!(redeemed_label.as_deref(), Some("bob-work"));
    assert_eq!(redeemed_name.as_deref(), Some("Bob"));

    // Both A and B reach SessionReady immediately on the same connection.
    recv_until(&mut rx_a, 10, |ev| match ev {
        NetEvent::SessionReady { peer_id, .. } if peer_id == id_b => Some(()),
        _ => None,
    })
    .await;
    recv_until(&mut rx_b, 10, |ev| match ev {
        NetEvent::SessionReady { peer_id, .. } if peer_id == id_a => Some(()),
        _ => None,
    })
    .await;

    // C attempts to replay the consumed token -> treated identically to ordinary ContactRequest.
    let (node_c, _rx_c) = P2pNode::spawn(P2pConfig {
        secret_key: key_c,
        peers: vec![PeerDialSpec::with_invite_token(id_a, "one-time-secret-token")],
        blocked_peers: HashSet::new(),
        display_name: Some("ReplayCarol".into()),
        local_caps: Capabilities::default(),
        video_config: VideoConfig::default(),
        use_n0_preset: false,
        relay_mode: None,
        enable_mdns: false,
        invite_verifier: None,
    })
    .await
    .unwrap();
    node_c.connect_addr(node_a.local_addr());

    let replay_req = recv_until(&mut rx_a, 10, |ev| match ev {
        NetEvent::ContactRequest {
            peer_id,
            display_name,
        } if peer_id == id_c => Some(display_name),
        NetEvent::InviteRedeemed { peer_id, .. } if peer_id == id_c => {
            panic!("consumed invite token must never be redeemed twice")
        }
        _ => None,
    })
    .await;
    assert_eq!(replay_req.as_deref(), Some("ReplayCarol"));

    // Dynamically blocking B terminates B's live session and drops reconnects.
    node_a.block_peer(id_b);
    recv_until(&mut rx_a, 10, |ev| match ev {
        NetEvent::ConnStateChanged {
            peer_id,
            state: ConnState::Offline,
        } if peer_id == id_b => Some(()),
        _ => None,
    })
    .await;

    node_c.shutdown().await;
    node_b.shutdown().await;
    node_a.shutdown().await;
}

#[tokio::test]
async fn unpaired_dial_backoff_does_not_spin() {
    let key_a = SecretKey::generate();
    let key_b = SecretKey::generate();
    let id_a = key_a.public();

    let (node_a, mut rx_a) = P2pNode::spawn(P2pConfig {
        secret_key: key_a,
        peers: Vec::new(),
        blocked_peers: HashSet::new(),
        display_name: None,
        local_caps: Capabilities::default(),
        video_config: VideoConfig::default(),
        use_n0_preset: false,
        relay_mode: None,
        enable_mdns: false,
        invite_verifier: None,
    })
    .await
    .unwrap();

    let (node_b, _rx_b) = P2pNode::spawn(P2pConfig {
        secret_key: key_b,
        peers: vec![PeerDialSpec::new(id_a)],
        blocked_peers: HashSet::new(),
        display_name: None,
        local_caps: Capabilities::default(),
        video_config: VideoConfig::default(),
        use_n0_preset: false,
        relay_mode: None,
        enable_mdns: false,
        invite_verifier: None,
    })
    .await
    .unwrap();

    node_b.connect_addr(node_a.local_addr());

    // Wait for the first ContactRequest before starting the bounded-retry window so slow CI
    // hosts cannot flake with 0 attempts.
    recv_until(&mut rx_a, 5, |ev| match ev {
        NetEvent::ContactRequest { .. } => Some(()),
        _ => None,
    })
    .await;

    let mut extra_attempts = 0usize;
    let deadline = tokio::time::Instant::now() + Duration::from_millis(1600);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(100), rx_a.recv()).await {
            Ok(Some(NetEvent::ContactRequest { .. })) => extra_attempts += 1,
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(_) => {}
        }
    }

    assert!(
        extra_attempts <= 3,
        "expected at most 3 throttled follow-up attempts in 1.6s, got {extra_attempts}"
    );

    node_b.shutdown().await;
    node_a.shutdown().await;
}

#[tokio::test]
async fn real_shared_invite_store_one_step_p2p_auto_accept_and_replay_rejection() {
    use gander_core::invite::{DEFAULT_INVITE_TTL_SECS, SharedInviteStore, decode_invite_uri};

    let tmp = TempDir::new().unwrap();
    let paths_a = AppPaths::from_roots(
        tmp.path().join("a/cfg"),
        tmp.path().join("a/data"),
        tmp.path().join("a/run"),
    );

    let key_a = SecretKey::generate();
    let key_b = SecretKey::generate();
    let key_c = SecretKey::generate();
    let id_a = key_a.public();
    let id_b = key_b.public();
    let id_c = key_c.public();

    // Node A uses the real disk-backed BLAKE3 SharedInviteStore.
    let store_a = SharedInviteStore::load_or_init(&paths_a).unwrap();
    let (_pending, uri) = store_a
        .create_invite(id_a, Some("Alice"), Some("bob"), DEFAULT_INVITE_TTL_SECS)
        .unwrap();
    let parsed = decode_invite_uri(&uri).unwrap();
    assert_eq!(parsed.peer_id, id_a);

    let (node_a, mut rx_a) = P2pNode::spawn(P2pConfig {
        secret_key: key_a,
        peers: Vec::new(),
        blocked_peers: HashSet::new(),
        display_name: Some("Alice".into()),
        local_caps: Capabilities::default(),
        video_config: VideoConfig::default(),
        use_n0_preset: false,
        relay_mode: None,
        enable_mdns: false,
        invite_verifier: Some(Arc::new(store_a.clone())),
    })
    .await
    .unwrap();

    // Node B decodes the gander://invite/... URI and connects to A in one step.
    let (node_b, mut rx_b) = P2pNode::spawn(P2pConfig {
        secret_key: key_b,
        peers: vec![PeerDialSpec::with_invite_token(parsed.peer_id, parsed.token.clone())],
        blocked_peers: HashSet::new(),
        display_name: Some("Bob".into()),
        local_caps: Capabilities::default(),
        video_config: VideoConfig::default(),
        use_n0_preset: false,
        relay_mode: None,
        enable_mdns: false,
        invite_verifier: None,
    })
    .await
    .unwrap();
    node_b.connect_addr(node_a.local_addr());

    let (redeemed_id, label) = recv_until(&mut rx_a, 10, |ev| match ev {
        NetEvent::InviteRedeemed { peer_id, label, .. } => Some((peer_id, label)),
        _ => None,
    })
    .await;
    assert_eq!(redeemed_id, id_b);
    assert_eq!(label.as_deref(), Some("bob"));
    assert!(store_a.active_invites().unwrap().is_empty());

    recv_until(&mut rx_b, 10, |ev| match ev {
        NetEvent::SessionReady {
            peer_id,
            display_name,
            ..
        } if peer_id == id_a => {
            assert_eq!(display_name.as_deref(), Some("Alice"));
            Some(())
        }
        _ => None,
    })
    .await;

    // Node C replays the exact same invite URI -> rejected cleanly as ContactRequest.
    let (node_c, _rx_c) = P2pNode::spawn(P2pConfig {
        secret_key: key_c,
        peers: vec![PeerDialSpec::with_invite_token(parsed.peer_id, parsed.token)],
        blocked_peers: HashSet::new(),
        display_name: Some("Attacker".into()),
        local_caps: Capabilities::default(),
        video_config: VideoConfig::default(),
        use_n0_preset: false,
        relay_mode: None,
        enable_mdns: false,
        invite_verifier: None,
    })
    .await
    .unwrap();
    node_c.connect_addr(node_a.local_addr());

    recv_until(&mut rx_a, 10, |ev| match ev {
        NetEvent::ContactRequest { peer_id, .. } if peer_id == id_c => Some(()),
        NetEvent::InviteRedeemed { peer_id, .. } if peer_id == id_c => {
            panic!("single-use invite must never be redeemed twice")
        }
        _ => None,
    })
    .await;

    node_c.shutdown().await;
    node_b.shutdown().await;
    node_a.shutdown().await;
}

#[tokio::test]
async fn malformed_unknown_peer_does_not_emit_contact_request() {
    let key_a = SecretKey::generate();
    let (node_a, mut rx_a) = P2pNode::spawn(P2pConfig {
        secret_key: key_a,
        peers: Vec::new(),
        blocked_peers: HashSet::new(),
        display_name: Some("Alice".into()),
        local_caps: Capabilities::default(),
        video_config: VideoConfig::default(),
        use_n0_preset: false,
        relay_mode: None,
        enable_mdns: false,
        invite_verifier: None,
    })
    .await
    .unwrap();

    // Unknown peer connects and sends invalid stream tag instead of PeerHello.
    let scanner_ep = Endpoint::builder(presets::Minimal)
        .secret_key(SecretKey::generate())
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await
        .unwrap();
    let conn = scanner_ep.connect(node_a.local_addr(), ALPN).await.unwrap();
    let (mut send, _recv) = conn.open_bi().await.unwrap();
    let _ = send.write_all(&[0xff, 0x00, 0x00]).await;
    let _ = send.finish();

    // Connection should be rejected cleanly without emitting a spurious ContactRequest.
    assert!(
        tokio::time::timeout(Duration::from_secs(3), conn.closed())
            .await
            .is_ok()
    );
    let unexpected = tokio::time::timeout(Duration::from_millis(250), rx_a.recv()).await;
    assert!(
        !matches!(unexpected, Ok(Some(NetEvent::ContactRequest { .. }))),
        "malformed unknown peer must not generate ContactRequest, got {unexpected:?}"
    );

    scanner_ep.close().await;
    node_a.shutdown().await;
}

#[tokio::test]
async fn bounded_video_sink_drops_overflow_and_preserves_chat() {
    let key_a = SecretKey::generate();
    let key_b = SecretKey::generate();
    let id_a = key_a.public();
    let id_b = key_b.public();

    let (node_a, mut rx_a) = P2pNode::spawn(P2pConfig {
        secret_key: key_a,
        peers: vec![PeerDialSpec::new(id_b)],
        blocked_peers: HashSet::new(),
        display_name: Some("Alice".into()),
        local_caps: Capabilities::default(),
        video_config: VideoConfig::default(),
        use_n0_preset: false,
        relay_mode: None,
        enable_mdns: false,
        invite_verifier: None,
    })
    .await
    .unwrap();

    let (node_b, mut rx_b) = P2pNode::spawn(P2pConfig {
        secret_key: key_b,
        peers: vec![PeerDialSpec::new(id_a)],
        blocked_peers: HashSet::new(),
        display_name: Some("Bob".into()),
        local_caps: Capabilities::default(),
        video_config: VideoConfig::default(),
        use_n0_preset: false,
        relay_mode: None,
        enable_mdns: false,
        invite_verifier: None,
    })
    .await
    .unwrap();

    // Attach a capacity-1 bounded video sink on B and do not drain it yet.
    let (vid_tx, mut vid_rx) = tokio::sync::mpsc::channel(1);
    node_b.set_video_sink(vid_tx);
    node_a.connect_addr(node_b.local_addr());

    recv_until(&mut rx_a, 10, |ev| match ev {
        NetEvent::SessionReady { peer_id, .. } if peer_id == id_b => Some(()),
        _ => None,
    })
    .await;
    recv_until(&mut rx_b, 10, |ev| match ev {
        NetEvent::SessionReady { peer_id, .. } if peer_id == id_a => Some(()),
        _ => None,
    })
    .await;

    // Send 8 frames from A -> B; capacity-1 sink must drop overflow and latch rx_needs_keyframe.
    for i in 0..8u64 {
        let payload = Bytes::from(vec![(i as u8).wrapping_add(1); 4096]);
        let _ = node_a
            .send_video_frame(id_b, i * 33_000_000, if i == 0 { 1 } else { 0 }, payload)
            .await;
    }

    // Chat message on STREAM_CONTROL must still arrive promptly despite full video sink.
    let msg_id = Uuid::now_v7();
    node_a
        .send_chat(id_b, msg_id, 1_700_000_123, "still responsive".into())
        .unwrap();
    let got_body = recv_until(&mut rx_b, 10, |ev| match ev {
        NetEvent::IncomingChat {
            peer_id, id, body, ..
        } if peer_id == id_a && id == msg_id => Some(body),
        NetEvent::IncomingVideoFrame { .. } => {
            panic!("video frames should route to bounded video_sink, not NetEvent")
        }
        _ => None,
    })
    .await;
    assert_eq!(got_body, "still responsive");

    // Wait briefly for all 8 video frames to hit B's full sink.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while node_b.stats(id_a).rx_ipc_dropped == 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        node_b.stats(id_a).rx_ipc_dropped > 0,
        "expected bounded video sink overflow to record rx_ipc_dropped"
    );
    assert!(
        node_b.take_rx_needs_keyframe(id_a),
        "expected bounded video sink overflow to latch rx_needs_keyframe"
    );
    assert!(vid_rx.try_recv().is_ok());

    node_b.shutdown().await;
    node_a.shutdown().await;
}

#[tokio::test]
async fn clean_video_stream_eof_keeps_control_session_alive() {
    use gander_core::protocol::{
        ControlMessage, PeerHello, STREAM_CONTROL, STREAM_VIDEO, read_control_msg,
        write_control_msg,
    };

    let key_a = SecretKey::generate();
    let key_raw = SecretKey::generate();
    let id_raw = key_raw.public();

    let (node_a, mut rx_a) = P2pNode::spawn(P2pConfig {
        secret_key: key_a,
        peers: vec![PeerDialSpec::new(id_raw)],
        blocked_peers: HashSet::new(),
        display_name: Some("Alice".into()),
        local_caps: Capabilities::default(),
        video_config: VideoConfig::default(),
        use_n0_preset: false,
        relay_mode: None,
        enable_mdns: false,
        invite_verifier: None,
    })
    .await
    .unwrap();

    let raw_ep = Endpoint::builder(presets::Minimal)
        .secret_key(key_raw)
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await
        .unwrap();
    let conn = raw_ep.connect(node_a.local_addr(), ALPN).await.unwrap();

    // Perform standard control + video stream handshake as initiator.
    let (mut cs, mut cr) = conn.open_bi().await.unwrap();
    cs.write_all(&[STREAM_CONTROL]).await.unwrap();
    write_control_msg(
        &mut cs,
        &ControlMessage::Hello(PeerHello {
            caps: Capabilities::default(),
            display_name: Some("RawPeer".into()),
            invite_token: None,
        }),
    )
    .await
    .unwrap();
    let _ = read_control_msg(&mut cr).await.unwrap();

    let (mut vs, _vr) = conn.open_bi().await.unwrap();
    vs.write_all(&[STREAM_VIDEO]).await.unwrap();
    vs.flush().await.unwrap();

    recv_until(&mut rx_a, 10, |ev| match ev {
        NetEvent::SessionReady { peer_id, .. } if peer_id == id_raw => Some(()),
        _ => None,
    })
    .await;

    // Cleanly finish STREAM_VIDEO and verify STREAM_CONTROL stays alive.
    vs.finish().unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    let msg_id = Uuid::now_v7();
    write_control_msg(
        &mut cs,
        &ControlMessage::ChatMsg {
            id: msg_id,
            ts: 1_700_000_555,
            body: "chat survives video EOF".into(),
        },
    )
    .await
    .unwrap();

    let body = recv_until(&mut rx_a, 10, |ev| match ev {
        NetEvent::IncomingChat {
            peer_id, id, body, ..
        } if peer_id == id_raw && id == msg_id => Some(body),
        NetEvent::ConnStateChanged {
            peer_id,
            state: ConnState::Offline,
        } if peer_id == id_raw => {
            panic!("clean STREAM_VIDEO EOF must not tear down the control session")
        }
        _ => None,
    })
    .await;
    assert_eq!(body, "chat survives video EOF");

    raw_ep.close().await;
    node_a.shutdown().await;
}

#[tokio::test]
async fn inbound_connection_cancels_dial_backoff_and_reaches_session_ready() {
    let key_a = SecretKey::generate();
    let key_b = SecretKey::generate();
    let id_a = key_a.public();
    let id_b = key_b.public();

    // Start A dialing B with an unreachable dummy hint so A enters active dial/backoff.
    let (node_a, mut rx_a) = P2pNode::spawn(P2pConfig {
        secret_key: key_a,
        peers: vec![PeerDialSpec::new(id_b)],
        blocked_peers: HashSet::new(),
        display_name: Some("Alice".into()),
        local_caps: Capabilities::default(),
        video_config: VideoConfig::default(),
        use_n0_preset: false,
        relay_mode: None,
        enable_mdns: false,
        invite_verifier: None,
    })
    .await
    .unwrap();

    // Let A start its outbound dial attempt (which would stall up to 10s without cancellation).
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Now B comes online and dials A inbound.
    let (node_b, mut rx_b) = P2pNode::spawn(P2pConfig {
        secret_key: key_b,
        peers: vec![PeerDialSpec::new(id_a)],
        blocked_peers: HashSet::new(),
        display_name: Some("Bob".into()),
        local_caps: Capabilities::default(),
        video_config: VideoConfig::default(),
        use_n0_preset: false,
        relay_mode: None,
        enable_mdns: false,
        invite_verifier: None,
    })
    .await
    .unwrap();
    node_b.connect_addr(node_a.local_addr());

    // Both sides should settle into SessionReady quickly without A's stale dial interrupting.
    recv_until(&mut rx_a, 5, |ev| match ev {
        NetEvent::SessionReady { peer_id, .. } if peer_id == id_b => Some(()),
        _ => None,
    })
    .await;
    recv_until(&mut rx_b, 5, |ev| match ev {
        NetEvent::SessionReady { peer_id, .. } if peer_id == id_a => Some(()),
        _ => None,
    })
    .await;

    // Verify the session stays healthy (not torn down by a lingering dialer attempt).
    let msg_id = Uuid::now_v7();
    node_b
        .send_chat(id_a, msg_id, 1_700_000_777, "inbound ok".into())
        .unwrap();
    let got = recv_until(&mut rx_a, 5, |ev| match ev {
        NetEvent::IncomingChat {
            peer_id, id, body, ..
        } if peer_id == id_b && id == msg_id => Some(body),
        _ => None,
    })
    .await;
    assert_eq!(got, "inbound ok");

    node_b.shutdown().await;
    node_a.shutdown().await;

    // After shutdown, control sends must report an error rather than silently returning Ok(()).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while node_a.send_stop_share(id_b).is_ok() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        node_a.send_stop_share(id_b).is_err(),
        "send_* should return Err after P2pNode shutdown"
    );
}

#[tokio::test]
async fn unblock_and_remove_readd_peer_lifecycle() {
    let key_a = SecretKey::generate();
    let key_b = SecretKey::generate();
    let id_a = key_a.public();
    let id_b = key_b.public();

    let mut blocked = HashSet::new();
    blocked.insert(id_b);

    let (node_a, mut rx_a) = P2pNode::spawn(P2pConfig {
        secret_key: key_a,
        peers: Vec::new(),
        blocked_peers: blocked,
        display_name: Some("Alice".into()),
        local_caps: Capabilities::default(),
        video_config: VideoConfig::default(),
        use_n0_preset: false,
        relay_mode: None,
        enable_mdns: false,
        invite_verifier: None,
    })
    .await
    .unwrap();

    let (node_b, mut rx_b) = P2pNode::spawn(P2pConfig {
        secret_key: key_b,
        peers: vec![PeerDialSpec::new(id_a)],
        blocked_peers: HashSet::new(),
        display_name: Some("Bob".into()),
        local_caps: Capabilities::default(),
        video_config: VideoConfig::default(),
        use_n0_preset: false,
        relay_mode: None,
        enable_mdns: false,
        invite_verifier: None,
    })
    .await
    .unwrap();
    node_b.connect_addr(node_a.local_addr());

    // 1. Blocked peer triggers BlockedAttempt.
    let blocked_seen = recv_until(&mut rx_a, 10, |ev| match ev {
        NetEvent::BlockedAttempt(id) if id == id_b => Some(id),
        _ => None,
    })
    .await;
    assert_eq!(blocked_seen, id_b);

    // 2. Unblock + add peer -> SessionReady on both sides.
    node_a.unblock_peer(id_b);
    node_a.add_peer(id_b, None);
    node_a.connect_addr(node_b.local_addr());

    recv_until(&mut rx_a, 10, |ev| match ev {
        NetEvent::SessionReady { peer_id, .. } if peer_id == id_b => Some(()),
        _ => None,
    })
    .await;
    recv_until(&mut rx_b, 10, |ev| match ev {
        NetEvent::SessionReady { peer_id, .. } if peer_id == id_a => Some(()),
        _ => None,
    })
    .await;

    // 3. Remove peer -> drops session to Offline.
    node_a.remove_peer(id_b);
    recv_until(&mut rx_a, 10, |ev| match ev {
        NetEvent::ConnStateChanged {
            peer_id,
            state: ConnState::Offline,
        } if peer_id == id_b => Some(()),
        _ => None,
    })
    .await;

    // 4. Re-add peer -> reconnects cleanly to SessionReady.
    node_a.add_peer(id_b, None);
    node_a.connect_addr(node_b.local_addr());
    recv_until(&mut rx_a, 10, |ev| match ev {
        NetEvent::SessionReady { peer_id, .. } if peer_id == id_b => Some(()),
        _ => None,
    })
    .await;

    node_b.shutdown().await;
    node_a.shutdown().await;
}

#[tokio::test]
async fn oversized_unknown_peer_hello_rejected_without_contact_request() {
    let key_a = SecretKey::generate();

    let (node_a, mut rx_a) = P2pNode::spawn(P2pConfig {
        secret_key: key_a,
        peers: Vec::new(),
        blocked_peers: HashSet::new(),
        display_name: Some("Alice".into()),
        local_caps: Capabilities::default(),
        video_config: VideoConfig::default(),
        use_n0_preset: false,
        relay_mode: None,
        enable_mdns: false,
        invite_verifier: None,
    })
    .await
    .unwrap();

    let rogue_ep = Endpoint::builder(presets::Minimal)
        .secret_key(SecretKey::generate())
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await
        .unwrap();
    let conn = rogue_ep.connect(node_a.local_addr(), ALPN).await.unwrap();
    let (mut cs, _cr) = conn.open_bi().await.unwrap();
    cs.write_all(&[STREAM_CONTROL]).await.unwrap();
    // Write a control frame header declaring payload > MAX_UNAUTH_HELLO_LEN (tag 0x01 = Hello).
    let oversized_len = (MAX_UNAUTH_HELLO_LEN + 1) as u32;
    let mut header = [0u8; 5];
    header[0] = 0x01;
    header[1..5].copy_from_slice(&oversized_len.to_be_bytes());
    cs.write_all(&header).await.unwrap();
    let _ = cs.flush().await;

    // Node A must close the connection promptly without emitting a ContactRequest.
    assert!(
        tokio::time::timeout(Duration::from_secs(5), conn.closed())
            .await
            .is_ok(),
        "oversized unknown-peer PeerHello should close connection promptly"
    );

    let unexpected = tokio::time::timeout(Duration::from_millis(250), rx_a.recv()).await;
    assert!(
        !matches!(unexpected, Ok(Some(NetEvent::ContactRequest { .. }))),
        "oversized unknown-peer PeerHello must not emit ContactRequest"
    );

    rogue_ep.close().await;
    node_a.shutdown().await;
}

#[tokio::test]
async fn rx_codec_failed_and_share_tuning_control_messages_deliver() {
    let key_a = SecretKey::generate();
    let key_b = SecretKey::generate();
    let id_a = key_a.public();
    let id_b = key_b.public();

    let (node_a, mut rx_a) = P2pNode::spawn(P2pConfig {
        secret_key: key_a,
        peers: vec![PeerDialSpec::new(id_b)],
        blocked_peers: HashSet::new(),
        display_name: Some("Alice".into()),
        local_caps: Capabilities::default(),
        video_config: VideoConfig::default(),
        use_n0_preset: false,
        relay_mode: None,
        enable_mdns: false,
        invite_verifier: None,
    })
    .await
    .unwrap();

    let (node_b, mut rx_b) = P2pNode::spawn(P2pConfig {
        secret_key: key_b,
        peers: vec![PeerDialSpec::new(id_a)],
        blocked_peers: HashSet::new(),
        display_name: Some("Bob".into()),
        local_caps: Capabilities::default(),
        video_config: VideoConfig::default(),
        use_n0_preset: false,
        relay_mode: None,
        enable_mdns: false,
        invite_verifier: None,
    })
    .await
    .unwrap();

    node_a.connect_addr(node_b.local_addr());
    node_b.connect_addr(node_a.local_addr());

    recv_until(&mut rx_a, 10, |ev| match ev {
        NetEvent::SessionReady { peer_id, .. } if peer_id == id_b => Some(()),
        _ => None,
    })
    .await;
    recv_until(&mut rx_b, 10, |ev| match ev {
        NetEvent::SessionReady { peer_id, .. } if peer_id == id_a => Some(()),
        _ => None,
    })
    .await;

    let failed_choice = CodecChoice::hw(Codec::Hevc);
    node_b.send_rx_codec_failed(id_a, failed_choice).unwrap();
    let failed_codec = recv_until(&mut rx_a, 10, |ev| match ev {
        NetEvent::PeerRxCodecFailed { peer_id, codec } if peer_id == id_b => Some(codec),
        _ => None,
    })
    .await;
    assert_eq!(failed_codec, failed_choice);

    node_b
        .send_share_tuning(id_a, Some(QualityPreset::High), Some(60))
        .unwrap();
    let tuning = recv_until(&mut rx_a, 10, |ev| match ev {
        NetEvent::PeerRequestedTuning {
            peer_id,
            quality,
            fps,
        } if peer_id == id_b => Some((quality, fps)),
        _ => None,
    })
    .await;
    assert_eq!(tuning, (Some(QualityPreset::High), Some(60)));

    node_b.shutdown().await;
    node_a.shutdown().await;
}
