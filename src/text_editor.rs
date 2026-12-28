//! A small multi-line text editor with a real cursor, shared by the query
//! field of `:@sql` and by `:@notes`. Knows nothing about drawing except how
//! wide it was last drawn, so Up/Down follow the rows the user sees.

use std::{cell::Cell, ops::Range};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

const UNDO_LIMIT: usize = 200;
const PAGE_ROWS: isize = 10;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EditorKey {
    Ignored,
    Moved,
    Changed,
}

#[derive(Default)]
pub struct TextEditor {
    text: String,
    /// Byte offset, always on a char boundary.
    cursor: usize,
    width: Cell<usize>,
    undo: Vec<(String, usize)>,
    /// The last edit typed part of a word: more of it undoes together.
    typing: bool,
}

/// Whether Ctrl is a command here. AltGr arrives as Ctrl+Alt on Windows, and
/// that is still typing.
pub fn is_ctrl(key: &KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL) && !key.modifiers.contains(KeyModifiers::ALT)
}

pub fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

impl TextEditor {
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Loads another text: cursor at the end and nothing to undo.
    pub fn set(&mut self, text: String) {
        self.cursor = text.len();
        self.text = text;
        self.undo.clear();
        self.typing = false;
    }

    /// The keys any text field understands. The rest is up to the caller.
    pub fn handle_key(&mut self, key: KeyEvent) -> EditorKey {
        let ctrl = is_ctrl(&key);
        let before = self.text.len();
        match key.code {
            KeyCode::Char('z') if ctrl => {
                return if self.undo() {
                    EditorKey::Changed
                } else {
                    EditorKey::Moved
                };
            }
            KeyCode::Char(c) if !ctrl => self.insert(c),
            KeyCode::Enter => self.newline(),
            KeyCode::Backspace => self.backspace(),
            KeyCode::Delete => self.delete(),
            code => {
                match code {
                    KeyCode::Left if ctrl => self.word_left(),
                    KeyCode::Right if ctrl => self.word_right(),
                    KeyCode::Home if ctrl => self.cursor = 0,
                    KeyCode::End if ctrl => self.cursor = self.text.len(),
                    KeyCode::Left => self.left(),
                    KeyCode::Right => self.right(),
                    KeyCode::Up => self.move_row(-1),
                    KeyCode::Down => self.move_row(1),
                    KeyCode::PageUp => self.move_row(-PAGE_ROWS),
                    KeyCode::PageDown => self.move_row(PAGE_ROWS),
                    KeyCode::Home => self.home(),
                    KeyCode::End => self.end(),
                    _ => return EditorKey::Ignored,
                }
                self.typing = false;
                return EditorKey::Moved;
            }
        }
        if self.text.len() == before {
            EditorKey::Moved
        } else {
            EditorKey::Changed
        }
    }

    fn remember(&mut self) {
        if self.undo.len() == UNDO_LIMIT {
            self.undo.remove(0);
        }
        self.undo.push((self.text.clone(), self.cursor));
    }

    fn undo(&mut self) -> bool {
        let Some((text, cursor)) = self.undo.pop() else {
            return false;
        };
        self.text = text;
        self.cursor = cursor;
        self.typing = false;
        true
    }

    /// Replaces `range` (byte offsets) and leaves the cursor after it. Every
    /// edit goes through here.
    pub fn replace(&mut self, range: Range<usize>, with: &str) {
        self.remember();
        self.typing = false;
        self.cursor = range.start + with.len();
        self.text.replace_range(range, with);
    }

    fn insert(&mut self, c: char) {
        if self.typing && is_word(c) {
            self.text.insert(self.cursor, c);
            self.cursor += c.len_utf8();
            return;
        }
        self.replace(self.cursor..self.cursor, c.encode_utf8(&mut [0; 4]));
        self.typing = is_word(c);
    }

    /// Starts a new line with the indentation of the current one.
    fn newline(&mut self) {
        let line = self.text[..self.cursor].rsplit('\n').next().unwrap_or("");
        let indent: String = line
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();
        self.replace(self.cursor..self.cursor, &format!("\n{indent}"));
    }

    /// Inserts pasted text as it is, without adding indentation.
    pub fn paste(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        self.replace(self.cursor..self.cursor, &text);
    }

    fn backspace(&mut self) {
        if let Some(c) = self.text[..self.cursor].chars().next_back() {
            self.replace(self.cursor - c.len_utf8()..self.cursor, "");
        }
    }

    fn delete(&mut self) {
        if let Some(c) = self.text[self.cursor..].chars().next() {
            self.replace(self.cursor..self.cursor + c.len_utf8(), "");
        }
    }

    fn left(&mut self) {
        if let Some(c) = self.text[..self.cursor].chars().next_back() {
            self.cursor -= c.len_utf8();
        }
    }

    fn right(&mut self) {
        if let Some(c) = self.text[self.cursor..].chars().next() {
            self.cursor += c.len_utf8();
        }
    }

    fn word_left(&mut self) {
        let before = self.text[..self.cursor].trim_end_matches(|c| !is_word(c));
        self.cursor = before.trim_end_matches(is_word).len();
    }

    fn word_right(&mut self) {
        let after = self.text[self.cursor..].trim_start_matches(is_word);
        self.cursor = self.text.len() - after.trim_start_matches(|c| !is_word(c)).len();
    }

    fn home(&mut self) {
        self.cursor = self.text[..self.cursor].rfind('\n').map_or(0, |at| at + 1);
    }

    fn end(&mut self) {
        self.cursor = self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |at| self.cursor + at);
    }

    /// Moves the cursor `delta` rows as drawn, keeping its column and
    /// stopping at the first and last rows.
    fn move_row(&mut self, delta: isize) {
        let rows = self.rows(self.width.get());
        let (row, column) = self.position(&rows);
        let target = row.saturating_add_signed(delta).min(rows.len() - 1);
        if target == row {
            return;
        }
        let (start, end) = rows[target];
        let line = &self.text[start..end];
        let mut at = line
            .char_indices()
            .nth(column)
            .map_or(end, |(i, _)| start + i);
        // The end of a wrapped row is drawn as the start of the next one.
        let wrapped = end < self.text.len() && !self.text[end..].starts_with('\n');
        if at == end && wrapped {
            at = line
                .char_indices()
                .next_back()
                .map_or(start, |(i, _)| start + i);
        }
        self.cursor = at;
    }

    pub fn set_width(&self, width: usize) {
        self.width.set(width);
    }

    /// The text as drawn in `width` columns: one byte range per row, broken
    /// at newlines and, for long lines, after the last space that fits.
    pub fn rows(&self, width: usize) -> Vec<(usize, usize)> {
        let width = if width == 0 { usize::MAX } else { width };
        let mut rows = Vec::new();
        let mut start = 0;
        let mut count = 0;
        // Where the row could be broken, and how many chars go before it.
        let mut space: Option<(usize, usize)> = None;
        for (at, c) in self.text.char_indices() {
            if c == '\n' {
                rows.push((start, at));
                start = at + 1;
                count = 0;
                space = None;
                continue;
            }
            if count == width {
                let (cut, taken) = space.take().unwrap_or((at, count));
                rows.push((start, cut));
                start = cut;
                count -= taken;
            }
            count += 1;
            if c == ' ' {
                space = Some((at + 1, count));
            }
        }
        rows.push((start, self.text.len()));
        // A full last row leaves no cell for the cursor after it.
        if count == width {
            rows.push((self.text.len(), self.text.len()));
        }
        rows
    }

    /// Row and column of the cursor within `rows`.
    pub fn position(&self, rows: &[(usize, usize)]) -> (usize, usize) {
        let row = rows
            .iter()
            .rposition(|(start, _)| *start <= self.cursor)
            .unwrap_or(0);
        let start = rows.get(row).map_or(0, |(start, _)| *start);
        (row, self.text[start..self.cursor].chars().count())
    }

    /// Columns taken by the line numbers and the space after them.
    pub fn gutter(&self) -> usize {
        (self.text.matches('\n').count() + 1).to_string().len() + 1
    }

    /// The number to draw on the row starting at `start`: none when it only
    /// continues a line that wrapped.
    pub fn line_number(&self, start: usize) -> Option<usize> {
        let before = &self.text[..start];
        (before.is_empty() || before.ends_with('\n')).then(|| before.matches('\n').count() + 1)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// An editor holding `text`, with the cursor where the `|` is.
    pub fn at(text: &str) -> TextEditor {
        TextEditor {
            cursor: text.find('|').unwrap(),
            text: text.replace('|', ""),
            ..TextEditor::default()
        }
    }

    pub fn shown(editor: &TextEditor) -> String {
        let (before, after) = editor.text.split_at(editor.cursor);
        format!("{before}|{after}")
    }

    fn press(editor: &mut TextEditor, code: KeyCode) -> EditorKey {
        editor.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn ctrl(editor: &mut TextEditor, code: KeyCode) -> EditorKey {
        editor.handle_key(KeyEvent::new(code, KeyModifiers::CONTROL))
    }

    #[test]
    fn edits_happen_at_the_cursor_and_respect_accents() {
        let mut editor = at("año| = 1");
        press(&mut editor, KeyCode::Left);
        press(&mut editor, KeyCode::Backspace);
        press(&mut editor, KeyCode::Char('ñ'));
        assert_eq!(press(&mut editor, KeyCode::Char('í')), EditorKey::Changed);
        assert_eq!(shown(&editor), "añí|o = 1");
        press(&mut editor, KeyCode::Delete);
        assert_eq!(shown(&editor), "añí| = 1");
        ctrl(&mut editor, KeyCode::Right);
        assert_eq!(shown(&editor), "añí = |1");
        ctrl(&mut editor, KeyCode::Left);
        assert_eq!(shown(&editor), "|añí = 1");
        assert_eq!(press(&mut editor, KeyCode::Left), EditorKey::Moved);
        assert_eq!(press(&mut editor, KeyCode::Backspace), EditorKey::Moved);
        press(&mut editor, KeyCode::End);
        press(&mut editor, KeyCode::Right);
        press(&mut editor, KeyCode::Delete);
        assert_eq!(shown(&editor), "añí = 1|");
        assert_eq!(press(&mut editor, KeyCode::Tab), EditorKey::Ignored);
    }

    #[test]
    fn undo_takes_back_a_word_at_a_time() {
        let mut editor = at("|");
        for c in "uno dos".chars() {
            press(&mut editor, KeyCode::Char(c));
        }
        editor.paste("\r\nx");
        ctrl(&mut editor, KeyCode::Char('z'));
        assert_eq!(shown(&editor), "uno dos|");
        ctrl(&mut editor, KeyCode::Char('z'));
        assert_eq!(shown(&editor), "uno |");
        ctrl(&mut editor, KeyCode::Char('z'));
        ctrl(&mut editor, KeyCode::Char('z'));
        assert_eq!(shown(&editor), "|");
        assert_eq!(ctrl(&mut editor, KeyCode::Char('z')), EditorKey::Moved);
    }

    #[test]
    fn newline_keeps_the_indentation_and_paste_does_not_add_any() {
        let mut editor = at("WHERE a\n  AND b| c");
        press(&mut editor, KeyCode::Enter);
        assert_eq!(shown(&editor), "WHERE a\n  AND b\n  | c");
        let mut editor = at("  |");
        editor.paste("SELECT 1\r\nFROM t\rLIMIT 1");
        assert_eq!(shown(&editor), "  SELECT 1\nFROM t\nLIMIT 1|");
    }

    #[test]
    fn home_and_end_stay_on_the_line() {
        let mut editor = at("uno\ndo|s\ntres");
        press(&mut editor, KeyCode::Home);
        assert_eq!(shown(&editor), "uno\n|dos\ntres");
        press(&mut editor, KeyCode::End);
        assert_eq!(shown(&editor), "uno\ndos|\ntres");
        ctrl(&mut editor, KeyCode::Home);
        assert_eq!(shown(&editor), "|uno\ndos\ntres");
    }

    #[test]
    fn rows_wrap_and_up_down_follow_what_is_drawn() {
        let mut editor = at("abcdef|gh\nij");
        editor.set_width(4);
        assert_eq!(editor.rows(4), [(0, 4), (4, 8), (9, 11)]);
        assert_eq!(editor.position(&editor.rows(4)), (1, 2));
        press(&mut editor, KeyCode::Up);
        assert_eq!(shown(&editor), "ab|cdefgh\nij");
        press(&mut editor, KeyCode::Up);
        assert_eq!(shown(&editor), "ab|cdefgh\nij");
        press(&mut editor, KeyCode::PageDown);
        assert_eq!(shown(&editor), "abcdefgh\nij|");
        // A full last row still leaves a cell for the cursor.
        let full = at("abcd|");
        assert_eq!(full.position(&full.rows(4)), (1, 0));
    }

    #[test]
    fn long_lines_break_between_words() {
        let editor = at("hola que tal|");
        let rows: Vec<_> = editor
            .rows(7)
            .iter()
            .map(|(start, end)| &editor.text[*start..*end])
            .collect();
        assert_eq!(rows, ["hola ", "que tal", ""]);
        let numbers: Vec<_> = at("abcdef\ng|")
            .rows(4)
            .iter()
            .map(|(start, _)| at("abcdef\ng|").line_number(*start))
            .collect();
        assert_eq!(numbers, [Some(1), None, Some(2)]);
    }
}
