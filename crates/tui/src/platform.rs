use anyhow::{Context, Result, bail};
use std::path::Path;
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

/// Percent-encode a string per RFC 6068 / RFC 3986 unreserved set for `mailto:` query parameters.
pub fn percent_encode_rfc6068(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for &b in input.as_bytes() {
        let is_unreserved =
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~');
        if is_unreserved {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Build an RFC 6068 `mailto:` URI with percent-encoded subject and body.
pub fn build_mailto_url(email: &str, subject: &str, body: &str) -> String {
    let clean_email: String = email
        .trim()
        .chars()
        .filter(|c| !c.is_whitespace() && !c.is_control())
        .collect();
    let enc_subject = percent_encode_rfc6068(subject);
    let enc_body = percent_encode_rfc6068(body);
    format!("mailto:{clean_email}?subject={enc_subject}&body={enc_body}")
}

/// Format a friendly, ready-to-paste invite snippet containing both the clickable `gander://`
/// URI and the fallback `/join` slash command.
pub fn build_invite_snippet(uri: &str, sender_name: Option<&str>) -> String {
    let greeting = match sender_name {
        Some(name) => format!("{name} invited you to chat on gander (P2P terminal messenger):"),
        None => "You've been invited to chat on gander (P2P terminal messenger):".to_string(),
    };
    format!(
        "{greeting}\n\n\
         Click to join (if gander:// handler is registered):\n\
         {uri}\n\n\
         Or paste this inside gander:\n\
         /join {uri}\n\n\
         (Single-use invite; expires in 7 days.)"
    )
}

/// Open the user's default mail client with a pre-filled `mailto:` invite draft.
pub async fn open_mailto(email: &str, subject: &str, body: &str) -> Result<()> {
    let url = build_mailto_url(email, subject, body);

    #[cfg(target_os = "linux")]
    {
        let status = Command::new("xdg-open")
            .arg(&url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .context("failed to launch `xdg-open` for mailto:")?;
        if !status.success() {
            bail!("`xdg-open` exited with status {status}");
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    {
        let status = Command::new("open")
            .arg(&url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .context("failed to launch `open` for mailto:")?;
        if !status.success() {
            bail!("`open` exited with status {status}");
        }
        Ok(())
    }

    #[cfg(target_os = "windows")]
    {
        let status = Command::new("rundll32.exe")
            .args(["url.dll,FileProtocolHandler", &url])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .context("failed to open default mail client via rundll32")?;
        if !status.success() {
            bail!("`rundll32` exited with status {status}");
        }
        Ok(())
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = url;
        bail!("mailto: launch is not supported on this platform")
    }
}

/// Register the OS `gander://` URI scheme handler pointing at `exe_path` (user-scoped, no sudo).
pub fn register_url_handler(exe_path: &Path) -> Result<String> {
    let canonical = std::fs::canonicalize(exe_path).unwrap_or_else(|_| exe_path.to_path_buf());
    let exe_str = canonical.to_string_lossy();

    #[cfg(target_os = "linux")]
    {
        let home = std::env::var_os("HOME").context("HOME is not set")?;
        let apps_dir = std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(home).join(".local").join("share"))
            .join("applications");
        std::fs::create_dir_all(&apps_dir)
            .with_context(|| format!("failed to create {}", apps_dir.display()))?;
        let desktop_path = apps_dir.join("gander-url-handler.desktop");
        let escaped_exe = exe_str.replace('\\', "\\\\").replace('"', "\\\"");
        let contents = format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name=gander URI Handler\n\
             Exec=\"{escaped_exe}\" %u\n\
             Terminal=false\n\
             NoDisplay=true\n\
             MimeType=x-scheme-handler/gander;\n"
        );
        std::fs::write(&desktop_path, contents)
            .with_context(|| format!("failed writing {}", desktop_path.display()))?;

        let mime_res = std::process::Command::new("xdg-mime")
            .args([
                "default",
                "gander-url-handler.desktop",
                "x-scheme-handler/gander",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let note = match mime_res {
            Ok(s) if s.success() => " and registered with xdg-mime",
            _ => " (run `xdg-mime default gander-url-handler.desktop x-scheme-handler/gander` if needed)",
        };
        Ok(format!("Wrote {}{note}", desktop_path.display()))
    }

    #[cfg(target_os = "windows")]
    {
        let cmd_val = format!("\"{exe_str}\" \"%1\"");
        for args in [
            vec![
                "add",
                r"HKCU\Software\Classes\gander",
                "/ve",
                "/d",
                "URL:gander Protocol",
                "/f",
            ],
            vec![
                "add",
                r"HKCU\Software\Classes\gander",
                "/v",
                "URL Protocol",
                "/d",
                "",
                "/f",
            ],
            vec![
                "add",
                r"HKCU\Software\Classes\gander\shell\open\command",
                "/ve",
                "/d",
                &cmd_val,
                "/f",
            ],
        ] {
            let status = std::process::Command::new("reg.exe")
                .args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .context("failed to execute reg.exe")?;
            if !status.success() {
                bail!("reg.exe {:?} failed with status {status}", args);
            }
        }
        Ok(r"Registered HKCU\Software\Classes\gander".to_string())
    }

    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::PermissionsExt;

        let home = std::env::var_os("HOME").context("HOME is not set")?;
        let app_dir = std::path::PathBuf::from(home)
            .join("Applications")
            .join("GanderHandler.app");
        let contents_dir = app_dir.join("Contents");
        let macos_dir = contents_dir.join("MacOS");
        std::fs::create_dir_all(&macos_dir)?;

        let plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key>
  <string>gander-handler</string>
  <key>CFBundleIdentifier</key>
  <string>com.gander.urlhandler</string>
  <key>CFBundleName</key>
  <string>GanderHandler</string>
  <key>LSBackgroundOnly</key>
  <true/>
  <key>CFBundleURLTypes</key>
  <array>
    <dict>
      <key>CFBundleURLName</key>
      <string>gander P2P Invite</string>
      <key>CFBundleURLSchemes</key>
      <array>
        <string>gander</string>
      </array>
    </dict>
  </array>
</dict>
</plist>
"#;
        std::fs::write(contents_dir.join("Info.plist"), plist)?;
        let launcher_path = macos_dir.join("gander-handler");
        let escaped_exe = exe_str.replace('\'', "'\\''");
        let script = format!("#!/bin/sh\nexec '{escaped_exe}' \"$@\"\n");
        std::fs::write(&launcher_path, script)?;
        std::fs::set_permissions(&launcher_path, std::fs::Permissions::from_mode(0o755))?;

        let _ = std::process::Command::new(
            "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister",
        )
        .args(["-f", &app_dir.to_string_lossy()])
        .status();

        Ok(format!("Registered {}", app_dir.display()))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = exe_str;
        bail!("gander:// URI handler registration is not supported on this platform")
    }
}

/// Remove the user-scoped OS `gander://` URI scheme handler registration.
pub fn unregister_url_handler() -> Result<String> {
    #[cfg(target_os = "linux")]
    {
        let home = std::env::var_os("HOME").context("HOME is not set")?;
        let desktop_path = std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(home).join(".local").join("share"))
            .join("applications")
            .join("gander-url-handler.desktop");
        match std::fs::remove_file(&desktop_path) {
            Ok(()) => Ok(format!("Removed {}", desktop_path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Ok("gander:// URI handler was not registered.".to_string())
            }
            Err(e) => Err(e).with_context(|| format!("failed removing {}", desktop_path.display())),
        }
    }

    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("reg.exe")
            .args(["delete", r"HKCU\Software\Classes\gander", "/f"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        Ok(r"Removed HKCU\Software\Classes\gander".to_string())
    }

    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME").context("HOME is not set")?;
        let app_dir = std::path::PathBuf::from(home)
            .join("Applications")
            .join("GanderHandler.app");
        if app_dir.exists() {
            std::fs::remove_dir_all(&app_dir)?;
            Ok(format!("Removed {}", app_dir.display()))
        } else {
            Ok("gander:// URI handler was not registered.".to_string())
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        bail!("gander:// URI handler unregistration is not supported on this platform")
    }
}
