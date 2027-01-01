use super::*;

impl App {
    pub fn handle_control_ipc(&mut self, req: ControlIpcRequest) {
        match req {
            ControlIpcRequest::OpenInvite { uri } => {
                self.queue_invite_confirmation(uri);
            }
        }
    }

    pub(super) async fn handle_net_event(&mut self, ev: NetEvent) {
        match ev {
            NetEvent::ConnStateChanged { peer_id, state } => {
                let alias = self.contact_alias(peer_id);
                let mut had_offer = false;
                let mut had_peer_share = false;
                if let Some(view) = self.contacts.get_mut(&peer_id) {
                    view.conn_state = state;
                    if state == ConnState::Offline {
                        view.codecs = NegotiatedCodecs::default();
                        had_offer = view.incoming_share_offer.take().is_some();
                        had_peer_share = view.peer_share.take().is_some();
                    }
                }

                if state == ConnState::Offline {
                    if had_offer {
                        self.close_call_modal_if_for(peer_id);
                    }
                    if self
                        .outgoing_share_offer
                        .as_ref()
                        .is_some_and(|o| o.peer_id == peer_id)
                    {
                        self.outgoing_share_offer = None;
                        self.push_notice_for_peer(
                            peer_id,
                            NoticeLevel::Warning,
                            format!("{alias} disconnected — cancelled share offer."),
                        );
                    }
                    if self.active_video_peer == Some(peer_id) {
                        self.active_video_peer = None;
                        self.tx_stream_info = None;
                        self.worker_stats = None;
                        if self.worker.mode() != ShareMode::Idle {
                            self.worker.stop().await;
                            self.push_notice_for_peer(
                                peer_id,
                                NoticeLevel::Warning,
                                format!("{alias} disconnected — stopped active video session."),
                            );
                        }
                    } else if had_peer_share {
                        self.push_notice_for_peer(
                            peer_id,
                            NoticeLevel::Warning,
                            format!("{alias} disconnected — peer screen share ended."),
                        );
                    }
                } else if self.active_video_peer == Some(peer_id)
                    && self.worker.mode() == ShareMode::Sharing
                {
                    self.worker.set_transport_path(TransportPath::from(state));
                }
            }
            NetEvent::SessionReady {
                peer_id,
                codecs: _codecs,
                remote_caps,
                display_name,
            } => {
                let _ = self.config.clear_pending_invite_token(&self.paths, peer_id);
                if let Some(view) = self.contacts.get_mut(&peer_id) {
                    view.remote_caps = remote_caps;
                    view.peer_failed_hw_decoders.clear();
                    if let Some(name) = display_name {
                        view.advertised_name = Some(name);
                    }
                }
                self.renegotiate_peer_codecs(peer_id);
                self.remove_pending_request(peer_id);
                self.flush_outbox(peer_id);
            }
            NetEvent::IncomingChat {
                peer_id,
                id,
                ts,
                body,
            } => {
                let is_active = self.active_contact == Some(peer_id);
                let alias = self.contact_alias(peer_id);
                let Some(view) = self.contacts.get_mut(&peer_id) else {
                    return;
                };
                match view.store.receive_incoming(id, ts, body.clone()) {
                    Ok((is_new, ack_ts)) => {
                        let _ = self.p2p.send_ack(peer_id, id, ack_ts);
                        if is_new {
                            let idx = view.store.messages().len() - 1;
                            push_timeline_bounded(&mut view.timeline, TimelineItem::Chat(idx));
                            // Use local wall-clock time for `/to` & `/unread` ordering so a peer
                            // cannot send `ts = u64::MAX` to pin their chat to the top permanently.
                            view.last_activity_ts = now_unix_secs();
                            if !is_active {
                                view.unread_count += 1;
                                if self.terminal_focused {
                                    self.set_toast(format!(
                                        "New message from {alias} (/to or /unread)"
                                    ));
                                }
                            }
                            if !self.terminal_focused {
                                send_notification_async(&format!("gander · {alias}"), &body);
                            }
                        }
                    }
                    Err(e) => {
                        self.push_notice_for_peer(
                            peer_id,
                            NoticeLevel::Error,
                            format!("Failed persisting incoming message: {e}"),
                        );
                    }
                }
            }
            NetEvent::AckReceived { peer_id, id, ts } => {
                if let Some(view) = self.contacts.get_mut(&peer_id)
                    && let Err(e) = view.store.mark_acked(id, ts)
                {
                    self.push_notice_for_peer(
                        peer_id,
                        NoticeLevel::Error,
                        format!("Failed recording Ack: {e}"),
                    );
                }
            }
            NetEvent::PeerOfferedShare {
                peer_id,
                codec,
                fps,
            } => {
                let Some(view) = self.contacts.get_mut(&peer_id) else {
                    return;
                };
                let alias = view.alias.clone();
                let already_offered = view.incoming_share_offer.is_some();
                view.incoming_share_offer = Some(IncomingShareOffer {
                    codec,
                    fps,
                    offered_at: Instant::now(),
                });
                if already_offered {
                    // Refreshing an existing pending offer updates codec/fps/timeout without
                    // spamming duplicate timeline notices or re-opening a dismissed modal.
                    return;
                }
                view.last_activity_ts = now_unix_secs();
                push_timeline_bounded(
                    &mut view.timeline,
                    TimelineItem::Notice {
                        level: NoticeLevel::Info,
                        tag: NoticeTag::General,
                        text: format!(
                            "{alias} wants to share their screen ({codec} @ {fps} fps) — run /view to accept or /decline to decline."
                        ),
                    },
                );

                if !self.terminal_focused {
                    send_notification_async(
                        &format!("gander · {alias}"),
                        "wants to share their screen — open gander to accept",
                    );
                }

                if self.active_contact == Some(peer_id)
                    && self.input.is_empty()
                    && self.modal.is_none()
                {
                    self.maybe_prompt_incoming_call(peer_id);
                } else {
                    self.set_toast(format!(
                        "{alias} wants to share screen — /view {alias} or /decline {alias}"
                    ));
                }
            }
            NetEvent::PeerAcceptedShare { peer_id } => {
                let Some(offer) = self
                    .outgoing_share_offer
                    .take_if(|o| o.peer_id == peer_id)
                else {
                    return;
                };
                let Some((alias, conn_state)) = self
                    .contacts
                    .get(&peer_id)
                    .map(|c| (c.alias.clone(), c.conn_state))
                else {
                    return;
                };

                // Cleanly tear down any existing video session before starting TX.
                if let Some(prev_peer) = self.active_video_peer.take() {
                    self.worker.stop().await;
                    if prev_peer != peer_id {
                        let _ = self.p2p.send_stop_share(prev_peer);
                    }
                    if let Some(prev) = self.contacts.get_mut(&prev_peer) {
                        prev.peer_share = None;
                    }
                }

                self.tx_stream_info = None;
                self.worker_stats = None;
                self.reset_worker_progress();
                let path = TransportPath::from(conn_state);
                let hevc_profile = self.negotiated_tx_hevc_profile(peer_id);
                match self
                    .worker
                    .start(
                        ShareMode::Sharing,
                        offer.codec,
                        Some(offer.fps),
                        &self.config.video,
                        path,
                        self.session_quality,
                        hevc_profile,
                    )
                    .await
                {
                    Ok(()) => {
                        self.active_video_peer = Some(peer_id);
                        let _ = self
                            .p2p
                            .send_start_share(peer_id, offer.codec, offer.fps, 0, 0);
                        let hint = if cfg!(target_os = "linux")
                            && std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
                        {
                            " (check Wayland screen picker if prompted)"
                        } else {
                            ""
                        };
                        self.push_notice_for_peer(
                            peer_id,
                            NoticeLevel::Info,
                            format!(
                                "{alias} accepted — sharing screen ({} @ {} fps, quality: {}){hint}.",
                                offer.codec, offer.fps, self.session_quality
                            ),
                        );
                        self.set_toast(format!("Sharing to {alias}"));
                    }
                    Err(e) => {
                        // Synchronous `worker.start()` errors are local process-spawn / IPC bind
                        // failures (actual GStreamer HW encoder failures arrive asynchronously via
                        // `WorkerEvent::Error` + `Exited`). Do not blacklist HW encoders here.
                        let _ = self.p2p.send_stop_share(peer_id);
                        self.push_notice_for_peer(
                            peer_id,
                            NoticeLevel::Error,
                            format!("Failed to start video worker: {e}"),
                        );
                    }
                }
            }
            NetEvent::PeerDeclinedShare { peer_id } => {
                if self
                    .outgoing_share_offer
                    .take_if(|o| o.peer_id == peer_id)
                    .is_some()
                {
                    let alias = self.contact_alias(peer_id);
                    self.push_notice_for_peer(
                        peer_id,
                        NoticeLevel::Info,
                        format!("{alias} declined your screen share."),
                    );
                    self.set_toast(format!("{alias} declined share"));
                }
            }
            NetEvent::PeerStartedShare {
                peer_id,
                codec,
                fps,
                ..
            } => {
                // Never allow an incoming `StartShare` to hijack an active outgoing TX share.
                if self.worker.mode() == ShareMode::Sharing {
                    return;
                }
                // Consent guard: only accept video start if we already accepted this peer's offer
                // (or are already viewing this peer and they switched codec/fps).
                let existing_share = self.contacts.get(&peer_id).and_then(|c| c.peer_share);
                let currently_viewing_peer = self.worker.mode() == ShareMode::Viewing
                    && self.active_video_peer == Some(peer_id);
                if existing_share.is_none() && !currently_viewing_peer {
                    return;
                }
                // Ignore a stale `StartShare` for an HW decoder that already failed locally
                // while we are waiting for the sender's fallback `StartShare`.
                if codec.rx_hw && self.runtime_failed_hw_decoders.contains(&codec.codec) {
                    return;
                }
                // Never hijack another peer's active viewer or force-reopen a viewer the user
                // closed (`viewer_open == false`); update cached share metadata only.
                let viewing_other = self.worker.mode() == ShareMode::Viewing
                    && self
                        .active_video_peer
                        .is_some_and(|active| active != peer_id);
                let wants_viewer =
                    currently_viewing_peer || existing_share.is_some_and(|s| s.viewer_open);
                if viewing_other || !wants_viewer {
                    if let Some(c) = self.contacts.get_mut(&peer_id)
                        && let Some(share) = c.peer_share.as_mut()
                    {
                        share.codec = codec;
                        share.fps = fps;
                    }
                    return;
                }
                if self.worker.mode() != ShareMode::Viewing
                    || self.worker.active_choice() != Some(codec)
                {
                    let conn_state = self
                        .contacts
                        .get(&peer_id)
                        .map_or(ConnState::Offline, |c| c.conn_state);
                    self.tx_stream_info = None;
                    self.worker_stats = None;
                    self.reset_worker_progress();
                    match self
                        .worker
                        .start(
                            ShareMode::Viewing,
                            codec,
                            Some(fps),
                            &self.config.video,
                            TransportPath::from(conn_state),
                            QualityPreset::Auto,
                            None,
                        )
                        .await
                    {
                        Ok(()) => {
                            self.active_video_peer = Some(peer_id);
                            if let Some(c) = self.contacts.get_mut(&peer_id) {
                                c.peer_share = Some(ActivePeerShare {
                                    codec,
                                    fps,
                                    viewer_open: true,
                                });
                            }
                            let alias = self.contact_alias(peer_id);
                            self.push_notice_for_peer(
                                peer_id,
                                NoticeLevel::Info,
                                format!("{alias} switched stream to {codec} @ {fps} fps."),
                            );
                            self.p2p.reset_stats(peer_id);
                            let _ = self.p2p.send_request_keyframe(peer_id);
                        }
                        Err(e) => {
                            let reason = format!("{e}");
                            if !self.handle_rx_hw_startup_failure(peer_id, codec, &reason) {
                                if self.active_video_peer == Some(peer_id) {
                                    self.active_video_peer = None;
                                }
                                if let Some(c) = self.contacts.get_mut(&peer_id) {
                                    c.peer_share = None;
                                }
                                let _ = self.p2p.send_stop_share(peer_id);
                                self.push_notice_for_peer(
                                    peer_id,
                                    NoticeLevel::Error,
                                    format!("Failed starting viewer worker: {e}"),
                                );
                            }
                        }
                    }
                } else {
                    if let Some(c) = self.contacts.get_mut(&peer_id) {
                        c.peer_share = Some(ActivePeerShare {
                            codec,
                            fps,
                            viewer_open: true,
                        });
                    }
                    self.p2p.reset_stats(peer_id);
                    let _ = self.p2p.send_request_keyframe(peer_id);
                }
            }
            NetEvent::PeerRxCodecFailed { peer_id, codec } => {
                let sharing_to_peer = self.active_video_peer == Some(peer_id)
                    && self.worker.mode() == ShareMode::Sharing;
                let offering_to_peer = self
                    .outgoing_share_offer
                    .as_ref()
                    .is_some_and(|o| o.peer_id == peer_id);
                if !sharing_to_peer && !offering_to_peer {
                    return;
                }
                if codec.rx_hw
                    && let Some(view) = self.contacts.get_mut(&peer_id)
                    && !view.peer_failed_hw_decoders.contains(&codec.codec)
                {
                    view.peer_failed_hw_decoders.push(codec.codec);
                }
                let new_codecs = self.renegotiate_peer_codecs(peer_id);
                let alias = self.contact_alias(peer_id);
                if !sharing_to_peer {
                    if let Some(next_codec) = new_codecs.tx {
                        let next_fps = self.effective_tx_fps(next_codec);
                        if let Some(offer) = self.outgoing_share_offer.as_mut()
                            && offer.peer_id == peer_id
                        {
                            offer.codec = next_codec;
                            offer.fps = next_fps;
                        }
                        self.push_notice_for_peer(
                            peer_id,
                            NoticeLevel::Warning,
                            format!(
                                "{alias}'s HW decoder failed for {codec}; updating share offer to {next_codec} @ {next_fps} fps."
                            ),
                        );
                    } else {
                        self.cancel_outgoing_offer(true, "failed (no compatible fallback codec)")
                            .await;
                    }
                    return;
                }
                if let Some(next_codec) = new_codecs.tx
                    && Some(next_codec) != self.worker.active_choice()
                {
                    let next_fps = self.effective_tx_fps(next_codec);
                    let hevc_profile = self.negotiated_tx_hevc_profile(peer_id);
                    let conn_state = self
                        .contacts
                        .get(&peer_id)
                        .map_or(ConnState::Offline, |c| c.conn_state);
                    self.tx_stream_info = None;
                    self.worker_stats = None;
                    self.reset_worker_progress();
                    match self
                        .worker
                        .start(
                            ShareMode::Sharing,
                            next_codec,
                            Some(next_fps),
                            &self.config.video,
                            TransportPath::from(conn_state),
                            self.session_quality,
                            hevc_profile,
                        )
                        .await
                    {
                        Ok(()) => {
                            let _ = self
                                .p2p
                                .send_start_share(peer_id, next_codec, next_fps, 0, 0);
                            self.push_notice_for_peer(
                                peer_id,
                                NoticeLevel::Warning,
                                format!(
                                    "{alias}'s HW decoder failed for {codec}; switching to {next_codec} @ {next_fps} fps."
                                ),
                            );
                        }
                        Err(e) => {
                            self.worker.stop().await;
                            self.active_video_peer = None;
                            let _ = self.p2p.send_stop_share(peer_id);
                            self.push_notice_for_peer(
                                peer_id,
                                NoticeLevel::Error,
                                format!(
                                    "{alias}'s HW decoder failed for {codec} and spawning fallback worker failed: {e}"
                                ),
                            );
                        }
                    }
                } else {
                    self.worker.stop().await;
                    self.active_video_peer = None;
                    self.tx_stream_info = None;
                    self.worker_stats = None;
                    self.reset_worker_progress();
                    let _ = self.p2p.send_stop_share(peer_id);
                    self.push_notice_for_peer(
                        peer_id,
                        NoticeLevel::Error,
                        format!(
                            "{alias}'s HW decoder failed for {codec} and no compatible fallback codec is available."
                        ),
                    );
                }
            }
            NetEvent::PeerStoppedShare { peer_id } => {
                let alias = self.contact_alias(peer_id);
                let had_offer = self
                    .contacts
                    .get_mut(&peer_id)
                    .is_some_and(|c| c.incoming_share_offer.take().is_some());
                if had_offer {
                    self.close_call_modal_if_for(peer_id);
                }
                let had_peer_share = self
                    .contacts
                    .get_mut(&peer_id)
                    .is_some_and(|c| c.peer_share.take().is_some());

                let was_active_video = self.active_video_peer == Some(peer_id);
                if was_active_video {
                    self.active_video_peer = None;
                    self.tx_stream_info = None;
                    self.worker_stats = None;
                    if self.worker.mode() != ShareMode::Idle {
                        self.worker.stop().await;
                    }
                }

                if was_active_video || had_peer_share {
                    self.push_notice_for_peer(
                        peer_id,
                        NoticeLevel::Info,
                        format!("{alias} stopped screen sharing."),
                    );
                } else if had_offer {
                    self.push_notice_for_peer(
                        peer_id,
                        NoticeLevel::Info,
                        format!("{alias} cancelled screen share offer."),
                    );
                }
            }
            NetEvent::KeyframeRequested { peer_id } => {
                if self.active_video_peer == Some(peer_id) {
                    self.worker.request_keyframe().await;
                }
            }
            NetEvent::PeerRequestedTuning {
                peer_id,
                quality,
                fps,
            } => {
                if self.active_video_peer == Some(peer_id)
                    && self.worker.mode() == ShareMode::Sharing
                {
                    if let Some(preset) = quality {
                        self.apply_local_quality(preset, true);
                    }
                    if let Some(wire_fps) = fps {
                        let requested = if wire_fps == 0 {
                            None
                        } else if (MIN_USER_FPS..=MAX_USER_FPS).contains(&wire_fps) {
                            Some(wire_fps)
                        } else {
                            None
                        };
                        if (wire_fps == 0 || requested.is_some()) && requested != self.session_fps {
                            let now = Instant::now();
                            let allowed = self.last_remote_fps_change.is_none_or(|t| {
                                now.saturating_duration_since(t) >= REMOTE_TUNING_FPS_COOLDOWN
                            });
                            if allowed {
                                self.last_remote_fps_change = Some(now);
                                self.apply_local_fps(requested, true).await;
                            }
                        }
                    }
                }
            }
            NetEvent::IncomingVideoFrame { peer_id, frame } => {
                self.handle_incoming_video_frame(peer_id, frame).await;
            }
            NetEvent::ContactRequest {
                peer_id: remote,
                display_name,
            } => {
                if self.contacts.contains_key(&remote)
                    || self.session_rejected.contains(&remote)
                    || self.config.parsed_blocked_peers().contains(&remote)
                {
                    return;
                }
                if let Some(existing) = self
                    .pending_requests
                    .iter_mut()
                    .find(|r| r.peer_id == remote)
                {
                    if display_name.is_some() {
                        existing.advertised_name = display_name;
                    }
                    return;
                }
                if self.pending_requests.len() >= MAX_PENDING_REQUESTS {
                    return;
                }
                self.pending_requests.push(PendingRequest {
                    peer_id: remote,
                    advertised_name: display_name.clone(),
                    received_at: now_unix_secs(),
                });
                let who = match &display_name {
                    Some(name) => format!("'{name}' ({})", AppConfig::short_id_prefix(remote)),
                    None => AppConfig::short_id_prefix(remote),
                };
                self.push_tagged_notice(
                    NoticeLevel::Warning,
                    NoticeTag::UnauthorizedPeer,
                    format!(
                        "Incoming contact request from {who}. Open /to or run /accept, /reject, or /block."
                    ),
                );
                if self.terminal_focused {
                    self.set_toast(format!("Contact request from {who} (/to or /accept)"));
                } else {
                    send_notification_async(
                        "gander · contact request",
                        &format!("{who} wants to connect"),
                    );
                }
            }
            NetEvent::InviteRedeemed {
                peer_id,
                label,
                display_name,
            } => {
                let preferred = label.as_deref().or(display_name.as_deref());
                self.pair_peer(peer_id, preferred);
                if let Some(view) = self.contacts.get_mut(&peer_id)
                    && display_name.is_some()
                {
                    view.advertised_name = display_name;
                }
                let alias = self.contact_alias(peer_id);
                self.push_notice_for_peer(
                    peer_id,
                    NoticeLevel::Info,
                    format!("{alias} joined via your single-use invite!"),
                );
                self.set_toast(format!("{alias} joined via invite"));
                if !self.terminal_focused {
                    send_notification_async(
                        &format!("gander · {alias}"),
                        "joined via your invite",
                    );
                }
            }
            NetEvent::BlockedAttempt(_) => {}
            NetEvent::StatusNotice { peer_id, message } => {
                if let Some(pid) = peer_id {
                    self.push_notice_for_peer(pid, NoticeLevel::Warning, message);
                } else {
                    self.push_notice(NoticeLevel::Warning, message);
                }
            }
        }
    }

    pub async fn handle_incoming_video_frame(&mut self, peer_id: EndpointId, frame: VideoFrame) {
        if self.active_video_peer == Some(peer_id) {
            if !self
                .worker
                .send_frame_to_viewer(frame.pts_ns, frame.flags, frame.data)
                .await
            {
                self.p2p.record_rx_ipc_drop(peer_id);
            }
            if self.p2p.take_rx_needs_keyframe(peer_id) {
                let now = Instant::now();
                let allow = self
                    .last_remote_keyframe_req
                    .is_none_or(|t| now.saturating_duration_since(t) >= KEYFRAME_RECOVERY_COOLDOWN);
                if allow {
                    self.last_remote_keyframe_req = Some(now);
                    let _ = self.p2p.send_request_keyframe(peer_id);
                }
            }
        }
    }

    /// Mark the terminal as focused; returns `true` when transitioning back from unfocused.
    pub fn handle_focus_gained(&mut self) -> bool {
        let was_unfocused = !self.terminal_focused;
        self.terminal_focused = true;
        was_unfocused
    }

    pub fn handle_bg_task_event(&mut self, ev: BgTaskEvent) {
        match ev {
            BgTaskEvent::Toast(msg) => self.set_toast(msg),
            BgTaskEvent::Notice(level, msg) => self.push_notice(level, msg),
            // Handled directly in `run_event_loop` since it must drop `EventStream` and own the tty.
            BgTaskEvent::RunForegroundMailto { .. } => self.needs_terminal_restore = true,
        }
    }

    pub(super) async fn handle_worker_event(&mut self, ev: WorkerEvent) {
        match ev {
            WorkerEvent::CapturedFrame {
                worker_gen,
                pts_ns,
                flags,
                data,
            } => {
                if self.worker.is_current_gen(worker_gen) {
                    if self
                        .pending_fps_switch
                        .is_some_and(|p| p.worker_gen == worker_gen)
                    {
                        self.pending_fps_switch = None;
                    }
                    self.active_tx_frames_sent = self.active_tx_frames_sent.saturating_add(1);
                    if let Some(peer_id) = self.active_video_peer {
                        let outcome = self
                            .p2p
                            .send_video_frame(peer_id, pts_ns, flags, data)
                            .await;
                        if outcome == SendVideoOutcome::DroppedNeedsKeyframe {
                            let now = Instant::now();
                            let allow = self
                                .last_local_keyframe_req
                                .is_none_or(|t| {
                                    now.saturating_duration_since(t) >= KEYFRAME_RECOVERY_COOLDOWN
                                });
                            if allow {
                                self.last_local_keyframe_req = Some(now);
                                self.worker.request_keyframe().await;
                            }
                        }
                    }
                }
            }
            WorkerEvent::StreamInfo { worker_gen, info } => {
                if self.worker.is_current_gen(worker_gen) {
                    if self.worker.mode() == ShareMode::Sharing
                        && let Some(requested_fps) = self.worker.active_fps()
                        && info.fps > 0
                        && info.fps < requested_fps
                        && self.fps_cap_notified_gen != Some(worker_gen)
                    {
                        self.fps_cap_notified_gen = Some(worker_gen);
                        let msg = format!(
                            "Display/portal caps capture at {} fps (requested {requested_fps} fps).",
                            info.fps
                        );
                        if let Some(pid) = self.active_video_peer {
                            self.push_notice_for_peer(pid, NoticeLevel::Warning, msg);
                        } else {
                            self.push_notice(NoticeLevel::Warning, msg);
                        }
                        self.set_toast(format!("Capped at {} fps", info.fps));
                    }
                    self.tx_stream_info = Some(info);
                }
            }
            WorkerEvent::WorkerStats { worker_gen, stats } => {
                if self.worker.is_current_gen(worker_gen) {
                    // On RX, `sink_frames` counts `appsrc.push_buffer` OK calls, not decoded
                    // output frames. Only count `codec_out_frames` so a decoder that buffers or
                    // drops input for >=1s before failing still triggers RX HW startup fallback.
                    if !stats.is_tx && stats.codec_out_frames > 0 {
                        self.active_rx_frames_decoded = self
                            .active_rx_frames_decoded
                            .saturating_add(stats.codec_out_frames as u64);
                    }
                    self.worker_stats = Some(stats);
                }
            }
            WorkerEvent::ViewerClosed { worker_gen } => {
                if !self.worker.is_current_gen(worker_gen) {
                    return;
                }
                self.worker.stop().await;
                self.worker_stats = None;
                self.reset_worker_progress();
                let video_peer = self.active_video_peer.take();
                let still_sharing = video_peer
                    .and_then(|id| self.contacts.get_mut(&id))
                    .is_some_and(|c| {
                        if let Some(share) = c.peer_share.as_mut() {
                            share.viewer_open = false;
                            true
                        } else {
                            false
                        }
                    });
                if still_sharing {
                    if let Some(pid) = video_peer {
                        self.push_notice_for_peer(
                            pid,
                            NoticeLevel::Info,
                            "Closed viewer window (peer is still sharing — run /view to reopen or /stop to end share).",
                        );
                    }
                    self.set_toast("Viewer closed (/view to reopen)");
                } else {
                    self.push_notice(NoticeLevel::Info, "Closed screen viewer.");
                }
            }
            WorkerEvent::Error {
                worker_gen,
                message,
            } => {
                if self.worker.is_current_gen(worker_gen) {
                    self.last_worker_error = Some((worker_gen, message.clone()));
                    let may_recover = (self.worker.mode() == ShareMode::Sharing
                        && self.active_tx_frames_sent == 0
                        && (self
                            .pending_fps_switch
                            .is_some_and(|p| p.worker_gen == worker_gen)
                            || self.worker.active_choice().is_some_and(|c| c.tx_hw)))
                        || (self.worker.mode() == ShareMode::Viewing
                            && self.active_rx_frames_decoded == 0
                            && self.worker.active_choice().is_some_and(|c| c.rx_hw));
                    if may_recover {
                        tracing::warn!("video worker startup error (may recover): {message}");
                    } else if let Some(pid) = self.active_video_peer {
                        self.push_notice_for_peer(
                            pid,
                            NoticeLevel::Error,
                            format!("Video worker: {message}"),
                        );
                    } else {
                        self.push_notice(NoticeLevel::Error, format!("Video worker: {message}"));
                    }
                }
            }
            WorkerEvent::Exited { worker_gen } => {
                if !self.worker.is_current_gen(worker_gen) {
                    return;
                }
                if self.worker.mode() != ShareMode::Idle {
                    let was_sharing = self.worker.mode() == ShareMode::Sharing;
                    let active_choice = self.worker.active_choice();
                    let tx_frames = self.active_tx_frames_sent;
                    let rx_frames = self.active_rx_frames_decoded;
                    let last_err = self
                        .last_worker_error
                        .take()
                        .filter(|(g, _)| *g == worker_gen)
                        .map(|(_, m)| m);
                    let video_peer = self.active_video_peer.take();
                    let pending_fps = self
                        .pending_fps_switch
                        .take()
                        .filter(|p| p.worker_gen == worker_gen);
                    self.tx_stream_info = None;
                    self.worker_stats = None;
                    self.reset_worker_progress();
                    self.worker.stop().await;
                    let deferred_err = (was_sharing
                        && tx_frames == 0
                        && (pending_fps.is_some() || active_choice.is_some_and(|c| c.tx_hw)))
                        || (!was_sharing
                            && rx_frames == 0
                            && active_choice.is_some_and(|c| c.rx_hw));
                    let had_pending_fps = pending_fps.is_some();
                    if was_sharing {
                        let fell_back = if let Some(pending) = pending_fps
                            && tx_frames == 0
                            && video_peer == Some(pending.peer_id)
                        {
                            let reason = last_err
                                .as_deref()
                                .unwrap_or("video worker exited before first frame");
                            self.rollback_failed_fps_switch(pending, reason).await
                        } else if let (Some(peer_id), Some(failed_choice)) =
                            (video_peer, active_choice)
                            && tx_frames == 0
                            && failed_choice.tx_hw
                        {
                            let reason = last_err
                                .as_deref()
                                .unwrap_or("video worker exited before first frame");
                            self.try_tx_fallback(peer_id, failed_choice, reason).await
                        } else {
                            false
                        };
                        if !fell_back {
                            if deferred_err
                                && !had_pending_fps
                                && let Some(msg) = last_err
                            {
                                if let Some(pid) = video_peer {
                                    self.push_notice_for_peer(
                                        pid,
                                        NoticeLevel::Error,
                                        format!("Video worker: {msg}"),
                                    );
                                } else {
                                    self.push_notice(
                                        NoticeLevel::Error,
                                        format!("Video worker: {msg}"),
                                    );
                                }
                            }
                            if let Some(peer_id) = video_peer {
                                let _ = self.p2p.send_stop_share(peer_id);
                            }
                        }
                    } else if let Some(peer_id) = video_peer {
                        let fell_back = if let Some(failed_choice) = active_choice
                            && rx_frames == 0
                            && failed_choice.rx_hw
                        {
                            let reason = last_err
                                .as_deref()
                                .unwrap_or("video worker exited before first frame");
                            self.handle_rx_hw_startup_failure(peer_id, failed_choice, reason)
                        } else {
                            false
                        };
                        if !fell_back {
                            if deferred_err && let Some(msg) = last_err {
                                self.push_notice_for_peer(
                                    peer_id,
                                    NoticeLevel::Error,
                                    format!("Video worker: {msg}"),
                                );
                            }
                            if let Some(c) = self.contacts.get_mut(&peer_id)
                                && let Some(share) = c.peer_share.as_mut()
                            {
                                share.viewer_open = false;
                            }
                        }
                    }
                }
            }
        }
    }
}
