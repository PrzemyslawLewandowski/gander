# Single-Use P2P Invite Tokens, `mailto:` Invites & `gander://` URI Handler

- **Status**: `Implemented`
- **Related Crates**: `gander-core`, `gander-tui`
- **Depends On**: `specs/contact-lifecycle.md` (Session 4 of 4 in the multi-contact roadmap)

## Problem / Challenge

Adding a new contact by manually trading 64-character hex `EndpointId`s requires two separate copy-paste round trips (or one side triggering an unknown-peer request that the other must manually accept).

Users want a **1-step, zero-server invite flow** that works smoothly over email (or any messenger) via clickable `gander://invite/...` links — while still requiring explicit recipient confirmation before adding someone from a clicked email link.

## Goals / Non-Goals

- **Goals**:
  - Generate cryptographically random, single-use, expiring P2P invite tokens encoded as `gander://invite/<payload>` URIs.
  - Enable **1-step automatic pairing** on the inviter's side when an invitee connects with a valid token in `PeerHello`, without leaking token validity to attackers and without any central server.
  - Provide `/invite [alias] [email]` (always copying a clean invite snippet to clipboard and opening a pre-filled `mailto:` draft when an email address is given), `/invite list`, `/invite revoke <short_id>`, and `/join <uri>`.
  - Support OS-registered `gander://` URL clicks (`--register-handler` / `--unregister-handler` across Linux, macOS, and Windows) with a single-instance local control IPC channel (`control.sock` / Named Pipe).
  - Require explicit user confirmation via the `agy`-style bottom confirmation modal whenever an invite arrives via an OS `gander://` link click (never silently auto-adding contacts from external link clicks).
- **Non-Goals**:
  - Direct SMTP email sending from `gander` (avoids storing email credentials/OAuth tokens and heavy mail dependencies).
  - Multi-use group invite links or central invite relay servers.

## Proposed Design

### 1. Invite Token Format & Store (`crates/core/src/invite.rs`)

- Add lightweight workspace dependencies: `blake3 = "1"` and `base64 = "0.22"`.
- **URI Schema**:
  - Prefix: `gander://invite/`
  - Payload: `base64url` (no padding) encoding compact JSON:
    ```rust
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct InvitePayload {
        pub v: u8,                     // 1
        pub id: String,                // inviter EndpointId
        pub token: String,             // 32-char lowercase hex (128 bits CSPRNG)
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub name: Option<String>,      // inviter display_name
    }
    ```
  - Token entropy generated from OS CSPRNG (e.g., `SecretKey::generate().to_bytes()[..16]` hex-encoded — zero extra RNG crates needed).
- **Local Pending Invite Store (`~/.config/gander/invites.toml`, `0o600`)**:
  ```rust
  #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
  pub struct PendingInvite {
      pub short_id: String,          // 6-char display handle for list/revoke
      pub token_hash_hex: String,    // hex(blake3(token)) — plaintext never persisted
      #[serde(default, skip_serializing_if = "Option::is_none")]
      pub label: Option<String>,     // optional intended contact alias (e.g. "bob")
      pub created_at: u64,
      pub expires_at: u64,           // default: created_at + 7 days
  }
  ```
- **Verification & Single-Use Consumption**:
  - `InviteStore::verify_and_consume(&mut self, token: &str, now: u64) -> Result<Option<PendingInvite>>`:
    1. Prunes expired entries (`expires_at <= now`).
    2. Computes `blake3::hash(token.as_bytes())` and compares against each stored hash using constant-time `blake3::Hash::eq`.
    3. On match, removes the entry, persists `invites.toml` atomically (`0o600`), and returns `Some(invite)`.
    4. Returns `None` on mismatch or expiry.

### 2. 1-Step Auto-Accept Handshake (`crates/core/src/net.rs`)

- Wire `InviteStore` into `P2pNode` via the `InviteVerifier` hook created in Spec 1:
  - **Invitee side**: when joining an invite, `ContactEntry.pending_invite_token` holds the one-time token and is passed in `PeerDialSpec`. `P2pNode` includes `invite_token` in outgoing `PeerHello` until `SessionReady` succeeds, at which point `pending_invite_token` is cleared from memory and `config.toml`.
  - **Inviter side**: when an unknown, non-blocked peer connects and sends `PeerHello` with `invite_token: Some(tok)`:
    - If `verify_and_consume(tok, now)` matches → immediately promote `remote_id` into `allowed_peers`, reply with our `PeerHello`, accept `STREAM_VIDEO`, emit `NetEvent::InviteRedeemed { peer_id, label, display_name }`, and run the live session on the very first connection!
    - TUI handles `InviteRedeemed` by allocating a unique alias (`label` → `display_name` → short ID), persisting the new contact in `config.toml`, opening its `ChatStore`, and posting a friendly notice/toast (`"bob joined via your invite"`).
    - If `verify_and_consume` returns `None` (invalid, already used, or expired) → fall through identically to an ordinary unknown peer (`pending-approval` + `ContactRequest`), leaking zero oracle signal about whether a token existed.

### 3. Local Single-Instance Control IPC (`crates/core/src/control_ipc.rs`, `paths.rs`)

- Add `AppPaths::control_socket_path(&self) -> PathBuf`:
  - Unix: `<runtime_dir>/control.sock` (`0o600` inside `0o700` runtime dir)
  - Windows: `\\.\pipe\gander-control-<hash_of_config_dir>` (scoped per profile so isolated test profiles don't collide!)
- Add `AppPaths::invites_toml_path(&self) -> PathBuf` (`<config_dir>/invites.toml`) and `AppPaths::pending_uri_invites_path(&self) -> PathBuf` (`<config_dir>/pending_uri_invites.json`).
- Framing: tiny length-prefixed JSON over UDS / Named Pipe:
  - Request: `ControlIpcRequest::OpenInvite { uri: String }`
  - Response: `ControlIpcResponse::Accepted | Error(String)`
- Running TUI binds a listener on startup (removing stale socket file if connect check fails on Unix) and selects on incoming control requests inside `run_event_loop`.

### 4. `mailto:` Drafts & OS URI Scheme Registration (`crates/tui/src/platform.rs`)

- **`open_mailto(email: &str, subject: &str, body: &str) -> Result<()>`**:
  - Builds RFC 6068 percent-encoded `mailto:<email>?subject=...&body=...`.
  - Launches default mail client via `xdg-open` (Linux), `open` (macOS), or `ShellExecuteW` / `cmd /c start ""` (Windows).
- **`register_url_handler(exe_path: &Path)` & `unregister_url_handler()`**:
  - **Linux**: writes `~/.local/share/applications/gander-url-handler.desktop` (`Exec="<exe>" %u`, `MimeType=x-scheme-handler/gander;`, `NoDisplay=true`) and runs `xdg-mime default gander-url-handler.desktop x-scheme-handler/gander`.
  - **Windows**: writes `HKCU\Software\Classes\gander` (`(Default) = "URL:gander Protocol"`, `URL Protocol = ""`, `shell\open\command = "\"<exe>\" \"%1\""`) — no administrator privileges required.
  - **macOS**: creates a minimal `~/Applications/GanderHandler.app` bundle (`Contents/Info.plist` with `CFBundleURLSchemes = ["gander"]` and tiny launcher invoking `<exe>`) and registers via `lsregister`.
  - Unregister cleanly removes the created desktop entry / registry key / `.app` bundle.

### 5. Commands, CLI & Confirmed Link-Click UX (`commands.rs`, `app.rs`, `main.rs`)

- **Slash commands**:
  - **`/invite [alias] [email]`**:
    - Parses optional alias and optional email (token containing `@`; works for `/invite`, `/invite bob`, `/invite bob@example.com`, `/invite bob bob@example.com`).
    - Mints a single-use invite (7-day TTL), copies a clean invite message (containing `gander://invite/...` and fallback `/join gander://invite/...` command) to clipboard, prints short ID + expiry in timeline, and calls `open_mailto` if an email address was provided.
  - **`/invite list`**: lists active unexpired invites (`short_id`, `label`, remaining time).
  - **`/invite revoke <short_id>`**: revokes an unused invite immediately.
  - **`/join <gander://invite/...>`**: explicitly typed/pasted invite validates payload (rejects own `EndpointId` and malformed URIs), adds/updates contact with inviter's display name and `pending_invite_token`, switches to them, and dials immediately.
  - **`/register-handler`** & **`/unregister-handler`**: registers/unregisters OS `gander://` handler for the current executable.
- **CLI flags (`main.rs`)**:
  - `gander --invite [alias] [email]` — mints invite, prints URI, copies to clipboard, optionally opens `mailto:`.
  - `gander --join <uri>` — validates & saves contact + pending token and exits (or prints confirmation).
  - `gander --register-handler` / `gander --unregister-handler`.
  - `gander <gander://invite/...>` — positional URI entry point invoked by the OS when clicking a link in an email:
    1. Validates the URI syntax and non-self `EndpointId`.
    2. **Attempts local `control_ipc` handoff** to an already-running `gander` TUI:
       - On success, the running TUI opens `ConfirmModalState` (`"Join invite from '<name>' (<short_id>)?"` → **`[Accept & Connect]`** / **`[Cancel]`**) and fires an unfocused desktop notification `"Invite link received — confirm in gander"`.
       - Never silently adds or dials until the user explicitly confirms!
    3. **If no TUI is currently running**:
       - If attached to an interactive TTY → launches the TUI with the same `ConfirmModalState` queued immediately at startup.
       - If launched non-interactively by a GUI mail client (no TTY) → appends the validated URI to `pending_uri_invites.json` (`0o600`), fires a desktop notification `"Invite from <name> received — open gander to confirm"`, and exits cleanly; the next TUI launch drains `pending_uri_invites.json` into `ConfirmModalState` (never auto-adding silently!).

## Verification

- **Automated**:
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `cargo test --workspace`
  - Unit tests in `crates/core/tests/m1_unit.rs`:
    - `gander://invite/...` encode/decode round-trip, malformed/tampered URI rejection, version check.
    - `InviteStore`: BLAKE3 hash persistence (plaintext token absent from disk), single-use consumption, replay rejection, expiry pruning, list & revoke.
    - `control_ipc`: UDS / Named Pipe request-response round-trip on isolated profile paths.
    - `mailto:` RFC 6068 percent-encoding tests (spaces, `&`, `?`, `+`, UTF-8).
  - Loopback integration test in `crates/core/tests/m2_p2p.rs`:
    - 2-node 1-step invite test: A mints invite → B dials with `pending_invite_token` → A auto-accepts and emits `InviteRedeemed` + `SessionReady` on first connection without manual `/accept`.
    - Replay test: C attempts to reuse the same token → rejected cleanly as an ordinary unknown peer (`ContactRequest`, never `InviteRedeemed`).
  - TUI tests in `crates/tui`:
    - Incoming `ControlIpcRequest::OpenInvite` opens `ConfirmModalState` without adding the peer until **Accept & Connect** is confirmed; **Cancel** leaves contacts unchanged.
    - Queued `pending_uri_invites.json` loads into confirmation modal on TUI startup without auto-adding.
- **Manual**:
  - Run `/invite bob bob@example.com`, confirm clipboard content and pre-filled `mailto:` draft in system email client.
  - Run `gander --register-handler`, click the `gander://invite/...` link while another profile's `gander` TUI is open (and again while closed), verify the bottom confirmation modal appears both ways, confirm, and watch both profiles connect automatically in one step.
