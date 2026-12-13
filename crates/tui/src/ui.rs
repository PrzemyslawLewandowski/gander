use crate::app::{App, NoticeLevel, TimelineItem};
use crate::commands::SlashCommand;
use crate::platform::format_local_hhmm;
use crate::worker::ShareMode;
use gander_core::net::ConnState;
use gander_core::storage::Sender;
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph, Wrap};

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

    let matches = app.active_command_matches();
    if !matches.is_empty() {
        render_command_popup(frame, chunks[1], &matches, app.cmd_selected);
    }
}

fn render_status_bar(frame: &mut Frame, area: Rect, app: &App) {
    let (dot, state_text, state_color) = match app.conn_state {
        ConnState::DirectP2p => ("● ", "Connected P2P", Color::Green),
        ConnState::Relay => ("● ", "Relay", Color::Yellow),
        ConnState::Offline => ("○ ", "Offline", Color::DarkGray),
    };

    let outbox = app.store.outbox_len();
    let outbox_style = if outbox > 0 {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Gray)
    };

    let mut left_spans = vec![
        Span::styled(dot, Style::default().fg(state_color)),
        Span::styled(
            state_text,
            Style::default()
                .fg(state_color)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" │ ", Style::default().fg(Color::DarkGray)),
        Span::styled(format!("Outbox: {outbox}"), outbox_style),
    ];

    match app.worker.mode() {
        ShareMode::Sharing => {
            left_spans.push(Span::styled(" │ ", Style::default().fg(Color::DarkGray)));
            left_spans.push(Span::styled(
                "[SHARING]",
                Style::default()
                    .fg(Color::Magenta)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        ShareMode::Viewing => {
            left_spans.push(Span::styled(" │ ", Style::default().fg(Color::DarkGray)));
            left_spans.push(Span::styled(
                "[VIEWING]",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        ShareMode::Idle if app.peer_share.is_some() => {
            left_spans.push(Span::styled(" │ ", Style::default().fg(Color::DarkGray)));
            left_spans.push(Span::styled(
                "[PEER SHARING: /view]",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        ShareMode::Idle => {}
    }

    let right_text = app.codecs.status_label();
    let left_len: usize = left_spans.iter().map(|s| s.content.chars().count()).sum();
    let right_len = right_text.chars().count();
    let total_w = area.width as usize;

    let pad = total_w.saturating_sub(left_len + right_len + 1);
    left_spans.push(Span::raw(" ".repeat(pad)));
    left_spans.push(Span::styled(right_text, Style::default().fg(Color::Cyan)));

    let bar = Paragraph::new(Line::from(left_spans)).style(Style::default().bg(Color::Black));
    frame.render_widget(bar, area);
}

fn render_viewport(frame: &mut Frame, area: Rect, app: &App) {
    // Only materialize & wrap a bounded tail window of timeline items so CPU & memory stay O(1)
    // regardless of how long the chat history grows.
    let viewport_h = area.height as usize;
    let window_items = (viewport_h * 4 + app.scroll_from_bottom).max(120);
    let start_idx = app.timeline.len().saturating_sub(window_items);

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(app.timeline.len() - start_idx);

    for item in &app.timeline[start_idx..] {
        match item {
            TimelineItem::Chat(msg_idx) => {
                if let Some(msg) = app.store.messages().get(*msg_idx) {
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
                                    "me   ",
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
                                    "peer ",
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

    // Approximate wrapped line count to calculate clean bottom-anchored scroll offset.
    let width = area.width.max(1) as usize;
    let total_visual_lines: usize = lines
        .iter()
        .map(|l| {
            let chars: usize = l.spans.iter().map(|s| s.content.chars().count()).sum();
            chars.max(1).div_ceil(width)
        })
        .sum();

    let max_scroll = total_visual_lines.saturating_sub(viewport_h);
    let scroll_y = max_scroll.saturating_sub(app.scroll_from_bottom) as u16;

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
            Span::styled("─".repeat(left_rule), Style::default().fg(Color::DarkGray)),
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
    let prompt = "> ";
    let line = if app.input.is_empty() {
        Line::from(vec![
            Span::styled(prompt, Style::default().fg(Color::Cyan)),
            Span::styled(
                "Enter: send | /: commands | Ctrl+S: share | Ctrl+Y: copy | Ctrl+Q: quit",
                Style::default().fg(Color::DarkGray),
            ),
        ])
    } else {
        Line::from(vec![
            Span::styled(prompt, Style::default().fg(Color::Cyan)),
            Span::raw(app.input.as_str()),
        ])
    };
    frame.render_widget(Paragraph::new(line), area);

    let cursor_chars = app.input[..app.cursor].chars().count() as u16;
    let cursor_x = (area.x + prompt.len() as u16 + cursor_chars)
        .min(area.x + area.width.saturating_sub(1));
    frame.set_cursor_position(Position::new(cursor_x, area.y));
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
                Span::styled(format!("{:<16}", cmd.usage), cmd_style),
                Span::styled(cmd.description, desc_style),
            ])
            .style(row_style)
        })
        .collect();

    frame.render_widget(Paragraph::new(lines), popup_area);
}
