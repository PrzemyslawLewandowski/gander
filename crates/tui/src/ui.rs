use crate::app::{App, NoticeLevel, TimelineItem};
use crate::commands::SlashCommand;
use crate::ds::badge::{BadgeIntent, badge_span, status_dot};
use crate::ds::chrome::{
    KEY_ARROWS, KEY_ENTER, KEY_ESC, KEY_TAB, KeyHint, ModalFrame, ModalIntent,
    sanitize_terminal_inline, sanitize_terminal_multiline,
};
use crate::ds::list::{SelectableListState, row_marker};
use crate::ds::theme::Theme;
use crate::modal::{ActiveModal, ContactPickerState, DomainOptionPicker, PickerEntry};
use crate::platform::format_local_hhmm;
use crate::worker::ShareMode;
use gander_core::config::AppConfig;
use gander_core::net::ConnState;
use gander_core::storage::Sender;
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const MAX_PICKER_ROWS: usize = 10;

const COMMAND_HINTS: &[KeyHint] = &[
    KeyHint {
        key: KEY_ARROWS,
        label: "select",
    },
    KeyHint {
        key: KEY_TAB,
        label: "complete",
    },
    KeyHint {
        key: KEY_ENTER,
        label: "run",
    },
    KeyHint {
        key: KEY_ESC,
        label: "dismiss",
    },
];

const PICKER_HINTS: &[KeyHint] = &[
    KeyHint {
        key: KEY_ARROWS,
        label: "select",
    },
    KeyHint {
        key: KEY_ENTER,
        label: "confirm",
    },
    KeyHint {
        key: KEY_ESC,
        label: "cancel",
    },
];

pub fn draw(frame: &mut Frame, app: &mut App) {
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

    let theme = app.theme.clone();
    match &mut app.modal {
        ActiveModal::ContactPicker(picker) => {
            render_contact_picker(frame, chunks[1], picker, &theme);
        }
        ActiveModal::Confirm(confirm) => {
            confirm.render(frame, chunks[1], &theme);
        }
        ActiveModal::OptionPicker(picker) => match picker {
            DomainOptionPicker::Quality(state) => state.render(frame, chunks[1], &theme),
            DomainOptionPicker::Fps(state) => state.render(frame, chunks[1], &theme),
            DomainOptionPicker::Theme { state, .. } => state.render(frame, chunks[1], &theme),
            DomainOptionPicker::X11Monitor { state, .. } => {
                state.render(frame, chunks[1], &theme)
            }
        },
        ActiveModal::Settings(settings) => {
            settings.render(frame, chunks[1], &theme);
        }
        ActiveModal::Form(form) => {
            if let Some((x, y)) = form.state.render(frame, chunks[1], &theme) {
                frame.set_cursor_position(Position::new(x, y));
            }
        }
        ActiveModal::None => {
            let matches = app.active_command_matches();
            if !matches.is_empty() {
                render_command_popup(frame, chunks[1], &matches, app.cmd_selected, &theme);
            }
        }
    }
}

fn conn_badge(state: ConnState) -> (bool, &'static str, BadgeIntent) {
    match state {
        ConnState::DirectP2p => (true, "P2P", BadgeIntent::Ok),
        ConnState::Relay => (true, "Relay", BadgeIntent::Warn),
        ConnState::Offline => (false, "Offline", BadgeIntent::Muted),
    }
}

fn render_status_bar(frame: &mut Frame, area: Rect, app: &App) {
    let theme = &app.theme;
    let mut left_spans: Vec<Span<'static>> = Vec::new();
    let sep = Span::styled(" │ ", theme.text_muted());

    if let Some(view) = app.active_view() {
        let (online, state_short, state_intent) = conn_badge(view.conn_state);
        let outbox = app.outbox_len();
        let outbox_style = if outbox > 0 {
            Style::default()
                .fg(theme.palette.warn)
                .add_modifier(Modifier::BOLD)
        } else {
            theme.text_secondary()
        };

        left_spans.push(status_dot(online, state_intent, theme));
        left_spans.push(Span::raw(" "));
        left_spans.push(Span::styled(
            sanitize_terminal_inline(&view.alias),
            theme.text_primary().add_modifier(Modifier::BOLD),
        ));
        left_spans.push(Span::raw(" "));
        left_spans.push(badge_span(state_short, state_intent, theme));
        left_spans.push(sep.clone());
        left_spans.push(Span::styled(format!("Outbox: {outbox}"), outbox_style));
    } else {
        left_spans.push(status_dot(false, BadgeIntent::Muted, theme));
        left_spans.push(Span::raw(" "));
        left_spans.push(Span::styled(
            "gander",
            theme.text_primary().add_modifier(Modifier::BOLD),
        ));
        left_spans.push(sep.clone());
        left_spans.push(Span::styled("No contacts", theme.text_muted()));
    }

    // Active video / ring state badge.
    let bitrate_suffix = if app.config.tui.show_live_bitrate {
        app.active_live_bitrate_label()
            .map(|b| format!(" · {b}"))
            .unwrap_or_default()
    } else {
        String::new()
    };

    match app.worker.mode() {
        ShareMode::Sharing => {
            let who = sanitize_terminal_inline(
                &app.active_video_peer
                    .map(|id| app.contact_alias(id))
                    .unwrap_or_else(|| "peer".into()),
            );
            left_spans.push(sep.clone());
            left_spans.push(badge_span(
                format!("SHARING {who}{bitrate_suffix}"),
                BadgeIntent::Media,
                theme,
            ));
        }
        ShareMode::Viewing => {
            let who = sanitize_terminal_inline(
                &app.active_video_peer
                    .map(|id| app.contact_alias(id))
                    .unwrap_or_else(|| "peer".into()),
            );
            left_spans.push(sep.clone());
            left_spans.push(badge_span(
                format!("VIEWING {who}{bitrate_suffix}"),
                BadgeIntent::Media,
                theme,
            ));
        }
        ShareMode::Idle => {
            if let Some(offer) = app.outgoing_share_offer {
                let who = sanitize_terminal_inline(&app.contact_alias(offer.peer_id));
                left_spans.push(sep.clone());
                left_spans.push(badge_span(
                    format!("RINGING {who}"),
                    BadgeIntent::Warn,
                    theme,
                ));
            } else if let Some(view) = app.active_view()
                && view.peer_share.is_some()
            {
                let safe_alias = sanitize_terminal_inline(&view.alias);
                left_spans.push(sep.clone());
                left_spans.push(badge_span(
                    format!("{safe_alias} sharing: /view"),
                    BadgeIntent::Warn,
                    theme,
                ));
            }
        }
    }

    // Ambient background badges (only rendered when non-empty).
    let offers = app.incoming_share_offers();
    if let Some((_, first_alias)) = offers.first() {
        let safe_first = sanitize_terminal_inline(first_alias);
        let extra = if offers.len() > 1 {
            format!(" +{}", offers.len() - 1)
        } else {
            String::new()
        };
        left_spans.push(sep.clone());
        left_spans.push(badge_span(
            format!("CALL: {safe_first}{extra}"),
            BadgeIntent::Media,
            theme,
        ));
    }

    let (unread_total, latest_unread) = app.background_unread_summary();
    if unread_total > 0
        && let Some(alias) = latest_unread
    {
        let safe_alias = sanitize_terminal_inline(alias);
        left_spans.push(sep.clone());
        left_spans.push(badge_span(
            format!("+{unread_total}: {safe_alias}"),
            BadgeIntent::Warn,
            theme,
        ));
    }

    let req_count = app.pending_request_count();
    if req_count > 0 {
        left_spans.push(sep);
        left_spans.push(badge_span(
            format!("? {req_count} req"),
            BadgeIntent::Warn,
            theme,
        ));
    }

    let right_text = app.active_codecs().status_label();
    let left_len: usize = left_spans
        .iter()
        .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
        .sum();
    let right_len = UnicodeWidthStr::width(right_text.as_str());
    let total_w = area.width as usize;

    if total_w > left_len + right_len + 2 {
        let pad = total_w.saturating_sub(left_len + right_len + 1);
        left_spans.push(Span::raw(" ".repeat(pad)));
        left_spans.push(Span::styled(
            right_text,
            Style::default().fg(theme.palette.accent),
        ));
    }

    let bar = Paragraph::new(Line::from(left_spans)).style(theme.bar());
    frame.render_widget(bar, area);
}

fn truncate_ellipsis(s: &str, max_cols: usize) -> String {
    if UnicodeWidthStr::width(s) <= max_cols {
        return s.to_string();
    }
    if max_cols == 0 {
        return String::new();
    }
    if max_cols == 1 {
        return "…".to_string();
    }
    let budget = max_cols - 1;
    let mut out = String::new();
    let mut used = 0;
    for ch in s.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > budget {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

fn wrapped_line_count(line: &Line<'_>, width: usize) -> usize {
    if width == 0 {
        return 1;
    }
    let mut lines = 1usize;
    let mut col = 0usize;
    let mut word_w = 0usize;
    let mut word_chars: Vec<usize> = Vec::new();

    let flush_word = |lines: &mut usize, col: &mut usize, word_w: &mut usize, word_chars: &mut Vec<usize>| {
        if *word_w == 0 {
            return;
        }
        if *word_w <= width {
            if *col > 0 && *col + *word_w > width {
                *lines += 1;
                *col = *word_w;
            } else {
                *col += *word_w;
            }
        } else {
            if *col > 0 {
                *lines += 1;
                *col = 0;
            }
            for &cw in word_chars.iter() {
                if *col > 0 && *col + cw > width {
                    *lines += 1;
                    *col = cw;
                } else {
                    *col += cw;
                }
            }
        }
        *word_w = 0;
        word_chars.clear();
    };

    for span in &line.spans {
        for ch in span.content.chars() {
            let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
            if ch.is_whitespace() {
                flush_word(&mut lines, &mut col, &mut word_w, &mut word_chars);
                if col > 0 && col + cw > width {
                    lines += 1;
                    col = cw;
                } else {
                    col += cw;
                }
            } else {
                word_w += cw;
                word_chars.push(cw);
            }
        }
    }
    flush_word(&mut lines, &mut col, &mut word_w, &mut word_chars);
    lines
}

fn pad_to_width(s: &str, target_cols: usize) -> String {
    let w = UnicodeWidthStr::width(s);
    if w >= target_cols {
        s.to_string()
    } else {
        let mut out = String::with_capacity(s.len() + (target_cols - w));
        out.push_str(s);
        for _ in 0..(target_cols - w) {
            out.push(' ');
        }
        out
    }
}

fn render_viewport(frame: &mut Frame, area: Rect, app: &mut App) {
    let theme = app.theme.clone();
    let timeline = app.active_timeline();
    let messages = app.messages();
    let scroll_from_bottom = app.active_scroll_from_bottom();

    let peer_label = app
        .active_alias()
        .map(|a| truncate_ellipsis(&sanitize_terminal_inline(a), 12))
        .unwrap_or_else(|| "peer".to_string());
    let col_w = UnicodeWidthStr::width(peer_label.as_str()).max(4) + 1;
    let me_col = pad_to_width("me", col_w);
    let peer_col = pad_to_width(&peer_label, col_w);
    let cont_pad = " ".repeat(6 + col_w);

    let viewport_h = area.height as usize;
    let window_items = (viewport_h * 4 + scroll_from_bottom).max(120);
    let start_idx = timeline.len().saturating_sub(window_items);

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(timeline.len() - start_idx);

    for item in &timeline[start_idx..] {
        match item {
            TimelineItem::Chat(msg_idx) => {
                if let Some(msg) = messages.get(*msg_idx) {
                    let hhmm = format_local_hhmm(msg.ts);
                    let body_lines = sanitize_terminal_multiline(&msg.body);
                    let last_idx = body_lines.len().saturating_sub(1);
                    match msg.sender {
                        Sender::Me => {
                            let (status_glyph, status_color) = if msg.acked {
                                (theme.glyphs.ack_ok, theme.palette.ok)
                            } else {
                                (theme.glyphs.ack_pending, theme.palette.warn)
                            };
                            for (i, line_text) in body_lines.into_iter().enumerate() {
                                let mut spans = if i == 0 {
                                    vec![
                                        Span::styled(format!("{hhmm} "), theme.text_muted()),
                                        Span::styled(
                                            me_col.clone(),
                                            Style::default()
                                                .fg(theme.palette.accent)
                                                .add_modifier(Modifier::BOLD),
                                        ),
                                        Span::styled(line_text, theme.text_primary()),
                                    ]
                                } else {
                                    vec![
                                        Span::raw(cont_pad.clone()),
                                        Span::styled(line_text, theme.text_primary()),
                                    ]
                                };
                                if i == last_idx {
                                    spans.push(Span::styled(
                                        format!(" {status_glyph}"),
                                        Style::default().fg(status_color),
                                    ));
                                }
                                lines.push(Line::from(spans));
                            }
                        }
                        Sender::Peer => {
                            for (i, line_text) in body_lines.into_iter().enumerate() {
                                let spans = if i == 0 {
                                    vec![
                                        Span::styled(format!("{hhmm} "), theme.text_muted()),
                                        Span::styled(
                                            peer_col.clone(),
                                            Style::default()
                                                .fg(theme.palette.ok)
                                                .add_modifier(Modifier::BOLD),
                                        ),
                                        Span::styled(line_text, theme.text_primary()),
                                    ]
                                } else {
                                    vec![
                                        Span::raw(cont_pad.clone()),
                                        Span::styled(line_text, theme.text_primary()),
                                    ]
                                };
                                lines.push(Line::from(spans));
                            }
                        }
                    }
                }
            }
            TimelineItem::Notice { level, text, .. } => {
                let (prefix, style) = match level {
                    NoticeLevel::Info => ("· ", theme.text_muted()),
                    NoticeLevel::Warning => (
                        "! ",
                        Style::default()
                            .fg(theme.palette.warn)
                            .add_modifier(Modifier::BOLD),
                    ),
                    NoticeLevel::Error => (
                        "✗ ",
                        Style::default()
                            .fg(theme.palette.danger)
                            .add_modifier(Modifier::BOLD),
                    ),
                };
                for subline in sanitize_terminal_multiline(text) {
                    lines.push(Line::from(vec![
                        Span::styled(prefix, style),
                        Span::styled(subline, style),
                    ]));
                }
            }
        }
    }

    let width = area.width.max(1) as usize;
    let total_visual_lines: usize = lines.iter().map(|l| wrapped_line_count(l, width)).sum();

    let max_scroll = total_visual_lines.saturating_sub(viewport_h);
    let clamped_scroll = scroll_from_bottom.min(max_scroll);
    app.set_active_scroll_from_bottom(clamped_scroll);
    let scroll_y = u16::try_from(max_scroll.saturating_sub(clamped_scroll)).unwrap_or(u16::MAX);

    let para = Paragraph::new(lines)
        .style(theme.base())
        .wrap(Wrap { trim: false })
        .scroll((scroll_y, 0));
    frame.render_widget(para, area);
}

fn render_separator(frame: &mut Frame, area: Rect, app: &App) {
    let theme = &app.theme;
    let w = area.width as usize;
    let line = if let Some(toast) = app.active_toast() {
        let safe_toast = sanitize_terminal_inline(toast);
        let label = format!(" {} {safe_toast} ", theme.glyphs.ack_ok);
        let label_len = UnicodeWidthStr::width(label.as_str());
        let left_rule = w.saturating_sub(label_len);
        Line::from(vec![
            Span::styled(
                theme.glyphs.rule_h.repeat(left_rule),
                Style::default().fg(theme.palette.border_subtle),
            ),
            Span::styled(label, Style::default().fg(theme.palette.accent)),
        ])
    } else {
        Line::from(Span::styled(
            theme.glyphs.rule_h.repeat(w),
            Style::default().fg(theme.palette.border_subtle),
        ))
    };
    frame.render_widget(Paragraph::new(line).style(theme.base()), area);
}

fn render_input(frame: &mut Frame, area: Rect, app: &App) {
    let theme = &app.theme;
    let (prompt_spans, prompt_col_len) = if let Some(alias) = app.active_alias() {
        let (online, _, intent) = conn_badge(app.active_conn_state());
        let short_alias = truncate_ellipsis(&sanitize_terminal_inline(alias), 16);
        let sep = format!(" {} ", theme.glyphs.prompt_sep);
        let dot = status_dot(online, intent, theme);
        let len = UnicodeWidthStr::width(dot.content.as_ref())
            + 1
            + UnicodeWidthStr::width(short_alias.as_str())
            + UnicodeWidthStr::width(sep.as_str());
        (
            vec![
                dot,
                Span::raw(" "),
                Span::styled(short_alias, theme.prompt()),
                Span::styled(sep, theme.prompt()),
            ],
            len,
        )
    } else {
        let sep = format!("gander {} ", theme.glyphs.prompt_sep);
        let len = UnicodeWidthStr::width(sep.as_str());
        (vec![Span::styled(sep, theme.prompt())], len)
    };

    let avail_cols = (area.width as usize).saturating_sub(prompt_col_len).max(1);
    let mut spans = prompt_spans;
    let cursor_offset = if app.input.is_empty() {
        let hint = if app.active_alias().is_some() {
            app.input.placeholder.as_str()
        } else {
            "Type /add or /id to get started | /: commands"
        };
        spans.push(Span::styled(
            truncate_ellipsis(hint, avail_cols),
            theme.placeholder(),
        ));
        0
    } else {
        let (visible, col) = app.input.visible_slice(avail_cols);
        spans.push(Span::styled(visible.to_string(), theme.text_primary()));
        col
    };

    frame.render_widget(Paragraph::new(Line::from(spans)).style(theme.bar()), area);

    if app.modal.is_none() {
        let cursor_x = (area.x + prompt_col_len as u16 + cursor_offset as u16)
            .min(area.x + area.width.saturating_sub(1));
        frame.set_cursor_position(Position::new(cursor_x, area.y));
    }
}

fn render_command_popup(
    frame: &mut Frame,
    viewport: Rect,
    matches: &[&'static SlashCommand],
    selected: usize,
    theme: &Theme,
) {
    if viewport.height < 3 || matches.is_empty() {
        return;
    }

    let desired_rows = matches.len().clamp(1, MAX_PICKER_ROWS) as u16;
    let modal = ModalFrame {
        title: "Commands".into(),
        meta: Some(format!("{} matches", matches.len())),
        intent: ModalIntent::Navigation,
        hints: COMMAND_HINTS,
    };
    let inner = modal.render(frame, viewport, desired_rows, theme);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let mut list_state = SelectableListState::new(selected);
    let window = list_state.visible_window(matches.len(), inner.height as usize);
    let usage_col = matches[window.clone()]
        .iter()
        .map(|c| UnicodeWidthStr::width(c.usage))
        .max()
        .unwrap_or(16)
        .clamp(16, 30);

    let lines: Vec<Line<'static>> = window
        .map(|idx| {
            let cmd = matches[idx];
            let is_sel = idx == list_state.selected;
            let row_style = if is_sel {
                theme.selected_row()
            } else {
                theme.unselected_row()
            };
            let cmd_style = Style::default()
                .fg(theme.palette.accent)
                .add_modifier(if is_sel {
                    Modifier::BOLD
                } else {
                    Modifier::empty()
                });
            let desc_style = if is_sel {
                row_style
            } else {
                theme.text_muted()
            };

            Line::from(vec![
                row_marker(is_sel, ModalIntent::Navigation, theme),
                Span::styled(format!("{}  ", pad_to_width(cmd.usage, usage_col)), cmd_style),
                Span::styled(cmd.description, desc_style),
            ])
            .style(row_style)
        })
        .collect();

    frame.render_widget(Paragraph::new(lines).style(theme.overlay()), inner);
}

fn render_contact_picker(
    frame: &mut Frame,
    viewport: Rect,
    picker: &mut ContactPickerState,
    theme: &Theme,
) {
    if viewport.height < 3 {
        return;
    }

    let filtered_indices = picker.filtered_indices();
    let max_list_rows = (viewport.height as usize)
        .saturating_sub(3)
        .clamp(1, MAX_PICKER_ROWS);
    let list_rows = filtered_indices.len().clamp(1, max_list_rows);
    let desired_body_rows = (1 + list_rows) as u16;

    let modal = ModalFrame {
        title: picker.purpose.header_prefix().trim().to_string(),
        meta: Some(format!(
            "[{}/{}]",
            filtered_indices.len(),
            picker.entries.len()
        )),
        intent: ModalIntent::Navigation,
        hints: PICKER_HINTS,
    };
    let inner = modal.render(frame, viewport, desired_body_rows, theme);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let w = inner.width as usize;
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(inner.height as usize);

    // Filter row: `/ <visible_slice>`
    let filter_prefix = "/ ";
    let avail_query = w.saturating_sub(filter_prefix.len()).max(1);
    let (visible_query, cursor_col) = picker.query.visible_slice(avail_query);
    let query_line = if picker.query.is_empty() {
        Line::from(vec![
            Span::styled(filter_prefix, theme.prompt()),
            Span::styled("type to filter...", theme.placeholder()),
        ])
    } else {
        Line::from(vec![
            Span::styled(filter_prefix, theme.prompt()),
            Span::styled(
                visible_query.to_string(),
                theme.input().add_modifier(Modifier::BOLD),
            ),
        ])
    };
    lines.push(query_line.style(theme.input()));

    let avail_list_rows = (inner.height as usize).saturating_sub(1);
    if filtered_indices.is_empty() {
        if avail_list_rows > 0 {
            lines.push(Line::from(Span::styled(
                "  No matching contacts.",
                theme.text_muted(),
            )));
        }
    } else if avail_list_rows > 0 {
        let window = picker
            .list
            .visible_window(filtered_indices.len(), avail_list_rows);
        for pos in window {
            let entry = &picker.entries[filtered_indices[pos]];
            let is_sel = pos == picker.list.selected;
            let row_style = if is_sel {
                theme.selected_row()
            } else {
                theme.unselected_row()
            };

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
                    let (online, path_lbl, state_intent) = conn_badge(*conn_state);
                    let safe_alias = sanitize_terminal_inline(alias);
                    let mut spans = vec![
                        row_marker(is_sel, ModalIntent::Navigation, theme),
                        status_dot(online, state_intent, theme),
                        Span::raw(" "),
                        Span::styled(
                            pad_to_width(&truncate_ellipsis(&safe_alias, 14), 14),
                            row_style,
                        ),
                    ];

                    if let Some(adv) = advertised_name
                        && !adv.eq_ignore_ascii_case(alias)
                    {
                        let safe_adv = sanitize_terminal_inline(adv);
                        spans.push(Span::styled(
                            format!("({}) ", truncate_ellipsis(&safe_adv, 12)),
                            theme.text_muted(),
                        ));
                    }
                    if *has_incoming_offer {
                        spans.push(badge_span("CALL", BadgeIntent::Media, theme));
                        spans.push(Span::raw(" "));
                    } else if *is_sharing_to_us {
                        spans.push(badge_span("SHARING", BadgeIntent::Media, theme));
                        spans.push(Span::raw(" "));
                    }
                    if *unread_count > 0 {
                        spans.push(badge_span(
                            format!("+{unread_count}"),
                            BadgeIntent::Warn,
                            theme,
                        ));
                        spans.push(Span::raw(" "));
                    }
                    if *outbox_count > 0 {
                        spans.push(badge_span(
                            format!("…{outbox_count}"),
                            BadgeIntent::Warn,
                            theme,
                        ));
                        spans.push(Span::raw(" "));
                    }
                    if *is_active {
                        spans.push(Span::styled(
                            "* ",
                            Style::default().fg(theme.palette.accent),
                        ));
                    } else if *is_previous {
                        spans.push(Span::styled("↩ ", theme.text_muted()));
                    }

                    let used: usize = spans
                        .iter()
                        .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
                        .sum();
                    let path_badge = badge_span(path_lbl, state_intent, theme);
                    let right_w = UnicodeWidthStr::width(path_badge.content.as_ref()) + 1;
                    let avail_preview = w.saturating_sub(used + right_w + 1);
                    if avail_preview >= 6
                        && let Some(text) = preview
                    {
                        let safe_preview = sanitize_terminal_inline(text);
                        let snippet = truncate_ellipsis(&safe_preview, avail_preview);
                        let snip_len = UnicodeWidthStr::width(snippet.as_str());
                        spans.push(Span::styled(snippet, theme.text_muted()));
                        let pad = w.saturating_sub(used + snip_len + right_w);
                        spans.push(Span::raw(" ".repeat(pad)));
                    } else {
                        let pad = w.saturating_sub(used + right_w);
                        spans.push(Span::raw(" ".repeat(pad)));
                    }
                    spans.push(path_badge);
                    spans.push(Span::raw(" "));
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
                        .map(|n| format!("{} ({short_id}…)", sanitize_terminal_inline(n)))
                        .unwrap_or_else(|| format!("{short_id}…"));
                    lines.push(
                        Line::from(vec![
                            row_marker(is_sel, ModalIntent::Caution, theme),
                            Span::styled(
                                "? ",
                                Style::default()
                                    .fg(theme.palette.warn)
                                    .add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(
                                pad_to_width(&truncate_ellipsis(&label, 24), 24),
                                row_style,
                            ),
                            badge_span("request", BadgeIntent::Warn, theme),
                        ])
                        .style(row_style),
                    );
                }
                PickerEntry::BlockedPeer { peer_id } => {
                    let id_str = peer_id.to_string();
                    let max_id = w.saturating_sub(16).max(8);
                    lines.push(
                        Line::from(vec![
                            row_marker(is_sel, ModalIntent::Danger, theme),
                            Span::styled(
                                "⊘ ",
                                Style::default()
                                    .fg(theme.palette.danger)
                                    .add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(
                                format!("{} ", truncate_ellipsis(&id_str, max_id)),
                                row_style,
                            ),
                            badge_span("blocked", BadgeIntent::Danger, theme),
                        ])
                        .style(row_style),
                    );
                }
            }
        }
    }

    frame.render_widget(Paragraph::new(lines).style(theme.overlay()), inner);

    let cursor_x = (inner.x + filter_prefix.len() as u16 + cursor_col as u16)
        .min(inner.x + inner.width.saturating_sub(1));
    frame.set_cursor_position(Position::new(cursor_x, inner.y));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_and_pad_respect_wide_unicode_columns() {
        // "你好世界" is 4 chars / 8 display columns.
        assert_eq!(truncate_ellipsis("你好世界", 8), "你好世界");
        // Budget 5 cols -> 4 cols ("你好") + 1 col ("…") = 5 cols.
        let trunc = truncate_ellipsis("你好世界", 5);
        assert_eq!(trunc, "你好…");
        assert_eq!(UnicodeWidthStr::width(trunc.as_str()), 5);
        // Budget 4 cols -> 2 cols ("你") + 1 col ("…") = 3 cols (never splits a 2-col glyph).
        let trunc4 = truncate_ellipsis("你好世界", 4);
        assert_eq!(trunc4, "你…");
        assert_eq!(UnicodeWidthStr::width(trunc4.as_str()), 3);

        // Padding "太郎" (4 display cols) to 6 cols adds 2 spaces, not 4.
        let padded = pad_to_width("太郎", 6);
        assert_eq!(padded, "太郎  ");
        assert_eq!(UnicodeWidthStr::width(padded.as_str()), 6);
    }
}
