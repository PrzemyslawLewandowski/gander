use crate::ds::ControlOutcome;
use crate::ds::chrome::ModalIntent;
use crate::ds::confirm::{ConfirmDialogState, ConfirmItem};
use crate::ds::form::FormModalState;
use crate::ds::list::SelectableListState;
use crate::ds::option_picker::OptionPickerState;
use crate::worker::X11CaptureTarget;
use crate::ds::text_input::TextInputState;
use crate::ds::theme::Theme;
use crate::ds::toggle_list::ToggleListState;
use crossterm::event::KeyEvent;
use gander_core::EndpointId;
use gander_core::bitrate::QualityPreset;
use gander_core::config::ThemeName;
use gander_core::net::ConnState;
use ratatui::Frame;
use ratatui::layout::Rect;

/// Sort tier for urgency-ordered contact switching in `/to`.
/// Lower numbers appear higher in the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct UrgencyKey {
    tier: u8,
    neg_activity_ts: std::cmp::Reverse<u64>,
}

/// Purpose of an open bottom-anchored fuzzy picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PickerPurpose {
    SwitchChat,
    AcceptRequest { preferred_alias: Option<String> },
    RejectRequest,
    RemoveContact,
    UnblockPeer,
}

impl PickerPurpose {
    pub fn header_prefix(&self) -> &'static str {
        match self {
            Self::SwitchChat => " Switch chat (/to) > ",
            Self::AcceptRequest { .. } => " Accept request (/accept) > ",
            Self::RejectRequest => " Reject request (/reject) > ",
            Self::RemoveContact => " Remove contact (/remove) > ",
            Self::UnblockPeer => " Unblock peer (/unblock) > ",
        }
    }
}

/// An entry rendered in a bottom-anchored fuzzy picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PickerEntry {
    Contact {
        peer_id: EndpointId,
        alias: String,
        advertised_name: Option<String>,
        conn_state: ConnState,
        has_incoming_offer: bool,
        is_sharing_to_us: bool,
        is_active: bool,
        is_previous: bool,
        unread_count: usize,
        outbox_count: usize,
        preview: Option<String>,
        last_activity_ts: u64,
    },
    PendingRequest {
        peer_id: EndpointId,
        advertised_name: Option<String>,
        received_at: u64,
    },
    BlockedPeer {
        peer_id: EndpointId,
    },
}

impl PickerEntry {
    pub fn is_active(&self) -> bool {
        matches!(self, Self::Contact { is_active: true, .. })
    }

    fn sort_key(&self) -> (UrgencyKey, String) {
        match self {
            Self::Contact {
                alias,
                conn_state,
                has_incoming_offer,
                is_sharing_to_us,
                is_previous,
                unread_count,
                last_activity_ts,
                ..
            } => {
                let tier = if *has_incoming_offer {
                    0
                } else if *is_sharing_to_us {
                    2
                } else if *unread_count > 0 {
                    3
                } else if *is_previous {
                    4
                } else {
                    match conn_state {
                        ConnState::DirectP2p => 5,
                        ConnState::Relay => 6,
                        ConnState::Offline => 7,
                    }
                };
                (
                    UrgencyKey {
                        tier,
                        neg_activity_ts: std::cmp::Reverse(*last_activity_ts),
                    },
                    alias.to_ascii_lowercase(),
                )
            }
            Self::PendingRequest {
                peer_id,
                advertised_name,
                received_at,
            } => (
                UrgencyKey {
                    tier: 1,
                    neg_activity_ts: std::cmp::Reverse(*received_at),
                },
                advertised_name
                    .as_deref()
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_else(|| peer_id.to_string()),
            ),
            Self::BlockedPeer { peer_id } => (
                UrgencyKey {
                    tier: 8,
                    neg_activity_ts: std::cmp::Reverse(0),
                },
                peer_id.to_string(),
            ),
        }
    }

    /// Compute a fuzzy match score against `query` (higher is better).
    /// Returns `Some(0)` when `query` is empty.
    pub fn fuzzy_match_score(&self, query: &str) -> Option<i32> {
        let q = query.trim();
        if q.is_empty() {
            return Some(0);
        }
        match self {
            Self::Contact {
                peer_id,
                alias,
                advertised_name,
                ..
            } => {
                let mut best = fuzzy_score(q, alias).map(|s| s + 200);
                if let Some(name) = advertised_name
                    && let Some(s) = fuzzy_score(q, name)
                {
                    let weighted = s + 100;
                    best = Some(best.map_or(weighted, |b| b.max(weighted)));
                }
                let id_str = peer_id.to_string();
                if let Some(s) = fuzzy_score(q, &id_str) {
                    best = Some(best.map_or(s, |b| b.max(s)));
                }
                best
            }
            Self::PendingRequest {
                peer_id,
                advertised_name,
                ..
            } => {
                let mut best = advertised_name
                    .as_deref()
                    .and_then(|name| fuzzy_score(q, name))
                    .map(|s| s + 150);
                let id_str = peer_id.to_string();
                if let Some(s) = fuzzy_score(q, &id_str) {
                    best = Some(best.map_or(s, |b| b.max(s)));
                }
                best
            }
            Self::BlockedPeer { peer_id } => fuzzy_score(q, &peer_id.to_string()),
        }
    }
}

/// Case-insensitive subsequence fuzzy scorer prioritizing exact, prefix, word-boundary, and
/// contiguous matches.
pub fn fuzzy_score(query: &str, target: &str) -> Option<i32> {
    let q_chars: Vec<char> = query.trim().to_ascii_lowercase().chars().collect();
    if q_chars.is_empty() {
        return Some(0);
    }
    let t_chars: Vec<char> = target.to_ascii_lowercase().chars().collect();
    if t_chars.is_empty() || q_chars.len() > t_chars.len() {
        return None;
    }

    if q_chars == t_chars {
        return Some(10_000);
    }

    let mut score: i32 = 0;
    if t_chars.starts_with(&q_chars) {
        score += 2_000;
    }

    let mut qi = 0usize;
    let mut prev_match: Option<usize> = None;

    for (ti, &tc) in t_chars.iter().enumerate() {
        if qi < q_chars.len() && tc == q_chars[qi] {
            score += 100;
            if ti == 0 {
                score += 80;
            } else if matches!(t_chars[ti - 1], '-' | '_' | ' ' | '.') {
                score += 60;
            }
            if let Some(pm) = prev_match {
                if ti == pm + 1 {
                    score += 45;
                } else {
                    score -= ((ti - pm - 1) as i32).min(20);
                }
            }
            prev_match = Some(ti);
            qi += 1;
        }
    }

    if qi == q_chars.len() {
        score -= (t_chars.len().saturating_sub(q_chars.len()) as i32).min(50);
        Some(score)
    } else {
        None
    }
}

/// Bottom-anchored fuzzy picker state for `/to`, `/accept`, `/reject`, `/remove`, and `/unblock`.
#[derive(Debug, Clone)]
pub struct ContactPickerState {
    pub purpose: PickerPurpose,
    pub query: TextInputState,
    pub list: SelectableListState,
    pub entries: Vec<PickerEntry>,
}

impl ContactPickerState {
    pub fn new(
        purpose: PickerPurpose,
        mut entries: Vec<PickerEntry>,
        initial_query: impl Into<String>,
    ) -> Self {
        entries.sort_by_key(PickerEntry::sort_key);
        let query = TextInputState::with_value(initial_query);
        let mut list = SelectableListState::new(0);
        if purpose == PickerPurpose::SwitchChat
            && query.is_empty()
            && let Some(idx) = entries.iter().position(|e| !e.is_active())
        {
            list.selected = idx;
        }
        Self {
            purpose,
            query,
            list,
            entries,
        }
    }

    /// Return indices into `self.entries` matching `self.query`, ordered by fuzzy score then urgency.
    pub fn filtered_indices(&self) -> Vec<usize> {
        let q = self.query.value().trim();
        if q.is_empty() {
            return (0..self.entries.len()).collect();
        }
        let mut scored: Vec<(i32, usize)> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(idx, entry)| entry.fuzzy_match_score(q).map(|score| (score, idx)))
            .collect();
        scored.sort_by(|(sa, ia), (sb, ib)| sb.cmp(sa).then_with(|| ia.cmp(ib)));
        scored.into_iter().map(|(_, idx)| idx).collect()
    }

    #[cfg(test)]
    pub fn filtered_entries(&self) -> Vec<&PickerEntry> {
        self.filtered_indices()
            .into_iter()
            .filter_map(|idx| self.entries.get(idx))
            .collect()
    }

    pub fn selected_entry(&self) -> Option<&PickerEntry> {
        let indices = self.filtered_indices();
        let idx = *indices.get(self.list.selected)?;
        self.entries.get(idx)
    }

    pub fn move_up(&mut self) {
        let len = self.filtered_indices().len();
        self.list.move_up(len);
    }

    pub fn move_down(&mut self) {
        let len = self.filtered_indices().len();
        self.list.move_down(len);
    }

    /// Delegate editing/navigation keys (`Ctrl+W`, `Ctrl+U`, `Home`, `End`, word nav, chars) to `TextInputState`.
    pub fn handle_input_key(&mut self, key: KeyEvent) -> bool {
        let prev_val_len = self.query.value().len();
        let handled = self.query.handle_key(key);
        if handled && self.query.value().len() != prev_val_len {
            self.list.selected = 0;
            self.list.scroll_offset = 0;
        }
        handled
    }
}

/// Typed action carried by an option in `ConfirmModalState`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmAction {
    AcceptShareOffer(EndpointId),
    DeclineShareOffer(EndpointId),
    AcceptRequest {
        peer_id: EndpointId,
        preferred_alias: Option<String>,
    },
    RejectRequest(EndpointId),
    BlockPeer(EndpointId),
    RemoveContact {
        peer_id: EndpointId,
        delete_history: bool,
    },
    JoinInvite {
        uri: String,
    },
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmOption {
    pub label: String,
    pub action: ConfirmAction,
}

/// Reusable `agy`-style bottom-anchored confirmation / action selector backed by [`ConfirmDialogState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmModalState {
    pub dialog: ConfirmDialogState<ConfirmAction>,
}

impl ConfirmModalState {
    pub fn new(
        title: impl Into<String>,
        detail: Option<String>,
        options: Vec<ConfirmOption>,
    ) -> Self {
        let items = options
            .into_iter()
            .map(|o| {
                let destructive = matches!(
                    o.action,
                    ConfirmAction::RemoveContact {
                        delete_history: true,
                        ..
                    }
                );
                ConfirmItem {
                    label: o.label,
                    action: o.action,
                    destructive,
                }
            })
            .collect();
        Self {
            dialog: ConfirmDialogState::new(title, detail, ModalIntent::Caution, items),
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> ControlOutcome<ConfirmAction> {
        match self.dialog.handle_key(key) {
            ControlOutcome::Consumed => ControlOutcome::Consumed,
            ControlOutcome::Cancelled => ControlOutcome::Cancelled,
            ControlOutcome::Submitted(idx) => {
                if let Some(item) = self.dialog.options.get(idx) {
                    ControlOutcome::Submitted(item.action.clone())
                } else {
                    ControlOutcome::Cancelled
                }
            }
        }
    }

    pub fn render(&mut self, frame: &mut Frame, viewport: Rect, theme: &Theme) {
        self.dialog.render(frame, viewport, theme);
    }
}

/// Single-select option picker variants for slash commands without arguments.
#[derive(Debug, Clone)]
pub enum DomainOptionPicker {
    Quality(OptionPickerState<QualityPreset>),
    Fps(OptionPickerState<Option<u32>>),
    Theme {
        original: ThemeName,
        state: OptionPickerState<ThemeName>,
    },
    X11Monitor {
        state: OptionPickerState<X11CaptureTarget>,
        peer_id: Option<EndpointId>,
        restart_active_share: bool,
    },
}

/// Purpose of an open multi-field [`DomainFormModal`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormPurpose {
    AddContact,
    RenameContact { peer_id: EndpointId },
    Invite,
}

/// Multi-field inline form modal paired with its domain purpose.
#[derive(Debug, Clone)]
pub struct DomainFormModal {
    pub purpose: FormPurpose,
    pub state: FormModalState,
}

/// Active bottom-anchored modal overlay in the TUI.
#[derive(Debug, Clone, Default)]
pub enum ActiveModal {
    #[default]
    None,
    ContactPicker(ContactPickerState),
    Confirm(ConfirmModalState),
    OptionPicker(DomainOptionPicker),
    Settings(ToggleListState),
    Form(DomainFormModal),
}

impl ActiveModal {
    pub fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    pub fn is_open(&self) -> bool {
        !self.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gander_core::SecretKey;

    fn make_contact(alias: &str, state: ConnState) -> PickerEntry {
        PickerEntry::Contact {
            peer_id: SecretKey::generate().public(),
            alias: alias.into(),
            advertised_name: None,
            conn_state: state,
            has_incoming_offer: false,
            is_sharing_to_us: false,
            is_active: false,
            is_previous: false,
            unread_count: 0,
            outbox_count: 0,
            preview: None,
            last_activity_ts: 0,
        }
    }

    #[test]
    fn fuzzy_score_ranks_exact_prefix_and_subsequence() {
        let exact = fuzzy_score("bob", "bob").unwrap();
        let prefix = fuzzy_score("bob", "bobby").unwrap();
        let subseq = fuzzy_score("bob", "big-old-bear").unwrap();
        assert!(exact > prefix);
        assert!(prefix > subseq);
        assert!(fuzzy_score("zzz", "alice").is_none());
    }

    #[test]
    fn picker_sorts_by_urgency_and_highlights_top_non_active() {
        let mut active_online = make_contact("active", ConnState::DirectP2p);
        if let PickerEntry::Contact {
            is_active,
            last_activity_ts,
            ..
        } = &mut active_online
        {
            *is_active = true;
            *last_activity_ts = 500;
        }

        let mut unread = make_contact("unread-bob", ConnState::DirectP2p);
        if let PickerEntry::Contact {
            unread_count,
            last_activity_ts,
            ..
        } = &mut unread
        {
            *unread_count = 3;
            *last_activity_ts = 100;
        }

        let mut caller = make_contact("caller-carol", ConnState::Relay);
        if let PickerEntry::Contact {
            has_incoming_offer, ..
        } = &mut caller
        {
            *has_incoming_offer = true;
        }

        let req = PickerEntry::PendingRequest {
            peer_id: SecretKey::generate().public(),
            advertised_name: Some("stranger".into()),
            received_at: 200,
        };

        let offline = make_contact("offline-dan", ConnState::Offline);

        let picker = ContactPickerState::new(
            PickerPurpose::SwitchChat,
            vec![offline, active_online, unread, req, caller],
            "",
        );

        let order: Vec<String> = picker
            .filtered_entries()
            .into_iter()
            .map(|e| match e {
                PickerEntry::Contact { alias, .. } => alias.clone(),
                PickerEntry::PendingRequest { .. } => "?req".into(),
                PickerEntry::BlockedPeer { .. } => "blocked".into(),
            })
            .collect();
        assert_eq!(
            order,
            vec!["caller-carol", "?req", "unread-bob", "active", "offline-dan"]
        );
        assert_eq!(picker.list.selected, 0);

        let mut active_caller = make_contact("active-caller", ConnState::DirectP2p);
        if let PickerEntry::Contact {
            is_active,
            has_incoming_offer,
            ..
        } = &mut active_caller
        {
            *is_active = true;
            *has_incoming_offer = true;
        }
        let other = make_contact("bob", ConnState::DirectP2p);
        let picker2 =
            ContactPickerState::new(PickerPurpose::SwitchChat, vec![other, active_caller], "");
        assert_eq!(picker2.list.selected, 1);
    }
}
