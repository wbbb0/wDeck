//! Bounded, descriptor-relative inventories. A missing file is different
//! from an empty file, and directories are included even when empty.
use super::*;
use crate::snapshot::{transfer, Content};
use crate::SaveLimits;
use std::collections::BTreeMap;
use std::fs::File;
use wdeck_storage::fs::Stamp;

#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub(super) struct Tree {
    pub entries: BTreeMap<PathBuf, Option<Content>>,
    pub bytes: u64,
    pub name_bytes: usize,
}

impl Tree {
    pub fn digest(&self) -> Result<Digest32> {
        let mut digest = Sha256::new();
        for entry in &self.entries {
            digest.update(serde_json::to_vec(&entry)?);
        }
        Ok(digest.finalize().into())
    }

    pub fn files(&self) -> bool {
        self.entries.values().any(Option::is_some)
    }

    pub fn add(&mut self, path: &Path, content: Option<Content>, limits: SaveLimits) -> Result<()> {
        let text = path.to_str().ok_or_else(unsafe_path)?;
        self.name_bytes += text.len();
        if self.name_bytes > 16 * 1024 * 1024
            || self.entries.len() >= limits.max_files
            || path.components().count() > limits.max_depth
            || text.len() > 4095
        {
            return Err(fail(
                SaveIssue::Limit,
                "too many or too deeply nested player files",
            ));
        }
        if let Some(info) = content {
            self.bytes = self
                .bytes
                .checked_add(info.bytes)
                .filter(|b| *b <= limits.max_bytes)
                .ok_or_else(|| fail(SaveIssue::Limit, "too much player data"))?;
        }
        if self.entries.insert(path.to_owned(), content).is_some() {
            return Err(unsafe_path());
        }
        Ok(())
    }

    pub fn extend(&mut self, other: &Self, limits: SaveLimits) -> Result<()> {
        for (path, content) in &other.entries {
            self.add(path, *content, limits)?;
        }
        Ok(())
    }

    // Paths in a Tree are always logical wire paths, not host paths.
    pub fn scan(
        &mut self,
        file: File,
        path: &Path,
        limits: SaveLimits,
        cancel: &Cancellation,
    ) -> Result<()> {
        check_cancel(cancel)?;
        let before = file.metadata()?;
        if before.is_file() {
            let content = transfer(file, None, limits.max_bytes - self.bytes, cancel)?;
            self.add(path, Some(content), limits)?;
        } else {
            let dir = Dir::from_file(file)?;
            self.add(path, None, limits)?;
            for entry in dir.entries(limits.max_files - self.entries.len())? {
                let name = entry.to_str().ok_or_else(unsafe_path)?;
                if name.contains('\\') || name.starts_with(".wdeck-save-") {
                    return Err(unsafe_path());
                }
                self.scan(dir.read(&entry)?, &path.join(&entry), limits, cancel)?;
            }
            if Stamp::of(&dir.metadata()?) != Stamp::of(&before) {
                return Err(changed());
            }
        }
        Ok(())
    }

    pub fn scan_incoming(root: &Dir, limits: SaveLimits, cancel: &Cancellation) -> Result<Self> {
        let mut tree = Self::default();
        let before = Stamp::of(&root.metadata()?);
        for name in root.entries(3)? {
            if !matches!(name.to_str(), Some("game" | "prefix" | "emulator")) {
                return Err(unsafe_path());
            }
            let dir = root.child(&name)?;
            for entry in dir.entries(limits.max_files)? {
                tree.scan(
                    dir.read(&entry)?,
                    &Path::new(&name).join(&entry),
                    limits,
                    cancel,
                )?;
            }
        }
        if Stamp::of(&root.metadata()?) != before {
            return Err(changed());
        }
        Ok(tree)
    }
}

pub(super) fn copy(
    source: &Dir,
    from: &Path,
    target: &Dir,
    to: &Path,
    content: Option<Content>,
    cancel: &Cancellation,
) -> Result<()> {
    check_cancel(cancel)?;
    let (parent, name) = target.path_parent(to, true)?;
    if let Some(expected) = content {
        let input = source.read_path(from)?;
        let mut out = parent.create_file(&name, 0o600)?;
        if transfer(input, Some(&mut out), expected.bytes, cancel)? != expected {
            return Err(changed());
        }
    } else {
        parent.ensure_child(&name, 0o700)?.sync()?;
    }
    parent.sync()?;
    Ok(())
}

// Compare path spellings as well as opened directories. A private scratch
// directory inside a save must not recursively acquire its own export.
pub(super) fn separate(path: &Path, other: &Path) -> Result<()> {
    if path.starts_with(other) || other.starts_with(path) {
        return Err(unsafe_path());
    }
    Ok(())
}

// Untracked siblings are not owned by a save location. Refuse to exchange
// the active root rather than silently dropping a user's additional file.
pub(super) fn check_locations(root: &Dir, rows: &[Row], cancel: &Cancellation) -> Result<()> {
    use std::collections::BTreeSet;
    let mut parents = BTreeMap::<PathBuf, BTreeSet<std::ffi::OsString>>::new();
    parents
        .entry(PathBuf::new())
        .or_default()
        .insert(INDEX.into());
    for row in rows {
        let path = wire(&row.selection);
        for name in path.ancestors().take_while(|p| !p.as_os_str().is_empty()) {
            parents
                .entry(name.parent().ok_or_else(unsafe_path)?.to_owned())
                .or_default()
                .insert(name.file_name().ok_or_else(unsafe_path)?.to_owned());
        }
    }
    for (path, names) in parents {
        check_cancel(cancel)?;
        let dir = if path.as_os_str().is_empty() {
            root.clone_handle()?
        } else {
            Dir::from_file(root.read_path(&path)?)?
        };
        if dir.entries(names.len())?.into_iter().ne(names) {
            return Err(changed());
        }
    }
    Ok(())
}
