//! Short-lived composition for one non-secret editor. Never sent over IPC.
mod dictionary;
mod interaction;
#[cfg(test)]
mod tests;

use crate::{model, Deck, WordBar};
use dictionary::{JAPANESE, PINYIN};
use slint::SharedString;
use std::borrow::Cow;
use wana_kana::ConvertJapanese;

const PAGE: usize = 4;
const LIMIT: usize = 32;

#[derive(Default, Clone, Copy, Debug, Eq, PartialEq)]
enum Language {
    #[default]
    Direct,
    Pinyin,
    Japanese,
}

#[derive(Default)]
pub(crate) struct Composition {
    language: Language,
    spelling: String,
    choices: Vec<Cow<'static, str>>,
    selected: usize,
    revision: i32,
    editor: u64,
    bottom_contact: Option<u64>,
}

impl Composition {
    pub(crate) fn lower_press(&mut self, sequence: u64) {
        self.bottom_contact = Some(sequence);
    }

    pub(crate) fn lower_release(&mut self, sequence: u64) -> bool {
        if self.bottom_contact == Some(sequence) {
            self.bottom_contact = None;
            return true;
        }
        false
    }

    pub(crate) fn matches(&self, token: u64, version: &str) -> bool {
        self.editor != 0
            && self.editor == token
            && version.parse::<i32>().ok() == Some(self.revision)
    }
    pub(crate) fn begin(&mut self, w: &Deck, token: u64) {
        self.language = Language::Direct;
        self.editor = token;
        self.clear(w);
    }

    pub(crate) fn clear(&mut self, w: &Deck) {
        self.spelling.clear();
        self.choices.clear();
        self.selected = 0;
        self.publish(w);
    }

    fn composing(&self) -> bool {
        !self.spelling.is_empty()
    }

    fn cycle(&mut self, w: &Deck) {
        self.language = match self.language {
            Language::Direct => Language::Pinyin,
            Language::Pinyin => Language::Japanese,
            Language::Japanese => Language::Direct,
        };
        self.clear(w);
    }

    fn publish(&mut self, w: &Deck) {
        self.bottom_contact = None;
        self.revision = self.revision.checked_add(1).unwrap_or(1);
        let first = self.selected / PAGE * PAGE;
        let last = (first + PAGE).min(self.choices.len());
        w.set_word_bar(WordBar {
            language: match self.language {
                Language::Direct => "ABC",
                Language::Pinyin => "拼音",
                Language::Japanese => "日文",
            }
            .into(),
            spelling: self.spelling.as_str().into(),
            page: if self.composing() {
                format!("{}/{}", first / PAGE + 1, self.choices.len().div_ceil(PAGE)).into()
            } else {
                SharedString::default()
            },
            selected: (self.selected - first) as i32,
            items: model(
                self.choices[first..last]
                    .iter()
                    .map(|s| SharedString::from(s.as_ref()))
                    .collect(),
            ),
            preview: self
                .choices
                .get(self.selected)
                .filter(|s| s.chars().count() > 7)
                .map(|s| SharedString::from(s.as_ref()))
                .unwrap_or_default(),
            revision: self.revision,
        });
    }

    fn select(&mut self, delta: isize) {
        if !self.choices.is_empty() {
            self.selected = if delta.abs() == PAGE as isize {
                let pages = self.choices.len().div_ceil(PAGE);
                let page = (self.selected as isize / PAGE as isize + delta.signum())
                    .rem_euclid(pages as isize) as usize;
                page * PAGE
            } else {
                (self.selected as isize + delta).rem_euclid(self.choices.len() as isize) as usize
            };
        }
    }

    fn update(&mut self) {
        self.selected = 0;
        self.choices.clear();
        if self.spelling.is_empty() {
            return;
        }
        let reading = self.spelling.as_str();
        let words = match self.language {
            Language::Direct => return,
            Language::Pinyin => PINYIN.lookup(&reading.replace('\'', "")),
            Language::Japanese => {
                let hiragana = reading.to_hiragana();
                let katakana = reading.to_katakana();
                let row = JAPANESE.lookup(&hiragana);
                if !hiragana.is_ascii() && !hiragana.chars().any(|ch| ch.is_ascii_alphabetic()) {
                    let distinct = katakana != hiragana;
                    self.choices.push(hiragana.into());
                    if distinct {
                        self.choices.push(katakana.into());
                    }
                }
                row
            }
        };
        if let Some(words) = words {
            self.choices
                .extend(words.split('\t').take(256).map(Cow::Borrowed));
        }
        self.choices.push(Cow::Owned(reading.to_owned()));
    }
}
