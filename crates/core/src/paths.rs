use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

/// Resolved filesystem locations for gander's configuration, persistent data, and runtime sockets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub runtime_dir: PathBuf,
}

impl AppPaths {
    /// Resolve uniform XDG-compatible paths on both Linux and macOS:
    /// - Config: `$XDG_CONFIG_HOME/gander` or `~/.config/gander`
    /// - Data: `$XDG_DATA_HOME/gander` or `~/.local/share/gander`
    /// - Runtime: `$XDG_RUNTIME_DIR` or `/tmp`
    pub fn resolve() -> Result<Self> {
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .context("HOME environment variable is not set")?;

        let config_base = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));

        let data_base = std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local").join("share"));

        let config_dir = config_base.join("gander");
        let data_dir = data_base.join("gander");

        // On Linux, $XDG_RUNTIME_DIR is a user-owned 0o700 tmpfs directory.
        // On macOS (or headless environments without XDG_RUNTIME_DIR), place sockets inside
        // ~/.config/gander/run (0o700) rather than shared /tmp to prevent local socket squatting.
        let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|v| !v.is_empty())
            .map(|dir| PathBuf::from(dir).join("gander"))
            .unwrap_or_else(|| config_dir.join("run"));

        Ok(Self {
            config_dir,
            data_dir,
            runtime_dir,
        })
    }

    /// Construct isolated paths rooted at custom directories (useful for tests or multi-instance runs).
    pub fn from_roots(
        config_dir: impl Into<PathBuf>,
        data_dir: impl Into<PathBuf>,
        runtime_dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            config_dir: config_dir.into(),
            data_dir: data_dir.into(),
            runtime_dir: runtime_dir.into(),
        }
    }

    pub fn secret_key_path(&self) -> PathBuf {
        self.config_dir.join("secret.key")
    }

    pub fn config_toml_path(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    pub fn wayland_token_path(&self) -> PathBuf {
        self.config_dir.join("wayland_token")
    }

    pub fn history_jsonl_path(&self) -> PathBuf {
        self.data_dir.join("history.jsonl")
    }

    pub fn tui_log_path(&self) -> PathBuf {
        self.data_dir.join("gander.log")
    }

    pub fn worker_log_path(&self) -> PathBuf {
        self.data_dir.join("video-worker.log")
    }

    pub fn worker_socket_path(&self, pid: u32, seq: u64) -> PathBuf {
        self.runtime_dir.join(format!("gander-{pid}-{seq}.sock"))
    }

    /// Ensure config, data, and runtime socket directories exist with private permissions (`0o700`).
    pub fn ensure_dirs(&self) -> Result<()> {
        ensure_private_dir(&self.config_dir)?;
        ensure_private_dir(&self.data_dir)?;
        ensure_private_dir(&self.runtime_dir)?;
        Ok(())
    }
}

pub fn ensure_private_dir(dir: &Path) -> Result<()> {
    if !dir.exists() {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("failed to create directory {}", dir.display()))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o700);
        let _ = std::fs::set_permissions(dir, perms);
    }
    Ok(())
}

/// Write bytes atomically to `path` with `0o600` permissions on Unix.
pub fn write_private_file(path: &Path, contents: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }

    let tmp_path = path.with_extension("tmp");
    std::fs::write(&tmp_path, contents)
        .with_context(|| format!("failed to write temporary file {}", tmp_path.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to set 0600 permissions on {}", tmp_path.display()))?;
    }

    std::fs::rename(&tmp_path, path)
        .with_context(|| format!("failed to move {} into {}", tmp_path.display(), path.display()))?;
    Ok(())
}
