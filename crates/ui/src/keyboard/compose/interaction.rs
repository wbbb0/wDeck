use super::{Language, LIMIT, PAGE};
use crate::{
    keyboard::{editor, Modifiers},
    Context,
};
use slint::platform::Key;

impl Context {
    fn accepts_words(&self) -> bool {
        self.active
            && self.edit.is_some()
            && !self.w.get_secret()
            && self.words.editor == self.editor_token
            && !self.w.get_motion_busy()
    }

    fn retire_word_touch(&mut self) {
        self.keyboard.cancel_touch();
        self.w.set_main_key_down(-1);
    }

    pub(crate) fn cycle_language(&mut self) {
        if self.accepts_words() {
            self.retire_word_touch();
            self.words.cycle(&self.w);
        }
    }

    pub(crate) fn cancel_word(&mut self) -> bool {
        if !self.words.composing() {
            return false;
        }
        self.retire_word_touch();
        self.words.clear(&self.w);
        true
    }

    pub(crate) fn commit_word(&mut self) -> bool {
        if !self.words.composing() {
            return false;
        }
        if self.accepts_words() {
            if let Some(text) = self.words.choices.get(self.words.selected) {
                let text = slint::SharedString::from(text.as_ref());
                self.cancel_word();
                editor::insert(&self.w, text);
                if self.w.get_value().chars().count() > self.editor_limit {
                    self.message("已超过输入长度，请删减后再确认");
                }
            }
        }
        true
    }

    pub(crate) fn word_button(&mut self, event: &str) {
        let Some((revision, action)) = event.split_once('/') else {
            return;
        };
        if !self.accepts_words() || revision.parse::<i32>().ok() != Some(self.words.revision) {
            return;
        }
        match action {
            "cycle" => self.cycle_language(),
            "discard" => {
                self.cancel_word();
            }
            "prev" | "next" => {
                self.retire_word_touch();
                self.words.select(if action == "prev" {
                    -(PAGE as isize)
                } else {
                    PAGE as isize
                });
                self.words.publish(&self.w);
            }
            _ => {
                if let Ok(slot) = action.parse::<usize>() {
                    let index = self.words.selected / PAGE * PAGE + slot.min(PAGE);
                    if slot < PAGE && index < self.words.choices.len() {
                        self.words.selected = index;
                        self.commit_word();
                    }
                }
            }
        }
    }

    pub(crate) fn compose_key(&mut self, code: &str, modifiers: Modifiers) -> bool {
        if !self.accepts_words() || self.words.language == Language::Direct {
            return false;
        }
        if modifiers.ctrl || modifiers.alt {
            self.cancel_word();
            return false;
        }
        let pending = self.words.composing();
        match code {
            "left" | "right" | "page_up" | "page_down" if pending && !modifiers.shift => {
                self.words.select(match code {
                    "left" => -1,
                    "right" => 1,
                    "page_up" => -(PAGE as isize),
                    _ => PAGE as isize,
                });
            }
            "space" if pending => return self.commit_word(),
            "escape" if pending => return self.cancel_word(),
            "backspace" if pending => {
                self.words.spelling.pop();
                self.words.update();
            }
            _ => {
                let input = match code {
                    "minus" if !modifiers.shift && self.words.language == Language::Japanese => '-',
                    "apostrophe" if !modifiers.shift && pending => '\'',
                    _ if code.len() == 1 && code.as_bytes()[0].is_ascii_alphabetic() => {
                        char::from(code.as_bytes()[0].to_ascii_lowercase())
                    }
                    _ => {
                        self.cancel_word();
                        return false;
                    }
                };
                if self.words.spelling.len() == LIMIT {
                    self.message("拼写太长，请先选词");
                    return true;
                }
                self.words.spelling.push(input);
                self.words.update();
            }
        }
        self.retire_word_touch();
        self.words.publish(&self.w);
        true
    }

    // Physical TextInput events are synchronous. A candidate injected through
    // the same Slint window already holds the runtime and bypasses this hook.
    pub(crate) fn physical_word_key(
        &mut self,
        text: &str,
        modified: bool,
        shift: bool,
        repeat: bool,
    ) -> bool {
        if !self.accepts_words() {
            return false;
        }
        let Some(key) = text.chars().next() else {
            return false;
        };
        if !modified && key == char::from(Key::F3) {
            if !repeat {
                self.cycle_language();
            }
            return true;
        }
        if self.words.language == Language::Direct {
            return false;
        }
        let code = if key.len_utf8() != text.len() {
            self.cancel_word();
            return false;
        } else if key == char::from(Key::Shift) || key == char::from(Key::ShiftR) {
            return false;
        } else if key == char::from(Key::LeftArrow) {
            "left"
        } else if key == char::from(Key::RightArrow) {
            "right"
        } else if key == char::from(Key::Backspace) {
            "backspace"
        } else if key == char::from(Key::PageDown) {
            "page_down"
        } else if key == char::from(Key::PageUp) {
            "page_up"
        } else if key == ' ' {
            if repeat && !modified {
                return true;
            }
            "space"
        } else if key == '-' {
            "minus"
        } else if key == '\'' {
            "apostrophe"
        } else {
            text
        };
        self.compose_key(
            code,
            Modifiers {
                ctrl: modified,
                alt: false,
                shift,
            },
        )
    }
}
