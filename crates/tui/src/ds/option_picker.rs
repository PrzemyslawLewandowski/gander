use crate::ds::ControlOutcome;
use crate::ds::chrome::{KEY_ARROWS, KEY_ENTER, KEY_ESC, KeyHint, ModalFrame, ModalIntent};
use crate::ds::list::{SelectableListState, row_marker};
use crate::ds::theme::Theme;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr;

const OPTION_HINTS: &[KeyHint] = &[
    KeyHint {
        key: KEY_ARROWS,
        label: "select",
    },
    KeyHint {
        key: KEY_ENTER,
        label: "apply",
    },
    KeyHint {
        key: KEY_ESC,
        label: "cancel",
    },
];

/// A single discrete choice in an [`OptionPickerState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OptionItem<T> {
    pub value: T,
    pub label: String,
    pub meta: Option<String>,
    pub description: String,
}

/// Bottom-anchored single-select option picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OptionPickerState<T> {
    pub title: String,
    pub intent: ModalIntent,
    pub items: Vec<OptionItem<T>>,
    pub current_index: Option<usize>,
    pub list: SelectableListState,
}

impl<T> OptionPickerState<T> {
    pub fn new(
        title: impl Into<String>,
        intent: ModalIntent,
        items: Vec<OptionItem<T>>,
        current_index: Option<usize>,
    ) -> Self {
        let mut list = SelectableListState::new(current_index.unwrap_or(0));
        list.clamp(items.len());
        Self {
            title: title.into(),
            intent,
            items,
            current_index,
            list,
        }
    }

    #[allow(dead_code)]
    pub fn selected_index(&self) -> usize {
        self.list.selected
    }

    pub fn selected_item(&self) -> Option<&OptionItem<T>> {
        self.items.get(self.list.selected)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> ControlOutcome<usize> {
        let len = self.items.len();
        match key.code {
            KeyCode::Esc => ControlOutcome::Cancelled,
            KeyCode::Up => {
                self.list.move_up(len);
                ControlOutcome::Consumed
            }
            KeyCode::Down => {
                self.list.move_down(len);
                ControlOutcome::Consumed
            }
            KeyCode::PageUp => {
                self.list.page_up(len, 5);
                ControlOutcome::Consumed
            }
            KeyCode::PageDown => {
                self.list.page_down(len, 5);
                ControlOutcome::Consumed
            }
            KeyCode::Enter => {
                if len == 0 {
                    ControlOutcome::Cancelled
                } else {
                    self.list.clamp(len);
                    ControlOutcome::Submitted(self.list.selected)
                }
            }
            _ => ControlOutcome::Consumed,
        }
    }

    pub fn render(&mut self, frame: &mut Frame, viewport: Rect, theme: &Theme) {
        let len = self.items.len();
        let desired_rows = len.clamp(1, 10) as u16;
        let meta = if len > 0 {
            Some(format!("{}/{}", self.list.selected + 1, len))
        } else {
            None
        };

        let modal = ModalFrame {
            title: self.title.clone(),
            meta,
            intent: self.intent,
            hints: OPTION_HINTS,
        };
        let inner = modal.render(frame, viewport, desired_rows, theme);
        if inner.width == 0 || inner.height == 0 {
            return;
        }

        if self.items.is_empty() {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    "  No options available",
                    theme.text_muted(),
                )))
                .style(theme.overlay()),
                inner,
            );
            return;
        }

        let max_rows = inner.height as usize;
        let window = self.list.visible_window(len, max_rows);
        let label_col = self
            .items
            .iter()
            .map(|it| UnicodeWidthStr::width(it.label.as_str()))
            .max()
            .unwrap_or(0)
            .clamp(8, 22);

        let lines: Vec<Line<'static>> = window
            .map(|idx| {
                let item = &self.items[idx];
                let is_sel = idx == self.list.selected;
                let is_current = self.current_index == Some(idx);
                let row_style = if is_sel {
                    theme.selected_row()
                } else {
                    theme.unselected_row()
                };

                let mut spans = vec![row_marker(is_sel, self.intent, theme)];
                let mark = if is_current {
                    Span::styled(
                        format!("{} ", theme.glyphs.selected_mark),
                        Style::default()
                            .fg(theme.palette.ok)
                            .add_modifier(Modifier::BOLD),
                    )
                } else {
                    Span::styled("  ", row_style)
                };
                spans.push(mark);

                let padded_label = format!("{:<width$}", item.label, width = label_col);
                spans.push(Span::styled(
                    padded_label,
                    if is_sel {
                        row_style
                    } else {
                        theme.text_primary()
                    },
                ));

                if let Some(meta) = &item.meta {
                    spans.push(Span::styled(
                        format!("  {meta}"),
                        Style::default().fg(theme.palette.accent),
                    ));
                }
                if !item.description.is_empty() {
                    spans.push(Span::styled(
                        format!("  {}", item.description),
                        theme.text_muted(),
                    ));
                }

                Line::from(spans).style(row_style)
            })
            .collect();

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

    fn sample_picker() -> OptionPickerState<&'static str> {
        OptionPickerState::new(
            "Video Quality",
            ModalIntent::Media,
            vec![
                OptionItem {
                    value: "low",
                    label: "low".into(),
                    meta: Some("2 Mbps".into()),
                    description: "Battery & relay friendly".into(),
                },
                OptionItem {
                    value: "auto",
                    label: "auto".into(),
                    meta: Some("adaptive".into()),
                    description: "Scales with path & FPS".into(),
                },
                OptionItem {
                    value: "high",
                    label: "high".into(),
                    meta: Some("12 Mbps".into()),
                    description: "Crisp text & UI".into(),
                },
            ],
            Some(1),
        )
    }

    #[test]
    fn option_picker_navigation_and_submit() {
        let mut picker = sample_picker();
        assert_eq!(picker.selected_index(), 1);
        assert_eq!(picker.selected_item().unwrap().value, "auto");

        assert_eq!(
            picker.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
            ControlOutcome::Consumed
        );
        assert_eq!(picker.selected_index(), 2);

        assert_eq!(
            picker.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            ControlOutcome::Submitted(2)
        );
        assert_eq!(
            picker.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            ControlOutcome::Cancelled
        );
    }

    #[test]
    fn option_picker_renders_at_normal_and_collapsed_sizes() {
        for (w, h) in [(80, 24), (50, 12)] {
            for preset in [ThemePreset::NordicDark, ThemePreset::Ansi] {
                let theme = Theme::from_preset(preset);
                let mut picker = sample_picker();
                let backend = TestBackend::new(w, h);
                let mut terminal = Terminal::new(backend).unwrap();
                terminal
                    .draw(|f| picker.render(f, f.area(), &theme))
                    .unwrap();
            }
        }
    }
}
