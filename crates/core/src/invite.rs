use crate::config::AppConfig;
use crate::net::{InviteVerifier, RedeemedInvite};
use crate::paths::{AppPaths, write_private_file};
use crate::storage::now_unix_secs;
use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use iroh::{EndpointId, SecretKey};
use serde::{Deserialize, Serialize};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use tracing::warn;

/// URI scheme prefix for single-use P2P invites.
pub const INVITE_URI_PREFIX: &str = "gander://invite/";

/// Default invite lifetime (7 days).
pub const DEFAULT_INVITE_TTL_SECS: u64 = 7 * 24 * 60 * 60;

/// Maximum invite URI length accepted during parsing.
const MAX_INVITE_URI_LEN: usize = 2048;

/// Wire JSON payload encoded inside `gander://invite/<base64url>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InvitePayload {
    pub v: u8,
    pub id: String,
    pub token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// Validated parsed invite extracted from a `gander://invite/...` URI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedInvite {
    pub peer_id: EndpointId,
    pub token: String,
    pub name: Option<String>,
}

/// Returns `true` if `raw` begins with the `gander://invite/` URI scheme.
pub fn is_invite_uri(raw: &str) -> bool {
    raw.trim().starts_with(INVITE_URI_PREFIX)
}

/// Encode an invite payload into a `gander://invite/<base64url>` URI.
pub fn encode_invite_uri(
    peer_id: EndpointId,
    token: &str,
    name: Option<&str>,
) -> Result<String> {
    if token.trim().is_empty() {
        bail!("invite token cannot be empty");
    }
    let payload = InvitePayload {
        v: 1,
        id: peer_id.to_string(),
        token: token.to_string(),
        name: name.and_then(AppConfig::normalize_display_name),
    };
    let json = serde_json::to_vec(&payload).context("failed to serialize invite payload")?;
    let encoded = URL_SAFE_NO_PAD.encode(json);
    Ok(format!("{INVITE_URI_PREFIX}{encoded}"))
}

/// Decode and validate a `gander://invite/<base64url>` URI.
pub fn decode_invite_uri(raw: &str) -> Result<ParsedInvite> {
    let trimmed = raw.trim();
    if trimmed.len() > MAX_INVITE_URI_LEN {
        bail!("invite URI is too long");
    }
    let Some(b64) = trimmed.strip_prefix(INVITE_URI_PREFIX) else {
        bail!("invite must start with '{INVITE_URI_PREFIX}'");
    };
    if b64.is_empty() {
        bail!("invite URI payload is empty");
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(b64)
        .context("invalid base64url in invite URI")?;
    let payload: InvitePayload =
        serde_json::from_slice(&bytes).context("invalid JSON payload in invite URI")?;
    if payload.v != 1 {
        bail!("unsupported invite version {}", payload.v);
    }
    let peer_id = EndpointId::from_str(payload.id.trim())
        .with_context(|| format!("invalid EndpointId '{}' in invite URI", payload.id))?;
    let token = payload.token.trim().to_string();
    if token.len() < 16 || token.len() > 128 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("invalid invite token format");
    }
    let name = payload
        .name
        .as_deref()
        .and_then(AppConfig::normalize_display_name);

    Ok(ParsedInvite {
        peer_id,
        token,
        name,
    })
}

/// A persisted pending single-use invite record stored in `~/.config/gander/invites.toml`.
/// Plaintext tokens are never persisted on disk — only their BLAKE3 hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingInvite {
    pub short_id: String,
    pub token_hash_hex: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub created_at: u64,
    pub expires_at: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct InvitesFile {
    #[serde(default)]
    invites: Vec<PendingInvite>,
}

/// Local store managing single-use, expiring P2P invite tokens (`0o600` TOML file).
#[derive(Debug)]
pub struct InviteStore {
    paths: AppPaths,
    invites: Vec<PendingInvite>,
}

impl InviteStore {
    /// Load `invites.toml`, creating an empty store if missing or corrupted.
    pub fn load_or_init(paths: &AppPaths) -> Result<Self> {
        paths.ensure_dirs()?;
        let path = paths.invites_toml_path();
        if !path.exists() {
            return Ok(Self {
                paths: paths.clone(),
                invites: Vec::new(),
            });
        }
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let invites = match toml::from_str::<InvitesFile>(&raw) {
            Ok(file) => file.invites,
            Err(e) => {
                warn!(
                    "invalid invites.toml at {} ({e}); resetting empty invite store",
                    path.display()
                );
                Vec::new()
            }
        };
        let mut store = Self {
            paths: paths.clone(),
            invites,
        };
        let _ = store.prune_expired(now_unix_secs());
        Ok(store)
    }

    /// Generate a new cryptographically random single-use invite token, persist its BLAKE3 hash,
    /// and return `(PendingInvite, invite_uri)`.
    pub fn create_invite(
        &mut self,
        local_id: EndpointId,
        display_name: Option<&str>,
        label: Option<&str>,
        ttl_secs: u64,
    ) -> Result<(PendingInvite, String)> {
        let now = now_unix_secs();
        self.prune_expired(now)?;

        // 128 bits of CSPRNG entropy via Ed25519 SecretKey::generate().
        let key_bytes = SecretKey::generate().to_bytes();
        let token = hex::encode(&key_bytes[..16]);
        let hash = blake3::hash(token.as_bytes());
        let hash_hex = hash.to_hex().to_string();

        let base_short = hash_hex[..6].to_string();
        let short_id = if !self
            .invites
            .iter()
            .any(|i| i.short_id.eq_ignore_ascii_case(&base_short))
        {
            base_short
        } else {
            hash_hex[..10].to_string()
        };

        let normalized_label = label.and_then(AppConfig::normalize_alias);
        let entry = PendingInvite {
            short_id,
            token_hash_hex: hash_hex,
            label: normalized_label,
            created_at: now,
            expires_at: now.saturating_add(ttl_secs),
        };
        let uri = encode_invite_uri(local_id, &token, display_name)?;
        self.invites.push(entry.clone());
        if let Err(e) = self.save() {
            self.invites.pop();
            return Err(e);
        }
        Ok((entry, uri))
    }

    /// Return all active unexpired invites after pruning expired ones.
    pub fn active_invites(&mut self, now: u64) -> Result<Vec<PendingInvite>> {
        self.prune_expired(now)?;
        Ok(self.invites.clone())
    }

    /// Revoke an active invite by its `short_id` (case-insensitive).
    pub fn revoke(&mut self, short_id: &str) -> Result<bool> {
        let q = short_id.trim();
        let prev = self.invites.clone();
        self.invites
            .retain(|i| !i.short_id.eq_ignore_ascii_case(q));
        if self.invites.len() == prev.len() {
            return Ok(false);
        }
        if let Err(e) = self.save() {
            self.invites = prev;
            return Err(e);
        }
        Ok(true)
    }

    /// Verify a presented token in constant time (via `blake3::Hash::eq`), atomically consume it
    /// on match (single-use), and persist `invites.toml`.
    pub fn verify_and_consume(&mut self, token: &str, now: u64) -> Result<Option<PendingInvite>> {
        self.prune_expired(now)?;
        let candidate = blake3::hash(token.as_bytes());
        let mut matched_idx = None;
        for (idx, invite) in self.invites.iter().enumerate() {
            if let Ok(expected) = blake3::Hash::from_hex(&invite.token_hash_hex)
                && candidate == expected
            {
                matched_idx = Some(idx);
                break;
            }
        }
        if let Some(idx) = matched_idx {
            let consumed = self.invites.remove(idx);
            if let Err(e) = self.save() {
                self.invites.insert(idx, consumed);
                return Err(e);
            }
            return Ok(Some(consumed));
        }
        Ok(None)
    }

    fn prune_expired(&mut self, now: u64) -> Result<bool> {
        let prev = self.invites.clone();
        self.invites.retain(|i| i.expires_at > now);
        if self.invites.len() != prev.len() {
            if let Err(e) = self.save() {
                self.invites = prev;
                return Err(e);
            }
            return Ok(true);
        }
        Ok(false)
    }

    fn save(&self) -> Result<()> {
        let rendered = toml::to_string_pretty(&InvitesFile {
            invites: self.invites.clone(),
        })
        .context("failed to serialize invites.toml")?;
        write_private_file(&self.paths.invites_toml_path(), rendered.as_bytes())
    }
}

/// Thread-safe handle to `InviteStore` shared between `P2pNode` (as `InviteVerifier`) and TUI.
#[derive(Debug, Clone)]
pub struct SharedInviteStore {
    inner: Arc<Mutex<InviteStore>>,
}

impl SharedInviteStore {
    pub fn new(store: InviteStore) -> Self {
        Self {
            inner: Arc::new(Mutex::new(store)),
        }
    }

    pub fn load_or_init(paths: &AppPaths) -> Result<Self> {
        Ok(Self::new(InviteStore::load_or_init(paths)?))
    }

    pub fn create_invite(
        &self,
        local_id: EndpointId,
        display_name: Option<&str>,
        label: Option<&str>,
        ttl_secs: u64,
    ) -> Result<(PendingInvite, String)> {
        self.inner
            .lock()
            .expect("invite store lock poisoned")
            .create_invite(local_id, display_name, label, ttl_secs)
    }

    pub fn active_invites(&self) -> Result<Vec<PendingInvite>> {
        self.inner
            .lock()
            .expect("invite store lock poisoned")
            .active_invites(now_unix_secs())
    }

    pub fn revoke(&self, short_id: &str) -> Result<bool> {
        self.inner
            .lock()
            .expect("invite store lock poisoned")
            .revoke(short_id)
    }
}

impl InviteVerifier for SharedInviteStore {
    fn verify_and_consume(&self, token: &str) -> Option<RedeemedInvite> {
        let mut guard = self.inner.lock().expect("invite store lock poisoned");
        match guard.verify_and_consume(token, now_unix_secs()) {
            Ok(Some(consumed)) => Some(RedeemedInvite {
                label: consumed.label,
            }),
            Ok(None) => None,
            Err(e) => {
                warn!("failed persisting consumed invite: {e}");
                None
            }
        }
    }
}

static PENDING_URI_LOCK_SEQ: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);

struct FileLockGuard {
    path: std::path::PathBuf,
    token: String,
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        if std::fs::read(&self.path).ok().as_deref() == Some(self.token.as_bytes()) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn acquire_pending_uri_lock(dir: &std::path::Path) -> Result<FileLockGuard> {
    use std::io::Write;

    let lock_path = dir.join("pending_uri_invites.lock");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&lock_path) {
            Ok(mut file) => {
                let seq =
                    PENDING_URI_LOCK_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                let token = format!("{}:{nanos}:{seq}\n", std::process::id());
                if let Err(e) = file.write_all(token.as_bytes()).and_then(|()| file.flush()) {
                    drop(file);
                    let _ = std::fs::remove_file(&lock_path);
                    return Err(e)
                        .with_context(|| format!("failed writing {}", lock_path.display()));
                }
                return Ok(FileLockGuard {
                    path: lock_path,
                    token,
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let stale = std::fs::metadata(&lock_path)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age > std::time::Duration::from_secs(10));
                if stale {
                    let _ = std::fs::remove_file(&lock_path);
                    continue;
                }
                if std::time::Instant::now() >= deadline {
                    bail!(
                        "timed out acquiring lockfile {}",
                        lock_path.display()
                    );
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("failed to acquire {}", lock_path.display()));
            }
        }
    }
}

/// Queue a validated `gander://invite/...` URI for interactive confirmation on the next TUI launch
/// (used when a GUI mail client clicks a link while no `gander` TUI is running).
pub fn queue_pending_uri_invite(paths: &AppPaths, uri: &str) -> Result<()> {
    let _ = decode_invite_uri(uri)?;
    paths.ensure_dirs()?;
    let _lock = acquire_pending_uri_lock(&paths.config_dir)?;
    let path = paths.pending_uri_invites_path();
    let mut queued: Vec<String> = if path.exists() {
        std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let trimmed = uri.trim().to_string();
    if !queued.iter().any(|u| u == &trimmed) {
        queued.push(trimmed);
    }
    let bytes = serde_json::to_vec_pretty(&queued)?;
    write_private_file(&path, &bytes)
}

/// Drain all queued `gander://invite/...` URIs from disk so the TUI can prompt the user to confirm.
///
/// Atomically renames the queue file under lock before reading so concurrent CLI URI clicks cannot
/// be lost between read and unlink.
pub fn drain_pending_uri_invites(paths: &AppPaths) -> Result<Vec<String>> {
    let path = paths.pending_uri_invites_path();
    if !path.exists() {
        return Ok(Vec::new());
    }
    paths.ensure_dirs()?;
    let draining_path = paths.config_dir.join(format!(
        "pending_uri_invites.draining.{}.{}.json",
        std::process::id(),
        now_unix_secs()
    ));
    {
        let _lock = acquire_pending_uri_lock(&paths.config_dir)?;
        match std::fs::rename(&path, &draining_path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => {
                return Err(e).with_context(|| {
                    format!(
                        "failed to atomically claim {} for draining",
                        path.display()
                    )
                });
            }
        }
    }
    let raw = std::fs::read_to_string(&draining_path)
        .with_context(|| format!("failed to read {}", draining_path.display()))?;
    match serde_json::from_str::<Vec<String>>(&raw) {
        Ok(queued) => {
            let _ = std::fs::remove_file(&draining_path);
            Ok(queued)
        }
        Err(e) => {
            let corrupt_path = paths
                .config_dir
                .join(format!("pending_uri_invites.corrupt.{}.json", now_unix_secs()));
            let _ = std::fs::rename(&draining_path, &corrupt_path);
            warn!(
                "corrupt pending_uri_invites.json ({e}); preserved at {}",
                corrupt_path.display()
            );
            Ok(Vec::new())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_lock_guard_drop_does_not_unlink_replaced_lockfile() {
        let tmp = tempfile::TempDir::new().unwrap();
        let guard1 = acquire_pending_uri_lock(tmp.path()).unwrap();
        let lock_path = guard1.path.clone();

        // Simulate stale lockfile eviction by another live process.
        std::fs::remove_file(&lock_path).unwrap();
        let guard2 = acquire_pending_uri_lock(tmp.path()).unwrap();
        let expected_token = guard2.token.clone();

        // Dropping the superseded guard must NOT delete guard2's active lockfile.
        drop(guard1);
        assert!(lock_path.exists());
        assert_eq!(std::fs::read_to_string(&lock_path).unwrap(), expected_token);

        drop(guard2);
        assert!(!lock_path.exists());
    }
}
