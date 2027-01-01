//! Local files for one HTTP download. These operations block and belong on
//! workers. Session persists the stage before transport, the transport's
//! seal before planning, and the plan before rename. Only the transport
//! can certify complete byte ranges.
use crate::fs::{open_component, Dir, Stamp};
use crate::{problem, Issue, Result, RootIdentity};
use serde::{Deserialize, Serialize};
use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions, TryLockError};
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use uuid::Uuid;

mod destination;
pub use destination::safe_name;
#[cfg(test)]
mod tests;

const STAGING: &str = ".wdeck-downloads";

/// For the default path, origin can describe the nearest existing parent.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Destination {
    path: PathBuf,
    origin: RootIdentity,
    missing: u8,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Stage {
    destination: Destination,
    directory: RootIdentity,
    task: Uuid,
    attempt: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    nonce: Option<Uuid>,
    file: RootIdentity,
}

/// Evidence from the transport's still-open handle, without its path.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Seal {
    file: RootIdentity,
    stamp: Stamp,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    stage: Stage,
    name: String,
    stamp: Stamp,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Published(Box<Receipt>);

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct Receipt {
    destination: Destination,
    name: String,
    file: RootIdentity,
    stamp: Stamp,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Recovery {
    Pending,
    Published(Published),
}

fn changed() -> anyhow::Error {
    problem(Issue::SourceChanged, "download location or file changed")
}

fn review() -> anyhow::Error {
    problem(Issue::Review, "download requires verification")
}

fn lock(file: &File) -> Result<()> {
    file.try_lock().map_err(|e| match e {
        TryLockError::WouldBlock => problem(Issue::Busy, "download file is in use"),
        TryLockError::Error(e) => e.into(),
    })
}

fn leaf(task: Uuid, attempt: u64, nonce: Option<Uuid>) -> OsString {
    match nonce {
        Some(id) => format!("{}-{attempt}-{}.part", task.simple(), id.simple()),
        None => format!("{}-{attempt}.part", task.simple()),
    }
    .into()
}

fn retired(name: &OsStr) -> OsString {
    std::path::Path::new(name)
        .with_extension("discard")
        .into_os_string()
}

impl Destination {
    /// Called only after task confirmation. The returned lock follows the
    /// open file description, including any clones handed to the transport.
    pub fn create(&self, task: Uuid, attempt: u64) -> Result<(Stage, File)> {
        self.create_part(task, attempt, None)
    }

    /// Only when no stage is registered. A crash between exclusive creation
    /// and recording the identity can leave an empty file. Never adopt or
    /// delete it by name. A fresh nonce also works without O_TMPFILE.
    pub fn create_fresh(&self, task: Uuid, attempt: u64) -> Result<(Stage, File)> {
        self.create_part(task, attempt, Some(Uuid::new_v4()))
    }

    fn create_part(&self, task: Uuid, attempt: u64, nonce: Option<Uuid>) -> Result<(Stage, File)> {
        let dir = self.resolve(true)?;
        if dir.available()? == 0 {
            return Err(problem(Issue::NoSpace, "no space for download"));
        }
        let destination = Self {
            path: self.path.clone(),
            origin: RootIdentity::from_dir(&dir)?,
            missing: 0,
        };
        let room = dir.ensure_child(OsStr::new(STAGING), 0o700)?;
        room.check_private()?;
        let directory = RootIdentity::from_dir(&room)?;
        if !directory.same_volume(&destination.origin) {
            return Err(changed());
        }
        dir.sync()?;
        let name = leaf(task, attempt, nonce);
        if room.has_name(&retired(&name))? {
            return Err(review());
        }
        let file = open_component(
            room.duplicate_file()?.as_fd(),
            &name,
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
            0o600,
            true,
        )?;
        let stage = Stage {
            destination,
            directory,
            task,
            attempt,
            nonce,
            file: RootIdentity::from_file(&file)?,
        };
        lock(&file)?;
        file.sync_all()?;
        room.sync().map_err(|_| review())?;
        stage.check_file(&stage.dirs()?.1.probe_child(&name)?)?;
        Ok((stage, file))
    }
}

impl Seal {
    /// After the last write, before returning success or closing the file.
    /// Use the engine's final byte count, never a progress estimate.
    pub fn capture(file: &File, bytes: u64) -> Result<Self> {
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() != bytes {
            return Err(review());
        }
        let stamp = Stamp::of(&meta);
        file.sync_all()?;
        let identity = RootIdentity::from_file(file)?;
        if !identity.supports_relocation() || Stamp::of(&file.metadata()?) != stamp {
            return Err(review());
        }
        Ok(Self {
            file: identity,
            stamp,
        })
    }
}

impl Stage {
    pub fn task(&self) -> Uuid {
        self.task
    }

    pub fn attempt(&self) -> u64 {
        self.attempt
    }

    pub fn destination(&self) -> &Destination {
        &self.destination
    }

    fn name(&self) -> OsString {
        leaf(self.task, self.attempt, self.nonce)
    }

    fn dirs(&self) -> Result<(Dir, Dir)> {
        let dir = self.destination.open()?;
        let room = dir.child(OsStr::new(STAGING)).map_err(|_| review())?;
        room.check_private()?;
        if RootIdentity::from_dir(&room)? != self.directory
            || !self.directory.same_volume(&self.destination.origin)
        {
            return Err(review());
        }
        Ok((dir, room))
    }

    fn check_file(&self, file: &File) -> Result<Stamp> {
        let meta = file.metadata()?;
        if !meta.is_file()
            || meta.nlink() != 1
            || meta.uid() != unsafe { libc::geteuid() }
            || meta.mode() & 0o177 != 0
            || !self.file.supports_relocation()
            || !self.file.same_volume(&self.directory)
            || RootIdentity::from_file(file)? != self.file
        {
            return Err(review());
        }
        Ok(Stamp::of(&meta))
    }

    /// Pin and validate the inode before opening it for writing. O_PATH never
    /// activates a device or blocks waiting on a replaced FIFO.
    fn locked(&self, room: &Dir, name: &OsStr) -> Result<File> {
        let pinned = room.probe_child(name).map_err(|_| review())?;
        self.check_file(&pinned)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(Dir::descriptor_path(&pinned))?;
        lock(&file)?;
        self.check_file(&room.probe_child(name).map_err(|_| review())?)?;
        Ok(file)
    }

    /// This never truncates and does not certify any checkpoint prefixes.
    pub fn open(&self) -> Result<File> {
        self.locked(&self.dirs()?.1, &self.name())
    }

    /// Logical length, including holes. Not the amount of completed data.
    pub fn bytes(&self) -> Result<u64> {
        Ok(self.open()?.metadata()?.len())
    }

    /// Only after cancellation/reset has committed and any publication
    /// intent has been reconciled. A lost cleanup acknowledgement is safe.
    pub fn discard(&self) -> Result<()> {
        let (_, room) = self.dirs()?;
        let name = self.name();
        let trash = retired(&name);
        let _guard = match (room.has_name(&name)?, room.has_name(&trash)?) {
            (false, false) => return room.sync().map_err(|_| review()),
            (true, true) => return Err(review()),
            (false, true) => self.locked(&room, &trash)?,
            (true, false) => {
                let file = self.locked(&room, &name)?;
                // Isolate the name, then recheck the moved inode before
                // unlinking. A replacement must survive for review.
                room.rename_noreplace(&name, &room, &trash)?;
                self.check_file(&room.probe_child(&trash).map_err(|_| review())?)?;
                file
            }
        };
        room.unlink(&trash, false)?;
        room.sync().map_err(|_| review())
    }

    /// For callers certifying their bytes here. Across a worker handoff use
    /// the seal captured by the original writer instead.
    pub fn plan(&self, name: &str, bytes: u64) -> Result<Plan> {
        let (dir, room) = self.dirs()?;
        let file = self.locked(&room, &self.name())?;
        let seal = Seal::capture(&file, bytes)?;
        self.choose(&dir, name, seal.stamp)
    }

    pub fn plan_sealed(&self, name: &str, seal: &Seal) -> Result<Plan> {
        if self.file != seal.file {
            return Err(review());
        }
        self.plan_checked(name, seal.stamp)
    }

    fn check_stage(&self, room: &Dir, stamp: Stamp) -> Result<File> {
        let file = self.locked(room, &self.name())?;
        if !Stamp::of(&file.metadata()?).same_after_remount(stamp) {
            return Err(review());
        }
        Ok(file)
    }

    fn plan_checked(&self, name: &str, stamp: Stamp) -> Result<Plan> {
        let (dir, room) = self.dirs()?;
        let _guard = self.check_stage(&room, stamp)?;
        self.choose(&dir, name, stamp)
    }

    fn choose(&self, dir: &Dir, name: &str, stamp: Stamp) -> Result<Plan> {
        let name = destination::unique(dir, self.destination.path(), name)?;
        Ok(Plan {
            stage: self.clone(),
            name,
            stamp,
        })
    }
}

impl Plan {
    pub fn stage(&self) -> &Stage {
        &self.stage
    }

    pub fn path(&self) -> PathBuf {
        self.stage.destination.path.join(&self.name)
    }

    /// Resolve a collision without accepting new metadata for the original
    /// payload. Pass the initial suggestion to avoid nesting suffixes.
    pub fn replan(&self, name: &str) -> Result<Self> {
        self.stage.plan_checked(name, self.stamp)
    }

    /// Persist this exact plan before calling. On Conflict, call replan
    /// and persist the new plan before retrying.
    pub fn publish(&self) -> Result<Published> {
        let (dir, room) = self.stage.dirs()?;
        let _guard = self.stage.check_stage(&room, self.stamp)?;
        if safe_name(&self.name) != self.name {
            return Err(review());
        }
        room.rename_noreplace(&self.stage.name(), &dir, OsStr::new(&self.name))?;
        self.finish(&dir, &room)
    }

    /// Reconcile a persisted plan without changing any names on disk.
    pub fn recover(&self) -> Result<Recovery> {
        let (dir, room) = self.stage.dirs()?;
        if room.has_name(&self.stage.name())? {
            self.stage.check_stage(&room, self.stamp)?;
            return Ok(Recovery::Pending);
        }
        self.finish(&dir, &room).map(Recovery::Published)
    }

    fn finish(&self, dir: &Dir, room: &Dir) -> Result<Published> {
        dir.sync().and_then(|_| room.sync()).map_err(|_| review())?;
        self.receipt().map_err(|_| review())
    }

    fn receipt(&self) -> Result<Published> {
        let (dir, room) = self.stage.dirs()?;
        if room.has_name(&self.stage.name())? || safe_name(&self.name) != self.name {
            return Err(review());
        }
        let final_file = dir.probe_child(OsStr::new(&self.name))?;
        let stamp = self.stage.check_file(&final_file)?;
        if !stamp.same_after_rename(self.stamp) {
            return Err(review());
        }
        Ok(Published(Box::new(Receipt {
            destination: self.stage.destination.clone(),
            name: self.name.clone(),
            file: self.stage.file.clone(),
            stamp,
        })))
    }
}

impl Published {
    pub fn path(&self) -> PathBuf {
        self.0.destination.path.join(&self.0.name)
    }

    /// For handoff only. The receiving application must still validate its
    /// own source and permissions. No dependency on retained staging data.
    pub fn verify(&self) -> Result<PathBuf> {
        let dir = self.0.destination.open()?;
        let file = dir
            .probe_child(OsStr::new(&self.0.name))
            .map_err(|_| changed())?;
        let metadata = file.metadata()?;
        if !metadata.is_file()
            || !Stamp::of(&metadata).same_after_remount(self.0.stamp)
            || RootIdentity::from_file(&file)? != self.0.file
        {
            return Err(changed());
        }
        Ok(self.path())
    }
}
