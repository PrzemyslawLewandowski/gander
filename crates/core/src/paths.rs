use anyhow::{Context, Result};
use iroh::EndpointId;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Resolved filesystem locations for gander's configuration, persistent data, and runtime sockets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub runtime_dir: PathBuf,
}

impl AppPaths {
    /// Resolve platform-appropriate paths for config, persistent data, and runtime IPC:
    /// - Linux / macOS: `$XDG_CONFIG_HOME/gander` (`~/.config/gander`),
    ///   `$XDG_DATA_HOME/gander` (`~/.local/share/gander`),
    ///   `$XDG_RUNTIME_DIR/gander` (`~/.config/gander/run`)
    /// - Windows: `%APPDATA%\gander`, `%LOCALAPPDATA%\gander`, and `%LOCALAPPDATA%\gander\run`
    ///   (while still honoring `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, and `XDG_RUNTIME_DIR` overrides)
    pub fn resolve() -> Result<Self> {
        #[cfg(target_os = "windows")]
        {
            let env_path = |key: &str| {
                std::env::var_os(key)
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
            };

            let user_profile = env_path("USERPROFILE").or_else(|| env_path("HOME"));

            let config_base = env_path("XDG_CONFIG_HOME")
                .or_else(|| env_path("APPDATA"))
                .or_else(|| {
                    user_profile
                        .as_ref()
                        .map(|p| p.join("AppData").join("Roaming"))
                })
                .context(
                    "neither XDG_CONFIG_HOME, APPDATA, nor USERPROFILE environment variable is set",
                )?;

            let data_base = env_path("XDG_DATA_HOME")
                .or_else(|| env_path("LOCALAPPDATA"))
                .or_else(|| {
                    user_profile
                        .as_ref()
                        .map(|p| p.join("AppData").join("Local"))
                })
                .context(
                    "neither XDG_DATA_HOME, LOCALAPPDATA, nor USERPROFILE environment variable is set",
                )?;

            let config_dir = config_base.join("gander");
            let data_dir = data_base.join("gander");
            let runtime_dir = env_path("XDG_RUNTIME_DIR")
                .map(|dir| dir.join("gander"))
                .unwrap_or_else(|| data_dir.join("run"));

            Ok(Self {
                config_dir,
                data_dir,
                runtime_dir,
            })
        }

        #[cfg(not(target_os = "windows"))]
        {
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

    pub fn invites_toml_path(&self) -> PathBuf {
        self.config_dir.join("invites.toml")
    }

    pub fn pending_uri_invites_path(&self) -> PathBuf {
        self.config_dir.join("pending_uri_invites.json")
    }

    pub fn wayland_token_path(&self) -> PathBuf {
        self.config_dir.join("wayland_token")
    }

    /// Local single-instance control IPC endpoint used to forward `gander://` URI clicks
    /// to an already-running TUI instance.
    pub fn control_socket_path(&self) -> PathBuf {
        #[cfg(target_os = "windows")]
        {
            let hash = blake3::hash(self.config_dir.to_string_lossy().as_bytes());
            let short = &hash.to_hex()[..12];
            PathBuf::from(format!(r"\\.\pipe\gander-control-{short}"))
        }
        #[cfg(not(target_os = "windows"))]
        {
            self.runtime_dir.join("control.sock")
        }
    }

    pub fn chats_dir(&self) -> PathBuf {
        self.data_dir.join("chats")
    }

    pub fn chat_history_path(&self, peer_id: EndpointId) -> PathBuf {
        self.chats_dir().join(format!("{peer_id}.jsonl"))
    }

    pub fn tui_log_path(&self) -> PathBuf {
        self.data_dir.join("gander.log")
    }

    pub fn worker_log_path(&self) -> PathBuf {
        self.data_dir.join("video-worker.log")
    }

    /// Return the IPC endpoint path for the ephemeral video worker:
    /// a Unix Domain Socket path on Unix, or a Windows Named Pipe path (`\\.\pipe\...`) on Windows.
    pub fn worker_socket_path(&self, pid: u32, seq: u64) -> PathBuf {
        #[cfg(target_os = "windows")]
        {
            PathBuf::from(format!(r"\\.\pipe\gander-{pid}-{seq}"))
        }
        #[cfg(not(target_os = "windows"))]
        {
            self.runtime_dir.join(format!("gander-{pid}-{seq}.sock"))
        }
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
///
/// Uses a unique sibling temp file opened with `create_new(true)` (and `0o600` mode at creation
/// on Unix) to prevent symlink following, pre-`chmod` permission windows, and concurrent `.tmp`
/// path collisions.
pub fn write_private_file(path: &Path, contents: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }

    let pid = std::process::id();
    let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let base_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("gander");
    let tmp_path = path.with_file_name(format!(".{base_name}.tmp.{pid}.{seq}"));

    let mut open_opts = std::fs::OpenOptions::new();
    open_opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_opts.mode(0o600);
    }

    let mut file = open_opts
        .open(&tmp_path)
        .with_context(|| format!("failed to create temporary file {}", tmp_path.display()))?;
    if let Err(e) = file.write_all(contents).and_then(|()| file.flush()) {
        drop(file);
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e)
            .with_context(|| format!("failed to write temporary file {}", tmp_path.display()));
    }
    drop(file);

    #[cfg(windows)]
    {
        // On Windows, `std::fs::rename` fails if the destination exists. Move the existing file
        // to a backup sibling first so we can restore it if the final rename fails.
        if path.exists() {
            let bak_path = path.with_file_name(format!(".{base_name}.bak.{pid}.{seq}"));
            let _ = std::fs::remove_file(&bak_path);
            if let Err(e) = std::fs::rename(path, &bak_path) {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(e).with_context(|| {
                    format!(
                        "failed to stage existing {} before atomic replace",
                        path.display()
                    )
                });
            }
            if let Err(e) = std::fs::rename(&tmp_path, path) {
                let _ = std::fs::rename(&bak_path, path);
                let _ = std::fs::remove_file(&tmp_path);
                return Err(e).with_context(|| {
                    format!("failed to move {} into {}", tmp_path.display(), path.display())
                });
            }
            let _ = std::fs::remove_file(&bak_path);
            return Ok(());
        }
    }

    if let Err(e) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e).with_context(|| {
            format!("failed to move {} into {}", tmp_path.display(), path.display())
        });
    }
    Ok(())
}
