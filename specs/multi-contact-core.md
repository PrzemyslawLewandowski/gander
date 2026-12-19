# Multi-Contact Core, Storage & Concurrent P2P

- **Status**: `Implemented`
- **Related Crates**: `gander-core`, `gander-tui` (compile bridge & headless), `tests/docker`
- **Depends On**: None (Session 1 of 4 in the multi-contact roadmap)

## Problem / Challenge

`gander` currently assumes a single 1-on-1 peer throughout its core layer:
- `AppConfig` stores a single `peer_endpoint_id: Option<String>`.
- `ChatStore` appends all messages to a single `history.jsonl` file with no peer separation.
- `P2pNode` tracks a single `ActiveSession`, single dialer loop, and single `video_tx` / `TransportStatsInner`.
- `gander/1` opens `STREAM_VIDEO` immediately upon connection and starts screen sharing unilaterally via `StartShare` without recipient consent.

To support multiple contacts with live presence, background messaging, persistent blocking, and call-style screen-share acceptance, the core configuration, storage, wire protocol, and networking layers must become natively multi-peer.

## Goals / Non-Goals

- **Goals**:
  - Replace single-peer `config.toml` with a clean multi-contact schema (`display_name`, `active_contact`, `blocked_peers`, `[[contacts]]`) that drops and recreates a fresh default config if missing or invalid/incompatible.
  - Store each contact's append-only JSONL history and outbox independently under `chats/<endpoint_id>.jsonl`.
  - Bump wire protocol to `ALPN = b"gander/2"` with auth-before-video stream ordering, `PeerHello` (`caps`, `display_name`, `invite_token`), and call-style screen-share signaling (`OfferShare`, `AcceptShare`, `DeclineShare`).
  - Supervise concurrent P2P sessions for all saved contacts over a **single `iroh::Endpoint`**, with per-peer dial backoff, mDNS discovery wakeups, tie-breaking, independent video queues/stats, QUIC-level blocklist rejection, and rate-limited unknown-peer handshake peeking.
  - Provide a clean verifier hook seam on `P2pNode` so single-use invite redemption (Spec 4) plugs in without rewriting networking.
  - Update `gander --headless`, `tests/docker/driver.py`, and a minimal `crates/tui/src/app.rs` compile bridge so the entire workspace compiles and passes all tests at the end of Session 1.
- **Non-Goals**:
  - Backwards compatibility with `gander/1` wire peers, legacy `peer_endpoint_id` config migration, or legacy `history.jsonl` migration.
  - TUI multi-contact switching UI, `/to` modal, or interactive call prompt (covered in `specs/multi-contact-tui.md`).
  - Nickname/request/blocklist/remove TUI workflows (covered in `specs/contact-lifecycle.md`).
  - Single-use invite token generation, `mailto:`, or `gander://` URI handling (covered in `specs/p2p-invites-and-uri.md`).

## Proposed Design

### 1. Paths & Per-Contact Storage (`crates/core/src/paths.rs`, `storage.rs`)

- Replace `AppPaths::history_jsonl_path()` with:
  - `AppPaths::chats_dir(&self) -> PathBuf` (`<data_dir>/chats`)
  - `AppPaths::chat_history_path(&self, peer_id: EndpointId) -> PathBuf` (`<data_dir>/chats/<peer_id>.jsonl`)
- Keep `ChatStore`'s JSONL record schema (`HistoryRecord::Msg` / `HistoryRecord::Ack`) unchanged per file.
- Add helpers on `ChatStore` / `storage`:
  - `ChatStore::open_for_peer(paths: &AppPaths, peer_id: EndpointId) -> Result<Self>`
  - `delete_peer_history(paths: &AppPaths, peer_id: EndpointId) -> Result<bool>`
  - `ChatStore::last_message_ts(&self) -> Option<u64>`
  - `ChatStore::latest_preview(&self) -> Option<&str>`

### 2. Clean Multi-Contact Configuration (`crates/core/src/config.rs`)

- Redefine `AppConfig` with `#[serde(deny_unknown_fields)]`:
  ```rust
  #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
  #[serde(deny_unknown_fields)]
  pub struct ContactEntry {
      pub id: String,
      pub alias: String,
      #[serde(default)]
      pub added_at: u64,
      #[serde(default, skip_serializing_if = "Option::is_none")]
      pub pending_invite_token: Option<String>,
  }

  #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
  #[serde(deny_unknown_fields)]
  pub struct AppConfig {
      #[serde(default, skip_serializing_if = "Option::is_none")]
      pub display_name: Option<String>,
      #[serde(default, skip_serializing_if = "Option::is_none")]
      pub active_contact: Option<String>,
      #[serde(default)]
      pub blocked_peers: Vec<String>,
      #[serde(default)]
      pub contacts: Vec<ContactEntry>,
      #[serde(default)]
      pub video: VideoConfig,
  }
  ```
- **Drop-and-recreate recovery in `AppConfig::load_or_init(paths)`**:
  - If `config.toml` does not exist, write `DEFAULT_CONFIG_TEMPLATE` (`0o600`) and return `AppConfig::default()`.
  - If `config.toml` exists but fails TOML parsing (including old 1-on-1 keys such as `peer_endpoint_id` rejected by `deny_unknown_fields`), log a warning, overwrite `config.toml` atomically with `DEFAULT_CONFIG_TEMPLATE`, and return `AppConfig::default()`.
- **Contact book & alias helpers**:
  - `normalize_alias(raw: &str) -> Option<String>`: trim whitespace, disallow internal whitespace/control chars, cap length cleanly.
  - `allocate_unique_alias(&self, preferred: Option<&str>, peer_id: EndpointId) -> String`: uses `preferred` if valid or falls back to the first 8 chars of `peer_id`; deduplicates case-insensitively with `-2`, `-3`, … suffixes.
  - `add_contact(&mut self, paths, local_id, peer_id, preferred_alias, pending_invite_token) -> Result<&ContactEntry>`: rejects `peer_id == local_id` and duplicate `peer_id`, removes from `blocked_peers` if present, persists atomically.
  - `remove_contact(&mut self, paths, peer_id) -> Result<bool>`: removes entry, clears `active_contact` if matching, persists.
  - `rename_contact(&mut self, paths, peer_id, new_alias) -> Result<()>`: enforces case-insensitive uniqueness across contacts.
  - `block_peer(&mut self, paths, local_id, peer_id) -> Result<bool>` and `unblock_peer(&mut self, paths, peer_id) -> Result<bool>`.
  - `parsed_contacts(&self) -> Vec<(EndpointId, &ContactEntry)>` and `parsed_blocked_peers(&self) -> HashSet<EndpointId>`.

### 3. `gander/2` Wire Protocol (`crates/core/src/protocol.rs`, `codec.rs`)

- Bump `ALPN` to `b"gander/2"`.
- Remove `Capabilities::supports_share_tuning` (share tuning is native in `gander/2`).
- Introduce `PeerHello`:
  ```rust
  #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
  pub struct PeerHello {
      pub caps: Capabilities,
      #[serde(default, skip_serializing_if = "Option::is_none")]
      pub display_name: Option<String>,
      #[serde(default, skip_serializing_if = "Option::is_none")]
      pub invite_token: Option<String>,
  }
  ```
- Update `ControlMessage`:
  - `Hello(PeerHello)` (replaces `Capabilities`)
  - `ChatMsg { id: Uuid, ts: u64, body: String }`
  - `Ack { id: Uuid, ts: u64 }`
  - `OfferShare { codec: CodecChoice, fps: u32 }`
  - `AcceptShare`
  - `DeclineShare`
  - `StartShare { codec: CodecChoice, fps: u32, width: u32, height: u32 }`
  - `StopShare`
  - `RequestKeyframe`
  - `ShareTuning { quality: Option<QualityPreset>, fps: Option<u32> }`
- **Auth-before-video stream sequence**:
  1. Initiator opens `STREAM_CONTROL` (`0x01`) and immediately writes `ControlMessage::Hello`.
  2. Acceptor accepts `STREAM_CONTROL`, reads initiator's `ControlMessage::Hello` **before** replying.
  3. Only if authorized (existing contact or redeemed invite token) does Acceptor reply with its own `ControlMessage::Hello`.
  4. Once both `PeerHello`s succeed, Initiator opens `STREAM_VIDEO` (`0x02`) and Acceptor accepts `STREAM_VIDEO`. Unauthorized/unknown peers never receive our `PeerHello` and never open `STREAM_VIDEO`.

### 4. Concurrent Multi-Peer `P2pNode` (`crates/core/src/net.rs`)

- **Single `iroh::Endpoint` + single `MdnsAddressLookup`** supervising `HashMap<EndpointId, PeerEntry>`:
  - `PeerDialSpec { pub peer_id: EndpointId, pub invite_token: Option<String> }`
  - `P2pConfig`: `secret_key`, `peers: Vec<PeerDialSpec>`, `blocked_peers: HashSet<EndpointId>`, `display_name: Option<String>`, `local_caps`, `video_config`, `use_n0_preset`, `relay_mode`, `enable_mdns`, and an optional invite verifier callback (`Arc<dyn InviteVerifier + Send + Sync>`) defaulting to reject-all until Spec 4 wires `InviteStore`.
- **Per-peer dialer & session**:
  - Each allowed peer spawns its own lightweight dialer task with independent exponential backoff (`500ms → 10s`), woken via per-peer `Notify` on mDNS discovery for that `EndpointId` or on `connect_addr(EndpointAddr)`.
  - Each peer maintains its own `ActiveSession`, deterministic simultaneous-dial tie-breaking (`local_id.as_bytes() < remote_id.as_bytes()`), independent `Arc<TransportStatsInner>`, and independent bounded `video_tx` channel (`VIDEO_TX_QUEUE_CAP = 32`).
- **Secure `accept_task` gate**:
  1. **Blocked peer**: `remote_id` in `blocked_peers` → immediately `conn.close(VarInt::from_u32(1), b"blocked")` with zero bytes read, emit `NetEvent::BlockedAttempt(remote_id)`.
  2. **Allowed peer**: hand `(conn, false, None)` directly to the peer supervisor.
  3. **Unknown non-blocked peer**: apply per-peer rate limit, accept `STREAM_CONTROL` and read 1 bounded `ControlMessage::Hello` with a short timeout (3s), **never** writing our `PeerHello` first:
     - If `invite_token` is present and the `InviteVerifier` validates & consumes it → promote `remote_id` into `allowed_peers`, send our `PeerHello`, accept `STREAM_VIDEO`, emit `NetEvent::InviteRedeemed { peer_id, label, display_name }`, and enter `run_session` directly on the same connection!
     - Otherwise → `conn.close(VarInt::from_u32(4), b"pending-approval")` and emit `NetEvent::ContactRequest { peer_id: remote_id, display_name }`.
- **Tagged `NetEvent` variants**:
  - `ConnStateChanged { peer_id: EndpointId, state: ConnState }`
  - `SessionReady { peer_id: EndpointId, codecs: NegotiatedCodecs, display_name: Option<String> }`
  - `IncomingChat { peer_id: EndpointId, id: Uuid, ts: u64, body: String }`
  - `AckReceived { peer_id: EndpointId, id: Uuid, ts: u64 }`
  - `PeerOfferedShare { peer_id: EndpointId, codec: CodecChoice, fps: u32 }`
  - `PeerAcceptedShare { peer_id: EndpointId }`
  - `PeerDeclinedShare { peer_id: EndpointId }`
  - `PeerStartedShare { peer_id: EndpointId, codec: CodecChoice, fps: u32, width: u32, height: u32 }`
  - `PeerStoppedShare { peer_id: EndpointId }`
  - `KeyframeRequested { peer_id: EndpointId }`
  - `PeerRequestedTuning { peer_id: EndpointId, quality: Option<QualityPreset>, fps: Option<u32> }`
  - `IncomingVideoFrame { peer_id: EndpointId, frame: VideoFrame }`
  - `ContactRequest { peer_id: EndpointId, display_name: Option<String> }`
  - `InviteRedeemed { peer_id: EndpointId, label: Option<String>, display_name: Option<String> }`
  - `BlockedAttempt(EndpointId)`
  - `StatusNotice { peer_id: Option<EndpointId>, message: String }`
- **Targeted `P2pHandle` API**:
  - All outbound control/video/stats calls take `peer_id: EndpointId`: `send_chat`, `send_ack`, `send_offer_share`, `send_accept_share`, `send_decline_share`, `send_start_share`, `send_stop_share`, `send_request_keyframe`, `send_share_tuning`, `send_video_frame`, `stats(peer_id)`, `reset_stats(peer_id)`.
  - Dynamic roster mutations: `add_peer(peer_id, invite_token)`, `remove_peer(peer_id)`, `block_peer(peer_id)`, `unblock_peer(peer_id)`, `set_display_name(Option<String>)`.
  - When a peer reaches `SessionReady`, clear any one-time `invite_token` from that peer's dial spec.

### 5. Headless, Docker Harness & TUI Compile Bridge

- Update `crates/tui/src/headless.rs` and `tests/docker/driver.py` to use the new multi-contact `P2pHandle`, `ChatStore::open_for_peer`, and `gander/2` events (adding `peer_id` to JSON events and supporting `add <id> [alias]`, `to <alias|id>`, `chat <msg>`, `offer-share`, `accept-share`, `decline-share`, `outbox`, `stats`, `stream-video`).
- Update `crates/tui/src/app.rs` & `main.rs` with a clean minimal adapter routing against `active_contact` so `cargo clippy` and `cargo test --workspace` pass completely before Session 2 builds the full multi-contact TUI.

## Verification

- **Automated**:
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `cargo test --workspace`
  - Unit tests in `crates/core/tests/m1_unit.rs`:
    - Missing, malformed, and legacy `peer_endpoint_id` `config.toml` files drop and recreate a fresh default config cleanly.
    - Alias normalization, case-insensitive deduplication, self-ID rejection, duplicate-ID rejection, block/unblock persistence.
    - Per-contact `ChatStore::open_for_peer` and `delete_peer_history`.
    - `PeerHello`, `OfferShare`, `AcceptShare`, `DeclineShare` wire framing round-trips.
  - Loopback integration tests in `crates/core/tests/m2_p2p.rs`:
    - 3-node concurrent loopback test (A connected concurrently to B and C with independent chat histories, outboxes, acks, and video stats).
    - Call-style `OfferShare` → `AcceptShare` → `StartShare` + video frames, and `OfferShare` → `DeclineShare` flows.
    - Blocked peer dropped immediately at QUIC layer (`BlockedAttempt`), never reading streams.
    - Unknown peer bounded `PeerHello` peek emits `ContactRequest { peer_id, display_name }` without leaking local `PeerHello` or opening `STREAM_VIDEO`.
    - Unpaired dial backoff does not spin.
  - Docker scenarios: `./tests/docker/run_scenarios.sh` updated and passing.
