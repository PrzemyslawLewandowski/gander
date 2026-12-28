use crate::ds::chrome::{KEY_ARROWS, KEY_ESC, KEY_LR, KEY_SPACE, KeyHint, ModalFrame, ModalIntent};
use crate::ds::list::{SelectableListState, row_marker};
use crate::ds::theme::Theme;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr;

const TOGGLE_HINTS: &[KeyHint] = &[
    KeyHint {
        key: KEY_ARROWS,
        label: "row",
    },
    KeyHint {
        key: KEY_SPACE,
        label: "toggle",
    },
    KeyHint {
        key: KEY_LR,
        label: "cycle",
    },
    KeyHint {
        key: KEY_ESC,
        label: "close",
    },
];

/// Value kind for a [`ToggleRow`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToggleRowKind {
    Bool { value: bool },
    Cycle { options: Vec<String>, index: usize },
}

/// A single setting row inside [`ToggleListState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToggleRow {
    pub id: &'static str,
    pub section: Option<&'static str>,
    pub label: String,
    pub description: String,
    pub kind: ToggleRowKind,
}

/// Event returned by [`ToggleListState::handle_key`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToggleEvent {
    Consumed,
    Changed(&'static str),
    Closed,
}

/// Bottom-anchored sectioned settings sheet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToggleListState {
    pub title: String,
    pub meta: Option<String>,
    pub rows: Vec<ToggleRow>,
    pub list: SelectableListState,
}

impl ToggleListState {
    pub fn new(title: impl Into<String>, meta: Option<String>, rows: Vec<ToggleRow>) -> Self {
        let mut list = SelectableListState::new(0);
        list.clamp(rows.len());
        Self {
            title: title.into(),
            meta,
            rows,
            list,
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> ToggleEvent {
        let len = self.rows.len();
        match key.code {
            KeyCode::Esc => ToggleEvent::Closed,
            KeyCode::Up => {
                self.list.move_up(len);
                ToggleEvent::Consumed
            }
            KeyCode::Down => {
                self.list.move_down(len);
                ToggleEvent::Consumed
            }
            KeyCode::Char(' ') | KeyCode::Enter | KeyCode::Right => self.step_current(true),
            KeyCode::Left => self.step_current(false),
            _ => ToggleEvent::Consumed,
        }
    }

    fn step_current(&mut self, forward: bool) -> ToggleEvent {
        let Some(row) = self.rows.get_mut(self.list.selected) else {
            return ToggleEvent::Consumed;
        };
        match &mut row.kind {
            ToggleRowKind::Bool { value } => {
                *value = !*value;
                ToggleEvent::Changed(row.id)
            }
            ToggleRowKind::Cycle { options, index } => {
                if options.is_empty() {
                    return ToggleEvent::Consumed;
                }
                if forward {
                    *index = (*index + 1) % options.len();
                } else if *index == 0 {
                    *index = options.len() - 1;
                } else {
                    *index -= 1;
                }
                ToggleEvent::Changed(row.id)
            }
        }
    }

    pub fn row_bool(&self, id: &str) -> Option<bool> {
        self.rows.iter().find(|r| r.id == id).and_then(|r| match r.kind {
            ToggleRowKind::Bool { value } => Some(value),
            ToggleRowKind::Cycle { .. } => None,
        })
    }

    #[allow(dead_code)]
    pub fn row_cycle_index(&self, id: &str) -> Option<usize> {
        self.rows.iter().find(|r| r.id == id).and_then(|r| match &r.kind {
            ToggleRowKind::Cycle { index, .. } => Some(*index),
            ToggleRowKind::Bool { .. } => None,
        })
    }

    pub fn row_cycle_value(&self, id: &str) -> Option<&str> {
        self.rows.iter().find(|r| r.id == id).and_then(|r| match &r.kind {
            ToggleRowKind::Cycle { options, index } => options.get(*index).map(String::as_str),
            ToggleRowKind::Bool { .. } => None,
        })
    }

    pub fn render(&mut self, frame: &mut Frame, viewport: Rect, theme: &Theme) {
        let section_count = self
            .rows
            .iter()
            .filter_map(|r| r.section)
            .collect::<Vec<_>>()
            .len();
        let desired_rows = (self.rows.len() + section_count).clamp(1, 12) as u16;

        let modal = ModalFrame {
            title: self.title.clone(),
            meta: self.meta.clone(),
            intent: ModalIntent::Navigation,
            hints: TOGGLE_HINTS,
        };
        let inner = modal.render(frame, viewport, desired_rows, theme);
        if inner.width == 0 || inner.height == 0 {
            return;
        }

        if self.rows.is_empty() {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    "  No settings",
                    theme.text_muted(),
                )))
                .style(theme.overlay()),
                inner,
            );
            return;
        }

        let max_rows = inner.height as usize;
        // Reserve room for section headers when height allows.
        let show_sections = max_rows > self.rows.len();
        let row_budget = if show_sections {
            max_rows.saturating_sub(section_count).max(1)
        } else {
            max_rows
        };
        let window = self.list.visible_window(self.rows.len(), row_budget);

        let label_col = self
            .rows
            .iter()
            .map(|r| UnicodeWidthStr::width(r.label.as_str()))
            .max()
            .unwrap_or(0)
            .clamp(10, 24);

        let mut lines: Vec<Line<'static>> = Vec::new();
        for idx in window {
            let row = &self.rows[idx];
            if show_sections && let Some(sec) = row.section {
                lines.push(Line::from(Span::styled(
                    format!("  {sec}"),
                    Style::default()
                        .fg(theme.palette.accent)
                        .add_modifier(Modifier::BOLD),
                )));
            }

            let is_sel = idx == self.list.selected;
            let row_style = if is_sel {
                theme.selected_row()
            } else {
                theme.unselected_row()
            };

            let mut spans = vec![
                row_marker(is_sel, ModalIntent::Navigation, theme),
                Span::styled(
                    format!("{:<width$}  ", row.label, width = label_col),
                    if is_sel {
                        row_style
                    } else {
                        theme.text_primary()
                    },
                ),
            ];

            match &row.kind {
                ToggleRowKind::Bool { value } => {
                    if *value {
                        spans.push(Span::styled(
                            format!("{} Enabled", theme.glyphs.check_on),
                            Style::default()
                                .fg(theme.palette.ok)
                                .add_modifier(Modifier::BOLD),
                        ));
                    } else {
                        spans.push(Span::styled(
                            format!("{} Disabled", theme.glyphs.check_off),
                            theme.text_muted(),
                        ));
                    }
                }
                ToggleRowKind::Cycle { options, index } => {
                    let val = options.get(*index).map(String::as_str).unwrap_or("—");
                    spans.push(Span::styled(
                        format!(
                            "{} {} {}",
                            theme.glyphs.cycle_l, val, theme.glyphs.cycle_r
                        ),
                        Style::default()
                            .fg(theme.palette.accent)
                            .add_modifier(Modifier::BOLD),
                    ));
                }
            }

            if !row.description.is_empty() {
                spans.push(Span::styled(
                    format!("  {}", row.description),
                    theme.text_muted(),
                ));
            }

            lines.push(Line::from(spans).style(row_style));
        }

        frame.render_widget(Paragraph::new(lines).style(theme.overlay()), inner);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ds::theme::ThemePreset;
    use crossterm::event::KeyModifiers;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn sample_toggles() -> ToggleListState {
        ToggleListState::new(
            "Settings",
            Some("saved automatically".into()),
            vec![
                ToggleRow {
                    id: "live_bitrate",
                    section: Some("Appearance"),
                    label: "Live bitrate".into(),
                    description: "Show 1s kbps in status bar".into(),
                    kind: ToggleRowKind::Bool { value: false },
                },
                ToggleRow {
                    id: "fps",
                    section: Some("Video"),
                    label: "Target FPS".into(),
                    description: "Capture frame rate".into(),
                    kind: ToggleRowKind::Cycle {
                        options: vec!["15".into(), "30".into(), "60".into()],
                        index: 1,
                    },
                },
            ],
        )
    }

    #[test]
    fn toggle_and_cycle_events() {
        let mut list = sample_toggles();
        assert_eq!(list.row_bool("live_bitrate"), Some(false));
        assert_eq!(
            list.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)),
            ToggleEvent::Changed("live_bitrate")
        );
        assert_eq!(list.row_bool("live_bitrate"), Some(true));

        list.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(list.row_cycle_value("fps"), Some("30"));
        assert_eq!(
            list.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)),
            ToggleEvent::Changed("fps")
        );
        assert_eq!(list.row_cycle_index("fps"), Some(2));
        assert_eq!(list.row_cycle_value("fps"), Some("60"));

        assert_eq!(
            list.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
            ToggleEvent::Changed("fps")
        );
        assert_eq!(list.row_cycle_value("fps"), Some("30"));

        assert_eq!(
            list.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            ToggleEvent::Closed
        );
    }

    #[test]
    fn toggle_list_renders_at_normal_and_collapsed_sizes() {
        for (w, h) in [(80, 24), (50, 12)] {
            for preset in [ThemePreset::NordicDark, ThemePreset::Ansi] {
                let theme = Theme::from_preset(preset);
                let mut list = sample_toggles();
                let backend = TestBackend::new(w, h);
                let mut terminal = Terminal::new(backend).unwrap();
                terminal
                    .draw(|f| list.render(f, f.area(), &theme))
                    .unwrap();
            }
        }
    }
}
