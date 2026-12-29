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

    // Only the empty mount point itself can be displaced. An attachment
    // preview must reject the same private collisions as publication.
    pub(super) fn check_destination(&self, path: &Path, directory: bool) -> Result<()> {
        if self.entries.is_empty() {
            return Ok(());
        }
        if path
            .ancestors()
            .skip(1)
            .any(|p| self.entries.get(p).is_some_and(Option::is_some))
            || self
                .entries
                .range(path.to_owned()..)
                .take_while(|(p, _)| p.starts_with(path))
                .any(|(p, c)| {
                    p != path || c.is_none() != directory || c.is_some_and(|f| f.bytes != 0)
                })
        {
            return Err(changed());
        }
        Ok(())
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

// Loose saves use a private projection of their parent, allowing a game to
// atomically rename a temporary file over a slot. Only explicit positions
// can join sync. Unclassified local siblings survive profile exchanges.
pub(super) fn check_locations(
    root: &Dir,
    rows: &mut Vec<Row>,
    limits: SaveLimits,
    cancel: &Cancellation,
) -> Result<Tree> {
    use std::collections::BTreeSet;
    let mut parents = BTreeMap::<PathBuf, BTreeSet<std::ffi::OsString>>::new();
    let mut loose = BTreeSet::new();
    let mut inactive = BTreeSet::new();
    parents
        .entry(PathBuf::new())
        .or_default()
        .insert(INDEX.into());
    for row in rows.iter() {
        let path = wire(&row.selection);
        let physical = stored(&path, row.disabled);
        if row.disabled {
            inactive.insert(path.clone());
        }
        let mut paths = vec![physical.as_path()];
        if row.selection.base == SaveBase::Game && !row.directory {
            let folder = path.parent().ok_or_else(unsafe_path)?;
            loose.insert(folder.to_owned());
            parents.entry(folder.to_owned()).or_default();
            paths.push(folder);
        }
        for item in paths {
            for name in item.ancestors().take_while(|p| !p.as_os_str().is_empty()) {
                parents
                    .entry(name.parent().ok_or_else(unsafe_path)?.to_owned())
                    .or_default()
                    .insert(name.file_name().ok_or_else(unsafe_path)?.to_owned());
            }
        }
    }
    let mut private = Tree::default();
    let mut budget = limits.max_files;
    for (path, names) in parents {
        check_cancel(cancel)?;
        let dir = if path.as_os_str().is_empty() {
            root.clone_handle()?
        } else if let Some(file) = optional(root.read_path(&path))? {
            Dir::from_file(file)?
        } else {
            continue;
        };
        for name in dir.entries(if loose.contains(&path) {
            limits.max_files
        } else {
            names.len()
        })? {
            if names.contains(&name) {
                continue;
            }
            if !loose.contains(&path) {
                return Err(changed());
            }
            let logical = path.join(&name);
            let file = dir.read(&name)?;
            let metadata = file.metadata()?;
            let rel = logical.strip_prefix("game").map_err(|_| unsafe_path())?;
            // Empty placeholders left behind by sibling binds are not
            // progress. A nonempty private save takes precedence even if a
            // reinstall now ships the same location. review_seed checks it.
            let text = name.to_str().ok_or_else(unsafe_path)?;
            let candidate = if inactive.contains(&logical) {
                false
            } else if metadata.is_dir() {
                rules::projected_directory(
                    &Dir::from_file(file.try_clone()?)?,
                    text,
                    &mut budget,
                    cancel,
                )?
            } else {
                metadata.is_file() && metadata.len() > 0 && rules::loose(text)
            };
            if candidate {
                if rows.len() >= MAX_ROOTS {
                    return Err(fail(SaveIssue::Limit, "too many loose saves"));
                }
                rows.push(Row {
                    selection: rules::portable(rel.to_owned()),
                    source: Source::Automatic,
                    directory: metadata.is_dir(),
                    projected_directory: metadata.is_dir(),
                    seed: None,
                    disabled: false,
                    masked: false,
                });
            } else {
                private.scan(file, &logical, limits, cancel)?;
            }
        }
    }
    Ok(private)
}

impl State {
    pub(super) fn copy_private(&self, next: &Dir, cancel: &Cancellation) -> Result<()> {
        for (path, content) in &self.private.entries {
            if self
                .slots
                .iter()
                .any(|s| !s.row.disabled && path == &s.path())
            {
                // Already checked by State::validate.
                continue;
            }
            copy(
                self.dir.as_ref().ok_or_else(changed)?,
                path,
                next,
                path,
                *content,
                cancel,
            )?;
        }
        Ok(())
    }
}
