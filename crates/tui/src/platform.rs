use anyhow::{Context, Result, bail};
use std::process::Stdio;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// Extract the first HTTP(S) URL from `body`, or fall back to the full message body.
/// Returns `(target_text, is_url)`.
pub fn extract_copy_target(body: &str) -> (&str, bool) {
    for token in body.split_whitespace() {
        let trimmed_start = token.trim_start_matches(['(', '[', '<', '"', '\'']);
        if trimmed_start.starts_with("https://") || trimmed_start.starts_with("http://") {
            let url = trimmed_start.trim_end_matches(|c: char| {
                matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '>' | '"' | '\'')
            });
            if url.len() > "http://".len() {
                return (url, true);
            }
        }
    }
    (body, false)
}

/// Copy `text` into the native system clipboard (`wl-copy` on Linux, `pbcopy` on macOS).
pub async fn copy_to_clipboard(text: &str) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        pipe_to_command("pbcopy", &[], text).await
    }

    #[cfg(target_os = "linux")]
    {
        if pipe_to_command("wl-copy", &[], text).await.is_ok() {
            return Ok(());
        }
        if pipe_to_command("xclip", &["-selection", "clipboard"], text)
            .await
            .is_ok()
        {
            return Ok(());
        }
        pipe_to_command("xsel", &["--clipboard", "--input"], text)
            .await
            .context("clipboard copy failed (install `wl-copy` for Wayland)")
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = text;
        bail!("clipboard copy not supported on this platform")
    }
}

async fn pipe_to_command(program: &str, args: &[&str], input: &str) -> Result<()> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("failed to spawn `{program}`"))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input.as_bytes()).await?;
        stdin.shutdown().await?;
    }

    let status = child.wait().await?;
    if !status.success() {
        bail!("`{program}` exited with status {status}");
    }
    Ok(())
}

/// Fire-and-forget native desktop notification when the terminal is unfocused.
pub fn send_notification_async(body: &str) {
    let preview: String = body
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(160)
        .collect();

    tokio::spawn(async move {
        #[cfg(target_os = "linux")]
        {
            let _ = Command::new("notify-send")
                .args(["--app-name=gander", "gander", &preview])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }

        #[cfg(target_os = "macos")]
        {
            let escaped = preview.replace('\\', "\\\\").replace('"', "\\\"");
            let script = format!("display notification \"{escaped}\" with title \"gander\"");
            let _ = Command::new("osascript")
                .args(["-e", &script])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
    });
}

/// Format a Unix timestamp (seconds) as local `HH:MM`.
pub fn format_local_hhmm(unix_secs: u64) -> String {
    #[cfg(unix)]
    {
        let t = unix_secs as libc::time_t;
        let mut tm = std::mem::MaybeUninit::<libc::tm>::zeroed();
        // SAFETY: `localtime_r` is thread-safe and writes into our stack-allocated `tm`.
        let ptr = unsafe { libc::localtime_r(&t, tm.as_mut_ptr()) };
        if !ptr.is_null() {
            // SAFETY: `ptr` is non-null, so `tm` is initialized.
            let tm = unsafe { tm.assume_init() };
            return format!("{:02}:{:02}", tm.tm_hour, tm.tm_min);
        }
    }

    // Fallback: UTC HH:MM.
    let secs_in_day = unix_secs % 86_400;
    let h = secs_in_day / 3_600;
    let m = (secs_in_day % 3_600) / 60;
    format!("{h:02}:{m:02}")
}
