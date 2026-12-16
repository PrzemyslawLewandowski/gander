use bytes::Bytes;
use gander_core::bitrate::{
    BitrateInput, QualityPreset, TransportPath, compute_bitrate, gop_size_for_fps,
};
use gander_core::codec::{
    Capabilities, Codec, CodecChoice, NegotiatedCodecs, missing_hw_warning, negotiate,
};
use gander_core::config::{AppConfig, ForceCodec, VideoConfig, load_or_create_secret_key};
use gander_core::ipc::{IpcMessage, StreamInfo, read_ipc_msg, write_ipc_msg};
use gander_core::paths::AppPaths;
use gander_core::protocol::{
    ControlMessage, FRAME_FLAG_KEYFRAME, VideoFrame, read_control_msg, read_video_frame,
    write_control_msg, write_video_frame,
};
use gander_core::storage::{ChatStore, Sender};
use iroh::SecretKey;
use std::io::Write;
use tempfile::TempDir;
use uuid::Uuid;

fn test_paths(tmp: &TempDir) -> AppPaths {
    AppPaths::from_roots(
        tmp.path().join("config"),
        tmp.path().join("data"),
        tmp.path().join("run"),
    )
}

#[test]
fn storage_jsonl_schema_outbox_and_dedup() {
    let tmp = TempDir::new().unwrap();
    let history = tmp.path().join("history.jsonl");

    // 1. Append two outgoing messages and verify exact JSONL format + UUIDv7.
    let (m1, m2) = {
        let mut store = ChatStore::open(&history).unwrap();
        let m1 = store.append_outgoing("hello offline").unwrap();
        let m2 = store.append_outgoing("second message").unwrap();
        assert_eq!(m1.id.get_version_num(), 7);
        assert_eq!(m2.id.get_version_num(), 7);
        assert_eq!(store.outbox_len(), 2);
        assert!(!m1.acked && !m2.acked);
        (m1, m2)
    };

    // Inspect raw JSONL lines to confirm exact schema.
    let raw = std::fs::read_to_string(&history).unwrap();
    let lines: Vec<&str> = raw.lines().collect();
    assert_eq!(lines.len(), 2);
    let v0: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(v0["type"], "msg");
    assert_eq!(v0["id"], m1.id.to_string());
    assert_eq!(v0["sender"], "me");
    assert_eq!(v0["body"], "hello offline");
    assert!(v0["ts"].is_u64());

    // 2. Reopen store -> both un-acked messages must be reconstructed into Outbox in order.
    {
        let mut store = ChatStore::open(&history).unwrap();
        assert_eq!(store.messages().len(), 2);
        let pending = store.pending_outbox();
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].id, m1.id);
        assert_eq!(pending[1].id, m2.id);

        // Ack first message.
        assert!(store.mark_acked(m1.id, 1_700_000_001).unwrap());
        assert!(!store.mark_acked(m1.id, 1_700_000_002).unwrap()); // idempotent
        assert_eq!(store.outbox_len(), 1);
        assert_eq!(store.pending_outbox()[0].id, m2.id);

        // Receive an incoming message and verify deduplication by id.
        let peer_id = Uuid::now_v7();
        let (is_new_1, _) = store
            .receive_incoming(peer_id, 1_700_000_005, "hi from peer".into())
            .unwrap();
        let (is_new_2, _) = store
            .receive_incoming(peer_id, 1_700_000_005, "hi from peer".into())
            .unwrap();
        assert!(is_new_1);
        assert!(!is_new_2);
        assert_eq!(store.messages().len(), 3);
    }

    // Check ack line format on disk.
    let raw_after = std::fs::read_to_string(&history).unwrap();
    let lines_after: Vec<&str> = raw_after.lines().collect();
    assert_eq!(lines_after.len(), 4); // 2 outgoing + 1 ack + 1 incoming
    let v_ack: serde_json::Value = serde_json::from_str(lines_after[2]).unwrap();
    assert_eq!(v_ack["type"], "ack");
    assert_eq!(v_ack["id"], m1.id.to_string());
    assert_eq!(v_ack["ts"], 1_700_000_001);

    // Append a corrupt trailing line (simulating mid-write crash) and verify recovery.
    let mut f = std::fs::OpenOptions::new().append(true).open(&history).unwrap();
    writeln!(f, "{{\"type\":\"msg\",\"broken").unwrap();
    drop(f);

    let reopened = ChatStore::open(&history).unwrap();
    assert_eq!(reopened.messages().len(), 3);
    assert!(reopened.messages()[0].acked);
    assert!(!reopened.messages()[1].acked);
    assert_eq!(reopened.messages()[2].sender, Sender::Peer);
    assert_eq!(reopened.outbox_len(), 1);
    assert_eq!(reopened.pending_outbox()[0].id, m2.id);
}

#[test]
fn directional_codec_negotiation_hw_and_sw_fallback() {
    let intel = Capabilities {
        hw_encoders: vec![Codec::Av1, Codec::Hevc, Codec::H264],
        hw_decoders: vec![Codec::Av1, Codec::Hevc, Codec::H264],
        sw_encoders: vec![Codec::H264],
        sw_decoders: vec![Codec::H264],
        ..Capabilities::default()
    };
    let mac_m3 = Capabilities {
        hw_encoders: vec![Codec::Hevc, Codec::H264],
        hw_decoders: vec![Codec::Av1, Codec::Hevc, Codec::H264],
        sw_encoders: vec![Codec::H264],
        sw_decoders: vec![Codec::H264],
        ..Capabilities::default()
    };
    let mac_m1 = Capabilities {
        hw_encoders: vec![Codec::Hevc, Codec::H264],
        hw_decoders: vec![Codec::Hevc, Codec::H264],
        sw_encoders: vec![Codec::H264],
        sw_decoders: vec![Codec::H264],
        ..Capabilities::default()
    };
    let sw_only = Capabilities {
        hw_encoders: vec![],
        hw_decoders: vec![],
        sw_encoders: vec![Codec::H264],
        sw_decoders: vec![Codec::H264],
        ..Capabilities::default()
    };

    let cfg = VideoConfig::default();

    // Intel -> Mac M3+: AV1-HW; Mac M3+ -> Intel: HEVC-HW.
    let from_intel = negotiate(&intel, &mac_m3, &cfg);
    assert_eq!(
        from_intel,
        NegotiatedCodecs {
            tx: Some(CodecChoice::hw(Codec::Av1)),
            rx: Some(CodecChoice::hw(Codec::Hevc)),
        }
    );
    assert_eq!(from_intel.status_label(), "TX: AV1-HW | RX: HEVC-HW");

    let from_mac_m3 = negotiate(&mac_m3, &intel, &cfg);
    assert_eq!(
        from_mac_m3,
        NegotiatedCodecs {
            tx: Some(CodecChoice::hw(Codec::Hevc)),
            rx: Some(CodecChoice::hw(Codec::Av1)),
        }
    );
    assert_eq!(from_mac_m3.status_label(), "TX: HEVC-HW | RX: AV1-HW");

    // Intel <-> Mac M1: HEVC-HW both ways.
    let intel_m1 = negotiate(&intel, &mac_m1, &cfg);
    assert_eq!(intel_m1.status_label(), "TX: HEVC-HW | RX: HEVC-HW");

    // Software fallback when HW missing on one end.
    let intel_sw = negotiate(&intel, &sw_only, &cfg);
    assert_eq!(intel_sw.status_label(), "TX: H264-SW | RX: H264-SW");

    // Software fallback disabled -> NONE.
    let no_sw_cfg = VideoConfig {
        allow_sw_fallback: false,
        ..VideoConfig::default()
    };
    let intel_sw_disabled = negotiate(&intel, &sw_only, &no_sw_cfg);
    assert_eq!(intel_sw_disabled.status_label(), "TX: NONE | RX: NONE");

    // Force SW H264 for benchmarking even when HW is present.
    let force_sw = VideoConfig {
        force_codec: ForceCodec::H264Sw,
        ..VideoConfig::default()
    };
    let forced = negotiate(&intel, &mac_m3, &force_sw);
    assert_eq!(forced.status_label(), "TX: H264-SW | RX: H264-SW");

    // Missing HW warning checks.
    assert!(missing_hw_warning(&intel).is_none());
    let warn = missing_hw_warning(&sw_only).expect("should warn when HW missing");
    assert!(warn.contains("WARNING"));
    assert!(warn.contains("Software H.264 fallback"));
}

#[test]
fn config_and_secret_key_persistence() {
    let tmp = TempDir::new().unwrap();
    let paths = test_paths(&tmp);

    // Secret key generated & persisted with stable EndpointId.
    let k1 = load_or_create_secret_key(&paths).unwrap();
    let k2 = load_or_create_secret_key(&paths).unwrap();
    assert_eq!(k1.public(), k2.public());

    // Also supports raw 32-byte secret.key files.
    let raw_key = SecretKey::generate();
    std::fs::write(paths.secret_key_path(), raw_key.to_bytes()).unwrap();
    let loaded_raw = load_or_create_secret_key(&paths).unwrap();
    assert_eq!(raw_key.public(), loaded_raw.public());

    // Config template initialized, peer set, and reloaded.
    let mut cfg = AppConfig::load_or_init(&paths).unwrap();
    assert!(cfg.peer_id().unwrap().is_none());
    assert_eq!(cfg.video.fps, 30);
    assert_eq!(cfg.video.sw_fps, 24);
    assert!(cfg.video.allow_sw_fallback);

    let peer = SecretKey::generate().public();
    cfg.set_peer_id(&paths, peer).unwrap();

    let reloaded = AppConfig::load_or_init(&paths).unwrap();
    assert_eq!(reloaded.peer_id().unwrap(), Some(peer));

    // Legacy config.toml containing deprecated static bitrate keys still parses cleanly.
    let legacy_toml = r#"
[video]
fps = 60
bitrate_kbps = 4000
allow_sw_fallback = true
sw_fps = 24
sw_max_height = 1080
sw_bitrate_kbps = 2500
sw_threads = 2
force_codec = "auto"
"#;
    std::fs::write(paths.config_toml_path(), legacy_toml).unwrap();
    let legacy_loaded = AppConfig::load_or_init(&paths).unwrap();
    assert_eq!(legacy_loaded.video.fps, 60);
    assert_eq!(legacy_loaded.video.sw_fps, 24);
    assert!(legacy_loaded.video.allow_sw_fallback);

    assert!(paths.tui_log_path().ends_with("gander.log"));
    assert!(paths.worker_log_path().ends_with("video-worker.log"));
}

#[tokio::test]
async fn protocol_and_ipc_framing_roundtrips() {
    // 1. Control messages over duplex stream.
    let (mut client, mut server) = tokio::io::duplex(4096);
    let messages = vec![
        ControlMessage::Capabilities(Capabilities {
            hw_encoders: vec![Codec::Hevc, Codec::H264],
            hw_decoders: vec![Codec::Av1, Codec::Hevc, Codec::H264],
            sw_encoders: vec![Codec::H264],
            sw_decoders: vec![Codec::H264],
            supports_share_tuning: true,
        }),
        ControlMessage::ChatMsg {
            id: Uuid::now_v7(),
            ts: 1_700_000_123,
            body: "ping https://example.com".into(),
        },
        ControlMessage::Ack {
            id: Uuid::now_v7(),
            ts: 1_700_000_124,
        },
        ControlMessage::StartShare {
            codec: CodecChoice::hw(Codec::Av1),
            fps: 60,
            width: 1920,
            height: 1080,
        },
        ControlMessage::RequestKeyframe,
        ControlMessage::ShareTuning {
            quality: Some(QualityPreset::Low),
            fps: Some(60),
        },
        ControlMessage::ShareTuning {
            quality: None,
            fps: Some(0),
        },
        ControlMessage::StopShare,
    ];

    let send_msgs = messages.clone();
    let writer_task = tokio::spawn(async move {
        for m in &send_msgs {
            write_control_msg(&mut client, m).await.unwrap();
        }
    });

    for expected in &messages {
        let got = read_control_msg(&mut server).await.unwrap().unwrap();
        assert_eq!(&got, expected);
    }
    assert!(read_control_msg(&mut server).await.unwrap().is_none());
    writer_task.await.unwrap();

    // 2. VideoFrame datagram + stream roundtrip.
    let frame = VideoFrame {
        seq: 42,
        pts_ns: 987_654_321,
        flags: FRAME_FLAG_KEYFRAME,
        data: Bytes::from_static(b"\x00\x00\x00\x01nal_payload"),
    };
    assert!(frame.is_keyframe());
    let dgram = frame.encode_bytes();
    assert_eq!(VideoFrame::decode_bytes(dgram).unwrap(), frame);

    let (mut vw, mut vr) = tokio::io::duplex(4096);
    write_video_frame(&mut vw, &frame).await.unwrap();
    drop(vw);
    assert_eq!(read_video_frame(&mut vr).await.unwrap(), Some(frame));
    assert_eq!(read_video_frame(&mut vr).await.unwrap(), None);

    // 3. IPC messages over real platform IPC transport (UnixStream on Unix, Named Pipe on Windows).
    let ipc_msgs = vec![
        IpcMessage::VideoFrame {
            pts_ns: 123_456,
            flags: FRAME_FLAG_KEYFRAME,
            data: Bytes::from_static(b"encoded_au"),
        },
        IpcMessage::RequestKeyframe,
        IpcMessage::SetTransportPath(TransportPath::Relay),
        IpcMessage::SetTransportPath(TransportPath::DirectP2p),
        IpcMessage::SetQuality(QualityPreset::High),
        IpcMessage::StreamInfo(StreamInfo {
            width: 2560,
            height: 1440,
            fps: 30,
            target_bitrate_kbps: 8700,
            max_bitrate_kbps: 10900,
            path: TransportPath::DirectP2p,
            quality: QualityPreset::Auto,
            rate_control: "qvbr".into(),
        }),
        IpcMessage::ViewerClosed,
        IpcMessage::Error("vaapi init failed".into()),
        IpcMessage::Stop,
    ];

    #[cfg(unix)]
    {
        let (mut a, mut b) = tokio::net::UnixStream::pair().unwrap();
        let send_ipc = ipc_msgs.clone();
        let ipc_writer = tokio::spawn(async move {
            for m in &send_ipc {
                write_ipc_msg(&mut a, m).await.unwrap();
            }
        });

        for expected in &ipc_msgs {
            let got = read_ipc_msg(&mut b).await.unwrap().unwrap();
            assert_eq!(&got, expected);
        }
        assert!(read_ipc_msg(&mut b).await.unwrap().is_none());
        ipc_writer.await.unwrap();
    }

    #[cfg(windows)]
    {
        use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};

        let pipe_name = format!(r"\\.\pipe\gander-test-ipc-{}", std::process::id());
        let mut server = ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .create(&pipe_name)
            .unwrap();
        let mut client = ClientOptions::new().open(&pipe_name).unwrap();
        server.connect().await.unwrap();

        let send_ipc = ipc_msgs.clone();
        let ipc_writer = tokio::spawn(async move {
            for m in &send_ipc {
                write_ipc_msg(&mut client, m).await.unwrap();
            }
        });

        for expected in &ipc_msgs {
            let got = read_ipc_msg(&mut server).await.unwrap().unwrap();
            assert_eq!(&got, expected);
        }
        assert!(read_ipc_msg(&mut server).await.unwrap().is_none());
        ipc_writer.await.unwrap();
    }
}

#[test]
fn adaptive_bitrate_scaling_caps_and_presets() {
    let hw_hevc = CodecChoice::hw(Codec::Hevc);
    let hw_av1 = CodecChoice::hw(Codec::Av1);
    let hw_h264 = CodecChoice::hw(Codec::H264);
    let sw_h264 = CodecChoice::sw(Codec::H264);

    // 1. Resolution scaling monotonicity (1080p < 1440p < 4K) at 30 fps and 60 fps.
    let p1080_30 = compute_bitrate(BitrateInput {
        width: 1920,
        height: 1080,
        fps: 30,
        codec: hw_hevc,
        path: TransportPath::DirectP2p,
        quality: QualityPreset::Auto,
    });
    let p1440_30 = compute_bitrate(BitrateInput {
        width: 2560,
        height: 1440,
        fps: 30,
        codec: hw_hevc,
        path: TransportPath::DirectP2p,
        quality: QualityPreset::Auto,
    });
    let p4k_30 = compute_bitrate(BitrateInput {
        width: 3840,
        height: 2160,
        fps: 30,
        codec: hw_hevc,
        path: TransportPath::DirectP2p,
        quality: QualityPreset::Auto,
    });
    assert_eq!(p1080_30.target_kbps, 5_700);
    assert_eq!(p1440_30.target_kbps, 8_700);
    assert_eq!(p4k_30.target_kbps, 16_000);
    assert!(p1080_30.target_kbps < p1440_30.target_kbps);
    assert!(p1440_30.target_kbps < p4k_30.target_kbps);
    assert!(p1080_30.max_kbps > p1080_30.target_kbps);

    let p1080_60 = compute_bitrate(BitrateInput {
        width: 1920,
        height: 1080,
        fps: 60,
        codec: hw_hevc,
        path: TransportPath::DirectP2p,
        quality: QualityPreset::Auto,
    });
    assert_eq!(p1080_60.target_kbps, 8_000);
    assert_eq!(p1080_60.max_kbps, 10_000);
    assert!(p1080_60.target_kbps > p1080_30.target_kbps);

    // 2. Codec ordering: AV1 < HEVC < H264.
    let av1_1080 = compute_bitrate(BitrateInput {
        width: 1920,
        height: 1080,
        fps: 60,
        codec: hw_av1,
        path: TransportPath::DirectP2p,
        quality: QualityPreset::Auto,
    });
    let h264_1080 = compute_bitrate(BitrateInput {
        width: 1920,
        height: 1080,
        fps: 60,
        codec: hw_h264,
        path: TransportPath::DirectP2p,
        quality: QualityPreset::Auto,
    });
    assert!(av1_1080.target_kbps < p1080_60.target_kbps);
    assert!(p1080_60.target_kbps < h264_1080.target_kbps);

    // 3. Quality presets: Low < Auto < High.
    let low = compute_bitrate(BitrateInput {
        width: 1920,
        height: 1080,
        fps: 60,
        codec: hw_hevc,
        path: TransportPath::DirectP2p,
        quality: QualityPreset::Low,
    });
    let high = compute_bitrate(BitrateInput {
        width: 1920,
        height: 1080,
        fps: 60,
        codec: hw_hevc,
        path: TransportPath::DirectP2p,
        quality: QualityPreset::High,
    });
    assert_eq!(low.target_kbps, 4_000);
    assert_eq!(high.target_kbps, 12_000);

    // 4. Relay caps HW to 6000 kbps and SW to 3000 kbps.
    let relay_4k = compute_bitrate(BitrateInput {
        width: 3840,
        height: 2160,
        fps: 60,
        codec: hw_hevc,
        path: TransportPath::Relay,
        quality: QualityPreset::High,
    });
    assert_eq!(relay_4k.target_kbps, 6_000);
    assert_eq!(relay_4k.max_kbps, 6_000);

    let sw_p2p = compute_bitrate(BitrateInput {
        width: 1920,
        height: 1080,
        fps: 24,
        codec: sw_h264,
        path: TransportPath::DirectP2p,
        quality: QualityPreset::Auto,
    });
    let sw_relay = compute_bitrate(BitrateInput {
        width: 1920,
        height: 1080,
        fps: 24,
        codec: sw_h264,
        path: TransportPath::Relay,
        quality: QualityPreset::Auto,
    });
    assert_eq!(sw_p2p.target_kbps, 4_000);
    assert_eq!(sw_relay.target_kbps, 3_000);

    // 5. 0x0 falls back to 1080p baseline, and GOP scales cleanly to 2s.
    let fallback = compute_bitrate(BitrateInput {
        width: 0,
        height: 0,
        fps: 60,
        codec: hw_hevc,
        path: TransportPath::DirectP2p,
        quality: QualityPreset::Auto,
    });
    assert_eq!(fallback, p1080_60);
    assert_eq!(gop_size_for_fps(24), 48);
    assert_eq!(gop_size_for_fps(30), 60);
    assert_eq!(gop_size_for_fps(60), 120);
}
