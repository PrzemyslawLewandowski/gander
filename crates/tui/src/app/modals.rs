use super::*;

impl App {
    pub(super) fn maybe_prompt_incoming_call(&mut self, peer_id: EndpointId) {
        if self.active_contact != Some(peer_id) || !self.input.is_empty() || self.modal.is_open() {
            return;
        }
        let Some(c) = self.contacts.get(&peer_id) else {
            return;
        };
        let Some(offer) = c.incoming_share_offer else {
            return;
        };
        let alias = c.alias.clone();
        self.modal = ActiveModal::Confirm(ConfirmModalState::new(
            format!("{alias} wants to share their screen"),
            Some(format!("{} @ {} fps", offer.codec, offer.fps)),
            vec![
                ConfirmOption {
                    label: "Accept & View".into(),
                    action: ConfirmAction::AcceptShareOffer(peer_id),
                },
                ConfirmOption {
                    label: "Decline".into(),
                    action: ConfirmAction::DeclineShareOffer(peer_id),
                },
            ],
        ));
    }

    pub(super) fn build_picker_entries(&self) -> Vec<PickerEntry> {
        let mut entries: Vec<PickerEntry> = self
            .contacts
            .values()
            .map(|c| PickerEntry::Contact {
                peer_id: c.peer_id,
                alias: c.alias.clone(),
                advertised_name: c.advertised_name.clone(),
                conn_state: c.conn_state,
                has_incoming_offer: c.incoming_share_offer.is_some(),
                is_sharing_to_us: c.peer_share.is_some(),
                is_active: self.active_contact == Some(c.peer_id),
                is_previous: self.previous_contact == Some(c.peer_id),
                unread_count: c.unread_count,
                outbox_count: c.store.outbox_len(),
                preview: c.store.latest_preview().map(str::to_string),
                last_activity_ts: c.last_activity_ts,
            })
            .collect();

        for req in &self.pending_requests {
            entries.push(PickerEntry::PendingRequest {
                peer_id: req.peer_id,
                advertised_name: req.advertised_name.clone(),
                received_at: req.received_at,
            });
        }
        entries
    }

    pub(super) fn build_contact_only_entries(&self) -> Vec<PickerEntry> {
        self.contacts
            .values()
            .map(|c| PickerEntry::Contact {
                peer_id: c.peer_id,
                alias: c.alias.clone(),
                advertised_name: c.advertised_name.clone(),
                conn_state: c.conn_state,
                has_incoming_offer: c.incoming_share_offer.is_some(),
                is_sharing_to_us: c.peer_share.is_some(),
                is_active: self.active_contact == Some(c.peer_id),
                is_previous: self.previous_contact == Some(c.peer_id),
                unread_count: c.unread_count,
                outbox_count: c.store.outbox_len(),
                preview: c.store.latest_preview().map(str::to_string),
                last_activity_ts: c.last_activity_ts,
            })
            .collect()
    }

    pub(super) fn build_request_entries(&self) -> Vec<PickerEntry> {
        self.pending_requests
            .iter()
            .map(|req| PickerEntry::PendingRequest {
                peer_id: req.peer_id,
                advertised_name: req.advertised_name.clone(),
                received_at: req.received_at,
            })
            .collect()
    }

    pub(super) fn open_contact_picker(&mut self, initial_query: &str) {
        let entries = self.build_picker_entries();
        if entries.is_empty() {
            self.set_toast("No contacts yet — use /add <id> [alias]");
            return;
        }
        self.modal = ActiveModal::ContactPicker(ContactPickerState::new(
            PickerPurpose::SwitchChat,
            entries,
            initial_query,
        ));
    }

    pub(super) fn open_request_action_modal(&mut self, peer_id: EndpointId, advertised_name: Option<String>) {
        let short_id = AppConfig::short_id_prefix(peer_id);
        let who = advertised_name
            .as_deref()
            .map(|n| format!("'{n}' ({short_id}…)"))
            .unwrap_or_else(|| format!("{short_id}…"));
        self.modal = ActiveModal::Confirm(ConfirmModalState::new(
            format!("Contact request from {who}"),
            Some(format!("EndpointId: {peer_id}")),
            vec![
                ConfirmOption {
                    label: "Accept contact".into(),
                    action: ConfirmAction::AcceptRequest {
                        peer_id,
                        preferred_alias: advertised_name,
                    },
                },
                ConfirmOption {
                    label: "Reject (this session)".into(),
                    action: ConfirmAction::RejectRequest(peer_id),
                },
                ConfirmOption {
                    label: "Block permanently".into(),
                    action: ConfirmAction::BlockPeer(peer_id),
                },
                ConfirmOption {
                    label: "Cancel".into(),
                    action: ConfirmAction::Cancel,
                },
            ],
        ));
    }

    pub(super) fn open_remove_confirm_modal(&mut self, peer_id: EndpointId) {
        let Some(view) = self.contacts.get(&peer_id) else {
            return;
        };
        let alias = view.alias.clone();
        let short_id = AppConfig::short_id_prefix(peer_id);
        let msg_count = view.store.messages().len();
        self.modal = ActiveModal::Confirm(ConfirmModalState::new(
            format!("Remove contact '{alias}'?"),
            Some(format!(
                "EndpointId: {short_id}… · {msg_count} messages in history"
            )),
            vec![
                ConfirmOption {
                    label: "Remove & keep history".into(),
                    action: ConfirmAction::RemoveContact {
                        peer_id,
                        delete_history: false,
                    },
                },
                ConfirmOption {
                    label: "Remove & delete history".into(),
                    action: ConfirmAction::RemoveContact {
                        peer_id,
                        delete_history: true,
                    },
                },
                ConfirmOption {
                    label: "Cancel".into(),
                    action: ConfirmAction::Cancel,
                },
            ],
        ));
    }

    pub(super) async fn handle_modal_key(&mut self, key: KeyEvent) {
        match &mut self.modal {
            ActiveModal::None => {}
            ActiveModal::ContactPicker(picker) => match key.code {
                KeyCode::Esc => {
                    self.modal = ActiveModal::None;
                }
                KeyCode::Up => picker.move_up(),
                KeyCode::Down => picker.move_down(),
                KeyCode::Enter => {
                    let purpose = picker.purpose.clone();
                    let chosen = picker.selected_entry().cloned();
                    self.modal = ActiveModal::None;
                    if let Some(entry) = chosen {
                        match (purpose, entry) {
                            (
                                PickerPurpose::SwitchChat,
                                PickerEntry::Contact { peer_id, .. },
                            ) => {
                                self.switch_to_contact(peer_id);
                            }
                            (
                                PickerPurpose::SwitchChat,
                                PickerEntry::PendingRequest {
                                    peer_id,
                                    advertised_name,
                                    ..
                                },
                            ) => {
                                self.open_request_action_modal(peer_id, advertised_name);
                            }
                            (
                                PickerPurpose::AcceptRequest { preferred_alias },
                                PickerEntry::PendingRequest {
                                    peer_id,
                                    advertised_name,
                                    ..
                                },
                            ) => {
                                let alias = preferred_alias
                                    .as_deref()
                                    .or(advertised_name.as_deref());
                                self.pair_peer(peer_id, alias);
                            }
                            (
                                PickerPurpose::RejectRequest,
                                PickerEntry::PendingRequest { peer_id, .. },
                            ) => {
                                self.reject_pending_request(peer_id);
                            }
                            (
                                PickerPurpose::RemoveContact,
                                PickerEntry::Contact { peer_id, .. },
                            ) => {
                                self.open_remove_confirm_modal(peer_id);
                            }
                            (
                                PickerPurpose::UnblockPeer,
                                PickerEntry::BlockedPeer { peer_id },
                            ) => {
                                self.unblock_peer_now(peer_id);
                            }
                            _ => {}
                        }
                    }
                }
                _ => {
                    picker.handle_input_key(key);
                }
            },
            ActiveModal::Confirm(confirm) => match confirm.handle_key(key) {
                ControlOutcome::Consumed => {}
                ControlOutcome::Cancelled => {
                    self.modal = ActiveModal::None;
                }
                ControlOutcome::Submitted(act) => {
                    self.modal = ActiveModal::None;
                    self.execute_confirm_action(act).await;
                }
            },
            ActiveModal::OptionPicker(opt) => match opt {
                DomainOptionPicker::Quality(state) => match state.handle_key(key) {
                    ControlOutcome::Consumed => {}
                    ControlOutcome::Cancelled => {
                        self.modal = ActiveModal::None;
                    }
                    ControlOutcome::Submitted(idx) => {
                        let preset = state.items.get(idx).map(|it| it.value);
                        self.modal = ActiveModal::None;
                        if let Some(p) = preset {
                            self.handle_quality_command(p.as_str()).await;
                        }
                    }
                },
                DomainOptionPicker::Fps(state) => match state.handle_key(key) {
                    ControlOutcome::Consumed => {}
                    ControlOutcome::Cancelled => {
                        self.modal = ActiveModal::None;
                    }
                    ControlOutcome::Submitted(idx) => {
                        let fps_opt = state.items.get(idx).map(|it| it.value);
                        self.modal = ActiveModal::None;
                        if let Some(fps) = fps_opt {
                            let arg = fps
                                .map(|v| v.to_string())
                                .unwrap_or_else(|| "auto".to_string());
                            self.handle_fps_command(&arg).await;
                        }
                    }
                },
                DomainOptionPicker::Theme { original, state } => match state.handle_key(key) {
                    ControlOutcome::Consumed => {
                        if let Some(item) = state.selected_item() {
                            self.theme = Theme::from_config(item.value);
                        }
                    }
                    ControlOutcome::Cancelled => {
                        let orig = *original;
                        self.modal = ActiveModal::None;
                        self.theme = Theme::from_config(orig);
                    }
                    ControlOutcome::Submitted(idx) => {
                        let chosen = state.items.get(idx).map(|it| it.value);
                        self.modal = ActiveModal::None;
                        if let Some(name) = chosen {
                            self.apply_theme_choice(name);
                        }
                    }
                },
                DomainOptionPicker::X11Monitor {
                    state,
                    peer_id,
                    restart_active_share,
                } => match state.handle_key(key) {
                    ControlOutcome::Consumed => {}
                    ControlOutcome::Cancelled => {
                        self.modal = ActiveModal::None;
                    }
                    ControlOutcome::Submitted(idx) => {
                        let chosen = state.items.get(idx).map(|it| (it.value.clone(), it.label.clone()));
                        let peer_id = *peer_id;
                        let restart_active_share = *restart_active_share;
                        self.modal = ActiveModal::None;
                        if let Some((target, label)) = chosen {
                            self.apply_x11_monitor_choice(target, &label, peer_id, restart_active_share)
                                .await;
                        }
                    }
                },
            },
            ActiveModal::Settings(settings) => match settings.handle_key(key) {
                ToggleEvent::Consumed => {}
                ToggleEvent::Closed => {
                    self.modal = ActiveModal::None;
                }
                ToggleEvent::Changed(id) => {
                    self.apply_settings_change(id);
                }
            },
            ActiveModal::Form(form) => match form.state.handle_key(key) {
                ControlOutcome::Consumed => {}
                ControlOutcome::Cancelled => {
                    self.modal = ActiveModal::None;
                }
                ControlOutcome::Submitted(values) => {
                    self.submit_domain_form(values).await;
                }
            },
        }
        // Surface any queued `gander://` URI invite confirmations whenever a modal closes.
        if self.modal.is_none() && !self.pending_uri_invites.is_empty() {
            self.maybe_show_next_invite_confirmation();
        }
    }

    pub(super) async fn execute_confirm_action(&mut self, action: ConfirmAction) {
        match action {
            ConfirmAction::AcceptShareOffer(peer_id) => {
                self.accept_share_offer(peer_id).await;
            }
            ConfirmAction::DeclineShareOffer(peer_id) => {
                self.decline_share_offer(peer_id);
            }
            ConfirmAction::AcceptRequest {
                peer_id,
                preferred_alias,
            } => {
                self.pair_peer(peer_id, preferred_alias.as_deref());
            }
            ConfirmAction::RejectRequest(peer_id) => {
                self.reject_pending_request(peer_id);
            }
            ConfirmAction::BlockPeer(peer_id) => {
                self.block_peer_now(peer_id).await;
            }
            ConfirmAction::RemoveContact {
                peer_id,
                delete_history,
            } => {
                self.remove_contact_confirmed(peer_id, delete_history).await;
            }
            ConfirmAction::JoinInvite { uri } => {
                self.join_invite_uri(&uri);
            }
            ConfirmAction::Cancel => {}
        }
        self.maybe_show_next_invite_confirmation();
    }

    pub fn queue_invite_confirmation(&mut self, uri: String) {
        let parsed = match decode_invite_uri(&uri) {
            Ok(p) => p,
            Err(e) => {
                self.push_notice(NoticeLevel::Error, format!("Ignoring invalid invite URI: {e}"));
                return;
            }
        };
        if parsed.peer_id == self.p2p.local_id() {
            self.push_notice(NoticeLevel::Warning, "Ignored invite URI pointing to yourself.");
            return;
        }
        if !self.terminal_focused {
            let who = parsed
                .name
                .clone()
                .unwrap_or_else(|| AppConfig::short_id_prefix(parsed.peer_id));
            send_notification_async(
                "gander · invite received",
                &format!("Confirm invite from {who} in gander"),
            );
        }
        if !self.pending_uri_invites.iter().any(|u| u == &uri) {
            if self.pending_uri_invites.len() >= MAX_PENDING_URI_INVITES {
                self.pending_uri_invites.pop_front();
            }
            self.pending_uri_invites.push_back(uri);
        }
        self.maybe_show_next_invite_confirmation();
    }

    pub fn maybe_show_next_invite_confirmation(&mut self) {
        if self.modal.is_open() {
            return;
        }
        while let Some(uri) = self.pending_uri_invites.pop_front() {
            let Ok(parsed) = decode_invite_uri(&uri) else {
                continue;
            };
            if parsed.peer_id == self.p2p.local_id() {
                continue;
            }
            let short_id = AppConfig::short_id_prefix(parsed.peer_id);
            let who = parsed
                .name
                .as_deref()
                .map(|n| format!("'{n}' ({short_id}…)"))
                .unwrap_or_else(|| format!("{short_id}…"));
            self.modal = ActiveModal::Confirm(ConfirmModalState::new(
                format!("Join invite from {who}?"),
                Some(format!("EndpointId: {}", parsed.peer_id)),
                vec![
                    ConfirmOption {
                        label: "Accept & Connect".into(),
                        action: ConfirmAction::JoinInvite { uri },
                    },
                    ConfirmOption {
                        label: "Cancel".into(),
                        action: ConfirmAction::Cancel,
                    },
                ],
            ));
            return;
        }
    }

    pub(super) fn close_call_modal_if_for(&mut self, peer_id: EndpointId) {
        let matches = matches!(
            &self.modal,
            ActiveModal::Confirm(c)
                if c.dialog
                    .options
                    .iter()
                    .any(|o| o.action == ConfirmAction::AcceptShareOffer(peer_id))
        );
        if matches {
            self.modal = ActiveModal::None;
        }
    }

    pub(super) fn open_quality_picker(&mut self) {
        let (width, height, fps) = if let Some(info) = &self.tx_stream_info {
            (info.width, info.height, info.fps)
        } else {
            (1920, 1080, self.config.video.fps)
        };
        let codec = self
            .active_codecs()
            .tx
            .unwrap_or_else(|| CodecChoice::hw(Codec::Hevc));
        let path = match self.active_conn_state() {
            ConnState::Relay => TransportPath::Relay,
            _ => TransportPath::DirectP2p,
        };
        let presets = [QualityPreset::Low, QualityPreset::Auto, QualityPreset::High];
        let items = presets
            .iter()
            .map(|&preset| {
                let plan = compute_bitrate(BitrateInput {
                    width,
                    height,
                    fps,
                    codec,
                    path,
                    quality: preset,
                });
                let kbps = plan.target_kbps;
                let meta = if kbps >= 1000 {
                    format!("{:.1} Mb/s", kbps as f64 / 1000.0)
                } else {
                    format!("{kbps} kbps")
                };
                let desc = match preset {
                    QualityPreset::Low => "Battery & relay friendly",
                    QualityPreset::Auto => "Adaptive to resolution, FPS & path",
                    QualityPreset::High => "Crisp text & UI detail",
                };
                OptionItem {
                    value: preset,
                    label: preset.as_str().to_string(),
                    meta: Some(meta),
                    description: desc.to_string(),
                }
            })
            .collect();
        let current = presets.iter().position(|&p| p == self.session_quality);
        self.modal = ActiveModal::OptionPicker(DomainOptionPicker::Quality(OptionPickerState::new(
            "Share Quality",
            ModalIntent::Media,
            items,
            current,
        )));
    }

    pub(super) fn open_x11_monitor_picker(
        &mut self,
        monitors: Vec<X11Monitor>,
        peer_id: Option<EndpointId>,
        restart_active_share: bool,
    ) {
        let selected_idx = default_x11_monitor_index(&monitors);
        let mut items: Vec<OptionItem<X11CaptureTarget>> = monitors
            .into_iter()
            .map(|m| {
                let meta = if m.primary {
                    Some("primary".to_string())
                } else {
                    None
                };
                OptionItem {
                    value: X11CaptureTarget::Rect {
                        x: m.x,
                        y: m.y,
                        width: m.width,
                        height: m.height,
                    },
                    label: m.name,
                    meta,
                    description: format!("{}x{} @ ({},{})", m.width, m.height, m.x, m.y),
                }
            })
            .collect();
        items.push(OptionItem {
            value: X11CaptureTarget::Full,
            label: "All monitors".to_string(),
            meta: None,
            description: "Full X11 root desktop".to_string(),
        });
        self.modal = ActiveModal::OptionPicker(DomainOptionPicker::X11Monitor {
            state: OptionPickerState::new(
                "Select X11 Monitor",
                ModalIntent::Media,
                items,
                Some(selected_idx),
            ),
            peer_id,
            restart_active_share,
        });
    }

    pub(super) fn open_fps_picker(&mut self) {
        let choices: [Option<u32>; 5] = [None, Some(15), Some(30), Some(60), Some(120)];
        let items = choices
            .iter()
            .map(|&fps| {
                let (label, desc) = match fps {
                    None => (
                        "auto".to_string(),
                        format!(
                            "Default ({} fps HW / {} fps SW)",
                            self.config.video.fps, self.config.video.sw_fps
                        ),
                    ),
                    Some(15) => ("15".to_string(), "Low bandwidth / static slides".to_string()),
                    Some(30) => ("30".to_string(), "Balanced desktop sharing".to_string()),
                    Some(60) => ("60".to_string(), "Smooth motion & video".to_string()),
                    Some(120) => ("120".to_string(), "High-refresh capture".to_string()),
                    Some(n) => (n.to_string(), String::new()),
                };
                OptionItem {
                    value: fps,
                    label,
                    meta: fps.map(|n| format!("{n} fps")),
                    description: desc,
                }
            })
            .collect();
        let current = choices.iter().position(|&c| c == self.session_fps);
        self.modal = ActiveModal::OptionPicker(DomainOptionPicker::Fps(OptionPickerState::new(
            "Share Framerate",
            ModalIntent::Media,
            items,
            current,
        )));
    }

    pub(super) fn open_settings_modal(&mut self) {
        let fps_options = ["15 fps", "24 fps", "30 fps", "60 fps", "120 fps"];
        let fps_idx = match self.config.video.fps {
            15 => 0,
            24 => 1,
            30 => 2,
            60 => 3,
            120 => 4,
            _ => 2,
        };
        let sw_thread_options = ["auto", "2", "4", "6", "8"];
        let sw_thread_idx = match self.config.video.sw_decode_threads {
            2 => 1,
            4 => 2,
            6 => 3,
            8 => 4,
            _ => 0,
        };
        let theme_options: Vec<String> = ThemeName::ALL.iter().map(|t| t.to_string()).collect();
        let theme_idx = ThemeName::ALL
            .iter()
            .position(|&t| t == self.config.tui.theme)
            .unwrap_or(0);

        let rows = vec![
            ToggleRow {
                id: "video_fps",
                section: Some("Video"),
                label: "Default FPS".into(),
                description: "Target capture rate".into(),
                kind: ToggleRowKind::Cycle {
                    options: fps_options.iter().map(|s| (*s).to_string()).collect(),
                    index: fps_idx,
                },
            },
            ToggleRow {
                id: "allow_sw_fallback",
                section: None,
                label: "SW fallback".into(),
                description: "Allow software x264/OpenH264".into(),
                kind: ToggleRowKind::Bool {
                    value: self.config.video.allow_sw_fallback,
                },
            },
            ToggleRow {
                id: "sw_decode_threads",
                section: None,
                label: "SW decode threads".into(),
                description: "CPU threads for avdec_h264".into(),
                kind: ToggleRowKind::Cycle {
                    options: sw_thread_options.iter().map(|s| (*s).to_string()).collect(),
                    index: sw_thread_idx,
                },
            },
            ToggleRow {
                id: "tui_theme",
                section: Some("Interface"),
                label: "Theme".into(),
                description: "TUI color palette".into(),
                kind: ToggleRowKind::Cycle {
                    options: theme_options,
                    index: theme_idx,
                },
            },
            ToggleRow {
                id: "show_live_bitrate",
                section: None,
                label: "Live bitrate".into(),
                description: "Show 1s kbps in status bar".into(),
                kind: ToggleRowKind::Bool {
                    value: self.config.tui.show_live_bitrate,
                },
            },
        ];

        self.modal = ActiveModal::Settings(ToggleListState::new(
            "Settings",
            Some("saved automatically".into()),
            rows,
        ));
    }

    pub(super) fn apply_settings_change(&mut self, id: &'static str) {
        let ActiveModal::Settings(settings) = &self.modal else {
            return;
        };
        match id {
            "video_fps" => {
                if let Some(val) = settings.row_cycle_value(id)
                    && let Some(num_str) = val.split_whitespace().next()
                    && let Ok(fps) = num_str.parse::<u32>()
                {
                    self.config.video.fps = fps;
                }
            }
            "allow_sw_fallback" => {
                if let Some(v) = settings.row_bool(id) {
                    self.config.video.allow_sw_fallback = v;
                }
            }
            "sw_decode_threads" => {
                if let Some(val) = settings.row_cycle_value(id) {
                    self.config.video.sw_decode_threads = if val == "auto" {
                        0
                    } else {
                        val.parse::<u32>().unwrap_or(0)
                    };
                }
            }
            "tui_theme" => {
                if let Some(val) = settings.row_cycle_value(id)
                    && let Ok(name) = ThemeName::from_str(val)
                {
                    self.config.tui.theme = name;
                    self.theme = Theme::from_config(name);
                }
            }
            "show_live_bitrate" => {
                if let Some(v) = settings.row_bool(id) {
                    self.config.tui.show_live_bitrate = v;
                }
            }
            _ => {}
        }

        if let Err(e) = self.config.save(&self.paths) {
            self.push_notice(NoticeLevel::Error, format!("Failed saving settings: {e}"));
        } else {
            self.set_toast("Settings saved");
        }
    }

    pub(super) fn open_add_form(&mut self) {
        self.modal = ActiveModal::Form(DomainFormModal {
            purpose: FormPurpose::AddContact,
            state: FormModalState::new(
                "Add Contact",
                None,
                vec![
                    FormField {
                        id: "endpoint_id",
                        label: "Endpoint ID".into(),
                        required: true,
                        input: TextInputState::with_placeholder("paste iroh EndpointId"),
                    },
                    FormField {
                        id: "alias",
                        label: "Alias".into(),
                        required: false,
                        input: TextInputState::with_placeholder("optional nickname"),
                    },
                ],
                "Save",
            ),
        });
    }

    pub(super) fn open_rename_form(&mut self) {
        let Some(peer_id) = self.active_contact else {
            self.push_notice(
                NoticeLevel::Error,
                "No active contact. Usage: /rename <old_alias> <new_alias>",
            );
            return;
        };
        let current = self.contact_alias(peer_id);
        self.modal = ActiveModal::Form(DomainFormModal {
            purpose: FormPurpose::RenameContact { peer_id },
            state: FormModalState::new(
                "Rename Contact",
                Some(current.clone()),
                vec![FormField {
                    id: "alias",
                    label: "New Alias".into(),
                    required: true,
                    input: TextInputState::with_value(current),
                }],
                "Rename",
            ),
        });
    }

    pub(super) fn open_invite_form(&mut self) {
        self.modal = ActiveModal::Form(DomainFormModal {
            purpose: FormPurpose::Invite,
            state: FormModalState::new(
                "Create Invite",
                Some("single-use URI".into()),
                vec![
                    FormField {
                        id: "alias",
                        label: "Alias".into(),
                        required: false,
                        input: TextInputState::with_placeholder("optional label"),
                    },
                    FormField {
                        id: "email",
                        label: "Email".into(),
                        required: false,
                        input: TextInputState::with_placeholder("optional mailto:"),
                    },
                ],
                "Generate",
            ),
        });
    }

    pub(super) async fn submit_domain_form(&mut self, values: Vec<(&'static str, String)>) {
        let purpose = match &self.modal {
            ActiveModal::Form(f) => f.purpose.clone(),
            _ => return,
        };

        let find_val = |key: &str| -> String {
            values
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.trim().to_string())
                .unwrap_or_default()
        };

        match purpose {
            FormPurpose::AddContact => {
                let id_str = find_val("endpoint_id");
                let alias = find_val("alias");
                let peer_id = match EndpointId::from_str(&id_str) {
                    Ok(id) => id,
                    Err(e) => {
                        if let ActiveModal::Form(f) = &mut self.modal {
                            f.state.set_error(format!("Invalid EndpointId: {e}"));
                        }
                        return;
                    }
                };
                let alias_opt = if alias.is_empty() {
                    None
                } else if AppConfig::normalize_alias(&alias).is_none() {
                    if let ActiveModal::Form(f) = &mut self.modal {
                        f.state
                            .set_error("Alias must contain at least one letter or digit");
                    }
                    return;
                } else {
                    Some(alias)
                };
                self.modal = ActiveModal::None;
                self.pair_peer(peer_id, alias_opt.as_deref());
                self.set_active_scroll_from_bottom(0);
            }
            FormPurpose::RenameContact { peer_id } => {
                let new_alias = find_val("alias");
                let old_name = self.contact_alias(peer_id);
                match self.config.rename_contact(&self.paths, peer_id, &new_alias) {
                    Ok(normalized) => {
                        self.modal = ActiveModal::None;
                        if let Some(view) = self.contacts.get_mut(&peer_id) {
                            view.alias = normalized.clone();
                        }
                        self.push_notice_for_peer(
                            peer_id,
                            NoticeLevel::Info,
                            format!("Renamed '{old_name}' to '{normalized}'."),
                        );
                        self.set_toast(format!("Renamed to {normalized}"));
                        self.set_active_scroll_from_bottom(0);
                    }
                    Err(e) => {
                        if let ActiveModal::Form(f) = &mut self.modal {
                            f.state.set_error(e.to_string());
                        }
                    }
                }
            }
            FormPurpose::Invite => {
                let alias = find_val("alias");
                let email = find_val("email");
                if !email.is_empty()
                    && (!email.contains('@') || email.chars().any(char::is_whitespace))
                {
                    if let ActiveModal::Form(f) = &mut self.modal {
                        f.state
                            .set_error("Email must contain '@' and no spaces (or leave empty)");
                    }
                    return;
                }
                let alias_opt = if alias.is_empty() {
                    None
                } else {
                    Some(alias.as_str())
                };
                let email_opt = if email.is_empty() {
                    None
                } else {
                    Some(email.as_str())
                };
                self.modal = ActiveModal::None;
                self.create_invite_now(alias_opt, email_opt).await;
            }
        }
    }

}
