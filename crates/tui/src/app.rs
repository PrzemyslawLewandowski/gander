use crate::commands::{ParsedCommand, SlashCommand, matching_commands, parse_command};
use crate::platform::{copy_to_clipboard, extract_copy_target, send_notification_async};
use crate::ui;
use crate::worker::{ShareMode, VideoWorkerManager, WorkerEvent, probe_capabilities};
use anyhow::{Context, Result};
use crossterm::event::{
    DisableFocusChange, EnableFocusChange, Event, EventStream, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use gander_core::EndpointId;
use gander_core::bitrate::{MAX_USER_FPS, MIN_USER_FPS, QualityPreset, TransportPath};
use gander_core::codec::{Capabilities, CodecChoice, NegotiatedCodecs, missing_hw_warning};
use gander_core::config::{AppConfig, load_or_create_secret_key};
use gander_core::ipc::StreamInfo;
use gander_core::net::{ConnState, NetEvent, P2pConfig, P2pHandle, P2pNode};
use gander_core::paths::AppPaths;
use gander_core::storage::ChatStore;
use n0_future::StreamExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use std::io::stdout;
use std::str::FromStr;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedReceiver;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeTag {
    General,
    UnauthorizedPeer,
}

#[derive(Debug, Clone)]
pub enum TimelineItem {
    /// Index into `ChatStore::messages()`.
    Chat(usize),
    /// Transient in-session notice (not written to `history.jsonl`).
    Notice {
        level: NoticeLevel,
        tag: NoticeTag,
        text: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActivePeerShare {
    pub codec: CodecChoice,
    pub fps: u32,
}

pub struct App {
    pub paths: AppPaths,
    pub config: AppConfig,
    pub store: ChatStore,
    pub p2p: P2pHandle,
    pub worker: VideoWorkerManager,
    pub local_caps: Capabilities,
    pub conn_state: ConnState,
    pub codecs: NegotiatedCodecs,
    pub peer_supports_share_tuning: bool,
    pub peer_share: Option<ActivePeerShare>,
    pub session_quality: QualityPreset,
    pub session_fps: Option<u32>,
    pub tx_stream_info: Option<StreamInfo>,
    pub timeline: Vec<TimelineItem>,
    pub pending_unauthorized_peer: Option<EndpointId>,
    pub rejected_peers: Vec<EndpointId>,
    pub input: String,
    pub cursor: usize,
    pub scroll_from_bottom: usize,
    pub terminal_focused: bool,
    pub cmd_selected: usize,
    pub cmd_popup_dismissed: bool,
    pub toast: Option<(String, Instant)>,
    pub should_quit: bool,
}

impl App {
    pub fn active_command_matches(&self) -> Vec<&'static SlashCommand> {
        if self.cmd_popup_dismissed {
            return Vec::new();
        }
        matching_commands(&self.input)
    }

    pub fn active_toast(&self) -> Option<&str> {
        let (text, until) = self.toast.as_ref()?;
        if Instant::now() < *until {
            Some(text.as_str())
        } else {
            None
        }
    }

    fn set_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now() + Duration::from_secs(3)));
    }

    fn push_notice(&mut self, level: NoticeLevel, text: impl Into<String>) {
        self.push_tagged_notice(level, NoticeTag::General, text);
    }

    fn push_tagged_notice(
        &mut self,
        level: NoticeLevel,
        tag: NoticeTag,
        text: impl Into<String>,
    ) {
        self.timeline.push(TimelineItem::Notice {
            level,
            tag,
            text: text.into(),
        });
    }

    fn clear_unauthorized_notice(&mut self) {
        self.pending_unauthorized_peer = None;
        self.timeline.retain(|item| {
            !matches!(
                item,
                TimelineItem::Notice {
                    tag: NoticeTag::UnauthorizedPeer,
                    ..
                }
            )
        });
    }

    fn pair_peer(&mut self, peer_id: EndpointId) {
        if let Err(e) = self.config.set_peer_id(&self.paths, peer_id) {
            self.push_notice(
                NoticeLevel::Error,
                format!("Failed to save config.toml: {e}"),
            );
            return;
        }
        self.rejected_peers.retain(|id| *id != peer_id);
        self.clear_unauthorized_notice();
        self.p2p.set_peer(Some(peer_id));
        self.push_notice(
            NoticeLevel::Info,
            format!("Saved peer {peer_id} and connecting..."),
        );
        self.set_toast("Peer updated");
    }

    fn flush_outbox(&mut self) {
        let pending = self.store.pending_outbox();
        if pending.is_empty() {
            return;
        }
        for msg in pending {
            let _ = self.p2p.send_chat(msg.id, msg.ts, msg.body);
        }
    }

    async fn handle_key(&mut self, key: KeyEvent) {
        if key.kind != KeyEventKind::Press {
            return;
        }

        // Global shortcuts.
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('c') | KeyCode::Char('q') => {
                    self.should_quit = true;
                    return;
                }
                KeyCode::Char('s') => {
                    self.toggle_screen_share().await;
                    return;
                }
                KeyCode::Char('y') => {
                    self.copy_latest().await;
                    return;
                }
                KeyCode::Char('u') => {
                    self.input.clear();
                    self.cursor = 0;
                    self.cmd_popup_dismissed = false;
                    self.cmd_selected = 0;
                    return;
                }
                _ => {}
            }
        }

        let matches = self.active_command_matches();
        let popup_open = !matches.is_empty();

        match key.code {
            KeyCode::Esc => {
                if popup_open {
                    self.cmd_popup_dismissed = true;
                } else if !self.input.is_empty() {
                    self.input.clear();
                    self.cursor = 0;
                }
            }
            KeyCode::Up => {
                if popup_open {
                    if self.cmd_selected == 0 {
                        self.cmd_selected = matches.len() - 1;
                    } else {
                        self.cmd_selected -= 1;
                    }
                } else {
                    self.scroll_from_bottom = self.scroll_from_bottom.saturating_add(1);
                }
            }
            KeyCode::Down => {
                if popup_open {
                    self.cmd_selected = (self.cmd_selected + 1) % matches.len();
                } else {
                    self.scroll_from_bottom = self.scroll_from_bottom.saturating_sub(1);
                }
            }
            KeyCode::PageUp => {
                self.scroll_from_bottom = self.scroll_from_bottom.saturating_add(10);
            }
            KeyCode::PageDown => {
                self.scroll_from_bottom = self.scroll_from_bottom.saturating_sub(10);
            }
            KeyCode::Tab if popup_open => {
                if let Some(cmd) = matches.get(self.cmd_selected) {
                    self.input = if cmd.needs_arg {
                        format!("{} ", cmd.name)
                    } else {
                        cmd.name.to_string()
                    };
                    self.cursor = self.input.len();
                    self.cmd_selected = 0;
                    self.cmd_popup_dismissed = !cmd.needs_arg;
                }
            }
            KeyCode::Enter => {
                if popup_open
                    && let Some(cmd) = matches.get(self.cmd_selected)
                {
                    if cmd.needs_arg {
                        self.input = format!("{} ", cmd.name);
                        self.cursor = self.input.len();
                        self.cmd_selected = 0;
                        return;
                    }
                    let cmd_str = cmd.name.to_string();
                    self.input.clear();
                    self.cursor = 0;
                    self.cmd_selected = 0;
                    self.cmd_popup_dismissed = false;
                    self.execute_input(&cmd_str).await;
                    return;
                }

                let line = std::mem::take(&mut self.input);
                self.cursor = 0;
                self.cmd_selected = 0;
                self.cmd_popup_dismissed = false;
                self.execute_input(&line).await;
            }
            KeyCode::Backspace => {
                if self.cursor > 0 {
                    let prev = prev_char_boundary(&self.input, self.cursor);
                    self.input.drain(prev..self.cursor);
                    self.cursor = prev;
                    self.on_input_changed();
                }
            }
            KeyCode::Delete => {
                if self.cursor < self.input.len() {
                    let next = next_char_boundary(&self.input, self.cursor);
                    self.input.drain(self.cursor..next);
                    self.on_input_changed();
                }
            }
            KeyCode::Left => {
                self.cursor = prev_char_boundary(&self.input, self.cursor);
            }
            KeyCode::Right => {
                self.cursor = next_char_boundary(&self.input, self.cursor);
            }
            KeyCode::Home => {
                self.cursor = 0;
            }
            KeyCode::End => {
                self.cursor = self.input.len();
            }
            KeyCode::Char(c) => {
                self.input.insert(self.cursor, c);
                self.cursor += c.len_utf8();
                self.on_input_changed();
            }
            _ => {}
        }
    }

    fn on_input_changed(&mut self) {
        self.cmd_popup_dismissed = false;
        let len = matching_commands(&self.input).len();
        if len == 0 || self.cmd_selected >= len {
            self.cmd_selected = 0;
        }
    }

    async fn execute_input(&mut self, raw: &str) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }

        if let Some(cmd) = parse_command(trimmed) {
            match cmd {
                ParsedCommand::Share => self.toggle_screen_share().await,
                ParsedCommand::View => self.reopen_viewer().await,
                ParsedCommand::Stop => self.stop_active_video(true).await,
                ParsedCommand::PickScreen => self.pick_screen().await,
                ParsedCommand::Quality(arg) => self.handle_quality_command(arg).await,
                ParsedCommand::Fps(arg) => self.handle_fps_command(arg).await,
                ParsedCommand::Id => {
                    let id = self.p2p.local_id().to_string();
                    self.push_notice(NoticeLevel::Info, format!("Local EndpointId: {id}"));
                    if copy_to_clipboard(&id).await.is_ok() {
                        self.set_toast("Copied EndpointId to clipboard");
                    }
                    self.scroll_from_bottom = 0;
                }
                ParsedCommand::AddPeer(arg) => {
                    if arg.is_empty() {
                        self.push_notice(NoticeLevel::Error, "Usage: /add-peer <endpoint_id>");
                        return;
                    }
                    match EndpointId::from_str(arg) {
                        Ok(peer_id) => self.pair_peer(peer_id),
                        Err(e) => {
                            self.push_notice(
                                NoticeLevel::Error,
                                format!("Invalid EndpointId '{arg}': {e}"),
                            );
                        }
                    }
                    self.scroll_from_bottom = 0;
                }
                ParsedCommand::AcceptPeer(arg) => {
                    if !arg.is_empty() {
                        match EndpointId::from_str(arg) {
                            Ok(peer_id) => self.pair_peer(peer_id),
                            Err(e) => {
                                self.push_notice(
                                    NoticeLevel::Error,
                                    format!("Invalid EndpointId '{arg}': {e}"),
                                );
                            }
                        }
                    } else if let Some(peer_id) = self.pending_unauthorized_peer {
                        self.pair_peer(peer_id);
                    } else {
                        self.set_toast("No pending unauthorized peer");
                    }
                    self.scroll_from_bottom = 0;
                }
                ParsedCommand::RejectPeer => {
                    if let Some(peer_id) = self.pending_unauthorized_peer.take() {
                        if !self.rejected_peers.contains(&peer_id) {
                            self.rejected_peers.push(peer_id);
                        }
                        self.clear_unauthorized_notice();
                        self.set_toast("Rejected & muted peer for this session");
                    } else {
                        self.set_toast("No pending unauthorized peer");
                    }
                }
                ParsedCommand::RejectedPeers => {
                    if self.rejected_peers.is_empty() {
                        self.push_notice(
                            NoticeLevel::Info,
                            "No rejected peers in this session.",
                        );
                    } else {
                        let list = self
                            .rejected_peers
                            .iter()
                            .map(|id| format!("  {id}"))
                            .collect::<Vec<_>>()
                            .join("\n");
                        self.push_notice(
                            NoticeLevel::Info,
                            format!("Rejected peers (this session):\n{list}"),
                        );
                    }
                    self.scroll_from_bottom = 0;
                }
                ParsedCommand::Copy => self.copy_latest().await,
                ParsedCommand::Stats => {
                    let s = self.p2p.stats();
                    let dgram_mtu = s
                        .max_datagram_size
                        .map(|m| format!("{m} B"))
                        .unwrap_or_else(|| "disabled".to_string());
                    let tx_encode_line = if let Some(info) = &self.tx_stream_info {
                        format!(
                            "\nTX encode: {}x{} @ {} fps | {} {} kbps (peak {}, {}, {})",
                            info.width,
                            info.height,
                            info.fps,
                            info.quality,
                            info.target_bitrate_kbps,
                            info.max_bitrate_kbps,
                            info.rate_control,
                            info.path,
                        )
                    } else {
                        String::new()
                    };
                    self.push_notice(
                        NoticeLevel::Info,
                        format!(
                            "Stats ({:.1}s) | TX: {} stream, {} dgram, {} dropped ({:.1} fps, {:.0} kbps, avg {} B) | RX: {} stream, {} dgram ({:.1} fps, {:.0} kbps, avg {} B) | MaxDgram: {}{}\nLocal codecs: HW enc {:?} / dec {:?} | SW enc {:?} / dec {:?}",
                            s.elapsed_secs,
                            s.frames_tx_stream,
                            s.frames_tx_datagram,
                            s.frames_tx_dropped,
                            s.tx_fps,
                            s.tx_kbps,
                            s.avg_tx_frame_bytes,
                            s.frames_rx_stream,
                            s.frames_rx_datagram,
                            s.rx_fps,
                            s.rx_kbps,
                            s.avg_rx_frame_bytes,
                            dgram_mtu,
                            tx_encode_line,
                            self.local_caps.hw_encoders,
                            self.local_caps.hw_decoders,
                            self.local_caps.sw_encoders,
                            self.local_caps.sw_decoders,
                        ),
                    );
                    self.scroll_from_bottom = 0;
                }
                ParsedCommand::Help => {
                    self.push_notice(
                        NoticeLevel::Info,
                        "Commands: /share, /view, /stop, /pick-screen, /quality <low|auto|high>, /fps <15|30|60|auto>, /id, /add-peer <id>, /accept-peer, /reject-peer, /rejected-peers, /copy, /stats, /help, /quit\nShortcuts: Enter (send) | Ctrl+S (share) | Ctrl+Y (copy latest/URL) | Up/Down/PgUp/PgDn (scroll) | Ctrl+Q (quit)",
                    );
                    self.scroll_from_bottom = 0;
                }
                ParsedCommand::Quit => {
                    self.should_quit = true;
                }
                ParsedCommand::Unknown(name) => {
                    self.push_notice(
                        NoticeLevel::Error,
                        format!("Unknown command '{name}'. Type /help for available commands."),
                    );
                }
            }
            return;
        }

        // Regular chat message: always persist to JSONL & Outbox first, then transmit if online.
        match self.store.append_outgoing(trimmed.to_string()) {
            Ok(msg) => {
                let idx = self.store.messages().len() - 1;
                self.timeline.push(TimelineItem::Chat(idx));
                self.scroll_from_bottom = 0;
                if self.conn_state != ConnState::Offline {
                    let _ = self.p2p.send_chat(msg.id, msg.ts, msg.body);
                }
            }
            Err(e) => {
                self.push_notice(NoticeLevel::Error, format!("Failed saving message: {e}"));
            }
        }
    }

    async fn copy_latest(&mut self) {
        let Some(latest) = self.store.latest_message() else {
            self.set_toast("No messages to copy");
            return;
        };
        let (target, is_url) = extract_copy_target(&latest.body);
        let owned = target.to_string();
        match copy_to_clipboard(&owned).await {
            Ok(()) => {
                self.set_toast(if is_url {
                    "Copied URL to clipboard"
                } else {
                    "Copied message to clipboard"
                });
            }
            Err(e) => {
                self.push_notice(NoticeLevel::Error, format!("Clipboard error: {e}"));
            }
        }
    }

    /// One-way screen sharing toggle with automatic takeover:
    /// - Sharing -> stops sharing & notifies peer.
    /// - Viewing -> closes viewer, notifies peer, and starts sharing locally.
    /// - Idle    -> starts sharing locally if connected and a TX codec was negotiated.
    async fn toggle_screen_share(&mut self) {
        if self.worker.mode() == ShareMode::Sharing {
            self.stop_active_video(true).await;
            return;
        }

        if self.conn_state == ConnState::Offline {
            self.push_notice(NoticeLevel::Warning, "Cannot share screen while offline.");
            return;
        }

        let Some(tx_codec) = self.codecs.tx else {
            self.push_notice(
                NoticeLevel::Error,
                "No common TX video codec available with peer. Install hardware (or SW fallback) GStreamer codecs.",
            );
            return;
        };

        // If currently viewing peer's screen (or peer is still sharing with viewer closed),
        // stop viewer / takeover cleanly first.
        let had_peer_share = self.peer_share.take().is_some();
        if self.worker.mode() == ShareMode::Viewing || had_peer_share {
            self.worker.stop().await;
            let _ = self.p2p.send_stop_share();
        }

        let fps = self.effective_tx_fps(tx_codec);
        let path = TransportPath::from(self.conn_state);
        self.tx_stream_info = None;

        match self
            .worker
            .start(
                ShareMode::Sharing,
                tx_codec,
                Some(fps),
                &self.config.video,
                path,
                self.session_quality,
            )
            .await
        {
            Ok(()) => {
                let _ = self.p2p.send_start_share(tx_codec, fps, 0, 0);
                let hint = if cfg!(target_os = "linux") {
                    " (check Wayland screen picker if prompted)"
                } else {
                    ""
                };
                self.push_notice(
                    NoticeLevel::Info,
                    format!(
                        "Started screen sharing ({tx_codec} @ {fps} fps, quality: {}){hint}.",
                        self.session_quality
                    ),
                );
            }
            Err(e) => {
                self.push_notice(
                    NoticeLevel::Error,
                    format!("Failed to start video worker: {e}"),
                );
            }
        }
    }

    fn effective_tx_fps(&self, choice: CodecChoice) -> u32 {
        self.session_fps.unwrap_or(if choice.hw {
            self.config.video.fps
        } else {
            self.config.video.sw_fps
        })
    }

    async fn handle_quality_command(&mut self, arg: &str) {
        if arg.is_empty() {
            self.push_notice(
                NoticeLevel::Info,
                format!(
                    "Current share quality: {} (use /quality low|auto|high).",
                    self.session_quality
                ),
            );
            self.scroll_from_bottom = 0;
            return;
        }

        let preset = match QualityPreset::from_str(arg) {
            Ok(p) => p,
            Err(_) => {
                self.push_notice(
                    NoticeLevel::Error,
                    format!("Invalid quality '{arg}'. Usage: /quality <low|auto|high>"),
                );
                self.scroll_from_bottom = 0;
                return;
            }
        };

        // If viewing peer's share (even with viewer window currently closed), forward request.
        if self.worker.mode() == ShareMode::Viewing || self.peer_share.is_some() {
            if self.conn_state == ConnState::Offline {
                self.push_notice(NoticeLevel::Warning, "Cannot adjust peer quality while offline.");
            } else if !self.peer_supports_share_tuning {
                self.push_notice(
                    NoticeLevel::Warning,
                    "Peer is running an older version without remote tuning; ask them to run /quality.",
                );
            } else {
                let _ = self.p2p.send_share_tuning(Some(preset), None);
                self.push_notice(
                    NoticeLevel::Info,
                    format!("Requested peer share quality: {preset}."),
                );
                self.set_toast(format!("Requested quality: {preset}"));
            }
            self.scroll_from_bottom = 0;
            return;
        }

        self.apply_local_quality(preset, false);
        self.scroll_from_bottom = 0;
    }

    fn apply_local_quality(&mut self, preset: QualityPreset, from_peer: bool) {
        self.session_quality = preset;
        let mult = preset.multiplier();
        if self.worker.mode() == ShareMode::Sharing {
            self.worker.set_quality(preset);
            let msg = if from_peer {
                format!("Peer requested share quality: {preset} ({mult:.1}x auto bitrate).")
            } else {
                format!("Share quality set to {preset} ({mult:.1}x auto bitrate).")
            };
            self.push_notice(NoticeLevel::Info, msg);
            self.set_toast(format!("Quality: {preset}"));
        } else if !from_peer {
            self.push_notice(
                NoticeLevel::Info,
                format!(
                    "Share quality set to {preset} ({mult:.1}x auto bitrate; applies to next share)."
                ),
            );
        }
    }

    async fn handle_fps_command(&mut self, arg: &str) {
        if arg.is_empty() {
            let desc = match self.session_fps {
                Some(fps) => format!("{fps} fps (session override)"),
                None => format!("auto ({} fps HW / {} fps SW)", self.config.video.fps, self.config.video.sw_fps),
            };
            self.push_notice(
                NoticeLevel::Info,
                format!("Current share framerate: {desc} (use /fps <15|30|60|auto>)."),
            );
            self.scroll_from_bottom = 0;
            return;
        }

        let parsed: Option<u32> = if arg.eq_ignore_ascii_case("auto") {
            None
        } else {
            match arg.parse::<u32>() {
                Ok(n) if (MIN_USER_FPS..=MAX_USER_FPS).contains(&n) => Some(n),
                _ => {
                    self.push_notice(
                        NoticeLevel::Error,
                        format!(
                            "Invalid framerate '{arg}'. Use 'auto' or an integer between {MIN_USER_FPS} and {MAX_USER_FPS} (e.g. /fps 30 or /fps 60)."
                        ),
                    );
                    self.scroll_from_bottom = 0;
                    return;
                }
            }
        };

        // If viewing peer's share, forward the request over STREAM_CONTROL when supported.
        if self.worker.mode() == ShareMode::Viewing || self.peer_share.is_some() {
            if self.conn_state == ConnState::Offline {
                self.push_notice(NoticeLevel::Warning, "Cannot adjust peer framerate while offline.");
            } else if !self.peer_supports_share_tuning {
                self.push_notice(
                    NoticeLevel::Warning,
                    "Peer is running an older version without remote tuning; ask them to run /fps.",
                );
            } else {
                let wire_fps = parsed.unwrap_or(0);
                let _ = self.p2p.send_share_tuning(None, Some(wire_fps));
                let label = parsed
                    .map(|n| format!("{n} fps"))
                    .unwrap_or_else(|| "auto".to_string());
                self.push_notice(
                    NoticeLevel::Info,
                    format!("Requested peer share framerate: {label}."),
                );
                self.set_toast(format!("Requested fps: {label}"));
            }
            self.scroll_from_bottom = 0;
            return;
        }

        self.apply_local_fps(parsed, false).await;
        self.scroll_from_bottom = 0;
    }

    async fn apply_local_fps(&mut self, requested: Option<u32>, from_peer: bool) {
        let prev_override = self.session_fps;
        self.session_fps = requested;

        if self.worker.mode() != ShareMode::Sharing {
            if !from_peer {
                let label = requested
                    .map(|n| format!("{n} fps"))
                    .unwrap_or_else(|| format!("auto ({} fps)", self.config.video.fps));
                self.push_notice(
                    NoticeLevel::Info,
                    format!("Share framerate set to {label} (applies to next share)."),
                );
            }
            return;
        }

        let Some(tx_codec) = self.codecs.tx else {
            return;
        };
        let prev_effective = prev_override.unwrap_or(if tx_codec.hw {
            self.config.video.fps
        } else {
            self.config.video.sw_fps
        });
        let next_effective = self.effective_tx_fps(tx_codec);

        if prev_effective == next_effective {
            let msg = if from_peer {
                format!("Peer requested {next_effective} fps (already active).")
            } else {
                format!("Share framerate is already {next_effective} fps.")
            };
            self.push_notice(NoticeLevel::Info, msg);
            return;
        }

        // Restart only the local TX worker cleanly in-place without sending StopShare, so the
        // peer's viewer window stays open seamlessly and picks up the fresh IDR + framerate.
        self.tx_stream_info = None;
        let path = TransportPath::from(self.conn_state);
        match self
            .worker
            .start(
                ShareMode::Sharing,
                tx_codec,
                Some(next_effective),
                &self.config.video,
                path,
                self.session_quality,
            )
            .await
        {
            Ok(()) => {
                let sw_note = if !tx_codec.hw && next_effective > self.config.video.sw_fps {
                    " (software encoding may use higher CPU)"
                } else {
                    ""
                };
                let msg = if from_peer {
                    format!(
                        "Peer requested {next_effective} fps — switched screen share to {next_effective} fps{sw_note}."
                    )
                } else {
                    format!("Switched screen share to {next_effective} fps{sw_note}.")
                };
                self.push_notice(NoticeLevel::Info, msg);
                self.set_toast(format!("FPS: {next_effective}"));
            }
            Err(e) => {
                self.push_notice(
                    NoticeLevel::Error,
                    format!("Failed restarting TX worker at {next_effective} fps: {e}"),
                );
            }
        }
    }

    async fn pick_screen(&mut self) {
        let token_path = self.paths.wayland_token_path();
        if let Err(e) = std::fs::remove_file(&token_path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            self.push_notice(
                NoticeLevel::Error,
                format!("Failed removing {}: {e}", token_path.display()),
            );
            return;
        }

        if self.worker.mode() == ShareMode::Sharing {
            self.stop_active_video(true).await;
            self.toggle_screen_share().await;
        } else {
            self.push_notice(
                NoticeLevel::Info,
                "Cleared saved screen selection — next /share (Ctrl+S) will prompt the picker.",
            );
            self.set_toast("Screen selection cleared");
        }
        self.scroll_from_bottom = 0;
    }

    async fn reopen_viewer(&mut self) {
        if self.worker.mode() == ShareMode::Viewing {
            self.set_toast("Viewer is already open");
            return;
        }
        if self.worker.mode() == ShareMode::Sharing {
            self.push_notice(NoticeLevel::Info, "You are currently sharing your screen.");
            return;
        }
        if self.conn_state == ConnState::Offline {
            self.push_notice(NoticeLevel::Warning, "Cannot open viewer while offline.");
            return;
        }
        let Some(share) = self.peer_share else {
            self.push_notice(NoticeLevel::Info, "Peer is not currently sharing their screen.");
            return;
        };

        match self
            .worker
            .start(
                ShareMode::Viewing,
                share.codec,
                Some(share.fps),
                &self.config.video,
                TransportPath::from(self.conn_state),
                QualityPreset::Auto,
            )
            .await
        {
            Ok(()) => {
                let _ = self.p2p.send_request_keyframe();
                self.push_notice(
                    NoticeLevel::Info,
                    format!(
                        "Reopened peer screen viewer ({} @ {} fps).",
                        share.codec, share.fps
                    ),
                );
                self.set_toast("Viewer reopened");
            }
            Err(e) => {
                self.push_notice(
                    NoticeLevel::Error,
                    format!("Failed reopening viewer worker: {e}"),
                );
            }
        }
        self.scroll_from_bottom = 0;
    }

    async fn stop_active_video(&mut self, notify_peer: bool) {
        let prev = self.worker.mode();
        let had_peer_share = self.peer_share.take().is_some();
        self.tx_stream_info = None;
        if prev == ShareMode::Idle && !had_peer_share {
            self.set_toast("No active screen share");
            return;
        }
        if prev != ShareMode::Idle {
            self.worker.stop().await;
        }
        if notify_peer {
            let _ = self.p2p.send_stop_share();
        }
        let label = match prev {
            ShareMode::Sharing => "Stopped screen sharing.",
            ShareMode::Viewing => "Stopped viewing and ended peer screen share.",
            ShareMode::Idle => "Ended peer screen share.",
        };
        self.push_notice(NoticeLevel::Info, label);
    }

    async fn handle_net_event(&mut self, ev: NetEvent) {
        match ev {
            NetEvent::ConnStateChanged(state) => {
                self.conn_state = state;
                if state == ConnState::Offline {
                    self.codecs = NegotiatedCodecs::default();
                    self.peer_supports_share_tuning = false;
                    self.tx_stream_info = None;
                    let had_peer_share = self.peer_share.take().is_some();
                    if self.worker.mode() != ShareMode::Idle {
                        self.worker.stop().await;
                        self.push_notice(
                            NoticeLevel::Warning,
                            "Peer disconnected — stopped active video session.",
                        );
                    } else if had_peer_share {
                        self.push_notice(
                            NoticeLevel::Warning,
                            "Peer disconnected — peer screen share ended.",
                        );
                    }
                } else if self.worker.mode() == ShareMode::Sharing {
                    self.worker.set_transport_path(TransportPath::from(state));
                }
            }
            NetEvent::PeerCapabilities {
                supports_share_tuning,
            } => {
                self.peer_supports_share_tuning = supports_share_tuning;
            }
            NetEvent::SessionReady(codecs) => {
                self.codecs = codecs;
                self.clear_unauthorized_notice();
                self.flush_outbox();
            }
            NetEvent::IncomingChat { id, ts, body } => {
                match self.store.receive_incoming(id, ts, body.clone()) {
                    Ok((is_new, ack_ts)) => {
                        let _ = self.p2p.send_ack(id, ack_ts);
                        if is_new {
                            let idx = self.store.messages().len() - 1;
                            self.timeline.push(TimelineItem::Chat(idx));
                            if !self.terminal_focused {
                                send_notification_async(&body);
                            }
                        }
                    }
                    Err(e) => {
                        self.push_notice(
                            NoticeLevel::Error,
                            format!("Failed persisting incoming message: {e}"),
                        );
                    }
                }
            }
            NetEvent::AckReceived { id, ts } => {
                if let Err(e) = self.store.mark_acked(id, ts) {
                    self.push_notice(NoticeLevel::Error, format!("Failed recording Ack: {e}"));
                }
            }
            NetEvent::PeerStartedShare { codec, fps, .. } => {
                // One-way takeover: if we were sharing, stop TX and switch to RX viewer.
                if self.worker.mode() == ShareMode::Sharing {
                    self.push_notice(
                        NoticeLevel::Info,
                        "Peer started sharing — stopping local share and switching to viewer.",
                    );
                }
                self.tx_stream_info = None;
                self.p2p.reset_stats();
                match self
                    .worker
                    .start(
                        ShareMode::Viewing,
                        codec,
                        Some(fps),
                        &self.config.video,
                        TransportPath::from(self.conn_state),
                        QualityPreset::Auto,
                    )
                    .await
                {
                    Ok(()) => {
                        self.peer_share = Some(ActivePeerShare { codec, fps });
                        let _ = self.p2p.send_request_keyframe();
                        self.push_notice(
                            NoticeLevel::Info,
                            format!("Viewing peer screen ({codec} @ {fps} fps)."),
                        );
                    }
                    Err(e) => {
                        self.peer_share = None;
                        let _ = self.p2p.send_stop_share();
                        self.push_notice(
                            NoticeLevel::Error,
                            format!("Failed starting viewer worker: {e}"),
                        );
                    }
                }
            }
            NetEvent::PeerStoppedShare => {
                let had_peer_share = self.peer_share.take().is_some();
                let was_active = self.worker.mode() != ShareMode::Idle || had_peer_share;
                if self.worker.mode() != ShareMode::Idle {
                    self.worker.stop().await;
                }
                if was_active {
                    self.push_notice(NoticeLevel::Info, "Peer stopped screen sharing.");
                }
            }
            NetEvent::KeyframeRequested => {
                self.worker.request_keyframe().await;
            }
            NetEvent::PeerRequestedTuning { quality, fps } => {
                if self.worker.mode() == ShareMode::Sharing {
                    if let Some(preset) = quality {
                        self.apply_local_quality(preset, true);
                    }
                    if let Some(wire_fps) = fps {
                        let requested = if wire_fps == 0 {
                            None
                        } else if (MIN_USER_FPS..=MAX_USER_FPS).contains(&wire_fps) {
                            Some(wire_fps)
                        } else {
                            None
                        };
                        if wire_fps == 0 || requested.is_some() {
                            self.apply_local_fps(requested, true).await;
                        }
                    }
                }
            }
            NetEvent::IncomingVideoFrame(frame) => {
                self.worker
                    .send_frame_to_viewer(frame.pts_ns, frame.flags, frame.data)
                    .await;
            }
            NetEvent::UnauthorizedAttempt(remote) => {
                if self.rejected_peers.contains(&remote)
                    || self.pending_unauthorized_peer == Some(remote)
                {
                    return;
                }
                self.clear_unauthorized_notice();
                self.pending_unauthorized_peer = Some(remote);
                self.push_tagged_notice(
                    NoticeLevel::Warning,
                    NoticeTag::UnauthorizedPeer,
                    format!(
                        "Unauthorized connection from {remote}. Run /accept-peer to pair or /reject-peer to ignore."
                    ),
                );
            }
            NetEvent::StatusNotice(msg) => {
                self.push_notice(NoticeLevel::Warning, msg);
            }
        }
    }

    async fn handle_worker_event(&mut self, ev: WorkerEvent) {
        match ev {
            WorkerEvent::CapturedFrame {
                worker_gen,
                pts_ns,
                flags,
                data,
            } => {
                if self.worker.is_current_gen(worker_gen) {
                    self.p2p.send_video_frame(pts_ns, flags, data).await;
                }
            }
            WorkerEvent::StreamInfo { worker_gen, info } => {
                if self.worker.is_current_gen(worker_gen) {
                    self.tx_stream_info = Some(info);
                }
            }
            WorkerEvent::ViewerClosed { worker_gen } => {
                if !self.worker.is_current_gen(worker_gen) {
                    return;
                }
                self.worker.stop().await;
                if self.peer_share.is_some() {
                    self.push_notice(
                        NoticeLevel::Info,
                        "Closed viewer window (peer is still sharing — run /view to reopen or /stop to end share).",
                    );
                    self.set_toast("Viewer closed (/view to reopen)");
                } else {
                    self.push_notice(NoticeLevel::Info, "Closed screen viewer.");
                }
            }
            WorkerEvent::Error {
                worker_gen,
                message,
            } => {
                if self.worker.is_current_gen(worker_gen) {
                    self.push_notice(NoticeLevel::Error, format!("Video worker: {message}"));
                }
            }
            WorkerEvent::Exited { worker_gen } => {
                if !self.worker.is_current_gen(worker_gen) {
                    return;
                }
                if self.worker.mode() != ShareMode::Idle {
                    let was_sharing = self.worker.mode() == ShareMode::Sharing;
                    self.tx_stream_info = None;
                    self.worker.stop().await;
                    if was_sharing {
                        let _ = self.p2p.send_stop_share();
                    }
                }
            }
        }
    }
}

pub async fn run_tui(paths: AppPaths) -> Result<()> {
    paths.ensure_dirs()?;
    let secret_key = load_or_create_secret_key(&paths)?;
    let config = AppConfig::load_or_init(&paths)?;
    let peer_id = config.peer_id()?;
    let store = ChatStore::open(paths.history_jsonl_path())?;

    // Probe hardware/software GStreamer codecs via ephemeral `gander-video-worker --probe`.
    let local_caps = probe_capabilities().await;

    let (p2p, mut net_rx) = P2pNode::spawn(P2pConfig {
        secret_key,
        peer_id,
        local_caps: local_caps.clone(),
        video_config: config.video.clone(),
        use_n0_preset: true,
        relay_mode: None,
        enable_mdns: true,
    })
    .await?;

    let (worker, mut worker_rx) = VideoWorkerManager::new(paths.clone());

    let mut timeline: Vec<TimelineItem> = (0..store.messages().len())
        .map(TimelineItem::Chat)
        .collect();

    if let Some(warning) = missing_hw_warning(&local_caps) {
        timeline.push(TimelineItem::Notice {
            level: NoticeLevel::Warning,
            tag: NoticeTag::General,
            text: warning,
        });
    }

    if peer_id.is_none() {
        timeline.push(TimelineItem::Notice {
            level: NoticeLevel::Info,
            tag: NoticeTag::General,
            text: format!(
                "No peer configured yet. Your EndpointId: {}\nPair using `/add-peer <peer_id>` or `gander --add-peer <peer_id>`.",
                p2p.local_id()
            ),
        });
    }

    let mut app = App {
        paths,
        config,
        store,
        p2p,
        worker,
        local_caps,
        conn_state: ConnState::Offline,
        codecs: NegotiatedCodecs::default(),
        peer_supports_share_tuning: false,
        peer_share: None,
        session_quality: QualityPreset::Auto,
        session_fps: None,
        tx_stream_info: None,
        timeline,
        pending_unauthorized_peer: None,
        rejected_peers: Vec::new(),
        input: String::new(),
        cursor: 0,
        scroll_from_bottom: 0,
        terminal_focused: true,
        cmd_selected: 0,
        cmd_popup_dismissed: false,
        toast: None,
        should_quit: false,
    };

    install_panic_hook();
    enable_raw_mode().context("failed to enable terminal raw mode")?;
    let mut out = stdout();
    execute!(out, EnterAlternateScreen, EnableFocusChange)?;
    let backend = CrosstermBackend::new(out);
    let mut terminal = Terminal::new(backend)?;

    let run_res = run_event_loop(&mut terminal, &mut app, &mut net_rx, &mut worker_rx).await;

    // Restore terminal immediately so exit feels instant, then stop worker & close iroh with a short cap.
    restore_terminal();
    let _ = terminal.show_cursor();
    app.worker.stop().await;
    let _ = tokio::time::timeout(Duration::from_millis(400), app.p2p.shutdown()).await;

    run_res
}

async fn run_event_loop(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    app: &mut App,
    net_rx: &mut UnboundedReceiver<NetEvent>,
    worker_rx: &mut UnboundedReceiver<WorkerEvent>,
) -> Result<()> {
    let mut term_events = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(250));

    loop {
        terminal.draw(|frame| ui::draw(frame, app))?;
        if app.should_quit {
            break;
        }

        tokio::select! {
            maybe_ev = term_events.next() => {
                match maybe_ev {
                    Some(Ok(Event::Key(key))) => app.handle_key(key).await,
                    Some(Ok(Event::FocusGained)) => app.terminal_focused = true,
                    Some(Ok(Event::FocusLost)) => app.terminal_focused = false,
                    Some(Ok(Event::Resize(_, _))) => {}
                    Some(Err(e)) => {
                        app.push_notice(NoticeLevel::Error, format!("Terminal input error: {e}"));
                    }
                    None => break,
                    _ => {}
                }
            }
            Some(net_ev) = net_rx.recv() => {
                app.handle_net_event(net_ev).await;
            }
            Some(worker_ev) = worker_rx.recv() => {
                app.handle_worker_event(worker_ev).await;
            }
            _ = tick.tick() => {
                // Periodically expire transient toasts.
                if app.toast.as_ref().is_some_and(|(_, until)| Instant::now() >= *until) {
                    app.toast = None;
                }
            }
        }
    }

    Ok(())
}

fn install_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        prev(info);
    }));
}

fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(stdout(), DisableFocusChange, LeaveAlternateScreen);
}

fn prev_char_boundary(s: &str, idx: usize) -> usize {
    if idx == 0 {
        return 0;
    }
    let mut i = idx - 1;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn next_char_boundary(s: &str, idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    let mut i = idx + 1;
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;
    use gander_core::SecretKey;
    use gander_core::config::VideoConfig;
    use tempfile::TempDir;

    async fn test_app(tmp: &TempDir) -> App {
        let paths = AppPaths::from_roots(
            tmp.path().join("cfg"),
            tmp.path().join("data"),
            tmp.path().join("run"),
        );
        paths.ensure_dirs().unwrap();
        let secret_key = SecretKey::generate();
        let config = AppConfig::load_or_init(&paths).unwrap();
        let store = ChatStore::open(paths.history_jsonl_path()).unwrap();
        let local_caps = Capabilities::default();
        let (p2p, _rx) = P2pNode::spawn(P2pConfig {
            secret_key,
            peer_id: None,
            local_caps: local_caps.clone(),
            video_config: VideoConfig::default(),
            use_n0_preset: false,
            relay_mode: None,
            enable_mdns: false,
        })
        .await
        .unwrap();
        let (worker, _wrx) = VideoWorkerManager::new(paths.clone());

        App {
            paths,
            config,
            store,
            p2p,
            worker,
            local_caps,
            conn_state: ConnState::Offline,
            codecs: NegotiatedCodecs::default(),
            peer_supports_share_tuning: false,
            peer_share: None,
            session_quality: QualityPreset::Auto,
            session_fps: None,
            tx_stream_info: None,
            timeline: Vec::new(),
            pending_unauthorized_peer: None,
            rejected_peers: Vec::new(),
            input: String::new(),
            cursor: 0,
            scroll_from_bottom: 0,
            terminal_focused: true,
            cmd_selected: 0,
            cmd_popup_dismissed: false,
            toast: None,
            should_quit: false,
        }
    }

    fn unauthorized_notice_count(app: &App) -> usize {
        app.timeline
            .iter()
            .filter(|item| {
                matches!(
                    item,
                    TimelineItem::Notice {
                        tag: NoticeTag::UnauthorizedPeer,
                        ..
                    }
                )
            })
            .count()
    }

    #[tokio::test]
    async fn unauthorized_warning_shows_once_and_clears_on_accept_or_reject() {
        let tmp = TempDir::new().unwrap();
        let mut app = test_app(&tmp).await;
        let rogue_id = SecretKey::generate().public();
        let friend_id = SecretKey::generate().public();

        // Repeated unauthorized attempts from the same peer produce only ONE warning.
        app.handle_net_event(NetEvent::UnauthorizedAttempt(rogue_id))
            .await;
        app.handle_net_event(NetEvent::UnauthorizedAttempt(rogue_id))
            .await;
        assert_eq!(unauthorized_notice_count(&app), 1);
        assert_eq!(app.pending_unauthorized_peer, Some(rogue_id));

        // `/reject-peer` clears warning, mutes peer, and `/rejected-peers` lists it.
        app.execute_input("/reject-peer").await;
        assert_eq!(unauthorized_notice_count(&app), 0);
        assert_eq!(app.pending_unauthorized_peer, None);
        assert_eq!(app.rejected_peers, vec![rogue_id]);

        // Further attempts from the rejected peer stay muted.
        app.handle_net_event(NetEvent::UnauthorizedAttempt(rogue_id))
            .await;
        assert_eq!(unauthorized_notice_count(&app), 0);

        app.execute_input("/rejected-peers").await;
        assert!(app.timeline.iter().any(|item| matches!(
            item,
            TimelineItem::Notice { text, .. } if text.contains(&rogue_id.to_string())
        )));

        // New peer attempt shows warning once, and `/accept-peer` pairs it & clears the warning.
        app.handle_net_event(NetEvent::UnauthorizedAttempt(friend_id))
            .await;
        assert_eq!(unauthorized_notice_count(&app), 1);

        app.execute_input("/accept-peer").await;
        assert_eq!(unauthorized_notice_count(&app), 0);
        assert_eq!(app.pending_unauthorized_peer, None);
        assert_eq!(app.config.peer_id().unwrap(), Some(friend_id));

        // `/pick-screen` removes any saved wayland_token cleanly.
        let tok_path = app.paths.wayland_token_path();
        std::fs::write(&tok_path, "dummy-token\n").unwrap();
        assert!(tok_path.exists());
        app.execute_input("/pick-screen").await;
        assert!(!tok_path.exists());

        app.p2p.shutdown().await;
    }

    #[tokio::test]
    async fn viewer_close_preserves_peer_share_until_stopped_or_peer_stops() {
        use gander_core::codec::Codec;

        let tmp = TempDir::new().unwrap();
        let mut app = test_app(&tmp).await;
        app.conn_state = ConnState::DirectP2p;

        // `/view` before peer shares reports cleanly.
        app.execute_input("/view").await;
        assert!(app.timeline.iter().any(|item| matches!(
            item,
            TimelineItem::Notice {
                level: NoticeLevel::Info,
                text,
                ..
            } if text.contains("not currently sharing")
        )));

        // Simulate peer actively sharing with viewer currently open, then user closes viewer window.
        let share = ActivePeerShare {
            codec: CodecChoice {
                codec: Codec::Hevc,
                hw: true,
            },
            fps: 60,
        };
        app.peer_share = Some(share);
        let cur_gen = app.worker.active_gen();
        app.handle_worker_event(WorkerEvent::ViewerClosed {
            worker_gen: cur_gen,
        })
        .await;

        assert_eq!(app.worker.mode(), ShareMode::Idle);
        assert_eq!(
            app.peer_share,
            Some(share),
            "closing viewer window must keep peer_share active so /view can reopen it"
        );
        assert!(
            !app.timeline
                .iter()
                .any(|item| matches!(item, TimelineItem::Notice { level: NoticeLevel::Error, .. })),
            "closing viewer window must not emit an Error notice"
        );
        assert!(app.timeline.iter().any(|item| matches!(
            item,
            TimelineItem::Notice {
                level: NoticeLevel::Info,
                text,
                ..
            } if text.contains("/view")
        )));

        // `/stop` while viewer is closed ends the peer share cleanly.
        app.execute_input("/stop").await;
        assert_eq!(app.peer_share, None);

        // `PeerStoppedShare` while viewer is closed also clears `peer_share` and notifies user.
        app.peer_share = Some(share);
        app.handle_net_event(NetEvent::PeerStoppedShare).await;
        assert_eq!(app.peer_share, None);
        assert!(app.timeline.iter().any(|item| matches!(
            item,
            TimelineItem::Notice {
                level: NoticeLevel::Info,
                text,
                ..
            } if text.contains("Peer stopped screen sharing")
        )));

        // Disconnect (`ConnState::Offline`) also clears `peer_share`.
        app.peer_share = Some(share);
        app.handle_net_event(NetEvent::ConnStateChanged(ConnState::Offline))
            .await;
        assert_eq!(app.peer_share, None);

        app.p2p.shutdown().await;
    }

    #[tokio::test]
    async fn quality_fps_commands_stats_and_stale_worker_gen_filtering() {
        use gander_core::codec::Codec;

        let tmp = TempDir::new().unwrap();
        let mut app = test_app(&tmp).await;
        app.conn_state = ConnState::DirectP2p;

        // Defaults: 30 fps config, auto quality, no fps override.
        assert_eq!(app.config.video.fps, 30);
        assert_eq!(app.session_quality, QualityPreset::Auto);
        assert_eq!(app.session_fps, None);

        // `/quality` updates session quality & rejects invalid input.
        app.execute_input("/quality low").await;
        assert_eq!(app.session_quality, QualityPreset::Low);
        app.execute_input("/quality bogus").await;
        assert_eq!(app.session_quality, QualityPreset::Low);
        app.execute_input("/quality auto").await;
        assert_eq!(app.session_quality, QualityPreset::Auto);

        // `/fps` validates bounds and supports `auto` reset.
        app.execute_input("/fps 60").await;
        assert_eq!(app.session_fps, Some(60));
        app.execute_input("/fps 999").await;
        assert_eq!(app.session_fps, Some(60));
        app.execute_input("/fps auto").await;
        assert_eq!(app.session_fps, None);

        // Viewer side without `peer_supports_share_tuning` warns politely instead of failing.
        app.peer_share = Some(ActivePeerShare {
            codec: CodecChoice::hw(Codec::Hevc),
            fps: 30,
        });
        app.peer_supports_share_tuning = false;
        app.execute_input("/quality high").await;
        assert!(app.timeline.iter().any(|item| matches!(
            item,
            TimelineItem::Notice {
                level: NoticeLevel::Warning,
                text,
                ..
            } if text.contains("older version")
        )));

        // Once peer advertises tuning capability, viewer requests forward cleanly.
        app.handle_net_event(NetEvent::PeerCapabilities {
            supports_share_tuning: true,
        })
        .await;
        assert!(app.peer_supports_share_tuning);
        app.execute_input("/fps 60").await;
        assert!(app.timeline.iter().any(|item| matches!(
            item,
            TimelineItem::Notice {
                level: NoticeLevel::Info,
                text,
                ..
            } if text.contains("Requested peer share framerate: 60 fps")
        )));

        // Stale worker generation events are ignored; current generation populates `/stats`.
        let cur_gen = app.worker.active_gen();
        let stale_info = StreamInfo {
            width: 640,
            height: 360,
            fps: 15,
            target_bitrate_kbps: 1500,
            max_bitrate_kbps: 1900,
            path: TransportPath::Relay,
            quality: QualityPreset::Low,
            rate_control: "cbr".into(),
        };
        app.handle_worker_event(WorkerEvent::StreamInfo {
            worker_gen: cur_gen.wrapping_add(99),
            info: stale_info,
        })
        .await;
        assert!(app.tx_stream_info.is_none());

        let current_info = StreamInfo {
            width: 2560,
            height: 1440,
            fps: 30,
            target_bitrate_kbps: 8700,
            max_bitrate_kbps: 10900,
            path: TransportPath::DirectP2p,
            quality: QualityPreset::Auto,
            rate_control: "qvbr".into(),
        };
        app.handle_worker_event(WorkerEvent::StreamInfo {
            worker_gen: cur_gen,
            info: current_info,
        })
        .await;
        app.execute_input("/stats").await;
        assert!(app.timeline.iter().any(|item| matches!(
            item,
            TimelineItem::Notice { text, .. }
                if text.contains("TX encode: 2560x1440 @ 30 fps | auto 8700 kbps (peak 10900, qvbr, p2p)")
        )));

        // Disconnect clears `tx_stream_info` and `peer_supports_share_tuning`.
        app.handle_net_event(NetEvent::ConnStateChanged(ConnState::Offline))
            .await;
        assert!(app.tx_stream_info.is_none());
        assert!(!app.peer_supports_share_tuning);

        app.p2p.shutdown().await;
    }
}
