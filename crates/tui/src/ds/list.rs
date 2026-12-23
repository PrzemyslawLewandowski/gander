use crate::ds::chrome::ModalIntent;
use crate::ds::theme::Theme;
use ratatui::style::{Modifier, Style};
use ratatui::text::Span;
use std::ops::Range;

/// Scrollable single-selection list state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SelectableListState {
    pub selected: usize,
    pub scroll_offset: usize,
}

impl SelectableListState {
    pub fn new(selected: usize) -> Self {
        Self {
            selected,
            scroll_offset: 0,
        }
    }

    /// Clamp `selected` and `scroll_offset` to `len`.
    pub fn clamp(&mut self, len: usize) {
        if len == 0 {
            self.selected = 0;
            self.scroll_offset = 0;
        } else {
            self.selected = self.selected.min(len - 1);
            self.scroll_offset = self.scroll_offset.min(self.selected);
        }
    }

    /// Move selection up by 1, wrapping around to the last item when at 0.
    pub fn move_up(&mut self, len: usize) {
        if len == 0 {
            self.selected = 0;
            return;
        }
        self.selected = if self.selected == 0 {
            len - 1
        } else {
            self.selected - 1
        };
    }

    /// Move selection down by 1, wrapping around to 0 when at the end.
    pub fn move_down(&mut self, len: usize) {
        if len == 0 {
            self.selected = 0;
            return;
        }
        self.selected = (self.selected + 1) % len;
    }

    /// Move selection up by `step` items without wrapping below 0.
    pub fn page_up(&mut self, len: usize, step: usize) {
        if len == 0 {
            self.selected = 0;
            return;
        }
        self.clamp(len);
        self.selected = self.selected.saturating_sub(step.max(1));
    }

    /// Move selection down by `step` items without wrapping past `len - 1`.
    pub fn page_down(&mut self, len: usize, step: usize) {
        if len == 0 {
            self.selected = 0;
            return;
        }
        self.clamp(len);
        self.selected = (self.selected + step.max(1)).min(len - 1);
    }

    /// Compute the visible item range for `max_rows`, adjusting `scroll_offset` to keep `selected` visible.
    pub fn visible_window(&mut self, len: usize, max_rows: usize) -> Range<usize> {
        if len == 0 || max_rows == 0 {
            self.clamp(len);
            return 0..0;
        }
        self.clamp(len);
        if self.selected < self.scroll_offset {
            self.scroll_offset = self.selected;
        } else if self.selected >= self.scroll_offset + max_rows {
            self.scroll_offset = self.selected + 1 - max_rows;
        }
        let max_offset = len.saturating_sub(max_rows);
        self.scroll_offset = self.scroll_offset.min(max_offset);
        let end = (self.scroll_offset + max_rows).min(len);
        self.scroll_offset..end
    }
}

/// Render the leading active/inactive row marker.
pub fn row_marker(selected: bool, intent: ModalIntent, theme: &Theme) -> Span<'static> {
    if selected {
        Span::styled(
            format!("{} ", theme.glyphs.cursor_active),
            Style::default()
                .fg(theme.intent_color(intent))
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled("  ", theme.text_muted())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapping_paging_and_windowing() {
        let mut list = SelectableListState::new(0);
        list.move_up(4);
        assert_eq!(list.selected, 3);
        list.move_down(4);
        assert_eq!(list.selected, 0);

        list.page_down(10, 4);
        assert_eq!(list.selected, 4);
        assert_eq!(list.visible_window(10, 3), 2..5);

        list.page_up(10, 3);
        assert_eq!(list.selected, 1);
        assert_eq!(list.visible_window(10, 3), 1..4);

        list.clamp(0);
        assert_eq!(list.selected, 0);
        assert_eq!(list.visible_window(0, 3), 0..0);
    }
}
