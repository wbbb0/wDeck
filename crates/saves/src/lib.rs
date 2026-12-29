//! Per-install save discovery, immutable snapshots and logged restoration.
//! All APIs that touch the filesystem are intended for worker threads.

#![cfg(target_os = "linux")]

mod emulator;
pub mod exchange;
#[cfg(test)]
mod lock_tests;
pub mod player;
mod restore;
mod snapshot;
pub mod sync;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fmt;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Once;
use uuid::Uuid;
use wdeck_storage::fs::{Dir, Identity};
pub use wdeck_storage::Cancellation;
pub use wdeck_storage::RootIdentity;

pub type Result<T> = anyhow::Result<T>;
pub type SnapshotId = Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum SaveIssue {
    Busy,
    UnsafePath,
    Unavailable,
    Changed,
    InvalidSnapshot,
    Limit,
    NoSpace,
    Cancelled,
    RecoveryNeeded,
    ProtectedSnapshot,
    Io,
}

#[derive(Debug)]
struct Failure(SaveIssue, &'static str);

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.1)
    }
}

impl std::error::Error for Failure {}

fn fail(issue: SaveIssue, message: &'static str) -> anyhow::Error {
    Failure(issue, message).into()
}

pub fn issue(error: &anyhow::Error) -> SaveIssue {
    if let Some(error) = error.downcast_ref::<Failure>() {
        return error.0;
    }
    if let Some(error) = error.downcast_ref::<io::Error>() {
        return match error.raw_os_error() {
            Some(libc::ENOSPC | libc::EDQUOT) => SaveIssue::NoSpace,
            Some(libc::ELOOP | libc::ENOTDIR | libc::EXDEV) => SaveIssue::UnsafePath,
            Some(libc::ENOENT | libc::ENODEV | libc::ESTALE) => SaveIssue::Unavailable,
            _ if error.kind() == io::ErrorKind::InvalidData => SaveIssue::UnsafePath,
            _ => SaveIssue::Io,
        };
    }
    SaveIssue::Io
}

fn check_cancel(cancel: &Cancellation) -> Result<()> {
    if cancel.is_cancelled() {
        return Err(fail(SaveIssue::Cancelled, "save operation cancelled"));
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SaveRoots {
    pub game: PathBuf,
    /// Relative parent of the selected executable. Never explore sibling games.
    pub entry_dir: Option<PathBuf>,
    /// A per-install private emulator directory. When set, the game is only
    /// an origin/lock anchor, never a source of save candidates or targets.
    pub emulator: Option<PathBuf>,
    /// An app-owned Proton pfx directory, if used by this installation.
    pub prefix: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SaveBase {
    Game,
    Prefix,
    Emulator,
}

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct SaveSelection {
    pub base: SaveBase,
    pub relative: PathBuf,
}

impl SaveSelection {
    pub fn validate(&self) -> Result<()> {
        snapshot::validate_target(self)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SaveCandidate {
    pub selection: SaveSelection,
    pub recommended: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotKind {
    Manual,
    Automatic,
    BeforeRestore,
    UncertainExit,
    BeforeClear,
    BeforeUninstall,
    Received,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub id: SnapshotId,
    pub install: Uuid,
    pub created_unix_millis: u64,
    pub kind: SnapshotKind,
    pub files: usize,
    pub bytes: u64,
    pub skipped_entries: usize,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SnapshotListing {
    pub snapshots: Vec<Snapshot>,
    pub unavailable: Vec<SnapshotId>,
}

/// Reviewed manifest, kept intact until a restore confirmation is applied.
#[derive(Debug)]
pub struct SnapshotReview(snapshot::Manifest);

impl SnapshotReview {
    pub fn snapshot(&self) -> &Snapshot {
        &self.0.summary
    }

    pub fn targets(&self) -> impl ExactSizeIterator<Item = (&SaveSelection, bool)> {
        self.0
            .entries
            .iter()
            .map(|entry| (&entry.target, entry.content.is_some()))
    }
}

/// Exact retirement set reviewed for one confirmation.
#[derive(Debug)]
pub struct SnapshotRetirement(snapshot::RetirementPlan);

impl SnapshotRetirement {
    pub fn snapshots(&self) -> impl ExactSizeIterator<Item = &Snapshot> {
        self.0.snapshots()
    }
}

/// Save locations and physical roots authorized by a clear confirmation.
pub struct ClearReview {
    install: Uuid,
    selected: Vec<SaveSelection>,
    inventory: snapshot::Inventory,
    clearance: Option<Clearance>,
    // Keep the original directories open so a replacement cannot reuse their inodes.
    roots: snapshot::Roots,
}

impl ClearReview {
    pub fn targets(&self) -> impl ExactSizeIterator<Item = &SaveSelection> {
        self.inventory.files.keys()
    }
}

/// Session-owned proof that the installation includes a game directory.
#[derive(Clone, Eq, PartialEq)]
pub struct Clearance {
    pub protected: Vec<PathBuf>,
    pub entry: PathBuf,
}

fn check_clearance(
    paths: &SaveRoots,
    selected: &[SaveSelection],
    clearance: Option<&Clearance>,
    cancel: &Cancellation,
) -> Result<()> {
    if paths.emulator.is_some() {
        return Err(fail(
            SaveIssue::UnsafePath,
            "emulator saves cannot be cleared or exchanged",
        ));
    }
    let game_targets: Vec<_> = selected
        .iter()
        .filter(|selection| selection.base == SaveBase::Game)
        .map(|selection| paths.game.join(&selection.relative))
        .collect();
    let check = |targets: &[PathBuf], protected: &[PathBuf]| -> Result<()> {
        let result = wdeck_storage::check_disjoint(targets, protected, cancel);
        check_cancel(cancel)?;
        result.map_err(|_| {
            fail(
                SaveIssue::UnsafePath,
                "selected save paths overlap protected data",
            )
        })
    };
    if !game_targets.is_empty() {
        let clearance = clearance
            .filter(|scope| scope.entry.is_absolute() && scope.entry.starts_with(&paths.game))
            .ok_or_else(|| {
                fail(
                    SaveIssue::UnsafePath,
                    "game save clearing requires a verified directory",
                )
            })?;
        let mut protected = clearance.protected.clone();
        protected.push(clearance.entry.clone());
        check(&game_targets, &protected)?;
    }
    if let Some(prefix) = &paths.prefix {
        let prefix_targets: Vec<_> = selected
            .iter()
            .filter(|selection| selection.base == SaveBase::Prefix)
            .map(|selection| prefix.join(&selection.relative))
            .collect();
        if !prefix_targets.is_empty() {
            check(&prefix_targets, std::slice::from_ref(&paths.game))?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RestoreOutcome {
    Clean,
    Restored {
        snapshot: SnapshotId,
        before: SnapshotId,
    },
    RolledBack {
        before: SnapshotId,
    },
}

#[derive(Clone, Copy, Debug)]
pub struct SaveLimits {
    pub max_files: usize,
    pub max_bytes: u64,
    pub max_depth: usize,
}

impl Default for SaveLimits {
    fn default() -> Self {
        Self {
            max_files: 100_000,
            max_bytes: 32 * 1024 * 1024 * 1024,
            max_depth: 48,
        }
    }
}

pub struct SaveStore {
    path: PathBuf,
    root: Dir,
    limits: SaveLimits,
}

/// Holds an exclusive nonblocking lock for one install. The session retains
/// this handle until the game's last save writer has exited.
pub struct InstallGuard {
    install: Uuid,
    room: Dir,
    store_identity: Identity,
    recover_creating: Once,
    // Drop the physical directory locks before making this install available.
    emulator: Option<(Identity, ExclusiveLock)>,
    game: Option<(Identity, ExclusiveLock)>,
    install_lock: ExclusiveLock,
}

impl SaveStore {
    pub fn open(root: &Path) -> Result<Self> {
        Self::open_with_limits(root, SaveLimits::default())
    }

    pub fn open_with_limits(root: &Path, limits: SaveLimits) -> Result<Self> {
        if !root.is_absolute() || root.file_name().is_none() {
            return Err(fail(SaveIssue::UnsafePath, "invalid save store directory"));
        }
        if limits.max_files == 0
            || limits.max_files > 100_000
            || limits.max_bytes == 0
            || limits.max_depth == 0
            || limits.max_depth > 64
        {
            return Err(fail(SaveIssue::Limit, "invalid save store limits"));
        }
        let dir = match Dir::open(root) {
            Ok(dir) => dir,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let (parent, name) = Dir::follow_parent(root)?;
                let dir = parent.ensure_child(&name, 0o700)?;
                parent.sync()?;
                dir
            }
            Err(error) => return Err(error.into()),
        };
        dir.check_private()?;
        Ok(Self {
            root: dir,
            limits,
            path: root.to_owned(),
        })
    }

    pub fn lock(&self, install: Uuid) -> Result<InstallGuard> {
        let name = install.to_string();
        let room = self.root.ensure_child(OsStr::new(&name), 0o700)?;
        room.check_private()?;
        self.root.sync()?;
        let lock = exclusive_lock(&room, OsStr::new("install-lock"))?;
        Ok(InstallGuard {
            install,
            room,
            store_identity: self.root.identity()?,
            recover_creating: Once::new(),
            emulator: None,
            game: None,
            install_lock: lock,
        })
    }

    /// Guard both the installation and the physical game directory. Different
    /// IDs resolving to the same directory cannot run or mutate saves together.
    pub fn lock_for(
        &self,
        install: Uuid,
        roots: &SaveRoots,
        origin: Option<&RootIdentity>,
    ) -> Result<InstallGuard> {
        self.lock_for_root(install, roots, origin, None)
    }

    /// Hold both installation locks across a reattachment. Transfer the original
    /// physical lease only after checking the new installation's seed data.
    pub fn lock_for_attachment(
        &self,
        install: Uuid,
        roots: &SaveRoots,
        origin: &RootIdentity,
        replacement: &mut InstallGuard,
    ) -> Result<InstallGuard> {
        self.check_guard(replacement)?;
        self.lock_for_root(install, roots, Some(origin), Some(replacement))
    }

    fn lock_for_root(
        &self,
        install: Uuid,
        roots: &SaveRoots,
        origin: Option<&RootIdentity>,
        replacement: Option<&mut InstallGuard>,
    ) -> Result<InstallGuard> {
        let mut guard = self.lock(install)?;
        let game = Dir::open(&roots.game)?;
        check_origin(&game, origin)?;
        let directory = self.root.ensure_child(OsStr::new(".game-locks"), 0o700)?;
        directory.check_private()?;
        let lock_dir = |dir: &Dir, path: &Path| -> Result<(Identity, ExclusiveLock)> {
            let identity = dir.identity()?;
            let key = format!("{:x}", Sha256::digest(serde_json::to_vec(&identity)?));
            let lock = exclusive_lock(&directory, OsStr::new(&key))?;
            if Dir::open(path)?.identity()? != identity {
                return Err(fail(
                    SaveIssue::Changed,
                    "directory changed while acquiring its lock",
                ));
            }
            Ok((identity, lock))
        };
        guard.game = Some(if let Some(candidate) = replacement {
            candidate.check_game(&game)?;
            candidate
                .game
                .take()
                .ok_or_else(|| fail(SaveIssue::Busy, "candidate lacks a physical lease"))?
        } else {
            lock_dir(&game, &roots.game)?
        });
        if let Some(path) = &roots.emulator {
            if roots.prefix.is_some() {
                return Err(fail(
                    SaveIssue::UnsafePath,
                    "conflicting private save roots",
                ));
            }
            let dir = emulator::ensure_private(path, install)?;
            guard.emulator = Some(lock_dir(&dir, path)?);
        }
        Ok(guard)
    }

    fn check_guard(&self, lock: &InstallGuard) -> Result<()> {
        if !lock.install_lock.owned_here() {
            return Err(fail(
                SaveIssue::Busy,
                "installation lock belongs to another process",
            ));
        }
        if self.root.identity()? != lock.store_identity {
            return Err(fail(
                SaveIssue::UnsafePath,
                "installation lock belongs to a different store",
            ));
        }
        let name = lock.install.to_string();
        if self.root.child(OsStr::new(&name))?.identity()? != lock.room.identity()? {
            return Err(fail(SaveIssue::Changed, "install store directory changed"));
        }
        Ok(())
    }

    pub fn discover(&self, roots: &SaveRoots) -> Result<Vec<SaveCandidate>> {
        self.discover_with_origin(roots, None)
    }

    pub fn discover_with_origin(
        &self,
        roots: &SaveRoots,
        origin: Option<&RootIdentity>,
    ) -> Result<Vec<SaveCandidate>> {
        let game = Dir::open(&roots.game)?;
        check_origin(&game, origin)?;
        snapshot::discover(roots, &game)
    }

    pub fn discover_guarded(
        &self,
        lock: &InstallGuard,
        roots: &SaveRoots,
    ) -> Result<Vec<SaveCandidate>> {
        self.check_guard(lock)?;
        let game = Dir::open(&roots.game)?;
        lock.check_game(&game)?;
        lock.check_emulator(roots)?;
        snapshot::discover(roots, &game)
    }

    /// Fingerprint the exact candidate data observed on the worker.
    pub fn candidate_proofs(
        &self,
        lock: &InstallGuard,
        roots: &SaveRoots,
        selected: &[SaveSelection],
        cancel: &Cancellation,
    ) -> Result<BTreeMap<SaveSelection, [u8; 32]>> {
        self.check_guard(lock)?;
        snapshot::candidate_proofs(self, lock, roots, selected, cancel)
    }

    pub fn snapshot(
        &self,
        lock: &InstallGuard,
        roots: &SaveRoots,
        selected: &[SaveSelection],
        kind: SnapshotKind,
        retain: usize,
        cancel: &Cancellation,
    ) -> Result<Snapshot> {
        self.check_guard(lock)?;
        restore::require_clean(lock)?;
        if matches!(
            kind,
            SnapshotKind::BeforeRestore
                | SnapshotKind::BeforeClear
                | SnapshotKind::BeforeUninstall
                | SnapshotKind::Received
        ) {
            return Err(fail(SaveIssue::UnsafePath, "reserved snapshot kind"));
        }
        snapshot::capture(self, lock, roots, selected, kind, retain, cancel)
    }

    /// Capture only explicitly selected paths and verify the published data.
    /// A valid but empty selection of directories requires no backup.
    pub fn backup_before_uninstall(
        &self,
        lock: &InstallGuard,
        roots: &SaveRoots,
        selected: &[SaveSelection],
        cancel: &Cancellation,
    ) -> Result<Option<Snapshot>> {
        self.check_guard(lock)?;
        restore::require_clean(lock)?;
        let Some(snapshot) = snapshot::capture_complete(
            self,
            lock,
            roots,
            selected,
            SnapshotKind::BeforeUninstall,
            cancel,
        )?
        else {
            return Ok(None);
        };
        snapshot::verify_complete(self, lock, roots, (selected, None), snapshot.id, cancel)?;
        Ok(Some(snapshot))
    }

    pub fn review_clear(
        &self,
        lock: &InstallGuard,
        paths: &SaveRoots,
        selected: &[SaveSelection],
        clearance: Option<&Clearance>,
        cancel: &Cancellation,
    ) -> Result<ClearReview> {
        self.check_guard(lock)?;
        restore::require_clean(lock)?;
        if selected.is_empty() || selected.len() > 128 {
            return Err(fail(SaveIssue::Limit, "invalid save selection count"));
        }
        let roots = snapshot::Roots::open(paths, selected, lock)?;
        check_clearance(paths, selected, clearance, cancel)?;
        let inventory = snapshot::scan(&roots, selected, self.limits, cancel, true)?;
        inventory.require_complete()?;
        if inventory.files.is_empty() {
            return Err(fail(
                SaveIssue::Unavailable,
                "no selected save files to clear",
            ));
        }
        Ok(ClearReview {
            install: lock.install,
            roots,
            selected: selected.to_vec(),
            inventory,
            clearance: clearance.cloned(),
        })
    }

    pub fn clear_reviewed(
        &self,
        lock: &InstallGuard,
        roots: &SaveRoots,
        review: &ClearReview,
        cancel: &Cancellation,
    ) -> Result<Snapshot> {
        self.check_guard(lock)?;
        if review.install != lock.install {
            return Err(fail(
                SaveIssue::Changed,
                "clear review belongs to another installation",
            ));
        }
        restore::clear_reviewed(self, lock, roots, review, cancel)
    }

    pub fn list(&self, lock: &InstallGuard) -> Result<Vec<Snapshot>> {
        Ok(self.list_with_issues(lock)?.snapshots)
    }

    pub fn list_with_issues(&self, lock: &InstallGuard) -> Result<SnapshotListing> {
        self.check_guard(lock)?;
        exchange::recover_receipt(self, lock)?;
        snapshot::list(self, lock, &snapshot::store_dir(lock)?)
    }

    pub fn review_snapshot(&self, lock: &InstallGuard, id: SnapshotId) -> Result<SnapshotReview> {
        self.check_guard(lock)?;
        exchange::recover_receipt(self, lock)?;
        let (_, manifest) = snapshot::open_snapshot(self, lock, id)?;
        Ok(SnapshotReview(manifest))
    }

    /// A missing ID selects the cleanup batch of superseded automatic copies.
    pub fn review_retirement(
        &self,
        lock: &InstallGuard,
        id: Option<SnapshotId>,
    ) -> Result<SnapshotRetirement> {
        self.check_guard(lock)?;
        restore::require_clean(lock)?;
        exchange::recover_receipt(self, lock)?;
        Ok(SnapshotRetirement(snapshot::plan_retirement(
            self, lock, id,
        )?))
    }

    pub fn retire_reviewed(
        &self,
        lock: &InstallGuard,
        review: &SnapshotRetirement,
        retired: &mut Vec<SnapshotId>,
        cancel: &Cancellation,
    ) -> Result<()> {
        self.check_guard(lock)?;
        restore::require_clean(lock)?;
        exchange::recover_receipt(self, lock)?;
        snapshot::retire_reviewed(self, lock, &review.0, retired, cancel)
    }

    /// Read already published manifests without acquiring the installation
    /// lock. History may omit a concurrent publication or retirement.
    pub fn latest_backup(root: &Path, install: Uuid) -> Result<Option<SnapshotReview>> {
        if !root.is_absolute() || root.file_name().is_none() {
            return Err(fail(SaveIssue::UnsafePath, "invalid save store directory"));
        }
        let directory = match Dir::open(root) {
            Ok(directory) => directory,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        directory.check_private()?;
        let store = Self {
            path: root.to_path_buf(),
            root: directory,
            limits: SaveLimits::default(),
        };
        Ok(snapshot::latest_backup(&store, install)?.map(SnapshotReview))
    }

    pub fn needs_recovery(&self, lock: &InstallGuard) -> Result<bool> {
        self.check_guard(lock)?;
        restore::needs_recovery(lock)
    }

    pub fn restore(
        &self,
        lock: &InstallGuard,
        roots: &SaveRoots,
        snapshot: SnapshotId,
        cancel: &Cancellation,
    ) -> Result<RestoreOutcome> {
        self.check_guard(lock)?;
        restore::restore(self, lock, roots, snapshot, None, cancel)
    }

    pub fn restore_reviewed(
        &self,
        lock: &InstallGuard,
        roots: &SaveRoots,
        review: &SnapshotReview,
        cancel: &Cancellation,
    ) -> Result<RestoreOutcome> {
        self.check_guard(lock)?;
        restore::restore(
            self,
            lock,
            roots,
            review.snapshot().id,
            Some(&review.0),
            cancel,
        )
    }

    pub fn recover(&self, lock: &InstallGuard, roots: &SaveRoots) -> Result<RestoreOutcome> {
        self.check_guard(lock)?;
        restore::recover(self, lock, roots)
    }
}

struct ExclusiveLock {
    file: File,
    owner: u32,
}

impl ExclusiveLock {
    fn owned_here(&self) -> bool {
        self.owner == std::process::id()
    }
}

impl Drop for ExclusiveLock {
    fn drop(&mut self) {
        // A concurrent fork shares this open file description until exec,
        // even with O_CLOEXEC. Only the acquiring process may release it.
        if self.owned_here() {
            unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
        }
    }
}

fn exclusive_lock(room: &Dir, name: &OsStr) -> Result<ExclusiveLock> {
    let lock = match room.create_file(name, 0o600) {
        Ok(lock) => {
            lock.sync_all()?;
            room.sync()?;
            lock
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => room.read(name)?,
        Err(error) => return Err(error.into()),
    };
    if !lock.metadata()?.is_file() {
        return Err(fail(SaveIssue::UnsafePath, "invalid install lock"));
    }
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::WouldBlock {
            return Err(fail(SaveIssue::Busy, "installation is in use"));
        }
        return Err(error.into());
    }
    Ok(ExclusiveLock {
        file: lock,
        owner: std::process::id(),
    })
}

impl InstallGuard {
    fn check_emulator(&self, roots: &SaveRoots) -> Result<Option<Dir>> {
        match (&self.emulator, &roots.emulator) {
            (None, None) => Ok(None),
            (Some((identity, _)), Some(path)) => {
                let dir = Dir::open(path)?;
                dir.check_private()?;
                if dir.identity()? != *identity {
                    return Err(fail(SaveIssue::Changed, "emulator root was replaced"));
                }
                Ok(Some(dir))
            }
            _ => Err(fail(SaveIssue::UnsafePath, "emulator root is not locked")),
        }
    }

    fn check_game(&self, game: &Dir) -> Result<()> {
        if let Some((identity, _)) = self.game.as_ref() {
            if *identity != game.identity()? {
                return Err(fail(
                    SaveIssue::Changed,
                    "game directory changed since locking",
                ));
            }
        }
        Ok(())
    }
}

fn check_origin(game: &Dir, origin: Option<&RootIdentity>) -> Result<()> {
    if let Some(expected) = origin {
        if RootIdentity::from_dir(game).ok().as_ref() != Some(expected) {
            return Err(fail(
                SaveIssue::Changed,
                "game directory belongs to a different storage origin",
            ));
        }
    }
    Ok(())
}
