//! A single-line text buffer with a cursor, used for the username and
//! password fields. The cursor is a *character* index (not a byte index), so
//! editing in the middle of non-ASCII text stays on char boundaries.

#[derive(Default)]
pub struct TextField {
    text: String,
    /// Number of characters before the cursor, `0..=char_count`.
    cursor: usize,
}

impl TextField {
    pub fn from_text(text: String) -> Self {
        let cursor = text.chars().count();
        TextField { text, cursor }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn char_count(&self) -> usize {
        self.text.chars().count()
    }

    /// Characters before the cursor.
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    fn byte_index(&self, chars: usize) -> usize {
        self.text
            .char_indices()
            .nth(chars)
            .map_or(self.text.len(), |(i, _)| i)
    }

    pub fn insert(&mut self, c: char) {
        let at = self.byte_index(self.cursor);
        self.text.insert(at, c);
        self.cursor += 1;
    }

    /// Deletes the character before the cursor.
    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let at = self.byte_index(self.cursor - 1);
        self.text.remove(at);
        self.cursor -= 1;
    }

    /// Deletes the character under the cursor.
    pub fn delete(&mut self) {
        if self.cursor >= self.char_count() {
            return;
        }
        let at = self.byte_index(self.cursor);
        self.text.remove(at);
    }

    pub fn left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn right(&mut self) {
        self.cursor = (self.cursor + 1).min(self.char_count());
    }

    pub fn home(&mut self) {
        self.cursor = 0;
    }

    pub fn end(&mut self) {
        self.cursor = self.char_count();
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(s: &str) -> TextField {
        let mut f = TextField::default();
        s.chars().for_each(|c| f.insert(c));
        f
    }

    #[test]
    fn typing_appends_and_moves_the_cursor() {
        let f = typed("abc");
        assert_eq!(f.text(), "abc");
        assert_eq!(f.cursor(), 3);
    }

    #[test]
    fn inserts_at_the_cursor() {
        let mut f = typed("ac");
        f.left();
        f.insert('b');
        assert_eq!(f.text(), "abc");
        assert_eq!(f.cursor(), 2);
    }

    #[test]
    fn backspace_deletes_before_and_delete_deletes_under_the_cursor() {
        let mut f = typed("abcd");
        f.left();
        f.left();
        f.backspace();
        assert_eq!((f.text(), f.cursor()), ("acd", 1));
        f.delete();
        assert_eq!((f.text(), f.cursor()), ("ad", 1));
    }

    #[test]
    fn edits_at_the_edges_do_nothing() {
        let mut f = typed("a");
        f.delete();
        assert_eq!(f.text(), "a");
        f.home();
        f.backspace();
        f.left();
        assert_eq!((f.text(), f.cursor()), ("a", 0));
        f.end();
        f.right();
        assert_eq!(f.cursor(), 1);
    }

    #[test]
    fn handles_multibyte_characters() {
        let mut f = typed("äöü");
        f.left();
        f.backspace();
        assert_eq!((f.text(), f.cursor()), ("äü", 1));
        f.insert('€');
        assert_eq!(f.text(), "ä€ü");
    }

    #[test]
    fn clear_empties_the_field() {
        let mut f = typed("secret");
        f.left();
        f.clear();
        assert!(f.is_empty());
        assert_eq!(f.cursor(), 0);
    }

    #[test]
    fn from_text_puts_the_cursor_at_the_end() {
        assert_eq!(TextField::from_text("bob".into()).cursor(), 3);
    }
}
