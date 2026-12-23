use crate::ds::theme::Theme;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph};

pub const KEY_ARROWS: &str = "↑↓";
pub const KEY_ENTER: &str = "⏎";
pub const KEY_ESC: &str = "esc";
pub const KEY_TAB: &str = "tab";
pub const KEY_SPACE: &str = "spc";
pub const KEY_LR: &str = "←→";

/// Semantic intent governing modal chrome border, title, and active marker colors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModalIntent {
    Navigation,
    Media,
    Caution,
    Danger,
}

/// A compact footer key hint (`key` chip + `label` description).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyHint {
    pub key: &'static str,
    pub label: &'static str,
}

/// Format footer key hints using symbol keycaps and muted labels.
pub fn key_hints_spans(hints: &[KeyHint], theme: &Theme) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    for (idx, hint) in hints.iter().enumerate() {
        if idx > 0 {
            spans.push(Span::styled("  ", theme.text_muted()));
        } else {
            spans.push(Span::styled(" ", theme.text_muted()));
        }
        spans.push(Span::styled(format!(" {} ", hint.key), theme.keycap()));
        spans.push(Span::styled(format!(" {}", hint.label), theme.text_muted()));
    }
    if !hints.is_empty() {
        spans.push(Span::styled(" ", theme.text_muted()));
    }
    spans
}

/// Computed outer and inner rectangles for a bottom-anchored modal frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModalGeometry {
    pub outer: Rect,
    pub inner: Rect,
    pub collapsed: bool,
}

/// Bottom-anchored rounded-card modal shell with responsive small-terminal collapse.
pub struct ModalFrame<'a> {
    pub title: String,
    pub meta: Option<String>,
    pub intent: ModalIntent,
    pub hints: &'a [KeyHint],
}

impl<'a> ModalFrame<'a> {
    /// Compute bottom-anchored modal geometry within `viewport`.
    /// Collapses horizontal margins and side borders when `width < 60 || height < 14`.
    pub fn layout(viewport: Rect, desired_body_rows: u16) -> ModalGeometry {
        if viewport.width == 0 || viewport.height == 0 {
            return ModalGeometry {
                outer: Rect::default(),
                inner: Rect::default(),
                collapsed: true,
            };
        }

        let collapsed = viewport.width < 60 || viewport.height < 14;
        let total_height = desired_body_rows.saturating_add(2).min(viewport.height);
        let y = viewport.y + viewport.height.saturating_sub(total_height);

        if collapsed {
            let outer = Rect {
                x: viewport.x,
                y,
                width: viewport.width,
                height: total_height,
            };
            let inner = Rect {
                x: outer.x,
                y: outer.y.saturating_add(1).min(outer.y + outer.height),
                width: outer.width,
                height: outer.height.saturating_sub(2),
            };
            ModalGeometry {
                outer,
                inner,
                collapsed: true,
            }
        } else {
            let outer = Rect {
                x: viewport.x + 1,
                y,
                width: viewport.width.saturating_sub(2),
                height: total_height,
            };
            let inner = Rect {
                x: outer.x + 1,
                y: outer.y + 1,
                width: outer.width.saturating_sub(2),
                height: outer.height.saturating_sub(2),
            };
            ModalGeometry {
                outer,
                inner,
                collapsed: false,
            }
        }
    }

    /// Render the modal card chrome and return the inner body [`Rect`].
    pub fn render(
        &self,
        frame: &mut Frame,
        viewport: Rect,
        desired_body_rows: u16,
        theme: &Theme,
    ) -> Rect {
        let geom = Self::layout(viewport, desired_body_rows);
        if geom.outer.width == 0 || geom.outer.height == 0 {
            return geom.inner;
        }

        frame.render_widget(Clear, geom.outer);
        let intent_color = theme.intent_color(self.intent);

        if !geom.collapsed {
            let mut block = Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(intent_color))
                .style(theme.overlay())
                .title_top(Line::from(Span::styled(
                    format!(" {} ", self.title),
                    Style::default()
                        .fg(intent_color)
                        .add_modifier(Modifier::BOLD),
                )));

            if let Some(meta) = &self.meta {
                block = block.title_top(
                    Line::from(Span::styled(format!(" {meta} "), theme.text_muted()))
                        .right_aligned(),
                );
            }

            if !self.hints.is_empty() {
                block = block.title_bottom(Line::from(key_hints_spans(self.hints, theme)));
            }

            frame.render_widget(block, geom.outer);
        } else {
            // Collapsed mode: fill overlay surface, draw full-width top rule + title/meta and bottom hints.
            frame.render_widget(Block::default().style(theme.overlay()), geom.outer);

            let top_rect = Rect {
                x: geom.outer.x,
                y: geom.outer.y,
                width: geom.outer.width,
                height: 1,
            };
            let title_text = format!(" {} ", self.title);
            let meta_text = self
                .meta
                .as_deref()
                .map(|m| format!(" {m} "))
                .unwrap_or_default();
            let used = title_text.chars().count() + meta_text.chars().count();
            let rule_len = (geom.outer.width as usize).saturating_sub(used);
            let rule = theme.glyphs.rule_h.repeat(rule_len);

            let mut top_spans = vec![
                Span::styled(
                    title_text,
                    Style::default()
                        .fg(intent_color)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(rule, Style::default().fg(intent_color)),
            ];
            if !meta_text.is_empty() {
                top_spans.push(Span::styled(meta_text, theme.text_muted()));
            }
            frame.render_widget(
                Paragraph::new(Line::from(top_spans)).style(theme.overlay()),
                top_rect,
            );

            if geom.outer.height >= 2 && !self.hints.is_empty() {
                let bottom_rect = Rect {
                    x: geom.outer.x,
                    y: geom.outer.y + geom.outer.height - 1,
                    width: geom.outer.width,
                    height: 1,
                };
                frame.render_widget(
                    Paragraph::new(Line::from(key_hints_spans(self.hints, theme)))
                        .style(theme.overlay()),
                    bottom_rect,
                );
            }
        }

        geom.inner
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_collapses_on_small_terminals_and_never_panics() {
        let normal = ModalFrame::layout(Rect::new(0, 0, 80, 24), 6);
        assert!(!normal.collapsed);
        assert_eq!(normal.outer, Rect::new(1, 16, 78, 8));
        assert_eq!(normal.inner, Rect::new(2, 17, 76, 6));

        let narrow = ModalFrame::layout(Rect::new(0, 0, 50, 12), 6);
        assert!(narrow.collapsed);
        assert_eq!(narrow.outer, Rect::new(0, 4, 50, 8));
        assert_eq!(narrow.inner, Rect::new(0, 5, 50, 6));

        let tiny = ModalFrame::layout(Rect::new(0, 0, 10, 4), 10);
        assert!(tiny.collapsed);
        assert_eq!(tiny.outer, Rect::new(0, 0, 10, 4));
        assert_eq!(tiny.inner, Rect::new(0, 1, 10, 2));

        let zero = ModalFrame::layout(Rect::new(0, 0, 0, 0), 5);
        assert!(zero.collapsed);
        assert_eq!(zero.outer, Rect::default());
    }

    #[test]
    fn modal_frame_renders_at_normal_and_collapsed_sizes() {
        use crate::ds::theme::ThemePreset;
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let hints = [
            KeyHint {
                key: KEY_ARROWS,
                label: "move",
            },
            KeyHint {
                key: KEY_ESC,
                label: "close",
            },
        ];
        for (w, h) in [(80, 24), (50, 12)] {
            for preset in [ThemePreset::NordicDark, ThemePreset::Ansi] {
                let theme = Theme::from_preset(preset);
                let modal = ModalFrame {
                    title: "Test Modal".into(),
                    meta: Some("1/3".into()),
                    intent: ModalIntent::Navigation,
                    hints: &hints,
                };
                let backend = TestBackend::new(w, h);
                let mut terminal = Terminal::new(backend).unwrap();
                terminal
                    .draw(|f| {
                        let inner = modal.render(f, f.area(), 4, &theme);
                        assert!(inner.width > 0 && inner.height > 0);
                    })
                    .unwrap();
            }
        }
    }
}
