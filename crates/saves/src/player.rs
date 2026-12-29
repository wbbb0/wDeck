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
}

#[derive(Clone, Debug)]
pub enum Edit {
    Add(PathBuf),
    Remove(PathBuf),
    Exclude(PathBuf),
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
        self.apply_files(incoming, expected, cancel)
    }
}

mod rules;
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
}

impl Row {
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
}

impl State {
    fn rows(&self) -> Vec<Row> {
        self.slots.iter().map(|s| s.row.clone()).collect()
    }
    fn check_memory(&self, limits: crate::SaveLimits) -> Result<()> {
        let mut count = 0;
        let mut names = 0;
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
        let mut total = 0;
        let mut files = 0;
        self.check_memory(limits)?;
        let mut keys = Vec::new();
        for slot in &self.slots {
            slot.row
                .validate(self.emulator, roots.entry_dir.as_deref())?;
            let path = slot.path();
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
    fn revision(&self) -> Result<Digest32> {
        let mut h = Sha256::new();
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
        };
        Ok(Slot {
            row,
            live,
            seed: None,
            install: true,
            conflict: false,
        })
    }

    fn read(&self, cancel: &Cancellation) -> Result<State> {
        self.validate()?;
        check_cancel(cancel)?;
        crate::restore::require_clean(self.lock)?;
        let room = &self.lock.room;
        let emu = self.lock.check_emulator(self.roots)?;
        let emulator = emu.is_some();
        transaction::recover(room, emu.as_ref().unwrap_or(room), emulator)?;
        self.read_locked(cancel)
    }
    fn read_locked(&self, cancel: &Cancellation) -> Result<State> {
        let room = &self.lock.room;
        let emu = self.lock.check_emulator(self.roots)?;
        let emulator = emu.is_some();
        let (dir, rows) = if let Some(emu) = emu {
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
        };
        if rows.len() > MAX_ROOTS {
            return Err(unsafe_path());
        }
        if !emulator {
            if let Some(dir) = &state.dir {
                for row in &rows {
                    row.validate(false, self.roots.entry_dir.as_deref())?;
                }
                tree::check_locations(dir, &rows, cancel)?;
            }
        }
        for row in rows {
            row.validate(emulator, self.roots.entry_dir.as_deref())?;
            let path = wire(&row.selection);
            let relative = if emulator {
                &row.selection.relative
            } else {
                &path
            };
            let root = state.dir.as_ref().ok_or_else(changed)?;
            let file = root.read_path(relative)?;
            if file.metadata()?.is_dir() != row.directory {
                return Err(changed());
            }
            let mut live = Tree::default();
            live.scan(file, &path, self.store.limits, cancel)?;
            let mut slot = Slot {
                row,
                live,
                seed: None,
                install: false,
                conflict: false,
            };
            if !emulator && slot.active(self.roots) {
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
            state.slots.push(self.fresh(selection, source, cancel)?);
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
                    slot.row.disabled = false;
                    slot.row.source = Source::Manual;
                    self.review_seed(slot, cancel)?;
                } else {
                    if state.overlaps(&sel) {
                        return Err(unsafe_path());
                    }
                    state.slots.push(self.fresh(sel, Source::Manual, cancel)?);
                }
            }
            Edit::Remove(path) => {
                let slot = state.find(&rules::portable(path))?;
                if slot.row.source != Source::Manual || slot.row.disabled {
                    return Err(unsafe_path());
                }
                slot.row.disabled = true;
            }
            Edit::Exclude(path) => {
                let slot = state.find(&rules::portable(path))?;
                if slot.row.disabled {
                    return Err(changed());
                }
                slot.row.disabled = true;
            }
            Edit::Rediscover => self.discover(state, cancel)?,
            Edit::KeepLocal(sel) => {
                let slot = state.find(&sel)?;
                if !slot.conflict {
                    return Err(changed());
                }
                slot.row.seed = Some(slot.seed.take().ok_or_else(changed)?.digest()?);
                slot.conflict = false;
            }
            Edit::UseImported(sel) => {
                let slot = state.find(&sel)?;
                if !slot.conflict {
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
            if original != revision || state.slots.iter().any(|s| s.conflict) {
                return Err(changed());
            }
            return self.replace(state, None, original, cancel);
        }
        if let Some(edit) = edit {
            self.revise(&mut state, edit, cancel)?;
        } else {
            self.discover(&mut state, cancel)?;
        }
        if state.dirty {
            transaction::publish(
                &self.lock.room,
                &self.lock.room,
                false,
                cancel,
                |stage| {
                    let next = stage.mkdir(ACTIVE.as_ref(), 0o700)?;
                    for slot in &state.slots {
                        let seed = if slot.install {
                            self.source(slot.row.selection.base)?
                        } else {
                            None
                        };
                        for (path, content) in &slot.live.entries {
                            let (from, source) = if slot.install {
                                let from = path
                                    .strip_prefix(path.iter().next().ok_or_else(unsafe_path)?)
                                    .map_err(|_| unsafe_path())?;
                                (from, seed.as_ref())
                            } else {
                                (path.as_path(), state.dir.as_ref())
                            };
                            tree::copy(
                                source.unwrap_or(&next),
                                from,
                                &next,
                                path,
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

impl Player<'_> {
    /// Materialize missing bind targets only after the caller verifies game
    /// ownership. In-place registrations and original import sources are
    /// never modified. A fresh private prefix may not exist until first use.
    pub fn prepare_launch(&self, owned_game: bool, cancel: &Cancellation) -> Result<Report> {
        let report = self.prepare(cancel)?;
        if self.roots.emulator.is_some() {
            return Ok(report);
        }
        self.validate()?;
        let game = Dir::open(&self.roots.game)?;
        self.lock.check_game(&game)?;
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
