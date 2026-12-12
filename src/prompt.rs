#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PromptState {
    pub text: String,
    /// Character index in `0..=self.text.chars().count()`.
    pub cursor: usize,
}

impl PromptState {
    pub fn new(initial: impl Into<String>) -> Self {
        let text = initial.into();
        let cursor = text.chars().count();
        Self { text, cursor }
    }

    pub fn empty() -> Self {
        Self::default()
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    fn byte_index(&self) -> usize {
        self.text
            .char_indices()
            .nth(self.cursor)
            .map(|(idx, _)| idx)
            .unwrap_or(self.text.len())
    }

    pub fn split_at_cursor(&self) -> (&str, &str) {
        let idx = self.byte_index();
        self.text.split_at(idx)
    }

    pub fn insert(&mut self, c: char) {
        let idx = self.byte_index();
        self.text.insert(idx, c);
        self.cursor += 1;
    }

    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let end = self.byte_index();
        self.cursor -= 1;
        let start = self.byte_index();
        self.text.drain(start..end);
    }

    pub fn delete(&mut self) {
        let char_count = self.text.chars().count();
        if self.cursor >= char_count {
            return;
        }
        let start = self.byte_index();
        if let Some(ch) = self.text[start..].chars().next() {
            self.text.drain(start..start + ch.len_utf8());
        }
    }

    pub fn move_left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn move_right(&mut self) {
        let len = self.text.chars().count();
        if self.cursor < len {
            self.cursor += 1;
        }
    }

    pub fn move_home(&mut self) {
        self.cursor = 0;
    }

    pub fn move_end(&mut self) {
        self.cursor = self.text.chars().count();
    }

    pub fn clear_to_start(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let idx = self.byte_index();
        self.text.drain(..idx);
        self.cursor = 0;
    }

    pub fn delete_word(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let chars: Vec<char> = self.text.chars().collect();
        let mut target = self.cursor;
        // Skip trailing whitespace / separators before cursor.
        while target > 0 && is_word_sep(chars[target - 1]) {
            target -= 1;
        }
        // Delete word characters back to the previous separator.
        while target > 0 && !is_word_sep(chars[target - 1]) {
            target -= 1;
        }
        let end = self.byte_index();
        self.cursor = target;
        let start = self.byte_index();
        self.text.drain(start..end);
    }
}

fn is_word_sep(c: char) -> bool {
    c.is_whitespace() || matches!(c, '/' | '.' | '-' | '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supports_utf8_cursor_navigation_and_editing() {
        let mut p = PromptState::new("café.txt");
        assert_eq!(p.cursor, 8);

        p.move_left();
        p.move_left();
        p.move_left();
        p.move_left();
        assert_eq!(p.split_at_cursor(), ("café", ".txt"));

        p.insert('2');
        assert_eq!(p.as_str(), "café2.txt");

        p.delete();
        assert_eq!(p.as_str(), "café2txt");

        p.move_home();
        p.insert('_');
        assert_eq!(p.as_str(), "_café2txt");

        p.move_end();
        p.backspace();
        assert_eq!(p.as_str(), "_café2tx");
    }

    #[test]
    fn supports_ctrl_u_and_ctrl_w() {
        let mut p = PromptState::new("alpha_beta_gamma");
        p.delete_word();
        assert_eq!(p.as_str(), "alpha_beta_");
        p.delete_word();
        assert_eq!(p.as_str(), "alpha_");

        p.move_end();
        p.insert('x');
        p.move_left();
        p.clear_to_start();
        assert_eq!(p.as_str(), "x");
        assert_eq!(p.cursor, 0);
    }
}
