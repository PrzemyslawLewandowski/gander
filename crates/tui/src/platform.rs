use anyhow::{Context, Result, bail};
use std::process::Stdio;
#[cfg(any(target_os = "linux", target_os = "macos"))]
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

/// Copy `text` into the native system clipboard (`wl-copy` on Linux, `pbcopy` on macOS,
/// Win32 clipboard API on Windows).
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

    #[cfg(target_os = "windows")]
    {
        let owned = text.to_owned();
        tokio::task::spawn_blocking(move || copy_to_windows_clipboard(&owned))
            .await
            .context("clipboard task panicked")?
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = text;
        bail!("clipboard copy not supported on this platform")
    }
}

#[cfg(target_os = "windows")]
fn copy_to_windows_clipboard(text: &str) -> Result<()> {
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{
        GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock,
    };

    const CF_UNICODETEXT: u32 = 13;

    let utf16: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let byte_len = utf16.len() * std::mem::size_of::<u16>();

    // SAFETY: Standard Win32 clipboard ownership sequence with null-terminated UTF-16 buffer.
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            bail!("Win32 OpenClipboard failed");
        }
        let result = (|| -> Result<()> {
            if EmptyClipboard() == 0 {
                bail!("Win32 EmptyClipboard failed");
            }
            let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len);
            if hmem.is_null() {
                bail!("Win32 GlobalAlloc failed");
            }
            let ptr = GlobalLock(hmem);
            if ptr.is_null() {
                GlobalFree(hmem);
                bail!("Win32 GlobalLock failed");
            }
            std::ptr::copy_nonoverlapping(utf16.as_ptr(), ptr.cast::<u16>(), utf16.len());
            GlobalUnlock(hmem);

            if SetClipboardData(CF_UNICODETEXT, hmem).is_null() {
                GlobalFree(hmem);
                bail!("Win32 SetClipboardData failed");
            }
            Ok(())
        })();
        CloseClipboard();
        result
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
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
pub fn send_notification_async(title: &str, body: &str) {
    let clean_title: String = title
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(80)
        .collect();
    let preview: String = body
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(160)
        .collect();

    tokio::spawn(async move {
        #[cfg(target_os = "linux")]
        {
            let _ = Command::new("notify-send")
                .args(["--app-name=gander", &clean_title, &preview])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }

        #[cfg(target_os = "macos")]
        {
            let esc_body = preview.replace('\\', "\\\\").replace('"', "\\\"");
            let esc_title = clean_title.replace('\\', "\\\\").replace('"', "\\\"");
            let script =
                format!("display notification \"{esc_body}\" with title \"{esc_title}\"");
            let _ = Command::new("osascript")
                .args(["-e", &script])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }

        #[cfg(target_os = "windows")]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let escape_xml = |s: &str| {
                s.replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;")
                    .replace('"', "&quot;")
                    .replace('\'', "&apos;")
            };
            let title_escaped = escape_xml(&clean_title);
            let xml_escaped = escape_xml(&preview);
            // PowerShell single-quoted string literal: only single quotes need doubling,
            // and `&apos;` contains none, keeping the payload safe from shell interpolation.
            let ps_script = format!(
                "[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] > $null; \
                 [Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime] > $null; \
                 $xml = New-Object Windows.Data.Xml.Dom.XmlDocument; \
                 $xml.LoadXml('<toast><visual><binding template=\"ToastText02\"><text id=\"1\">{title_escaped}</text><text id=\"2\">{xml_escaped}</text></binding></visual></toast>'); \
                 $toast = [Windows.UI.Notifications.ToastNotification]::new($xml); \
                 [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('{{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}}\\WindowsPowerShell\\v1.0\\powershell.exe').Show($toast)"
            );
            let _ = Command::new("powershell.exe")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-WindowStyle",
                    "Hidden",
                    "-Command",
                    &ps_script,
                ])
                .creation_flags(CREATE_NO_WINDOW)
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

    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
        use windows_sys::Win32::System::Time::{
            FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime,
        };

        const WINDOWS_EPOCH_DIFF_100NS: u64 = 116_444_736_000_000_000;
        if let Some(ticks) = unix_secs
            .checked_mul(10_000_000)
            .and_then(|v| v.checked_add(WINDOWS_EPOCH_DIFF_100NS))
        {
            let ft = FILETIME {
                dwLowDateTime: ticks as u32,
                dwHighDateTime: (ticks >> 32) as u32,
            };
            let mut utc_st = std::mem::MaybeUninit::<SYSTEMTIME>::zeroed();
            let mut local_st = std::mem::MaybeUninit::<SYSTEMTIME>::zeroed();
            // SAFETY: Both structs are stack-allocated and written by Win32 time APIs.
            unsafe {
                if FileTimeToSystemTime(&ft, utc_st.as_mut_ptr()) != 0
                    && SystemTimeToTzSpecificLocalTime(
                        std::ptr::null(),
                        utc_st.as_ptr(),
                        local_st.as_mut_ptr(),
                    ) != 0
                {
                    let local = local_st.assume_init();
                    return format!("{:02}:{:02}", local.wHour, local.wMinute);
                }
            }
        }
    }

    // Fallback: UTC HH:MM.
    let secs_in_day = unix_secs % 86_400;
    let h = secs_in_day / 3_600;
    let m = (secs_in_day % 3_600) / 60;
    format!("{h:02}:{m:02}")
}
