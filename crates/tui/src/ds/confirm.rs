use crate::ds::ControlOutcome;
use crate::ds::chrome::{
    KEY_ARROWS, KEY_ENTER, KEY_ESC, KeyHint, ModalFrame, ModalIntent, sanitize_terminal_inline,
};
use crate::ds::list::{SelectableListState, row_marker};
use crate::ds::theme::Theme;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

const CONFIRM_HINTS: &[KeyHint] = &[
    KeyHint {
        key: KEY_ARROWS,
        label: "choose",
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

/// A single option inside a [`ConfirmDialogState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmItem<T> {
    pub label: String,
    pub action: T,
    pub destructive: bool,
}

/// Multi-option confirmation dialog with intent escalation for destructive choices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmDialogState<T> {
    pub title: String,
    pub detail: Option<String>,
    pub intent: ModalIntent,
    pub options: Vec<ConfirmItem<T>>,
    pub list: SelectableListState,
}

impl<T> ConfirmDialogState<T> {
    pub fn new(
        title: impl Into<String>,
        detail: Option<String>,
        intent: ModalIntent,
        options: Vec<ConfirmItem<T>>,
    ) -> Self {
        let mut list = SelectableListState::new(0);
        list.clamp(options.len());
        Self {
            title: title.into(),
            detail,
            intent,
            options,
            list,
        }
    }

    pub fn selected_item(&self) -> Option<&ConfirmItem<T>> {
        self.options.get(self.list.selected)
    }

    /// Escalate chrome intent to `Danger` whenever the focused option is destructive.
    pub fn effective_intent(&self) -> ModalIntent {
        if self.selected_item().is_some_and(|item| item.destructive) {
            ModalIntent::Danger
        } else {
            self.intent
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> ControlOutcome<usize> {
        let len = self.options.len();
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
        let detail_rows: u16 = if self.detail.is_some() { 2 } else { 0 };
        let option_rows = self.options.len().clamp(1, 8) as u16;
        let desired_rows = detail_rows + option_rows;

        let effective = self.effective_intent();
        let modal = ModalFrame {
            title: self.title.clone(),
            meta: None,
            intent: effective,
            hints: CONFIRM_HINTS,
        };
        let inner = modal.render(frame, viewport, desired_rows, theme);
        if inner.width == 0 || inner.height == 0 {
            return;
        }

        let mut lines: Vec<Line<'static>> = Vec::new();
        if let Some(detail) = &self.detail
            && inner.height >= 2
        {
            let safe_detail = sanitize_terminal_inline(detail);
            lines.push(Line::from(Span::styled(
                format!("  {safe_detail}"),
                theme.text_secondary(),
            )));
            if inner.height >= 3 {
                lines.push(Line::from(""));
            }
        }

        let avail_for_options = (inner.height as usize).saturating_sub(lines.len());
        let window = self
            .list
            .visible_window(self.options.len(), avail_for_options);

        for idx in window {
            let item = &self.options[idx];
            let is_sel = idx == self.list.selected;
            let row_style = if is_sel {
                theme.selected_row()
            } else {
                theme.unselected_row()
            };

            let label_style = if item.destructive {
                Style::default()
                    .fg(theme.palette.danger)
                    .add_modifier(if is_sel {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    })
            } else if is_sel {
                row_style
            } else {
                theme.text_primary()
            };

            lines.push(
                Line::from(vec![
                    row_marker(is_sel, effective, theme),
                    Span::styled(sanitize_terminal_inline(&item.label), label_style),
                ])
                .style(row_style),
            );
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

    fn sample_confirm() -> ConfirmDialogState<&'static str> {
        ConfirmDialogState::new(
            "Remove Contact",
            Some("Remove Alice from your contact list?".into()),
            ModalIntent::Caution,
            vec![
                ConfirmItem {
                    label: "Remove contact (keep chat history)".into(),
                    action: "keep",
                    destructive: false,
                },
                ConfirmItem {
                    label: "Remove contact & delete chat history".into(),
                    action: "purge",
                    destructive: true,
                },
                ConfirmItem {
                    label: "Cancel".into(),
                    action: "cancel",
                    destructive: false,
                },
            ],
        )
    }

    #[test]
    fn confirm_escalates_intent_on_destructive_option() {
        let mut dlg = sample_confirm();
        assert_eq!(dlg.effective_intent(), ModalIntent::Caution);

        dlg.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(dlg.effective_intent(), ModalIntent::Danger);

        assert_eq!(
            dlg.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            ControlOutcome::Submitted(1)
        );
    }

    #[test]
    fn confirm_renders_at_normal_and_collapsed_sizes() {
        for (w, h) in [(80, 24), (50, 12)] {
            for preset in [ThemePreset::NordicDark, ThemePreset::Ansi] {
                let theme = Theme::from_preset(preset);
                let mut dlg = sample_confirm();
                let backend = TestBackend::new(w, h);
                let mut terminal = Terminal::new(backend).unwrap();
                terminal.draw(|f| dlg.render(f, f.area(), &theme)).unwrap();
            }
        }
    }

    #[test]
    fn confirm_sanitizes_escape_sequences_in_option_labels() {
        use crate::ds::theme::ThemePreset;
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let theme = Theme::from_preset(ThemePreset::NordicDark);
        let mut dlg = ConfirmDialogState::new(
            "Confirm",
            None,
            ModalIntent::Caution,
            vec![ConfirmItem {
                label: "Accept \x1b]52;c;AAAA\x07\x1b[31mPeer\u{009b}2J".into(),
                action: "ok",
                destructive: false,
            }],
        );
        let backend = TestBackend::new(60, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| dlg.render(f, f.area(), &theme)).unwrap();
        for cell in terminal.backend().buffer().content() {
            assert!(
                !cell.symbol().chars().any(|c| c.is_control()),
                "confirm option leaked control char: {:?}",
                cell.symbol()
            );
        }
    }
}
