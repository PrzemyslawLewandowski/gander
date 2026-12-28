use crate::paths::{AppPaths, write_private_file};
use crate::storage::now_unix_secs;
use anyhow::{Context, Result, bail};
use iroh::{EndpointId, SecretKey};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::str::FromStr;
use tracing::warn;

/// Maximum character length for a local contact alias or self-advertised display name.
pub const MAX_ALIAS_LEN: usize = 32;

/// Optional codec override for testing or benchmarking specific HW/SW paths.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ForceCodec {
    #[default]
    Auto,
    Av1,
    Hevc,
    H264,
    H264Sw,
}

/// Video encoding and software-fallback configuration stored under `[video]` in `config.toml`.
/// Bitrate is computed automatically from negotiated capture resolution, framerate, codec, and
/// connection path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VideoConfig {
    /// Target framerate for hardware encoding (default: 30; adjustable per-session via `/fps`).
    pub fps: u32,
    /// Allow falling back to CPU H.264 encoding/decoding when no common HW codec is available.
    pub allow_sw_fallback: bool,
    /// Capped framerate in software fallback mode to conserve CPU.
    pub sw_fps: u32,
    /// Maximum vertical resolution in software fallback mode (e.g., 1080p).
    pub sw_max_height: u32,
    /// Maximum encoder CPU threads in software fallback mode.
    pub sw_threads: u32,
    /// Software decoder CPU threads (`0` = auto: half of logical cores, clamped to 4..=8).
    pub sw_decode_threads: u32,
    /// Optional codec override (`"auto"`, `"av1"`, `"hevc"`, `"h264"`, `"h264-sw"`).
    pub force_codec: ForceCodec,
}

impl Default for VideoConfig {
    fn default() -> Self {
        Self {
            fps: 30,
            allow_sw_fallback: true,
            sw_fps: 24,
            sw_max_height: 1080,
            sw_threads: 2,
            sw_decode_threads: 0,
            force_codec: ForceCodec::Auto,
        }
    }
}

impl VideoConfig {
    pub fn effective_sw_decode_threads(&self) -> u32 {
        let cores = std::thread::available_parallelism()
            .map(|n| n.get() as u32)
            .unwrap_or(4);
        resolve_sw_decode_threads(self.sw_decode_threads, cores)
    }
}

/// Resolve software decoder thread count from config (`0` = auto: half logical cores, 4..=8).
pub fn resolve_sw_decode_threads(configured: u32, logical_cores: u32) -> u32 {
    if configured > 0 {
        return configured;
    }
    let cores = logical_cores.max(1);
    (cores / 2).max(4).min(cores).clamp(1, 8)
}

/// A saved P2P contact entry in `config.toml`.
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

/// Configured TUI color theme persisted under `[tui]` in `config.toml`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ThemeName {
    /// Automatically choose `nordic-dark` on truecolor terminals and `ansi` otherwise.
    #[default]
    Auto,
    NordicDark,
    NordicLight,
    Ansi,
    HighContrast,
}

impl ThemeName {
    pub const ALL: &'static [ThemeName] = &[
        ThemeName::Auto,
        ThemeName::NordicDark,
        ThemeName::NordicLight,
        ThemeName::Ansi,
        ThemeName::HighContrast,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ThemeName::Auto => "auto",
            ThemeName::NordicDark => "nordic-dark",
            ThemeName::NordicLight => "nordic-light",
            ThemeName::Ansi => "ansi",
            ThemeName::HighContrast => "high-contrast",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            ThemeName::Auto => "nordic-dark on truecolor terminals, ansi fallback otherwise",
            ThemeName::NordicDark => "curated low-glare dark RGB palette",
            ThemeName::NordicLight => "high-readability light RGB palette",
            ThemeName::Ansi => "16-color native palette (inherits your terminal theme)",
            ThemeName::HighContrast => "maximum contrast with bold focus cues",
        }
    }
}

impl std::fmt::Display for ThemeName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ThemeName {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" | "default" => Ok(ThemeName::Auto),
            "nordic-dark" | "dark" | "nordic" => Ok(ThemeName::NordicDark),
            "nordic-light" | "light" => Ok(ThemeName::NordicLight),
            "ansi" | "ansi16" | "16" => Ok(ThemeName::Ansi),
            "high-contrast" | "hc" | "contrast" => Ok(ThemeName::HighContrast),
            other => bail!(
                "invalid theme '{other}' (expected auto, nordic-dark, nordic-light, ansi, or high-contrast)"
            ),
        }
    }
}

/// TUI appearance and ergonomics settings stored under `[tui]` in `config.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TuiConfig {
    /// Active color theme (`"auto"`, `"nordic-dark"`, `"nordic-light"`, `"ansi"`, `"high-contrast"`).
    pub theme: ThemeName,
    /// Show rolling 1s TX/RX bitrate inside the top status bar media badge while sharing/viewing.
    pub show_live_bitrate: bool,
}

/// User configuration persisted in `~/.config/gander/config.toml`.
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
    #[serde(default)]
    pub tui: TuiConfig,
}

const DEFAULT_CONFIG_TEMPLATE: &str = r#"# gander configuration (~/.config/gander/config.toml)
# Optional display name advertised to peers during handshake:
# display_name = ""
# active_contact = ""
blocked_peers = []
contacts = []

[video]
# Bitrate scales automatically with capture resolution, framerate, codec, and connection path.
fps = 30
allow_sw_fallback = true
sw_fps = 24
sw_max_height = 1080
sw_threads = 2
# 0 = auto (half logical cores, 4..=8)
sw_decode_threads = 0
force_codec = "auto"

[tui]
# auto (nordic-dark on truecolor, ansi fallback) | nordic-dark | nordic-light | ansi | high-contrast
theme = "auto"
show_live_bitrate = false
"#;

impl AppConfig {
    /// Load `config.toml`, creating a fresh default template if missing or incompatible/invalid.
    pub fn load_or_init(paths: &AppPaths) -> Result<Self> {
        paths.ensure_dirs()?;
        let path = paths.config_toml_path();
        if !path.exists() {
            write_private_file(&path, DEFAULT_CONFIG_TEMPLATE.as_bytes())?;
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        match toml::from_str::<Self>(&raw) {
            Ok(cfg) => Ok(cfg),
            Err(e) => {
                let backup_path = backup_invalid_config(&path, raw.as_bytes());
                match backup_path {
                    Ok(bak) => warn!(
                        "incompatible or invalid config.toml at {} ({e}); backed up to {} and recreating default config",
                        path.display(),
                        bak.display()
                    ),
                    Err(bak_err) => warn!(
                        "incompatible or invalid config.toml at {} ({e}); failed creating backup ({bak_err}); recreating default config",
                        path.display()
                    ),
                }
                write_private_file(&path, DEFAULT_CONFIG_TEMPLATE.as_bytes())?;
                Ok(Self::default())
            }
        }
    }

    /// Normalize a contact alias: trim outer whitespace, reject empty/internal whitespace/control
    /// characters, and cap length to `MAX_ALIAS_LEN`.
    pub fn normalize_alias(raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
        {
            return None;
        }
        let capped: String = trimmed.chars().take(MAX_ALIAS_LEN).collect();
        if capped.is_empty() {
            None
        } else {
            Some(capped)
        }
    }

    /// Normalize a self-advertised display name (allows spaces, rejects control characters).
    pub fn normalize_display_name(raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
            return None;
        }
        let capped: String = trimmed.chars().take(MAX_ALIAS_LEN).collect();
        if capped.is_empty() {
            None
        } else {
            Some(capped)
        }
    }

    /// Short 8-character prefix of an `EndpointId`, used as fallback alias.
    pub fn short_id_prefix(peer_id: EndpointId) -> String {
        peer_id.to_string().chars().take(8).collect()
    }

    /// Allocate a case-insensitively unique alias from `preferred` (or fallback short ID).
    pub fn allocate_unique_alias(&self, preferred: Option<&str>, peer_id: EndpointId) -> String {
        let base = preferred
            .and_then(Self::normalize_alias)
            .unwrap_or_else(|| Self::short_id_prefix(peer_id));
        if !self
            .contacts
            .iter()
            .any(|c| c.alias.eq_ignore_ascii_case(&base))
        {
            return base;
        }
        let mut suffix = 2u32;
        loop {
            let suffix_str = format!("-{suffix}");
            let prefix_cap = MAX_ALIAS_LEN.saturating_sub(suffix_str.chars().count());
            let prefix: String = base.chars().take(prefix_cap).collect();
            let candidate = format!("{prefix}{suffix_str}");
            if !self
                .contacts
                .iter()
                .any(|c| c.alias.eq_ignore_ascii_case(&candidate))
            {
                return candidate;
            }
            suffix += 1;
        }
    }

    /// Return all saved contacts with valid `EndpointId`s.
    pub fn parsed_contacts(&self) -> Vec<(EndpointId, &ContactEntry)> {
        self.contacts
            .iter()
            .filter_map(|entry| match EndpointId::from_str(entry.id.trim()) {
                Ok(id) => Some((id, entry)),
                Err(e) => {
                    warn!("ignoring invalid contact EndpointId '{}': {e}", entry.id);
                    None
                }
            })
            .collect()
    }

    /// Return all permanently blocked `EndpointId`s.
    pub fn parsed_blocked_peers(&self) -> HashSet<EndpointId> {
        self.blocked_peers
            .iter()
            .filter_map(|raw| match EndpointId::from_str(raw.trim()) {
                Ok(id) => Some(id),
                Err(e) => {
                    warn!("ignoring invalid blocked peer EndpointId '{raw}': {e}");
                    None
                }
            })
            .collect()
    }

    /// Return the configured `active_contact` if it parses cleanly and exists in `contacts`.
    pub fn active_contact_id(&self) -> Option<EndpointId> {
        let raw = self.active_contact.as_deref()?.trim();
        let id = EndpointId::from_str(raw).ok()?;
        self.find_contact(id).map(|_| id)
    }

    /// Look up a saved contact by `EndpointId`.
    pub fn find_contact(&self, peer_id: EndpointId) -> Option<&ContactEntry> {
        self.contacts
            .iter()
            .find(|c| matches_endpoint_id(&c.id, peer_id))
    }

    /// Look up a saved contact by exact case-insensitive alias.
    pub fn find_contact_by_alias(&self, alias: &str) -> Option<(EndpointId, &ContactEntry)> {
        let query = alias.trim();
        if query.is_empty() {
            return None;
        }
        self.parsed_contacts()
            .into_iter()
            .find(|(_, entry)| entry.alias.eq_ignore_ascii_case(query))
    }

    /// Resolve a user query as either an exact `EndpointId` (present in contacts) or case-insensitive alias.
    pub fn resolve_contact(&self, query: &str) -> Option<EndpointId> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Ok(id) = EndpointId::from_str(trimmed)
            && self.find_contact(id).is_some()
        {
            return Some(id);
        }
        self.find_contact_by_alias(trimmed).map(|(id, _)| id)
    }

    /// Add a new contact, rejecting self-ID and duplicate `EndpointId`s, and persist `config.toml`.
    pub fn add_contact(
        &mut self,
        paths: &AppPaths,
        local_id: EndpointId,
        peer_id: EndpointId,
        preferred_alias: Option<&str>,
        pending_invite_token: Option<String>,
    ) -> Result<ContactEntry> {
        if peer_id == local_id {
            bail!("cannot add your own EndpointId as a contact");
        }
        if self.find_contact(peer_id).is_some() {
            bail!("contact {peer_id} is already in your contact list");
        }

        let snapshot = self.clone();
        let id_str = peer_id.to_string();
        self.blocked_peers
            .retain(|b| !matches_endpoint_id(b, peer_id));

        let alias = self.allocate_unique_alias(preferred_alias, peer_id);
        let entry = ContactEntry {
            id: id_str.clone(),
            alias,
            added_at: now_unix_secs(),
            pending_invite_token,
        };
        self.contacts.push(entry.clone());
        if self.active_contact.is_none() {
            self.active_contact = Some(id_str);
        }
        self.save_or_rollback(paths, snapshot)?;
        Ok(entry)
    }

    /// Set or clear `pending_invite_token` on an existing contact and persist `config.toml`.
    pub fn set_pending_invite_token(
        &mut self,
        paths: &AppPaths,
        peer_id: EndpointId,
        token: Option<String>,
    ) -> Result<bool> {
        let Some(idx) = self
            .contacts
            .iter()
            .position(|c| matches_endpoint_id(&c.id, peer_id))
        else {
            return Ok(false);
        };
        if self.contacts[idx].pending_invite_token == token {
            return Ok(false);
        }
        let snapshot = self.clone();
        self.contacts[idx].pending_invite_token = token;
        self.save_or_rollback(paths, snapshot)?;
        Ok(true)
    }

    /// Clear `pending_invite_token` on a contact once the initial session succeeds.
    pub fn clear_pending_invite_token(
        &mut self,
        paths: &AppPaths,
        peer_id: EndpointId,
    ) -> Result<bool> {
        self.set_pending_invite_token(paths, peer_id, None)
    }

    /// Remove a contact from `config.toml`. Returns `true` if a contact was removed.
    pub fn remove_contact(&mut self, paths: &AppPaths, peer_id: EndpointId) -> Result<bool> {
        let snapshot = self.clone();
        let before = self.contacts.len();
        self.contacts.retain(|c| !matches_endpoint_id(&c.id, peer_id));
        if self.contacts.len() == before {
            return Ok(false);
        }
        if self
            .active_contact
            .as_deref()
            .is_some_and(|raw| matches_endpoint_id(raw, peer_id))
        {
            self.active_contact = self.contacts.first().map(|c| c.id.clone());
        }
        self.save_or_rollback(paths, snapshot)?;
        Ok(true)
    }

    /// Rename a contact, enforcing case-insensitive uniqueness across all contacts.
    pub fn rename_contact(
        &mut self,
        paths: &AppPaths,
        peer_id: EndpointId,
        new_alias: &str,
    ) -> Result<String> {
        let normalized = Self::normalize_alias(new_alias)
            .context("invalid alias: must be non-empty without whitespace or control characters")?;
        if !self
            .contacts
            .iter()
            .any(|c| matches_endpoint_id(&c.id, peer_id))
        {
            bail!("contact {peer_id} not found");
        }
        if self.contacts.iter().any(|c| {
            !matches_endpoint_id(&c.id, peer_id) && c.alias.eq_ignore_ascii_case(&normalized)
        }) {
            bail!("alias '{normalized}' is already used by another contact");
        }
        let snapshot = self.clone();
        if let Some(entry) = self
            .contacts
            .iter_mut()
            .find(|c| matches_endpoint_id(&c.id, peer_id))
        {
            entry.alias = normalized.clone();
        }
        self.save_or_rollback(paths, snapshot)?;
        Ok(normalized)
    }

    /// Persist the currently active contact selection.
    pub fn set_active_contact(
        &mut self,
        paths: &AppPaths,
        peer_id: Option<EndpointId>,
    ) -> Result<()> {
        let snapshot = self.clone();
        self.active_contact = peer_id.map(|id| id.to_string());
        self.save_or_rollback(paths, snapshot)
    }

    /// Persist the optional local display name advertised in `PeerHello`.
    pub fn set_display_name(
        &mut self,
        paths: &AppPaths,
        display_name: Option<&str>,
    ) -> Result<Option<String>> {
        let normalized = match display_name {
            None => None,
            Some(raw) => Some(
                Self::normalize_display_name(raw)
                    .context("invalid display name: must be non-empty without control characters")?,
            ),
        };
        let snapshot = self.clone();
        self.display_name = normalized.clone();
        self.save_or_rollback(paths, snapshot)?;
        Ok(normalized)
    }

    /// Permanently block a peer, removing them from `contacts` if present.
    pub fn block_peer(
        &mut self,
        paths: &AppPaths,
        local_id: EndpointId,
        peer_id: EndpointId,
    ) -> Result<bool> {
        if peer_id == local_id {
            bail!("cannot block your own EndpointId");
        }
        let snapshot = self.clone();
        let target = peer_id.to_string();
        let removed_contact = {
            let before = self.contacts.len();
            self.contacts.retain(|c| !matches_endpoint_id(&c.id, peer_id));
            self.contacts.len() != before
        };
        if self
            .active_contact
            .as_deref()
            .is_some_and(|raw| matches_endpoint_id(raw, peer_id))
        {
            self.active_contact = self.contacts.first().map(|c| c.id.clone());
        }
        let already_blocked = self
            .blocked_peers
            .iter()
            .any(|b| matches_endpoint_id(b, peer_id));
        if !already_blocked {
            self.blocked_peers.push(target);
        }
        if !already_blocked || removed_contact {
            self.save_or_rollback(paths, snapshot)?;
        }
        Ok(!already_blocked)
    }

    /// Remove a peer from the permanent blocklist.
    pub fn unblock_peer(&mut self, paths: &AppPaths, peer_id: EndpointId) -> Result<bool> {
        let snapshot = self.clone();
        let before = self.blocked_peers.len();
        self.blocked_peers
            .retain(|b| !matches_endpoint_id(b, peer_id));
        if self.blocked_peers.len() == before {
            return Ok(false);
        }
        self.save_or_rollback(paths, snapshot)?;
        Ok(true)
    }

    fn save_or_rollback(&mut self, paths: &AppPaths, snapshot: Self) -> Result<()> {
        if let Err(e) = self.save(paths) {
            *self = snapshot;
            return Err(e);
        }
        Ok(())
    }

    /// Save configuration atomically to `config.toml`.
    pub fn save(&self, paths: &AppPaths) -> Result<()> {
        paths.ensure_dirs()?;
        let rendered = toml::to_string_pretty(self).context("failed to serialize AppConfig")?;
        write_private_file(&paths.config_toml_path(), rendered.as_bytes())
    }
}

fn matches_endpoint_id(raw: &str, target: EndpointId) -> bool {
    EndpointId::from_str(raw.trim()).ok() == Some(target)
}

fn backup_invalid_config(config_path: &std::path::Path, raw_bytes: &[u8]) -> Result<std::path::PathBuf> {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut candidate = config_path.with_file_name(format!("config.toml.bak.{ts}"));
    let mut suffix = 2u32;
    while candidate.exists() {
        candidate = config_path.with_file_name(format!("config.toml.bak.{ts}-{suffix}"));
        suffix += 1;
    }
    write_private_file(&candidate, raw_bytes)?;
    Ok(candidate)
}

/// Load the local Ed25519 `SecretKey` from `~/.config/gander/secret.key`, or generate and persist
/// a new one (`0o600`) on first run. Accepts either 64-char hex or raw 32-byte key files.
pub fn load_or_create_secret_key(paths: &AppPaths) -> Result<SecretKey> {
    paths.ensure_dirs()?;
    let path = paths.secret_key_path();

    if path.exists() {
        let bytes = std::fs::read(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        if bytes.len() == 32 {
            let arr: [u8; 32] = bytes.try_into().expect("checked length 32");
            return Ok(SecretKey::from_bytes(&arr));
        }
        let text = std::str::from_utf8(&bytes)
            .with_context(|| {
                format!(
                    "{} is neither 32 raw bytes nor valid UTF-8 hex",
                    path.display()
                )
            })?
            .trim();
        let decoded = hex::decode(text)
            .with_context(|| format!("invalid hex in {}", path.display()))?;
        if decoded.len() != 32 {
            bail!(
                "invalid secret key length in {}: expected 32 bytes, got {}",
                path.display(),
                decoded.len()
            );
        }
        let arr: [u8; 32] = decoded.try_into().expect("checked length 32");
        return Ok(SecretKey::from_bytes(&arr));
    }

    let key = SecretKey::generate();
    let encoded = format!("{}\n", hex::encode(key.to_bytes()));
    write_private_file(&path, encoded.as_bytes())?;
    Ok(key)
}
