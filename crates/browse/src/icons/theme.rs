//! Read the first index across merged XDG roots. Never recurse through the icon tree.
use super::{leaf, read, Local};
use crate::{home, local_path};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

type Ini<'a> = HashMap<&'a str, HashMap<&'a str, &'a str>>;

fn parse(text: &str) -> Ini<'_> {
    let mut sections = Ini::new();
    let mut section = "";
    for line in text.lines().map(str::trim) {
        if let Some(name) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            section = name;
        } else if !line.starts_with('#') {
            if let Some((key, value)) = line.split_once('=') {
                sections
                    .entry(section)
                    .or_default()
                    .insert(key.trim(), value.trim());
            }
        }
    }
    sections
}

fn config(local: &Local, path: &Path) -> Option<String> {
    if !local.allows(path) {
        return None;
    }
    let bytes = read(path, 512 * 1024).ok()?;
    String::from_utf8(bytes).ok()
}

pub(super) fn current(local: &Local) -> Option<String> {
    let config_dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| local_path(p))
        .or_else(|| home().map(|p| p.join(".config")))?;
    [
        ("kdeglobals", "Icons", "Theme"),
        ("gtk-4.0/settings.ini", "Settings", "gtk-icon-theme-name"),
        ("gtk-3.0/settings.ini", "Settings", "gtk-icon-theme-name"),
    ]
    .into_iter()
    .find_map(|(file, section, key)| {
        let text = config(local, &config_dir.join(file))?;
        let name = parse(&text).get(section)?.get(key)?.trim_matches('"');
        leaf(name).then(|| name.to_owned())
    })
}

// The grid's 48 logical pixel slot at 2x is the common target shared with launch and tasks.
fn distance(values: &HashMap<&str, &str>) -> Option<(bool, u32)> {
    let number = |key: &str| values.get(key)?.parse::<u16>().ok().map(u32::from);
    let size = number("Size")?;
    let scale = number("Scale").unwrap_or(1).clamp(1, 16);
    let threshold = number("Threshold").unwrap_or(2);
    let (min, max) = match values.get("Type").copied() {
        Some("Fixed") => (size, size),
        Some("Scalable") => (
            number("MinSize").unwrap_or(size),
            number("MaxSize").unwrap_or(size),
        ),
        _ => (size.saturating_sub(threshold), size + threshold),
    };
    if min > max || size == 0 {
        return None;
    }
    let diff = 96u32.abs_diff(96u32.clamp(min * scale, max * scale));
    Some((scale != 2 || diff != 0, diff))
}

struct Themes<'a> {
    local: &'a Local,
    roots: &'a [PathBuf],
    visited: HashSet<String>,
    dirs: Vec<PathBuf>,
}

impl Themes<'_> {
    fn visit(&mut self, theme: &str) {
        if !leaf(theme)
            || (self.visited.len() >= 16 && theme != "hicolor")
            || !self.visited.insert(theme.to_owned())
        {
            return;
        }
        let bases: Vec<_> = self
            .roots
            .iter()
            .map(|p| p.join(theme))
            .filter(|p| self.local.directory(p))
            .collect();
        if bases.is_empty() {
            return;
        }
        let index = bases
            .iter()
            .find_map(|p| config(self.local, &p.join("index.theme")))
            .unwrap_or_default();
        let sections = parse(&index);
        let list = |key: &str| {
            sections
                .get("Icon Theme")
                .and_then(|v| v.get(key))
                .copied()
                .unwrap_or("")
                .split([',', ';'])
                .map(str::trim)
                .filter(|s| !s.is_empty())
        };
        let mut dirs: Vec<_> = list("Directories")
            .chain(list("ScaledDirectories"))
            .take(2048)
            .filter(|path| path.len() <= 255 && path.split('/').all(leaf))
            .filter_map(|path| Some((distance(sections.get(path)?)?, path)))
            .collect();
        dirs.sort_by_key(|d| d.0);
        if dirs.is_empty() && theme == "hicolor" {
            // Sparse per-user installs may have only the icon files.
            dirs.extend(
                [
                    "96x96/apps",
                    "scalable/apps",
                    "128x128/apps",
                    "64x64/apps",
                    "48x48/apps",
                    "32x32/apps",
                    "24x24/apps",
                    "16x16/apps",
                    "256x256/apps",
                    "512x512/apps",
                ]
                .map(|d| ((false, 0), d)),
            );
        }
        for (_, dir) in dirs {
            for root in &bases {
                if self.dirs.len() >= 2048 {
                    return;
                }
                let path = root.join(dir);
                if self.local.directory(&path) {
                    self.dirs.push(path);
                }
            }
        }
        for inherited in list("Inherits").take(16) {
            self.visit(inherited);
        }
    }
}

pub(super) fn directories(local: &Local, roots: &[PathBuf], theme: Option<&str>) -> Vec<PathBuf> {
    let mut themes = Themes {
        local,
        roots,
        visited: HashSet::new(),
        dirs: Vec::new(),
    };
    if let Some(name) = theme {
        themes.visit(name);
    } else if roots.iter().any(|p| local.directory(&p.join("breeze"))) {
        themes.visit("breeze");
    } else {
        themes.visit("Adwaita");
    }
    themes.visit("hicolor");
    themes.dirs
}
