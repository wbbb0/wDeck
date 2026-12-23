use crate::{problem, Issue, Result};
use std::path::{Component, Path, PathBuf};
use unicode_casefold::UnicodeCaseFold;
use unicode_normalization::UnicodeNormalization;

fn reserved(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    let stem = stem.to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || (stem.starts_with("COM") || stem.starts_with("LPT"))
        && stem[3..].chars().count() == 1
        && "123456789¹²³".contains(&stem[3..])
}

fn forbidden(character: char) -> bool {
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

pub(crate) fn path_key(path: &Path, max_depth: usize) -> Result<String> {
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
        || original.len() > 4095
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
        || text.len() > 4095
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

fn vn_component(input: &str) -> Result<String> {
    let input = input.trim();
    if input.is_empty() {
        return Err(problem(
            Issue::UnsafePath,
            "VN title and maker are required",
        ));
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
    component_key(&name)?;
    Ok(name)
}

/// Keep the title displayed by the library separate from its portable path.
/// Ambiguous paths are handled by the same publication checks as other targets.
pub fn vn_destination(maker: &str, title: &str) -> Result<PathBuf> {
    Ok(PathBuf::from("ADV")
        .join(vn_component(maker)?)
        .join(vn_component(title)?))
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(
            vn_destination("製作/組", " 第一章 ").unwrap(),
            Path::new("ADV/製作_組/第一章")
        );
        assert!(vn_destination("", "title").is_err());
    }
}
