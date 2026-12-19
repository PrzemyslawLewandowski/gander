use crate::app::{App, NoticeLevel, TimelineItem};
use crate::commands::SlashCommand;
use crate::modal::{ActiveModal, ConfirmModalState, ContactPickerState, PickerEntry};
use crate::platform::format_local_hhmm;
use crate::worker::ShareMode;
use gander_core::config::AppConfig;
use gander_core::net::ConnState;
use gander_core::storage::Sender;
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph, Wrap};

const MAX_PICKER_ROWS: usize = 10;

pub fn draw(frame: &mut Frame, app: &App) {
    let area = frame.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // Top status bar (1 line)
            Constraint::Min(1),    // Scrollable chat viewport
            Constraint::Length(1), // Minimal horizontal separator / transient toast
            Constraint::Length(1), // Bottom input line
        ])
        .split(area);

    render_status_bar(frame, chunks[0], app);
    render_viewport(frame, chunks[1], app);
    render_separator(frame, chunks[2], app);
    render_input(frame, chunks[3], app);

    match &app.modal {
        ActiveModal::ContactPicker(picker) => {
            render_contact_picker(frame, chunks[1], picker);
        }
        ActiveModal::Confirm(confirm) => {
            render_confirm_modal(frame, chunks[1], confirm);
        }
        ActiveModal::None => {
            let matches = app.active_command_matches();
            if !matches.is_empty() {
                render_command_popup(frame, chunks[1], &matches, app.cmd_selected);
            }
        }
    }
}

fn conn_indicator(state: ConnState) -> (&'static str, &'static str, Color) {
    match state {
        ConnState::DirectP2p => ("● ", "P2P", Color::Green),
        ConnState::Relay => ("● ", "Relay", Color::Yellow),
        ConnState::Offline => ("○ ", "Offline", Color::DarkGray),
    }
}

fn render_status_bar(frame: &mut Frame, area: Rect, app: &App) {
    let mut left_spans: Vec<Span<'static>> = Vec::new();

    if let Some(view) = app.active_view() {
        let (dot, state_short, state_color) = conn_indicator(view.conn_state);
        let outbox = app.outbox_len();
        let outbox_style = if outbox > 0 {
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        };

        left_spans.push(Span::styled(dot, Style::default().fg(state_color)));
        left_spans.push(Span::styled(
            view.alias.clone(),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ));
        left_spans.push(Span::styled(
            format!(" ({state_short})"),
            Style::default().fg(state_color),
        ));
        left_spans.push(Span::styled(" │ ", Style::default().fg(Color::DarkGray)));
        left_spans.push(Span::styled(format!("Outbox: {outbox}"), outbox_style));
    } else {
        left_spans.push(Span::styled("○ ", Style::default().fg(Color::DarkGray)));
        left_spans.push(Span::styled(
            "gander",
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ));
        left_spans.push(Span::styled(" │ ", Style::default().fg(Color::DarkGray)));
        left_spans.push(Span::styled(
            "No contacts",
            Style::default().fg(Color::DarkGray),
        ));
    }

    // Active video / ring state badge.
    match app.worker.mode() {
        ShareMode::Sharing => {
            let who = app
                .active_video_peer
                .map(|id| app.contact_alias(id))
                .unwrap_or_else(|| "peer".into());
            left_spans.push(Span::styled(" │ ", Style::default().fg(Color::DarkGray)));
            left_spans.push(Span::styled(
                format!("[SHARING {who}]"),
                Style::default()
                    .fg(Color::Magenta)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        ShareMode::Viewing => {
            let who = app
                .active_video_peer
                .map(|id| app.contact_alias(id))
                .unwrap_or_else(|| "peer".into());
            left_spans.push(Span::styled(" │ ", Style::default().fg(Color::DarkGray)));
            left_spans.push(Span::styled(
                format!("[VIEWING {who}]"),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        ShareMode::Idle => {
            if let Some(offer) = app.outgoing_share_offer {
                let who = app.contact_alias(offer.peer_id);
                left_spans.push(Span::styled(" │ ", Style::default().fg(Color::DarkGray)));
                left_spans.push(Span::styled(
                    format!("[RINGING {who}]"),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ));
            } else if let Some(view) = app.active_view()
                && view.peer_share.is_some()
            {
                left_spans.push(Span::styled(" │ ", Style::default().fg(Color::DarkGray)));
                left_spans.push(Span::styled(
                    format!("[{} sharing: /view]", view.alias),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ));
            }
        }
    }

    // Ambient background badges (only rendered when non-empty).
    let offers = app.incoming_share_offers();
    if let Some((_, first_alias)) = offers.first() {
        let extra = if offers.len() > 1 {
            format!(" +{}", offers.len() - 1)
        } else {
            String::new()
        };
        left_spans.push(Span::styled(" │ ", Style::default().fg(Color::DarkGray)));
        left_spans.push(Span::styled(
            format!("[CALL: {first_alias}{extra}]"),
            Style::default()
                .fg(Color::LightMagenta)
                .add_modifier(Modifier::BOLD),
        ));
    }

    let (unread_total, latest_unread) = app.background_unread_summary();
    if unread_total > 0
        && let Some(alias) = latest_unread
    {
        left_spans.push(Span::styled(" │ ", Style::default().fg(Color::DarkGray)));
        left_spans.push(Span::styled(
            format!("[+{unread_total}: {alias}]"),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    }

    let req_count = app.pending_request_count();
    if req_count > 0 {
        left_spans.push(Span::styled(" │ ", Style::default().fg(Color::DarkGray)));
        left_spans.push(Span::styled(
            format!("[? {req_count} req]"),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    }

    let right_text = app.active_codecs().status_label();
    let left_len: usize = left_spans.iter().map(|s| s.content.chars().count()).sum();
    let right_len = right_text.chars().count();
    let total_w = area.width as usize;

    if total_w > left_len + right_len + 2 {
        let pad = total_w.saturating_sub(left_len + right_len + 1);
        left_spans.push(Span::raw(" ".repeat(pad)));
        left_spans.push(Span::styled(right_text, Style::default().fg(Color::Cyan)));
    }

    let bar = Paragraph::new(Line::from(left_spans)).style(Style::default().bg(Color::Black));
    frame.render_widget(bar, area);
}

fn truncate_ellipsis(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    if max_chars <= 1 {
        return "…".to_string();
    }
    let mut out: String = s.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn render_viewport(frame: &mut Frame, area: Rect, app: &App) {
    let timeline = app.active_timeline();
    let messages = app.messages();
    let scroll_from_bottom = app.active_scroll_from_bottom();

    let peer_label = app
        .active_alias()
        .map(|a| truncate_ellipsis(a, 12))
        .unwrap_or_else(|| "peer".to_string());
    let col_w = peer_label.chars().count().max(4) + 1;
    let me_col = format!("{:<width$}", "me", width = col_w);
    let peer_col = format!("{:<width$}", peer_label, width = col_w);

    let viewport_h = area.height as usize;
    let window_items = (viewport_h * 4 + scroll_from_bottom).max(120);
    let start_idx = timeline.len().saturating_sub(window_items);

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(timeline.len() - start_idx);

    for item in &timeline[start_idx..] {
        match item {
            TimelineItem::Chat(msg_idx) => {
                if let Some(msg) = messages.get(*msg_idx) {
                    let hhmm = format_local_hhmm(msg.ts);
                    match msg.sender {
                        Sender::Me => {
                            let (status_ch, status_color) = if msg.acked {
                                (" ✓", Color::Green)
                            } else {
                                (" …", Color::Yellow)
                            };
                            lines.push(Line::from(vec![
                                Span::styled(
                                    format!("{hhmm} "),
                                    Style::default().fg(Color::DarkGray),
                                ),
                                Span::styled(
                                    me_col.clone(),
                                    Style::default()
                                        .fg(Color::Cyan)
                                        .add_modifier(Modifier::BOLD),
                                ),
                                Span::raw(msg.body.clone()),
                                Span::styled(status_ch, Style::default().fg(status_color)),
                            ]));
                        }
                        Sender::Peer => {
                            lines.push(Line::from(vec![
                                Span::styled(
                                    format!("{hhmm} "),
                                    Style::default().fg(Color::DarkGray),
                                ),
                                Span::styled(
                                    peer_col.clone(),
                                    Style::default()
                                        .fg(Color::Green)
                                        .add_modifier(Modifier::BOLD),
                                ),
                                Span::raw(msg.body.clone()),
                            ]));
                        }
                    }
                }
            }
            TimelineItem::Notice { level, text, .. } => {
                let (prefix, style) = match level {
                    NoticeLevel::Info => ("· ", Style::default().fg(Color::DarkGray)),
                    NoticeLevel::Warning => (
                        "! ",
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    ),
                    NoticeLevel::Error => ("✗ ", Style::default().fg(Color::Red)),
                };
                for subline in text.lines() {
                    lines.push(Line::from(vec![
                        Span::styled(prefix, style),
                        Span::styled(subline.to_string(), style),
                    ]));
                }
            }
        }
    }

    let width = area.width.max(1) as usize;
    let total_visual_lines: usize = lines
        .iter()
        .map(|l| {
            let chars: usize = l.spans.iter().map(|s| s.content.chars().count()).sum();
            chars.max(1).div_ceil(width)
        })
        .sum();

    let max_scroll = total_visual_lines.saturating_sub(viewport_h);
    let scroll_y = max_scroll.saturating_sub(scroll_from_bottom) as u16;

    let para = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .scroll((scroll_y, 0));
    frame.render_widget(para, area);
}

fn render_separator(frame: &mut Frame, area: Rect, app: &App) {
    let w = area.width as usize;
    let line = if let Some(toast) = app.active_toast() {
        let label = format!(" {toast} ");
        let label_len = label.chars().count();
        let left_rule = w.saturating_sub(label_len);
        Line::from(vec![
            Span::styled(
                "─".repeat(left_rule),
                Style::default().fg(Color::DarkGray),
            ),
            Span::styled(label, Style::default().fg(Color::Cyan)),
        ])
    } else {
        Line::from(Span::styled(
            "─".repeat(w),
            Style::default().fg(Color::DarkGray),
        ))
    };
    frame.render_widget(Paragraph::new(line), area);
}

fn render_input(frame: &mut Frame, area: Rect, app: &App) {
    let (prompt_spans, prompt_char_len) = if let Some(alias) = app.active_alias() {
        let (dot, _, color) = conn_indicator(app.active_conn_state());
        let short_alias = truncate_ellipsis(alias, 16);
        let len = dot.chars().count() + short_alias.chars().count() + 3; // " > "
        (
            vec![
                Span::styled(dot, Style::default().fg(color)),
                Span::styled(
                    short_alias,
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(" > ", Style::default().fg(Color::Cyan)),
            ],
            len,
        )
    } else {
        let prompt = "gander > ";
        (
            vec![Span::styled(prompt, Style::default().fg(Color::Cyan))],
            prompt.chars().count(),
        )
    };

    let mut spans = prompt_spans;
    if app.input.is_empty() {
        let hint = if app.active_alias().is_some() {
            "Enter: send | /to: switch | /: commands | Ctrl+S: share | Ctrl+Q: quit"
        } else {
            "Type /add <id> [alias] or /id to get started | /: commands"
        };
        spans.push(Span::styled(hint, Style::default().fg(Color::DarkGray)));
    } else {
        spans.push(Span::raw(app.input.as_str()));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);

    if app.modal.is_none() {
        let cursor_chars = app.input[..app.cursor].chars().count() as u16;
        let cursor_x = (area.x + prompt_char_len as u16 + cursor_chars)
            .min(area.x + area.width.saturating_sub(1));
        frame.set_cursor_position(Position::new(cursor_x, area.y));
    }
}

fn render_command_popup(
    frame: &mut Frame,
    viewport: Rect,
    matches: &[&'static SlashCommand],
    selected: usize,
) {
    if viewport.height == 0 || matches.is_empty() {
        return;
    }

    let popup_h = (matches.len() as u16).min(viewport.height);
    let popup_y = viewport.y + viewport.height - popup_h;
    let popup_area = Rect::new(viewport.x, popup_y, viewport.width, popup_h);

    frame.render_widget(Clear, popup_area);

    let lines: Vec<Line<'static>> = matches
        .iter()
        .take(popup_h as usize)
        .enumerate()
        .map(|(i, cmd)| {
            let is_sel = i == selected;
            let row_style = if is_sel {
                Style::default()
                    .bg(Color::DarkGray)
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().bg(Color::Black).fg(Color::Gray)
            };
            let cmd_style = if is_sel {
                row_style.fg(Color::Cyan)
            } else {
                Style::default().bg(Color::Black).fg(Color::Cyan)
            };
            let desc_style = if is_sel {
                row_style
            } else {
                Style::default().bg(Color::Black).fg(Color::DarkGray)
            };

            let marker = if is_sel { "▸ " } else { "  " };
            Line::from(vec![
                Span::styled(marker, cmd_style),
                Span::styled(format!("{:<22}", cmd.usage), cmd_style),
                Span::styled(cmd.description, desc_style),
            ])
            .style(row_style)
        })
        .collect();

    frame.render_widget(Paragraph::new(lines), popup_area);
}

fn render_contact_picker(frame: &mut Frame, viewport: Rect, picker: &ContactPickerState) {
    if viewport.height < 3 {
        return;
    }

    let filtered = picker.filtered_entries();
    let max_rows = (viewport.height as usize).saturating_sub(3).min(MAX_PICKER_ROWS);
    let visible_rows = filtered.len().clamp(1, max_rows.max(1));
    // Layout: 1 top border + 1 filter header + visible_rows + 1 footer.
    let modal_h = ((visible_rows + 3) as u16).min(viewport.height);
    let modal_y = viewport.y + viewport.height - modal_h;
    let modal_area = Rect::new(viewport.x, modal_y, viewport.width, modal_h);

    frame.render_widget(Clear, modal_area);

    let w = modal_area.width as usize;
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(modal_h as usize);

    // Top rule.
    lines.push(Line::from(Span::styled(
        "─".repeat(w),
        Style::default().fg(Color::Cyan),
    )));

    // Header / live fuzzy query line.
    let prefix = picker.purpose.header_prefix();
    let count_str = format!(" [{}/{}] ", filtered.len(), picker.entries.len());
    let header_used = prefix.chars().count() + picker.query.chars().count() + count_str.chars().count();
    let header_pad = w.saturating_sub(header_used);
    lines.push(
        Line::from(vec![
            Span::styled(
                prefix,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(picker.query.clone(), Style::default().fg(Color::White)),
            Span::raw(" ".repeat(header_pad)),
            Span::styled(count_str, Style::default().fg(Color::DarkGray)),
        ])
        .style(Style::default().bg(Color::Black)),
    );

    if filtered.is_empty() {
        lines.push(
            Line::from(Span::styled(
                "   No matching contacts.",
                Style::default().fg(Color::DarkGray),
            ))
            .style(Style::default().bg(Color::Black)),
        );
    } else {
        // Scroll window around `picker.selected`.
        let start = if picker.selected >= visible_rows {
            picker.selected + 1 - visible_rows
        } else {
            0
        };
        for (offset, entry) in filtered.iter().skip(start).take(visible_rows).enumerate() {
            let row_idx = start + offset;
            let is_sel = row_idx == picker.selected;
            let row_bg = if is_sel { Color::DarkGray } else { Color::Black };
            let row_style = if is_sel {
                Style::default()
                    .bg(row_bg)
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().bg(row_bg).fg(Color::Gray)
            };
            let marker = if is_sel { "▸ " } else { "  " };

            match entry {
                PickerEntry::Contact {
                    alias,
                    advertised_name,
                    conn_state,
                    has_incoming_offer,
                    is_sharing_to_us,
                    is_active,
                    is_previous,
                    unread_count,
                    outbox_count,
                    preview,
                    ..
                } => {
                    let (dot, path_lbl, dot_color) = conn_indicator(*conn_state);
                    let mut spans = vec![
                        Span::styled(marker, Style::default().bg(row_bg).fg(Color::Cyan)),
                        Span::styled(dot, Style::default().bg(row_bg).fg(dot_color)),
                        Span::styled(
                            format!("{:<14}", truncate_ellipsis(alias, 14)),
                            row_style,
                        ),
                    ];

                    if let Some(adv) = advertised_name
                        && !adv.eq_ignore_ascii_case(alias)
                    {
                        spans.push(Span::styled(
                            format!("({}) ", truncate_ellipsis(adv, 12)),
                            Style::default().bg(row_bg).fg(Color::DarkGray),
                        ));
                    }
                    if *has_incoming_offer {
                        spans.push(Span::styled(
                            "[CALL] ",
                            Style::default()
                                .bg(row_bg)
                                .fg(Color::LightMagenta)
                                .add_modifier(Modifier::BOLD),
                        ));
                    } else if *is_sharing_to_us {
                        spans.push(Span::styled(
                            "[SHARING] ",
                            Style::default()
                                .bg(row_bg)
                                .fg(Color::Cyan)
                                .add_modifier(Modifier::BOLD),
                        ));
                    }
                    if *unread_count > 0 {
                        spans.push(Span::styled(
                            format!("[+{unread_count}] "),
                            Style::default()
                                .bg(row_bg)
                                .fg(Color::Yellow)
                                .add_modifier(Modifier::BOLD),
                        ));
                    }
                    if *outbox_count > 0 {
                        spans.push(Span::styled(
                            format!("[…{outbox_count}] "),
                            Style::default().bg(row_bg).fg(Color::Yellow),
                        ));
                    }
                    if *is_active {
                        spans.push(Span::styled(
                            "* ",
                            Style::default().bg(row_bg).fg(Color::Cyan),
                        ));
                    } else if *is_previous {
                        spans.push(Span::styled(
                            "↩ ",
                            Style::default().bg(row_bg).fg(Color::DarkGray),
                        ));
                    }

                    let used: usize = spans.iter().map(|s| s.content.chars().count()).sum();
                    let right_part = format!(" {path_lbl} ");
                    let right_w = right_part.chars().count();
                    let avail_preview = w.saturating_sub(used + right_w + 1);
                    if avail_preview >= 6
                        && let Some(text) = preview
                    {
                        let snippet = truncate_ellipsis(text, avail_preview);
                        let snip_len = snippet.chars().count();
                        spans.push(Span::styled(
                            snippet,
                            Style::default().bg(row_bg).fg(Color::DarkGray),
                        ));
                        let pad = w.saturating_sub(used + snip_len + right_w);
                        spans.push(Span::styled(" ".repeat(pad), row_style));
                    } else {
                        let pad = w.saturating_sub(used + right_w);
                        spans.push(Span::styled(" ".repeat(pad), row_style));
                    }
                    spans.push(Span::styled(
                        right_part,
                        Style::default().bg(row_bg).fg(dot_color),
                    ));
                    lines.push(Line::from(spans).style(row_style));
                }
                PickerEntry::PendingRequest {
                    peer_id,
                    advertised_name,
                    ..
                } => {
                    let short_id = AppConfig::short_id_prefix(*peer_id);
                    let label = advertised_name
                        .as_deref()
                        .map(|n| format!("{n} ({short_id}…)"))
                        .unwrap_or_else(|| format!("{short_id}…"));
                    lines.push(
                        Line::from(vec![
                            Span::styled(marker, Style::default().bg(row_bg).fg(Color::Yellow)),
                            Span::styled(
                                "? ",
                                Style::default()
                                    .bg(row_bg)
                                    .fg(Color::Yellow)
                                    .add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(
                                format!("{:<24}", truncate_ellipsis(&label, 24)),
                                row_style,
                            ),
                            Span::styled(
                                "[request]",
                                Style::default()
                                    .bg(row_bg)
                                    .fg(Color::Yellow)
                                    .add_modifier(Modifier::BOLD),
                            ),
                        ])
                        .style(row_style),
                    );
                }
                PickerEntry::BlockedPeer { peer_id } => {
                    let id_str = peer_id.to_string();
                    let max_id = w.saturating_sub(16).max(8);
                    lines.push(
                        Line::from(vec![
                            Span::styled(marker, Style::default().bg(row_bg).fg(Color::Red)),
                            Span::styled(
                                "⊘ ",
                                Style::default()
                                    .bg(row_bg)
                                    .fg(Color::Red)
                                    .add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(
                                format!("{} ", truncate_ellipsis(&id_str, max_id)),
                                row_style,
                            ),
                            Span::styled(
                                "[blocked]",
                                Style::default()
                                    .bg(row_bg)
                                    .fg(Color::Red)
                                    .add_modifier(Modifier::BOLD),
                            ),
                        ])
                        .style(row_style),
                    );
                }
            }
        }
    }

    // Footer hint.
    lines.push(
        Line::from(Span::styled(
            picker.purpose.footer_hint(),
            Style::default().fg(Color::DarkGray),
        ))
        .style(Style::default().bg(Color::Black)),
    );

    frame.render_widget(Paragraph::new(lines), modal_area);

    // Position cursor inside the modal filter box.
    let query_chars = picker.query[..picker.cursor].chars().count() as u16;
    let cursor_x = (modal_area.x + prefix.chars().count() as u16 + query_chars)
        .min(modal_area.x + modal_area.width.saturating_sub(1));
    frame.set_cursor_position(Position::new(cursor_x, modal_area.y + 1));
}

fn render_confirm_modal(frame: &mut Frame, viewport: Rect, confirm: &ConfirmModalState) {
    if viewport.height < 3 {
        return;
    }

    let detail_lines = usize::from(confirm.detail.is_some());
    let total_lines = 1 + 1 + detail_lines + confirm.options.len() + 1;
    let modal_h = (total_lines as u16).min(viewport.height);
    let modal_y = viewport.y + viewport.height - modal_h;
    let modal_area = Rect::new(viewport.x, modal_y, viewport.width, modal_h);

    frame.render_widget(Clear, modal_area);

    let w = modal_area.width as usize;
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(total_lines);

    lines.push(Line::from(Span::styled(
        "─".repeat(w),
        Style::default().fg(Color::Yellow),
    )));
    lines.push(
        Line::from(Span::styled(
            format!(" {}", confirm.title),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ))
        .style(Style::default().bg(Color::Black)),
    );
    if let Some(detail) = &confirm.detail {
        lines.push(
            Line::from(Span::styled(
                format!(" {detail}"),
                Style::default().fg(Color::Gray),
            ))
            .style(Style::default().bg(Color::Black)),
        );
    }

    for (i, opt) in confirm.options.iter().enumerate() {
        let is_sel = i == confirm.selected;
        let row_bg = if is_sel { Color::DarkGray } else { Color::Black };
        let row_style = if is_sel {
            Style::default()
                .bg(row_bg)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().bg(row_bg).fg(Color::Gray)
        };
        let marker = if is_sel { " ▸ " } else { "   " };
        lines.push(
            Line::from(vec![
                Span::styled(marker, Style::default().bg(row_bg).fg(Color::Cyan)),
                Span::styled(opt.label.clone(), row_style),
            ])
            .style(row_style),
        );
    }

    lines.push(
        Line::from(Span::styled(
            " ↑↓ select · Enter confirm · Esc cancel",
            Style::default().fg(Color::DarkGray),
        ))
        .style(Style::default().bg(Color::Black)),
    );

    frame.render_widget(Paragraph::new(lines), modal_area);
}
