# Multi-Contact TUI: `/to` Fuzzy Modal, `/unread` & Call-Style Screen Sharing

- **Status**: `Implemented`
- **Related Crates**: `gander-tui`
- **Depends On**: `specs/multi-contact-core.md` (Session 2 of 4 in the multi-contact roadmap)

## Problem / Challenge

With concurrent multi-peer networking and per-contact storage in place (Spec 1), the TUI still renders a single chat viewport, shows generic `"peer"` labels and `> ` prompt, has no way to switch between contacts or surface background activity, and still opens fullscreen screen sharing automatically without recipient consent.

`gander`'s TUI philosophy is ultra-minimalist and `/` command-driven: no permanent sidebar chrome and no forest of extra keybindings. Switching contacts, spotting unread messages, and accepting or declining incoming screen shares must all fit cleanly into the existing 4-row layout plus `agy`-style bottom-anchored modals.

## Goals / Non-Goals

- **Goals**:
  - Maintain independent per-contact runtime state (`ChatStore`, timeline, connection status, negotiated codecs, unread count, scroll offset, draft buffer, and screen-share state).
  - Build shared `agy`-style bottom modal primitives (`crates/tui/src/modal.rs`) for fuzzy contact picking (`ContactPickerState`) and inline option confirmations (`ConfirmModalState`).
  - Implement `/to` (`/to`, `/to <query>`, `/to -`) and `/unread` (`/u` prefix) with urgency-based sorting and zero new global keybindings.
  - Surface ambient background activity in the existing 1-line top status bar (`[📞 alias]`, `[+N: alias]`, `[? N req]`, `[RINGING alias]`), show `● alias > ` in the input prompt, show contact aliases in chat lines, and include sender aliases in desktop notifications and transient toasts.
  - Implement call-style screen-share acceptance (`OfferShare` → `[Accept & View]` / `[Decline]` → `StartShare`) with strict single-worker routing (`active_video_peer`) and zero unconsented screen hijacking.
- **Non-Goals**:
  - Nickname management (`/name`, `/rename`), pending contact request actions (`/accept`, `/reject`, `/block`, `/unblock`), and `/remove` history confirmation (covered in `specs/contact-lifecycle.md`).
  - Single-use P2P invites, `mailto:`, and `gander://` URI handling (covered in `specs/p2p-invites-and-uri.md`).
  - Adding new global keyboard shortcuts (existing `Ctrl+S`, `Ctrl+Y`, `Ctrl+U`, `Ctrl+Q`/`Ctrl+C` remain as-is).

## Proposed Design

### 1. Shared `agy`-Style Bottom Modals (`crates/tui/src/modal.rs`)

Create reusable bottom-anchored modal primitives rendered directly above the separator/input row (same screen rhythm as the inline `/` slash-command matcher):
- **`ContactPickerState`**:
  - Holds live fuzzy `query: String`, cursor index, `selected: usize`, and filtered entries.
  - Subsequence fuzzy scorer matching contact `alias`, `advertised_name`, and `EndpointId` prefix (prioritizing exact prefix and word-boundary matches).
  - Key handling: typing characters filters live, `Backspace` edits query, `↑`/`↓` wrap-navigate rows, `Enter` selects, `Esc` dismisses cleanly without mutating the underlying chat draft.
- **`ConfirmModalState`**:
  - Generic inline selector with `title: String`, optional `detail: String`, `options: Vec<ConfirmOption>`, `selected: usize`, and typed `ConfirmAction` payload.
  - Key handling: `↑`/`↓` navigate options, `Enter` executes selected option, `Esc` cancels cleanly.
  - Used in Spec 2 for incoming screen-share call prompts (`[Accept & View]` / `[Decline]`), and reused in Specs 3 and 4 for `/remove`, pending contact requests, and `gander://invite/...` link confirmation.

### 2. Per-Contact State & Active Focus (`crates/tui/src/app.rs`)

- Replace single-peer fields on `App` with:
  ```rust
  pub struct IncomingShareOffer {
      pub codec: CodecChoice,
      pub fps: u32,
      pub offered_at: Instant,
  }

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
      pub incoming_share_offer: Option<IncomingShareOffer>,
      pub peer_share: Option<ActivePeerShare>,
      pub unread_count: usize,
      pub draft: String,
      pub draft_cursor: usize,
      pub scroll_from_bottom: usize,
      pub last_activity_ts: u64,
  }
  ```
- `App` tracks `contacts: HashMap<EndpointId, ContactViewState>`, `active_contact: Option<EndpointId>`, `previous_contact: Option<EndpointId>`, `active_video_peer: Option<EndpointId>`, `outgoing_share_offer: Option<OutgoingShareOffer>`, and `modal: ActiveModal` (`None` | `ContactPicker(ContactPickerState)` | `Confirm(ConfirmModalState)`).
- **Switching (`switch_to_contact(peer_id)`)**:
  - Stashes outgoing contact's `input`/`cursor` into `draft`/`draft_cursor`.
  - Updates `previous_contact = active_contact` (if different) and `active_contact = Some(peer_id)`.
  - Restores target contact's `draft`/`draft_cursor`, resets `unread_count = 0`, persists `config.active_contact`.
  - If the newly focused contact has an active `incoming_share_offer` and the restored draft is empty, immediately displays the incoming-call `ConfirmModalState`.

### 3. `/to` and `/unread` Pure-`/` Navigation (`commands.rs`, `app.rs`)

- **`/to`** (`usage: "/to [name|-]"`, `needs_arg: false` so `/t` + `Enter` opens the picker directly):
  - No argument: opens `ActiveModal::ContactPicker` sorted by urgency:
    1. Incoming screen-share offers (`📞`)
    2. Pending contact requests (`?`, populated in Spec 3)
    3. Active accepted screen shares (`📺`)
    4. Unread messages (`[+N]`, newest `last_activity_ts` first)
    5. Previous contact (`↩`)
    6. Online contacts (`DirectP2p`, then `Relay`, by recency then alias)
    7. Offline contacts (by recency then alias)
  - Default cursor highlights the top non-active urgent contact when one exists so `/t` → `Enter` → `Enter` immediately jumps to whoever is calling or just messaged you.
  - `/to <query>`: if `<query>` matches a single contact unambiguously (or matches an alias exactly), switches directly without opening the modal; otherwise opens `ContactPicker` pre-populated with `<query>`.
  - `/to -`: switches to `previous_contact` (or shows toast `"No previous contact"`).
- **`/unread`** (`usage: "/unread"`, `needs_arg: false`, unused `/u` prefix):
  - Jumps directly to the highest-priority contact with an incoming screen-share offer or `unread_count > 0` (or shows toast `"All caught up"`).
- **Clean command vocabulary**: add `/to`, `/unread`, `/add <id> [alias]`, `/decline [alias]`; drop legacy `/add-peer`.

### 4. Call-Style Screen Sharing & Multi-Contact Video Isolation

Enforce at most **one** local `gander-video-worker` process bound strictly to `active_video_peer: Option<EndpointId>`:
- **Initiating a share (`/share` or `Ctrl+S`)**:
  - If currently `Sharing` or `outgoing_share_offer.is_some()` → stops/cancels cleanly (`send_stop_share`).
  - Otherwise requires an active, online contact with a negotiated TX codec; sends `OfferShare { codec, fps }`, sets `outgoing_share_offer` (60-second ring timeout enforced in the 250ms tick loop, auto-sending `StopShare` on expiry), and shows `[RINGING <alias>]` in the status bar. Does **not** spawn `gander-video-worker` yet.
- **Receiving an offer (`NetEvent::PeerOfferedShare { peer_id, codec, fps }`)**:
  - Stores `incoming_share_offer` on `contacts[peer_id]`.
  - Fires unfocused desktop notification: `"gander · <alias>"` — `"wants to share their screen"`.
  - Displays `[📞 <alias>]` in the top status bar and a 3-second separator toast (`"<alias> wants to share screen — /view or /decline"`).
  - If `active_contact == Some(peer_id)` AND `self.input.is_empty()` AND `self.modal.is_none()` → opens `ConfirmModalState` (`"<alias> wants to share their screen (<codec> @ <fps> fps)"` → **`[Accept & View]`** / **`[Decline]`**; `Esc` dismisses the modal while keeping the ring active). Never interrupts active typing or hijacks another chat!
- **Accepting (`[Accept & View]` or `/view [alias]`)**:
  - Resolves target peer (explicit `<alias>`, active contact's offer/share, or sole incoming offer).
  - If currently sharing/viewing/ringing with a *different* contact, stops/cancels that prior session cleanly (`worker.stop()` + `send_stop_share(prev_peer)`).
  - Starts RX `gander-video-worker` bound to `active_video_peer = Some(peer_id)` and sends `AcceptShare` to `peer_id`.
- **Caller handles `NetEvent::PeerAcceptedShare { peer_id }`**:
  - Validates `outgoing_share_offer` matches `peer_id` → stops any prior viewer/session, spawns TX `gander-video-worker` (`active_video_peer = Some(peer_id)`), and sends `StartShare { codec, fps, 0, 0 }`. If worker startup fails or capture picker is cancelled, sends `StopShare` so callee's viewer closes cleanly.
- **Declining (`[Decline]` or `/decline [alias]`)**:
  - Clears `incoming_share_offer` and sends `DeclineShare` → caller clears `[RINGING]` and displays `"<alias> declined your screen share."`.
- **Reopening viewer during an active accepted share**:
  - Closing the viewer window keeps `peer_share` active on that contact so `/view` reopens the fullscreen viewer immediately without re-ringing; `/stop` ends the share and notifies the peer.
- **Strict isolation**:
  - `IncomingVideoFrame { peer_id, .. }` forwards to `worker` ONLY if `active_video_peer == Some(peer_id)`.
  - `WorkerEvent::CapturedFrame` sends ONLY to `active_video_peer`.
  - `PeerStoppedShare`, `KeyframeRequested`, `PeerRequestedTuning`, and `ConnStateChanged(Offline)` clear or affect `worker` / `outgoing_share_offer` / `incoming_share_offer` ONLY for the matching `peer_id`.
  - `/quality`, `/fps`, and `/stats` target `active_video_peer` when active (or `active_contact` otherwise).

### 5. Zero-Extra-Chrome UI & Notifications (`ui.rs`, `platform.rs`)

- **Top Status Bar (1 line)**:
  ```text
  ● alice (P2P) │ Outbox: 0 │ [📞 bob] [+2: carol] [? 1 req]       TX: HEVC-HW | RX: HEVC-HW
  ```
  - Shows active contact's connection dot, alias, path, outbox count, and video state (`[RINGING alice]`, `[SHARING alice]`, `[VIEWING alice]`, `[alice sharing: /view]`).
  - Background badges (`[📞 ...]`, `[+N: ...]`, `[? N req]`) appear only when non-empty and gracefully truncate on narrow terminals.
- **Chat Viewport**:
  - Message lines render padded contact alias (`14:22 alice  hello`) instead of hardcoded `"peer "`.
- **Input Prompt**:
  - Renders `● alice > ` (dot styled by active contact's `ConnState`), or `gander > ` when no contacts exist.
- **Bottom Modals**:
  - `render_contact_picker`: anchored above separator line; shows `Switch chat (/to) > <query>`, up to 10 rows with status dot, alias, unread/call/share badge, message preview, and path label, plus footer `↑↓ select · Enter switch · Esc cancel`.
  - `render_confirm_modal`: anchored above separator line; shows title, detail, highlighted option list, and footer `↑↓ select · Enter confirm · Esc cancel`.
- **Notifications (`platform.rs`)**:
  - Update `send_notification_async(title: &str, body: &str)` across Linux (`notify-send`), macOS (`osascript`), and Windows (Toast XML) so notifications display `"gander · <alias>"`.
  - Focused background incoming messages show a 3s separator toast: `"New message from <alias> (/to or /unread)"`.

## Verification

- **Automated**:
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `cargo test --workspace`
  - Unit tests in `crates/tui`:
    - Fuzzy matcher ranking and urgency sort order in `modal.rs`.
    - `/to` open/filter/select/cancel, `/to <query>` exact/unambiguous direct switch vs. filtered modal, `/to -` toggle, `/unread` priority jump.
    - Draft preservation across switches and unread count clearing on focus.
    - Call-style screen-share state machine: `/share` sends `OfferShare` (does not start worker), 60s timeout auto-cancels, `/stop` cancels ring, incoming offer pops call prompt only when focused + empty input, background offer sets `[📞]` badge without hijacking, accept starts RX and sends `AcceptShare`, decline sends `DeclineShare`, cross-peer `/view` cleanly stops prior session, viewer close preserves `peer_share` for `/view` reopen without re-ringing, and frames from non-active video peers are ignored.
- **Manual**:
  - Run 3 local isolated instances (`/tmp/gander-a`, `/tmp/gander-b`, `/tmp/gander-c`) and verify concurrent chat, `/to`, `/to -`, `/unread`, background toasts/notifications, and call-style screen-share ringing/accept/decline/cancel.
