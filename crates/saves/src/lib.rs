//! Per-install save discovery, immutable snapshots and logged restoration.
//! All APIs that touch the filesystem are intended for worker threads.

#![cfg(target_os = "linux")]

mod restore;
mod snapshot;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fmt;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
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
    /// An app-owned Proton pfx directory, if used by this installation.
    pub prefix: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SaveBase {
    Game,
    Prefix,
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
    root: Dir,
    limits: SaveLimits,
}

/// Holds an exclusive nonblocking lock for one install. The session retains
/// this handle until the game's last save writer has exited.
pub struct InstallGuard {
    install: Uuid,
    room: Dir,
    store_identity: Identity,
    _lock: File,
    game: Option<(Identity, File)>,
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
        Ok(Self { root: dir, limits })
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
            _lock: lock,
            game: None,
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
        let mut guard = self.lock(install)?;
        let game = Dir::open(&roots.game)?;
        check_origin(&game, origin)?;
        let identity = game.identity()?;
        let directory = self.root.ensure_child(OsStr::new(".game-locks"), 0o700)?;
        directory.check_private()?;
        let key = format!("{:x}", Sha256::digest(serde_json::to_vec(&identity)?));
        let lock = exclusive_lock(&directory, OsStr::new(&key))?;
        if Dir::open(&roots.game)?.identity()? != identity {
            return Err(fail(
                SaveIssue::Changed,
                "game directory changed while acquiring its lock",
            ));
        }
        guard.game = Some((identity, lock));
        Ok(guard)
    }

    fn check_guard(&self, lock: &InstallGuard) -> Result<()> {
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
        snapshot::discover(roots, &game)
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
        if kind == SnapshotKind::BeforeRestore {
            return Err(fail(SaveIssue::UnsafePath, "reserved snapshot kind"));
        }
        snapshot::capture(self, lock, roots, selected, kind, retain, cancel)
    }

    pub fn list(&self, lock: &InstallGuard) -> Result<Vec<Snapshot>> {
        Ok(self.list_with_issues(lock)?.snapshots)
    }

    pub fn list_with_issues(&self, lock: &InstallGuard) -> Result<SnapshotListing> {
        self.check_guard(lock)?;
        snapshot::list(self, lock, &snapshot::store_dir(lock)?)
    }

    pub fn review_snapshot(&self, lock: &InstallGuard, id: SnapshotId) -> Result<SnapshotReview> {
        self.check_guard(lock)?;
        let (_, manifest) = snapshot::open_snapshot(self, lock, id)?;
        Ok(SnapshotReview(manifest))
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

fn exclusive_lock(room: &Dir, name: &OsStr) -> Result<File> {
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
    Ok(lock)
}

impl InstallGuard {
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
