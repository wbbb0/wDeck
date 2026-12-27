//! Shared, local-only identity and lookup rules for the editor and library.
//! A transliteration is a search hint. Never derive an identity or a path from it.
use ib_romaji::HepburnRomanizer;
use pinyin::ToPinyin;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::LazyLock};
use unicode_casefold::UnicodeCaseFold;
use unicode_normalization::UnicodeNormalization;

pub const GAME_CATEGORIES: &[(&str, &str)] = &[
    ("VN", "视觉小说"),
    ("RPG", "角色扮演"),
    ("SIM", "模拟经营"),
    ("SLG", "策略游戏"),
    ("ACT", "动作游戏"),
    ("AVG", "冒险游戏"),
    ("STG", "射击游戏"),
    ("FTG", "格斗游戏"),
    ("RAC", "竞速游戏"),
    ("SPT", "体育游戏"),
    ("RHY", "音乐节奏"),
    ("PZL", "益智解谜"),
    ("CARD", "卡牌游戏"),
    ("OTHER", "其他"),
];

pub fn category_name(code: &str) -> &'static str {
    GAME_CATEGORIES
        .iter()
        .find(|(key, _)| *key == code)
        .map_or("其他", |(_, name)| name)
}

#[derive(Clone, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Maker {
    /// A local UUID. Empty until a new maker has been confirmed.
    pub id: String,
    pub name: String,
    pub aliases: Vec<String>,
    pub sources: BTreeMap<String, String>,
}

#[derive(Clone, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GameDetails {
    /// YYYY, YYYY-MM or YYYY-MM-DD. Never invent missing dates.
    pub released: String,
    pub aliases: Vec<String>,
    pub makers: Vec<Maker>,
    /// Provider key to work id, and provider key to exact edition id.
    pub sources: BTreeMap<String, String>,
    pub releases: BTreeMap<String, String>,
    pub provenance: BTreeMap<String, String>,
}

/// Normalize presentation variants, without discarding significant punctuation.
pub fn name_key(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .nfkc()
        .case_fold()
        .nfc()
        .collect()
}

pub fn search_key(text: &str) -> String {
    let normalized = name_key(text);
    let compact: String = normalized
        .chars()
        .filter(|ch| ch.is_alphanumeric())
        .collect();
    // Titles consisting entirely of punctuation must not match every game.
    if compact.is_empty() {
        normalized
    } else {
        compact
    }
}

pub fn source_key(value: &str) -> String {
    value.trim().to_ascii_lowercase()
}

impl Maker {
    pub fn add_alias(&mut self, name: &str) {
        let name = name.trim();
        let key = name_key(name);
        if !key.is_empty() && self.aliases.len() < 32 && !self.names().any(|n| name_key(n) == key) {
            self.aliases.push(name.to_owned());
        }
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.name.as_str()).chain(self.aliases.iter().map(String::as_str))
    }

    pub fn matches_source(&self, other: &Maker) -> bool {
        let mut matched = false;
        for (key, id) in &self.sources {
            if id.trim().is_empty() {
                continue;
            }
            let source = source_key(key);
            if !matches!(source.as_str(), "vndb" | "steam" | "bangumi" | "igdb") {
                continue;
            }
            if let Some((_, old)) = other.sources.iter().find(|(k, _)| source_key(k) == source) {
                if id.trim() != old.trim() {
                    return false;
                }
                matched = true;
            }
        }
        matched
    }
}

static ROMAJI: LazyLock<HepburnRomanizer> = LazyLock::new(HepburnRomanizer::default);

/// Build the Japanese dictionary outside the input handler.
pub fn prepare_search() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("search-readings".into())
            .spawn(|| {
                LazyLock::force(&ROMAJI);
            });
    });
}

fn readings(text: &str) -> Vec<String> {
    let key = search_key(text);
    if key.is_ascii() || key.is_empty() {
        return vec![key];
    }
    let mut pinyin = String::new();
    let mut initials = String::new();
    let mut romanized = String::new();
    let mut rest = key.as_str();
    while let Some(ch) = rest.chars().next() {
        if let Some(syllable) = ch.to_pinyin() {
            let s = syllable.plain();
            pinyin.push_str(s);
            initials.extend(s.chars().next());
        } else {
            pinyin.push(ch);
            initials.push(ch);
        }
        rest = &rest[ch.len_utf8()..];
    }
    rest = &key;
    while let Some(ch) = rest.chars().next() {
        if ch == 'ー' {
            if let Some(last) = romanized.chars().last().filter(|c| "aeiou".contains(*c)) {
                romanized.push(last);
            }
        } else if !ch.is_ascii() {
            if let Some((len, word)) =
                ROMAJI.romanize_and_try_for_each(rest, |len, word| Some((len, word)))
            {
                romanized.push_str(word);
                rest = &rest[len..];
                continue;
            }
            romanized.push(ch);
        } else {
            romanized.push(ch);
        }
        rest = &rest[ch.len_utf8()..];
    }
    let mut keys = vec![key];
    for spelling in [pinyin, initials, search_key(&romanized)] {
        if !spelling.is_empty() && !keys.contains(&spelling) {
            keys.push(spelling);
        }
    }
    keys
}

#[derive(Clone, Default, Debug)]
pub struct SearchIndex(String);

impl SearchIndex {
    pub fn new<'a>(names: impl IntoIterator<Item = &'a str>) -> Self {
        let mut matches = String::new();
        for text in names {
            if text.trim().is_empty() {
                continue;
            }
            for alias in readings(text) {
                matches.push_str(&alias);
                matches.push('\0');
            }
        }
        Self(matches)
    }

    /// The query is normalized once per search, not once per installation.
    pub fn contains(&self, key: &str) -> bool {
        self.0.contains(key)
    }
}

fn similarity(a: &[String], b: &[String]) -> u8 {
    let (left, right) = (&a[0], &b[0]);
    if left == right {
        return 97;
    }
    // No fuzzy short-name or acronym matches. "Key" vs "Kew", or two
    // unrelated companies with the same initials, should not interrupt input.
    if a.iter().any(|x| x.chars().count() >= 4 && b.contains(x)) {
        return 88;
    }
    let (al, bl) = (left.chars().count(), right.chars().count());
    if al.min(bl) < 5 || al.max(bl) > 128 || al.abs_diff(bl) > al.max(bl) / 5 {
        return 0;
    }
    let score = (100. * strsim::normalized_levenshtein(left, right)).round() as u8;
    if score >= 80 {
        score.min(95)
    } else {
        0
    }
}

/// 100 means trusted source identity. Lower scores always require a choice.
/// A blank candidate opens the existing directory without a similarity filter.
pub fn match_makers<'a>(candidate: &Maker, all: &'a [Maker]) -> Vec<(&'a Maker, u8)> {
    let probes: Vec<_> = candidate
        .names()
        .filter(|x| !x.trim().is_empty())
        .map(readings)
        .collect();
    let mut matches = Vec::new();
    for maker in all {
        let score = if candidate.matches_source(maker) {
            100
        } else if probes.is_empty() {
            0
        } else {
            maker
                .names()
                .filter(|name| !name.trim().is_empty())
                .map(readings)
                .map(|word| {
                    probes
                        .iter()
                        .map(|probe| similarity(probe, &word))
                        .max()
                        .unwrap_or_default()
                })
                .max()
                .unwrap_or_default()
        };
        if score > 0 || probes.is_empty() {
            matches.push((maker, score));
        }
    }
    matches.sort_by(|(l, a), (r, b)| b.cmp(a).then(l.name.cmp(&r.name)).then(l.id.cmp(&r.id)));
    matches
}

#[cfg(test)]
mod tests {
    use super::*;
    fn maker(name: &str) -> Maker {
        Maker {
            name: name.into(),
            ..Default::default()
        }
    }

    #[test]
    fn categories_have_stable_unique_codes() {
        assert_eq!(GAME_CATEGORIES.len(), 14);
        for &(code, label) in GAME_CATEGORIES {
            assert!(code.bytes().all(|c| c.is_ascii_uppercase()));
            assert_eq!(category_name(code), label);
            assert_eq!(
                GAME_CATEGORIES
                    .iter()
                    .filter(|(key, _)| *key == code)
                    .count(),
                1
            );
        }
    }

    #[test]
    fn index_covers_unicode_pinyin_initials_romaji_and_vendor_spellings() {
        let index = SearchIndex::new([
            "雾港来信",
            "カタカナ",
            "せかい",
            "Star・Fall",
            "夏休み",
            "Ⅱ",
        ]);
        for word in [
            "雾港",
            "WUGANGLAIXIN",
            "wglx",
            "katakana",
            "sekai",
            "star fall",
            "ｓｔａｒ",
            "natsuyasumi",
            "II",
        ] {
            assert!(
                index.contains(&search_key(word)),
                "{word} not found in {index:?}"
            );
        }
        assert!(!index.contains("xinkata"));
        assert_eq!(name_key("Straße "), name_key("ＳＴＲＡＳＳＥ"));
        assert_eq!(search_key("Ｃａｆｅ\u{301}"), search_key("CAFÉ"));
    }

    #[test]
    fn trusted_identity_beats_an_equal_label_and_aliases_are_only_hints() {
        let mut source = maker("Azura");
        source.sources.insert("VNDB".into(), "p42".into());
        let mut linked = maker("蒼海");
        linked.sources.insert("vndb".into(), "p42".into());
        let mut duplicate = maker("Azura");
        duplicate.sources.insert("vndb".into(), "p84".into());
        let mut alias = maker("蓝色工作室");
        alias.add_alias("AZURA");
        alias.add_alias("Ａｚｕｒａ");
        assert_eq!(alias.aliases.len(), 1);
        let all = [duplicate, alias, linked, maker("Azuro"), maker("Key")];
        let results = match_makers(&source, &all);
        assert_eq!(results.len(), 4);
        assert_eq!(results[0], (&all[2], 100));
        assert!(results[1..].iter().all(|(_, score)| *score < 100));
        assert!(match_makers(&maker("Kew"), &all).is_empty());
        assert_eq!(match_makers(&Maker::default(), &all).len(), all.len());
        assert_eq!(
            match_makers(&maker("katakana"), &[maker("カタカナ")])[0].1,
            88
        );
        assert_eq!(match_makers(&maker("wugang"), &[maker("雾港")])[0].1, 88);
    }

    #[test]
    fn old_art_and_games_decode_without_new_fields() {
        let old: crate::Game =
            serde_json::from_str(r#"{"developer":"Studio","art":{"hero":"old"}}"#).unwrap();
        assert_eq!(old.art.hero, "old");
        assert!(old.art.logo.is_empty() && old.makers.is_empty() && old.aliases.is_empty());
        assert_eq!(old.state, crate::GameState::default());
    }
}
