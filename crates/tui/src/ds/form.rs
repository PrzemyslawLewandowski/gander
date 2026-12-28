use crate::ds::ControlOutcome;
use crate::ds::chrome::{
    KEY_ENTER, KEY_ESC, KEY_TAB, KeyHint, ModalFrame, ModalIntent, sanitize_terminal_inline,
};
use crate::ds::list::row_marker;
use crate::ds::text_input::TextInputState;
use crate::ds::theme::Theme;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const FORM_HINTS: &[KeyHint] = &[
    KeyHint {
        key: KEY_TAB,
        label: "next",
    },
    KeyHint {
        key: KEY_ENTER,
        label: "submit",
    },
    KeyHint {
        key: KEY_ESC,
        label: "cancel",
    },
];

/// A single inline text field inside [`FormModalState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormField {
    pub id: &'static str,
    pub label: String,
    pub required: bool,
    pub input: TextInputState,
}

/// Multi-field inline form modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormModalState {
    pub title: String,
    pub meta: Option<String>,
    pub fields: Vec<FormField>,
    pub focused: usize,
    pub error: Option<String>,
    pub submit_label: String,
}

impl FormModalState {
    pub fn new(
        title: impl Into<String>,
        meta: Option<String>,
        fields: Vec<FormField>,
        submit_label: impl Into<String>,
    ) -> Self {
        Self {
            title: title.into(),
            meta,
            fields,
            focused: 0,
            error: None,
            submit_label: submit_label.into(),
        }
    }

    pub fn set_error(&mut self, err: impl Into<String>) {
        self.error = Some(err.into());
    }

    #[allow(dead_code)]
    pub fn field_value(&self, id: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|f| f.id == id)
            .map(|f| f.input.value())
    }

    fn focus_next(&mut self) {
        if !self.fields.is_empty() {
            self.focused = (self.focused + 1) % self.fields.len();
        }
    }

    fn focus_prev(&mut self) {
        if !self.fields.is_empty() {
            self.focused = if self.focused == 0 {
                self.fields.len() - 1
            } else {
                self.focused - 1
            };
        }
    }

    fn collect_values(&self) -> Vec<(&'static str, String)> {
        self.fields
            .iter()
            .map(|f| (f.id, f.input.value().to_string()))
            .collect()
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> ControlOutcome<Vec<(&'static str, String)>> {
        match key.code {
            KeyCode::Esc => ControlOutcome::Cancelled,
            KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.focus_prev();
                ControlOutcome::Consumed
            }
            KeyCode::Tab | KeyCode::Down => {
                self.focus_next();
                ControlOutcome::Consumed
            }
            KeyCode::BackTab | KeyCode::Up => {
                self.focus_prev();
                ControlOutcome::Consumed
            }
            KeyCode::Enter => {
                if self.focused + 1 < self.fields.len() {
                    let next = &self.fields[self.focused + 1];
                    if next.required && next.input.is_empty() {
                        self.focused += 1;
                        return ControlOutcome::Consumed;
                    }
                }
                ControlOutcome::Submitted(self.collect_values())
            }
            _ => {
                if let Some(field) = self.fields.get_mut(self.focused)
                    && field.input.handle_key(key)
                {
                    self.error = None;
                }
                ControlOutcome::Consumed
            }
        }
    }

    /// Render the inline form and return the `(x, y)` hardware cursor position inside the focused field.
    pub fn render(&self, frame: &mut Frame, viewport: Rect, theme: &Theme) -> Option<(u16, u16)> {
        let error_rows: u16 = if self.error.is_some() { 1 } else { 0 };
        let desired_rows = (self.fields.len() as u16 + error_rows).max(1);
        let intent = if self.error.is_some() {
            ModalIntent::Danger
        } else {
            ModalIntent::Navigation
        };

        let modal = ModalFrame {
            title: self.title.clone(),
            meta: self
                .meta
                .clone()
                .or_else(|| Some(self.submit_label.clone())),
            intent,
            hints: FORM_HINTS,
        };
        let inner = modal.render(frame, viewport, desired_rows, theme);
        if inner.width == 0 || inner.height == 0 {
            return None;
        }

        let label_col = self
            .fields
            .iter()
            .map(|f| UnicodeWidthStr::width(f.label.as_str()) + if f.required { 2 } else { 0 })
            .max()
            .unwrap_or(8)
            .clamp(8, 22);

        // 2 chars marker + label_col + 2 spaces separator
        let prefix_cols = 2 + label_col + 2;
        let input_cols = (inner.width as usize).saturating_sub(prefix_cols).max(1);

        let mut lines: Vec<Line<'static>> = Vec::new();
        let mut cursor_pos: Option<(u16, u16)> = None;

        for (idx, field) in self.fields.iter().enumerate() {
            if lines.len() >= inner.height as usize {
                break;
            }
            let is_focused = idx == self.focused;
            let row_style = if is_focused {
                theme.selected_row()
            } else {
                theme.unselected_row()
            };

            let label_str = if field.required {
                format!("{} *", field.label)
            } else {
                field.label.clone()
            };
            let padded_label = format!("{:<width$}  ", label_str, width = label_col);

            let mut spans = vec![
                row_marker(is_focused, intent, theme),
                Span::styled(
                    padded_label,
                    if is_focused {
                        row_style
                    } else {
                        theme.text_secondary()
                    },
                ),
            ];

            if field.input.is_empty() && !field.input.placeholder.is_empty() {
                let mut ph = String::new();
                let mut ph_cols = 0;
                for ch in field.input.placeholder.chars() {
                    let w = UnicodeWidthChar::width(ch).unwrap_or(0);
                    if ph_cols + w > input_cols {
                        break;
                    }
                    ph.push(ch);
                    ph_cols += w;
                }
                spans.push(Span::styled(ph, theme.placeholder()));
                if is_focused {
                    let cx = inner.x + prefix_cols as u16;
                    let cy = inner.y + lines.len() as u16;
                    cursor_pos = Some((cx.min(inner.x + inner.width - 1), cy));
                }
            } else {
                let (visible, cursor_col) = field.input.visible_slice(input_cols);
                spans.push(Span::styled(
                    visible.to_string(),
                    if is_focused {
                        theme.input().add_modifier(Modifier::BOLD)
                    } else {
                        theme.text_primary()
                    },
                ));
                if is_focused {
                    let cx = inner.x + (prefix_cols + cursor_col) as u16;
                    let cy = inner.y + lines.len() as u16;
                    cursor_pos = Some((cx.min(inner.x + inner.width - 1), cy));
                }
            }

            lines.push(Line::from(spans).style(row_style));
        }

        if let Some(err) = &self.error
            && lines.len() < inner.height as usize
        {
            let safe_err = sanitize_terminal_inline(err);
            lines.push(Line::from(Span::styled(
                format!("  ! {safe_err}"),
                Style::default()
                    .fg(theme.palette.danger)
                    .add_modifier(Modifier::BOLD),
            )));
        }

        frame.render_widget(Paragraph::new(lines).style(theme.overlay()), inner);
        cursor_pos
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ds::theme::ThemePreset;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn sample_form() -> FormModalState {
        FormModalState::new(
            "Add Contact",
            None,
            vec![
                FormField {
                    id: "endpoint_id",
                    label: "Endpoint ID".into(),
                    required: true,
                    input: TextInputState::with_placeholder("paste iroh EndpointId"),
                },
                FormField {
                    id: "alias",
                    label: "Alias".into(),
                    required: false,
                    input: TextInputState::with_placeholder("optional nickname"),
                },
            ],
            "Save",
        )
    }

    #[test]
    fn form_navigation_validation_and_submit() {
        let mut form = sample_form();
        form.set_error("invalid endpoint id");
        assert!(form.error.is_some());

        // Typing clears error
        form.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        assert!(form.error.is_none());
        assert_eq!(form.field_value("endpoint_id"), Some("a"));

        // Tab moves to next field
        form.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(form.focused, 1);
        form.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE));

        // Enter on last field submits
        let outcome = form.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            outcome,
            ControlOutcome::Submitted(vec![
                ("endpoint_id", "a".into()),
                ("alias", "b".into()),
            ])
        );
    }

    #[test]
    fn form_enter_advances_to_empty_required_field() {
        let mut form = FormModalState::new(
            "Two Required",
            None,
            vec![
                FormField {
                    id: "first",
                    label: "First".into(),
                    required: true,
                    input: TextInputState::with_value("ok"),
                },
                FormField {
                    id: "second",
                    label: "Second".into(),
                    required: true,
                    input: TextInputState::new(),
                },
            ],
            "Submit",
        );

        let outcome = form.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(outcome, ControlOutcome::Consumed);
        assert_eq!(form.focused, 1);
    }

    #[test]
    fn form_renders_and_returns_cursor_at_normal_and_collapsed_sizes() {
        for (w, h) in [(80, 24), (50, 12)] {
            for preset in [ThemePreset::NordicDark, ThemePreset::Ansi] {
                let theme = Theme::from_preset(preset);
                let mut form = sample_form();
                form.set_error("bad id");
                let backend = TestBackend::new(w, h);
                let mut terminal = Terminal::new(backend).unwrap();
                let mut cursor = None;
                terminal
                    .draw(|f| {
                        cursor = form.render(f, f.area(), &theme);
                    })
                    .unwrap();
                assert!(cursor.is_some());
            }
        }
    }

    #[test]
    fn form_sanitizes_escape_sequences_in_error_text() {
        let theme = Theme::from_preset(ThemePreset::NordicDark);
        let mut form = sample_form();
        form.set_error("invalid \x1b]52;c;AAAA\x07\x1b[31minput\u{009b}2J");
        let backend = TestBackend::new(60, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| {
                let _ = form.render(f, f.area(), &theme);
            })
            .unwrap();
        for cell in terminal.backend().buffer().content() {
            assert!(
                !cell.symbol().chars().any(|c| c.is_control()),
                "form error leaked control char: {:?}",
                cell.symbol()
            );
        }
    }
}
