mod app;
mod commands;
mod ds;
mod headless;
mod modal;
mod platform;
mod ui;
mod worker;

use anyhow::{Context, Result, bail};
use gander_core::config::{AppConfig, load_or_create_secret_key};
use gander_core::control_ipc::{ControlIpcRequest, ControlIpcResponse, send_control_request};
use gander_core::invite::{
    DEFAULT_INVITE_TTL_SECS, InviteStore, decode_invite_uri, is_invite_uri,
    queue_pending_uri_invite,
};
use gander_core::paths::AppPaths;
use gander_core::{RelayMap, RelayMode, RelayUrl};
use std::fs::OpenOptions;
use std::io::IsTerminal;
use std::str::FromStr;
use std::sync::Mutex;
use tracing_subscriber::EnvFilter;

fn init_file_logging(paths: &AppPaths) {
    if paths.ensure_dirs().is_err() {
        return;
    }
    let Ok(file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths.tui_log_path())
    else {
        return;
    };
    let filter = EnvFilter::try_from_env("GANDER_LOG")
        .or_else(|_| EnvFilter::try_from_env("RUST_LOG"))
        .unwrap_or_else(|_| EnvFilter::new("gander_core=info,gander_tui=info,warn"));
    let _ = tracing_subscriber::fmt()
        .with_writer(Mutex::new(file))
        .with_ansi(false)
        .with_env_filter(filter)
        .try_init();
}

fn print_help() {
    println!(
        "gander - ultra-lightweight P2P terminal messenger & screen sharing\n\
         \n\
         USAGE:\n\
           gander                              Launch interactive TUI\n\
           gander --id                         Print local EndpointId and exit\n\
           gander --add <id> [alias]           Save contact EndpointId to config.toml and exit\n\
           gander --contacts                   List saved contacts and exit\n\
           gander --invite [alias] [email]     Generate a single-use gander://invite/ URI\n\
           gander --join <gander://invite/...> Join a peer via a single-use invite URI\n\
           gander --register-handler           Register OS gander:// URI scheme handler\n\
           gander --unregister-handler         Remove OS gander:// URI scheme handler\n\
           gander <gander://invite/...>        Handle clicked invite link (confirms in TUI)\n\
           gander --headless                   Run headless JSON-line mode (for automated tests)\n\
           gander --help                       Show this help\n\
         \n\
         HEADLESS FLAGS (requires --headless):\n\
           --relay-url <url>                   Use a custom iroh-relay URL (e.g. http://relay:3340)\n\
           --no-relay                          Disable relays (LAN mDNS only)\n\
           --no-n0                             Disable public N0 DNS/Pkarr lookup (use Minimal preset)\n\
           --no-mdns                           Disable LAN mDNS discovery\n\
         \n\
         TUI SHORTCUTS:\n\
           Enter      Send message / execute command\n\
           /          Open live slash-command matcher (/to, /unread, /add, /invite, /join, /name, /rename, /accept, /reject, /block, /unblock, /remove, /share, /view, /decline, /stop, /quality, /fps, /theme, /settings, /id, /copy, /stats, /help, /quit)\n\
           Ctrl+S     Offer or stop screen sharing\n\
           Ctrl+Y     Copy latest message (or URL within it) to clipboard\n\
           Ctrl+Q     Quit"
    );
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();

    if args.iter().any(|a| a == "--headless") {
        let mut relay_mode: Option<RelayMode> = None;
        let mut use_n0_preset = true;
        let mut enable_mdns = true;
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--headless" => {}
                "--no-n0" => use_n0_preset = false,
                "--no-mdns" => enable_mdns = false,
                "--no-relay" => relay_mode = Some(RelayMode::Disabled),
                "--relay-url" => {
                    let url_str = args
                        .get(i + 1)
                        .context("--relay-url requires a <url> argument")?;
                    let url = RelayUrl::from_str(url_str)
                        .with_context(|| format!("invalid relay URL '{url_str}'"))?;
                    relay_mode = Some(RelayMode::Custom(RelayMap::from(url)));
                    i += 1;
                }
                other => bail!("unknown argument in --headless mode: '{other}'"),
            }
            i += 1;
        }
        let paths = AppPaths::resolve()?;
        init_file_logging(&paths);
        return headless::run_headless(
            paths,
            headless::HeadlessOptions {
                relay_mode,
                use_n0_preset,
                enable_mdns,
            },
        )
        .await;
    }

    // Handle positional `gander://invite/...` URI invoked by OS URL handler or shell.
    if let [uri] = args.as_slice()
        && is_invite_uri(uri)
    {
        let paths = AppPaths::resolve()?;
        let parsed = decode_invite_uri(uri)?;
        let local_id = load_or_create_secret_key(&paths)?.public();
        if parsed.peer_id == local_id {
            bail!("cannot open your own invite URI");
        }

        // 1. Forward to an already-running TUI instance so it displays the confirmation modal.
        if let Ok(ControlIpcResponse::Accepted) = send_control_request(
            &paths,
            &ControlIpcRequest::OpenInvite { uri: uri.clone() },
        )
        .await
        {
            println!("Forwarded invite to running gander instance for confirmation.");
            return Ok(());
        }

        // 2. No running TUI: launch TUI with confirmation modal if TTY, else queue + notify.
        if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
            init_file_logging(&paths);
            return app::run_tui(paths, vec![uri.clone()]).await;
        }

        queue_pending_uri_invite(&paths, uri)?;
        let who = parsed
            .name
            .unwrap_or_else(|| AppConfig::short_id_prefix(parsed.peer_id));
        platform::send_notification(
            "gander · invite received",
            &format!("Invite from {who} received — open gander to confirm"),
        )
        .await;
        println!("Queued invite from {who} — open gander to confirm.");
        return Ok(());
    }

    match args.as_slice() {
        [] => {
            let paths = AppPaths::resolve()?;
            init_file_logging(&paths);
            app::run_tui(paths, Vec::new()).await
        }
        [flag] if flag == "--help" || flag == "-h" => {
            print_help();
            Ok(())
        }
        [flag] if flag == "--id" => {
            let paths = AppPaths::resolve()?;
            let key = load_or_create_secret_key(&paths)?;
            println!("{}", key.public());
            Ok(())
        }
        [flag] if flag == "--contacts" => {
            let paths = AppPaths::resolve()?;
            let cfg = AppConfig::load_or_init(&paths)?;
            if cfg.contacts.is_empty() {
                println!("No contacts saved.");
            } else {
                for c in &cfg.contacts {
                    println!("{:<16} {}", c.alias, c.id);
                }
            }
            Ok(())
        }
        [flag, peer_str] if flag == "--add" => {
            let peer_id = gander_core::EndpointId::from_str(peer_str.trim())
                .with_context(|| format!("invalid EndpointId '{peer_str}'"))?;
            let paths = AppPaths::resolve()?;
            let local_id = load_or_create_secret_key(&paths)?.public();
            let mut cfg = AppConfig::load_or_init(&paths)?;
            let entry = cfg.add_contact(&paths, local_id, peer_id, None, None)?;
            println!(
                "Added contact '{}' ({peer_id}) to {}",
                entry.alias,
                paths.config_toml_path().display()
            );
            Ok(())
        }
        [flag, peer_str, alias] if flag == "--add" => {
            let peer_id = gander_core::EndpointId::from_str(peer_str.trim())
                .with_context(|| format!("invalid EndpointId '{peer_str}'"))?;
            let paths = AppPaths::resolve()?;
            let local_id = load_or_create_secret_key(&paths)?.public();
            let mut cfg = AppConfig::load_or_init(&paths)?;
            let entry = cfg.add_contact(&paths, local_id, peer_id, Some(alias), None)?;
            println!(
                "Added contact '{}' ({peer_id}) to {}",
                entry.alias,
                paths.config_toml_path().display()
            );
            Ok(())
        }
        [flag] if flag == "--add" => {
            bail!("--add requires an <endpoint_id> [alias] argument");
        }
        [flag, rest @ ..] if flag == "--invite" => {
            if rest.iter().any(|t| t == "--help" || t == "-h") {
                print_help();
                return Ok(());
            }
            let mut alias: Option<&str> = None;
            let mut email: Option<&str> = None;
            for tok in rest {
                if tok.starts_with('-') {
                    bail!("unknown option '{tok}' for --invite (usage: gander --invite [alias] [email])");
                }
                if tok.contains('@') && email.is_none() {
                    email = Some(tok.as_str());
                } else if alias.is_none() {
                    alias = Some(tok.as_str());
                } else {
                    bail!("too many arguments for --invite (usage: gander --invite [alias] [email])");
                }
            }

            let paths = AppPaths::resolve()?;
            let local_id = load_or_create_secret_key(&paths)?.public();
            let cfg = AppConfig::load_or_init(&paths)?;
            let mut store = InviteStore::load_or_init(&paths)?;

            let (entry, uri) = store.create_invite(
                local_id,
                cfg.display_name.as_deref(),
                alias,
                DEFAULT_INVITE_TTL_SECS,
            )?;
            let snippet = platform::build_invite_snippet(&uri, cfg.display_name.as_deref());
            let _ = platform::copy_to_clipboard(&snippet).await;
            println!("{uri}");
            eprintln!("Created single-use invite [{}] (expires in 7 days).", entry.short_id);
            if let Some(addr) = email {
                let subject = match &cfg.display_name {
                    Some(n) => format!("{n} invited you to gander"),
                    None => "Invitation to chat on gander".to_string(),
                };
                if let Err(e) = platform::open_mailto(addr, &subject, &snippet).await {
                    eprintln!("Warning: could not open mail client: {e}");
                }
            }
            Ok(())
        }
        [flag, uri] if flag == "--join" => {
            let paths = AppPaths::resolve()?;
            let local_id = load_or_create_secret_key(&paths)?.public();
            let parsed = decode_invite_uri(uri)?;
            if parsed.peer_id == local_id {
                bail!("cannot join your own invite link");
            }
            let mut cfg = AppConfig::load_or_init(&paths)?;
            if let Some(existing) = cfg.find_contact(parsed.peer_id) {
                let alias = existing.alias.clone();
                cfg.set_pending_invite_token(&paths, parsed.peer_id, Some(parsed.token))?;
                println!(
                    "Updated pending invite token for '{alias}' ({}) — launch `gander` to connect.",
                    parsed.peer_id
                );
            } else {
                let entry = cfg.add_contact(
                    &paths,
                    local_id,
                    parsed.peer_id,
                    parsed.name.as_deref(),
                    Some(parsed.token),
                )?;
                println!(
                    "Joined invite from '{}' ({}) — launch `gander` to connect.",
                    entry.alias, parsed.peer_id
                );
            }
            Ok(())
        }
        [flag] if flag == "--join" => {
            bail!("--join requires a <gander://invite/...> URI argument");
        }
        [flag] if flag == "--register-handler" => {
            let exe = std::env::current_exe().context("failed locating current executable")?;
            let msg = platform::register_url_handler(&exe)?;
            println!("{msg}");
            Ok(())
        }
        [flag] if flag == "--unregister-handler" => {
            let msg = platform::unregister_url_handler()?;
            println!("{msg}");
            Ok(())
        }
        other => {
            bail!(
                "unknown arguments: {:?}. Run `gander --help` for usage.",
                other
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::commands::{ParsedCommand, matching_commands, parse_command};
    use crate::platform::{
        build_mailto_url, extract_copy_target, format_local_hhmm, percent_encode_rfc6068,
    };

    #[test]
    fn slash_command_matching_and_parsing() {
        // Bare `/` returns all commands.
        let all = matching_commands("/");
        assert_eq!(all.len(), 29);

        let t_matches: Vec<&str> = matching_commands("/t").into_iter().map(|c| c.name).collect();
        assert_eq!(
            t_matches,
            vec![
                "/to",
                "/theme",
                "/stop",
                "/quality",
                "/settings",
                "/invite",
                "/register-handler",
                "/unregister-handler",
                "/accept",
                "/reject",
                "/stats",
                "/quit"
            ]
        );

        let u_matches: Vec<&str> = matching_commands("/u").into_iter().map(|c| c.name).collect();
        assert_eq!(
            u_matches,
            vec![
                "/unread",
                "/unregister-handler",
                "/unblock",
                "/quality",
                "/quit"
            ]
        );

        let v_matches: Vec<&str> = matching_commands("/v").into_iter().map(|c| c.name).collect();
        assert_eq!(v_matches, vec!["/view", "/invite", "/remove"]);

        // Prefix match prioritized before substring match.
        let s_matches: Vec<&str> = matching_commands("/s").into_iter().map(|c| c.name).collect();
        assert_eq!(
            s_matches,
            vec![
                "/share",
                "/stop",
                "/settings",
                "/stats",
                "/pick-screen",
                "/fps",
                "/register-handler",
                "/unregister-handler"
            ]
        );

        // Once arguments start (whitespace present), popup closes.
        assert!(matching_commands("/add abc").is_empty());
        assert!(matching_commands("hello").is_empty());

        // Parsing checks.
        assert_eq!(parse_command("/to"), Some(ParsedCommand::To("")));
        assert_eq!(parse_command("/to bob"), Some(ParsedCommand::To("bob")));
        assert_eq!(parse_command("/to -"), Some(ParsedCommand::To("-")));
        assert_eq!(parse_command("/unread"), Some(ParsedCommand::Unread));
        assert_eq!(parse_command("/share"), Some(ParsedCommand::Share));
        assert_eq!(parse_command("/view"), Some(ParsedCommand::View("")));
        assert_eq!(parse_command("/view bob"), Some(ParsedCommand::View("bob")));
        assert_eq!(parse_command("/decline"), Some(ParsedCommand::Decline("")));
        assert_eq!(parse_command("/decline bob"), Some(ParsedCommand::Decline("bob")));
        assert_eq!(parse_command("/stop"), Some(ParsedCommand::Stop));
        assert_eq!(parse_command("/pick-screen"), Some(ParsedCommand::PickScreen));
        assert_eq!(parse_command("/quality low"), Some(ParsedCommand::Quality("low")));
        assert_eq!(parse_command("/quality"), Some(ParsedCommand::Quality("")));
        assert_eq!(parse_command("/fps 60"), Some(ParsedCommand::Fps("60")));
        assert_eq!(parse_command("/fps auto"), Some(ParsedCommand::Fps("auto")));
        assert_eq!(parse_command("/theme"), Some(ParsedCommand::Theme("")));
        assert_eq!(parse_command("/theme ansi"), Some(ParsedCommand::Theme("ansi")));
        assert_eq!(parse_command("/settings"), Some(ParsedCommand::Settings));
        assert_eq!(parse_command("/id"), Some(ParsedCommand::Id));
        assert_eq!(
            parse_command("/add  xyz123 alice "),
            Some(ParsedCommand::Add("xyz123 alice"))
        );
        assert_eq!(parse_command("/invite"), Some(ParsedCommand::Invite("")));
        assert_eq!(
            parse_command("/invite bob bob@example.com"),
            Some(ParsedCommand::Invite("bob bob@example.com"))
        );
        assert_eq!(
            parse_command("/join gander://invite/abc"),
            Some(ParsedCommand::Join("gander://invite/abc"))
        );
        assert_eq!(
            parse_command("/register-handler"),
            Some(ParsedCommand::RegisterHandler)
        );
        assert_eq!(
            parse_command("/unregister-handler"),
            Some(ParsedCommand::UnregisterHandler)
        );
        assert_eq!(parse_command("/name"), Some(ParsedCommand::Name("")));
        assert_eq!(parse_command("/name Alice"), Some(ParsedCommand::Name("Alice")));
        assert_eq!(parse_command("/rename bob"), Some(ParsedCommand::Rename("bob")));
        assert_eq!(parse_command("/accept"), Some(ParsedCommand::Accept("")));
        assert_eq!(parse_command("/accept bob"), Some(ParsedCommand::Accept("bob")));
        assert_eq!(parse_command("/reject"), Some(ParsedCommand::Reject));
        assert_eq!(parse_command("/block"), Some(ParsedCommand::Block("")));
        assert_eq!(parse_command("/block bob"), Some(ParsedCommand::Block("bob")));
        assert_eq!(parse_command("/unblock"), Some(ParsedCommand::Unblock("")));
        assert_eq!(parse_command("/blocked"), Some(ParsedCommand::Blocked));
        assert_eq!(parse_command("/remove"), Some(ParsedCommand::Remove("")));
        assert_eq!(parse_command("/remove bob"), Some(ParsedCommand::Remove("bob")));
        assert_eq!(parse_command("/copy"), Some(ParsedCommand::Copy));
        assert_eq!(parse_command("/stats"), Some(ParsedCommand::Stats));
        assert_eq!(parse_command("/quit"), Some(ParsedCommand::Quit));
        assert_eq!(parse_command("plain text"), None);
    }

    #[test]
    fn url_extraction_for_ctrl_y() {
        assert_eq!(
            extract_copy_target("check https://iroh.computer/docs."),
            ("https://iroh.computer/docs", true)
        );
        assert_eq!(
            extract_copy_target("see (http://localhost:8080/test)!"),
            ("http://localhost:8080/test", true)
        );
        assert_eq!(
            extract_copy_target("plain message without link"),
            ("plain message without link", false)
        );
    }

    #[test]
    fn mailto_rfc6068_percent_encoding() {
        assert_eq!(percent_encode_rfc6068("a b&c?d+e"), "a%20b%26c%3Fd%2Be");
        let url = build_mailto_url("bob@example.com", "Chat & Share?", "Line 1\nLine 2");
        assert_eq!(
            url,
            "mailto:bob@example.com?subject=Chat%20%26%20Share%3F&body=Line%201%0ALine%202"
        );
    }

    #[test]
    fn local_hhmm_format() {
        let formatted = format_local_hhmm(1_700_000_000);
        assert_eq!(formatted.len(), 5);
        assert_eq!(&formatted[2..3], ":");
    }
}
