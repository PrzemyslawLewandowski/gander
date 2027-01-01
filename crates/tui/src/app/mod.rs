mod commands;
mod events;
mod media;
mod modals;
#[cfg(test)]
mod tests;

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
    ForegroundMailtoCmd, build_invite_snippet, copy_to_clipboard, extract_copy_target,
    open_mailto, register_url_handler, resolve_terminal_mailto_command, send_notification_async,
    unregister_url_handler,
};
use crate::ui;
#[cfg(not(test))]
use crate::worker::{is_x11_session, list_x11_monitors};
use crate::worker::{
    ShareMode, VideoWorkerManager, WorkerEvent, X11CaptureTarget, X11Monitor,
    default_x11_monitor_index, probe_capabilities,
};
use anyhow::{Context, Result};
use crossterm::cursor;
use crossterm::event::{
    DisableFocusChange, EnableFocusChange, Event, EventStream, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers,
};
use crossterm::execute;
use crossterm::style::{Attribute, ResetColor, SetAttribute};
use crossterm::terminal::{
    Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode,
    enable_raw_mode,
};
use gander_core::EndpointId;
use gander_core::bitrate::{
    BitrateInput, MAX_USER_FPS, MIN_USER_FPS, QualityPreset, TransportPath, compute_bitrate,
};
use gander_core::codec::{
    Capabilities, Codec, CodecChoice, HevcProfile, NegotiatedCodecs, missing_hw_warning, negotiate,
    negotiate_hevc_profile,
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
    /// Pause gander's TUI, run a `Terminal=true` mail handler (e.g. `aerc`) in the foreground
    /// with inherited stdio, then restore and repaint gander when it exits.
    RunForegroundMailto {
        cmd: ForegroundMailtoCmd,
        addr: String,
        copied: bool,
    },
}

/// Maximum number of unique unknown peers held in the pending contact requests inbox.
pub const MAX_PENDING_REQUESTS: usize = 20;
/// Maximum number of timeline items kept in memory per contact (and in the global timeline).
pub const MAX_TIMELINE_ITEMS: usize = 2_000;
/// Maximum number of queued `gander://` invite URIs awaiting confirmation.
pub const MAX_PENDING_URI_INVITES: usize = 32;
/// Maximum number of session-muted rejected peer IDs retained in memory.
pub const MAX_SESSION_REJECTED: usize = 1_024;

pub(crate) fn push_timeline_bounded(timeline: &mut Vec<TimelineItem>, item: TimelineItem) {
    timeline.push(item);
    if timeline.len() > MAX_TIMELINE_ITEMS {
        let excess = timeline.len() - MAX_TIMELINE_ITEMS;
        timeline.drain(..excess);
    }
}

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
pub struct PendingFpsSwitch {
    pub worker_gen: u64,
    pub peer_id: EndpointId,
    pub choice: CodecChoice,
    pub prev_session_fps: Option<u32>,
    pub prev_effective_fps: u32,
    pub target_fps: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActivePeerShare {
    pub codec: CodecChoice,
    pub fps: u32,
    /// `true` while the user actively wants to view this share (initial accept, `/view`, or
    /// awaiting an RX HW-decoder fallback); `false` after `ViewerClosed` so background
    /// `StartShare` updates cannot force-reopen the window or hijack another peer's viewer.
    pub viewer_open: bool,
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
        let msg_count = store.messages().len();
        let start = msg_count.saturating_sub(MAX_TIMELINE_ITEMS);
        let timeline = (start..msg_count).map(TimelineItem::Chat).collect();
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
    #[cfg(test)]
    pub(super) x11_monitors_override: Option<Vec<X11Monitor>>,
    pub pending_fps_switch: Option<PendingFpsSwitch>,
    pub fps_cap_notified_gen: Option<u64>,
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
    pub needs_terminal_restore: bool,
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

    pub(crate) fn set_active_scroll_from_bottom(&mut self, val: usize) {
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

    pub(super) fn set_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now() + Duration::from_secs(3)));
    }

    pub(super) fn push_notice(&mut self, level: NoticeLevel, text: impl Into<String>) {
        self.push_tagged_notice(level, NoticeTag::General, text);
    }

    pub(super) fn push_tagged_notice(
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
            push_timeline_bounded(&mut v.timeline, item);
        } else {
            push_timeline_bounded(&mut self.global_timeline, item);
        }
    }

    pub(super) fn push_notice_for_peer(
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
            push_timeline_bounded(&mut v.timeline, item);
        } else {
            push_timeline_bounded(&mut self.global_timeline, item);
        }
    }

    pub(super) fn remove_pending_request(&mut self, peer_id: EndpointId) -> Option<PendingRequest> {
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

    pub(super) fn flush_outbox(&mut self, peer_id: EndpointId) {
        let Some(view) = self.contacts.get(&peer_id) else {
            return;
        };
        let pending = view.store.pending_outbox();
        for msg in pending {
            let _ = self.p2p.send_chat(peer_id, msg.id, msg.ts, msg.body);
        }
    }

    pub(super) async fn handle_key(&mut self, key: KeyEvent) {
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

    pub(super) fn on_input_changed(&mut self) {
        self.cmd_popup_dismissed = false;
        let len = matching_commands(self.input.value()).len();
        if len == 0 || self.cmd_selected >= len {
            self.cmd_selected = 0;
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
            push_timeline_bounded(&mut view.timeline, item);
        } else {
            push_timeline_bounded(&mut global_timeline, item);
        }
    }

    if active_contact.is_none() {
        push_timeline_bounded(
            &mut global_timeline,
            TimelineItem::Notice {
                level: NoticeLevel::Info,
                tag: NoticeTag::General,
                text: format!(
                    "No contacts configured yet. Your EndpointId: {}\nAdd a contact using `/add <id> [alias]`, `/invite [alias] [email]`, or `/join <uri>`.",
                    p2p.local_id()
                ),
            },
        );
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
        #[cfg(test)]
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
    let mut term_events = Some(EventStream::new());
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    let mut dirty = true;
    let mut needs_clear = false;
    let mut sigcont = new_sigcont_listener();

    loop {
        if app.needs_terminal_restore {
            restore_and_clear_terminal(terminal);
            app.needs_terminal_restore = false;
            needs_clear = false;
            dirty = true;
        } else if needs_clear {
            let _ = terminal.clear();
            needs_clear = false;
            dirty = true;
        }
        if dirty {
            terminal.draw(|frame| ui::draw(frame, app))?;
            dirty = false;
        }
        if app.should_quit {
            break;
        }

        tokio::select! {
            maybe_ev = async {
                match term_events.as_mut() {
                    Some(stream) => stream.next().await,
                    None => std::future::pending().await,
                }
            } => {
                match maybe_ev {
                    Some(Ok(Event::Key(key))) => {
                        app.handle_key(key).await;
                        dirty = true;
                    }
                    Some(Ok(Event::FocusGained)) => {
                        if app.handle_focus_gained() {
                            needs_clear = true;
                        }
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
            maybe_cont = recv_sigcont(&mut sigcont) => {
                match maybe_cont {
                    Some(()) => {
                        app.needs_terminal_restore = true;
                        dirty = true;
                    }
                    None => {
                        sigcont = None;
                    }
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
            maybe_ctrl_req = async {
                match ctrl_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                match maybe_ctrl_req {
                    Some(ctrl_req) => {
                        app.handle_control_ipc(ctrl_req);
                        dirty = true;
                    }
                    None => {
                        *ctrl_rx = None;
                    }
                }
            }
            Some(bg_ev) = bg_rx.recv() => {
                match bg_ev {
                    BgTaskEvent::RunForegroundMailto { cmd, addr, copied } => {
                        // Drop EventStream and leave alternate screen/raw mode so the terminal
                        // mail client (e.g. `aerc`) exclusively owns the tty until it exits.
                        drop(term_events.take());
                        restore_terminal();
                        let run_res = tokio::process::Command::new(&cmd.program)
                            .args(&cmd.args)
                            .stdin(std::process::Stdio::inherit())
                            .stdout(std::process::Stdio::inherit())
                            .stderr(std::process::Stdio::inherit())
                            .status()
                            .await;
                        restore_and_clear_terminal(terminal);
                        term_events = Some(EventStream::new());
                        app.needs_terminal_restore = false;
                        needs_clear = false;
                        match run_res {
                            Ok(status) if status.success() => {
                                app.set_toast(format!("Closed mail draft for {addr}"));
                            }
                            Ok(status) => {
                                app.push_notice(
                                    NoticeLevel::Warning,
                                    format!(
                                        "Mail client `{}` exited with status {status}; invite is in your clipboard.",
                                        cmd.program
                                    ),
                                );
                                if copied {
                                    app.set_toast("Invite copied to clipboard");
                                }
                            }
                            Err(e) => {
                                app.push_notice(
                                    NoticeLevel::Warning,
                                    format!(
                                        "Could not open mail client `{}` ({e}); invite is in your clipboard.",
                                        cmd.program
                                    ),
                                );
                                if copied {
                                    app.set_toast("Invite copied to clipboard");
                                }
                            }
                        }
                        dirty = true;
                    }
                    other => {
                        app.handle_bg_task_event(other);
                        dirty = true;
                    }
                }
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

#[cfg(unix)]
type SigcontListener = Option<tokio::signal::unix::Signal>;
#[cfg(not(unix))]
type SigcontListener = Option<()>;

fn new_sigcont_listener() -> SigcontListener {
    #[cfg(unix)]
    {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::from_raw(libc::SIGCONT)).ok()
    }
    #[cfg(not(unix))]
    {
        None
    }
}

async fn recv_sigcont(listener: &mut SigcontListener) -> Option<()> {
    #[cfg(unix)]
    {
        match listener.as_mut() {
            Some(s) => s.recv().await,
            None => std::future::pending().await,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = listener;
        std::future::pending().await
    }
}

fn restore_and_clear_terminal(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
) {
    let _ = enable_raw_mode();
    let _ = execute!(
        terminal.backend_mut(),
        EnterAlternateScreen,
        EnableFocusChange
    );
    let _ = terminal.clear();
}

fn restore_terminal() {
    let _ = execute!(
        stdout(),
        Clear(ClearType::All),
        ResetColor,
        SetAttribute(Attribute::Reset),
        cursor::Show,
        DisableFocusChange,
        LeaveAlternateScreen
    );
    let _ = disable_raw_mode();
}
