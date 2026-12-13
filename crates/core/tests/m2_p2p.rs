use bytes::Bytes;
use gander_core::codec::{Capabilities, Codec, CodecChoice};
use gander_core::config::VideoConfig;
use gander_core::net::{ConnState, NetEvent, P2pConfig, P2pNode, frame_flags};
use gander_core::protocol::ALPN;
use gander_core::storage::ChatStore;
use iroh::endpoint::presets;
use iroh::{Endpoint, SecretKey};
use std::time::Duration;
use tempfile::TempDir;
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

#[tokio::test]
async fn p2p_loopback_handshake_outbox_and_video_transport() {
    let tmp = TempDir::new().unwrap();
    let mut store_a = ChatStore::open(tmp.path().join("a_history.jsonl")).unwrap();
    let mut store_b = ChatStore::open(tmp.path().join("b_history.jsonl")).unwrap();

    // Queue two offline messages on Peer A before any network connection exists.
    let m1 = store_a.append_outgoing("queued offline 1").unwrap();
    let m2 = store_a.append_outgoing("queued offline 2").unwrap();
    assert_eq!(store_a.outbox_len(), 2);

    let key_a = SecretKey::generate();
    let key_b = SecretKey::generate();
    let id_a = key_a.public();
    let id_b = key_b.public();

    // Simulate Intel (A) <-> Mac M3+ (B).
    let caps_intel = Capabilities {
        hw_encoders: vec![Codec::Av1, Codec::Hevc, Codec::H264],
        hw_decoders: vec![Codec::Av1, Codec::Hevc, Codec::H264],
        sw_encoders: vec![Codec::H264],
        sw_decoders: vec![Codec::H264],
    };
    let caps_mac_m3 = Capabilities {
        hw_encoders: vec![Codec::Hevc, Codec::H264],
        hw_decoders: vec![Codec::Av1, Codec::Hevc, Codec::H264],
        sw_encoders: vec![Codec::H264],
        sw_decoders: vec![Codec::H264],
    };

    let (node_a, mut rx_a) = P2pNode::spawn(P2pConfig {
        secret_key: key_a,
        peer_id: Some(id_b),
        local_caps: caps_intel,
        video_config: VideoConfig::default(),
        use_n0_preset: false,
        relay_mode: None,
        enable_mdns: false,
    })
    .await
    .unwrap();

    let (node_b, mut rx_b) = P2pNode::spawn(P2pConfig {
        secret_key: key_b,
        peer_id: Some(id_a),
        local_caps: caps_mac_m3,
        video_config: VideoConfig::default(),
        use_n0_preset: false,
        relay_mode: None,
        enable_mdns: false,
    })
    .await
    .unwrap();

    // Give both sides direct loopback hints to also exercise simultaneous-dial tie-breaking.
    node_a.connect_addr(node_b.local_addr());
    node_b.connect_addr(node_a.local_addr());

    // 1. Both peers reach SessionReady with symmetric directional codecs.
    let codecs_a = recv_until(&mut rx_a, 10, |ev| match ev {
        NetEvent::SessionReady(c) => Some(c),
        _ => None,
    })
    .await;
    let codecs_b = recv_until(&mut rx_b, 10, |ev| match ev {
        NetEvent::SessionReady(c) => Some(c),
        _ => None,
    })
    .await;

    assert_eq!(codecs_a.status_label(), "TX: AV1-HW | RX: HEVC-HW");
    assert_eq!(codecs_b.status_label(), "TX: HEVC-HW | RX: AV1-HW");

    // 2. Peer A flushes its pending Outbox -> Peer B deduplicates & replies with Ack -> A drains Outbox.
    for pending in store_a.pending_outbox() {
        node_a
            .send_chat(pending.id, pending.ts, pending.body)
            .unwrap();
    }

    for expected_body in ["queued offline 1", "queued offline 2"] {
        let (id, ts, body) = recv_until(&mut rx_b, 10, |ev| match ev {
            NetEvent::IncomingChat { id, ts, body } => Some((id, ts, body)),
            _ => None,
        })
        .await;
        assert_eq!(body, expected_body);
        let (is_new, ack_ts) = store_b.receive_incoming(id, ts, body).unwrap();
        assert!(is_new);
        node_b.send_ack(id, ack_ts).unwrap();
    }

    // Wait for both Acks on Peer A.
    for _ in 0..2 {
        let (ack_id, ack_ts) = recv_until(&mut rx_a, 10, |ev| match ev {
            NetEvent::AckReceived { id, ts } => Some((id, ts)),
            _ => None,
        })
        .await;
        assert!(store_a.mark_acked(ack_id, ack_ts).unwrap());
    }
    assert_eq!(store_a.outbox_len(), 0);
    assert!(store_a.messages().iter().all(|m| m.acked));
    assert_eq!(store_b.messages().len(), 2);
    assert_eq!(store_b.messages()[0].id, m1.id);
    assert_eq!(store_b.messages()[1].id, m2.id);

    // 3. Video signaling + hybrid datagram (small frame) & stream (large keyframe) transport + stats.
    node_a
        .send_start_share(CodecChoice::hw(Codec::Av1), 60, 1920, 1080)
        .unwrap();
    let started = recv_until(&mut rx_b, 10, |ev| match ev {
        NetEvent::PeerStartedShare {
            codec,
            fps,
            width,
            height,
        } => Some((codec, fps, width, height)),
        _ => None,
    })
    .await;
    assert_eq!(started, (CodecChoice::hw(Codec::Av1), 60, 1920, 1080));

    let large_keyframe = Bytes::from(vec![0xABu8; 64 * 1024]); // 64 KiB -> forces video stream
    let small_delta = Bytes::from(vec![0xCDu8; 180]); // 180 B -> uses QUIC datagram if supported

    node_a
        .send_video_frame(1_000_000, frame_flags(true), large_keyframe.clone())
        .await;
    node_a
        .send_video_frame(17_666_666, frame_flags(false), small_delta.clone())
        .await;

    let mut received_frames = Vec::new();
    for _ in 0..2 {
        let f = recv_until(&mut rx_b, 10, |ev| match ev {
            NetEvent::IncomingVideoFrame(f) => Some(f),
            _ => None,
        })
        .await;
        received_frames.push(f);
    }

    assert!(received_frames.iter().any(|f| f.is_keyframe() && f.data == large_keyframe));
    assert!(received_frames.iter().any(|f| !f.is_keyframe() && f.data == small_delta));

    // Verify stats recorded both stream and (when supported) datagram transfers.
    let stats_a = node_a.stats();
    let stats_b = node_b.stats();
    assert_eq!(stats_a.frames_tx_stream + stats_a.frames_tx_datagram, 2);
    assert_eq!(stats_b.frames_rx_stream + stats_b.frames_rx_datagram, 2);
    assert!(stats_a.frames_tx_stream >= 1);
    assert!(stats_b.frames_rx_stream >= 1);
    if stats_a.max_datagram_size.is_some_and(|m| m >= 200) {
        assert_eq!(stats_a.frames_tx_datagram, 1);
        assert_eq!(stats_b.frames_rx_datagram, 1);
    }
    assert!(stats_a.bytes_tx > 64 * 1024);
    assert!(stats_b.bytes_rx > 64 * 1024);

    // Keyframe request & stop share control round-trip.
    node_b.send_request_keyframe().unwrap();
    recv_until(&mut rx_a, 10, |ev| match ev {
        NetEvent::KeyframeRequested => Some(()),
        _ => None,
    })
    .await;

    node_a.send_stop_share().unwrap();
    recv_until(&mut rx_b, 10, |ev| match ev {
        NetEvent::PeerStoppedShare => Some(()),
        _ => None,
    })
    .await;

    node_a.shutdown().await;
    node_b.shutdown().await;
}

#[tokio::test]
async fn unauthorized_peer_is_rejected_immediately() {
    let key_a = SecretKey::generate();
    let allowed_peer = SecretKey::generate().public();

    let (node_a, mut rx_a) = P2pNode::spawn(P2pConfig {
        secret_key: key_a,
        peer_id: Some(allowed_peer),
        local_caps: Capabilities::default(),
        video_config: VideoConfig::default(),
        use_n0_preset: false,
        relay_mode: None,
        enable_mdns: false,
    })
    .await
    .unwrap();

    // Attacker / wrong peer with a different SecretKey dials Peer A directly.
    let rogue_ep = Endpoint::builder(presets::Minimal)
        .secret_key(SecretKey::generate())
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await
        .unwrap();

    let conn = rogue_ep.connect(node_a.local_addr(), ALPN).await.unwrap();

    // Peer A must close the connection immediately and emit UnauthorizedAttempt (never SessionReady).
    let rejected_id = recv_until(&mut rx_a, 10, |ev| match ev {
        NetEvent::UnauthorizedAttempt(id) => Some(id),
        NetEvent::SessionReady(_) => panic!("unauthorized peer must never reach SessionReady"),
        NetEvent::ConnStateChanged(ConnState::DirectP2p) => {
            panic!("unauthorized peer must never mark connection active")
        }
        _ => None,
    })
    .await;
    assert_eq!(rejected_id, rogue_ep.id());

    // Verify the rogue client observes connection closure.
    let close_err = tokio::time::timeout(Duration::from_secs(5), conn.closed())
        .await
        .expect("rogue connection should be closed promptly");
    assert!(!close_err.to_string().is_empty());

    rogue_ep.close().await;
    node_a.shutdown().await;
}

#[tokio::test]
async fn unpaired_dial_backoff_does_not_spin() {
    let key_a = SecretKey::generate();
    let key_b = SecretKey::generate();
    let id_a = key_a.public();

    // Peer A has no peer configured yet (`None`), while Peer B keeps trying to dial Peer A.
    let (node_a, mut rx_a) = P2pNode::spawn(P2pConfig {
        secret_key: key_a,
        peer_id: None,
        local_caps: Capabilities::default(),
        video_config: VideoConfig::default(),
        use_n0_preset: false,
        relay_mode: None,
        enable_mdns: false,
    })
    .await
    .unwrap();

    let (node_b, _rx_b) = P2pNode::spawn(P2pConfig {
        secret_key: key_b,
        peer_id: Some(id_a),
        local_caps: Capabilities::default(),
        video_config: VideoConfig::default(),
        use_n0_preset: false,
        relay_mode: None,
        enable_mdns: false,
    })
    .await
    .unwrap();

    node_b.connect_addr(node_a.local_addr());

    // Collect UnauthorizedAttempt events over 1.6s: with 500ms -> 1s -> 2s backoff,
    // Peer B must not spin (should see 1..=3 attempts, never dozens).
    let mut attempts = 0usize;
    let deadline = tokio::time::Instant::now() + Duration::from_millis(1600);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(100), rx_a.recv()).await {
            Ok(Some(NetEvent::UnauthorizedAttempt(_))) => attempts += 1,
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(_) => {}
        }
    }

    assert!(
        (1..=3).contains(&attempts),
        "expected 1..=3 throttled attempts in 1.6s, got {attempts}"
    );

    node_b.shutdown().await;
    node_a.shutdown().await;
}
