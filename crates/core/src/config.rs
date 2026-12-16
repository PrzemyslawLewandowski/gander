use crate::paths::{AppPaths, write_private_file};
use anyhow::{Context, Result, bail};
use iroh::{EndpointId, SecretKey};
use serde::{Deserialize, Serialize};
use std::str::FromStr;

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
/// connection path (legacy `bitrate_kbps` / `sw_bitrate_kbps` keys in existing configs are ignored).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoConfig {
    /// Target framerate for hardware encoding (default: 30; adjustable per-session via `/fps`).
    pub fps: u32,
    /// Allow falling back to CPU H.264 encoding/decoding when no common HW codec is available.
    pub allow_sw_fallback: bool,
    /// Capped framerate in software fallback mode to conserve CPU.
    pub sw_fps: u32,
    /// Maximum vertical resolution in software fallback mode (e.g., 1080p).
    pub sw_max_height: u32,
    /// Maximum encoder/decoder CPU threads in software fallback mode.
    pub sw_threads: u32,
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
            force_codec: ForceCodec::Auto,
        }
    }
}

/// User configuration persisted in `~/.config/gander/config.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_endpoint_id: Option<String>,
    #[serde(default)]
    pub video: VideoConfig,
}

const DEFAULT_CONFIG_TEMPLATE: &str = r#"# gander configuration (~/.config/gander/config.toml)
# Set your 1-on-1 peer's EndpointId (run `gander --id` on the other machine,
# or run `gander --add-peer <id>` / type `/add-peer <id>` inside gander):
# peer_endpoint_id = ""

[video]
# Bitrate scales automatically with capture resolution, framerate, codec, and connection path.
fps = 30
allow_sw_fallback = true
sw_fps = 24
sw_max_height = 1080
sw_threads = 2
force_codec = "auto"
"#;

impl AppConfig {
    /// Load `config.toml`, creating a default commented template if it does not yet exist.
    pub fn load_or_init(paths: &AppPaths) -> Result<Self> {
        paths.ensure_dirs()?;
        let path = paths.config_toml_path();
        if !path.exists() {
            write_private_file(&path, DEFAULT_CONFIG_TEMPLATE.as_bytes())?;
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let cfg: Self = toml::from_str(&raw)
            .with_context(|| format!("failed to parse TOML in {}", path.display()))?;
        Ok(cfg)
    }

    /// Parse the configured `peer_endpoint_id` if set and non-empty.
    pub fn peer_id(&self) -> Result<Option<EndpointId>> {
        match self.peer_endpoint_id.as_deref().map(str::trim) {
            None | Some("") => Ok(None),
            Some(s) => {
                let id = EndpointId::from_str(s)
                    .with_context(|| format!("invalid peer_endpoint_id in config.toml: '{s}'"))?;
                Ok(Some(id))
            }
        }
    }

    /// Validate, update, and persist `peer_endpoint_id` to `config.toml`.
    pub fn set_peer_id(&mut self, paths: &AppPaths, peer_id: EndpointId) -> Result<()> {
        self.peer_endpoint_id = Some(peer_id.to_string());
        self.save(paths)
    }

    /// Save configuration atomically to `config.toml`.
    pub fn save(&self, paths: &AppPaths) -> Result<()> {
        paths.ensure_dirs()?;
        let rendered = toml::to_string_pretty(self).context("failed to serialize AppConfig")?;
        write_private_file(&paths.config_toml_path(), rendered.as_bytes())
    }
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
            .with_context(|| format!("{} is neither 32 raw bytes nor valid UTF-8 hex", path.display()))?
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
