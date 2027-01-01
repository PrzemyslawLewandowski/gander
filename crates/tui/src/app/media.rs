use super::*;

impl App {
    pub async fn expire_stale_share_offer(&mut self) -> bool {
        let mut changed = false;
        let outgoing_expired = self
            .outgoing_share_offer
            .as_ref()
            .is_some_and(|o| o.offered_at.elapsed() >= SHARE_OFFER_TIMEOUT);
        if outgoing_expired {
            self.cancel_outgoing_offer(true, "timed out").await;
            changed = true;
        }

        let expired_incoming: Vec<(EndpointId, String)> = self
            .contacts
            .values()
            .filter_map(|c| {
                c.incoming_share_offer
                    .as_ref()
                    .filter(|o| o.offered_at.elapsed() >= SHARE_OFFER_TIMEOUT)
                    .map(|_| (c.peer_id, c.alias.clone()))
            })
            .collect();
        for (peer_id, alias) in expired_incoming {
            if let Some(c) = self.contacts.get_mut(&peer_id) {
                c.incoming_share_offer = None;
            }
            self.close_call_modal_if_for(peer_id);
            self.push_notice_for_peer(
                peer_id,
                NoticeLevel::Info,
                format!("Screen share offer from {alias} timed out."),
            );
            changed = true;
        }
        changed
    }

    pub(super) async fn cancel_outgoing_offer(&mut self, notify_peer: bool, reason: &str) {
        let Some(offer) = self.outgoing_share_offer.take() else {
            return;
        };
        if notify_peer {
            let _ = self.p2p.send_stop_share(offer.peer_id);
        }
        let alias = self.contact_alias(offer.peer_id);
        self.push_notice_for_peer(
            offer.peer_id,
            NoticeLevel::Info,
            format!("Screen share offer to {alias} {reason}."),
        );
        self.set_toast(format!("Share offer {reason}"));
    }

    async fn query_x11_monitors(&self) -> Option<Vec<X11Monitor>> {
        #[cfg(test)]
        {
            self.x11_monitors_override.clone()
        }
        #[cfg(not(test))]
        {
            if is_x11_session() {
                Some(list_x11_monitors().await)
            } else {
                None
            }
        }
    }

    pub(super) fn send_share_offer_to(&mut self, peer_id: EndpointId) {
        let Some(view) = self.contacts.get(&peer_id) else {
            return;
        };
        if view.conn_state == ConnState::Offline {
            self.push_notice(NoticeLevel::Warning, "Cannot share screen while offline.");
            return;
        }
        let Some(tx_codec) = view.codecs.tx else {
            self.push_notice(
                NoticeLevel::Error,
                "No common TX video codec available with peer. Install hardware (or SW fallback) GStreamer codecs.",
            );
            return;
        };

        let fps = self.effective_tx_fps(tx_codec);
        let alias = view.alias.clone();
        let _ = self.p2p.send_offer_share(peer_id, tx_codec, fps);
        self.outgoing_share_offer = Some(OutgoingShareOffer {
            peer_id,
            codec: tx_codec,
            fps,
            offered_at: Instant::now(),
        });
        self.push_notice(
            NoticeLevel::Info,
            format!(
                "Offered screen share to {alias} ({tx_codec} @ {fps} fps) — waiting for acceptance (/stop to cancel)."
            ),
        );
        self.set_toast(format!("Ringing {alias}..."));
        self.set_active_scroll_from_bottom(0);
    }

    pub(super) async fn apply_x11_monitor_choice(
        &mut self,
        target: X11CaptureTarget,
        label: &str,
        peer_id: Option<EndpointId>,
        restart_active_share: bool,
    ) {
        self.worker.set_x11_capture(Some(target));
        if let Some(target_peer) = peer_id {
            self.send_share_offer_to(target_peer);
            return;
        }
        if restart_active_share
            && self.worker.mode() == ShareMode::Sharing
            && let Some(video_peer) = self.active_video_peer
            && let Some((tx_codec, conn_state)) = self
                .contacts
                .get(&video_peer)
                .and_then(|c| c.codecs.tx.map(|tx| (tx, c.conn_state)))
        {
            let fps = self.effective_tx_fps(tx_codec);
            let hevc_profile = self.negotiated_tx_hevc_profile(video_peer);
            self.tx_stream_info = None;
            self.worker_stats = None;
            self.reset_worker_progress();
            match self
                .worker
                .start(
                    ShareMode::Sharing,
                    tx_codec,
                    Some(fps),
                    &self.config.video,
                    TransportPath::from(conn_state),
                    self.session_quality,
                    hevc_profile,
                )
                .await
            {
                Ok(()) => {
                    self.set_toast(format!("Switched capture to {label}"));
                }
                Err(e) => {
                    self.active_video_peer = None;
                    let _ = self.p2p.send_stop_share(video_peer);
                    self.push_notice_for_peer(
                        video_peer,
                        NoticeLevel::Error,
                        format!("Failed switching X11 monitor: {e}"),
                    );
                    self.set_toast("Screen share stopped");
                }
            }
        } else {
            self.push_notice(
                NoticeLevel::Info,
                format!("Selected X11 capture: {label} (used on next /share)."),
            );
            self.set_toast(format!("Capture set: {label}"));
        }
        self.set_active_scroll_from_bottom(0);
    }

    /// Call-style screen sharing initiation / stop:
    /// - Currently sharing -> stops sharing & notifies active video peer.
    /// - Outgoing ring active -> cancels ring & notifies peer.
    /// - Otherwise -> on multi-monitor X11 opens the monitor picker with primary pre-selected;
    ///   otherwise sends `OfferShare` immediately.
    pub(super) async fn toggle_screen_share(&mut self) {
        if self.worker.mode() == ShareMode::Sharing {
            self.stop_active_video(true).await;
            return;
        }
        if self.outgoing_share_offer.is_some() {
            self.cancel_outgoing_offer(true, "cancelled").await;
            return;
        }

        let Some(peer_id) = self.active_contact else {
            self.push_notice(
                NoticeLevel::Warning,
                "Select a contact first via `/to` before sharing your screen.",
            );
            return;
        };
        let Some(view) = self.contacts.get(&peer_id) else {
            return;
        };
        if view.conn_state == ConnState::Offline {
            self.push_notice(NoticeLevel::Warning, "Cannot share screen while offline.");
            return;
        }
        if view.codecs.tx.is_none() {
            self.push_notice(
                NoticeLevel::Error,
                "No common TX video codec available with peer. Install hardware (or SW fallback) GStreamer codecs.",
            );
            return;
        }

        if let Some(monitors) = self.query_x11_monitors().await {
            if monitors.len() >= 2 {
                self.open_x11_monitor_picker(monitors, Some(peer_id), false);
                return;
            }
            let target = monitors
                .first()
                .map(|m| X11CaptureTarget::Rect {
                    x: m.x,
                    y: m.y,
                    width: m.width,
                    height: m.height,
                })
                .unwrap_or(X11CaptureTarget::Full);
            self.worker.set_x11_capture(Some(target));
        }

        self.send_share_offer_to(peer_id);
    }

    pub(super) fn negotiated_tx_hevc_profile(&self, peer_id: EndpointId) -> Option<HevcProfile> {
        let remote = &self.contacts.get(&peer_id)?.remote_caps;
        let local_effective = self
            .local_caps
            .without_hw_encoders(&self.runtime_failed_hw_encoders);
        let remote_effective = remote.without_hw_decoders(
            &self.contacts.get(&peer_id)?.peer_failed_hw_decoders,
        );
        negotiate_hevc_profile(&local_effective, &remote_effective)
    }

    pub(super) fn effective_tx_fps(&self, choice: CodecChoice) -> u32 {
        self.session_fps.unwrap_or(if choice.tx_hw {
            self.config.video.fps
        } else {
            self.config.video.sw_fps
        })
    }

    pub(crate) fn is_user_cancelled_worker_error(msg: &str) -> bool {
        let lower = msg.to_ascii_lowercase();
        lower.contains("cancel")
            || lower.contains("denied")
            || lower.contains("user closed")
            || lower.contains("portal request was closed")
            || lower.contains("dismissed")
    }

    pub(crate) fn renegotiate_peer_codecs(&mut self, peer_id: EndpointId) -> NegotiatedCodecs {
        let eff_local = self
            .local_caps
            .without_hw_encoders(&self.runtime_failed_hw_encoders)
            .without_hw_decoders(&self.runtime_failed_hw_decoders);
        let Some(view) = self.contacts.get_mut(&peer_id) else {
            return NegotiatedCodecs::default();
        };
        let eff_remote = view
            .remote_caps
            .without_hw_decoders(&view.peer_failed_hw_decoders);
        let negotiated = negotiate(&eff_local, &eff_remote, &self.config.video);
        view.codecs = negotiated;
        negotiated
    }

    pub(super) fn reset_worker_progress(&mut self) {
        self.active_tx_frames_sent = 0;
        self.active_rx_frames_decoded = 0;
        self.last_worker_error = None;
    }

    pub(super) async fn try_tx_fallback(
        &mut self,
        peer_id: EndpointId,
        failed_choice: CodecChoice,
        reason: &str,
    ) -> bool {
        if !failed_choice.tx_hw || Self::is_user_cancelled_worker_error(reason) {
            return false;
        }
        let mut current_failed = failed_choice;
        loop {
            if !current_failed.tx_hw {
                return false;
            }
            if !self
                .runtime_failed_hw_encoders
                .contains(&current_failed.codec)
            {
                self.runtime_failed_hw_encoders.push(current_failed.codec);
            }
            let Some(next_codec) = self.renegotiate_peer_codecs(peer_id).tx else {
                return false;
            };
            if next_codec == current_failed {
                return false;
            }
            let next_fps = self.effective_tx_fps(next_codec);
            let hevc_profile = self.negotiated_tx_hevc_profile(peer_id);
            let conn_state = self
                .contacts
                .get(&peer_id)
                .map_or(ConnState::Offline, |c| c.conn_state);
            let path = TransportPath::from(conn_state);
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
                        .send_start_share(peer_id, next_codec, next_fps, 0, 0);
                    self.push_notice_for_peer(
                        peer_id,
                        NoticeLevel::Warning,
                        format!(
                            "HW encoder {failed_choice} failed at startup; falling back to {next_codec} @ {next_fps} fps."
                        ),
                    );
                    self.set_toast(format!("Fallback: {next_codec}"));
                    return true;
                }
                Err(_) => {
                    current_failed = next_codec;
                }
            }
        }
    }

    pub(super) fn handle_rx_hw_startup_failure(
        &mut self,
        peer_id: EndpointId,
        failed_choice: CodecChoice,
        reason: &str,
    ) -> bool {
        if !failed_choice.rx_hw || Self::is_user_cancelled_worker_error(reason) {
            return false;
        }
        if !self
            .runtime_failed_hw_decoders
            .contains(&failed_choice.codec)
        {
            self.runtime_failed_hw_decoders.push(failed_choice.codec);
        }
        self.renegotiate_peer_codecs(peer_id);
        let _ = self.p2p.send_rx_codec_failed(peer_id, failed_choice);
        let alias = self.contact_alias(peer_id);
        self.push_notice_for_peer(
            peer_id,
            NoticeLevel::Warning,
            format!(
                "HW decoder {failed_choice} failed at startup; requesting fallback codec from {alias}..."
            ),
        );
        true
    }

    pub(super) fn resolve_share_target(&self, arg: &str, prefer_offer: bool) -> Option<EndpointId> {
        if !arg.is_empty() {
            return self.config.resolve_contact(arg);
        }
        if let Some(active) = self.active_contact
            && let Some(v) = self.contacts.get(&active)
            && (v.incoming_share_offer.is_some() || (!prefer_offer && v.peer_share.is_some()))
        {
            return Some(active);
        }
        if let Some((id, _)) = self.incoming_share_offers().first() {
            return Some(*id);
        }
        if !prefer_offer {
            return self
                .contacts
                .values()
                .find(|c| c.peer_share.is_some())
                .map(|c| c.peer_id);
        }
        None
    }

    pub(super) async fn handle_view_command(&mut self, arg: &str) {
        let Some(peer_id) = self.resolve_share_target(arg, false) else {
            if !arg.is_empty() {
                self.push_notice(NoticeLevel::Error, format!("Unknown contact '{arg}'."));
            } else {
                self.push_notice(
                    NoticeLevel::Info,
                    "No incoming screen share offer or active peer share.",
                );
            }
            self.set_active_scroll_from_bottom(0);
            return;
        };

        let has_offer = self
            .contacts
            .get(&peer_id)
            .is_some_and(|c| c.incoming_share_offer.is_some());
        if has_offer {
            self.accept_share_offer(peer_id).await;
            return;
        }

        self.reopen_viewer(peer_id).await;
    }

    pub(super) fn handle_decline_command(&mut self, arg: &str) {
        let Some(peer_id) = self.resolve_share_target(arg, true) else {
            if !arg.is_empty() {
                self.push_notice(NoticeLevel::Error, format!("Unknown contact '{arg}'."));
            } else {
                self.set_toast("No incoming screen-share offer to decline");
            }
            return;
        };
        if self
            .contacts
            .get(&peer_id)
            .is_none_or(|c| c.incoming_share_offer.is_none())
        {
            self.set_toast("No incoming screen-share offer from that contact");
            return;
        }
        self.decline_share_offer(peer_id);
    }

    pub(super) async fn accept_share_offer(&mut self, peer_id: EndpointId) {
        let Some((alias, conn_state, offer)) = self.contacts.get_mut(&peer_id).and_then(|c| {
            let offer = c.incoming_share_offer.take()?;
            Some((c.alias.clone(), c.conn_state, offer))
        }) else {
            self.set_toast("Share offer is no longer active");
            return;
        };

        if conn_state == ConnState::Offline {
            self.push_notice_for_peer(
                peer_id,
                NoticeLevel::Warning,
                format!("Cannot accept {alias}'s share while offline."),
            );
            return;
        }

        // Cancel any outgoing ring or stop any active video session with a different peer.
        if self.outgoing_share_offer.is_some() {
            self.cancel_outgoing_offer(true, "cancelled").await;
        }
        if let Some(prev_peer) = self.active_video_peer.take() {
            self.worker.stop().await;
            self.tx_stream_info = None;
            self.worker_stats = None;
            if prev_peer != peer_id {
                let _ = self.p2p.send_stop_share(prev_peer);
                if let Some(prev) = self.contacts.get_mut(&prev_peer) {
                    prev.peer_share = None;
                }
            }
        }

        for (id, contact) in &mut self.contacts {
            if *id != peer_id
                && let Some(share) = contact.peer_share.as_mut()
            {
                share.viewer_open = false;
            }
        }

        self.p2p.reset_stats(peer_id);
        self.reset_worker_progress();
        if offer.codec.rx_hw && self.runtime_failed_hw_decoders.contains(&offer.codec.codec) {
            if let Some(c) = self.contacts.get_mut(&peer_id) {
                c.peer_share = Some(ActivePeerShare {
                    codec: offer.codec,
                    fps: offer.fps,
                    viewer_open: true,
                });
            }
            // Send `AcceptShare` before `RxCodecFailed` so both current and older `gander/3`
            // senders transition into sharing and immediately step down to the fallback codec.
            let _ = self.p2p.send_accept_share(peer_id);
            let _ = self.p2p.send_rx_codec_failed(peer_id, offer.codec);
            self.push_notice_for_peer(
                peer_id,
                NoticeLevel::Warning,
                format!(
                    "Accepted {alias}'s screen share; local HW decoder {} previously failed — requesting fallback codec...",
                    offer.codec
                ),
            );
            self.set_toast(format!("Requesting fallback from {alias}..."));
            self.set_active_scroll_from_bottom(0);
            return;
        }
        match self
            .worker
            .start(
                ShareMode::Viewing,
                offer.codec,
                Some(offer.fps),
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
                        codec: offer.codec,
                        fps: offer.fps,
                        viewer_open: true,
                    });
                }
                let _ = self.p2p.send_accept_share(peer_id);
                self.push_notice_for_peer(
                    peer_id,
                    NoticeLevel::Info,
                    format!(
                        "Accepted {alias}'s screen share ({} @ {} fps).",
                        offer.codec, offer.fps
                    ),
                );
                self.set_toast(format!("Viewing {alias}"));
            }
            Err(e) => {
                let _ = self.p2p.send_decline_share(peer_id);
                self.push_notice_for_peer(
                    peer_id,
                    NoticeLevel::Error,
                    format!("Failed starting viewer worker: {e}"),
                );
            }
        }
        self.set_active_scroll_from_bottom(0);
    }

    pub(super) fn decline_share_offer(&mut self, peer_id: EndpointId) {
        if let Some(c) = self.contacts.get_mut(&peer_id) {
            c.incoming_share_offer = None;
        }
        self.close_call_modal_if_for(peer_id);
        let _ = self.p2p.send_decline_share(peer_id);
        let alias = self.contact_alias(peer_id);
        self.push_notice_for_peer(
            peer_id,
            NoticeLevel::Info,
            format!("Declined {alias}'s screen share."),
        );
        self.set_toast(format!("Declined {alias}'s share"));
    }

    pub(super) async fn reopen_viewer(&mut self, peer_id: EndpointId) {
        if self.worker.mode() == ShareMode::Viewing && self.active_video_peer == Some(peer_id) {
            self.set_toast("Viewer is already open");
            return;
        }
        let Some((alias, conn_state, share)) = self
            .contacts
            .get(&peer_id)
            .map(|c| (c.alias.clone(), c.conn_state, c.peer_share))
        else {
            return;
        };
        if conn_state == ConnState::Offline {
            self.push_notice(NoticeLevel::Warning, "Cannot open viewer while offline.");
            return;
        }
        let Some(share) = share else {
            self.push_notice(
                NoticeLevel::Info,
                format!("{alias} is not currently sharing their screen."),
            );
            return;
        };

        if let Some(prev_peer) = self.active_video_peer.take()
            && prev_peer != peer_id
        {
            self.worker.stop().await;
            self.tx_stream_info = None;
            self.worker_stats = None;
            let _ = self.p2p.send_stop_share(prev_peer);
            if let Some(prev) = self.contacts.get_mut(&prev_peer) {
                prev.peer_share = None;
            }
        }

        for (id, contact) in &mut self.contacts {
            if *id != peer_id
                && let Some(share) = contact.peer_share.as_mut()
            {
                share.viewer_open = false;
            }
        }

        self.reset_worker_progress();
        match self
            .worker
            .start(
                ShareMode::Viewing,
                share.codec,
                Some(share.fps),
                &self.config.video,
                TransportPath::from(conn_state),
                QualityPreset::Auto,
                None,
            )
            .await
        {
            Ok(()) => {
                self.active_video_peer = Some(peer_id);
                if let Some(c) = self.contacts.get_mut(&peer_id)
                    && let Some(ps) = c.peer_share.as_mut()
                {
                    ps.viewer_open = true;
                }
                let _ = self.p2p.send_request_keyframe(peer_id);
                self.push_notice_for_peer(
                    peer_id,
                    NoticeLevel::Info,
                    format!(
                        "Reopened {alias}'s screen viewer ({} @ {} fps).",
                        share.codec, share.fps
                    ),
                );
                self.set_toast("Viewer reopened");
            }
            Err(e) => {
                let reason = format!("{e}");
                if !self.handle_rx_hw_startup_failure(peer_id, share.codec, &reason) {
                    self.push_notice_for_peer(
                        peer_id,
                        NoticeLevel::Error,
                        format!("Failed reopening viewer worker: {e}"),
                    );
                }
            }
        }
        self.set_active_scroll_from_bottom(0);
    }

    pub(super) async fn handle_quality_command(&mut self, arg: &str) {
        if arg.is_empty() {
            self.open_quality_picker();
            return;
        }

        let preset = match QualityPreset::from_str(arg) {
            Ok(p) => p,
            Err(_) => {
                self.push_notice(
                    NoticeLevel::Error,
                    format!("Invalid quality '{arg}'. Usage: /quality <low|auto|high>"),
                );
                self.set_active_scroll_from_bottom(0);
                return;
            }
        };

        let viewing_peer = if self.worker.mode() == ShareMode::Viewing {
            self.active_video_peer
        } else {
            self.active_contact.filter(|id| {
                self.contacts
                    .get(id)
                    .is_some_and(|c| c.peer_share.is_some())
            })
        };

        if let Some(peer_id) = viewing_peer {
            let online = self
                .contacts
                .get(&peer_id)
                .is_some_and(|c| c.conn_state != ConnState::Offline);
            if !online {
                self.push_notice(
                    NoticeLevel::Warning,
                    "Cannot adjust peer quality while offline.",
                );
            } else {
                let _ = self.p2p.send_share_tuning(peer_id, Some(preset), None);
                self.push_notice(
                    NoticeLevel::Info,
                    format!("Requested peer share quality: {preset}."),
                );
                self.set_toast(format!("Requested quality: {preset}"));
            }
            self.set_active_scroll_from_bottom(0);
            return;
        }

        self.apply_local_quality(preset, false);
        self.set_active_scroll_from_bottom(0);
    }

    pub(super) fn apply_local_quality(&mut self, preset: QualityPreset, from_peer: bool) {
        self.session_quality = preset;
        let mult = preset.multiplier();
        if self.worker.mode() == ShareMode::Sharing {
            self.worker.set_quality(preset);
            let msg = if from_peer {
                format!("Peer requested share quality: {preset} ({mult:.1}x auto bitrate).")
            } else {
                format!("Share quality set to {preset} ({mult:.1}x auto bitrate).")
            };
            if let Some(pid) = self.active_video_peer {
                self.push_notice_for_peer(pid, NoticeLevel::Info, msg);
            } else {
                self.push_notice(NoticeLevel::Info, msg);
            }
            self.set_toast(format!("Quality: {preset}"));
        } else if !from_peer {
            self.push_notice(
                NoticeLevel::Info,
                format!(
                    "Share quality set to {preset} ({mult:.1}x auto bitrate; applies to next share)."
                ),
            );
        }
    }

    pub(super) async fn handle_fps_command(&mut self, arg: &str) {
        if arg.is_empty() {
            self.open_fps_picker();
            return;
        }

        let parsed: Option<u32> = if arg.eq_ignore_ascii_case("auto") {
            None
        } else {
            match arg.parse::<u32>() {
                Ok(n) if (MIN_USER_FPS..=MAX_USER_FPS).contains(&n) => Some(n),
                _ => {
                    self.push_notice(
                        NoticeLevel::Error,
                        format!(
                            "Invalid framerate '{arg}'. Use 'auto' or an integer between {MIN_USER_FPS} and {MAX_USER_FPS} (e.g. /fps 30 or /fps 60)."
                        ),
                    );
                    self.set_active_scroll_from_bottom(0);
                    return;
                }
            }
        };

        let viewing_peer = if self.worker.mode() == ShareMode::Viewing {
            self.active_video_peer
        } else {
            self.active_contact.filter(|id| {
                self.contacts
                    .get(id)
                    .is_some_and(|c| c.peer_share.is_some())
            })
        };

        if let Some(peer_id) = viewing_peer {
            let online = self
                .contacts
                .get(&peer_id)
                .is_some_and(|c| c.conn_state != ConnState::Offline);
            if !online {
                self.push_notice(
                    NoticeLevel::Warning,
                    "Cannot adjust peer framerate while offline.",
                );
            } else {
                let wire_fps = parsed.unwrap_or(0);
                let _ = self.p2p.send_share_tuning(peer_id, None, Some(wire_fps));
                let label = parsed
                    .map(|n| format!("{n} fps"))
                    .unwrap_or_else(|| "auto".to_string());
                self.push_notice(
                    NoticeLevel::Info,
                    format!("Requested peer share framerate: {label}."),
                );
                self.set_toast(format!("Requested fps: {label}"));
            }
            self.set_active_scroll_from_bottom(0);
            return;
        }

        self.apply_local_fps(parsed, false).await;
        self.set_active_scroll_from_bottom(0);
    }

    pub(super) async fn apply_local_fps(&mut self, requested: Option<u32>, from_peer: bool) {
        let prev_override = self.session_fps;
        self.session_fps = requested;

        if self.worker.mode() != ShareMode::Sharing {
            if !from_peer {
                let label = requested
                    .map(|n| format!("{n} fps"))
                    .unwrap_or_else(|| format!("auto ({} fps)", self.config.video.fps));
                self.push_notice(
                    NoticeLevel::Info,
                    format!("Share framerate set to {label} (applies to next share)."),
                );
            }
            return;
        }

        let Some(video_peer) = self.active_video_peer else {
            return;
        };
        let active_choice = self.worker.active_choice();
        let Some((tx_codec, conn_state)) = self
            .contacts
            .get(&video_peer)
            .and_then(|c| active_choice.or(c.codecs.tx).map(|tx| (tx, c.conn_state)))
        else {
            return;
        };
        let prev_effective = prev_override.unwrap_or(if tx_codec.tx_hw {
            self.config.video.fps
        } else {
            self.config.video.sw_fps
        });
        let next_effective = self.effective_tx_fps(tx_codec);

        if prev_effective == next_effective {
            let msg = if from_peer {
                format!("Peer requested {next_effective} fps (already active).")
            } else {
                format!("Share framerate is already {next_effective} fps.")
            };
            self.push_notice_for_peer(video_peer, NoticeLevel::Info, msg);
            return;
        }

        self.tx_stream_info = None;
        self.worker_stats = None;
        self.pending_fps_switch = None;
        self.reset_worker_progress();
        let path = TransportPath::from(conn_state);
        let hevc_profile = self.negotiated_tx_hevc_profile(video_peer);
        match self
            .worker
            .start(
                ShareMode::Sharing,
                tx_codec,
                Some(next_effective),
                &self.config.video,
                path,
                self.session_quality,
                hevc_profile,
            )
            .await
        {
            Ok(()) => {
                self.pending_fps_switch = Some(PendingFpsSwitch {
                    worker_gen: self.worker.active_gen(),
                    peer_id: video_peer,
                    choice: tx_codec,
                    prev_session_fps: prev_override,
                    prev_effective_fps: prev_effective,
                    target_fps: next_effective,
                });
                let _ = self
                    .p2p
                    .send_start_share(video_peer, tx_codec, next_effective, 0, 0);
                let sw_note = if !tx_codec.tx_hw && next_effective > self.config.video.sw_fps {
                    " (software encoding may use higher CPU)"
                } else {
                    ""
                };
                let msg = if from_peer {
                    format!(
                        "Peer requested {next_effective} fps — switched screen share to {next_effective} fps{sw_note}."
                    )
                } else {
                    format!("Switched screen share to {next_effective} fps{sw_note}.")
                };
                self.push_notice_for_peer(video_peer, NoticeLevel::Info, msg);
                self.set_toast(format!("FPS: {next_effective}"));
            }
            Err(e) => {
                self.rollback_failed_fps_switch(
                    PendingFpsSwitch {
                        worker_gen: 0,
                        peer_id: video_peer,
                        choice: tx_codec,
                        prev_session_fps: prev_override,
                        prev_effective_fps: prev_effective,
                        target_fps: next_effective,
                    },
                    &e.to_string(),
                )
                .await;
            }
        }
    }

    /// Revert a failed live `/fps` restart back to the previous working FPS without blacklisting
    /// the HW encoder. Returns `true` if the rollback restart succeeded.
    pub(super) async fn rollback_failed_fps_switch(
        &mut self,
        pending: PendingFpsSwitch,
        reason: &str,
    ) -> bool {
        self.pending_fps_switch = None;
        self.session_fps = pending.prev_session_fps;
        let conn_state = self
            .contacts
            .get(&pending.peer_id)
            .map_or(ConnState::Offline, |c| c.conn_state);
        let path = TransportPath::from(conn_state);
        let hevc_profile = self.negotiated_tx_hevc_profile(pending.peer_id);
        self.tx_stream_info = None;
        self.worker_stats = None;
        self.reset_worker_progress();
        match self
            .worker
            .start(
                ShareMode::Sharing,
                pending.choice,
                Some(pending.prev_effective_fps),
                &self.config.video,
                path,
                self.session_quality,
                hevc_profile,
            )
            .await
        {
            Ok(()) => {
                self.active_video_peer = Some(pending.peer_id);
                let _ = self.p2p.send_start_share(
                    pending.peer_id,
                    pending.choice,
                    pending.prev_effective_fps,
                    0,
                    0,
                );
                tracing::warn!(
                    "FPS switch to {} fps failed (reverted to {} fps): {reason}",
                    pending.target_fps,
                    pending.prev_effective_fps
                );
                self.push_notice_for_peer(
                    pending.peer_id,
                    NoticeLevel::Warning,
                    format!(
                        "Couldn't switch to {} fps; reverted to {} fps.",
                        pending.target_fps, pending.prev_effective_fps
                    ),
                );
                self.set_toast(format!("Reverted to {} fps", pending.prev_effective_fps));
                true
            }
            Err(e) => {
                tracing::error!(
                    "FPS switch to {} fps failed ({reason}) and rollback to {} fps failed: {e}",
                    pending.target_fps,
                    pending.prev_effective_fps
                );
                self.active_video_peer = None;
                let _ = self.p2p.send_stop_share(pending.peer_id);
                self.push_notice_for_peer(
                    pending.peer_id,
                    NoticeLevel::Error,
                    format!(
                        "Couldn't switch to {} fps or revert to {} fps; stopped sharing.",
                        pending.target_fps, pending.prev_effective_fps
                    ),
                );
                self.set_toast("Screen share stopped");
                false
            }
        }
    }

    pub(super) async fn pick_screen(&mut self) {
        if let Some(monitors) = self.query_x11_monitors().await {
            if monitors.len() >= 2 {
                let restart = self.worker.mode() == ShareMode::Sharing;
                self.open_x11_monitor_picker(monitors, None, restart);
            } else {
                let target = monitors
                    .first()
                    .map(|m| X11CaptureTarget::Rect {
                        x: m.x,
                        y: m.y,
                        width: m.width,
                        height: m.height,
                    })
                    .unwrap_or(X11CaptureTarget::Full);
                self.worker.set_x11_capture(Some(target));
                self.push_notice(
                    NoticeLevel::Info,
                    "Only one X11 monitor detected (or xrandr unavailable); sharing full desktop.",
                );
                self.set_active_scroll_from_bottom(0);
            }
            return;
        }

        let token_path = self.paths.wayland_token_path();
        if let Err(e) = std::fs::remove_file(&token_path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            self.push_notice(
                NoticeLevel::Error,
                format!("Failed removing {}: {e}", token_path.display()),
            );
            return;
        }

        if self.worker.mode() == ShareMode::Sharing
            && let Some(video_peer) = self.active_video_peer
            && let Some((tx_codec, conn_state)) = self
                .contacts
                .get(&video_peer)
                .and_then(|c| c.codecs.tx.map(|tx| (tx, c.conn_state)))
        {
            let fps = self.effective_tx_fps(tx_codec);
            let hevc_profile = self.negotiated_tx_hevc_profile(video_peer);
            self.tx_stream_info = None;
            self.worker_stats = None;
            self.reset_worker_progress();
            match self
                .worker
                .start(
                    ShareMode::Sharing,
                    tx_codec,
                    Some(fps),
                    &self.config.video,
                    TransportPath::from(conn_state),
                    self.session_quality,
                    hevc_profile,
                )
                .await
            {
                Ok(()) => {
                    self.set_toast("Re-prompted screen picker");
                }
                Err(e) => {
                    self.active_video_peer = None;
                    let _ = self.p2p.send_stop_share(video_peer);
                    self.push_notice_for_peer(
                        video_peer,
                        NoticeLevel::Error,
                        format!("Failed restarting screen picker: {e}"),
                    );
                    self.set_toast("Screen share stopped");
                }
            }
        } else {
            self.push_notice(
                NoticeLevel::Info,
                "Cleared saved screen selection — next /share (Ctrl+S) will prompt the picker.",
            );
            self.set_toast("Screen selection cleared");
        }
        self.set_active_scroll_from_bottom(0);
    }

    pub(super) async fn stop_active_video(&mut self, notify_peer: bool) {
        let cancelled_offer = if self.outgoing_share_offer.is_some() {
            self.cancel_outgoing_offer(notify_peer, "cancelled").await;
            true
        } else {
            false
        };

        let prev_mode = self.worker.mode();
        let target_peer = self.active_video_peer.take().or_else(|| {
            self.active_contact.filter(|id| {
                self.contacts
                    .get(id)
                    .is_some_and(|c| c.peer_share.is_some())
            })
        });

        let had_peer_share = target_peer
            .and_then(|id| self.contacts.get_mut(&id))
            .is_some_and(|c| c.peer_share.take().is_some());

        self.tx_stream_info = None;
        self.worker_stats = None;
        self.reset_worker_progress();
        if prev_mode == ShareMode::Idle && !had_peer_share {
            if !cancelled_offer {
                self.set_toast("No active screen share");
            }
            return;
        }
        if prev_mode != ShareMode::Idle {
            self.pending_fps_switch = None;
            self.worker.stop().await;
        }
        if notify_peer
            && let Some(peer_id) = target_peer
        {
            let _ = self.p2p.send_stop_share(peer_id);
        }
        let label = match prev_mode {
            ShareMode::Sharing => "Stopped screen sharing.",
            ShareMode::Viewing => "Stopped viewing and ended peer screen share.",
            ShareMode::Idle => "Ended peer screen share.",
        };
        if let Some(pid) = target_peer {
            self.push_notice_for_peer(pid, NoticeLevel::Info, label);
        } else {
            self.push_notice(NoticeLevel::Info, label);
        }
    }

}
