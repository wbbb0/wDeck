//! Per-install player data. All operations require an existing physical lock
//! and run on a worker. Never pass a Steam installation to this module.
use crate::{Cancellation, InstallGuard, Result, SaveRoots, SaveSelection, SaveStore};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Source {
    Automatic,
    Manual,
    Proton,
    Emulator,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Location {
    pub selection: SaveSelection,
    pub source: Source,
    pub path: PathBuf,
    pub directory: bool,
    pub bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bind {
    pub source: PathBuf,
    pub target: PathBuf,
    pub directory: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    pub locations: Vec<Location>,
    pub binds: Vec<Bind>,
    pub bytes: u64,
    pub conflicts: Vec<SaveSelection>,
    pub revision: [u8; 32],
    /// Locations disabled by an explicit user action, including loose files.
    pub excluded: Vec<SaveSelection>,
    /// Changes outside the independent copy must block disposal of the game.
    pub unprotected: bool,
    /// The user cleared this device. Do not publish it as a game deletion.
    pub local_clear: bool,
}

#[derive(Clone, Debug)]
pub enum Edit {
    Add(PathBuf),
    Remove(PathBuf),
    Exclude(PathBuf),
    Include(SaveSelection),
    Rediscover,
    KeepLocal(SaveSelection),
    UseImported(SaveSelection),
    Clear([u8; 32]),
}

pub struct Player<'a> {
    store: &'a SaveStore,
    lock: &'a InstallGuard,
    roots: &'a SaveRoots,
}

impl SaveStore {
    pub fn player<'a>(
        &'a self,
        lock: &'a InstallGuard,
        roots: &'a SaveRoots,
    ) -> Result<Player<'a>> {
        let player = Player {
            store: self,
            lock,
            roots,
        };
        player.validate()?;
        Ok(player)
    }
}

impl Player<'_> {
    pub fn prepare(&self, cancel: &Cancellation) -> Result<Report> {
        self.update(None, cancel)
    }

    pub fn edit(&self, edit: Edit, cancel: &Cancellation) -> Result<Report> {
        self.update(Some(edit), cancel)
    }

    /// Copy only sync-eligible files into an empty, private, caller-owned
    /// directory. The returned local revision must accompany a later apply.
    pub fn export(&self, destination: &Path, cancel: &Cancellation) -> Result<[u8; 32]> {
        self.export_files(destination, cancel)
    }

    /// Apply the entire validated set including deletions. Caller owns the
    /// incoming private staging directory, including its eventual cleanup.
    pub fn apply(
        &self,
        incoming: &Path,
        expected: [u8; 32],
        cancel: &Cancellation,
    ) -> Result<Report> {
        self.apply_checked(incoming, expected, false, cancel)
    }

    /// The caller separately verifies ownership before allowing new portable
    /// mount points to be introduced by a remote generation.
    pub fn apply_checked(
        &self,
        incoming: &Path,
        expected: [u8; 32],
        owned_game: bool,
        cancel: &Cancellation,
    ) -> Result<Report> {
        self.apply_authorized(incoming, expected, owned_game, cancel, || Ok(()))
    }

    /// Recheck the session grant after staging and revision validation, just
    /// before creating the local transaction's durable publication marker.
    pub fn apply_authorized(
        &self,
        incoming: &Path,
        expected: [u8; 32],
        owned_game: bool,
        cancel: &Cancellation,
        authorize: impl FnOnce() -> Result<()>,
    ) -> Result<Report> {
        self.apply_files(incoming, expected, owned_game, cancel, authorize)
    }
}

mod rules;
pub mod sharing;
mod sync;
#[cfg(test)]
mod tests;
mod transaction;
mod tree;

use crate::{check_cancel, fail, snapshot, SaveBase, SaveIssue};
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::io;
use tree::Tree;
use wdeck_storage::fs::Dir;

type Digest32 = [u8; 32];
const ACTIVE: &str = "player";
const INDEX: &str = "locations.json";
const MAX_ROOTS: usize = 128;

fn unsafe_path() -> anyhow::Error {
    fail(SaveIssue::UnsafePath, "invalid player data location")
}
fn changed() -> anyhow::Error {
    fail(SaveIssue::Changed, "player data changed")
}
fn optional<T>(result: io::Result<T>) -> Result<Option<T>> {
    match result {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn wire(selection: &SaveSelection) -> PathBuf {
    let base = match selection.base {
        SaveBase::Game => "game",
        SaveBase::Prefix => "prefix",
        SaveBase::Emulator => "emulator",
    };
    Path::new(base).join(&selection.relative)
}

fn stored(path: &Path, disabled: bool) -> PathBuf {
    if disabled {
        Path::new("disabled").join(path)
    } else {
        path.to_owned()
    }
}

fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Row {
    selection: SaveSelection,
    source: Source,
    directory: bool,
    // Only a replacement of the original seed asks for a choice. The
    // installed copy stays untouched and can survive a directory move.
    seed: Option<Digest32>,
    disabled: bool,
    // A removed loose file needs an empty bind to mask its installed copy.
    // A subsequent game write makes the slot exportable again.
    masked: bool,
    // A newly created save directory in a loose-file projection has no
    // mount point of its own in an in-place registration.
    #[serde(default)]
    projected_directory: bool,
}

impl Row {
    fn projection(&self) -> Option<&Path> {
        if self.selection.base == SaveBase::Game && (!self.directory || self.projected_directory) {
            self.selection.relative.parent()
        } else {
            None
        }
    }
    fn validate(&self, emulator: bool, entry: Option<&Path>) -> Result<()> {
        let sel = &self.selection;
        sel.validate()?;
        if emulator != (sel.base == SaveBase::Emulator) {
            return Err(unsafe_path());
        }
        match (self.source, sel.base) {
            (Source::Automatic | Source::Manual, SaveBase::Game)
                if !entry.is_some_and(|p| p.starts_with(&sel.relative)) => {}
            (Source::Proton, SaveBase::Prefix)
                if self.directory && rules::valid_prefix(&sel.relative) => {}
            (Source::Emulator, SaveBase::Emulator)
                if sel.relative.components().count() == 1
                    && self.directory != sel.relative.to_string_lossy().ends_with(".size") => {}
            _ => return Err(unsafe_path()),
        }
        Ok(())
    }
}

struct Slot {
    row: Row,
    live: Tree,
    seed: Option<Tree>,
    install: bool,
    conflict: bool,
    stored_disabled: bool,
    missing: bool,
}

impl Slot {
    fn active(&self, roots: &SaveRoots) -> bool {
        !self.row.disabled && (self.row.source != Source::Proton || roots.prefix.is_some())
    }
    fn path(&self) -> PathBuf {
        wire(&self.row.selection)
    }
    fn use_seed(&mut self) -> Result<()> {
        let seed = self.seed.take().ok_or_else(changed)?;
        self.row.seed = Some(seed.digest()?);
        self.live = seed;
        self.install = true;
        self.missing = false;
        self.row.masked = false;
        self.conflict = false;
        Ok(())
    }
}

struct State {
    dir: Option<Dir>,
    slots: Vec<Slot>,
    emulator: bool,
    dirty: bool,
    local_clear: bool,
    private: Tree,
}

impl State {
    fn has_progress(&self, roots: &SaveRoots) -> bool {
        self.slots.iter().any(|s| {
            s.active(roots)
                && (!s.row.masked || s.live.bytes != 0)
                && s.live
                    .entries
                    .iter()
                    .any(|(name, content)| content.is_some() && rules::sync_allowed(name, false))
        })
    }
    fn rows(&self) -> Vec<Row> {
        self.slots.iter().map(|s| s.row.clone()).collect()
    }
    fn check_memory(&self, limits: crate::SaveLimits) -> Result<()> {
        let mut count = self.private.entries.len();
        let mut names = self.private.name_bytes;
        for tree in self
            .slots
            .iter()
            .flat_map(|s| std::iter::once(&s.live).chain(s.seed.iter()))
        {
            count += tree.entries.len();
            names += tree.name_bytes;
        }
        if count > limits.max_files.saturating_mul(2) || names > 16 * 1024 * 1024 {
            return Err(fail(SaveIssue::Limit, "player paths exceed memory budget"));
        }
        Ok(())
    }
    fn validate(&self, roots: &SaveRoots, limits: crate::SaveLimits) -> Result<()> {
        if self.slots.len() > MAX_ROOTS {
            return Err(fail(SaveIssue::Limit, "too many save locations"));
        }
        let mut total = self.private.bytes;
        let mut files = self.private.entries.len();
        self.check_memory(limits)?;
        let mut keys = Vec::new();
        let mut groups = std::collections::BTreeMap::new();
        for slot in &self.slots {
            slot.row
                .validate(self.emulator, roots.entry_dir.as_deref())?;
            if let Some(parent) = slot.row.projection() {
                if groups
                    .insert(parent, slot.row.disabled)
                    .is_some_and(|prior| prior != slot.row.disabled)
                {
                    return Err(changed());
                }
            }
            let path = slot.path();
            if !slot.row.disabled {
                self.private.check_destination(&path, slot.row.directory)?;
            }
            let key = PathBuf::from(wdeck_storage::portable_path_key(&path, limits.max_depth)?);
            if keys.iter().any(|other: &PathBuf| overlaps(other, &key)) {
                return Err(unsafe_path());
            }
            keys.push(key);
            total += slot.live.bytes;
            files += slot.live.entries.len();
            if total > limits.max_bytes || files > limits.max_files {
                return Err(fail(SaveIssue::Limit, "player data budget exceeded"));
            }
        }
        Ok(())
    }
    fn host<'a>(&'a self, room: &'a Dir) -> Result<&'a Dir> {
        if self.emulator {
            self.dir.as_ref().ok_or_else(changed)
        } else {
            Ok(room)
        }
    }
    fn overlaps(&self, sel: &SaveSelection) -> bool {
        self.slots.iter().any(|s| overlaps(&s.path(), &wire(sel)))
    }
    fn find(&mut self, sel: &SaveSelection) -> Result<&mut Slot> {
        self.slots
            .iter_mut()
            .find(|s| s.row.selection == *sel)
            .ok_or_else(changed)
    }
    fn set_disabled(&mut self, selection: &SaveSelection, disabled: bool) -> Result<()> {
        let row = &self.find(selection)?.row;
        if selection.base != SaveBase::Game || row.disabled == disabled {
            return Err(changed());
        }
        let group = row.projection().map(Path::to_owned);
        for slot in &mut self.slots {
            if slot.row.selection == *selection
                || group.is_some() && group.as_deref() == slot.row.projection()
            {
                slot.row.disabled = disabled;
            }
        }
        Ok(())
    }
    fn revision(&self) -> Result<Digest32> {
        let mut h = Sha256::new();
        h.update([self.local_clear as u8]);
        h.update(self.private.digest()?);
        for slot in &self.slots {
            h.update(serde_json::to_vec(&slot.row)?);
            h.update(slot.live.digest()?);
            if slot.conflict {
                h.update(slot.seed.as_ref().ok_or_else(changed)?.digest()?);
            }
        }
        Ok(h.finalize().into())
    }
}

impl Player<'_> {
    fn root(&self) -> PathBuf {
        self.store
            .path
            .join(self.lock.install.to_string())
            .join(ACTIVE)
    }

    fn validate(&self) -> Result<()> {
        self.store.check_guard(self.lock)?;
        if self.lock.game.is_none() {
            return Err(unsafe_path());
        }
        self.lock.check_game(&Dir::open(&self.roots.game)?)?;
        self.lock.check_emulator(self.roots)?;
        if self.store.root.identity()? != Dir::open(&self.store.path)?.identity()? {
            return Err(changed());
        }
        tree::separate(&self.root(), &self.roots.game)?;
        if let Some(prefix) = &self.roots.prefix {
            let id = self.lock.install.to_string();
            if !prefix.ends_with(Path::new(&id).join("pfx")) || self.roots.emulator.is_some() {
                return Err(unsafe_path());
            }
            tree::separate(&self.root(), prefix)?;
            tree::separate(&self.roots.game, prefix)?;
            if let Some(parent) = optional(Dir::open(prefix.parent().ok_or_else(unsafe_path)?))? {
                parent.check_private()?;
                optional(parent.child(OsStr::new("pfx")))?;
            }
        }
        Ok(())
    }

    fn target(&self, sel: &SaveSelection) -> Result<PathBuf> {
        Ok(match sel.base {
            SaveBase::Game => &self.roots.game,
            SaveBase::Prefix => self.roots.prefix.as_ref().ok_or_else(unsafe_path)?,
            SaveBase::Emulator => self.roots.emulator.as_ref().ok_or_else(unsafe_path)?,
        }
        .join(&sel.relative))
    }

    fn source(&self, base: SaveBase) -> Result<Option<Dir>> {
        match base {
            SaveBase::Game => Ok(Some(Dir::open(&self.roots.game)?)),
            SaveBase::Prefix => optional(Dir::open(
                self.roots.prefix.as_ref().ok_or_else(unsafe_path)?,
            )),
            SaveBase::Emulator => self.lock.check_emulator(self.roots),
        }
    }

    fn seed(&self, selection: &SaveSelection, cancel: &Cancellation) -> Result<Option<Tree>> {
        let Some(root) = self.source(selection.base)? else {
            return Ok(None);
        };
        if redirected(&root, selection)? {
            return Ok(None);
        }
        let Some(file) = optional(root.read_path(&selection.relative))? else {
            return Ok(None);
        };
        let mut tree = Tree::default();
        tree.scan(file, &wire(selection), self.store.limits, cancel)?;
        Ok(Some(tree))
    }

    fn fresh(
        &self,
        selection: SaveSelection,
        source: Source,
        cancel: &Cancellation,
    ) -> Result<Slot> {
        let path = wire(&selection);
        let seed = self.seed(&selection, cancel)?;
        let mut live = Tree::default();
        let directory = if let Some(t) = &seed {
            t.entries.get(&path).ok_or_else(changed)?.is_none()
        } else if source == Source::Proton {
            true
        } else {
            return Err(changed());
        };
        let fingerprint = seed.as_ref().map(Tree::digest).transpose()?;
        if let Some(t) = seed {
            live = t;
        } else {
            live.add(&path, None, self.store.limits)?;
        }
        let row = Row {
            selection,
            source,
            directory,
            seed: fingerprint,
            disabled: false,
            masked: false,
            projected_directory: false,
        };
        Ok(Slot {
            row,
            live,
            seed: None,
            install: true,
            conflict: false,
            stored_disabled: false,
            missing: false,
        })
    }

    fn read(&self, cancel: &Cancellation) -> Result<State> {
        self.validate()?;
        check_cancel(cancel)?;
        if crate::restore::needs_recovery(self.lock)? {
            self.store.recover(self.lock, self.roots)?;
            self.validate()?;
            crate::restore::require_clean(self.lock)?;
        }
        let room = &self.lock.room;
        let emu = self.lock.check_emulator(self.roots)?;
        let emulator = emu.is_some();
        transaction::recover(room, emu.as_ref().unwrap_or(room), emulator)?;
        let mut state = self.read_locked(cancel)?;
        if state.local_clear && state.has_progress(self.roots) {
            transaction::mark_clear(room, false)?;
            state.local_clear = false;
        }
        Ok(state)
    }
    fn read_locked(&self, cancel: &Cancellation) -> Result<State> {
        let room = &self.lock.room;
        let emu = self.lock.check_emulator(self.roots)?;
        let emulator = emu.is_some();
        let (dir, mut rows) = if let Some(emu) = emu {
            let mut rows = Vec::new();
            for item in
                crate::emulator::discover(self.roots.emulator.as_ref().ok_or_else(unsafe_path)?)?
            {
                rows.push(Row {
                    directory: !item.selection.relative.to_string_lossy().ends_with(".size"),
                    selection: item.selection,
                    source: Source::Emulator,
                    seed: None,
                    disabled: false,
                    masked: false,
                    projected_directory: false,
                });
            }
            (Some(emu), rows)
        } else if let Some(dir) = optional(room.child(ACTIVE.as_ref()))? {
            dir.check_private()?;
            let rows: Vec<Row> = snapshot::read_record(&dir, INDEX)?;
            (Some(dir), rows)
        } else {
            (None, Vec::new())
        };
        let mut state = State {
            dir,
            slots: Vec::new(),
            emulator,
            dirty: false,
            local_clear: room.has_name(transaction::LOCAL_CLEAR.as_ref())?,
            private: Tree::default(),
        };
        if rows.len() > MAX_ROOTS {
            return Err(unsafe_path());
        }
        if !emulator {
            if let Some(dir) = &state.dir {
                for row in &rows {
                    row.validate(false, self.roots.entry_dir.as_deref())?;
                }
                let prior = rows.len();
                state.private = tree::check_locations(dir, &mut rows, self.store.limits, cancel)?;
                state.dirty = rows.len() != prior;
            }
        }
        for mut row in rows {
            row.validate(emulator, self.roots.entry_dir.as_deref())?;
            let path = wire(&row.selection);
            let relative = if emulator {
                row.selection.relative.clone()
            } else {
                stored(&path, row.disabled)
            };
            let root = state.dir.as_ref().ok_or_else(changed)?;
            let file = optional(root.read_path(&relative))?;
            let missing = file.is_none();
            let mut live = Tree::default();
            if let Some(file) = file {
                if file.metadata()?.is_dir() != row.directory {
                    return Err(changed());
                }
                live.scan(file, &path, self.store.limits, cancel)?;
            } else if !row.disabled && !row.directory && row.selection.base == SaveBase::Game {
                row.masked = true;
                state.dirty = true;
                live.add(
                    &path,
                    Some(snapshot::Content {
                        bytes: 0,
                        digest: Sha256::digest([]).into(),
                    }),
                    self.store.limits,
                )?;
            } else {
                return Err(changed());
            }
            let mut slot = Slot {
                stored_disabled: row.disabled,
                row,
                live,
                seed: None,
                install: false,
                conflict: false,
                missing,
            };
            if !emulator && (slot.active(self.roots) || slot.row.disabled) {
                self.review_seed(&mut slot, cancel)?;
            }
            state.slots.push(slot);
            state.check_memory(self.store.limits)?;
        }
        state.validate(self.roots, self.store.limits)?;
        Ok(state)
    }

    fn review_seed(&self, slot: &mut Slot, cancel: &Cancellation) -> Result<()> {
        let selection = &slot.row.selection;
        let Some(seed) = self.seed(selection, cancel)? else {
            return Ok(());
        };
        if seed.entries[&slot.path()].is_none() != slot.row.directory {
            return Err(changed());
        }
        if seed.files()
            && (slot.row.directory || seed.bytes > 0)
            && Some(seed.digest()?) != slot.row.seed
            && seed != slot.live
        {
            slot.conflict = true;
            slot.seed = Some(seed);
        }
        Ok(())
    }

    fn discover(&self, state: &mut State, cancel: &Cancellation) -> Result<()> {
        if state.emulator {
            return Ok(());
        }
        for selection in rules::discover(self.roots, cancel)? {
            if state.overlaps(&selection) {
                continue;
            }
            let source = if selection.base == SaveBase::Prefix {
                Source::Proton
            } else {
                Source::Automatic
            };
            let mut new = self.fresh(selection, source, cancel)?;
            if let Some(parent) = new.row.projection() {
                new.row.disabled = state
                    .slots
                    .iter()
                    .any(|s| s.row.disabled && s.row.projection() == Some(parent));
            }
            state.slots.push(new);
            state.check_memory(self.store.limits)?;
            state.dirty = true;
        }
        state.validate(self.roots, self.store.limits)
    }

    fn revise(&self, state: &mut State, edit: Edit, cancel: &Cancellation) -> Result<()> {
        if state.emulator {
            return Err(unsafe_path());
        }
        match edit {
            Edit::Add(path) => {
                rules::check_manual(
                    &Dir::open(&self.roots.game)?,
                    &path,
                    self.roots.entry_dir.as_deref(),
                )?;
                let sel = rules::portable(path);
                if let Some(slot) = state.slots.iter_mut().find(|s| s.row.selection == sel) {
                    if !slot.row.disabled || !slot.row.directory {
                        return Err(unsafe_path());
                    }
                    slot.row.source = Source::Manual;
                    state.set_disabled(&sel, false)?;
                } else {
                    if state.overlaps(&sel) {
                        return Err(unsafe_path());
                    }
                    state.slots.push(self.fresh(sel, Source::Manual, cancel)?);
                }
            }
            Edit::Remove(path) => {
                let selection = rules::portable(path);
                let slot = state.find(&selection)?;
                if slot.row.source != Source::Manual || slot.row.disabled {
                    return Err(unsafe_path());
                }
                state.set_disabled(&selection, true)?;
            }
            Edit::Exclude(path) => state.set_disabled(&rules::portable(path), true)?,
            Edit::Include(sel) => state.set_disabled(&sel, false)?,
            Edit::Rediscover => self.discover(state, cancel)?,
            Edit::KeepLocal(sel) => {
                let slot = state.find(&sel)?;
                if slot.row.disabled || !slot.conflict {
                    return Err(changed());
                }
                slot.row.seed = Some(slot.seed.take().ok_or_else(changed)?.digest()?);
                slot.conflict = false;
            }
            Edit::UseImported(sel) => {
                let slot = state.find(&sel)?;
                if slot.row.disabled || !slot.conflict {
                    return Err(changed());
                }
                slot.use_seed()?;
            }
            Edit::Clear(_) => unreachable!(),
        }
        state.dirty = true;
        state.validate(self.roots, self.store.limits)
    }

    fn report(&self, state: &State) -> Result<Report> {
        let mut result = Report {
            locations: vec![],
            binds: vec![],
            bytes: 0,
            conflicts: vec![],
            revision: state.revision()?,
            excluded: state
                .slots
                .iter()
                .filter(|s| s.row.disabled)
                .map(|s| s.row.selection.clone())
                .collect(),
            unprotected: state.slots.iter().any(|s| s.row.disabled && s.conflict),
            local_clear: state.local_clear,
        };
        for slot in state.slots.iter().filter(|s| s.active(self.roots)) {
            let selection = slot.row.selection.clone();
            let path = if state.emulator {
                self.target(&selection)?
            } else {
                self.root().join(slot.path())
            };
            if slot.conflict {
                result.conflicts.push(selection.clone());
            }
            if !state.emulator {
                result.binds.push(Bind {
                    source: path.clone(),
                    target: self.target(&selection)?,
                    directory: slot.row.directory,
                });
            }
            result.bytes += slot.live.bytes;
            result.locations.push(Location {
                selection,
                source: slot.row.source,
                path,
                directory: slot.row.directory,
                bytes: slot.live.bytes,
            });
        }
        Ok(result)
    }

    fn update(&self, edit: Option<Edit>, cancel: &Cancellation) -> Result<Report> {
        self.update_checked(edit, None, cancel)
    }
    /// For an action initiated from a previously rendered management page.
    pub fn edit_checked(
        &self,
        edit: Edit,
        expected: [u8; 32],
        cancel: &Cancellation,
    ) -> Result<Report> {
        self.update_checked(Some(edit), Some(expected), cancel)
    }

    fn update_checked(
        &self,
        edit: Option<Edit>,
        expected: Option<Digest32>,
        cancel: &Cancellation,
    ) -> Result<Report> {
        let mut state = self.read(cancel)?;
        let original = state.revision()?;
        if expected.is_some_and(|v| v != original) {
            return Err(changed());
        }
        if let Some(Edit::Clear(revision)) = edit {
            if original != revision || state.slots.iter().any(|s| !s.row.disabled && s.conflict) {
                return Err(changed());
            }
            return self.replace(state, None, original, cancel, || Ok(()));
        }
        let selected = matches!(
            edit,
            Some(Edit::Add(_) | Edit::Include(_) | Edit::UseImported(_))
        );
        if let Some(edit) = edit {
            self.revise(&mut state, edit, cancel)?;
        } else {
            self.discover(&mut state, cancel)?;
        }
        if state.dirty {
            if selected || state.has_progress(self.roots) {
                state.local_clear = false;
            }
            transaction::publish(
                &self.lock.room,
                &self.lock.room,
                false,
                Some(state.local_clear),
                cancel,
                |stage| {
                    let next = stage.mkdir(ACTIVE.as_ref(), 0o700)?;
                    state.copy_private(&next, cancel)?;
                    for slot in &state.slots {
                        let seed = if slot.install {
                            self.source(slot.row.selection.base)?
                        } else {
                            None
                        };
                        for (path, content) in &slot.live.entries {
                            let to = stored(path, slot.row.disabled);
                            if slot.missing {
                                let (dir, leaf) = next.path_parent(&to, true)?;
                                dir.create_file(&leaf, 0o600)?.sync_all()?;
                                dir.sync()?;
                                continue;
                            }
                            let old = stored(path, slot.stored_disabled);
                            let (from, source) = if slot.install {
                                let from = path
                                    .strip_prefix(path.iter().next().ok_or_else(unsafe_path)?)
                                    .map_err(|_| unsafe_path())?;
                                (from, seed.as_ref())
                            } else {
                                (old.as_path(), state.dir.as_ref())
                            };
                            tree::copy(
                                source.unwrap_or(&next),
                                from,
                                &next,
                                &to,
                                *content,
                                cancel,
                            )?;
                        }
                        if slot.install
                            && self
                                .seed(&slot.row.selection, cancel)?
                                .map(|t| t.digest())
                                .transpose()?
                                != slot.row.seed
                        {
                            return Err(changed());
                        }
                    }
                    snapshot::write_record(&next, INDEX, &state.rows())?;
                    Ok(vec![ACTIVE.to_owned()])
                },
                || self.verify_revision(original, cancel),
            )?;
        }
        if state.dirty && !state.private.entries.is_empty() {
            return self.report(&self.read(&Cancellation::default())?);
        }
        self.report(&state)
    }

    fn verify_revision(&self, expected: Digest32, cancel: &Cancellation) -> Result<()> {
        self.validate()?;
        if self.read_locked(cancel)?.revision()? != expected {
            return Err(changed());
        }
        Ok(())
    }
}

// A game may create a slot or directory in a projected parent. It is already
// visible through an existing loose-file mapping and requires no new bind.
// A download cannot create an in-place destination this way.
fn projected_slots<'a>(
    game: &Dir,
    positions: impl Iterator<Item = (&'a SaveSelection, bool, bool)>,
) -> Result<Vec<PathBuf>> {
    let mut parents = std::collections::BTreeSet::new();
    let mut projected = Vec::new();
    let unavailable = || fail(SaveIssue::Unavailable, "in-place save mount point missing");
    for (sel, directory, known) in positions {
        if sel.base != SaveBase::Game {
            continue;
        }
        if let Some(file) = optional(game.read_path(&sel.relative))? {
            if file.metadata()?.is_dir() != directory {
                return Err(changed());
            }
            if !directory {
                parents.insert(sel.relative.parent().ok_or_else(unsafe_path)?);
            }
        } else if known {
            projected.push(sel.relative.clone());
        } else {
            return Err(unavailable());
        }
    }
    if projected
        .iter()
        .any(|p| !p.parent().is_some_and(|parent| parents.contains(parent)))
    {
        return Err(unavailable());
    }
    Ok(projected)
}

impl Player<'_> {
    /// Materialize missing bind targets only after the caller verifies game
    /// ownership. In-place registrations and original import sources are
    /// never modified. A fresh private prefix may not exist until first use.
    pub fn prepare_launch(&self, owned_game: bool, cancel: &Cancellation) -> Result<Report> {
        let mut report = self.prepare(cancel)?;
        if self.roots.emulator.is_some() {
            return Ok(report);
        }
        self.validate()?;
        let game = Dir::open(&self.roots.game)?;
        self.lock.check_game(&game)?;
        let projected = if owned_game {
            Vec::new()
        } else {
            projected_slots(
                &game,
                report
                    .locations
                    .iter()
                    .map(|loc| (&loc.selection, loc.directory, true)),
            )?
        };
        report.binds.retain(|b| {
            !b.target
                .strip_prefix(&self.roots.game)
                .is_ok_and(|rel| projected.iter().any(|p| p == rel))
        });
        let prefix = if let Some(path) = &self.roots.prefix {
            let home = Dir::open(path.ancestors().nth(2).ok_or_else(unsafe_path)?)?;
            home.check_private()?;
            let parent = home.ensure_child(self.lock.install.to_string().as_ref(), 0o700)?;
            parent.check_private()?;
            let pfx = parent.ensure_child("pfx".as_ref(), 0o700)?;
            parent.sync()?;
            home.sync()?;
            Some(pfx)
        } else {
            None
        };
        for loc in &report.locations {
            check_cancel(cancel)?;
            let sel = &loc.selection;
            if sel.base == SaveBase::Game && projected.contains(&sel.relative) {
                continue;
            }
            let root = match sel.base {
                SaveBase::Game => &game,
                SaveBase::Prefix => prefix.as_ref().ok_or_else(unsafe_path)?,
                SaveBase::Emulator => return Err(unsafe_path()),
            };
            let may_create = sel.base == SaveBase::Prefix || owned_game;
            let (parent, name) = root.path_parent(&sel.relative, may_create)?;
            if sel.base == SaveBase::Prefix && redirected(root, sel)? {
                // Preserve Proton's user-folder link as a link. Never access
                // the target, or allow bwrap to bind through it into $HOME.
                let saved = format!(".wdeck-redirect-{}", name.to_string_lossy());
                parent.rename_noreplace(&name, &parent, saved.as_ref())?;
                parent.sync()?;
            }
            if !parent.has_name(&name)? {
                if !may_create {
                    return Err(fail(
                        SaveIssue::Unavailable,
                        "in-place mount point is unavailable",
                    ));
                }
                if loc.directory {
                    parent.mkdir(&name, 0o700)?.sync()?;
                } else {
                    parent.create_file(&name, 0o600)?.sync_all()?;
                }
                parent.sync()?;
            }
            let meta = parent.read(&name)?.metadata()?;
            if meta.is_dir() != loc.directory {
                return Err(changed());
            }
        }
        self.validate()?;
        Ok(report)
    }
}

fn redirected(prefix: &Dir, selection: &SaveSelection) -> Result<bool> {
    if selection.base != SaveBase::Prefix
        || !matches!(
            selection.relative.to_str(),
            Some("drive_c/users/steamuser/Documents" | "drive_c/users/steamuser/Saved Games")
        )
    {
        return Ok(false);
    }
    let Some((parent, name)) = optional(prefix.path_parent(&selection.relative, false))? else {
        return Ok(false);
    };
    for (i, entry) in parent.read_dir()?.enumerate() {
        if i >= 8192 {
            return Err(fail(SaveIssue::Limit, "too many prefix entries"));
        }
        let entry = entry?;
        if entry.file_name() == name {
            return Ok(entry.file_type()?.is_symlink());
        }
    }
    Ok(false)
}

impl Player<'_> {
    /// Validate a retained installation against its prospective root without
    /// publishing discovered entries or creating any mount points.
    pub fn preview_attachment(&self, cancel: &Cancellation) -> Result<Report> {
        // A legacy journal belongs to the previous physical installation.
        // Never replay its writes into the prospective game directory.
        crate::restore::require_clean(self.lock)?;
        let mut state = self.read(cancel)?;
        self.discover(&mut state, cancel)?;
        self.report(&state)
    }

    /// A fresh install is eligible for reattachment only when discarding its
    /// mapping would lose neither progress nor an explicit user decision.
    /// The caller must separately check the prefix, emulator and install ID.
    pub fn is_seed_only(&self, cancel: &Cancellation) -> Result<bool> {
        let state = self.read(cancel)?;
        if !state.private.entries.is_empty() || state.local_clear {
            return Ok(false);
        }
        if state.emulator {
            return Ok(state.slots.is_empty());
        }
        for slot in &state.slots {
            if !slot.active(self.roots)
                || slot.conflict
                || slot.row.masked
                || slot.row.source == Source::Manual
            {
                return Ok(false);
            }
            let live = slot.live.digest()?;
            match slot.row.seed {
                Some(original)
                    if original == live
                        && self
                            .seed(&slot.row.selection, cancel)?
                            .is_some_and(|seed| seed == slot.live) => {}
                None if slot.row.source == Source::Proton
                    && slot.live.entries.len() == 1
                    && !slot.live.files() => {}
                _ => return Ok(false),
            }
        }
        self.validate()?;
        Ok(true)
    }
}

/// Read only the portable exclusion set. Browsing a published game must not
/// acquire a launch lock, create a room, recover a journal or seed player data.
pub fn game_exclusions(
    store: &Path,
    install: uuid::Uuid,
    roots: &SaveRoots,
    cancel: &Cancellation,
) -> Result<Vec<PathBuf>> {
    use wdeck_storage::fs::Stamp;
    check_cancel(cancel)?;
    let base = Dir::open(store)?;
    base.check_private()?;
    let name = install.to_string();
    let room = optional(base.child(name.as_ref()))?;
    let before = room
        .as_ref()
        .map(|dir| dir.metadata().map(|m| Stamp::of(&m)))
        .transpose()?;
    let mut paths = Vec::new();
    if let Some(room) = room.as_ref() {
        room.check_private()?;
        for marker in [
            crate::restore::ACTIVE,
            transaction::RESERVATION,
            transaction::CLEAN,
        ] {
            if room.has_name(marker.as_ref())? {
                return Err(changed());
            }
        }
        if let Some(active) = optional(room.child(ACTIVE.as_ref()))? {
            active.check_private()?;
            let rows: Vec<Row> = snapshot::read_record(&active, INDEX)?;
            if rows.len() > MAX_ROOTS {
                return Err(changed());
            }
            for row in rows {
                check_cancel(cancel)?;
                row.validate(false, roots.entry_dir.as_deref())?;
                if row.selection.base == SaveBase::Game {
                    // Disabled mappings still leave original files in the game.
                    paths.push(row.selection.relative);
                }
            }
        }
    }
    if roots.emulator.is_none() {
        let mut portable = roots.clone();
        portable.prefix = None;
        paths.extend(
            rules::discover(&portable, cancel)?
                .into_iter()
                .map(|sel| sel.relative),
        );
    }
    let after = optional(base.child(name.as_ref()))?
        .map(|dir| dir.metadata().map(|m| Stamp::of(&m)))
        .transpose()?;
    if before != after {
        return Err(changed());
    }
    paths.sort_unstable();
    paths.dedup();
    check_cancel(cancel)?;
    Ok(paths)
}

#[cfg(test)]
#[test]
fn game_exclusions_do_not_seed_restore_or_forget_disabled_paths() -> Result<()> {
    use std::fs;
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("saves");
    let store = SaveStore::open(&root)?;
    let id = uuid::Uuid::new_v4();
    let roots = SaveRoots {
        game: temp.path().join("game"),
        entry_dir: None,
        prefix: None,
        emulator: None,
    };
    fs::create_dir_all(roots.game.join("custom"))?;
    fs::write(roots.game.join("custom/one.dat"), b"original")?;
    let cancel = Cancellation::default();
    game_exclusions(&root, id, &roots, &cancel)?;
    let room = root.join(id.to_string());
    assert!(!room.exists());
    {
        let guard = store.lock_for(id, &roots, None)?;
        let player = store.player(&guard, &roots)?;
        player.edit(Edit::Add("custom".into()), &cancel)?;
        player.edit(Edit::Remove("custom".into()), &cancel)?;
    }
    assert!(game_exclusions(&root, id, &roots, &cancel)?.contains(&"custom".into()));
    fs::write(room.join(transaction::RESERVATION), b"pending")?;
    assert!(game_exclusions(&root, id, &roots, &cancel).is_err());
    assert_eq!(fs::read(room.join(transaction::RESERVATION))?, b"pending");
    assert_eq!(fs::read(roots.game.join("custom/one.dat"))?, b"original");
    Ok(())
}
