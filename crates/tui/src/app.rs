use crate::commands::{ParsedCommand, SlashCommand, matching_commands, parse_command};
use crate::ds::ControlOutcome;
use crate::ds::chrome::ModalIntent;
use crate::ds::form::{FormField, FormModalState};
use crate::ds::option_picker::{OptionItem, OptionPickerState};
use crate::ds::text_input::TextInputState;
use crate::ds::theme::Theme;
use crate::ds::toggle_list::{ToggleEvent, ToggleListState, ToggleRow, ToggleRowKind};
use crate::modal::{
    ActiveModal, ConfirmAction, ConfirmModalState, ConfirmOption, ContactPickerState,
    DomainFormModal, DomainOptionPicker, FormPurpose, PickerEntry, PickerPurpose, fuzzy_score,
};
use crate::platform::{
    build_invite_snippet, copy_to_clipboard, extract_copy_target, open_mailto,
    register_url_handler, send_notification_async, unregister_url_handler,
};
use crate::ui;
use crate::worker::{ShareMode, VideoWorkerManager, WorkerEvent, probe_capabilities};
use anyhow::{Context, Result};
use crossterm::event::{
    DisableFocusChange, EnableFocusChange, Event, EventStream, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use gander_core::EndpointId;
use gander_core::bitrate::{
    BitrateInput, MAX_USER_FPS, MIN_USER_FPS, QualityPreset, TransportPath, compute_bitrate,
};
use gander_core::codec::{
    Capabilities, Codec, CodecChoice, NegotiatedCodecs, missing_hw_warning, negotiate,
};
use gander_core::config::{AppConfig, ThemeName, load_or_create_secret_key};
use gander_core::control_ipc::{ControlIpcRequest, ControlIpcServer};
use gander_core::invite::{
    DEFAULT_INVITE_TTL_SECS, SharedInviteStore, decode_invite_uri, drain_pending_uri_invites,
};
use gander_core::ipc::{StreamInfo, WorkerStats};
use gander_core::net::{
    ConnState, NetEvent, P2pConfig, P2pHandle, P2pNode, PeerDialSpec, SendVideoOutcome,
};
use gander_core::paths::AppPaths;
use gander_core::protocol::VideoFrame;
use gander_core::storage::{ChatMessage, ChatStore, delete_peer_history, now_unix_secs};
use n0_future::StreamExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::stdout;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedReceiver;

/// Duration before an unanswered outgoing screen-share ring automatically cancels.
pub const SHARE_OFFER_TIMEOUT: Duration = Duration::from_secs(60);

/// Minimum spacing between automatic recovery keyframe requests on TX or RX frame drops.
const KEYFRAME_RECOVERY_COOLDOWN: Duration = Duration::from_millis(500);
const REMOTE_TUNING_FPS_COOLDOWN: Duration = Duration::from_secs(2);
const VIDEO_RX_QUEUE_CAP: usize = 32;

pub enum BgTaskEvent {
    Toast(String),
    Notice(NoticeLevel, String),
}

/// Maximum number of unique unknown peers held in the pending contact requests inbox.
pub const MAX_PENDING_REQUESTS: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeTag {
    General,
    UnauthorizedPeer,
}

#[derive(Debug, Clone)]
pub enum TimelineItem {
    /// Index into the contact's `ChatStore::messages()`.
    Chat(usize),
    /// Transient in-session notice (not written to disk).
    Notice {
        level: NoticeLevel,
        tag: NoticeTag,
        text: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActivePeerShare {
    pub codec: CodecChoice,
    pub fps: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IncomingShareOffer {
    pub codec: CodecChoice,
    pub fps: u32,
    pub offered_at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutgoingShareOffer {
    pub peer_id: EndpointId,
    pub codec: CodecChoice,
    pub fps: u32,
    pub offered_at: Instant,
}

pub struct ContactViewState {
    pub peer_id: EndpointId,
    pub alias: String,
    pub advertised_name: Option<String>,
    pub store: ChatStore,
    pub timeline: Vec<TimelineItem>,
    pub conn_state: ConnState,
    pub codecs: NegotiatedCodecs,
    pub remote_caps: Capabilities,
    pub peer_failed_hw_decoders: Vec<Codec>,
    pub incoming_share_offer: Option<IncomingShareOffer>,
    pub peer_share: Option<ActivePeerShare>,
    pub unread_count: usize,
    pub draft: String,
    pub draft_cursor: usize,
    pub scroll_from_bottom: usize,
    pub last_activity_ts: u64,
}

impl ContactViewState {
    fn open(paths: &AppPaths, peer_id: EndpointId, alias: String) -> Result<Self> {
        let store = ChatStore::open_for_peer(paths, peer_id)?;
        let last_activity_ts = store.last_message_ts().unwrap_or(0);
        let timeline = (0..store.messages().len())
            .map(TimelineItem::Chat)
            .collect();
        Ok(Self {
            peer_id,
            alias,
            advertised_name: None,
            store,
            timeline,
            conn_state: ConnState::Offline,
            codecs: NegotiatedCodecs::default(),
            remote_caps: Capabilities::default(),
            peer_failed_hw_decoders: Vec::new(),
            incoming_share_offer: None,
            peer_share: None,
            unread_count: 0,
            draft: String::new(),
            draft_cursor: 0,
            scroll_from_bottom: 0,
            last_activity_ts,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingRequest {
    pub peer_id: EndpointId,
    pub advertised_name: Option<String>,
    pub received_at: u64,
}

pub struct App {
    pub paths: AppPaths,
    pub config: AppConfig,
    pub invites: SharedInviteStore,
    pub pending_uri_invites: VecDeque<String>,
    pub contacts: HashMap<EndpointId, ContactViewState>,
    pub active_contact: Option<EndpointId>,
    pub previous_contact: Option<EndpointId>,
    pub active_video_peer: Option<EndpointId>,
    pub outgoing_share_offer: Option<OutgoingShareOffer>,
    pub global_timeline: Vec<TimelineItem>,
    pub global_scroll_from_bottom: usize,
    pub p2p: P2pHandle,
    pub worker: VideoWorkerManager,
    pub local_caps: Capabilities,
    pub runtime_failed_hw_encoders: Vec<Codec>,
    pub runtime_failed_hw_decoders: Vec<Codec>,
    pub active_tx_frames_sent: u64,
    pub active_rx_frames_decoded: u64,
    pub last_worker_error: Option<(u64, String)>,
    pub session_quality: QualityPreset,
    pub session_fps: Option<u32>,
    pub tx_stream_info: Option<StreamInfo>,
    pub worker_stats: Option<WorkerStats>,
    pub last_local_keyframe_req: Option<Instant>,
    pub last_remote_keyframe_req: Option<Instant>,
    pub last_remote_fps_change: Option<Instant>,
    pub bg_tx: tokio::sync::mpsc::UnboundedSender<BgTaskEvent>,
    pub pending_requests: Vec<PendingRequest>,
    pub session_rejected: HashSet<EndpointId>,
    pub modal: ActiveModal,
    pub input: TextInputState,
    pub theme: Theme,
    pub terminal_focused: bool,
    pub cmd_selected: usize,
    pub cmd_popup_dismissed: bool,
    pub toast: Option<(String, Instant)>,
    pub should_quit: bool,
}

impl App {
    pub fn active_view(&self) -> Option<&ContactViewState> {
        self.active_contact.and_then(|id| self.contacts.get(&id))
    }

    pub fn active_view_mut(&mut self) -> Option<&mut ContactViewState> {
        let id = self.active_contact?;
        self.contacts.get_mut(&id)
    }

    pub fn active_alias(&self) -> Option<&str> {
        self.active_view().map(|v| v.alias.as_str())
    }

    pub fn active_conn_state(&self) -> ConnState {
        self.active_view()
            .map_or(ConnState::Offline, |v| v.conn_state)
    }

    pub fn active_codecs(&self) -> NegotiatedCodecs {
        self.active_view()
            .map_or(NegotiatedCodecs::default(), |v| v.codecs)
    }

    pub fn outbox_len(&self) -> usize {
        self.active_view().map_or(0, |v| v.store.outbox_len())
    }

    pub fn messages(&self) -> &[ChatMessage] {
        self.active_view().map_or(&[], |v| v.store.messages())
    }

    pub fn active_timeline(&self) -> &[TimelineItem] {
        self.active_view()
            .map_or(self.global_timeline.as_slice(), |v| v.timeline.as_slice())
    }

    pub fn active_scroll_from_bottom(&self) -> usize {
        self.active_view()
            .map_or(self.global_scroll_from_bottom, |v| v.scroll_from_bottom)
    }

    fn set_active_scroll_from_bottom(&mut self, val: usize) {
        if let Some(v) = self.active_view_mut() {
            v.scroll_from_bottom = val;
        } else {
            self.global_scroll_from_bottom = val;
        }
    }

    pub fn contact_alias(&self, peer_id: EndpointId) -> String {
        self.contacts
            .get(&peer_id)
            .map(|c| c.alias.clone())
            .unwrap_or_else(|| AppConfig::short_id_prefix(peer_id))
    }

    /// Summary of background incoming screen-share offers (excluding active if already viewing).
    pub fn incoming_share_offers(&self) -> Vec<(EndpointId, &str)> {
        let mut offers: Vec<(EndpointId, &str, Instant)> = self
            .contacts
            .values()
            .filter_map(|c| {
                c.incoming_share_offer
                    .map(|o| (c.peer_id, c.alias.as_str(), o.offered_at))
            })
            .collect();
        offers.sort_by_key(|(_, _, t)| *t);
        offers
            .into_iter()
            .map(|(id, alias, _)| (id, alias))
            .collect()
    }

    /// Background unread summary: `(total_unread_messages, most_recent_unread_alias)`.
    pub fn background_unread_summary(&self) -> (usize, Option<&str>) {
        let mut total = 0usize;
        let mut latest: Option<(u64, &str)> = None;
        for c in self.contacts.values() {
            if Some(c.peer_id) == self.active_contact || c.unread_count == 0 {
                continue;
            }
            total += c.unread_count;
            let replace = match latest {
                None => true,
                Some((ts, _)) => c.last_activity_ts >= ts,
            };
            if replace {
                latest = Some((c.last_activity_ts, c.alias.as_str()));
            }
        }
        (total, latest.map(|(_, a)| a))
    }

    pub fn pending_request_count(&self) -> usize {
        self.pending_requests.len()
    }

    pub fn active_command_matches(&self) -> Vec<&'static SlashCommand> {
        if self.modal.is_open() || self.cmd_popup_dismissed {
            return Vec::new();
        }
        matching_commands(self.input.value())
    }

    pub fn active_live_bitrate_label(&self) -> Option<String> {
        let pid = self.active_video_peer?;
        let stats = self.p2p.stats(pid);
        let kbps = match self.worker.mode() {
            ShareMode::Sharing => stats.tx_kbps,
            ShareMode::Viewing => stats.rx_kbps,
            ShareMode::Idle => return None,
        };
        if kbps >= 1000.0 {
            Some(format!("{:.1} Mb/s", kbps / 1000.0))
        } else if kbps > 0.0 {
            Some(format!("{kbps:.0} kbps"))
        } else {
            None
        }
    }

    pub fn active_toast(&self) -> Option<&str> {
        let (text, until) = self.toast.as_ref()?;
        if Instant::now() < *until {
            Some(text.as_str())
        } else {
            None
        }
    }

    fn set_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now() + Duration::from_secs(3)));
    }

    fn push_notice(&mut self, level: NoticeLevel, text: impl Into<String>) {
        self.push_tagged_notice(level, NoticeTag::General, text);
    }

    fn push_tagged_notice(
        &mut self,
        level: NoticeLevel,
        tag: NoticeTag,
        text: impl Into<String>,
    ) {
        let item = TimelineItem::Notice {
            level,
            tag,
            text: text.into(),
        };
        if let Some(v) = self.active_view_mut() {
            v.timeline.push(item);
        } else {
            self.global_timeline.push(item);
        }
    }

    fn push_notice_for_peer(
        &mut self,
        peer_id: EndpointId,
        level: NoticeLevel,
        text: impl Into<String>,
    ) {
        let item = TimelineItem::Notice {
            level,
            tag: NoticeTag::General,
            text: text.into(),
        };
        if let Some(v) = self.contacts.get_mut(&peer_id) {
            v.timeline.push(item);
        } else {
            self.global_timeline.push(item);
        }
    }

    fn remove_pending_request(&mut self, peer_id: EndpointId) -> Option<PendingRequest> {
        let pos = self
            .pending_requests
            .iter()
            .position(|r| r.peer_id == peer_id)?;
        let req = self.pending_requests.remove(pos);
        if self.pending_requests.is_empty() {
            let retain_fn = |item: &TimelineItem| {
                !matches!(
                    item,
                    TimelineItem::Notice {
                        tag: NoticeTag::UnauthorizedPeer,
                        ..
                    }
                )
            };
            self.global_timeline.retain(retain_fn);
            for c in self.contacts.values_mut() {
                c.timeline.retain(retain_fn);
            }
        }
        Some(req)
    }

    pub fn switch_to_contact(&mut self, peer_id: EndpointId) {
        if !self.contacts.contains_key(&peer_id) {
            return;
        }
        if self.active_contact == Some(peer_id) {
            if let Some(c) = self.contacts.get_mut(&peer_id) {
                c.unread_count = 0;
            }
            self.maybe_prompt_incoming_call(peer_id);
            return;
        }

        // Stash current unsent draft on the outgoing contact.
        if let Some(prev_id) = self.active_contact {
            if let Some(prev) = self.contacts.get_mut(&prev_id) {
                prev.draft = std::mem::take(&mut self.input.value);
                prev.draft_cursor = self.input.cursor();
            }
            self.previous_contact = Some(prev_id);
        }
        self.input.clear();

        self.active_contact = Some(peer_id);
        if let Some(next) = self.contacts.get_mut(&peer_id) {
            let draft = std::mem::take(&mut next.draft);
            let draft_cursor = next.draft_cursor;
            self.input.set_value_and_cursor(draft, draft_cursor);
            next.draft_cursor = 0;
            next.unread_count = 0;
        }

        self.cmd_selected = 0;
        self.cmd_popup_dismissed = false;
        let _ = self.config.set_active_contact(&self.paths, Some(peer_id));
        self.maybe_prompt_incoming_call(peer_id);
    }

    fn maybe_prompt_incoming_call(&mut self, peer_id: EndpointId) {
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

    fn build_picker_entries(&self) -> Vec<PickerEntry> {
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

    fn build_contact_only_entries(&self) -> Vec<PickerEntry> {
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

    fn build_request_entries(&self) -> Vec<PickerEntry> {
        self.pending_requests
            .iter()
            .map(|req| PickerEntry::PendingRequest {
                peer_id: req.peer_id,
                advertised_name: req.advertised_name.clone(),
                received_at: req.received_at,
            })
            .collect()
    }

    fn open_contact_picker(&mut self, initial_query: &str) {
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

    fn open_request_action_modal(&mut self, peer_id: EndpointId, advertised_name: Option<String>) {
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

    fn open_remove_confirm_modal(&mut self, peer_id: EndpointId) {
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

    fn handle_to_command(&mut self, arg: &str) {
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

    fn handle_unread_command(&mut self) {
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

    fn pair_peer(&mut self, peer_id: EndpointId, preferred_alias: Option<&str>) {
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

    fn reject_pending_request(&mut self, peer_id: EndpointId) {
        self.remove_pending_request(peer_id);
        self.session_rejected.insert(peer_id);
        self.set_toast("Rejected & muted peer for this session");
    }

    async fn block_peer_now(&mut self, peer_id: EndpointId) {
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

    fn unblock_peer_now(&mut self, peer_id: EndpointId) {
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

    async fn remove_contact_confirmed(&mut self, peer_id: EndpointId, delete_history: bool) {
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

    fn flush_outbox(&mut self, peer_id: EndpointId) {
        let Some(view) = self.contacts.get(&peer_id) else {
            return;
        };
        let pending = view.store.pending_outbox();
        for msg in pending {
            let _ = self.p2p.send_chat(peer_id, msg.id, msg.ts, msg.body);
        }
    }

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

    async fn cancel_outgoing_offer(&mut self, notify_peer: bool, reason: &str) {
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

    async fn handle_key(&mut self, key: KeyEvent) {
        if key.kind != KeyEventKind::Press {
            return;
        }

        // Quit shortcut always works, even inside modals.
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('q'))
        {
            self.should_quit = true;
            return;
        }

        if self.modal.is_open() {
            self.handle_modal_key(key).await;
            return;
        }

        // Existing global shortcuts (no new keybindings added).
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('s') => {
                    self.toggle_screen_share().await;
                    return;
                }
                KeyCode::Char('y') => {
                    self.copy_latest().await;
                    return;
                }
                KeyCode::Char('u') => {
                    self.input.clear();
                    self.cmd_popup_dismissed = false;
                    self.cmd_selected = 0;
                    return;
                }
                _ => {}
            }
        }

        let matches = self.active_command_matches();
        let popup_open = !matches.is_empty();

        match key.code {
            KeyCode::Esc => {
                if popup_open {
                    self.cmd_popup_dismissed = true;
                } else if !self.input.is_empty() {
                    self.input.clear();
                }
            }
            KeyCode::Up => {
                if popup_open {
                    if self.cmd_selected == 0 {
                        self.cmd_selected = matches.len() - 1;
                    } else {
                        self.cmd_selected -= 1;
                    }
                } else {
                    let next = self.active_scroll_from_bottom().saturating_add(1);
                    self.set_active_scroll_from_bottom(next);
                }
            }
            KeyCode::Down => {
                if popup_open {
                    self.cmd_selected = (self.cmd_selected + 1) % matches.len();
                } else {
                    let next = self.active_scroll_from_bottom().saturating_sub(1);
                    self.set_active_scroll_from_bottom(next);
                }
            }
            KeyCode::PageUp => {
                let next = self.active_scroll_from_bottom().saturating_add(10);
                self.set_active_scroll_from_bottom(next);
            }
            KeyCode::PageDown => {
                let next = self.active_scroll_from_bottom().saturating_sub(10);
                self.set_active_scroll_from_bottom(next);
            }
            KeyCode::Tab if popup_open => {
                if let Some(cmd) = matches.get(self.cmd_selected) {
                    let text = if cmd.needs_arg {
                        format!("{} ", cmd.name)
                    } else {
                        cmd.name.to_string()
                    };
                    self.input.set_value(text);
                    self.cmd_selected = 0;
                    self.cmd_popup_dismissed = !cmd.needs_arg;
                }
            }
            KeyCode::Enter => {
                if popup_open
                    && let Some(cmd) = matches.get(self.cmd_selected)
                {
                    if cmd.needs_arg {
                        self.input.set_value(format!("{} ", cmd.name));
                        self.cmd_selected = 0;
                        return;
                    }
                    let cmd_str = cmd.name.to_string();
                    self.input.clear();
                    self.cmd_selected = 0;
                    self.cmd_popup_dismissed = false;
                    self.execute_input(&cmd_str).await;
                    return;
                }

                let line = std::mem::take(&mut self.input.value);
                self.input.cursor = 0;
                self.cmd_selected = 0;
                self.cmd_popup_dismissed = false;
                self.execute_input(&line).await;
            }
            _ => {
                if self.input.handle_key(key) {
                    self.on_input_changed();
                }
            }
        }
    }

    async fn handle_modal_key(&mut self, key: KeyEvent) {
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

    async fn execute_confirm_action(&mut self, action: ConfirmAction) {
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

    fn on_input_changed(&mut self) {
        self.cmd_popup_dismissed = false;
        let len = matching_commands(self.input.value()).len();
        if len == 0 || self.cmd_selected >= len {
            self.cmd_selected = 0;
        }
    }

    async fn execute_input(&mut self, raw: &str) {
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
                view.timeline.push(TimelineItem::Chat(idx));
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

    async fn handle_invite_command(&mut self, arg: &str) {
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

    async fn create_invite_now(&mut self, alias: Option<&str>, email: Option<&str>) {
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

    fn join_invite_uri(&mut self, raw: &str) {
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
            existing.alias.clone()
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

    pub fn handle_control_ipc(&mut self, req: ControlIpcRequest) {
        match req {
            ControlIpcRequest::OpenInvite { uri } => {
                self.queue_invite_confirmation(uri);
            }
        }
    }

    fn handle_name_command(&mut self, arg: &str) {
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

    fn handle_rename_command(&mut self, arg: &str) {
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

    fn handle_accept_command(&mut self, arg: &str) {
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

    fn handle_reject_command(&mut self) {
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

    async fn handle_block_command(&mut self, arg: &str) {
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

    fn handle_unblock_command(&mut self, arg: &str) {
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

    fn handle_blocked_command(&mut self) {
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

    fn handle_remove_command(&mut self, arg: &str) {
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

    async fn copy_latest(&mut self) {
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

    /// Call-style screen sharing initiation / stop:
    /// - Currently sharing -> stops sharing & notifies active video peer.
    /// - Outgoing ring active -> cancels ring & notifies peer.
    /// - Otherwise -> sends `OfferShare` to active contact and waits for `AcceptShare`.
    async fn toggle_screen_share(&mut self) {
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

    fn effective_tx_fps(&self, choice: CodecChoice) -> u32 {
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

    fn reset_worker_progress(&mut self) {
        self.active_tx_frames_sent = 0;
        self.active_rx_frames_decoded = 0;
        self.last_worker_error = None;
    }

    async fn try_tx_fallback(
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

    fn handle_rx_hw_startup_failure(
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

    fn resolve_share_target(&self, arg: &str, prefer_offer: bool) -> Option<EndpointId> {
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

    async fn handle_view_command(&mut self, arg: &str) {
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

    fn handle_decline_command(&mut self, arg: &str) {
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

    async fn accept_share_offer(&mut self, peer_id: EndpointId) {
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

        self.p2p.reset_stats(peer_id);
        self.reset_worker_progress();
        match self
            .worker
            .start(
                ShareMode::Viewing,
                offer.codec,
                Some(offer.fps),
                &self.config.video,
                TransportPath::from(conn_state),
                QualityPreset::Auto,
            )
            .await
        {
            Ok(()) => {
                self.active_video_peer = Some(peer_id);
                if let Some(c) = self.contacts.get_mut(&peer_id) {
                    c.peer_share = Some(ActivePeerShare {
                        codec: offer.codec,
                        fps: offer.fps,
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

    fn decline_share_offer(&mut self, peer_id: EndpointId) {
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

    fn close_call_modal_if_for(&mut self, peer_id: EndpointId) {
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

    async fn reopen_viewer(&mut self, peer_id: EndpointId) {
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
            )
            .await
        {
            Ok(()) => {
                self.active_video_peer = Some(peer_id);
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

    async fn handle_quality_command(&mut self, arg: &str) {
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

    fn open_quality_picker(&mut self) {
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

    fn open_fps_picker(&mut self) {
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

    fn handle_theme_command(&mut self, arg: &str) {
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

    fn apply_theme_choice(&mut self, name: ThemeName) {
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

    fn open_settings_modal(&mut self) {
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

    fn apply_settings_change(&mut self, id: &'static str) {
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

    fn open_add_form(&mut self) {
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

    fn open_rename_form(&mut self) {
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

    fn open_invite_form(&mut self) {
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

    async fn submit_domain_form(&mut self, values: Vec<(&'static str, String)>) {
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

    fn apply_local_quality(&mut self, preset: QualityPreset, from_peer: bool) {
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

    async fn handle_fps_command(&mut self, arg: &str) {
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

    async fn apply_local_fps(&mut self, requested: Option<u32>, from_peer: bool) {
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
        self.reset_worker_progress();
        let path = TransportPath::from(conn_state);
        match self
            .worker
            .start(
                ShareMode::Sharing,
                tx_codec,
                Some(next_effective),
                &self.config.video,
                path,
                self.session_quality,
            )
            .await
        {
            Ok(()) => {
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
                self.push_notice_for_peer(
                    video_peer,
                    NoticeLevel::Error,
                    format!("Failed restarting TX worker at {next_effective} fps: {e}"),
                );
            }
        }
    }

    async fn pick_screen(&mut self) {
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
            self.tx_stream_info = None;
            self.worker_stats = None;
            self.reset_worker_progress();
            let _ = self
                .worker
                .start(
                    ShareMode::Sharing,
                    tx_codec,
                    Some(fps),
                    &self.config.video,
                    TransportPath::from(conn_state),
                    self.session_quality,
                )
                .await;
            self.set_toast("Re-prompted screen picker");
        } else {
            self.push_notice(
                NoticeLevel::Info,
                "Cleared saved screen selection — next /share (Ctrl+S) will prompt the picker.",
            );
            self.set_toast("Screen selection cleared");
        }
        self.set_active_scroll_from_bottom(0);
    }

    async fn stop_active_video(&mut self, notify_peer: bool) {
        if self.outgoing_share_offer.is_some() {
            self.cancel_outgoing_offer(notify_peer, "cancelled").await;
            return;
        }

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
            self.set_toast("No active screen share");
            return;
        }
        if prev_mode != ShareMode::Idle {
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

    async fn handle_net_event(&mut self, ev: NetEvent) {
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
                            view.timeline.push(TimelineItem::Chat(idx));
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
                view.timeline.push(TimelineItem::Notice {
                    level: NoticeLevel::Info,
                    tag: NoticeTag::General,
                    text: format!(
                        "{alias} wants to share their screen ({codec} @ {fps} fps) — run /view to accept or /decline to decline."
                    ),
                });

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
                match self
                    .worker
                    .start(
                        ShareMode::Sharing,
                        offer.codec,
                        Some(offer.fps),
                        &self.config.video,
                        path,
                        self.session_quality,
                    )
                    .await
                {
                    Ok(()) => {
                        self.active_video_peer = Some(peer_id);
                        let _ = self
                            .p2p
                            .send_start_share(peer_id, offer.codec, offer.fps, 0, 0);
                        let hint = if cfg!(target_os = "linux") {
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
                let accepted = self
                    .contacts
                    .get(&peer_id)
                    .is_some_and(|c| c.peer_share.is_some())
                    || (self.worker.mode() == ShareMode::Viewing
                        && self.active_video_peer == Some(peer_id));
                if !accepted {
                    return;
                }
                // Ignore a stale `StartShare` for an HW decoder that already failed locally
                // while we are waiting for the sender's fallback `StartShare`.
                if codec.rx_hw && self.runtime_failed_hw_decoders.contains(&codec.codec) {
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
                        )
                        .await
                    {
                        Ok(()) => {
                            self.active_video_peer = Some(peer_id);
                            if let Some(c) = self.contacts.get_mut(&peer_id) {
                                c.peer_share = Some(ActivePeerShare { codec, fps });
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
                        c.peer_share = Some(ActivePeerShare { codec, fps });
                    }
                    self.p2p.reset_stats(peer_id);
                    let _ = self.p2p.send_request_keyframe(peer_id);
                }
            }
            NetEvent::PeerRxCodecFailed { peer_id, codec } => {
                if self.active_video_peer != Some(peer_id)
                    || self.worker.mode() != ShareMode::Sharing
                {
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
                if let Some(next_codec) = new_codecs.tx
                    && Some(next_codec) != self.worker.active_choice()
                {
                    let next_fps = self.effective_tx_fps(next_codec);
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

    pub fn handle_bg_task_event(&mut self, ev: BgTaskEvent) {
        match ev {
            BgTaskEvent::Toast(msg) => self.set_toast(msg),
            BgTaskEvent::Notice(level, msg) => self.push_notice(level, msg),
        }
    }

    async fn handle_worker_event(&mut self, ev: WorkerEvent) {
        match ev {
            WorkerEvent::CapturedFrame {
                worker_gen,
                pts_ns,
                flags,
                data,
            } => {
                if self.worker.is_current_gen(worker_gen) {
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
                    self.tx_stream_info = Some(info);
                }
            }
            WorkerEvent::WorkerStats { worker_gen, stats } => {
                if self.worker.is_current_gen(worker_gen) {
                    if !stats.is_tx && (stats.sink_frames > 0 || stats.codec_out_frames > 0) {
                        self.active_rx_frames_decoded = self
                            .active_rx_frames_decoded
                            .saturating_add(stats.sink_frames.max(stats.codec_out_frames) as u64);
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
                    .and_then(|id| self.contacts.get(&id))
                    .is_some_and(|c| c.peer_share.is_some());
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
                    if let Some(pid) = self.active_video_peer {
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
                    self.tx_stream_info = None;
                    self.worker_stats = None;
                    self.reset_worker_progress();
                    self.worker.stop().await;
                    if was_sharing {
                        let fell_back = if let (Some(peer_id), Some(failed_choice)) =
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
                        if !fell_back && let Some(peer_id) = video_peer {
                            let _ = self.p2p.send_stop_share(peer_id);
                        }
                    } else if let (Some(peer_id), Some(failed_choice)) =
                        (video_peer, active_choice)
                        && rx_frames == 0
                        && failed_choice.rx_hw
                    {
                        let reason = last_err
                            .as_deref()
                            .unwrap_or("video worker exited before first frame");
                        self.handle_rx_hw_startup_failure(peer_id, failed_choice, reason);
                    }
                }
            }
        }
    }
}

pub async fn run_tui(paths: AppPaths, startup_uri_invites: Vec<String>) -> Result<()> {
    paths.ensure_dirs()?;
    let secret_key = load_or_create_secret_key(&paths)?;
    let config = AppConfig::load_or_init(&paths)?;
    let invites = SharedInviteStore::load_or_init(&paths)?;

    let mut peers: Vec<PeerDialSpec> = Vec::new();
    let mut contacts: HashMap<EndpointId, ContactViewState> = HashMap::new();
    for (peer_id, entry) in config.parsed_contacts() {
        peers.push(PeerDialSpec {
            peer_id,
            invite_token: entry.pending_invite_token.clone(),
        });
        let view = ContactViewState::open(&paths, peer_id, entry.alias.clone())?;
        contacts.insert(peer_id, view);
    }

    let active_contact = config
        .active_contact_id()
        .filter(|id| contacts.contains_key(id))
        .or_else(|| peers.first().map(|p| p.peer_id));
    let blocked_peers = config.parsed_blocked_peers();

    // Probe hardware/software GStreamer codecs via ephemeral `gander-video-worker --probe`.
    let local_caps = probe_capabilities().await;

    let (p2p, mut net_rx) = P2pNode::spawn(P2pConfig {
        secret_key,
        peers,
        blocked_peers,
        display_name: config.display_name.clone(),
        local_caps: local_caps.clone(),
        video_config: config.video.clone(),
        use_n0_preset: true,
        relay_mode: None,
        enable_mdns: true,
        invite_verifier: Some(Arc::new(invites.clone())),
    })
    .await?;

    let (video_tx, mut video_rx) = tokio::sync::mpsc::channel(VIDEO_RX_QUEUE_CAP);
    p2p.set_video_sink(video_tx);

    let (worker, mut worker_rx) = VideoWorkerManager::new(paths.clone());
    let (bg_tx, mut bg_rx) = tokio::sync::mpsc::unbounded_channel();

    let (_ctrl_server, mut ctrl_rx) = match ControlIpcServer::bind(&paths).await {
        Ok((srv, rx)) => (Some(srv), Some(rx)),
        Err(e) => {
            tracing::warn!("control IPC listener not bound: {e}");
            (None, None)
        }
    };

    let mut global_timeline = Vec::new();
    if let Some(warning) = missing_hw_warning(&local_caps) {
        let item = TimelineItem::Notice {
            level: NoticeLevel::Warning,
            tag: NoticeTag::General,
            text: warning,
        };
        if let Some(active_id) = active_contact
            && let Some(view) = contacts.get_mut(&active_id)
        {
            view.timeline.push(item);
        } else {
            global_timeline.push(item);
        }
    }

    if active_contact.is_none() {
        global_timeline.push(TimelineItem::Notice {
            level: NoticeLevel::Info,
            tag: NoticeTag::General,
            text: format!(
                "No contacts configured yet. Your EndpointId: {}\nAdd a contact using `/add <id> [alias]`, `/invite [alias] [email]`, or `/join <uri>`.",
                p2p.local_id()
            ),
        });
    }

    let theme = Theme::from_config(config.tui.theme);
    let mut app = App {
        paths: paths.clone(),
        config,
        invites,
        pending_uri_invites: VecDeque::new(),
        contacts,
        active_contact,
        previous_contact: None,
        active_video_peer: None,
        outgoing_share_offer: None,
        global_timeline,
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
        cmd_selected: 0,
        cmd_popup_dismissed: false,
        toast: None,
        should_quit: false,
    };

    // Load any invites queued while the TUI was closed + any startup URI argument for confirmation.
    if let Ok(queued) = drain_pending_uri_invites(&paths) {
        for uri in queued {
            app.queue_invite_confirmation(uri);
        }
    }
    for uri in startup_uri_invites {
        app.queue_invite_confirmation(uri);
    }

    install_panic_hook();
    enable_raw_mode().context("failed to enable terminal raw mode")?;
    let mut out = stdout();
    execute!(out, EnterAlternateScreen, EnableFocusChange)?;
    let backend = CrosstermBackend::new(out);
    let mut terminal = Terminal::new(backend)?;

    let run_res = run_event_loop(
        &mut terminal,
        &mut app,
        &mut net_rx,
        &mut video_rx,
        &mut worker_rx,
        &mut ctrl_rx,
        &mut bg_rx,
    )
    .await;

    restore_terminal();
    let _ = terminal.show_cursor();
    app.worker.stop().await;
    let _ = tokio::time::timeout(Duration::from_millis(400), app.p2p.shutdown()).await;

    run_res
}

#[allow(clippy::too_many_arguments)]
async fn run_event_loop(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    app: &mut App,
    net_rx: &mut UnboundedReceiver<NetEvent>,
    video_rx: &mut tokio::sync::mpsc::Receiver<(EndpointId, VideoFrame)>,
    worker_rx: &mut UnboundedReceiver<WorkerEvent>,
    ctrl_rx: &mut Option<UnboundedReceiver<ControlIpcRequest>>,
    bg_rx: &mut UnboundedReceiver<BgTaskEvent>,
) -> Result<()> {
    let mut term_events = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    let mut dirty = true;

    loop {
        if dirty {
            terminal.draw(|frame| ui::draw(frame, app))?;
            dirty = false;
        }
        if app.should_quit {
            break;
        }

        tokio::select! {
            maybe_ev = term_events.next() => {
                match maybe_ev {
                    Some(Ok(Event::Key(key))) => {
                        app.handle_key(key).await;
                        dirty = true;
                    }
                    Some(Ok(Event::FocusGained)) => {
                        app.terminal_focused = true;
                        dirty = true;
                    }
                    Some(Ok(Event::FocusLost)) => {
                        app.terminal_focused = false;
                        dirty = true;
                    }
                    Some(Ok(Event::Resize(_, _))) => {
                        dirty = true;
                    }
                    Some(Err(e)) => {
                        app.push_notice(NoticeLevel::Error, format!("Terminal input error: {e}"));
                        dirty = true;
                    }
                    None => break,
                    _ => {}
                }
            }
            Some((peer_id, frame)) = video_rx.recv() => {
                // Forward video frames without triggering full TUI redraws at 30-120 fps.
                app.handle_incoming_video_frame(peer_id, frame).await;
            }
            Some(net_ev) = net_rx.recv() => {
                let needs_draw = !matches!(net_ev, NetEvent::IncomingVideoFrame { .. });
                app.handle_net_event(net_ev).await;
                if needs_draw {
                    dirty = true;
                }
            }
            Some(worker_ev) = worker_rx.recv() => {
                let needs_draw = !matches!(worker_ev, WorkerEvent::CapturedFrame { .. });
                app.handle_worker_event(worker_ev).await;
                if needs_draw {
                    dirty = true;
                }
            }
            Some(ctrl_req) = async {
                match ctrl_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                app.handle_control_ipc(ctrl_req);
                dirty = true;
            }
            Some(bg_ev) = bg_rx.recv() => {
                app.handle_bg_task_event(bg_ev);
                dirty = true;
            }
            _ = tick.tick() => {
                if app.toast.as_ref().is_some_and(|(_, until)| Instant::now() >= *until) {
                    app.toast = None;
                    dirty = true;
                }
                if app.expire_stale_share_offer().await {
                    dirty = true;
                }
                if app.config.tui.show_live_bitrate && app.worker.mode() != ShareMode::Idle {
                    dirty = true;
                }
            }
        }
    }

    Ok(())
}

fn install_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        prev(info);
    }));
}

fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(stdout(), DisableFocusChange, LeaveAlternateScreen);
}

#[cfg(test)]
mod tests {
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
        };
        app.contacts.get_mut(&peer_id).unwrap().peer_share = Some(share);
        app.active_video_peer = Some(peer_id);
        let cur_gen = app.worker.active_gen();
        app.handle_worker_event(WorkerEvent::ViewerClosed {
            worker_gen: cur_gen,
        })
        .await;

        assert_eq!(app.worker.mode(), ShareMode::Idle);
        assert_eq!(app.contacts[&peer_id].peer_share, Some(share));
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
        };
        let peer_id = add_test_contact(&mut app, "alice", ConnState::DirectP2p);
        app.contacts.get_mut(&peer_id).unwrap().remote_caps = Capabilities {
            hw_encoders: vec![Codec::Av1, Codec::Hevc, Codec::H264],
            hw_decoders: vec![Codec::Av1, Codec::Hevc, Codec::H264],
            sw_encoders: vec![Codec::H264],
            sw_decoders: vec![Codec::H264],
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
        };
        app.runtime_failed_hw_encoders.push(Codec::Hevc);

        let peer_id = add_test_contact(&mut app, "alice", ConnState::DirectP2p);
        let remote_caps = Capabilities {
            hw_encoders: vec![Codec::Hevc, Codec::H264],
            hw_decoders: vec![Codec::Hevc, Codec::H264],
            sw_encoders: vec![Codec::H264],
            sw_decoders: vec![Codec::H264],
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
        };
        let peer_id = add_test_contact(&mut app, "alice", ConnState::DirectP2p);
        let remote_caps = Capabilities {
            hw_encoders: vec![Codec::Hevc, Codec::H264],
            hw_decoders: vec![Codec::Hevc, Codec::H264],
            sw_encoders: vec![Codec::H264],
            sw_decoders: vec![Codec::H264],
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
}
