use crate::{problem, Issue, Result};
use std::path::{Component, Path, PathBuf};
use unicode_casefold::UnicodeCaseFold;
use unicode_normalization::UnicodeNormalization;

const PATH_LIMIT: usize = 4095;

pub(crate) fn reserved(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    let stem = stem.to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || (stem.starts_with("COM") || stem.starts_with("LPT"))
        && stem[3..].chars().count() == 1
        && "123456789¹²³".contains(&stem[3..])
}

pub(crate) fn forbidden(character: char) -> bool {
    character.is_control() || "<>:\"/\\|?*".contains(character)
}

pub(crate) fn component_key(name: &str) -> Result<String> {
    if name.is_empty()
        || name.ends_with(['.', ' '])
        || name.chars().any(forbidden)
        || reserved(name)
        || name.len() > 255
    {
        return Err(problem(
            Issue::UnsafePath,
            "invalid portable path component",
        ));
    }
    Ok(name.nfc().case_fold().nfc().collect())
}

/// Validate portable components and produce their normalized case-folded key.
pub fn path_key(path: &Path, max_depth: usize) -> Result<String> {
    let mut keys = Vec::new();
    for part in path.components() {
        let Component::Normal(name) = part else {
            return Err(problem(Issue::UnsafePath, "expected relative path"));
        };
        let name = name
            .to_str()
            .ok_or_else(|| problem(Issue::UnsafePath, "path is not UTF-8"))?;
        keys.push(component_key(name)?);
        if keys.len() > max_depth {
            return Err(problem(Issue::Limit, "path exceeds depth limit"));
        }
    }
    let original = path
        .to_str()
        .ok_or_else(|| problem(Issue::UnsafePath, "path is not UTF-8"))?;
    if keys.is_empty()
        || original.len() > PATH_LIMIT
        || original
            .split('/')
            .any(|piece| matches!(piece, "" | "." | ".."))
    {
        return Err(problem(Issue::UnsafePath, "unsafe relative path"));
    }
    Ok(keys.join("/"))
}

pub(crate) fn absolute_path(path: &Path) -> Result<()> {
    let text = path
        .to_str()
        .ok_or_else(|| problem(Issue::UnsafePath, "path is not UTF-8"))?;
    if path.file_name().is_none()
        || !path.is_absolute()
        || text.len() > PATH_LIMIT
        || text.contains('\0')
        || text[1..]
            .split('/')
            .any(|piece| matches!(piece, "" | "." | ".."))
    {
        return Err(problem(Issue::UnsafePath, "unsafe absolute path"));
    }
    Ok(())
}

pub(crate) fn target_key(path: &Path) -> Result<String> {
    let key = path_key(path, 64)?;
    if key.split('/').next() == Some(".wdeck-staging") {
        return Err(problem(
            Issue::UnsafePath,
            "destination overlaps private staging",
        ));
    }
    Ok(key)
}

pub(crate) fn archive_path(name: &str, directory: bool, max_depth: usize) -> Result<PathBuf> {
    if name.len() > PATH_LIMIT + usize::from(directory) {
        return Err(problem(Issue::UnsafePath, "unsafe relative path"));
    }
    let normalized = name.replace('\\', "/");
    let name = if directory {
        normalized.strip_suffix('/').unwrap_or(&normalized)
    } else {
        &normalized
    };
    let path = PathBuf::from(name);
    path_key(&path, max_depth)?;
    Ok(path)
}

/// Shared by streamed extraction and complete member listings. A directory
/// inferred from a child can be declared explicitly exactly once.
pub(crate) struct ArchivePaths {
    known: std::collections::HashMap<String, ArchiveMember>,
    limits: crate::Limits,
    remaining: usize,
}

struct ArchiveMember {
    path: PathBuf,
    bytes: Option<u64>,
    explicit: bool,
}

impl ArchivePaths {
    pub(crate) fn new(limits: crate::Limits, path_bytes: usize) -> Self {
        Self {
            known: Default::default(),
            limits,
            remaining: path_bytes,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.known.is_empty()
    }

    pub(crate) fn into_members(self) -> impl Iterator<Item = (PathBuf, Option<u64>)> {
        self.known.into_values().map(|m| (m.path, m.bytes))
    }

    pub(crate) fn reserve(&mut self, path: &Path, bytes: Option<u64>) -> Result<()> {
        let mut part = path;
        let mut key = path_key(path, self.limits.depth)?;
        // Every existing member already has all its parents reserved.
        while !part.as_os_str().is_empty() {
            let explicit = part == path;
            let bytes = if explicit { bytes } else { None };
            if let Some(item) = self.known.get_mut(&key) {
                if item.path != part
                    || item.bytes.is_some() != bytes.is_some()
                    || explicit && item.explicit
                {
                    return Err(problem(Issue::Conflict, "conflicting archive entry paths"));
                }
                item.explicit |= explicit;
                break;
            }
            if self.known.len() >= self.limits.entries {
                return Err(problem(Issue::Limit, "archive contains too many entries"));
            }
            self.remaining = self
                .remaining
                .checked_sub(part.as_os_str().len())
                .ok_or_else(|| problem(Issue::Limit, "archive paths exceed index budget"))?;
            self.known.insert(
                key.clone(),
                ArchiveMember {
                    path: part.into(),
                    bytes,
                    explicit,
                },
            );
            part = part.parent().expect("validated relative member");
            key.truncate(key.rfind('/').unwrap_or(0));
        }
        Ok(())
    }
}

/// Suggest a portable leaf once. A display-name change never renames a game.
pub fn game_folder(input: &str) -> Result<String> {
    let input = input.trim();
    if input.is_empty() {
        return Err(problem(Issue::UnsafePath, "a folder name is required"));
    }
    let mut name = String::new();
    for character in input.nfc() {
        let character = if forbidden(character) { '_' } else { character };
        if name.len() + character.len_utf8() > 240 {
            break;
        }
        name.push(character);
    }
    name.truncate(name.trim_end_matches(['.', ' ']).len());
    if name.is_empty() {
        name.push('_');
    }
    if reserved(&name) {
        name.insert(0, '_');
    }
    if name.starts_with('.') || matches!(name.to_ascii_lowercase().as_str(), "steam" | "steamapps")
    {
        name.insert(0, '_');
    }
    component_key(&name)?;
    Ok(name)
}

/// Stored codes, never localized display labels or a user-supplied path.
pub fn game_destination(category: &str, folder: &str) -> Result<PathBuf> {
    if !matches!(
        category,
        "VN" | "RPG"
            | "SIM"
            | "SLG"
            | "ACT"
            | "AVG"
            | "STG"
            | "FTG"
            | "RAC"
            | "SPT"
            | "RHY"
            | "PZL"
            | "CARD"
            | "OTHER"
    ) {
        return Err(problem(Issue::UnsafePath, "unknown game category"));
    }
    let key = component_key(folder)?;
    if key.starts_with('.')
        || matches!(key.as_str(), "steam" | "steamapps")
        || folder
            .chars()
            .any(|c| matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
    {
        return Err(problem(Issue::UnsafePath, "invalid game folder"));
    }
    Ok(PathBuf::from(category).join(folder))
}

pub(crate) fn validate_game_destination(path: &Path) -> Result<()> {
    let (category, folder) = path
        .to_str()
        .and_then(|value| value.split_once('/'))
        .ok_or_else(|| problem(Issue::UnsafePath, "expected a classified game folder"))?;
    game_destination(category, folder)?;
    Ok(())
}

/// Reserve equivalent names before workers race to publish a directory.
pub fn equivalent_destination(left: &Path, right: &Path) -> bool {
    matches!((target_key(left), target_key(right)), (Ok(a), Ok(b)) if a == b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_folders_are_one_fixed_category_and_one_portable_leaf() -> Result<()> {
        assert_eq!(
            game_destination("VN", &game_folder("First: Story")?)?,
            Path::new("VN/First_ Story")
        );
        for folder in [
            "",
            ".",
            "..",
            ".hidden",
            "A/B",
            "a\\b",
            "SteamApps",
            "nul",
            "abc.",
        ] {
            assert!(game_destination("VN", folder).is_err());
        }
        assert!(game_destination("VN/组", "foo").is_err());
        assert!(equivalent_destination(
            Path::new("RPG/Ä"),
            Path::new("rpg/a\u{308}")
        ));
        Ok(())
    }

    #[test]
    fn portable_collisions_and_reserved_components() {
        for (left, right) in [("Cafe\u{301}", "CAFÉ"), ("ハ\u{3099}", "バ"), ("ß", "SS")] {
            assert_eq!(component_key(left).unwrap(), component_key(right).unwrap());
        }
        for path in [
            "../escape",
            "/root",
            "C:/outside",
            "x/./z",
            "nul.txt",
            "COM¹.log",
            "x//z",
            "x/ ",
            "x/abc.",
            "\\server\\share",
            "x/../z",
        ] {
            assert!(archive_path(path, false, 64).is_err(), "{path}");
        }
        assert_eq!(game_folder(" 製作/組 ").unwrap(), "製作_組");
        assert!(game_folder("").is_err());
    }
}
