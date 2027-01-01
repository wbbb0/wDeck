//! The only editable copy lives here. No text buffer is bound to a Slint input.
use super::Answer;
use zeroize::{Zeroize, Zeroizing};

#[derive(Default)]
pub(super) struct Line {
    bytes: Zeroizing<Vec<u8>>,
    cursor: usize,
}

impl Line {
    fn text(&self) -> &str {
        // All edits are whole scalar values at UTF-8 boundaries.
        std::str::from_utf8(&self.bytes).unwrap_or_default()
    }

    pub fn insert(&mut self, c: char) -> bool {
        let width = c.len_utf8();
        if c.is_control() || self.bytes.len() + width > super::super::ANSWER_LIMIT {
            return false;
        }
        if self.bytes.capacity() == 0 {
            // Include the native terminator so submission never reallocates.
            self.bytes.reserve_exact(super::super::ANSWER_LIMIT + 1);
        }
        let len = self.bytes.len();
        self.bytes.resize(len + width, 0);
        self.bytes
            .copy_within(self.cursor..len, self.cursor + width);
        c.encode_utf8(&mut self.bytes[self.cursor..]);
        self.cursor += width;
        true
    }

    pub fn move_cursor(&mut self, right: bool) {
        if right {
            if let Some(c) = self.text()[self.cursor..].chars().next() {
                self.cursor += c.len_utf8();
            }
        } else if let Some(c) = self.text()[..self.cursor].chars().next_back() {
            self.cursor -= c.len_utf8();
        }
    }

    pub fn delete(&mut self, back: bool) {
        if back {
            if self.cursor == 0 {
                return;
            }
            self.move_cursor(false);
        }
        if let Some(c) = self.text()[self.cursor..].chars().next() {
            let len = self.bytes.len() - c.len_utf8();
            self.bytes
                .copy_within(self.cursor + c.len_utf8().., self.cursor);
            self.bytes[len..].zeroize();
            self.bytes.truncate(len);
        }
    }

    pub fn display(&self, echo: bool) -> String {
        let text = self.text();
        let before = text[..self.cursor].chars().count();
        // Keep the insertion point visible, including for long answers.
        let skip = before.saturating_sub(19);
        let mut out = String::new();
        for (index, c) in text.chars().enumerate().skip(skip).take(26) {
            if index == before {
                out.push('│');
            }
            out.push(if echo { c } else { '•' });
        }
        if self.cursor == text.len() {
            out.push('│');
        }
        out
    }

    pub fn take(&mut self) -> Answer {
        self.cursor = 0;
        self.bytes.push(0);
        Answer(std::mem::take(&mut self.bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masked_utf8_edits_and_transfer_have_no_editor_history() {
        let mut line = Line::default();
        assert!(!line.insert('\n'));
        for c in "甲β".chars() {
            assert!(line.insert(c));
        }
        line.move_cursor(false);
        assert!(line.insert('x'));
        assert_eq!(line.display(false), "••│•");
        assert_eq!(line.display(true), "甲x│β");
        line.delete(true);
        line.delete(false);
        assert!(line.take().0.as_slice() == "甲\0".as_bytes());
        assert_eq!(line.display(true), "│");
        for _ in 0..512 {
            assert!(line.insert('β'));
        }
        let original = line.bytes.as_ptr();
        assert!(!line.insert('a'));
        assert!(line.take().0.as_ptr() == original);
    }
}
