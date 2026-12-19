# Contact Lifecycle: Nicknames, Pending Requests Inbox, Blocklist & Removal

- **Status**: `Implemented`
- **Related Crates**: `gander-core`, `gander-tui`
- **Depends On**: `specs/multi-contact-tui.md` (Session 3 of 4 in the multi-contact roadmap)

## Problem / Challenge

Even with multi-contact switching in place (Spec 2), managing a real contact book requires ergonomic lifecycle controls:
- Raw 64-character `EndpointId`s are unreadable without friendly local aliases and optional self-advertised display names.
- Multiple unknown peers attempting to connect currently overwrite a single `pending_unauthorized_peer` slot and session rejections vanish on restart with no persistent blocklist.
- Removing a contact should cleanly disconnect, tear down any active video/ring state, and ask the user whether to preserve or delete that contact's chat history rather than guessing silently.

## Goals / Non-Goals

- **Goals**:
  - Support self-advertised display names (`/name`) and local contact renaming (`/rename`), with local aliases always taking precedence over peer-advertised names.
  - Provide a bounded **Pending Contact Requests** inbox surfaced directly at the top of `/to` (and badged `[? N req]` in the top bar) plus `/accept` and `/reject`.
  - Implement a persistent blocklist (`/block`, `/unblock`, `/blocked`) enforced immediately at the QUIC accept layer in `P2pNode`.
  - Implement `/remove [contact]` with an interactive `agy`-style bottom confirmation modal asking whether to keep or delete `chats/<endpoint_id>.jsonl`.
  - Update CLI setup flags (`gander --add <id> [alias]`, `gander --contacts`) and drop legacy `-peer` commands/flags cleanly.
- **Non-Goals**:
  - Single-use P2P invite tokens, `mailto:`, and `gander://` URI handling (covered in `specs/p2p-invites-and-uri.md`).
  - Backwards-compatible aliases for legacy `/add-peer`, `/accept-peer`, `/reject-peer`, `/rejected-peers`.

## Proposed Design

### 1. Nicknames & Local Aliases (`/name`, `/rename`)

- **`/name [your_name|clear]`**:
  - No argument: displays your current `display_name` (or notes none is set).
  - `/name clear`: clears `config.display_name`, saves `config.toml`, calls `p2p.set_display_name(None)`.
  - `/name <your_name>`: trims & validates length (e.g., 1–32 non-control chars), persists to `config.toml`, calls `p2p.set_display_name(Some(name))`.
- **`/rename <new_alias>` / `/rename <old_alias> <new_alias>`**:
  - One argument renames the currently active contact; two arguments resolve `<old_alias>` and rename it to `<new_alias>`.
  - Enforces case-insensitive uniqueness via `AppConfig::rename_contact`, updates `ContactViewState.alias` immediately (prompt, status bar, and chat lines update on next draw).
- **Local-alias-wins rule**:
  - When `NetEvent::SessionReady { peer_id, display_name, .. }` arrives, store `display_name` in `ContactViewState.advertised_name` without overwriting the local `alias`.
  - In `/to`, if `advertised_name` differs from `alias` (case-insensitively), render it subtly alongside the alias (e.g., `bob (robert)`).

### 2. Pending Contact Requests Inbox & Persistent Blocklist

- **Inbox state (`App::pending_requests: Vec<PendingRequest>`)**:
  - `PendingRequest { pub peer_id: EndpointId, pub advertised_name: Option<String>, pub received_at: u64 }`.
  - Bounded at 20 unique entries; session-muted peers (`session_rejected: HashSet<EndpointId>`) are ignored for the remainder of the session.
  - Surfaced in two places:
    1. Top status bar badge `[? N req]` when non-empty.
    2. Top of the `/to` modal (right below active incoming screen-share offers), formatted as `? <advertised_name|short_id>  <short_id>  [request]`.
  - Selecting a pending request in `/to` opens `ConfirmModalState`:
    - **`[Accept contact]`** — allocates unique alias from `advertised_name` (or short ID), saves contact, adds to `P2pHandle`, switches to the new chat.
    - **`[Reject (this session)]`** — removes from inbox and adds to `session_rejected`.
    - **`[Block permanently]`** — removes from inbox, persists in `config.blocked_peers`, notifies `p2p.block_peer(peer_id)`.
    - **`[Cancel]`** — returns cleanly without modifying state.
- **Slash commands**:
  - **`/accept [alias]`**:
    - If 0 pending requests: toast `"No pending contact requests"`.
    - If 1 pending request: immediately accepts using optional `[alias]` (or `advertised_name` / short ID), adds contact, switches active view, connects live.
    - If >1 pending requests: opens a bottom picker listing the pending requests (with optional alias applied to selection).
  - **`/reject`**:
    - Dismisses the sole pending request for the current session (or opens bottom picker if >1 pending).
  - **`/block [contact|id]`**:
    - Targets explicit `<contact>` / `<EndpointId>`, or active contact if omitted (or sole pending request if no contact is active).
    - If blocking an existing contact: stops any active video/ring on that peer, calls `p2p.block_peer(peer_id)`, removes contact from `config.toml` & `contacts` map, switches focus to next contact, and persists `blocked_peers`.
    - If blocking a pending requester: removes from inbox, persists `blocked_peers`, calls `p2p.block_peer(peer_id)`.
  - **`/unblock [id]`**:
    - Removes `<id>` from `config.blocked_peers` and calls `p2p.unblock_peer(peer_id)`.
    - If `<id>` is omitted and blocked peers exist, opens a bottom picker listing blocked `EndpointId`s.
  - **`/blocked`**:
    - Prints the list of permanently blocked `EndpointId`s in the timeline (or notes none are blocked).

### 3. Contact Removal with History Confirmation (`/remove`)

- **`/remove [contact]`**:
  - Resolves `<contact>` (by alias or `EndpointId`), or defaults to `active_contact` when omitted (or opens `/to`-style picker if ambiguous / no active contact).
  - Opens `ConfirmModalState`:
    - Title: `"Remove contact '<alias>'?"`
    - Detail: `"EndpointId: <short_id> · <N> messages in history"`
    - Options:
      1. **`[Remove & keep history]`** — keeps `chats/<peer_id>.jsonl` on disk (re-adding later restores full chat log).
      2. **`[Remove & delete history]`** — deletes `chats/<peer_id>.jsonl` via `delete_peer_history`.
      3. **`[Cancel]`** — aborts safely.
  - Execution on confirm:
    1. If `active_video_peer == Some(peer_id)` or `outgoing_share_offer` targets `peer_id`, stop worker and send `StopShare` before disconnecting.
    2. Call `p2p.remove_peer(peer_id)` (closes active session and stops background dialer).
    3. Remove contact from `config.toml` and `App::contacts` (and clear `previous_contact` if matching).
    4. If **Delete history** was chosen, remove `chats/<peer_id>.jsonl`.
    5. Switch `active_contact` to the next available contact (or `None` with welcome guidance).

### 4. CLI Updates (`crates/tui/src/main.rs`)

- Replace `gander --add-peer <id>` with:
  - `gander --add <id> [alias]` — validates non-self `EndpointId`, allocates unique alias, saves to `config.toml`, prints confirmation.
  - `gander --contacts` — prints all saved contacts (`alias`, `EndpointId`) and exits cleanly.
- Update `print_help()` to reflect the clean multi-contact CLI and slash commands.

## Verification

- **Automated**:
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `cargo test --workspace`
  - Unit tests in `crates/tui/src/app.rs` & `main.rs`:
    - `/name` set/view/clear persistence and `/rename` active-contact and two-arg forms with case-insensitive collision rejection.
    - Pending request inbox deduplication, cap enforcement (20), `/to` rendering + action modal, `/accept` (single and multi), `/reject` session muting.
    - `/block`, `/unblock`, `/blocked` persistence, disconnecting active contact + stopping active video/ring on block.
    - `/remove` confirmation modal testing all three outcomes: **Keep history** (file stays on disk), **Delete history** (`chats/<id>.jsonl` removed), and **Cancel** (no mutation).
  - Integration test in `crates/core/tests/m2_p2p.rs`: dynamically calling `p2p.block_peer(id)` terminates an active session and causes subsequent reconnect attempts to be dropped immediately at QUIC layer (`BlockedAttempt`).
- **Manual**:
  - Connect an unknown local instance, inspect `[? 1 req]` and `? <name>` inside `/to`, test accept/reject/block/unblock, rename contacts, and verify `/remove` keep-vs-delete behavior on `~/.local/share/gander/chats/`.
