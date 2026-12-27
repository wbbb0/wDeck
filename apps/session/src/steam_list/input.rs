use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io::Read;
use std::path::Path;

use anyhow::{anyhow, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use wdeck_storage::{fs::Stamp, Cancellation, RootIdentity};

pub(super) const MAX_GAMES: usize = 20_000;
const BASIC_BYTES: u64 = 2 * 1024 * 1024;
const VALVE_BYTES: u64 = 8 * 1024 * 1024;
const IMPORT_ERROR: &str = "清单格式无效或超出大小限制";

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Source {
    Owned,
    Family,
    #[default]
    Unknown,
}

impl Source {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Owned => "本人库标注",
            Self::Family => "家庭共享标注",
            Self::Unknown => "未标注",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Origin {
    #[default]
    Manual,
    Text,
    List,
    Valve,
}

impl Origin {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Manual => "手动添加",
            Self::Text => "文本清单",
            Self::List => "本地 JSON 清单",
            Self::Valve => "Valve 响应导入，许可未核验",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Game {
    pub(super) appid: u32,
    pub(super) title: Option<String>,
    pub(super) source: Source,
    pub(super) origin: Origin,
}

pub(super) fn clean_label(input: &str, max: usize) -> Option<&str> {
    let input = input.trim();
    (!input.is_empty()
        && input.chars().count() <= max
        && !input.chars().any(|c| {
            c.is_control()
                || matches!(
                    c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}'
                        | '\u{2066}'..='\u{2069}' | '\u{feff}'
                )
        }))
    .then_some(input)
}

pub(super) fn identifier(input: &str) -> Option<u32> {
    let input = input.trim();
    let id = if let Some(uri) = input.strip_prefix("https://store.steampowered.com/app/") {
        let path = uri.split(['?', '#']).next()?;
        let (id, suffix) = path.split_once('/').unwrap_or((path, ""));
        if suffix.len() > 512
            || suffix.trim_end_matches('/').contains('/')
            || suffix.contains("..")
            || !suffix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-./%".contains(&b))
        {
            return None;
        }
        id
    } else {
        input
    };
    wdeck_launcher::app_id(id).ok()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct List {
    version: u8,
    games: Vec<ListRow>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListRow {
    appid: u32,
    title: Option<String>,
    #[serde(default)]
    source: Source,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Valve {
    response: ValveResponse,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ValveResponse {
    #[serde(default)]
    game_count: usize,
    #[serde(default)]
    games: Vec<ValveRow>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ValveRow {
    appid: u32,
    name: Option<String>,
    #[serde(rename = "playtime_2weeks")]
    _recent: Option<Discard>,
    #[serde(rename = "playtime_forever")]
    _total: Option<Discard>,
    #[serde(rename = "playtime_windows_forever")]
    _windows: Option<Discard>,
    #[serde(rename = "playtime_mac_forever")]
    _mac: Option<Discard>,
    #[serde(rename = "playtime_linux_forever")]
    _linux: Option<Discard>,
    #[serde(rename = "playtime_deck_forever")]
    _deck: Option<Discard>,
    #[serde(rename = "playtime_disconnected")]
    _disconnected: Option<Discard>,
    #[serde(rename = "rtime_last_played")]
    _last: Option<Discard>,
    #[serde(rename = "img_icon_url")]
    _icon: Option<Discard>,
    #[serde(rename = "img_logo_url")]
    _logo: Option<Discard>,
    #[serde(rename = "has_community_visible_stats")]
    _stats: Option<Discard>,
    #[serde(rename = "has_leaderboards")]
    _leaderboards: Option<Discard>,
}

// Consume the syntax of an allowed scalar without retaining its value.
#[derive(Deserialize)]
#[serde(untagged)]
enum Discard {
    Unsigned(#[serde(deserialize_with = "discard_unsigned")] ()),
    Boolean(#[serde(deserialize_with = "discard_boolean")] ()),
    Text(#[serde(deserialize_with = "discard_text")] ()),
}

fn discard_unsigned<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<(), D::Error> {
    u64::deserialize(deserializer).map(|_| ())
}

fn discard_boolean<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<(), D::Error> {
    bool::deserialize(deserializer).map(|_| ())
}

fn discard_text<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<(), D::Error> {
    let value = <&str>::deserialize(deserializer)?;
    if value.len() > 256 {
        return Err(serde::de::Error::custom("oversize scalar"));
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub(super) struct Preview {
    pub(super) games: BTreeMap<u32, Game>,
    pub(super) invalid: Vec<usize>,
    pub(super) duplicates: usize,
    pub(super) conflicts: BTreeSet<u32>,
    pub(super) excluded: BTreeSet<u32>,
    pub(super) origin: Origin,
    pub(super) count_mismatch: bool,
}

impl Preview {
    pub(super) fn can_replace(&self) -> bool {
        !self.games.is_empty()
            && self.invalid.is_empty()
            && self.conflicts.is_empty()
            && self.excluded.is_empty()
            && !self.count_mismatch
    }

    fn new(origin: Origin) -> Self {
        Self {
            games: BTreeMap::new(),
            invalid: Vec::new(),
            duplicates: 0,
            conflicts: BTreeSet::new(),
            excluded: BTreeSet::new(),
            origin,
            count_mismatch: false,
        }
    }

    fn push(&mut self, row: usize, appid: Option<u32>, title: Option<String>, source: Source) {
        let Some(appid) = appid.filter(|id| *id != 0) else {
            self.invalid.push(row);
            return;
        };
        let title = if let Some(value) = title {
            let Some(title) = clean_label(&value, 120) else {
                self.invalid.push(row);
                return;
            };
            Some(title.to_owned())
        } else {
            None
        };
        if self.conflicts.contains(&appid) {
            return;
        }
        let game = Game {
            appid,
            title,
            source,
            origin: self.origin,
        };
        match self.games.entry(appid) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(game);
            }
            std::collections::btree_map::Entry::Occupied(entry) if entry.get() == &game => {
                self.duplicates += 1;
            }
            std::collections::btree_map::Entry::Occupied(entry) => {
                entry.remove();
                self.conflicts.insert(appid);
            }
        }
    }
}

fn json<'a, T: Deserialize<'a>>(raw: &'a str) -> Result<T> {
    serde_json::from_str(raw).map_err(|_| anyhow!(IMPORT_ERROR))
}

pub(super) fn parse(bytes: &[u8], ext: &OsStr) -> Result<Preview> {
    let raw = std::str::from_utf8(bytes).map_err(|_| anyhow!(IMPORT_ERROR))?;
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let preview = if ext.eq_ignore_ascii_case("txt") {
        ensure!(bytes.len() as u64 <= BASIC_BYTES, IMPORT_ERROR);
        let mut preview = Preview::new(Origin::Text);
        for (row, input) in raw.lines().enumerate() {
            ensure!(row < MAX_GAMES * 2, IMPORT_ERROR);
            if !input.trim().is_empty() {
                preview.push(row + 1, identifier(input), None, Source::Unknown);
            }
        }
        preview
    } else if let Ok(list) = json::<List>(raw) {
        ensure!(
            bytes.len() as u64 <= BASIC_BYTES && list.version == 1,
            IMPORT_ERROR
        );
        ensure!(list.games.len() <= MAX_GAMES, IMPORT_ERROR);
        let mut preview = Preview::new(Origin::List);
        for (row, item) in list.games.into_iter().enumerate() {
            preview.push(row + 1, Some(item.appid), item.title, item.source);
        }
        preview
    } else {
        let valve = json::<Valve>(raw)?;
        ensure!(valve.response.games.len() <= MAX_GAMES, IMPORT_ERROR);
        let mut preview = Preview::new(Origin::Valve);
        preview.count_mismatch = valve.response.game_count != valve.response.games.len();
        for (row, item) in valve.response.games.into_iter().enumerate() {
            preview.push(row + 1, Some(item.appid), item.name, Source::Unknown);
        }
        preview
    };
    ensure!(preview.games.len() <= MAX_GAMES, IMPORT_ERROR);
    Ok(preview)
}

pub(super) fn read(
    path: &Path,
    protected: &[std::path::PathBuf],
    cancel: &Cancellation,
) -> Result<Preview> {
    let extension = path.extension().context("请选择 TXT 或 JSON 清单")?;
    ensure!(
        extension.eq_ignore_ascii_case("txt") || extension.eq_ignore_ascii_case("json"),
        "请选择 TXT 或 JSON 清单"
    );
    let parent = path.parent().context(IMPORT_ERROR)?;
    let name = path.file_name().context(IMPORT_ERROR)?;
    ensure!(
        !path.components().any(|part| {
            part.as_os_str().to_str().is_some_and(|part| {
                part.starts_with(".wdeck-") || matches!(part, "userdata" | "loginusers.vdf")
            })
        }),
        "请选择公开的个人清单文件"
    );
    let origin = RootIdentity::capture(parent).map_err(|_| anyhow!("无法核实本机清单目录"))?;
    wdeck_storage::check_disjoint(&[path.to_owned()], protected, cancel)
        .map_err(|_| anyhow!("该文件位于受保护位置"))?;
    let directory = origin
        .open_verified(parent)
        .map_err(|_| anyhow!("清单目录已变化"))?;
    let file = directory
        .read(name)
        .map_err(|_| anyhow!("无法读取清单文件"))?;
    let before = file.metadata().map_err(|_| anyhow!(IMPORT_ERROR))?;
    let limit = if extension.eq_ignore_ascii_case("txt") {
        BASIC_BYTES
    } else {
        VALVE_BYTES
    };
    ensure!(before.is_file() && before.len() <= limit, IMPORT_ERROR);
    let stamp = Stamp::of(&before);
    let mut bytes = Vec::new();
    let mut source = file.take(limit + 1);
    let mut buffer = [0; 32 * 1024];
    loop {
        cancel.check()?;
        let size = source
            .read(&mut buffer)
            .map_err(|_| anyhow!(IMPORT_ERROR))?;
        if size == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..size]);
    }
    let current = origin
        .open_verified(parent)
        .and_then(|dir| dir.read(name))
        .and_then(|file| file.metadata())
        .map_err(|_| anyhow!("清单文件已变化"))?;
    ensure!(
        bytes.len() as u64 <= limit && Stamp::of(&current) == stamp,
        "清单文件已变化"
    );
    parse(&bytes, extension)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn extracts_only_store_ids() {
        assert_eq!(
            identifier("https://store.steampowered.com/app/42/Game/?a=b"),
            Some(42)
        );
        assert_eq!(identifier("42"), Some(42));
        for value in [
            "https://store.steampowered.com.example/app/42",
            "https://store.steampowered.com/app/42/../../etc",
            "https://store.steampowered.com:443/app/42",
            "https://store.steampowered.com/app/42/abc%2fxyz/also",
            "steam://install/42",
            "4294967296",
            "-1",
        ] {
            assert_eq!(identifier(value), None, "{value}");
        }
    }

    #[test]
    fn accepts_valve_response_without_marking_ownership() {
        let value = br#"{"response":{"game_count":1,"games":[{"appid":44,"name":"Game","playtime_forever":37,"img_icon_url":"abcd"}]}}"#;
        let parsed = parse(value, OsStr::new("json")).unwrap();
        assert!(parsed.can_replace());
        assert_eq!(parsed.origin, Origin::Valve);
        assert_eq!(parsed.games[&44].source, Source::Unknown);
        let bad = br#"{"response":{"game_count":1,"games":[{"appid":44,"steamid":"123"}]}}"#;
        assert!(parse(bad, OsStr::new("json")).is_err());
        let bad = br#"{"response":{"game_count":1,"games":[{"appid":44,"playtime_forever":{"nested":7}}]}}"#;
        assert!(parse(bad, OsStr::new("json")).is_err());
    }

    #[test]
    fn conflict_or_invalid_row_keeps_good_rows_but_blocks_replace() {
        let value = br#"{"version":1,"games":[{"appid":7,"source":"family"},{"appid":7,"source":"owned"},{"appid":9},{"appid":0}]}"#;
        let parsed = parse(value, OsStr::new("json")).unwrap();
        assert_eq!(parsed.games.keys().copied().collect::<Vec<_>>(), [9]);
        assert_eq!(parsed.conflicts, BTreeSet::from([7]));
        assert_eq!(parsed.invalid, [4]);
        assert!(!parsed.can_replace());
    }
}
