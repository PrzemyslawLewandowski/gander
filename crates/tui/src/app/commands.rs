use super::*;

impl App {
    pub(super) fn handle_to_command(&mut self, arg: &str) {
        if arg.is_empty() {
            self.open_contact_picker("");
            return;
        }

        if arg == "-" {
            if let Some(prev) = self.previous_contact
                && self.contacts.contains_key(&prev)
            {
                self.switch_to_contact(prev);
            } else {
                self.set_toast("No previous contact");
            }
            return;
        }

        // Fast-path exact alias or exact EndpointId match.
        if let Some(peer_id) = self.config.resolve_contact(arg)
            && self.contacts.contains_key(&peer_id)
        {
            self.switch_to_contact(peer_id);
            return;
        }

        // Fast-path unambiguous fuzzy match across saved contacts.
        let mut fuzzy_matches: Vec<(i32, EndpointId)> = self
            .contacts
            .values()
            .filter_map(|c| {
                let mut best = fuzzy_score(arg, &c.alias);
                if let Some(name) = &c.advertised_name
                    && let Some(s) = fuzzy_score(arg, name)
                {
                    best = Some(best.map_or(s, |b| b.max(s)));
                }
                if let Some(s) = fuzzy_score(arg, &c.peer_id.to_string()) {
                    best = Some(best.map_or(s, |b| b.max(s)));
                }
                best.map(|s| (s, c.peer_id))
            })
            .collect();
        fuzzy_matches.sort_by_key(|a| std::cmp::Reverse(a.0));

        if fuzzy_matches.len() == 1 {
            self.switch_to_contact(fuzzy_matches[0].1);
            return;
        }

        self.open_contact_picker(arg);
    }

    pub(super) fn handle_unread_command(&mut self) {
        // Priority 1: incoming screen-share offer (non-active first, then active).
        let offers = self.incoming_share_offers();
        if let Some((id, _)) = offers
            .iter()
            .find(|(id, _)| Some(*id) != self.active_contact)
            .or_else(|| offers.first())
        {
            self.switch_to_contact(*id);
            return;
        }

        // Priority 2: contact with unread messages (most recent activity first).
        let unread_target = self
            .contacts
            .values()
            .filter(|c| c.unread_count > 0 && Some(c.peer_id) != self.active_contact)
            .max_by_key(|c| c.last_activity_ts)
            .map(|c| c.peer_id);

        if let Some(id) = unread_target {
            self.switch_to_contact(id);
        } else {
            self.set_toast("All caught up");
        }
    }

    pub(super) fn pair_peer(&mut self, peer_id: EndpointId, preferred_alias: Option<&str>) {
        let local_id = self.p2p.local_id();
        // Open the chat store before mutating `config.toml` so a disk/permission failure cannot
        // persist a contact that is missing from in-memory state.
        let mut preopened_view = if !self.contacts.contains_key(&peer_id) {
            match ContactViewState::open(&self.paths, peer_id, String::new()) {
                Ok(view) => Some(view),
                Err(e) => {
                    self.push_notice(
                        NoticeLevel::Error,
                        format!("Failed opening chat store: {e}"),
                    );
                    return;
                }
            }
        } else {
            None
        };

        let alias = if let Some(existing) = self.config.find_contact(peer_id) {
            existing.alias.clone()
        } else {
            match self
                .config
                .add_contact(&self.paths, local_id, peer_id, preferred_alias, None)
            {
                Ok(entry) => entry.alias,
                Err(e) => {
                    self.push_notice(NoticeLevel::Error, format!("Failed adding contact: {e}"));
                    return;
                }
            }
        };

        if let Some(mut view) = preopened_view.take() {
            view.alias = alias.clone();
            self.contacts.insert(peer_id, view);
        }

        self.session_rejected.remove(&peer_id);
        self.remove_pending_request(peer_id);
        self.p2p.add_peer(peer_id, None);
        self.switch_to_contact(peer_id);
        self.push_notice(
            NoticeLevel::Info,
            format!("Added contact '{alias}' ({peer_id}) and connecting..."),
        );
        self.set_toast(format!("Added {alias}"));
    }

    pub(super) fn reject_pending_request(&mut self, peer_id: EndpointId) {
        self.remove_pending_request(peer_id);
        if self.session_rejected.len() >= MAX_SESSION_REJECTED
            && !self.session_rejected.contains(&peer_id)
            && let Some(&evict) = self.session_rejected.iter().next()
        {
            self.session_rejected.remove(&evict);
        }
        self.session_rejected.insert(peer_id);
        self.set_toast("Rejected & muted peer for this session");
    }

    pub(super) async fn block_peer_now(&mut self, peer_id: EndpointId) {
        let local_id = self.p2p.local_id();
        if peer_id == local_id {
            self.push_notice(NoticeLevel::Error, "Cannot block your own EndpointId.");
            return;
        }

        let label = self
            .contacts
            .get(&peer_id)
            .map(|c| format!("'{}' ({peer_id})", c.alias))
            .unwrap_or_else(|| peer_id.to_string());

        // Persist the blocklist change before mutating in-memory contacts or P2P state.
        if let Err(e) = self.config.block_peer(&self.paths, local_id, peer_id) {
            self.push_notice(NoticeLevel::Error, format!("Failed saving blocklist: {e}"));
            return;
        }

        // Tear down any active share/ring targeting this peer before blocking.
        if self
            .outgoing_share_offer
            .as_ref()
            .is_some_and(|o| o.peer_id == peer_id)
        {
            self.cancel_outgoing_offer(true, "cancelled").await;
        }
        if self.active_video_peer == Some(peer_id) {
            self.active_video_peer = None;
            self.tx_stream_info = None;
            self.worker_stats = None;
            if self.worker.mode() != ShareMode::Idle {
                self.worker.stop().await;
            }
            let _ = self.p2p.send_stop_share(peer_id);
        }
        self.close_call_modal_if_for(peer_id);

        self.remove_pending_request(peer_id);
        self.session_rejected.remove(&peer_id);
        self.contacts.remove(&peer_id);
        if self.previous_contact == Some(peer_id) {
            self.previous_contact = None;
        }

        self.p2p.block_peer(peer_id);

        if self.active_contact == Some(peer_id) {
            self.active_contact = None;
            self.input.clear();
            if let Some(next_id) = self
                .config
                .active_contact_id()
                .filter(|id| self.contacts.contains_key(id))
                .or_else(|| self.contacts.keys().next().copied())
            {
                self.switch_to_contact(next_id);
            }
        }

        self.push_notice(
            NoticeLevel::Info,
            format!("Permanently blocked {label}."),
        );
        self.set_toast("Peer blocked");
    }

    pub(super) fn unblock_peer_now(&mut self, peer_id: EndpointId) {
        match self.config.unblock_peer(&self.paths, peer_id) {
            Ok(true) => {
                self.p2p.unblock_peer(peer_id);
                self.push_notice(NoticeLevel::Info, format!("Unblocked peer {peer_id}."));
                self.set_toast("Peer unblocked");
            }
            Ok(false) => {
                self.set_toast("Peer is not in the blocklist");
            }
            Err(e) => {
                self.push_notice(NoticeLevel::Error, format!("Failed updating blocklist: {e}"));
            }
        }
    }

    pub(super) async fn remove_contact_confirmed(&mut self, peer_id: EndpointId, delete_history: bool) {
        let alias = self.contact_alias(peer_id);

        // Persist removal to `config.toml` before mutating in-memory contacts or disconnecting P2P.
        if let Err(e) = self.config.remove_contact(&self.paths, peer_id) {
            self.push_notice(NoticeLevel::Error, format!("Failed removing contact: {e}"));
            return;
        }

        if self
            .outgoing_share_offer
            .as_ref()
            .is_some_and(|o| o.peer_id == peer_id)
        {
            self.cancel_outgoing_offer(true, "cancelled").await;
        }
        if self.active_video_peer == Some(peer_id) {
            self.active_video_peer = None;
            self.tx_stream_info = None;
            self.worker_stats = None;
            if self.worker.mode() != ShareMode::Idle {
                self.worker.stop().await;
            }
            let _ = self.p2p.send_stop_share(peer_id);
        }
        self.close_call_modal_if_for(peer_id);

        self.p2p.remove_peer(peer_id);

        // Drop ContactViewState (and its open ChatStore file handle) before deleting history on disk.
        self.contacts.remove(&peer_id);
        if self.previous_contact == Some(peer_id) {
            self.previous_contact = None;
        }

        if delete_history
            && let Err(e) = delete_peer_history(&self.paths, peer_id)
        {
            self.push_notice(
                NoticeLevel::Error,
                format!("Removed '{alias}', but failed deleting history: {e}"),
            );
        }

        if self.active_contact == Some(peer_id) {
            self.active_contact = None;
            self.input.clear();
            if let Some(next_id) = self
                .config
                .active_contact_id()
                .filter(|id| self.contacts.contains_key(id))
                .or_else(|| self.contacts.keys().next().copied())
            {
                self.switch_to_contact(next_id);
            }
        }

        let hist_note = if delete_history {
            "history deleted"
        } else {
            "history kept"
        };
        self.push_notice(
            NoticeLevel::Info,
            format!("Removed contact '{alias}' ({hist_note})."),
        );
        self.set_toast(format!("Removed {alias}"));
    }

    pub(super) async fn execute_input(&mut self, raw: &str) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }

        if let Some(cmd) = parse_command(trimmed) {
            match cmd {
                ParsedCommand::To(arg) => self.handle_to_command(arg),
                ParsedCommand::Unread => self.handle_unread_command(),
                ParsedCommand::Share => self.toggle_screen_share().await,
                ParsedCommand::View(arg) => self.handle_view_command(arg).await,
                ParsedCommand::Decline(arg) => self.handle_decline_command(arg),
                ParsedCommand::Stop => self.stop_active_video(true).await,
                ParsedCommand::PickScreen => self.pick_screen().await,
                ParsedCommand::Quality(arg) => self.handle_quality_command(arg).await,
                ParsedCommand::Fps(arg) => self.handle_fps_command(arg).await,
                ParsedCommand::Theme(arg) => self.handle_theme_command(arg),
                ParsedCommand::Settings => self.open_settings_modal(),
                ParsedCommand::Id => {
                    let id = self.p2p.local_id().to_string();
                    self.push_notice(NoticeLevel::Info, format!("Local EndpointId: {id}"));
                    let bg_tx = self.bg_tx.clone();
                    tokio::spawn(async move {
                        if copy_to_clipboard(&id).await.is_ok() {
                            let _ = bg_tx.send(BgTaskEvent::Toast(
                                "Copied EndpointId to clipboard".into(),
                            ));
                        }
                    });
                    self.set_active_scroll_from_bottom(0);
                }
                ParsedCommand::Add(arg) => {
                    if arg.is_empty() {
                        self.open_add_form();
                        return;
                    }
                    let mut tokens = arg.split_whitespace();
                    let Some(id_str) = tokens.next() else {
                        self.open_add_form();
                        return;
                    };
                    let alias = tokens.next();
                    match EndpointId::from_str(id_str) {
                        Ok(peer_id) => self.pair_peer(peer_id, alias),
                        Err(e) => {
                            self.push_notice(
                                NoticeLevel::Error,
                                format!("Invalid EndpointId '{id_str}': {e}"),
                            );
                        }
                    }
                    self.set_active_scroll_from_bottom(0);
                }
                ParsedCommand::Invite(arg) => {
                    if arg.is_empty() {
                        self.open_invite_form();
                    } else {
                        self.handle_invite_command(arg).await;
                    }
                }
                ParsedCommand::Join(arg) => {
                    if arg.is_empty() {
                        self.push_notice(
                            NoticeLevel::Error,
                            "Usage: /join <gander://invite/...>",
                        );
                    } else {
                        self.join_invite_uri(arg);
                    }
                    self.set_active_scroll_from_bottom(0);
                }
                ParsedCommand::RegisterHandler => {
                    match std::env::current_exe()
                        .context("failed locating current executable")
                        .and_then(|exe| register_url_handler(&exe))
                    {
                        Ok(msg) => {
                            self.push_notice(NoticeLevel::Info, msg);
                            self.set_toast("gander:// handler registered");
                        }
                        Err(e) => {
                            self.push_notice(
                                NoticeLevel::Error,
                                format!("Failed registering gander:// handler: {e}"),
                            );
                        }
                    }
                    self.set_active_scroll_from_bottom(0);
                }
                ParsedCommand::UnregisterHandler => {
                    match unregister_url_handler() {
                        Ok(msg) => {
                            self.push_notice(NoticeLevel::Info, msg);
                            self.set_toast("gander:// handler removed");
                        }
                        Err(e) => {
                            self.push_notice(
                                NoticeLevel::Error,
                                format!("Failed removing gander:// handler: {e}"),
                            );
                        }
                    }
                    self.set_active_scroll_from_bottom(0);
                }
                ParsedCommand::Name(arg) => self.handle_name_command(arg),
                ParsedCommand::Rename(arg) => self.handle_rename_command(arg),
                ParsedCommand::Accept(arg) => self.handle_accept_command(arg),
                ParsedCommand::Reject => self.handle_reject_command(),
                ParsedCommand::Block(arg) => self.handle_block_command(arg).await,
                ParsedCommand::Unblock(arg) => self.handle_unblock_command(arg),
                ParsedCommand::Blocked => self.handle_blocked_command(),
                ParsedCommand::Remove(arg) => self.handle_remove_command(arg),
                ParsedCommand::Copy => self.copy_latest().await,
                ParsedCommand::Stats => {
                    let target_peer = self.active_video_peer.or(self.active_contact);
                    let s = target_peer
                        .map(|pid| self.p2p.stats(pid))
                        .unwrap_or_default();
                    let peer_label = target_peer
                        .map(|pid| format!(" [{}]", self.contact_alias(pid)))
                        .unwrap_or_default();
                    let dgram_mtu = s
                        .max_datagram_size
                        .map(|m| format!("{m} B"))
                        .unwrap_or_else(|| "disabled".to_string());
                    let mut lines = vec![format!(
                        "Stats{peer_label} ({:.1}s) | TX: {} stream, {} dgram, {} dropped ({:.1} fps, {:.0} kbps, avg {} B) | RX: {} stream, {} dgram, seq_gaps={}, ipc_drops={} ({:.1} fps, {:.0} kbps, avg {} B) | MaxDgram: {}",
                        s.elapsed_secs,
                        s.frames_tx_stream,
                        s.frames_tx_datagram,
                        s.frames_tx_dropped,
                        s.tx_fps,
                        s.tx_kbps,
                        s.avg_tx_frame_bytes,
                        s.frames_rx_stream,
                        s.frames_rx_datagram,
                        s.rx_seq_gaps,
                        s.rx_ipc_dropped,
                        s.rx_fps,
                        s.rx_kbps,
                        s.avg_rx_frame_bytes,
                        dgram_mtu,
                    )];
                    if let Some(info) = &self.tx_stream_info {
                        lines.push(format!(
                            "TX encode: {}x{} @ {} fps | {} {} kbps (peak {}, {}, {})",
                            info.width,
                            info.height,
                            info.fps,
                            info.quality,
                            info.target_bitrate_kbps,
                            info.max_bitrate_kbps,
                            info.rate_control,
                            info.path,
                        ));
                    }
                    let recent = &s.recent;
                    if recent.window_secs > 0.0 {
                        if recent.tx_fps > 0.0 || recent.tx_dropped > 0 {
                            lines.push(format!(
                                "TX (1s): {:.1} fps | {:.0} kbps | drop={} qmax={}/32 | max_frame={:.1} KB | write_max={}ms | kf={}",
                                recent.tx_fps,
                                recent.tx_kbps,
                                recent.tx_dropped,
                                recent.tx_max_queue_depth,
                                recent.tx_max_frame_bytes as f64 / 1024.0,
                                recent.tx_max_write_ms,
                                recent.tx_keyframes,
                            ));
                        }
                        if recent.rx_fps > 0.0
                            || recent.rx_seq_gaps > 0
                            || recent.rx_ipc_dropped > 0
                        {
                            lines.push(format!(
                                "RX (1s): {:.1} fps | {:.0} kbps | seq_gap={} ipc_drop={} | max_frame={:.1} KB | pts_gap={}ms arr_gap={}ms | kf={}",
                                recent.rx_fps,
                                recent.rx_kbps,
                                recent.rx_seq_gaps,
                                recent.rx_ipc_dropped,
                                recent.rx_max_frame_bytes as f64 / 1024.0,
                                recent.rx_max_pts_gap_ms,
                                recent.rx_max_arrival_gap_ms,
                                recent.rx_keyframes,
                            ));
                        }
                        if recent.quic_rtt_ms.is_some() || recent.quic_sent_packets > 0 {
                            let path = match recent.quic_is_p2p {
                                Some(true) => "p2p",
                                Some(false) => "relay",
                                None => "-",
                            };
                            let rtt = recent
                                .quic_rtt_ms
                                .map(|r| format!("{r:.1}ms"))
                                .unwrap_or_else(|| "-".to_string());
                            let cwnd = recent
                                .quic_cwnd_bytes
                                .map(|c| format!("{:.1}KB", c as f64 / 1024.0))
                                .unwrap_or_else(|| "-".to_string());
                            lines.push(format!(
                                "QUIC (1s): path={} | rtt={} | cwnd={} | loss={}/{} | cong={}",
                                path,
                                rtt,
                                cwnd,
                                recent.quic_lost_packets,
                                recent.quic_sent_packets,
                                recent.quic_congestion_events,
                            ));
                        }
                    }
                    if let Some(ws) = &self.worker_stats {
                        if ws.is_tx {
                            lines.push(format!(
                                "TX worker (1s): cap={} enc_in={} enc_out={} sink={} ipc_drop={} | enc={:.1}/{:.1}ms | cap_gap={}ms ipc_q={}/32 ipc_w={}ms",
                                ws.stage_in_frames,
                                ws.codec_in_frames,
                                ws.codec_out_frames,
                                ws.sink_frames,
                                ws.drop_count,
                                ws.codec_avg_ms_x10 as f64 / 10.0,
                                ws.codec_max_ms_x10 as f64 / 10.0,
                                ws.max_gap_ms,
                                ws.ipc_queue_max,
                                ws.max_io_ms,
                            ));
                        } else {
                            lines.push(format!(
                                "RX worker (1s): in={} dec_in={} dec_out={} push_err={} | dec={:.1}/{:.1}ms | dec_gap={}ms push={}ms",
                                ws.stage_in_frames,
                                ws.codec_in_frames,
                                ws.codec_out_frames,
                                ws.drop_count,
                                ws.codec_avg_ms_x10 as f64 / 10.0,
                                ws.codec_max_ms_x10 as f64 / 10.0,
                                ws.max_gap_ms,
                                ws.max_io_ms,
                            ));
                        }
                    }
                    lines.push(format!(
                        "Local codecs: HW enc {:?} / dec {:?} | SW enc {:?} / dec {:?}",
                        self.local_caps.hw_encoders,
                        self.local_caps.hw_decoders,
                        self.local_caps.sw_encoders,
                        self.local_caps.sw_decoders,
                    ));
                    self.push_notice(NoticeLevel::Info, lines.join("\n"));
                    self.set_active_scroll_from_bottom(0);
                }
                ParsedCommand::Help => {
                    self.push_notice(
                        NoticeLevel::Info,
                        "Commands: /to [name|-], /unread, /add [id] [alias], /invite [alias] [email] | list | revoke <id>, /join <uri>, /register-handler, /unregister-handler, /name [name|clear], /rename [old] [new], /accept [alias], /reject, /block [contact|id], /unblock [id], /blocked, /remove [contact], /share, /view [alias], /decline [alias], /stop, /pick-screen, /quality [low|auto|high], /fps [15|30|60|auto], /theme [auto|nordic-dark|nordic-light|ansi|high-contrast], /settings, /id, /copy, /stats, /help, /quit\nShortcuts: Enter (send) | Ctrl+S (share) | Ctrl+Y (copy latest/URL) | Up/Down/PgUp/PgDn (scroll) | Ctrl+Q (quit)",
                    );
                    self.set_active_scroll_from_bottom(0);
                }
                ParsedCommand::Quit => {
                    self.should_quit = true;
                }
                ParsedCommand::Unknown(name) => {
                    self.push_notice(
                        NoticeLevel::Error,
                        format!("Unknown command '{name}'. Type /help for available commands."),
                    );
                }
            }
            return;
        }

        // Regular chat message: persist to active contact's JSONL & Outbox first, then transmit if online.
        let Some(peer_id) = self.active_contact else {
            self.push_notice(
                NoticeLevel::Warning,
                "No contact selected. Add one with `/add <id> [alias]` or switch via `/to`.",
            );
            return;
        };
        let Some(view) = self.contacts.get_mut(&peer_id) else {
            return;
        };
        match view.store.append_outgoing(trimmed.to_string()) {
            Ok(msg) => {
                let idx = view.store.messages().len() - 1;
                push_timeline_bounded(&mut view.timeline, TimelineItem::Chat(idx));
                view.last_activity_ts = msg.ts;
                view.scroll_from_bottom = 0;
                if view.conn_state != ConnState::Offline {
                    let _ = self.p2p.send_chat(peer_id, msg.id, msg.ts, msg.body);
                }
            }
            Err(e) => {
                self.push_notice(NoticeLevel::Error, format!("Failed saving message: {e}"));
            }
        }
    }

    pub(super) async fn handle_invite_command(&mut self, arg: &str) {
        let trimmed = arg.trim();
        if trimmed.eq_ignore_ascii_case("list") {
            match self.invites.active_invites() {
                Ok(list) if list.is_empty() => {
                    self.push_notice(NoticeLevel::Info, "No active pending invites.");
                }
                Ok(list) => {
                    let now = now_unix_secs();
                    let lines = list
                        .iter()
                        .map(|inv| {
                            let rem_hours = inv.expires_at.saturating_sub(now) / 3600;
                            let lbl = inv
                                .label
                                .as_deref()
                                .map(|l| format!(" label={l}"))
                                .unwrap_or_default();
                            format!("  {}  (expires in {}h){lbl}", inv.short_id, rem_hours)
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    self.push_notice(
                        NoticeLevel::Info,
                        format!("Active single-use invites:\n{lines}"),
                    );
                }
                Err(e) => {
                    self.push_notice(
                        NoticeLevel::Error,
                        format!("Failed reading invites: {e}"),
                    );
                }
            }
            self.set_active_scroll_from_bottom(0);
            return;
        }

        if let Some(rest) = trimmed.strip_prefix("revoke")
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            let short_id = rest.trim();
            if short_id.is_empty() {
                self.push_notice(NoticeLevel::Error, "Usage: /invite revoke <short_id>");
                return;
            }
            match self.invites.revoke(short_id) {
                Ok(true) => {
                    self.push_notice(
                        NoticeLevel::Info,
                        format!("Revoked invite '{short_id}'."),
                    );
                    self.set_toast("Invite revoked");
                }
                Ok(false) => {
                    self.push_notice(
                        NoticeLevel::Warning,
                        format!("No active invite found with id '{short_id}'."),
                    );
                }
                Err(e) => {
                    self.push_notice(
                        NoticeLevel::Error,
                        format!("Failed revoking invite: {e}"),
                    );
                }
            }
            self.set_active_scroll_from_bottom(0);
            return;
        }

        // Parse optional `[alias]` and optional `[email]` (token containing `@`).
        let mut alias: Option<&str> = None;
        let mut email: Option<&str> = None;
        for token in trimmed.split_whitespace() {
            if token.contains('@') && email.is_none() {
                email = Some(token);
            } else if alias.is_none() {
                alias = Some(token);
            }
        }

        self.create_invite_now(alias, email).await;
    }

    pub(super) async fn create_invite_now(&mut self, alias: Option<&str>, email: Option<&str>) {
        let local_id = self.p2p.local_id();
        let display_name = self.config.display_name.clone();
        match self.invites.create_invite(
            local_id,
            display_name.as_deref(),
            alias,
            DEFAULT_INVITE_TTL_SECS,
        ) {
            Ok((entry, uri)) => {
                let snippet = build_invite_snippet(&uri, display_name.as_deref());
                let lbl_note = entry
                    .label
                    .as_deref()
                    .map(|l| format!(" for '{l}'"))
                    .unwrap_or_default();
                self.push_notice(
                    NoticeLevel::Info,
                    format!(
                        "Created single-use invite [{}]{lbl_note} (expires in 7d):\n{uri}",
                        entry.short_id
                    ),
                );
                let bg_tx = self.bg_tx.clone();
                let email_owned = email.map(str::to_owned);
                let subject = match &display_name {
                    Some(n) => format!("{n} invited you to gander"),
                    None => "Invitation to chat on gander".to_string(),
                };
                tokio::spawn(async move {
                    let copied = copy_to_clipboard(&snippet).await.is_ok();
                    if let Some(addr) = email_owned {
                        if let Some(cmd) =
                            resolve_terminal_mailto_command(&addr, &subject, &snippet).await
                        {
                            let _ = bg_tx.send(BgTaskEvent::RunForegroundMailto {
                                cmd,
                                addr,
                                copied,
                            });
                            return;
                        }
                        match open_mailto(&addr, &subject, &snippet).await {
                            Ok(()) => {
                                let _ = bg_tx.send(BgTaskEvent::Toast(format!(
                                    "Opened mail draft for {addr}"
                                )));
                            }
                            Err(e) => {
                                let _ = bg_tx.send(BgTaskEvent::Notice(
                                    NoticeLevel::Warning,
                                    format!(
                                        "Could not open mail client ({e}); invite is in your clipboard."
                                    ),
                                ));
                                if copied {
                                    let _ = bg_tx.send(BgTaskEvent::Toast(
                                        "Invite copied to clipboard".into(),
                                    ));
                                }
                            }
                        }
                    } else if copied {
                        let _ = bg_tx
                            .send(BgTaskEvent::Toast("Invite copied to clipboard".into()));
                    }
                });
            }
            Err(e) => {
                self.push_notice(
                    NoticeLevel::Error,
                    format!("Failed creating invite: {e}"),
                );
            }
        }
        self.set_active_scroll_from_bottom(0);
    }

    pub(super) fn join_invite_uri(&mut self, raw: &str) {
        let parsed = match decode_invite_uri(raw) {
            Ok(p) => p,
            Err(e) => {
                self.push_notice(NoticeLevel::Error, format!("Invalid invite URI: {e}"));
                return;
            }
        };
        let local_id = self.p2p.local_id();
        if parsed.peer_id == local_id {
            self.push_notice(
                NoticeLevel::Error,
                "Cannot join your own invite link.",
            );
            return;
        }

        // Open the chat store before persisting to `config.toml` so failures cannot desync state.
        let mut preopened_view = if !self.contacts.contains_key(&parsed.peer_id) {
            match ContactViewState::open(&self.paths, parsed.peer_id, String::new()) {
                Ok(view) => Some(view),
                Err(e) => {
                    self.push_notice(
                        NoticeLevel::Error,
                        format!("Failed opening chat store: {e}"),
                    );
                    return;
                }
            }
        } else {
            None
        };

        let alias = if let Some(existing) = self.config.find_contact(parsed.peer_id) {
            let alias = existing.alias.clone();
            if let Err(e) = self.config.set_pending_invite_token(
                &self.paths,
                parsed.peer_id,
                Some(parsed.token.clone()),
            ) {
                self.push_notice(
                    NoticeLevel::Error,
                    format!("Failed saving invite token: {e}"),
                );
                return;
            }
            alias
        } else {
            match self.config.add_contact(
                &self.paths,
                local_id,
                parsed.peer_id,
                parsed.name.as_deref(),
                Some(parsed.token.clone()),
            ) {
                Ok(entry) => entry.alias,
                Err(e) => {
                    self.push_notice(NoticeLevel::Error, format!("Failed adding contact: {e}"));
                    return;
                }
            }
        };

        if let Some(mut view) = preopened_view.take() {
            view.alias = alias.clone();
            view.advertised_name = parsed.name.clone();
            self.contacts.insert(parsed.peer_id, view);
        }

        self.session_rejected.remove(&parsed.peer_id);
        self.remove_pending_request(parsed.peer_id);
        self.p2p.add_peer(parsed.peer_id, Some(parsed.token));
        self.switch_to_contact(parsed.peer_id);
        self.push_notice(
            NoticeLevel::Info,
            format!("Joined invite from '{alias}' ({}) — connecting...", parsed.peer_id),
        );
        self.set_toast(format!("Connecting to {alias}"));
    }

    pub(super) fn handle_name_command(&mut self, arg: &str) {
        if arg.is_empty() {
            match &self.config.display_name {
                Some(name) => self.push_notice(
                    NoticeLevel::Info,
                    format!("Your display name: {name} (use /name <new> or /name clear)."),
                ),
                None => self.push_notice(
                    NoticeLevel::Info,
                    "No display name set (use /name <your_name>).",
                ),
            }
            self.set_active_scroll_from_bottom(0);
            return;
        }

        let target = if arg.eq_ignore_ascii_case("clear") {
            None
        } else {
            Some(arg)
        };
        match self.config.set_display_name(&self.paths, target) {
            Ok(saved) => {
                self.p2p.set_display_name(saved.clone());
                match saved {
                    Some(name) => {
                        self.push_notice(
                            NoticeLevel::Info,
                            format!("Display name set to '{name}' (advertised on new handshakes)."),
                        );
                        self.set_toast(format!("Name: {name}"));
                    }
                    None => {
                        self.push_notice(NoticeLevel::Info, "Cleared local display name.");
                        self.set_toast("Display name cleared");
                    }
                }
            }
            Err(e) => {
                self.push_notice(NoticeLevel::Error, format!("{e}"));
            }
        }
        self.set_active_scroll_from_bottom(0);
    }

    pub(super) fn handle_rename_command(&mut self, arg: &str) {
        if arg.trim().is_empty() {
            self.open_rename_form();
            return;
        }
        let tokens: Vec<&str> = arg.split_whitespace().collect();
        let (target_id, new_alias) = match tokens.as_slice() {
            [new_alias] => {
                let Some(active) = self.active_contact else {
                    self.push_notice(
                        NoticeLevel::Error,
                        "No active contact. Usage: /rename <old_alias> <new_alias>",
                    );
                    return;
                };
                (active, *new_alias)
            }
            [old_alias, new_alias] => {
                let Some(id) = self.config.resolve_contact(old_alias) else {
                    self.push_notice(
                        NoticeLevel::Error,
                        format!("Unknown contact '{old_alias}'."),
                    );
                    return;
                };
                (id, *new_alias)
            }
            _ => {
                self.push_notice(
                    NoticeLevel::Error,
                    "Usage: /rename <new_alias> or /rename <old_alias> <new_alias>",
                );
                return;
            }
        };

        let old_name = self.contact_alias(target_id);
        match self.config.rename_contact(&self.paths, target_id, new_alias) {
            Ok(normalized) => {
                if let Some(view) = self.contacts.get_mut(&target_id) {
                    view.alias = normalized.clone();
                }
                self.push_notice_for_peer(
                    target_id,
                    NoticeLevel::Info,
                    format!("Renamed '{old_name}' to '{normalized}'."),
                );
                self.set_toast(format!("Renamed to {normalized}"));
            }
            Err(e) => {
                self.push_notice(NoticeLevel::Error, format!("Rename failed: {e}"));
            }
        }
        self.set_active_scroll_from_bottom(0);
    }

    pub(super) fn handle_accept_command(&mut self, arg: &str) {
        // Explicit EndpointId still works if someone pastes one directly.
        if !arg.is_empty()
            && let Ok(peer_id) = EndpointId::from_str(arg)
        {
            let adv = self
                .pending_requests
                .iter()
                .find(|r| r.peer_id == peer_id)
                .and_then(|r| r.advertised_name.clone());
            self.pair_peer(peer_id, adv.as_deref());
            self.set_active_scroll_from_bottom(0);
            return;
        }

        let preferred_alias = if arg.is_empty() {
            None
        } else {
            Some(arg.to_string())
        };

        match self.pending_requests.len() {
            0 => {
                self.set_toast("No pending contact requests");
            }
            1 => {
                let req = self.pending_requests[0].clone();
                let alias = preferred_alias
                    .as_deref()
                    .or(req.advertised_name.as_deref());
                self.pair_peer(req.peer_id, alias);
            }
            _ => {
                let entries = self.build_request_entries();
                self.modal = ActiveModal::ContactPicker(ContactPickerState::new(
                    PickerPurpose::AcceptRequest { preferred_alias },
                    entries,
                    "",
                ));
            }
        }
        self.set_active_scroll_from_bottom(0);
    }

    pub(super) fn handle_reject_command(&mut self) {
        match self.pending_requests.len() {
            0 => {
                self.set_toast("No pending contact requests");
            }
            1 => {
                let peer_id = self.pending_requests[0].peer_id;
                self.reject_pending_request(peer_id);
            }
            _ => {
                let entries = self.build_request_entries();
                self.modal = ActiveModal::ContactPicker(ContactPickerState::new(
                    PickerPurpose::RejectRequest,
                    entries,
                    "",
                ));
            }
        }
    }

    pub(super) async fn handle_block_command(&mut self, arg: &str) {
        let target_id = if !arg.is_empty() {
            self.config
                .resolve_contact(arg)
                .or_else(|| EndpointId::from_str(arg).ok())
                .or_else(|| {
                    self.pending_requests
                        .iter()
                        .find(|r| {
                            r.advertised_name
                                .as_deref()
                                .is_some_and(|n| n.eq_ignore_ascii_case(arg))
                                || r.peer_id.to_string().starts_with(arg)
                        })
                        .map(|r| r.peer_id)
                })
        } else if let Some(active) = self.active_contact {
            Some(active)
        } else if self.pending_requests.len() == 1 {
            Some(self.pending_requests[0].peer_id)
        } else {
            None
        };

        let Some(peer_id) = target_id else {
            self.push_notice(
                NoticeLevel::Error,
                if arg.is_empty() {
                    "Usage: /block <contact|endpoint_id>".to_string()
                } else {
                    format!("Unknown contact or EndpointId '{arg}'.")
                },
            );
            return;
        };

        self.block_peer_now(peer_id).await;
        self.set_active_scroll_from_bottom(0);
    }

    pub(super) fn handle_unblock_command(&mut self, arg: &str) {
        let blocked: Vec<EndpointId> = self.config.parsed_blocked_peers().into_iter().collect();
        if blocked.is_empty() {
            self.set_toast("No blocked peers");
            return;
        }

        if arg.is_empty() {
            let entries: Vec<PickerEntry> = blocked
                .into_iter()
                .map(|peer_id| PickerEntry::BlockedPeer { peer_id })
                .collect();
            self.modal = ActiveModal::ContactPicker(ContactPickerState::new(
                PickerPurpose::UnblockPeer,
                entries,
                "",
            ));
            return;
        }

        if let Ok(peer_id) = EndpointId::from_str(arg) {
            self.unblock_peer_now(peer_id);
            self.set_active_scroll_from_bottom(0);
            return;
        }

        let prefix_matches: Vec<EndpointId> = blocked
            .into_iter()
            .filter(|id| id.to_string().starts_with(arg))
            .collect();
        if prefix_matches.len() == 1 {
            self.unblock_peer_now(prefix_matches[0]);
        } else {
            let entries: Vec<PickerEntry> = self
                .config
                .parsed_blocked_peers()
                .into_iter()
                .map(|peer_id| PickerEntry::BlockedPeer { peer_id })
                .collect();
            self.modal = ActiveModal::ContactPicker(ContactPickerState::new(
                PickerPurpose::UnblockPeer,
                entries,
                arg,
            ));
        }
        self.set_active_scroll_from_bottom(0);
    }

    pub(super) fn handle_blocked_command(&mut self) {
        if self.config.blocked_peers.is_empty() {
            self.push_notice(NoticeLevel::Info, "No blocked peers.");
        } else {
            let list = self
                .config
                .blocked_peers
                .iter()
                .map(|id| format!("  {id}"))
                .collect::<Vec<_>>()
                .join("\n");
            self.push_notice(
                NoticeLevel::Info,
                format!("Permanently blocked peers:\n{list}"),
            );
        }
        self.set_active_scroll_from_bottom(0);
    }

    pub(super) fn handle_remove_command(&mut self, arg: &str) {
        if self.contacts.is_empty() {
            self.set_toast("No contacts to remove");
            return;
        }

        if arg.is_empty() {
            if let Some(active) = self.active_contact {
                self.open_remove_confirm_modal(active);
            } else {
                let entries = self.build_contact_only_entries();
                self.modal = ActiveModal::ContactPicker(ContactPickerState::new(
                    PickerPurpose::RemoveContact,
                    entries,
                    "",
                ));
            }
            return;
        }

        if let Some(peer_id) = self.config.resolve_contact(arg)
            && self.contacts.contains_key(&peer_id)
        {
            self.open_remove_confirm_modal(peer_id);
            return;
        }

        let mut fuzzy_matches: Vec<(i32, EndpointId)> = self
            .contacts
            .values()
            .filter_map(|c| fuzzy_score(arg, &c.alias).map(|s| (s, c.peer_id)))
            .collect();
        fuzzy_matches.sort_by_key(|a| std::cmp::Reverse(a.0));
        if fuzzy_matches.len() == 1 {
            self.open_remove_confirm_modal(fuzzy_matches[0].1);
            return;
        }

        let entries = self.build_contact_only_entries();
        self.modal = ActiveModal::ContactPicker(ContactPickerState::new(
            PickerPurpose::RemoveContact,
            entries,
            arg,
        ));
    }

    pub(super) async fn copy_latest(&mut self) {
        let Some(latest) = self
            .active_view()
            .and_then(|v| v.store.latest_message())
            .cloned()
        else {
            self.set_toast("No messages to copy");
            return;
        };
        let (target, is_url) = extract_copy_target(&latest.body);
        let owned = target.to_string();
        let bg_tx = self.bg_tx.clone();
        tokio::spawn(async move {
            match copy_to_clipboard(&owned).await {
                Ok(()) => {
                    let _ = bg_tx.send(BgTaskEvent::Toast(if is_url {
                        "Copied URL to clipboard".into()
                    } else {
                        "Copied message to clipboard".into()
                    }));
                }
                Err(e) => {
                    let _ = bg_tx.send(BgTaskEvent::Notice(
                        NoticeLevel::Error,
                        format!("Clipboard error: {e}"),
                    ));
                }
            }
        });
    }

    pub(super) fn handle_theme_command(&mut self, arg: &str) {
        let trimmed = arg.trim();
        if trimmed.is_empty() {
            let items = ThemeName::ALL
                .iter()
                .map(|&name| OptionItem {
                    value: name,
                    label: name.to_string(),
                    meta: None,
                    description: name.description().to_string(),
                })
                .collect();
            let current = ThemeName::ALL
                .iter()
                .position(|&n| n == self.config.tui.theme);
            self.modal = ActiveModal::OptionPicker(DomainOptionPicker::Theme {
                original: self.config.tui.theme,
                state: OptionPickerState::new("Color Theme", ModalIntent::Navigation, items, current),
            });
            return;
        }

        match ThemeName::from_str(trimmed) {
            Ok(name) => self.apply_theme_choice(name),
            Err(e) => {
                self.push_notice(NoticeLevel::Error, e.to_string());
                self.set_active_scroll_from_bottom(0);
            }
        }
    }

    pub(super) fn apply_theme_choice(&mut self, name: ThemeName) {
        self.config.tui.theme = name;
        self.theme = Theme::from_config(name);
        if let Err(e) = self.config.save(&self.paths) {
            self.push_notice(NoticeLevel::Error, format!("Failed saving theme: {e}"));
        } else {
            self.push_notice(NoticeLevel::Info, format!("Theme set to {name}."));
            self.set_toast(format!("Theme: {name}"));
        }
        self.set_active_scroll_from_bottom(0);
    }

}
