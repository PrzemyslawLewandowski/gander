use bytes::Bytes;
use gander_core::bitrate::{
    BitrateInput, QualityPreset, TransportPath, compute_bitrate, gop_size_for_fps,
};
use gander_core::codec::{
    Capabilities, Codec, CodecChoice, NegotiatedCodecs, missing_hw_warning, negotiate,
    negotiate_tx_candidates,
};
use gander_core::config::{
    AppConfig, ForceCodec, ThemeName, TuiConfig, VideoConfig, load_or_create_secret_key,
    resolve_sw_decode_threads,
};
use gander_core::ipc::{IpcMessage, StreamInfo, WorkerStats, read_ipc_msg, write_ipc_msg};
use gander_core::paths::AppPaths;
use gander_core::protocol::{
    ALPN, ControlMessage, FRAME_FLAG_KEYFRAME, PeerHello, VideoFrame, read_control_msg,
    read_control_msg_bounded, read_video_frame, write_control_msg, write_video_frame,
};
use gander_core::storage::{ChatStore, Sender, delete_peer_history};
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
fn storage_jsonl_schema_outbox_dedup_and_per_peer_delete() {
    let tmp = TempDir::new().unwrap();
    let paths = test_paths(&tmp);
    let peer_a = SecretKey::generate().public();
    let peer_b = SecretKey::generate().public();

    // 1. Open per-peer JSONL under chats/<peer_id>.jsonl and append outgoing messages.
    let (m1, m2) = {
        let mut store = ChatStore::open_for_peer(&paths, peer_a).unwrap();
        assert_eq!(store.path(), paths.chat_history_path(peer_a));
        let m1 = store.append_outgoing("hello offline").unwrap();
        let m2 = store.append_outgoing("second message").unwrap();
        assert_eq!(m1.id.get_version_num(), 7);
        assert_eq!(m2.id.get_version_num(), 7);
        assert_eq!(store.outbox_len(), 2);
        assert_eq!(store.last_message_ts(), Some(m2.ts));
        assert_eq!(store.latest_preview(), Some("second message"));
        assert!(!m1.acked && !m2.acked);
        (m1, m2)
    };

    // Peer B has a completely separate store.
    {
        let mut store_b = ChatStore::open_for_peer(&paths, peer_b).unwrap();
        assert!(store_b.messages().is_empty());
        store_b.append_outgoing("msg for b").unwrap();
        assert_eq!(store_b.messages().len(), 1);
    }

    let history = paths.chat_history_path(peer_a);
    let raw = std::fs::read_to_string(&history).unwrap();
    let lines: Vec<&str> = raw.lines().collect();
    assert_eq!(lines.len(), 2);
    let v0: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(v0["type"], "msg");
    assert_eq!(v0["id"], m1.id.to_string());
    assert_eq!(v0["sender"], "me");
    assert_eq!(v0["body"], "hello offline");
    assert!(v0["ts"].is_u64());

    // 2. Reopen store -> both un-acked messages reconstructed into Outbox in order.
    {
        let mut store = ChatStore::open_for_peer(&paths, peer_a).unwrap();
        assert_eq!(store.messages().len(), 2);
        let pending = store.pending_outbox();
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].id, m1.id);
        assert_eq!(pending[1].id, m2.id);

        assert!(store.mark_acked(m1.id, 1_700_000_001).unwrap());
        assert!(!store.mark_acked(m1.id, 1_700_000_002).unwrap());
        assert_eq!(store.outbox_len(), 1);
        assert_eq!(store.pending_outbox()[0].id, m2.id);

        let peer_msg_id = Uuid::now_v7();
        let (is_new_1, _) = store
            .receive_incoming(peer_msg_id, 1_700_000_005, "hi from peer".into())
            .unwrap();
        let (is_new_2, _) = store
            .receive_incoming(peer_msg_id, 1_700_000_005, "hi from peer".into())
            .unwrap();
        assert!(is_new_1);
        assert!(!is_new_2);
        assert_eq!(store.messages().len(), 3);
    }

    // 3. Corrupt trailing line recovery.
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(&history)
        .unwrap();
    writeln!(f, "{{\"type\":\"msg\",\"broken").unwrap();
    drop(f);

    let reopened = ChatStore::open_for_peer(&paths, peer_a).unwrap();
    assert_eq!(reopened.messages().len(), 3);
    assert!(reopened.messages()[0].acked);
    assert!(!reopened.messages()[1].acked);
    assert_eq!(reopened.messages()[2].sender, Sender::Peer);
    assert_eq!(reopened.outbox_len(), 1);
    assert_eq!(reopened.pending_outbox()[0].id, m2.id);
    drop(reopened);

    // 4. Deleting peer A history removes only peer A's JSONL file.
    assert!(delete_peer_history(&paths, peer_a).unwrap());
    assert!(!delete_peer_history(&paths, peer_a).unwrap());
    assert!(!paths.chat_history_path(peer_a).exists());
    assert!(paths.chat_history_path(peer_b).exists());
}

#[test]
fn directional_codec_negotiation_hw_and_sw_fallback() {
    let intel = Capabilities {
        hw_encoders: vec![Codec::Av1, Codec::Hevc, Codec::H264],
        hw_decoders: vec![Codec::Av1, Codec::Hevc, Codec::H264],
        sw_encoders: vec![Codec::H264],
        sw_decoders: vec![Codec::H264],
        ..Default::default()
    };
    let mac_m3 = Capabilities {
        hw_encoders: vec![Codec::Hevc, Codec::H264],
        hw_decoders: vec![Codec::Av1, Codec::Hevc, Codec::H264],
        sw_encoders: vec![Codec::H264],
        sw_decoders: vec![Codec::H264],
        ..Default::default()
    };
    let mac_m1 = Capabilities {
        hw_encoders: vec![Codec::Hevc, Codec::H264],
        hw_decoders: vec![Codec::Hevc, Codec::H264],
        sw_encoders: vec![Codec::H264],
        sw_decoders: vec![Codec::H264],
        ..Default::default()
    };
    let sw_only = Capabilities {
        hw_encoders: vec![],
        hw_decoders: vec![],
        sw_encoders: vec![Codec::H264],
        sw_decoders: vec![Codec::H264],
        ..Default::default()
    };

    let cfg = VideoConfig::default();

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
    assert_eq!(from_mac_m3.status_label(), "TX: HEVC-HW | RX: AV1-HW");

    let intel_m1 = negotiate(&intel, &mac_m1, &cfg);
    assert_eq!(intel_m1.status_label(), "TX: HEVC-HW | RX: HEVC-HW");

    let intel_sw = negotiate(&intel, &sw_only, &cfg);
    assert_eq!(intel_sw.status_label(), "TX: H264-HW->SW | RX: H264-SW->HW");

    let no_sw_cfg = VideoConfig {
        allow_sw_fallback: false,
        ..VideoConfig::default()
    };
    assert_eq!(
        negotiate(&intel, &sw_only, &no_sw_cfg).status_label(),
        "TX: NONE | RX: NONE"
    );

    let force_sw = VideoConfig {
        force_codec: ForceCodec::H264Sw,
        ..VideoConfig::default()
    };
    assert_eq!(
        negotiate(&intel, &mac_m3, &force_sw).status_label(),
        "TX: H264-SW | RX: H264-SW"
    );

    assert!(missing_hw_warning(&intel).is_none());
    let warn = missing_hw_warning(&sw_only).expect("should warn when HW missing");
    assert!(warn.contains("WARNING"));
    assert!(warn.contains("Software H.264 fallback"));
}

#[test]
fn asymmetric_codec_negotiation_matrix_candidates_and_stripping() {
    let all_hw = Capabilities {
        hw_encoders: vec![Codec::Av1, Codec::Hevc, Codec::H264],
        hw_decoders: vec![Codec::Av1, Codec::Hevc, Codec::H264],
        sw_encoders: vec![Codec::H264],
        sw_decoders: vec![Codec::H264],
        ..Default::default()
    };
    let sw_only = Capabilities {
        hw_encoders: vec![],
        hw_decoders: vec![],
        sw_encoders: vec![Codec::H264],
        sw_decoders: vec![Codec::H264],
        ..Default::default()
    };
    let av1_hevc_hw_only = Capabilities {
        hw_encoders: vec![Codec::Av1, Codec::Hevc],
        hw_decoders: vec![Codec::Av1, Codec::Hevc],
        sw_encoders: vec![],
        sw_decoders: vec![],
        ..Default::default()
    };
    let av1_hevc_sw_only = Capabilities {
        hw_encoders: vec![],
        hw_decoders: vec![],
        sw_encoders: vec![Codec::Av1, Codec::Hevc],
        sw_decoders: vec![Codec::Av1, Codec::Hevc],
        ..Default::default()
    };

    let cfg = VideoConfig::default();

    // HW-HW
    let hh = negotiate(&all_hw, &all_hw, &cfg);
    assert_eq!(hh.tx, Some(CodecChoice::hw(Codec::Av1)));
    assert!(hh.tx.unwrap().is_symmetric_hw());
    assert!(!hh.tx.unwrap().is_symmetric_sw());
    assert_eq!(hh.tx.unwrap().to_string(), "AV1-HW");

    // HW-SW and SW-HW (asymmetric H.264)
    let hs = negotiate(&all_hw, &sw_only, &cfg);
    assert_eq!(hs.tx, Some(CodecChoice::new(Codec::H264, true, false)));
    assert_eq!(hs.rx, Some(CodecChoice::new(Codec::H264, false, true)));
    assert_eq!(hs.tx.unwrap().to_string(), "H264-HW->SW");
    assert_eq!(hs.rx.unwrap().to_string(), "H264-SW->HW");
    assert!(!hs.tx.unwrap().is_symmetric_hw());
    assert!(!hs.tx.unwrap().is_symmetric_sw());

    // SW-SW
    let ss = negotiate(&sw_only, &sw_only, &cfg);
    assert_eq!(ss.tx, Some(CodecChoice::sw(Codec::H264)));
    assert!(ss.tx.unwrap().is_symmetric_sw());
    assert_eq!(ss.tx.unwrap().to_string(), "H264-SW");

    // AV1-HW -> AV1-SW and HEVC-HW -> HEVC-SW must NEVER be auto-selected.
    let no_asym_av1_hevc = negotiate(&av1_hevc_hw_only, &av1_hevc_sw_only, &cfg);
    assert_eq!(no_asym_av1_hevc, NegotiatedCodecs { tx: None, rx: None });

    // allow_sw_fallback = false disables asymmetric and SW-SW fallback.
    let no_sw_cfg = VideoConfig {
        allow_sw_fallback: false,
        ..VideoConfig::default()
    };
    assert_eq!(
        negotiate(&all_hw, &sw_only, &no_sw_cfg),
        NegotiatedCodecs { tx: None, rx: None }
    );

    // ForceCodec::Av1 / Hevc / H264 / H264Sw
    assert_eq!(
        negotiate(
            &all_hw,
            &all_hw,
            &VideoConfig {
                force_codec: ForceCodec::Av1,
                ..VideoConfig::default()
            }
        )
        .tx,
        Some(CodecChoice::hw(Codec::Av1))
    );
    assert_eq!(
        negotiate(
            &all_hw,
            &all_hw,
            &VideoConfig {
                force_codec: ForceCodec::Hevc,
                ..VideoConfig::default()
            }
        )
        .tx,
        Some(CodecChoice::hw(Codec::Hevc))
    );
    assert_eq!(
        negotiate(
            &all_hw,
            &all_hw,
            &VideoConfig {
                force_codec: ForceCodec::H264,
                ..VideoConfig::default()
            }
        )
        .tx,
        Some(CodecChoice::hw(Codec::H264))
    );
    assert_eq!(
        negotiate(
            &all_hw,
            &all_hw,
            &VideoConfig {
                force_codec: ForceCodec::H264Sw,
                ..VideoConfig::default()
            }
        )
        .tx,
        Some(CodecChoice::sw(Codec::H264))
    );

    // ForceCodec::H264Sw must NOT succeed when peers lack SW H.264 encoder/decoder.
    let hw_only_no_sw = Capabilities {
        hw_encoders: vec![Codec::H264],
        hw_decoders: vec![Codec::H264],
        sw_encoders: vec![],
        sw_decoders: vec![],
        ..Default::default()
    };
    assert_eq!(
        negotiate(
            &hw_only_no_sw,
            &hw_only_no_sw,
            &VideoConfig {
                force_codec: ForceCodec::H264Sw,
                ..VideoConfig::default()
            }
        ),
        NegotiatedCodecs { tx: None, rx: None }
    );

    // negotiate_tx_candidates ordering: HW-HW [AV1, HEVC, H264], then HW->SW, SW->HW, SW-SW.
    let candidates = negotiate_tx_candidates(&all_hw, &all_hw, &cfg);
    assert_eq!(
        candidates,
        vec![
            CodecChoice::hw(Codec::Av1),
            CodecChoice::hw(Codec::Hevc),
            CodecChoice::hw(Codec::H264),
            CodecChoice::new(Codec::H264, true, false),
            CodecChoice::new(Codec::H264, false, true),
            CodecChoice::sw(Codec::H264),
        ]
    );

    // Capabilities::without_hw_encoders / without_hw_decoders
    let stripped_enc = all_hw.without_hw_encoders(&[Codec::Av1, Codec::Hevc]);
    assert_eq!(stripped_enc.hw_encoders, vec![Codec::H264]);
    assert_eq!(stripped_enc.hw_decoders, all_hw.hw_decoders);
    let stripped_dec = all_hw.without_hw_decoders(&[Codec::Av1]);
    assert_eq!(stripped_dec.hw_decoders, vec![Codec::Hevc, Codec::H264]);
    assert_eq!(
        negotiate_tx_candidates(&stripped_enc, &stripped_dec, &cfg)[0],
        CodecChoice::hw(Codec::H264)
    );
}

#[test]
fn sw_decode_threads_resolution() {
    assert_eq!(resolve_sw_decode_threads(0, 1), 1);
    assert_eq!(resolve_sw_decode_threads(0, 2), 2);
    assert_eq!(resolve_sw_decode_threads(0, 4), 4);
    assert_eq!(resolve_sw_decode_threads(0, 8), 4);
    assert_eq!(resolve_sw_decode_threads(0, 12), 6);
    assert_eq!(resolve_sw_decode_threads(0, 16), 8);
    assert_eq!(resolve_sw_decode_threads(0, 20), 8);
    assert_eq!(resolve_sw_decode_threads(3, 16), 3);
    assert_eq!(resolve_sw_decode_threads(12, 4), 12);
}

#[test]
fn multi_contact_config_aliases_blocking_and_recreate_on_invalid() {
    let tmp = TempDir::new().unwrap();
    let paths = test_paths(&tmp);

    // 1. Secret key persistence (hex + raw 32 bytes).
    let k1 = load_or_create_secret_key(&paths).unwrap();
    let k2 = load_or_create_secret_key(&paths).unwrap();
    let local_id = k1.public();
    assert_eq!(local_id, k2.public());

    let raw_key = SecretKey::generate();
    std::fs::write(paths.secret_key_path(), raw_key.to_bytes()).unwrap();
    assert_eq!(load_or_create_secret_key(&paths).unwrap().public(), raw_key.public());

    // 2. Fresh config init + contact book CRUD.
    let mut cfg = AppConfig::load_or_init(&paths).unwrap();
    assert!(cfg.contacts.is_empty());
    assert!(cfg.active_contact_id().is_none());
    assert_eq!(cfg.video.fps, 30);

    // Self-ID is rejected.
    assert!(cfg.add_contact(&paths, local_id, local_id, Some("me"), None).is_err());

    let p1 = SecretKey::generate().public();
    let p2 = SecretKey::generate().public();
    let p3 = SecretKey::generate().public();

    // Case-insensitive alias deduplication & fallback short-ID alias.
    let c1 = cfg
        .add_contact(&paths, local_id, p1, Some("Alice"), Some("tok-1".into()))
        .unwrap();
    assert_eq!(c1.alias, "Alice");
    assert_eq!(cfg.active_contact_id(), Some(p1));

    // Duplicate peer_id is rejected.
    assert!(cfg.add_contact(&paths, local_id, p1, Some("other"), None).is_err());

    let c2 = cfg
        .add_contact(&paths, local_id, p2, Some("alice"), None)
        .unwrap();
    assert_eq!(c2.alias, "alice-2");

    let c3 = cfg.add_contact(&paths, local_id, p3, None, None).unwrap();
    assert_eq!(c3.alias, AppConfig::short_id_prefix(p3));

    // Clear pending invite token persists cleanly.
    assert!(cfg.clear_pending_invite_token(&paths, p1).unwrap());
    assert!(!cfg.clear_pending_invite_token(&paths, p1).unwrap());

    // Rename enforces uniqueness & rejects invalid whitespace.
    assert!(cfg.rename_contact(&paths, p2, "ALICE").is_err());
    assert!(cfg.rename_contact(&paths, p2, "has space").is_err());
    assert_eq!(cfg.rename_contact(&paths, p2, "bob").unwrap(), "bob");
    assert_eq!(cfg.resolve_contact("BOB"), Some(p2));
    assert_eq!(cfg.resolve_contact(&p1.to_string()), Some(p1));

    // Display name set & clear.
    assert_eq!(
        cfg.set_display_name(&paths, Some("Przemek")).unwrap(),
        Some("Przemek".into())
    );

    // Block peer removes from contacts and persists in blocked_peers.
    assert!(cfg.block_peer(&paths, local_id, p1).unwrap());
    assert!(cfg.find_contact(p1).is_none());
    assert!(cfg.parsed_blocked_peers().contains(&p1));
    assert_eq!(cfg.active_contact_id(), Some(p2));

    // Reload from disk verifies persistence.
    let mut reloaded = AppConfig::load_or_init(&paths).unwrap();
    assert_eq!(reloaded.display_name.as_deref(), Some("Przemek"));
    assert_eq!(reloaded.contacts.len(), 2);
    assert!(reloaded.parsed_blocked_peers().contains(&p1));

    // Unblock & remove contact.
    assert!(reloaded.unblock_peer(&paths, p1).unwrap());
    assert!(!reloaded.parsed_blocked_peers().contains(&p1));
    assert!(reloaded.remove_contact(&paths, p2).unwrap());
    assert_eq!(reloaded.active_contact_id(), Some(p3));

    // 3. Incompatible legacy `peer_endpoint_id` config triggers clean drop & recreate.
    let legacy_toml = r#"
peer_endpoint_id = "0123456789abcdef"

[video]
fps = 60
bitrate_kbps = 4000
"#;
    std::fs::write(paths.config_toml_path(), legacy_toml).unwrap();
    let recreated = AppConfig::load_or_init(&paths).unwrap();
    assert_eq!(recreated, AppConfig::default());
    let disk_after = std::fs::read_to_string(paths.config_toml_path()).unwrap();
    assert!(disk_after.contains("contacts = []"));
    assert!(!disk_after.contains("peer_endpoint_id"));

    // 4. Corrupt TOML backs up the original file before recreating cleanly.
    let broken_toml = "[[[broken toml\ndisplay_name = \"keep-me\"\n";
    std::fs::write(paths.config_toml_path(), broken_toml).unwrap();
    let recovered = AppConfig::load_or_init(&paths).unwrap();
    assert_eq!(recovered, AppConfig::default());
    let backups: Vec<_> = std::fs::read_dir(&paths.config_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("config.toml.bak.")
        })
        .collect();
    assert!(
        backups.iter().any(|e| {
            std::fs::read_to_string(e.path())
                .map(|s| s == broken_toml)
                .unwrap_or(false)
        }),
        "corrupt config.toml must be backed up before recreating default"
    );

    assert!(paths.tui_log_path().ends_with("gander.log"));
    assert!(paths.worker_log_path().ends_with("video-worker.log"));
}

#[tokio::test]
async fn protocol_and_ipc_framing_roundtrips() {
    assert_eq!(ALPN, b"gander/3");

    let asym = CodecChoice::new(Codec::H264, true, false);
    let asym_json = serde_json::to_string(&asym).unwrap();
    let asym_roundtrip: CodecChoice = serde_json::from_str(&asym_json).unwrap();
    assert_eq!(asym_roundtrip, asym);

    // 1. Control messages over duplex stream (including PeerHello + call-style share messages).
    let (mut client, mut server) = tokio::io::duplex(8192);
    let messages = vec![
        ControlMessage::Hello(PeerHello {
            caps: Capabilities {
                hw_encoders: vec![Codec::Hevc, Codec::H264],
                hw_decoders: vec![Codec::Av1, Codec::Hevc, Codec::H264],
                sw_encoders: vec![Codec::H264],
                sw_decoders: vec![Codec::H264],
                ..Default::default()
            },
            display_name: Some("alice".into()),
            invite_token: Some("0123456789abcdef0123456789abcdef".into()),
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
        ControlMessage::OfferShare {
            codec: CodecChoice::hw(Codec::Av1),
            fps: 30,
        },
        ControlMessage::AcceptShare,
        ControlMessage::DeclineShare,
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
        ControlMessage::RxCodecFailed {
            codec: CodecChoice::hw(Codec::Av1),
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

    // Bounded reader rejects oversized messages.
    let (mut w_big, mut r_big) = tokio::io::duplex(4096);
    let oversized = ControlMessage::ChatMsg {
        id: Uuid::now_v7(),
        ts: 1,
        body: "x".repeat(512),
    };
    write_control_msg(&mut w_big, &oversized).await.unwrap();
    assert!(read_control_msg_bounded(&mut r_big, 64).await.is_err());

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

    // 2b. Zero-payload tags with non-zero length and truncated multi-MiB frames are rejected
    //     without pre-allocating the full declared length.
    {
        use tokio::io::AsyncWriteExt;
        // TAG_ACCEPT_SHARE (0x09) with invalid len=4
        let (mut w, mut r) = tokio::io::duplex(64);
        w.write_all(&[0x09, 0, 0, 0, 4, 1, 2, 3, 4]).await.unwrap();
        drop(w);
        assert!(read_control_msg(&mut r).await.is_err());

        // IPC_TAG_STOP (0x03) with invalid len=4
        let (mut w, mut r) = tokio::io::duplex(64);
        w.write_all(&[0x03, 0, 0, 0, 4, 1, 2, 3, 4]).await.unwrap();
        drop(w);
        assert!(read_ipc_msg(&mut r).await.is_err());

        // Declared 16 MiB video frame followed immediately by EOF fails cleanly on short read.
        let (mut w, mut r) = tokio::io::duplex(64);
        w.write_all(&(16u32 * 1024 * 1024).to_be_bytes())
            .await
            .unwrap();
        drop(w);
        assert!(read_video_frame(&mut r).await.is_err());
    }

    // 3. IPC messages over platform IPC transport.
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
        IpcMessage::WorkerStats(WorkerStats {
            is_tx: true,
            window_ms: 1002,
            stage_in_frames: 60,
            codec_in_frames: 60,
            codec_out_frames: 58,
            sink_frames: 58,
            drop_count: 1,
            keyframes: 1,
            bytes: 1_800_000,
            max_frame_bytes: 95_000,
            codec_avg_ms_x10: 24,
            codec_max_ms_x10: 81,
            max_gap_ms: 33,
            max_io_ms: 4,
            ipc_queue_max: 7,
        }),
        IpcMessage::WorkerStats(WorkerStats {
            is_tx: false,
            window_ms: 1000,
            stage_in_frames: 57,
            codec_in_frames: 57,
            codec_out_frames: 56,
            sink_frames: 57,
            drop_count: 0,
            keyframes: 1,
            bytes: 1_750_000,
            max_frame_bytes: 95_000,
            codec_avg_ms_x10: 31,
            codec_max_ms_x10: 112,
            max_gap_ms: 51,
            max_io_ms: 2,
            ipc_queue_max: 0,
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

    // Asymmetric bitrate uses tx_hw (HW TX -> SW RX uses HW profile; SW TX -> HW RX uses SW profile).
    let asym_hw_tx = compute_bitrate(BitrateInput {
        width: 1920,
        height: 1080,
        fps: 60,
        codec: CodecChoice::new(Codec::H264, true, false),
        path: TransportPath::DirectP2p,
        quality: QualityPreset::Auto,
    });
    let asym_sw_tx = compute_bitrate(BitrateInput {
        width: 1920,
        height: 1080,
        fps: 24,
        codec: CodecChoice::new(Codec::H264, false, true),
        path: TransportPath::DirectP2p,
        quality: QualityPreset::Auto,
    });
    assert_eq!(asym_hw_tx, h264_1080);
    assert_eq!(asym_sw_tx, sw_p2p);

    assert_eq!(gop_size_for_fps(24), 48);
    assert_eq!(gop_size_for_fps(30), 60);
    assert_eq!(gop_size_for_fps(60), 120);
}

#[tokio::test]
async fn invite_uri_store_single_use_expiry_revoke_and_control_ipc() {
    use gander_core::control_ipc::{
        ControlIpcRequest, ControlIpcResponse, ControlIpcServer, send_control_request,
    };
    use gander_core::invite::{
        DEFAULT_INVITE_TTL_SECS, InviteStore, decode_invite_uri, drain_pending_uri_invites,
        encode_invite_uri, is_invite_uri, queue_pending_uri_invite,
    };

    let tmp = TempDir::new().unwrap();
    let paths = test_paths(&tmp);
    let local_id = SecretKey::generate().public();

    // 1. Create single-use invite, decode URI, and verify plaintext token is NEVER stored on disk.
    let mut store = InviteStore::load_or_init(&paths).unwrap();
    let (inv, uri) = store
        .create_invite(local_id, Some("Alice"), Some("bob"), DEFAULT_INVITE_TTL_SECS)
        .unwrap();
    assert!(is_invite_uri(&uri));
    let parsed = decode_invite_uri(&uri).unwrap();
    assert_eq!(parsed.peer_id, local_id);
    assert_eq!(parsed.name.as_deref(), Some("Alice"));

    let disk_toml = std::fs::read_to_string(paths.invites_toml_path()).unwrap();
    assert!(
        !disk_toml.contains(&parsed.token),
        "plaintext invite token must never be persisted to invites.toml"
    );
    assert!(disk_toml.contains(&inv.token_hash_hex));

    // Malformed / tampered / unsupported version URIs are rejected.
    assert!(decode_invite_uri("https://example.com").is_err());
    assert!(decode_invite_uri("gander://invite/not_valid_base64!!!").is_err());
    assert!(encode_invite_uri(local_id, "", None).is_err());

    // 2. Single-use verification consumes token atomically; replay fails.
    let mut reloaded = InviteStore::load_or_init(&paths).unwrap();
    let consumed = reloaded
        .verify_and_consume(&parsed.token, inv.created_at + 10)
        .unwrap()
        .expect("valid token must succeed once");
    assert_eq!(consumed.label.as_deref(), Some("bob"));
    assert!(
        reloaded
            .verify_and_consume(&parsed.token, inv.created_at + 11)
            .unwrap()
            .is_none(),
        "replaying a consumed token must fail"
    );

    // 3. Expiry pruning & revoke.
    let (inv2, uri2) = reloaded
        .create_invite(local_id, None, Some("carol"), 60)
        .unwrap();
    let parsed2 = decode_invite_uri(&uri2).unwrap();
    assert!(
        reloaded
            .verify_and_consume(&parsed2.token, inv2.expires_at + 1)
            .unwrap()
            .is_none(),
        "expired token must be rejected"
    );

    let (inv3, _) = reloaded
        .create_invite(local_id, None, Some("dan"), DEFAULT_INVITE_TTL_SECS)
        .unwrap();
    assert_eq!(reloaded.active_invites(inv3.created_at + 1).unwrap().len(), 1);
    assert!(reloaded.revoke(&inv3.short_id).unwrap());
    assert!(!reloaded.revoke(&inv3.short_id).unwrap());
    assert!(reloaded.active_invites(inv3.created_at + 1).unwrap().is_empty());

    // 4. Pending URI queue round-trip (non-interactive OS link clicks).
    queue_pending_uri_invite(&paths, &uri).unwrap();
    queue_pending_uri_invite(&paths, &uri).unwrap(); // deduplicated
    let drained = drain_pending_uri_invites(&paths).unwrap();
    assert_eq!(drained, vec![uri.clone()]);
    assert!(drain_pending_uri_invites(&paths).unwrap().is_empty());

    // 5. Real local single-instance ControlIpcServer round-trip & stalled-client resilience.
    let (server, mut rx) = ControlIpcServer::bind(&paths).await.unwrap();
    #[cfg(unix)]
    let _stalled = tokio::net::UnixStream::connect(paths.control_socket_path())
        .await
        .unwrap();
    let reply = send_control_request(&paths, &ControlIpcRequest::OpenInvite { uri: uri.clone() })
        .await
        .unwrap();
    assert_eq!(reply, ControlIpcResponse::Accepted);
    let got = rx.recv().await.unwrap();
    assert_eq!(got, ControlIpcRequest::OpenInvite { uri });

    // 6. Concurrent pending URI queue writes + corrupt-queue preservation.
    let mut handles = Vec::new();
    let mut expected_uris = Vec::new();
    for i in 0..4 {
        let (_, u) = reloaded
            .create_invite(local_id, None, Some(&format!("peer-{i}")), 60)
            .unwrap();
        expected_uris.push(u.clone());
        let p = paths.clone();
        handles.push(std::thread::spawn(move || {
            queue_pending_uri_invite(&p, &u).unwrap();
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let mut drained_all = drain_pending_uri_invites(&paths).unwrap();
    drained_all.sort();
    expected_uris.sort();
    assert_eq!(drained_all, expected_uris);

    std::fs::write(paths.pending_uri_invites_path(), "{corrupt json").unwrap();
    assert!(drain_pending_uri_invites(&paths).unwrap().is_empty());
    let corrupt_preserved = std::fs::read_dir(&paths.config_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("pending_uri_invites.corrupt.")
        });
    assert!(
        corrupt_preserved,
        "corrupt pending_uri_invites.json should be preserved instead of silently deleted"
    );

    drop(server);
}

#[test]
fn tui_config_and_theme_name_roundtrip_and_backward_compat() {
    use std::str::FromStr;

    // 1. ThemeName Display + FromStr (including aliases)
    for (input, expected) in [
        ("auto", ThemeName::Auto),
        ("default", ThemeName::Auto),
        ("nordic-dark", ThemeName::NordicDark),
        ("dark", ThemeName::NordicDark),
        ("nordic", ThemeName::NordicDark),
        ("nordic-light", ThemeName::NordicLight),
        ("light", ThemeName::NordicLight),
        ("ansi", ThemeName::Ansi),
        ("ansi16", ThemeName::Ansi),
        ("16", ThemeName::Ansi),
        ("high-contrast", ThemeName::HighContrast),
        ("hc", ThemeName::HighContrast),
        ("contrast", ThemeName::HighContrast),
    ] {
        assert_eq!(ThemeName::from_str(input).unwrap(), expected);
    }
    assert!(ThemeName::from_str("unknown-theme").is_err());

    for theme in ThemeName::ALL {
        let s = theme.to_string();
        assert_eq!(ThemeName::from_str(&s).unwrap(), *theme);
    }

    // 2. TuiConfig default & TOML round-trip
    let def = TuiConfig::default();
    assert_eq!(def.theme, ThemeName::Auto);
    assert!(!def.show_live_bitrate);

    let mut cfg = AppConfig::default();
    cfg.tui.theme = ThemeName::NordicDark;
    cfg.tui.show_live_bitrate = true;
    let encoded = toml::to_string_pretty(&cfg).unwrap();
    let decoded: AppConfig = toml::from_str(&encoded).unwrap();
    assert_eq!(decoded.tui, cfg.tui);

    // 3. Backward compatibility: legacy config.toml without [tui] section
    let legacy_toml = r#"
display_name = "Alice"
blocked_peers = []
contacts = []

[video]
fps = 60
"#;
    let legacy: AppConfig = toml::from_str(legacy_toml).unwrap();
    assert_eq!(legacy.display_name.as_deref(), Some("Alice"));
    assert_eq!(legacy.video.fps, 60);
    assert_eq!(legacy.tui, TuiConfig::default());
}

#[test]
fn allocate_unique_alias_respects_max_len_and_pending_token_persists() {
    use gander_core::config::MAX_ALIAS_LEN;

    let tmp = TempDir::new().unwrap();
    let paths = AppPaths::from_roots(
        tmp.path().join("cfg"),
        tmp.path().join("data"),
        tmp.path().join("run"),
    );
    let local_id = SecretKey::generate().public();
    let peer1 = SecretKey::generate().public();
    let peer2 = SecretKey::generate().public();
    let peer3 = SecretKey::generate().public();

    let mut cfg = AppConfig::default();
    let max_alias = "a".repeat(MAX_ALIAS_LEN);
    let e1 = cfg
        .add_contact(&paths, local_id, peer1, Some(&max_alias), None)
        .unwrap();
    assert_eq!(e1.alias.chars().count(), MAX_ALIAS_LEN);

    let e2 = cfg
        .add_contact(&paths, local_id, peer2, Some(&max_alias), None)
        .unwrap();
    assert!(e2.alias.ends_with("-2"), "got alias: {}", e2.alias);
    assert!(
        e2.alias.chars().count() <= MAX_ALIAS_LEN,
        "alias exceeded MAX_ALIAS_LEN: {} ({} chars)",
        e2.alias,
        e2.alias.chars().count()
    );

    // Updating pending_invite_token on an existing contact persists cleanly.
    assert!(
        cfg.set_pending_invite_token(&paths, peer1, Some("tok-123".into()))
            .unwrap()
    );
    let reloaded = AppConfig::load_or_init(&paths).unwrap();
    assert_eq!(
        reloaded
            .find_contact(peer1)
            .unwrap()
            .pending_invite_token
            .as_deref(),
        Some("tok-123")
    );

    // Whitespace-padded EndpointIds in config still match via parsed EndpointId comparison.
    let mut padded = reloaded;
    padded.contacts.push(gander_core::config::ContactEntry {
        id: format!("  {peer3}  "),
        alias: "padded".into(),
        added_at: 1,
        pending_invite_token: None,
    });
    assert!(padded.find_contact(peer3).is_some());
    assert!(padded.remove_contact(&paths, peer3).unwrap());
    assert!(padded.find_contact(peer3).is_none());
}

#[test]
fn invite_store_rolls_back_verify_and_consume_when_save_fails() {
    use gander_core::invite::{DEFAULT_INVITE_TTL_SECS, InviteStore, decode_invite_uri};

    let tmp = TempDir::new().unwrap();
    let paths = AppPaths::from_roots(
        tmp.path().join("cfg"),
        tmp.path().join("data"),
        tmp.path().join("run"),
    );
    let local_id = SecretKey::generate().public();
    let mut store = InviteStore::load_or_init(&paths).unwrap();
    let (entry, uri) = store
        .create_invite(local_id, Some("Alice"), Some("bob"), DEFAULT_INVITE_TTL_SECS)
        .unwrap();
    let parsed = decode_invite_uri(&uri).unwrap();

    // Replace invites.toml with a directory so persisting fails atomically.
    let invites_path = paths.invites_toml_path();
    std::fs::remove_file(&invites_path).unwrap();
    std::fs::create_dir(&invites_path).unwrap();

    let err = store.verify_and_consume(&parsed.token, entry.created_at + 1);
    assert!(err.is_err(), "save failure must return Err");

    // Restore file writability: the invite must NOT have been lost from memory.
    std::fs::remove_dir(&invites_path).unwrap();
    assert_eq!(
        store.active_invites(entry.created_at + 1).unwrap().len(),
        1,
        "failed save must restore consumed invite in memory"
    );
    let consumed = store
        .verify_and_consume(&parsed.token, entry.created_at + 1)
        .unwrap();
    assert!(consumed.is_some());
}

#[cfg(unix)]
#[test]
fn chat_store_creates_file_with_private_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().unwrap();
    let paths = AppPaths::from_roots(
        tmp.path().join("cfg"),
        tmp.path().join("data"),
        tmp.path().join("run"),
    );
    let peer = SecretKey::generate().public();
    let store = ChatStore::open_for_peer(&paths, peer).unwrap();
    let mode = std::fs::metadata(store.path()).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

#[tokio::test]
async fn ipc_reader_is_cancel_safe_across_partial_reads_in_select() {
    use gander_core::ipc::IpcReader;
    use tokio::io::AsyncWriteExt;

    let (mut writer, reader) = tokio::io::duplex(4096);
    let mut ipc_reader = IpcReader::new(reader);

    let payload = Bytes::from(vec![0xAB; 2048]);
    let expected_frame = IpcMessage::VideoFrame {
        pts_ns: 123_456_789,
        flags: FRAME_FLAG_KEYFRAME,
        data: payload.clone(),
    };

    // Serialize frame + Stop into a raw byte buffer so we can drip it in tiny chunks.
    let mut raw = Vec::new();
    write_ipc_msg(&mut raw, &expected_frame).await.unwrap();
    write_ipc_msg(&mut raw, &IpcMessage::Stop).await.unwrap();

    // Send 3 bytes (partial header), cancel read_msg() via select!, then send more partial chunks.
    writer.write_all(&raw[..3]).await.unwrap();
    let cancelled_mid_header = tokio::select! {
        res = ipc_reader.read_msg() => panic!("unexpected completion mid-header: {res:?}"),
        _ = tokio::time::sleep(std::time::Duration::from_millis(15)) => true,
    };
    assert!(cancelled_mid_header);

    // Send rest of header + half the payload, then cancel read_msg() again mid-payload.
    writer.write_all(&raw[3..1024]).await.unwrap();
    let cancelled_mid_payload = tokio::select! {
        res = ipc_reader.read_msg() => panic!("unexpected completion mid-payload: {res:?}"),
        _ = tokio::time::sleep(std::time::Duration::from_millis(15)) => true,
    };
    assert!(cancelled_mid_payload);

    // Send remaining bytes (rest of VideoFrame + entire Stop message).
    writer.write_all(&raw[1024..]).await.unwrap();
    drop(writer);

    assert_eq!(ipc_reader.read_msg().await.unwrap(), Some(expected_frame));
    assert_eq!(
        ipc_reader.read_msg().await.unwrap(),
        Some(IpcMessage::Stop)
    );
    assert_eq!(ipc_reader.read_msg().await.unwrap(), None);
}

#[test]
fn app_config_rolls_back_in_memory_state_when_save_fails() {
    let tmp = TempDir::new().unwrap();
    let paths = AppPaths::from_roots(
        tmp.path().join("cfg"),
        tmp.path().join("data"),
        tmp.path().join("run"),
    );
    let local_id = SecretKey::generate().public();
    let peer1 = SecretKey::generate().public();
    let peer2 = SecretKey::generate().public();

    let mut cfg = AppConfig::load_or_init(&paths).unwrap();
    cfg.add_contact(&paths, local_id, peer1, Some("alice"), None)
        .unwrap();
    let before = cfg.clone();

    // Block persistence by replacing config.toml with a directory.
    let cfg_path = paths.config_toml_path();
    std::fs::remove_file(&cfg_path).unwrap();
    std::fs::create_dir(&cfg_path).unwrap();

    assert!(
        cfg.add_contact(&paths, local_id, peer2, Some("bob"), None)
            .is_err()
    );
    assert_eq!(cfg, before);

    assert!(cfg.rename_contact(&paths, peer1, "alison").is_err());
    assert_eq!(cfg, before);

    assert!(cfg.remove_contact(&paths, peer1).is_err());
    assert_eq!(cfg, before);

    assert!(cfg.block_peer(&paths, local_id, peer1).is_err());
    assert_eq!(cfg, before);

    assert!(cfg.set_display_name(&paths, Some("Me")).is_err());
    assert_eq!(cfg, before);

    std::fs::remove_dir(&cfg_path).unwrap();
}
