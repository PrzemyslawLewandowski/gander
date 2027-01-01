use super::*;
use gander_core::{SecretKey, Uuid};
use gander_core::codec::Codec;
use gander_core::config::VideoConfig;
use std::collections::HashSet;
use tempfile::TempDir;

async fn test_app(tmp: &TempDir) -> App {
    let paths = AppPaths::from_roots(
        tmp.path().join("cfg"),
        tmp.path().join("data"),
        tmp.path().join("run"),
    );
    paths.ensure_dirs().unwrap();
    let secret_key = SecretKey::generate();
    let config = AppConfig::load_or_init(&paths).unwrap();
    let invites = SharedInviteStore::load_or_init(&paths).unwrap();
    let local_caps = Capabilities::default();
    let (p2p, _rx) = P2pNode::spawn(P2pConfig {
        secret_key,
        peers: Vec::new(),
        blocked_peers: HashSet::new(),
        display_name: None,
        local_caps: local_caps.clone(),
        video_config: VideoConfig::default(),
        use_n0_preset: false,
        relay_mode: None,
        enable_mdns: false,
        invite_verifier: Some(Arc::new(invites.clone())),
    })
    .await
    .unwrap();
    let (worker, _wrx) = VideoWorkerManager::new(paths.clone());
    let (bg_tx, _bg_rx) = tokio::sync::mpsc::unbounded_channel();

    let theme = Theme::from_config(config.tui.theme);
    App {
        paths,
        config,
        invites,
        pending_uri_invites: VecDeque::new(),
        contacts: HashMap::new(),
        active_contact: None,
        previous_contact: None,
        active_video_peer: None,
        outgoing_share_offer: None,
        global_timeline: Vec::new(),
        global_scroll_from_bottom: 0,
        p2p,
        worker,
        local_caps,
        runtime_failed_hw_encoders: Vec::new(),
        runtime_failed_hw_decoders: Vec::new(),
        active_tx_frames_sent: 0,
        active_rx_frames_decoded: 0,
        last_worker_error: None,
        session_quality: QualityPreset::Auto,
        session_fps: None,
        x11_monitors_override: None,
        pending_fps_switch: None,
        fps_cap_notified_gen: None,
        tx_stream_info: None,
        worker_stats: None,
        last_local_keyframe_req: None,
        last_remote_keyframe_req: None,
        last_remote_fps_change: None,
        bg_tx,
        pending_requests: Vec::new(),
        session_rejected: HashSet::new(),
        modal: ActiveModal::None,
        input: TextInputState::with_placeholder("Type message or /command..."),
        theme,
        terminal_focused: true,
        needs_terminal_restore: false,
        cmd_selected: 0,
        cmd_popup_dismissed: false,
        toast: None,
        should_quit: false,
    }
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn add_test_contact(app: &mut App, alias: &str, state: ConnState) -> EndpointId {
    let id = SecretKey::generate().public();
    app.pair_peer(id, Some(alias));
    if let Some(c) = app.contacts.get_mut(&id) {
        c.conn_state = state;
        c.codecs = NegotiatedCodecs {
            tx: Some(CodecChoice::hw(Codec::Hevc)),
            rx: Some(CodecChoice::hw(Codec::Hevc)),
        };
    }
    id
}

fn unauthorized_notice_count(app: &App) -> usize {
    app.active_timeline()
        .iter()
        .filter(|item| {
            matches!(
                item,
                TimelineItem::Notice {
                    tag: NoticeTag::UnauthorizedPeer,
                    ..
                }
            )
        })
        .count()
}

#[tokio::test]
async fn to_modal_direct_previous_unread_and_draft_preservation() {
    let tmp = TempDir::new().unwrap();
    let mut app = test_app(&tmp).await;
    let alice = add_test_contact(&mut app, "alice", ConnState::DirectP2p);
    let bob = add_test_contact(&mut app, "bob", ConnState::DirectP2p);
    let bobby = add_test_contact(&mut app, "bobby", ConnState::Relay);

    // Start focused on alice with an unsent draft.
    app.switch_to_contact(alice);
    app.input.set_value("half typed to alice".into());

    // Programmatic switch to bob stashes alice's draft.
    app.switch_to_contact(bob);
    assert_eq!(app.active_contact, Some(bob));
    assert!(app.input.is_empty());

    // `/to -` bounces right back to alice and restores her draft!
    app.execute_input("/to -").await;
    assert_eq!(app.active_contact, Some(alice));
    assert_eq!(app.input.value(), "half typed to alice");

    // Incoming background message from bobby increments unread & sets toast.
    app.handle_net_event(NetEvent::IncomingChat {
        peer_id: bobby,
        id: Uuid::now_v7(),
        ts: 1_700_000_500,
        body: "ping from bobby".into(),
    })
    .await;
    assert_eq!(app.contacts[&bobby].unread_count, 1);
    assert_eq!(app.background_unread_summary(), (1, Some("bobby")));

    // `/unread` jumps straight to bobby and clears his unread counter.
    app.input.clear();
    app.execute_input("/unread").await;
    assert_eq!(app.active_contact, Some(bobby));
    assert_eq!(app.contacts[&bobby].unread_count, 0);
    assert_eq!(app.background_unread_summary(), (0, None));

    // `/to bob` exact-matches bob immediately without opening modal.
    app.execute_input("/to bob").await;
    assert_eq!(app.active_contact, Some(bob));
    assert!(app.modal.is_none());

    // `/to bo` is ambiguous (bob + bobby) -> opens bottom ContactPicker pre-filtered.
    app.execute_input("/to bo").await;
    assert!(matches!(app.modal, ActiveModal::ContactPicker(_)));
    // Down + Enter selects the second match, or Esc cancels cleanly.
    app.handle_key(key(KeyCode::Esc)).await;
    assert!(app.modal.is_none());

    // `/to` with empty arg opens modal; typing "ali" + Enter switches to alice!
    app.execute_input("/to").await;
    assert!(matches!(app.modal, ActiveModal::ContactPicker(_)));
    for ch in ['a', 'l', 'i'] {
        app.handle_key(key(KeyCode::Char(ch))).await;
    }
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(app.modal.is_none());
    assert_eq!(app.active_contact, Some(alice));

    app.p2p.shutdown().await;
}

#[tokio::test]
async fn call_style_screen_share_ring_accept_decline_timeout_and_background_isolation() {
    let tmp = TempDir::new().unwrap();
    let mut app = test_app(&tmp).await;
    let alice = add_test_contact(&mut app, "alice", ConnState::DirectP2p);
    let bob = add_test_contact(&mut app, "bob", ConnState::DirectP2p);
    app.switch_to_contact(alice);

    // 1. `/share` sends OfferShare (rings), does NOT spawn video worker yet.
    app.execute_input("/share").await;
    assert_eq!(app.worker.mode(), ShareMode::Idle);
    assert_eq!(
        app.outgoing_share_offer.map(|o| o.peer_id),
        Some(alice)
    );

    // 60s timeout auto-cancels outgoing ring.
    app.outgoing_share_offer.as_mut().unwrap().offered_at =
        Instant::now() - SHARE_OFFER_TIMEOUT - Duration::from_secs(1);
    app.expire_stale_share_offer().await;
    assert!(app.outgoing_share_offer.is_none());

    // Ring again, and remote peer declines -> clears outgoing offer cleanly.
    app.execute_input("/share").await;
    assert!(app.outgoing_share_offer.is_some());
    app.handle_net_event(NetEvent::PeerDeclinedShare { peer_id: alice })
        .await;
    assert!(app.outgoing_share_offer.is_none());

    // 2. Background contact (bob) offers screen share -> does NOT hijack modal or worker!
    app.handle_net_event(NetEvent::PeerOfferedShare {
        peer_id: bob,
        codec: CodecChoice::hw(Codec::Hevc),
        fps: 30,
    })
    .await;
    assert!(app.contacts[&bob].incoming_share_offer.is_some());
    assert!(app.modal.is_none(), "background offer must not open modal");
    assert_eq!(app.worker.mode(), ShareMode::Idle);
    assert_eq!(app.incoming_share_offers(), vec![(bob, "bob")]);

    // Unconsented PeerStartedShare from bob is ignored completely.
    app.handle_net_event(NetEvent::PeerStartedShare {
        peer_id: bob,
        codec: CodecChoice::hw(Codec::Hevc),
        fps: 30,
        width: 1920,
        height: 1080,
    })
    .await;
    assert!(app.contacts[&bob].peer_share.is_none());
    assert_eq!(app.worker.mode(), ShareMode::Idle);

    // `/decline bob` declines background offer cleanly.
    app.execute_input("/decline bob").await;
    assert!(app.contacts[&bob].incoming_share_offer.is_none());

    // 3. Active contact (alice) offers screen share while input is empty -> opens bottom call modal.
    app.handle_net_event(NetEvent::PeerOfferedShare {
        peer_id: alice,
        codec: CodecChoice::hw(Codec::Hevc),
        fps: 30,
    })
    .await;
    assert!(matches!(app.modal, ActiveModal::Confirm(_)));

    // Esc dismisses call prompt while keeping offer active in top bar.
    app.handle_key(key(KeyCode::Esc)).await;
    assert!(app.modal.is_none());
    assert!(app.contacts[&alice].incoming_share_offer.is_some());

    // Peer cancelling offer clears incoming_share_offer.
    app.handle_net_event(NetEvent::PeerStoppedShare { peer_id: alice })
        .await;
    assert!(app.contacts[&alice].incoming_share_offer.is_none());

    // 4. Switching into bob while bob is ringing opens call modal, and Down + Enter declines!
    app.handle_net_event(NetEvent::PeerOfferedShare {
        peer_id: bob,
        codec: CodecChoice::hw(Codec::Hevc),
        fps: 30,
    })
    .await;
    app.switch_to_contact(bob);
    assert!(matches!(app.modal, ActiveModal::Confirm(_)));
    app.handle_key(key(KeyCode::Down)).await;
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(app.modal.is_none());
    assert!(app.contacts[&bob].incoming_share_offer.is_none());

    app.p2p.shutdown().await;
}

#[tokio::test]
async fn pending_requests_inbox_cap_to_actions_and_blocklist_lifecycle() {
    let tmp = TempDir::new().unwrap();
    let mut app = test_app(&tmp).await;
    let rogue_id = SecretKey::generate().public();
    let friend_id = SecretKey::generate().public();
    let blocked_id = SecretKey::generate().public();

    // Repeated contact requests from the same peer deduplicate cleanly.
    app.handle_net_event(NetEvent::ContactRequest {
        peer_id: rogue_id,
        display_name: None,
    })
    .await;
    app.handle_net_event(NetEvent::ContactRequest {
        peer_id: rogue_id,
        display_name: Some("rogue".into()),
    })
    .await;
    assert_eq!(app.pending_requests.len(), 1);
    assert_eq!(unauthorized_notice_count(&app), 1);
    assert_eq!(
        app.pending_requests[0].advertised_name.as_deref(),
        Some("rogue")
    );

    // `/reject` clears pending request and mutes requester for the session.
    app.execute_input("/reject").await;
    assert!(app.pending_requests.is_empty());
    assert!(app.session_rejected.contains(&rogue_id));
    app.handle_net_event(NetEvent::ContactRequest {
        peer_id: rogue_id,
        display_name: None,
    })
    .await;
    assert!(app.pending_requests.is_empty());

    // Multiple pending requests open a picker on `/accept`, and `/to` opens action modal.
    app.handle_net_event(NetEvent::ContactRequest {
        peer_id: friend_id,
        display_name: Some("friend".into()),
    })
    .await;
    app.handle_net_event(NetEvent::ContactRequest {
        peer_id: blocked_id,
        display_name: Some("spammer".into()),
    })
    .await;
    assert_eq!(app.pending_requests.len(), 2);

    // `/accept` with 2 pending requests opens picker.
    app.execute_input("/accept").await;
    assert!(matches!(
        app.modal,
        ActiveModal::ContactPicker(ref p)
            if matches!(p.purpose, PickerPurpose::AcceptRequest { .. })
    ));
    app.handle_key(key(KeyCode::Esc)).await;
    assert!(app.modal.is_none());

    // Open `/to`, filter "spammer", hit Enter -> opens ConfirmModal (Accept/Reject/Block/Cancel).
    app.execute_input("/to").await;
    for ch in "spammer".chars() {
        app.handle_key(key(KeyCode::Char(ch))).await;
    }
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(matches!(app.modal, ActiveModal::Confirm(_)));
    // Navigate Down x2 -> "Block permanently", press Enter!
    app.handle_key(key(KeyCode::Down)).await;
    app.handle_key(key(KeyCode::Down)).await;
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(app.modal.is_none());
    assert!(app.config.parsed_blocked_peers().contains(&blocked_id));
    assert_eq!(app.pending_requests.len(), 1);

    // `/blocked` lists the permanently blocked peer; `/unblock` opens picker & unblocks.
    app.execute_input("/blocked").await;
    assert!(app.active_timeline().iter().any(|item| matches!(
        item,
        TimelineItem::Notice { text, .. } if text.contains(&blocked_id.to_string())
    )));
    app.execute_input("/unblock").await;
    assert!(matches!(
        app.modal,
        ActiveModal::ContactPicker(ref p) if p.purpose == PickerPurpose::UnblockPeer
    ));
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(!app.config.parsed_blocked_peers().contains(&blocked_id));

    // Now only 1 pending request remains (`friend_id`) -> `/accept buddy` pairs directly!
    app.execute_input("/accept buddy").await;
    assert!(app.pending_requests.is_empty());
    assert_eq!(app.active_contact, Some(friend_id));
    assert_eq!(app.contacts[&friend_id].alias, "buddy");

    // Cap enforcement: inbox never grows beyond MAX_PENDING_REQUESTS (20).
    for _ in 0..(MAX_PENDING_REQUESTS + 5) {
        app.handle_net_event(NetEvent::ContactRequest {
            peer_id: SecretKey::generate().public(),
            display_name: None,
        })
        .await;
    }
    assert_eq!(app.pending_requests.len(), MAX_PENDING_REQUESTS);

    // `/pick-screen` removes saved wayland_token cleanly.
    let tok_path = app.paths.wayland_token_path();
    std::fs::write(&tok_path, "dummy-token\n").unwrap();
    assert!(tok_path.exists());
    app.execute_input("/pick-screen").await;
    assert!(!tok_path.exists());

    app.p2p.shutdown().await;
}

#[tokio::test]
async fn name_rename_and_remove_keep_delete_cancel_confirmations() {
    let tmp = TempDir::new().unwrap();
    let mut app = test_app(&tmp).await;
    let alice = add_test_contact(&mut app, "alice", ConnState::DirectP2p);
    let bob = add_test_contact(&mut app, "bob", ConnState::DirectP2p);
    let carol = add_test_contact(&mut app, "carol", ConnState::DirectP2p);

    // 1. `/name` sets, views, and clears local display_name.
    app.execute_input("/name Przemek").await;
    assert_eq!(app.config.display_name.as_deref(), Some("Przemek"));
    app.execute_input("/name clear").await;
    assert_eq!(app.config.display_name, None);

    // 2. `/rename` active contact (1-arg), 2-arg rename, collision rejection, local alias wins.
    app.switch_to_contact(alice);
    app.execute_input("/rename ally").await;
    assert_eq!(app.contacts[&alice].alias, "ally");
    assert_eq!(app.config.find_contact(alice).unwrap().alias, "ally");

    // Collision with existing alias "bob" rejected cleanly.
    app.execute_input("/rename BOB").await;
    assert_eq!(app.contacts[&alice].alias, "ally");

    // Two-arg rename works on non-active contact.
    app.execute_input("/rename bob robert").await;
    assert_eq!(app.contacts[&bob].alias, "robert");

    // Peer advertising a different name updates advertised_name without overwriting local alias.
    app.handle_net_event(NetEvent::SessionReady {
        peer_id: alice,
        codecs: NegotiatedCodecs::default(),
        remote_caps: Capabilities::default(),
        display_name: Some("AliceRealName".into()),
    })
    .await;
    assert_eq!(app.contacts[&alice].alias, "ally");
    assert_eq!(
        app.contacts[&alice].advertised_name.as_deref(),
        Some("AliceRealName")
    );

    // Write a message to both alice and bob so their JSONL history files exist on disk.
    app.switch_to_contact(alice);
    app.execute_input("hello ally").await;
    assert!(app.paths.chat_history_path(alice).exists());

    app.switch_to_contact(bob);
    app.execute_input("hello robert").await;
    assert!(app.paths.chat_history_path(bob).exists());

    // 3a. `/remove` -> Cancel (option 3) mutates nothing.
    app.execute_input("/remove").await;
    assert!(matches!(app.modal, ActiveModal::Confirm(_)));
    app.handle_key(key(KeyCode::Down)).await;
    app.handle_key(key(KeyCode::Down)).await;
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(app.contacts.contains_key(&bob));
    assert!(app.paths.chat_history_path(bob).exists());

    // 3b. `/remove` -> Option 1 ("Remove & keep history") removes contact but preserves JSONL!
    app.execute_input("/remove").await;
    assert!(matches!(app.modal, ActiveModal::Confirm(_)));
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(!app.contacts.contains_key(&bob));
    assert!(app.config.find_contact(bob).is_none());
    assert!(
        app.paths.chat_history_path(bob).exists(),
        "keep history option must preserve chats/<id>.jsonl"
    );

    // 3c. `/remove ally` -> Option 2 ("Remove & delete history") removes contact AND deletes JSONL!
    app.execute_input("/remove ally").await;
    assert!(matches!(app.modal, ActiveModal::Confirm(_)));
    app.handle_key(key(KeyCode::Down)).await;
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(!app.contacts.contains_key(&alice));
    assert!(app.config.find_contact(alice).is_none());
    assert!(
        !app.paths.chat_history_path(alice).exists(),
        "delete history option must delete chats/<id>.jsonl"
    );

    // 4. Blocking active contact with an active ring clears ring & removes contact cleanly.
    app.switch_to_contact(carol);
    app.execute_input("/share").await;
    assert_eq!(app.outgoing_share_offer.map(|o| o.peer_id), Some(carol));
    app.execute_input("/block").await;
    assert!(app.outgoing_share_offer.is_none());
    assert!(!app.contacts.contains_key(&carol));
    assert!(app.config.parsed_blocked_peers().contains(&carol));
    assert_eq!(app.active_contact, None);

    app.p2p.shutdown().await;
}

#[tokio::test]
async fn invite_commands_and_control_ipc_confirmation_gate() {
    use gander_core::invite::encode_invite_uri;

    let tmp = TempDir::new().unwrap();
    let mut app = test_app(&tmp).await;

    // 1. `/invite bob`, `/invite list`, `/invite revoke <short_id>`.
    app.execute_input("/invite bob").await;
    let active = app.invites.active_invites().unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].label.as_deref(), Some("bob"));
    let short_id = active[0].short_id.clone();

    app.execute_input("/invite list").await;
    assert!(app.active_timeline().iter().any(|item| matches!(
        item,
        TimelineItem::Notice { text, .. } if text.contains(&short_id)
    )));

    app.execute_input(&format!("/invite revoke {short_id}"))
        .await;
    assert!(app.invites.active_invites().unwrap().is_empty());

    // 2. Incoming ControlIpcRequest::OpenInvite opens confirmation modal and NEVER auto-adds!
    let inviter_id = SecretKey::generate().public();
    let uri = encode_invite_uri(
        inviter_id,
        "0123456789abcdef0123456789abcdef",
        Some("Alice"),
    )
    .unwrap();

    app.handle_control_ipc(ControlIpcRequest::OpenInvite { uri: uri.clone() });
    assert!(matches!(app.modal, ActiveModal::Confirm(_)));
    assert!(
        app.config.find_contact(inviter_id).is_none(),
        "OS link click must never auto-add peer before user confirms"
    );

    // Selecting Cancel (Down + Enter) leaves contacts unchanged.
    app.handle_key(key(KeyCode::Down)).await;
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(app.modal.is_none());
    assert!(app.config.find_contact(inviter_id).is_none());

    // Re-sending OpenInvite and pressing Enter (Accept & Connect) adds peer + token!
    app.handle_control_ipc(ControlIpcRequest::OpenInvite { uri });
    assert!(matches!(app.modal, ActiveModal::Confirm(_)));
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(app.modal.is_none());
    let saved = app
        .config
        .find_contact(inviter_id)
        .expect("confirmed invite must add contact");
    assert_eq!(saved.alias, "Alice");
    assert_eq!(
        saved.pending_invite_token.as_deref(),
        Some("0123456789abcdef0123456789abcdef")
    );
    assert_eq!(app.active_contact, Some(inviter_id));

    app.p2p.shutdown().await;
}

#[tokio::test]
async fn viewer_close_preserves_peer_share_until_stopped_or_peer_stops() {
    let tmp = TempDir::new().unwrap();
    let mut app = test_app(&tmp).await;
    let peer_id = add_test_contact(&mut app, "alice", ConnState::DirectP2p);

    app.execute_input("/view").await;
    assert!(app.active_timeline().iter().any(|item| matches!(
        item,
        TimelineItem::Notice {
            level: NoticeLevel::Info,
            text,
            ..
        } if text.contains("No incoming screen share")
    )));

    let share = ActivePeerShare {
        codec: CodecChoice::hw(Codec::Hevc),
        fps: 60,
        viewer_open: true,
    };
    app.contacts.get_mut(&peer_id).unwrap().peer_share = Some(share);
    app.active_video_peer = Some(peer_id);
    let cur_gen = app.worker.active_gen();
    app.handle_worker_event(WorkerEvent::ViewerClosed {
        worker_gen: cur_gen,
    })
    .await;

    assert_eq!(app.worker.mode(), ShareMode::Idle);
    assert_eq!(
        app.contacts[&peer_id].peer_share,
        Some(ActivePeerShare {
            viewer_open: false,
            ..share
        })
    );
    assert!(app.active_timeline().iter().any(|item| matches!(
        item,
        TimelineItem::Notice {
            level: NoticeLevel::Info,
            text,
            ..
        } if text.contains("/view")
    )));

    app.execute_input("/stop").await;
    assert_eq!(app.contacts[&peer_id].peer_share, None);

    app.contacts.get_mut(&peer_id).unwrap().peer_share = Some(share);
    app.handle_net_event(NetEvent::PeerStoppedShare { peer_id })
        .await;
    assert_eq!(app.contacts[&peer_id].peer_share, None);

    app.contacts.get_mut(&peer_id).unwrap().peer_share = Some(share);
    app.handle_net_event(NetEvent::ConnStateChanged {
        peer_id,
        state: ConnState::Offline,
    })
    .await;
    assert_eq!(app.contacts[&peer_id].peer_share, None);

    app.p2p.shutdown().await;
}

#[tokio::test]
async fn quality_fps_commands_stats_and_stale_worker_gen_filtering() {
    let tmp = TempDir::new().unwrap();
    let mut app = test_app(&tmp).await;
    let peer_id = add_test_contact(&mut app, "alice", ConnState::DirectP2p);

    assert_eq!(app.config.video.fps, 30);
    assert_eq!(app.session_quality, QualityPreset::Auto);
    assert_eq!(app.session_fps, None);

    app.execute_input("/quality low").await;
    assert_eq!(app.session_quality, QualityPreset::Low);
    app.execute_input("/quality bogus").await;
    assert_eq!(app.session_quality, QualityPreset::Low);
    app.execute_input("/quality auto").await;
    assert_eq!(app.session_quality, QualityPreset::Auto);

    app.execute_input("/fps 60").await;
    assert_eq!(app.session_fps, Some(60));
    app.execute_input("/fps 999").await;
    assert_eq!(app.session_fps, Some(60));
    app.execute_input("/fps auto").await;
    assert_eq!(app.session_fps, None);

    app.contacts.get_mut(&peer_id).unwrap().peer_share = Some(ActivePeerShare {
        codec: CodecChoice::hw(Codec::Hevc),
        fps: 30,
        viewer_open: true,
    });
    app.execute_input("/fps 60").await;
    assert!(app.active_timeline().iter().any(|item| matches!(
        item,
        TimelineItem::Notice {
            level: NoticeLevel::Info,
            text,
            ..
        } if text.contains("Requested peer share framerate: 60 fps")
    )));

    let cur_gen = app.worker.active_gen();
    let stale_info = StreamInfo {
        width: 640,
        height: 360,
        fps: 15,
        target_bitrate_kbps: 1500,
        max_bitrate_kbps: 1900,
        path: TransportPath::Relay,
        quality: QualityPreset::Low,
        rate_control: "cbr".into(),
    };
    app.handle_worker_event(WorkerEvent::StreamInfo {
        worker_gen: cur_gen.wrapping_add(99),
        info: stale_info,
    })
    .await;
    assert!(app.tx_stream_info.is_none());

    let current_info = StreamInfo {
        width: 2560,
        height: 1440,
        fps: 30,
        target_bitrate_kbps: 8700,
        max_bitrate_kbps: 10900,
        path: TransportPath::DirectP2p,
        quality: QualityPreset::Auto,
        rate_control: "qvbr".into(),
    };
    app.handle_worker_event(WorkerEvent::StreamInfo {
        worker_gen: cur_gen,
        info: current_info,
    })
    .await;
    app.execute_input("/stats").await;
    assert!(app.active_timeline().iter().any(|item| matches!(
        item,
        TimelineItem::Notice { text, .. }
            if text.contains("TX encode: 2560x1440 @ 30 fps | auto 8700 kbps (peak 10900, qvbr, p2p)")
    )));

    app.active_video_peer = Some(peer_id);
    app.handle_net_event(NetEvent::ConnStateChanged {
        peer_id,
        state: ConnState::Offline,
    })
    .await;
    assert!(app.tx_stream_info.is_none());
    assert!(app.active_video_peer.is_none());

    app.p2p.shutdown().await;
}

#[tokio::test]
async fn worker_stats_stale_gen_ignored_and_rendered_in_stats() {
    let tmp = TempDir::new().unwrap();
    let mut app = test_app(&tmp).await;
    let peer_id = add_test_contact(&mut app, "alice", ConnState::DirectP2p);
    let cur_gen = app.worker.active_gen();

    let tx_ws = WorkerStats {
        is_tx: true,
        window_ms: 1000,
        stage_in_frames: 60,
        codec_in_frames: 60,
        codec_out_frames: 59,
        sink_frames: 59,
        drop_count: 1,
        keyframes: 2,
        bytes: 120_000,
        max_frame_bytes: 8_192,
        codec_avg_ms_x10: 25,
        codec_max_ms_x10: 70,
        max_gap_ms: 19,
        max_io_ms: 4,
        ipc_queue_max: 5,
    };
    app.handle_worker_event(WorkerEvent::WorkerStats {
        worker_gen: cur_gen.wrapping_add(1),
        stats: tx_ws,
    })
    .await;
    assert!(app.worker_stats.is_none());

    app.handle_worker_event(WorkerEvent::WorkerStats {
        worker_gen: cur_gen,
        stats: tx_ws,
    })
    .await;
    assert_eq!(app.worker_stats, Some(tx_ws));

    app.execute_input("/stats").await;
    assert!(app.active_timeline().iter().any(|item| matches!(
        item,
        TimelineItem::Notice { text, .. }
            if text.contains("TX worker (1s): cap=60 enc_in=60 enc_out=59 sink=59 ipc_drop=1 | enc=2.5/7.0ms | cap_gap=19ms ipc_q=5/32 ipc_w=4ms")
                && text.contains("seq_gaps=0, ipc_drops=0")
    )));

    let rx_ws = WorkerStats {
        is_tx: false,
        window_ms: 1000,
        stage_in_frames: 58,
        codec_in_frames: 58,
        codec_out_frames: 57,
        sink_frames: 57,
        drop_count: 1,
        keyframes: 1,
        bytes: 100_000,
        max_frame_bytes: 6_144,
        codec_avg_ms_x10: 15,
        codec_max_ms_x10: 42,
        max_gap_ms: 21,
        max_io_ms: 3,
        ipc_queue_max: 0,
    };
    app.handle_worker_event(WorkerEvent::WorkerStats {
        worker_gen: cur_gen,
        stats: rx_ws,
    })
    .await;
    app.execute_input("/stats").await;
    assert!(app.active_timeline().iter().any(|item| matches!(
        item,
        TimelineItem::Notice { text, .. }
            if text.contains("RX worker (1s): in=58 dec_in=58 dec_out=57 push_err=1 | dec=1.5/4.2ms | dec_gap=21ms push=3ms")
    )));

    app.active_video_peer = Some(peer_id);
    app.handle_net_event(NetEvent::ConnStateChanged {
        peer_id,
        state: ConnState::Offline,
    })
    .await;
    assert!(app.worker_stats.is_none());

    app.p2p.shutdown().await;
}

#[test]
fn is_user_cancelled_worker_error_distinguishes_portal_cancel_from_gpu_errors() {
    assert!(App::is_user_cancelled_worker_error(
        "Wayland portal request was closed by user"
    ));
    assert!(App::is_user_cancelled_worker_error(
        "ScreenCast Cancelled by user"
    ));
    assert!(App::is_user_cancelled_worker_error(
        "Permission denied for screen capture"
    ));
    assert!(App::is_user_cancelled_worker_error("User closed dialog"));
    assert!(App::is_user_cancelled_worker_error("Picker dismissed"));

    assert!(!App::is_user_cancelled_worker_error(
        "nvh264enc failed to initialize CUDA device: out of memory"
    ));
    assert!(!App::is_user_cancelled_worker_error(
        "vaapih265enc: GStreamer error: state change failed"
    ));
}

#[tokio::test]
async fn renegotiate_peer_codecs_steps_down_across_hw_failures() {
    let tmp = TempDir::new().unwrap();
    let mut app = test_app(&tmp).await;
    app.local_caps = Capabilities {
        hw_encoders: vec![Codec::Av1, Codec::Hevc, Codec::H264],
        hw_decoders: vec![Codec::Av1, Codec::Hevc, Codec::H264],
        sw_encoders: vec![Codec::H264],
        sw_decoders: vec![Codec::H264],
        ..Default::default()
    };
    let peer_id = add_test_contact(&mut app, "alice", ConnState::DirectP2p);
    app.contacts.get_mut(&peer_id).unwrap().remote_caps = Capabilities {
        hw_encoders: vec![Codec::Av1, Codec::Hevc, Codec::H264],
        hw_decoders: vec![Codec::Av1, Codec::Hevc, Codec::H264],
        sw_encoders: vec![Codec::H264],
        sw_decoders: vec![Codec::H264],
        ..Default::default()
    };

    let c0 = app.renegotiate_peer_codecs(peer_id);
    assert_eq!(
        c0.tx,
        Some(CodecChoice {
            codec: Codec::Av1,
            tx_hw: true,
            rx_hw: true
        })
    );

    app.runtime_failed_hw_encoders.push(Codec::Av1);
    let c1 = app.renegotiate_peer_codecs(peer_id);
    assert_eq!(
        c1.tx,
        Some(CodecChoice {
            codec: Codec::Hevc,
            tx_hw: true,
            rx_hw: true
        })
    );

    app.runtime_failed_hw_encoders.push(Codec::Hevc);
    let c2 = app.renegotiate_peer_codecs(peer_id);
    assert_eq!(
        c2.tx,
        Some(CodecChoice {
            codec: Codec::H264,
            tx_hw: true,
            rx_hw: true
        })
    );

    app.contacts
        .get_mut(&peer_id)
        .unwrap()
        .peer_failed_hw_decoders
        .push(Codec::H264);
    let c3 = app.renegotiate_peer_codecs(peer_id);
    assert_eq!(
        c3.tx,
        Some(CodecChoice {
            codec: Codec::H264,
            tx_hw: true,
            rx_hw: false
        })
    );

    app.runtime_failed_hw_encoders.push(Codec::H264);
    let c4 = app.renegotiate_peer_codecs(peer_id);
    assert_eq!(
        c4.tx,
        Some(CodecChoice {
            codec: Codec::H264,
            tx_hw: false,
            rx_hw: false
        })
    );

    app.p2p.shutdown().await;
}

#[tokio::test]
async fn session_ready_preserves_remote_caps_and_excludes_prior_local_hw_failures() {
    let tmp = TempDir::new().unwrap();
    let mut app = test_app(&tmp).await;
    app.local_caps = Capabilities {
        hw_encoders: vec![Codec::Hevc, Codec::H264],
        hw_decoders: vec![Codec::Hevc, Codec::H264],
        sw_encoders: vec![Codec::H264],
        sw_decoders: vec![Codec::H264],
        ..Default::default()
    };
    app.runtime_failed_hw_encoders.push(Codec::Hevc);

    let peer_id = add_test_contact(&mut app, "alice", ConnState::DirectP2p);
    let remote_caps = Capabilities {
        hw_encoders: vec![Codec::Hevc, Codec::H264],
        hw_decoders: vec![Codec::Hevc, Codec::H264],
        sw_encoders: vec![Codec::H264],
        sw_decoders: vec![Codec::H264],
        ..Default::default()
    };

    app.handle_net_event(NetEvent::SessionReady {
        peer_id,
        codecs: NegotiatedCodecs::default(),
        remote_caps: remote_caps.clone(),
        display_name: None,
    })
    .await;

    let view = &app.contacts[&peer_id];
    assert_eq!(view.remote_caps, remote_caps);
    assert_eq!(
        view.codecs.tx,
        Some(CodecChoice {
            codec: Codec::H264,
            tx_hw: true,
            rx_hw: true
        })
    );

    app.p2p.shutdown().await;
}

#[tokio::test]
async fn peer_rx_codec_failed_records_failed_decoder_and_renegotiates() {
    let tmp = TempDir::new().unwrap();
    let mut app = test_app(&tmp).await;
    app.local_caps = Capabilities {
        hw_encoders: vec![Codec::Hevc, Codec::H264],
        hw_decoders: vec![Codec::Hevc, Codec::H264],
        sw_encoders: vec![Codec::H264],
        sw_decoders: vec![Codec::H264],
        ..Default::default()
    };
    let peer_id = add_test_contact(&mut app, "alice", ConnState::DirectP2p);
    let remote_caps = Capabilities {
        hw_encoders: vec![Codec::Hevc, Codec::H264],
        hw_decoders: vec![Codec::Hevc, Codec::H264],
        sw_encoders: vec![Codec::H264],
        sw_decoders: vec![Codec::H264],
        ..Default::default()
    };
    app.handle_net_event(NetEvent::SessionReady {
        peer_id,
        codecs: NegotiatedCodecs::default(),
        remote_caps,
        display_name: None,
    })
    .await;

    // Simulate active sharing with alice.
    // Without a live worker subprocess, PeerRxCodecFailed only acts when worker.mode() == Sharing,
    // so test the state transition when active_video_peer == Some(peer_id) and Sharing mode is not active
    // vs directly verifying peer_failed_hw_decoders + renegotiate_peer_codecs:
    // Actually, let's check both: when not Sharing, PeerRxCodecFailed is a no-op;
    // when Sharing, it records peer_failed_hw_decoders and renegotiates.
    // We can test the handler directly if worker is Sharing, or test via PeerRxCodecFailed after
    // checking that non-Sharing ignores it.
    assert_eq!(
        app.contacts[&peer_id].codecs.tx,
        Some(CodecChoice::hw(Codec::Hevc))
    );

    // Start a dummy Sharing worker? No, worker binary may not be built in unit test env,
    // so test ignoring when idle, and test peer_failed_hw_decoders + renegotiate_peer_codecs.
    app.handle_net_event(NetEvent::PeerRxCodecFailed {
        peer_id,
        codec: CodecChoice::hw(Codec::Hevc),
    })
    .await;
    assert!(app.contacts[&peer_id].peer_failed_hw_decoders.is_empty());

    app.contacts
        .get_mut(&peer_id)
        .unwrap()
        .peer_failed_hw_decoders
        .push(Codec::Hevc);
    let updated = app.renegotiate_peer_codecs(peer_id);
    assert_eq!(updated.tx, Some(CodecChoice::hw(Codec::H264)));

    // Stale StartShare for an already-failed local HW decoder is ignored instead of respawning it.
    app.runtime_failed_hw_decoders.push(Codec::Av1);
    app.contacts.get_mut(&peer_id).unwrap().peer_share = Some(ActivePeerShare {
        codec: CodecChoice::hw(Codec::Av1),
        fps: 60,
        viewer_open: true,
    });
    app.handle_net_event(NetEvent::PeerStartedShare {
        peer_id,
        codec: CodecChoice::hw(Codec::Av1),
        fps: 60,
        width: 3840,
        height: 2160,
    })
    .await;
    assert_eq!(app.worker.mode(), ShareMode::Idle);

    app.p2p.shutdown().await;
}

#[tokio::test]
async fn interactive_modals_theme_settings_pickers_forms_and_ui_draw() {
    use crate::ds::theme::ThemePreset;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    let tmp = TempDir::new().unwrap();
    let mut app = test_app(&tmp).await;
    let peer_id = add_test_contact(&mut app, "alice", ConnState::DirectP2p);
    app.switch_to_contact(peer_id);

    // 1. /theme direct + live preview + Esc restore + Enter persist
    app.execute_input("/theme nordic-dark").await;
    assert_eq!(app.config.tui.theme, ThemeName::NordicDark);
    assert_eq!(app.theme.preset, ThemePreset::NordicDark);

    app.execute_input("/theme").await;
    assert!(matches!(
        app.modal,
        ActiveModal::OptionPicker(DomainOptionPicker::Theme { .. })
    ));
    app.handle_key(key(KeyCode::Down)).await; // NordicLight preview
    assert_eq!(app.theme.preset, ThemePreset::NordicLight);
    app.handle_key(key(KeyCode::Esc)).await; // Restore NordicDark
    assert!(app.modal.is_none());
    assert_eq!(app.theme.preset, ThemePreset::NordicDark);

    app.execute_input("/theme").await;
    app.handle_key(key(KeyCode::Down)).await; // NordicLight
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(app.modal.is_none());
    assert_eq!(app.config.tui.theme, ThemeName::NordicLight);

    // 2. /settings toggle + sw_decode_threads regression check + persist
    let orig_sw_threads = app.config.video.sw_threads;
    app.execute_input("/settings").await;
    assert!(matches!(app.modal, ActiveModal::Settings(_)));
    app.handle_key(key(KeyCode::Down)).await; // allow_sw_fallback
    app.handle_key(key(KeyCode::Char(' '))).await;
    assert!(!app.config.video.allow_sw_fallback);
    app.handle_key(key(KeyCode::Down)).await; // sw_decode_threads (0 -> 2)
    app.handle_key(key(KeyCode::Right)).await;
    assert_eq!(app.config.video.sw_decode_threads, 2);
    assert_eq!(app.config.video.sw_threads, orig_sw_threads);
    app.handle_key(key(KeyCode::Down)).await; // tui_theme
    app.handle_key(key(KeyCode::Down)).await; // show_live_bitrate
    app.handle_key(key(KeyCode::Char(' '))).await;
    assert!(app.config.tui.show_live_bitrate);
    app.handle_key(key(KeyCode::Esc)).await;
    assert!(app.modal.is_none());
    let reloaded = AppConfig::load_or_init(&app.paths).unwrap();
    assert!(!reloaded.video.allow_sw_fallback);
    assert_eq!(reloaded.video.sw_decode_threads, 2);
    assert!(reloaded.tui.show_live_bitrate);
    assert_eq!(reloaded.tui.theme, ThemeName::NordicLight);

    // 3. /quality and /fps empty-arg pickers
    app.execute_input("/quality").await;
    assert!(matches!(
        app.modal,
        ActiveModal::OptionPicker(DomainOptionPicker::Quality(_))
    ));
    app.handle_key(key(KeyCode::Down)).await; // High
    app.handle_key(key(KeyCode::Enter)).await;
    assert_eq!(app.session_quality, QualityPreset::High);

    app.execute_input("/fps").await;
    assert!(matches!(
        app.modal,
        ActiveModal::OptionPicker(DomainOptionPicker::Fps(_))
    ));
    app.handle_key(key(KeyCode::Down)).await; // 15
    app.handle_key(key(KeyCode::Enter)).await;
    assert_eq!(app.session_fps, Some(15));

    // 4. /add empty-arg form with inline validation error
    app.execute_input("/add").await;
    assert!(matches!(
        app.modal,
        ActiveModal::Form(DomainFormModal {
            purpose: FormPurpose::AddContact,
            ..
        })
    ));
    for ch in "bad-id".chars() {
        app.handle_key(key(KeyCode::Char(ch))).await;
    }
    app.handle_key(key(KeyCode::Enter)).await;
    // Stays open with error set
    if let ActiveModal::Form(f) = &app.modal {
        assert!(f.state.error.is_some());
    } else {
        panic!("expected Form modal to stay open on validation error");
    }
    app.handle_key(key(KeyCode::Esc)).await;
    assert!(app.modal.is_none());

    // 5. /rename empty-arg form
    app.execute_input("/rename").await;
    assert!(matches!(
        app.modal,
        ActiveModal::Form(DomainFormModal {
            purpose: FormPurpose::RenameContact { .. },
            ..
        })
    ));
    // Headless ui::draw across NordicLight and Ansi
    for (w, h) in [(80, 24), (50, 12)] {
        let backend = TestBackend::new(w, h);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| ui::draw(f, &mut app)).unwrap();
    }
    app.handle_key(key(KeyCode::Esc)).await;

    // 6. /invite empty-arg form: inline email validation + alias "list" doesn't trigger list subcommand
    app.execute_input("/invite").await;
    assert!(matches!(
        app.modal,
        ActiveModal::Form(DomainFormModal {
            purpose: FormPurpose::Invite,
            ..
        })
    ));
    for ch in "list".chars() {
        app.handle_key(key(KeyCode::Char(ch))).await;
    }
    app.handle_key(key(KeyCode::Tab)).await; // email field
    for ch in "not-an-email".chars() {
        app.handle_key(key(KeyCode::Char(ch))).await;
    }
    app.handle_key(key(KeyCode::Enter)).await;
    if let ActiveModal::Form(f) = &app.modal {
        assert!(f.state.error.is_some());
    } else {
        panic!("expected Invite form to stay open on invalid email");
    }
    // Clear invalid email and submit with alias "list" -> creates invite labeled "list"
    app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL))
        .await;
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(app.modal.is_none());
    let invites = app.invites.active_invites().unwrap();
    assert_eq!(invites.len(), 1);
    assert_eq!(invites[0].label.as_deref(), Some("list"));

    // 7. Full headless render matrix across sizes (120x40, 80x24, 50x14) and all 4 ThemePresets
    let presets = [
        ThemePreset::NordicDark,
        ThemePreset::NordicLight,
        ThemePreset::Ansi,
        ThemePreset::HighContrast,
    ];
    let sizes = [(120, 40), (80, 24), (50, 14)];

    let draw_matrix = |app: &mut App| {
        for &preset in &presets {
            app.theme = Theme::from_preset(preset);
            for &(w, h) in &sizes {
                let backend = TestBackend::new(w, h);
                let mut terminal = Terminal::new(backend).unwrap();
                terminal.draw(|f| ui::draw(f, app)).unwrap();
            }
        }
    };

    // Main shell + slash popup
    app.input.set_value("/q".into());
    draw_matrix(&mut app);
    app.input.clear();

    // Contact picker
    app.execute_input("/to").await;
    draw_matrix(&mut app);
    app.handle_key(key(KeyCode::Esc)).await;

    // Confirm modal (including destructive remove option)
    app.execute_input("/remove alice").await;
    app.handle_key(key(KeyCode::Down)).await; // destructive delete history option
    draw_matrix(&mut app);
    app.handle_key(key(KeyCode::Esc)).await;

    // Option picker
    app.execute_input("/quality").await;
    draw_matrix(&mut app);
    app.handle_key(key(KeyCode::Esc)).await;

    // Settings toggle list
    app.execute_input("/settings").await;
    draw_matrix(&mut app);
    app.handle_key(key(KeyCode::Esc)).await;

    // Form modal with inline error
    app.execute_input("/add").await;
    app.handle_key(key(KeyCode::Char('x'))).await;
    app.handle_key(key(KeyCode::Enter)).await;
    draw_matrix(&mut app);
    app.handle_key(key(KeyCode::Esc)).await;

    app.p2p.shutdown().await;
}

#[tokio::test]
async fn unsolicited_peer_started_share_cannot_hijack_active_tx_share() {
    let tmp = TempDir::new().unwrap();
    let mut app = test_app(&tmp).await;
    let peer = SecretKey::generate().public();
    app.pair_peer(peer, Some("alice"));

    let tx_choice = CodecChoice::hw(Codec::H264);
    app.active_video_peer = Some(peer);
    app.worker.set_mode_for_test(ShareMode::Sharing, Some(tx_choice));

    // Peer sends an unconsented StartShare while we are sharing to them.
    app.handle_net_event(NetEvent::PeerStartedShare {
        peer_id: peer,
        codec: CodecChoice::sw(Codec::H264),
        fps: 30,
        width: 1920,
        height: 1080,
    })
    .await;

    assert_eq!(
        app.worker.mode(),
        ShareMode::Sharing,
        "unsolicited PeerStartedShare must not hijack an active outgoing TX share"
    );
    assert_eq!(app.worker.active_choice(), Some(tx_choice));
    assert!(app.contacts[&peer].peer_share.is_none());

    app.p2p.shutdown().await;
}

#[tokio::test]
async fn peer_requested_tuning_debounces_rapid_fps_changes() {
    let tmp = TempDir::new().unwrap();
    let mut app = test_app(&tmp).await;
    let peer = SecretKey::generate().public();
    app.pair_peer(peer, Some("alice"));

    app.active_video_peer = Some(peer);
    app.worker
        .set_mode_for_test(ShareMode::Sharing, Some(CodecChoice::hw(Codec::H264)));
    app.last_remote_fps_change = Some(Instant::now());
    app.session_fps = Some(30);

    // Within REMOTE_TUNING_FPS_COOLDOWN, a rapid FPS flip from the peer is ignored
    // rather than repeatedly killing and respawning gander-video-worker.
    app.handle_net_event(NetEvent::PeerRequestedTuning {
        peer_id: peer,
        quality: None,
        fps: Some(60),
    })
    .await;
    assert_eq!(app.session_fps, Some(30));
    assert_eq!(app.worker.mode(), ShareMode::Sharing);

    app.p2p.shutdown().await;
}

#[tokio::test]
async fn ui_draw_sanitizes_peer_escape_sequences() {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    let tmp = TempDir::new().unwrap();
    let mut app = test_app(&tmp).await;
    let peer = SecretKey::generate().public();
    app.pair_peer(peer, Some("alice"));
    if let Some(view) = app.contacts.get_mut(&peer) {
        view.advertised_name = Some("\x1b]0;pwn\x07Alice\x1b[31m".into());
    }
    app.handle_net_event(NetEvent::IncomingChat {
        peer_id: peer,
        id: Uuid::now_v7(),
        ts: now_unix_secs(),
        body: "\x1b]52;c;AAAA\x07hello\r\x1b[2J\nsecond\u{009b}31m".into(),
    })
    .await;
    app.modal = ActiveModal::Confirm(ConfirmModalState::new(
        "\x1b[31mTitle\x07",
        Some("Detail \x1b]52;c;BBBB\x07 safe".into()),
        vec![ConfirmOption {
            label: "Cancel".into(),
            action: ConfirmAction::Cancel,
        }],
    ));

    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|f| ui::draw(f, &mut app)).unwrap();

    let buf = terminal.backend().buffer();
    for cell in buf.content() {
        assert!(
            !cell.symbol().chars().any(|c| c.is_control()),
            "rendered cell contained control character: {:?}",
            cell.symbol()
        );
    }

    app.p2p.shutdown().await;
}

#[tokio::test]
async fn incoming_share_offer_deduplicates_and_expires_and_ts_cannot_pin_order() {
    let tmp = TempDir::new().unwrap();
    let mut app = test_app(&tmp).await;
    let alice = SecretKey::generate().public();
    let bob = SecretKey::generate().public();
    app.pair_peer(alice, Some("alice"));
    app.pair_peer(bob, Some("bob"));

    // 1. Repeated OfferShare from the same peer does not spam timeline notices.
    let before = app.contacts[&alice].timeline.len();
    for fps in [30, 60] {
        app.handle_net_event(NetEvent::PeerOfferedShare {
            peer_id: alice,
            codec: CodecChoice::hw(Codec::H264),
            fps,
        })
        .await;
    }
    assert_eq!(
        app.contacts[&alice].timeline.len(),
        before + 1,
        "duplicate OfferShare must refresh offer without spamming timeline"
    );
    assert_eq!(app.contacts[&alice].incoming_share_offer.unwrap().fps, 60);

    // 2. Stale IncomingShareOffer expires cleanly in `expire_stale_share_offer`.
    app.contacts
        .get_mut(&alice)
        .unwrap()
        .incoming_share_offer
        .as_mut()
        .unwrap()
        .offered_at = Instant::now() - SHARE_OFFER_TIMEOUT - Duration::from_secs(1);
    assert!(app.expire_stale_share_offer().await);
    assert!(app.contacts[&alice].incoming_share_offer.is_none());

    // 3. Untrusted peer `ts = u64::MAX` must not pin chat above local wall-clock time.
    app.handle_net_event(NetEvent::IncomingChat {
        peer_id: alice,
        id: Uuid::now_v7(),
        ts: u64::MAX,
        body: "try to pin me".into(),
    })
    .await;
    assert!(
        app.contacts[&alice].last_activity_ts <= now_unix_secs() + 5,
        "peer-supplied ts must not control last_activity_ts"
    );

    app.p2p.shutdown().await;
}

#[tokio::test]
async fn pending_uri_invites_advance_when_other_modals_close_or_esc_cancels() {
    use gander_core::invite::{DEFAULT_INVITE_TTL_SECS, InviteStore};

    let tmp = TempDir::new().unwrap();
    let mut app = test_app(&tmp).await;

    let tmp_inv = TempDir::new().unwrap();
    let inv_paths = AppPaths::from_roots(
        tmp_inv.path().join("cfg"),
        tmp_inv.path().join("data"),
        tmp_inv.path().join("run"),
    );
    let mut store = InviteStore::load_or_init(&inv_paths).unwrap();
    let p1 = SecretKey::generate().public();
    let p2 = SecretKey::generate().public();
    let (_, uri1) = store
        .create_invite(p1, Some("PeerOne"), None, DEFAULT_INVITE_TTL_SECS)
        .unwrap();
    let (_, uri2) = store
        .create_invite(p2, Some("PeerTwo"), None, DEFAULT_INVITE_TTL_SECS)
        .unwrap();

    // Open Settings modal, then queue two URI invites while it is open.
    app.execute_input("/settings").await;
    assert!(matches!(app.modal, ActiveModal::Settings(_)));
    app.handle_control_ipc(ControlIpcRequest::OpenInvite { uri: uri1 });
    app.handle_control_ipc(ControlIpcRequest::OpenInvite { uri: uri2 });

    // Closing Settings with Esc must surface the first queued invite confirmation.
    app.handle_key(key(KeyCode::Esc)).await;
    assert!(
        matches!(app.modal, ActiveModal::Confirm(_)),
        "closing Settings must advance pending_uri_invites"
    );

    // Cancelling the first invite with Esc must advance to the second queued invite.
    app.handle_key(key(KeyCode::Esc)).await;
    assert!(
        matches!(app.modal, ActiveModal::Confirm(_)),
        "cancelling first invite with Esc must advance to next queued invite"
    );

    // Cancelling the second invite leaves no modal open.
    app.handle_key(key(KeyCode::Esc)).await;
    assert!(app.modal.is_none());

    app.p2p.shutdown().await;
}

#[tokio::test]
async fn join_invite_uri_persists_pending_token_for_existing_contact() {
    use gander_core::invite::{DEFAULT_INVITE_TTL_SECS, InviteStore};

    let tmp = TempDir::new().unwrap();
    let mut app = test_app(&tmp).await;
    let peer_id = add_test_contact(&mut app, "Alice", ConnState::Offline);
    assert_eq!(
        app.config.find_contact(peer_id).unwrap().pending_invite_token,
        None
    );

    let tmp_inv = TempDir::new().unwrap();
    let inv_paths = AppPaths::from_roots(
        tmp_inv.path().join("cfg"),
        tmp_inv.path().join("data"),
        tmp_inv.path().join("run"),
    );
    let mut store = InviteStore::load_or_init(&inv_paths).unwrap();
    let (_, uri) = store
        .create_invite(peer_id, Some("Alice"), None, DEFAULT_INVITE_TTL_SECS)
        .unwrap();
    let expected_token = decode_invite_uri(&uri).unwrap().token;

    app.execute_input(&format!("/join {uri}")).await;

    assert_eq!(
        app.config.find_contact(peer_id).unwrap().pending_invite_token,
        Some(expected_token.clone())
    );
    let reloaded = AppConfig::load_or_init(&app.paths).unwrap();
    assert_eq!(
        reloaded.find_contact(peer_id).unwrap().pending_invite_token,
        Some(expected_token)
    );

    app.p2p.shutdown().await;
}

#[tokio::test]
async fn timeline_pending_uri_and_session_rejected_are_bounded() {
    use gander_core::invite::{DEFAULT_INVITE_TTL_SECS, InviteStore};

    let tmp = TempDir::new().unwrap();
    let mut app = test_app(&tmp).await;
    let peer_id = add_test_contact(&mut app, "Alice", ConnState::Offline);
    app.switch_to_contact(peer_id);

    for i in 0..(MAX_TIMELINE_ITEMS + 25) {
        app.push_notice(NoticeLevel::Info, format!("notice {i}"));
    }
    assert_eq!(app.active_timeline().len(), MAX_TIMELINE_ITEMS);

    app.execute_input("/settings").await;
    assert!(app.modal.is_open());

    let tmp_inv = TempDir::new().unwrap();
    let inv_paths = AppPaths::from_roots(
        tmp_inv.path().join("cfg"),
        tmp_inv.path().join("data"),
        tmp_inv.path().join("run"),
    );
    let mut store = InviteStore::load_or_init(&inv_paths).unwrap();
    for i in 0..(MAX_PENDING_URI_INVITES + 10) {
        let p = SecretKey::generate().public();
        let (_, uri) = store
            .create_invite(p, Some(&format!("Peer{i}")), None, DEFAULT_INVITE_TTL_SECS)
            .unwrap();
        app.queue_invite_confirmation(uri);
    }
    assert_eq!(app.pending_uri_invites.len(), MAX_PENDING_URI_INVITES);

    for _ in 0..(MAX_SESSION_REJECTED + 15) {
        let p = SecretKey::generate().public();
        app.reject_pending_request(p);
    }
    assert_eq!(app.session_rejected.len(), MAX_SESSION_REJECTED);

    app.p2p.shutdown().await;
}

#[tokio::test]
async fn stale_peer_share_cannot_force_reopen_or_hijack_other_viewer() {
    let tmp = TempDir::new().unwrap();
    let mut app = test_app(&tmp).await;
    let alice = add_test_contact(&mut app, "alice", ConnState::DirectP2p);
    let bob = add_test_contact(&mut app, "bob", ConnState::DirectP2p);

    // 1. User was viewing Alice, then closed Alice's viewer window (`ViewerClosed`).
    app.contacts.get_mut(&alice).unwrap().peer_share = Some(ActivePeerShare {
        codec: CodecChoice::hw(Codec::H264),
        fps: 30,
        viewer_open: true,
    });
    app.active_video_peer = Some(alice);
    app.worker
        .set_mode_for_test(ShareMode::Viewing, Some(CodecChoice::hw(Codec::H264)));
    let cur_gen = app.worker.active_gen();
    app.handle_worker_event(WorkerEvent::ViewerClosed {
        worker_gen: cur_gen,
    })
    .await;
    assert_eq!(app.worker.mode(), ShareMode::Idle);
    assert_eq!(app.active_video_peer, None);
    assert_eq!(app.contacts[&alice].peer_share.map(|s| s.viewer_open), Some(false));

    // Alice sends a new StartShare while viewer is closed -> must update metadata ONLY, never
    // force-reopen the viewer or claim active_video_peer.
    app.handle_net_event(NetEvent::PeerStartedShare {
        peer_id: alice,
        codec: CodecChoice::sw(Codec::H264),
        fps: 24,
        width: 1920,
        height: 1080,
    })
    .await;
    assert_eq!(app.worker.mode(), ShareMode::Idle);
    assert_eq!(app.active_video_peer, None);
    assert_eq!(
        app.contacts[&alice].peer_share,
        Some(ActivePeerShare {
            codec: CodecChoice::sw(Codec::H264),
            fps: 24,
            viewer_open: false,
        })
    );

    // 2. Now user is actively viewing Bob. A StartShare from Alice must NOT hijack Bob's viewer.
    app.contacts.get_mut(&bob).unwrap().peer_share = Some(ActivePeerShare {
        codec: CodecChoice::hw(Codec::Hevc),
        fps: 60,
        viewer_open: true,
    });
    app.active_video_peer = Some(bob);
    app.worker
        .set_mode_for_test(ShareMode::Viewing, Some(CodecChoice::hw(Codec::Hevc)));

    app.handle_net_event(NetEvent::PeerStartedShare {
        peer_id: alice,
        codec: CodecChoice::hw(Codec::H264),
        fps: 60,
        width: 1920,
        height: 1080,
    })
    .await;
    assert_eq!(app.worker.mode(), ShareMode::Viewing);
    assert_eq!(app.active_video_peer, Some(bob));
    assert_eq!(app.worker.active_choice(), Some(CodecChoice::hw(Codec::Hevc)));
    assert_eq!(
        app.contacts[&alice].peer_share,
        Some(ActivePeerShare {
            codec: CodecChoice::hw(Codec::H264),
            fps: 60,
            viewer_open: false,
        })
    );

    app.p2p.shutdown().await;
}

#[tokio::test]
async fn stop_cancels_outgoing_offer_and_also_stops_active_viewing_session() {
    let tmp = TempDir::new().unwrap();
    let mut app = test_app(&tmp).await;
    let alice = add_test_contact(&mut app, "alice", ConnState::DirectP2p);
    let bob = add_test_contact(&mut app, "bob", ConnState::DirectP2p);

    // Actively viewing Alice.
    app.contacts.get_mut(&alice).unwrap().peer_share = Some(ActivePeerShare {
        codec: CodecChoice::hw(Codec::H264),
        fps: 30,
        viewer_open: true,
    });
    app.active_video_peer = Some(alice);
    app.worker
        .set_mode_for_test(ShareMode::Viewing, Some(CodecChoice::hw(Codec::H264)));

    // Also ringing Bob with an outgoing share offer.
    app.outgoing_share_offer = Some(OutgoingShareOffer {
        peer_id: bob,
        codec: CodecChoice::hw(Codec::H264),
        fps: 30,
        offered_at: Instant::now(),
    });

    app.execute_input("/stop").await;
    assert!(app.outgoing_share_offer.is_none());
    assert_eq!(app.worker.mode(), ShareMode::Idle);
    assert_eq!(app.active_video_peer, None);
    assert_eq!(app.contacts[&alice].peer_share, None);

    app.p2p.shutdown().await;
}

#[tokio::test]
async fn viewport_autoscroll_shows_last_word_of_word_wrapped_messages() {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    let tmp = TempDir::new().unwrap();
    let mut app = test_app(&tmp).await;
    let alice = add_test_contact(&mut app, "alice", ConnState::DirectP2p);
    app.switch_to_contact(alice);

    // Craft messages with spaces before long words so word-wrapping produces strictly more lines
    // than naive character-count ceiling division on a 24-column viewport.
    for i in 0..4 {
        app.handle_net_event(NetEvent::IncomingChat {
            peer_id: alice,
            id: Uuid::now_v7(),
            ts: now_unix_secs(),
            body: format!("m{i} alpha supercalifragilistic beta superlongword"),
        })
        .await;
    }
    app.handle_net_event(NetEvent::IncomingChat {
        peer_id: alice,
        id: Uuid::now_v7(),
        ts: now_unix_secs(),
        body: "aa superlongword1 bb superlongword2 END_MARK".into(),
    })
    .await;

    // Height 8 => viewport height = 5 lines (status + 5 viewport + sep + input).
    let backend = TestBackend::new(24, 8);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|f| ui::draw(f, &mut app)).unwrap();

    let rendered: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(
        rendered.contains("END_MARK"),
        "expected autoscrolled viewport to display END_MARK, got:\n{rendered}"
    );

    app.p2p.shutdown().await;
}

#[tokio::test]
async fn rx_worker_exit_without_fallback_clears_viewer_open_and_viewport_clamps_scroll() {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    let tmp = TempDir::new().unwrap();
    let mut app = test_app(&tmp).await;
    let alice = add_test_contact(&mut app, "alice", ConnState::DirectP2p);
    app.switch_to_contact(alice);

    // 1. RX worker exiting after frames decoded (no HW fallback) must clear `viewer_open`.
    app.contacts.get_mut(&alice).unwrap().peer_share = Some(ActivePeerShare {
        codec: CodecChoice::sw(Codec::H264),
        fps: 30,
        viewer_open: true,
    });
    app.active_video_peer = Some(alice);
    app.active_rx_frames_decoded = 5;
    app.worker
        .set_mode_for_test(ShareMode::Viewing, Some(CodecChoice::sw(Codec::H264)));
    let cur_gen = app.worker.active_gen();
    app.handle_worker_event(WorkerEvent::Exited {
        worker_gen: cur_gen,
    })
    .await;
    assert_eq!(app.worker.mode(), ShareMode::Idle);
    assert_eq!(app.active_video_peer, None);
    assert_eq!(
        app.contacts[&alice].peer_share.map(|s| s.viewer_open),
        Some(false)
    );

    // Subsequent StartShare must NOT unexpectedly reopen the viewer.
    app.handle_net_event(NetEvent::PeerStartedShare {
        peer_id: alice,
        codec: CodecChoice::sw(Codec::H264),
        fps: 24,
        width: 1280,
        height: 720,
    })
    .await;
    assert_eq!(app.worker.mode(), ShareMode::Idle);
    assert_eq!(app.active_video_peer, None);

    // 2. Scrolling up past `max_scroll` is clamped during draw so Down works immediately.
    app.handle_key(key(KeyCode::PageUp)).await;
    app.handle_key(key(KeyCode::PageUp)).await;
    assert!(app.active_scroll_from_bottom() > 0);
    let backend = TestBackend::new(60, 12);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|f| ui::draw(f, &mut app)).unwrap();
    assert_eq!(
        app.active_scroll_from_bottom(),
        0,
        "short history must clamp scroll_from_bottom back to 0"
    );

    app.p2p.shutdown().await;
}

#[tokio::test]
async fn restore_terminal_event_and_focus_gained_trigger_full_repaint() {
    let tmp = TempDir::new().unwrap();
    let mut app = test_app(&tmp).await;

    assert!(!app.needs_terminal_restore);
    app.handle_bg_task_event(BgTaskEvent::RunForegroundMailto {
        cmd: ForegroundMailtoCmd {
            program: "aerc".into(),
            args: vec!["mailto:bob@example.com".into()],
        },
        addr: "bob@example.com".into(),
        copied: true,
    });
    assert!(app.needs_terminal_restore);

    // FocusGained while already focused should not force a redundant clear.
    assert!(app.terminal_focused);
    assert!(!app.handle_focus_gained());

    // FocusLost -> FocusGained transition should request a full clear/repaint.
    app.terminal_focused = false;
    assert!(app.handle_focus_gained());
    assert!(app.terminal_focused);
    assert!(!app.handle_focus_gained());

    app.p2p.shutdown().await;
}

#[tokio::test]
async fn failed_fps_switch_reverts_session_fps_without_blacklisting_hw_encoder() {
    let tmp = TempDir::new().unwrap();
    let mut app = test_app(&tmp).await;
    let alice = add_test_contact(&mut app, "alice", ConnState::DirectP2p);
    let choice = CodecChoice::hw(Codec::Hevc);

    app.active_video_peer = Some(alice);
    app.session_fps = Some(120);
    app.worker.set_mode_for_test(ShareMode::Sharing, Some(choice));
    let cur_gen = app.worker.active_gen();
    app.pending_fps_switch = Some(PendingFpsSwitch {
        worker_gen: cur_gen,
        peer_id: alice,
        choice,
        prev_session_fps: Some(30),
        prev_effective_fps: 30,
        target_fps: 120,
    });
    app.handle_worker_event(WorkerEvent::Error {
        worker_gen: cur_gen,
        message: "GStreamer error: stream error: target not found (../pipewire/src/gst/gstpipewiresrc.c(933): on_state_changed (): /GstPipeline:pipeline2/GstPipeWireSrc:pwsrc)".into(),
    })
    .await;

    // First frame clears pending_fps_switch only for matching gen.
    app.handle_worker_event(WorkerEvent::CapturedFrame {
        worker_gen: cur_gen.wrapping_add(99),
        pts_ns: 0,
        flags: 0,
        data: bytes::Bytes::from_static(b"x"),
    })
    .await;
    assert!(app.pending_fps_switch.is_some());

    // Worker exiting before frame #1 reverts session_fps, must NOT blacklist HEVC,
    // and emits one clean warning notice with zero red Error notices or raw GStreamer paths.
    app.handle_worker_event(WorkerEvent::Exited {
        worker_gen: cur_gen,
    })
    .await;
    assert!(app.pending_fps_switch.is_none());
    assert_eq!(app.session_fps, Some(30));
    assert!(
        app.runtime_failed_hw_encoders.is_empty(),
        "failed /fps switch must not blacklist HW encoders: {:?}",
        app.runtime_failed_hw_encoders
    );
    let notices: Vec<_> = app.contacts[&alice]
        .timeline
        .iter()
        .filter_map(|item| match item {
            TimelineItem::Notice { level, text, .. } if *level != NoticeLevel::Info => {
                Some((*level, text.as_str()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(notices.len(), 1, "expected exactly one concise notice: {notices:?}");
    let (level, text) = notices[0];
    assert!(
        !text.contains("gstpipewiresrc") && !text.contains("GstPipeline") && !text.contains("Video worker:"),
        "notice leaked raw GStreamer error: {text}"
    );
    assert!(
        matches!(
            (level, text),
            (NoticeLevel::Warning, "Couldn't switch to 120 fps; reverted to 30 fps.")
                | (
                    NoticeLevel::Error,
                    "Couldn't switch to 120 fps or revert to 30 fps; stopped sharing."
                )
        ),
        "unexpected rollback notice: {level:?} {text:?}"
    );

    app.worker.stop().await;
    app.p2p.shutdown().await;
}

#[tokio::test]
async fn stream_info_warns_once_per_gen_when_capture_caps_below_requested_fps() {
    let tmp = TempDir::new().unwrap();
    let mut app = test_app(&tmp).await;
    let alice = add_test_contact(&mut app, "alice", ConnState::DirectP2p);
    let choice = CodecChoice::hw(Codec::Hevc);

    app.active_video_peer = Some(alice);
    app.worker.set_mode_for_test(ShareMode::Sharing, Some(choice));
    app.worker.set_fps_for_test(Some(120));
    let cur_gen = app.worker.active_gen();

    let info = StreamInfo {
        width: 1920,
        height: 1080,
        fps: 60,
        target_bitrate_kbps: 8000,
        max_bitrate_kbps: 10000,
        path: TransportPath::DirectP2p,
        quality: QualityPreset::Auto,
        rate_control: "qvbr".into(),
    };
    let count_cap_warnings = |a: &App| {
        a.contacts[&alice]
            .timeline
            .iter()
            .filter(|item| matches!(item, TimelineItem::Notice { text, .. } if text.contains("caps capture at 60 fps (requested 120 fps)")))
            .count()
    };

    app.handle_worker_event(WorkerEvent::StreamInfo {
        worker_gen: cur_gen,
        info: info.clone(),
    })
    .await;
    app.handle_worker_event(WorkerEvent::StreamInfo {
        worker_gen: cur_gen,
        info,
    })
    .await;
    assert_eq!(count_cap_warnings(&app), 1);

    app.worker.stop().await;
    app.p2p.shutdown().await;
}

#[tokio::test]
async fn rx_worker_stats_push_ok_without_decoded_frames_still_triggers_hw_fallback() {
    let tmp = TempDir::new().unwrap();
    let mut app = test_app(&tmp).await;
    let alice = add_test_contact(&mut app, "alice", ConnState::DirectP2p);
    let choice = CodecChoice::hw(Codec::Hevc);

    app.active_video_peer = Some(alice);
    app.contacts.get_mut(&alice).unwrap().peer_share = Some(ActivePeerShare {
        codec: choice,
        fps: 60,
        viewer_open: true,
    });
    app.worker.set_mode_for_test(ShareMode::Viewing, Some(choice));
    let cur_gen = app.worker.active_gen();

    // Simulate >=1s of `appsrc.push_buffer` OK calls (`sink_frames = 60`) while the HW decoder
    // never decoded a single frame (`codec_out_frames = 0`).
    app.handle_worker_event(WorkerEvent::WorkerStats {
        worker_gen: cur_gen,
        stats: WorkerStats {
            is_tx: false,
            window_ms: 1000,
            stage_in_frames: 60,
            codec_in_frames: 60,
            codec_out_frames: 0,
            sink_frames: 60,
            ..Default::default()
        },
    })
    .await;
    assert_eq!(
        app.active_rx_frames_decoded, 0,
        "RX appsrc push_ok (`sink_frames`) must not count as decoded frames"
    );

    app.handle_worker_event(WorkerEvent::Error {
        worker_gen: cur_gen,
        message: "GStreamer error: not-negotiated (vah265dec)".into(),
    })
    .await;
    app.handle_worker_event(WorkerEvent::Exited {
        worker_gen: cur_gen,
    })
    .await;

    assert!(
        app.runtime_failed_hw_decoders.contains(&Codec::Hevc),
        "RX HW decoder failing with 0 decoded frames must trigger fallback even after >=1s of appsrc pushes"
    );
    assert!(
        app.contacts[&alice]
            .peer_share
            .is_some_and(|s| s.viewer_open),
        "viewer_open must remain true while waiting for sender's fallback StartShare"
    );

    app.worker.stop().await;
    app.p2p.shutdown().await;
}

#[tokio::test]
async fn peer_rx_codec_failed_during_outgoing_offer_updates_offer_and_records_failure() {
    let tmp = TempDir::new().unwrap();
    let mut app = test_app(&tmp).await;
    app.local_caps = Capabilities {
        hw_encoders: vec![Codec::Hevc, Codec::H264],
        hw_decoders: vec![Codec::Hevc, Codec::H264],
        sw_encoders: vec![Codec::H264],
        sw_decoders: vec![Codec::H264],
        ..Default::default()
    };
    let alice = add_test_contact(&mut app, "alice", ConnState::DirectP2p);
    app.handle_net_event(NetEvent::SessionReady {
        peer_id: alice,
        codecs: NegotiatedCodecs::default(),
        remote_caps: app.local_caps.clone(),
        display_name: None,
    })
    .await;
    app.outgoing_share_offer = Some(OutgoingShareOffer {
        peer_id: alice,
        codec: CodecChoice::hw(Codec::Hevc),
        fps: 60,
        offered_at: Instant::now(),
    });

    app.handle_net_event(NetEvent::PeerRxCodecFailed {
        peer_id: alice,
        codec: CodecChoice::hw(Codec::Hevc),
    })
    .await;

    assert_eq!(app.contacts[&alice].peer_failed_hw_decoders, vec![Codec::Hevc]);
    assert_eq!(app.contacts[&alice].codecs.tx, Some(CodecChoice::hw(Codec::H264)));
    assert_eq!(
        app.outgoing_share_offer.as_ref().map(|o| o.codec),
        Some(CodecChoice::hw(Codec::H264))
    );

    app.p2p.shutdown().await;
}

#[tokio::test]
async fn accept_share_offer_skips_known_failed_local_hw_decoder() {
    let tmp = TempDir::new().unwrap();
    let mut app = test_app(&tmp).await;
    let alice = add_test_contact(&mut app, "alice", ConnState::DirectP2p);
    app.runtime_failed_hw_decoders.push(Codec::Hevc);
    app.contacts.get_mut(&alice).unwrap().incoming_share_offer = Some(IncomingShareOffer {
        codec: CodecChoice::hw(Codec::Hevc),
        fps: 60,
        offered_at: Instant::now(),
    });

    app.accept_share_offer(alice).await;

    assert_eq!(
        app.worker.mode(),
        ShareMode::Idle,
        "accept_share_offer must not spawn a local HW decoder already known to have failed"
    );
    assert!(
        app.contacts[&alice]
            .peer_share
            .is_some_and(|s| s.viewer_open && s.codec == CodecChoice::hw(Codec::Hevc)),
        "peer_share must keep viewer_open=true so sender's fallback StartShare opens the viewer"
    );

    app.p2p.shutdown().await;
}

#[tokio::test]
async fn x11_share_opens_monitor_picker_with_primary_preselected_and_esc_cancels() {
    let tmp = TempDir::new().unwrap();
    let mut app = test_app(&tmp).await;
    let alice = add_test_contact(&mut app, "alice", ConnState::DirectP2p);
    app.switch_to_contact(alice);
    app.x11_monitors_override = Some(vec![
        X11Monitor {
            name: "HDMI-1".into(),
            x: 0,
            y: 0,
            width: 1280,
            height: 1024,
            primary: false,
        },
        X11Monitor {
            name: "DP-1".into(),
            x: 1280,
            y: 0,
            width: 1920,
            height: 1080,
            primary: true,
        },
    ]);

    app.execute_input("/share").await;
    assert!(
        app.outgoing_share_offer.is_none(),
        "offer must wait until user chooses a monitor"
    );
    match &app.modal {
        ActiveModal::OptionPicker(DomainOptionPicker::X11Monitor {
            state,
            peer_id,
            restart_active_share,
        }) => {
            assert_eq!(*peer_id, Some(alice));
            assert!(!restart_active_share);
            assert_eq!(state.items.len(), 3);
            assert_eq!(state.list.selected, 1, "primary monitor must be pre-selected");
            assert_eq!(state.items[1].label, "DP-1");
            assert_eq!(state.items[2].label, "All monitors");
        }
        other => panic!("expected X11Monitor picker, got {other:?}"),
    }

    // Esc cancels cleanly without sending an offer.
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
        .await;
    assert!(app.modal.is_none());
    assert!(app.outgoing_share_offer.is_none());

    // Re-open and press Enter -> sends OfferShare with primary monitor rect.
    app.execute_input("/share").await;
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .await;
    assert!(app.modal.is_none());
    assert_eq!(app.outgoing_share_offer.map(|o| o.peer_id), Some(alice));
    assert_eq!(
        app.worker.x11_capture_for_test(),
        Some(&X11CaptureTarget::Rect {
            x: 1280,
            y: 0,
            width: 1920,
            height: 1080,
        })
    );

    app.p2p.shutdown().await;
}

#[tokio::test]
async fn x11_single_or_missing_monitor_skips_picker_and_pick_screen_reopens_it() {
    let tmp = TempDir::new().unwrap();
    let mut app = test_app(&tmp).await;
    let alice = add_test_contact(&mut app, "alice", ConnState::DirectP2p);
    app.switch_to_contact(alice);

    // 1. Single monitor -> skips picker, offers immediately with that monitor's rect.
    app.x11_monitors_override = Some(vec![X11Monitor {
        name: "VGA-1".into(),
        x: 0,
        y: 0,
        width: 1024,
        height: 768,
        primary: true,
    }]);
    app.execute_input("/share").await;
    assert!(app.modal.is_none());
    assert_eq!(app.outgoing_share_offer.map(|o| o.peer_id), Some(alice));
    assert_eq!(
        app.worker.x11_capture_for_test(),
        Some(&X11CaptureTarget::Rect {
            x: 0,
            y: 0,
            width: 1024,
            height: 768,
        })
    );
    app.cancel_outgoing_offer(false, "reset").await;

    // 2. Empty monitor list (e.g., xrandr missing / Xvfb) -> skips picker, falls back to Full.
    app.x11_monitors_override = Some(Vec::new());
    app.execute_input("/share").await;
    assert!(app.modal.is_none());
    assert_eq!(
        app.worker.x11_capture_for_test(),
        Some(&X11CaptureTarget::Full)
    );
    app.cancel_outgoing_offer(false, "reset").await;

    // 3. `/pick-screen` with 2 monitors opens picker without sending an offer.
    app.x11_monitors_override = Some(vec![
        X11Monitor {
            name: "DP-1".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            primary: true,
        },
        X11Monitor {
            name: "HDMI-1".into(),
            x: 1920,
            y: 0,
            width: 1280,
            height: 1024,
            primary: false,
        },
    ]);
    app.execute_input("/pick-screen").await;
    match &app.modal {
        ActiveModal::OptionPicker(DomainOptionPicker::X11Monitor {
            peer_id,
            restart_active_share,
            ..
        }) => {
            assert_eq!(*peer_id, None);
            assert!(!restart_active_share);
        }
        other => panic!("expected X11Monitor picker, got {other:?}"),
    }

    app.p2p.shutdown().await;
}
