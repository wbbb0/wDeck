use super::format::{unsafe_path, Area, Entry, Target, MAX_BYTES, MAX_DEPTH, MAX_FILES};
use super::transport::changed;
use crate::snapshot::{self, Content, Inventory, Roots};
use crate::{
    check_cancel, check_clearance, Cancellation, Clearance, InstallGuard, Result, SaveBase,
    SaveLimits, SaveRoots, SaveSelection,
};
use std::collections::BTreeMap;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use wdeck_storage::fs::{Dir, Stamp};

pub struct Scope<'a> {
    pub roots: &'a SaveRoots,
    pub selected: &'a [SaveSelection],
    pub clearance: Option<&'a Clearance>,
}

pub(super) struct Capture {
    pub roots: Roots,
    pub selections: Vec<Target>,
    pub live_paths: Vec<SaveSelection>,
    pub inventory: Inventory,
    pub files: Vec<(Entry, SaveSelection)>,
}

fn parts(selection: &SaveSelection) -> Result<(Area, PathBuf, PathBuf)> {
    selection.validate()?;
    if selection.base == SaveBase::Game {
        return Ok((Area::Game, PathBuf::new(), selection.relative.clone()));
    }
    if selection.base != SaveBase::Prefix {
        return Err(unsafe_path());
    }
    let path = selection.relative.to_str().ok_or_else(unsafe_path)?;
    let parts = path.split('/').collect::<Vec<_>>();
    let (area, offset) = match parts.as_slice() {
        ["drive_c", "users", _, "Documents", _, ..] => (Area::Documents, 4),
        ["drive_c", "users", _, "Saved Games", _, ..] => (Area::SavedGames, 4),
        ["drive_c", "users", _, "AppData", "Local", _, ..] => (Area::AppDataLocal, 5),
        ["drive_c", "users", _, "AppData", "LocalLow", _, ..] => (Area::AppDataLocalLow, 5),
        ["drive_c", "users", _, "AppData", "Roaming", _, ..] => (Area::AppDataRoaming, 5),
        ["drive_c", "ProgramData", _, ..] => (Area::ProgramData, 2),
        _ => return Err(unsafe_path()),
    };
    Ok((
        area,
        parts[..offset].iter().collect(),
        parts[offset..].iter().collect(),
    ))
}

pub(super) fn wire(selection: &SaveSelection) -> Result<Target> {
    let (area, _, path) = parts(selection)?;
    let target = Target { area, path };
    target.fold()?;
    Ok(target)
}

pub(super) fn limits() -> SaveLimits {
    SaveLimits {
        max_files: MAX_FILES,
        max_bytes: MAX_BYTES,
        max_depth: MAX_DEPTH,
    }
}

fn root_scope(scope: &Scope<'_>, lock: &InstallGuard, cancel: &Cancellation) -> Result<Roots> {
    if scope.selected.is_empty() || scope.selected.len() > 128 {
        return Err(unsafe_path());
    }
    check_clearance(scope.roots, scope.selected, scope.clearance, cancel)?;
    Roots::open(scope.roots, scope.selected, lock)
}

fn read_path(roots: &Roots, target: &SaveSelection) -> Result<Option<std::fs::File>> {
    match roots.dir(target.base)?.read_path(&target.relative) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn verify_existing_file(roots: &Roots, target: &SaveSelection) -> Result<Option<Stamp>> {
    let Some(file) = snapshot::open_file(roots, target)? else {
        return Ok(None);
    };
    let metadata = file.metadata()?;
    if metadata.permissions().mode() & 0o111 != 0 {
        return Err(unsafe_path());
    }
    Ok(Some(Stamp::of(&metadata)))
}

pub(super) fn capture(
    scope: &Scope<'_>,
    lock: &InstallGuard,
    cancel: &Cancellation,
) -> Result<Capture> {
    let roots = root_scope(scope, lock, cancel)?;
    let mut selected = Vec::new();
    let mut live_paths = Vec::new();
    for selection in scope.selected {
        check_cancel(cancel)?;
        selected.push(wire(selection)?);
        if read_path(&roots, selection)?.is_some() {
            live_paths.push(selection.clone());
        }
    }
    selected.sort_unstable();
    selected.dedup();
    let inventory = snapshot::scan(&roots, &live_paths, limits(), cancel, true)?;
    inventory.require_complete()?;
    let mut files = BTreeMap::new();
    let mut remaining = MAX_BYTES;
    for (target, stamp) in &inventory.files {
        if verify_existing_file(&roots, target)? != Some(*stamp) {
            return Err(changed());
        }
        let content =
            snapshot::current_content(&roots, target, remaining, cancel)?.ok_or_else(changed)?;
        remaining -= content.bytes;
        if verify_existing_file(&roots, target)? != Some(*stamp)
            || files
                .insert(wire(target)?, (content, target.clone()))
                .is_some()
        {
            return Err(changed());
        }
    }
    let result = Capture {
        roots,
        selections: selected,
        live_paths,
        inventory,
        files: files
            .into_iter()
            .map(|(target, (content, local))| (Entry { target, content }, local))
            .collect(),
    };
    result.recheck(scope, lock, cancel)?;
    Ok(result)
}

impl Capture {
    pub(super) fn recheck(
        &self,
        scope: &Scope<'_>,
        lock: &InstallGuard,
        cancel: &Cancellation,
    ) -> Result<()> {
        let current = root_scope(scope, lock, cancel)?;
        let mut live_paths = Vec::new();
        for selection in scope.selected {
            if read_path(&current, selection)?.is_some() {
                live_paths.push(selection.clone());
            }
        }
        if current.identity()? != self.roots.identity()?
            || self.live_paths != live_paths
            || snapshot::scan(&current, &live_paths, limits(), cancel, true)? != self.inventory
        {
            return Err(changed());
        }
        Ok(())
    }
}

pub(super) fn resolve(
    scope: &Scope<'_>,
    lock: &InstallGuard,
    targets: impl IntoIterator<Item = Target>,
    cancel: &Cancellation,
) -> Result<(Roots, Vec<SaveSelection>)> {
    let roots = root_scope(scope, lock, cancel)?;
    let mut chosen = Vec::new();
    for local in scope.selected {
        check_cancel(cancel)?;
        let (area, root, selected) = parts(local)?;
        let actual = read_path(&roots, local)?;
        let directory = match actual {
            Some(file) => file.metadata()?.is_dir(),
            None => false,
        };
        chosen.push((local, area, root, selected, directory));
    }
    let mut mapped = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for target in targets {
        check_cancel(cancel)?;
        target.fold()?;
        let mut choices = chosen
            .iter()
            .filter(|(_, area, _, path, directory)| {
                *area == target.area
                    && (target.path == *path || (*directory && target.path.starts_with(path)))
            })
            .map(|(selection, _, root, _, _)| SaveSelection {
                base: selection.base,
                relative: if root == Path::new("") {
                    target.path.clone()
                } else {
                    root.join(&target.path)
                },
            });
        let selection = choices.next().ok_or_else(unsafe_path)?;
        if choices.any(|next| next != selection) || !seen.insert(selection.clone()) {
            return Err(unsafe_path());
        }
        verify_existing_file(&roots, &selection)?;
        mapped.push(selection);
    }
    Ok((roots, mapped))
}

pub(super) fn evidence(
    roots: &Roots,
    targets: &[SaveSelection],
    cancel: &Cancellation,
) -> Result<Vec<Option<Content>>> {
    let mut remaining = MAX_BYTES;
    let mut evidence = Vec::with_capacity(targets.len());
    for target in targets {
        let content = snapshot::current_content(roots, target, remaining, cancel)?;
        if let Some(value) = content {
            remaining -= value.bytes;
        }
        evidence.push(content);
    }
    Ok(evidence)
}

pub(super) fn validated_local_roots(root: &Path, prefix: Option<&Path>) -> Result<()> {
    crate::RootIdentity::capture(root)?;
    if let Some(path) = prefix {
        if path.exists() {
            crate::RootIdentity::capture(path)?;
            Dir::open(path)?;
        }
    }
    Ok(())
}
