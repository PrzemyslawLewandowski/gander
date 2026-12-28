use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Return the previous UTF-8 character boundary strictly before `idx` (or `0`).
pub fn prev_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    if i == 0 {
        return 0;
    }
    i -= 1;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Return the next UTF-8 character boundary strictly after `idx` (or `s.len()`).
pub fn next_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    if i >= s.len() {
        return s.len();
    }
    i += 1;
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

fn clamp_to_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Unified UTF-8 safe text input state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TextInputState {
    pub value: String,
    pub cursor: usize,
    pub placeholder: String,
}

impl TextInputState {
    #[allow(dead_code)]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_placeholder(placeholder: impl Into<String>) -> Self {
        Self {
            value: String::new(),
            cursor: 0,
            placeholder: placeholder.into(),
        }
    }

    pub fn with_value(value: impl Into<String>) -> Self {
        let value = value.into();
        let cursor = value.len();
        Self {
            value,
            cursor,
            placeholder: String::new(),
        }
    }

    pub fn value(&self) -> &str {
        &self.value
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn is_empty(&self) -> bool {
        self.value.is_empty()
    }

    pub fn clear(&mut self) {
        self.value.clear();
        self.cursor = 0;
    }

    pub fn set_value(&mut self, value: String) {
        self.cursor = value.len();
        self.value = value;
    }

    pub fn set_value_and_cursor(&mut self, value: String, cursor: usize) {
        self.cursor = clamp_to_char_boundary(&value, cursor);
        self.value = value;
    }

    pub fn insert_char(&mut self, c: char) {
        let pos = clamp_to_char_boundary(&self.value, self.cursor);
        self.value.insert(pos, c);
        self.cursor = pos + c.len_utf8();
    }

    pub fn backspace(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let prev = prev_char_boundary(&self.value, self.cursor);
        self.value.drain(prev..self.cursor);
        self.cursor = prev;
        true
    }

    pub fn delete(&mut self) -> bool {
        if self.cursor >= self.value.len() {
            return false;
        }
        let next = next_char_boundary(&self.value, self.cursor);
        self.value.drain(self.cursor..next);
        true
    }

    pub fn delete_word_back(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let old = self.cursor;
        self.move_word_left();
        self.value.drain(self.cursor..old);
        true
    }

    pub fn move_left(&mut self) {
        self.cursor = prev_char_boundary(&self.value, self.cursor);
    }

    pub fn move_right(&mut self) {
        self.cursor = next_char_boundary(&self.value, self.cursor);
    }

    pub fn move_word_left(&mut self) {
        let mut idx = clamp_to_char_boundary(&self.value, self.cursor);
        while idx > 0 {
            let prev = prev_char_boundary(&self.value, idx);
            let ch = self.value[prev..idx].chars().next().unwrap_or(' ');
            if !ch.is_whitespace() {
                break;
            }
            idx = prev;
        }
        while idx > 0 {
            let prev = prev_char_boundary(&self.value, idx);
            let ch = self.value[prev..idx].chars().next().unwrap_or(' ');
            if ch.is_whitespace() {
                break;
            }
            idx = prev;
        }
        self.cursor = idx;
    }

    pub fn move_word_right(&mut self) {
        let mut idx = clamp_to_char_boundary(&self.value, self.cursor);
        let len = self.value.len();
        while idx < len {
            let next = next_char_boundary(&self.value, idx);
            let ch = self.value[idx..next].chars().next().unwrap_or(' ');
            if !ch.is_whitespace() {
                break;
            }
            idx = next;
        }
        while idx < len {
            let next = next_char_boundary(&self.value, idx);
            let ch = self.value[idx..next].chars().next().unwrap_or(' ');
            if ch.is_whitespace() {
                break;
            }
            idx = next;
        }
        self.cursor = idx;
    }

    pub fn move_home(&mut self) {
        self.cursor = 0;
    }

    pub fn move_end(&mut self) {
        self.cursor = self.value.len();
    }

    /// Handle standard single-line editing keys. Returns `true` if handled.
    pub fn handle_key(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        match key.code {
            KeyCode::Left if ctrl => {
                self.move_word_left();
                true
            }
            KeyCode::Right if ctrl => {
                self.move_word_right();
                true
            }
            KeyCode::Left => {
                self.move_left();
                true
            }
            KeyCode::Right => {
                self.move_right();
                true
            }
            KeyCode::Home => {
                self.move_home();
                true
            }
            KeyCode::End => {
                self.move_end();
                true
            }
            KeyCode::Backspace => {
                self.backspace();
                true
            }
            KeyCode::Delete => {
                self.delete();
                true
            }
            KeyCode::Char('w') if ctrl && !alt => {
                self.delete_word_back();
                true
            }
            KeyCode::Char('u') if ctrl && !alt => {
                self.clear();
                true
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                self.insert_char(c);
                true
            }
            _ => false,
        }
    }

    /// Return a horizontally scrolled `&str` fitting `max_cols` terminal display columns
    /// and the cursor display-column offset in `0..=max_cols`.
    pub fn visible_slice(&self, max_cols: usize) -> (&str, usize) {
        if max_cols == 0 || self.value.is_empty() {
            return ("", 0);
        }

        let cursor_byte = clamp_to_char_boundary(&self.value, self.cursor);
        let prefix = &self.value[..cursor_byte];
        let cursor_col = UnicodeWidthStr::width(prefix);

        let mut start_byte = 0;
        let mut start_col = 0;
        if cursor_col > max_cols {
            let target_start_col = cursor_col - max_cols;
            for (idx, ch) in prefix.char_indices() {
                if start_col >= target_start_col {
                    start_byte = idx;
                    break;
                }
                start_col += UnicodeWidthChar::width(ch).unwrap_or(0);
                start_byte = idx + ch.len_utf8();
            }
        }

        let mut end_byte = start_byte;
        let mut used_cols = 0;
        for (rel_idx, ch) in self.value[start_byte..].char_indices() {
            let w = UnicodeWidthChar::width(ch).unwrap_or(0);
            if used_cols + w > max_cols {
                break;
            }
            used_cols += w;
            end_byte = start_byte + rel_idx + ch.len_utf8();
        }

        let cursor_offset = UnicodeWidthStr::width(&self.value[start_byte..cursor_byte]);
        (&self.value[start_byte..end_byte], cursor_offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_insert_delete_and_boundaries() {
        let mut input = TextInputState::new();
        input.insert_char('a');
        input.insert_char('🦀');
        input.insert_char('ł');
        assert_eq!(input.value(), "a🦀ł");
        assert_eq!(input.cursor(), "a🦀ł".len());

        input.move_left();
        assert_eq!(input.cursor(), "a🦀".len());
        assert!(input.backspace());
        assert_eq!(input.value(), "ał");
        assert_eq!(input.cursor(), 1);

        assert!(input.delete());
        assert_eq!(input.value(), "a");
        assert!(!input.delete());
    }

    #[test]
    fn word_navigation_ctrl_w_and_ctrl_u() {
        let mut input = TextInputState::with_value("hello   world foo");
        input.move_word_left();
        assert_eq!(input.cursor(), 14); // before "foo"
        input.move_word_left();
        assert_eq!(input.cursor(), 8); // before "world"
        input.move_word_right();
        assert_eq!(input.cursor(), 13); // after "world"

        assert!(input.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL)));
        assert_eq!(input.value(), "hello    foo");

        assert!(input.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL)));
        assert!(input.is_empty());
        assert_eq!(input.cursor(), 0);
    }

    #[test]
    fn visible_slice_scrolls_smoothly() {
        let mut input = TextInputState::with_value("abcdefghij");
        assert_eq!(input.visible_slice(5), ("fghij", 5));

        input.move_home();
        assert_eq!(input.visible_slice(5), ("abcde", 0));

        input.set_value_and_cursor("abcdefghij".into(), 6);
        assert_eq!(input.visible_slice(5), ("bcdef", 5));
    }

    #[test]
    fn visible_slice_tracks_unicode_display_width_for_cjk_emoji_and_combining() {
        // Each CJK char occupies 2 display columns.
        let mut input = TextInputState::with_value("你好世界");
        assert_eq!(input.visible_slice(5), ("世界", 4));
        assert_eq!(input.visible_slice(4), ("世界", 4));

        input.move_home();
        assert_eq!(input.visible_slice(5), ("你好", 0));

        // Emoji (width 2) + ASCII (width 1)
        let mut emoji = TextInputState::with_value("a🦀b");
        assert_eq!(emoji.visible_slice(4), ("a🦀b", 4));
        emoji.move_left(); // cursor before 'b' -> col 3
        assert_eq!(emoji.visible_slice(4), ("a🦀b", 3));
        assert_eq!(emoji.visible_slice(3), ("a🦀", 3));

        // Combining mark (width 0) stays attached to its base character inside max_cols=1.
        let mut combining = TextInputState::with_value("e\u{0301}x");
        combining.move_home();
        assert_eq!(combining.visible_slice(1), ("e\u{0301}", 0));
    }
}
