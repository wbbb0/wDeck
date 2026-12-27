use super::LocationState;
use crate::fs::{Dir, Stamp};
use crate::tree::{scan_dir, LivePayload};
use crate::{issue, problem, Cancellation, Issue, Limits, Result, RootIdentity};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub(crate) fn changed() -> anyhow::Error {
    problem(
        Issue::SourceChanged,
        "confirmed storage object or parent changed",
    )
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Location {
    pub(crate) path: PathBuf,
    parent: RootIdentity,
}

impl Location {
    pub(crate) fn capture(path: PathBuf, parent: &Dir) -> Result<Self> {
        let name = Self {
            path,
            parent: RootIdentity::from_dir(parent)?,
        };
        name.validate_handle(parent)?;
        Ok(name)
    }

    pub(crate) fn capture_path(path: PathBuf) -> Result<Self> {
        let parent = RootIdentity::open_local_dir(parent_path(&path)?)?;
        Self::capture(path, &parent)
    }

    pub(crate) fn alternate_leaf(&self, name: &str) -> Self {
        Self {
            path: self.path.with_file_name(name),
            parent: self.parent.clone(),
        }
    }

    pub(crate) fn leaf(&self) -> Result<&OsStr> {
        self.path.file_name().ok_or_else(changed)
    }

    pub(crate) fn open(&self) -> Result<Dir> {
        let dir = RootIdentity::open_local_dir(parent_path(&self.path)?)?;
        if RootIdentity::from_dir(&dir)? != self.parent {
            return Err(changed());
        }
        Ok(dir)
    }

    pub(crate) fn validate_handle(&self, parent: &Dir) -> Result<()> {
        if parent.identity()? != self.open()?.identity()? {
            return Err(changed());
        }
        Ok(())
    }

    pub(crate) fn read(&self, dir: &Dir) -> Result<Option<File>> {
        match dir.read(self.leaf()?) {
            Ok(file) => Ok(Some(file)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn require_empty(&self, dir: &Dir) -> Result<()> {
        if dir.has_name(self.leaf()?)? {
            return Err(problem(
                Issue::Conflict,
                "confirmed storage name is occupied",
            ));
        }
        Ok(())
    }
}

fn parent_path(path: &Path) -> Result<&Path> {
    path.parent().ok_or_else(changed)
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Evidence {
    identity: RootIdentity,
    stamp: Stamp,
    directory: bool,
    digest: Option<[u8; 32]>,
}

#[derive(Clone, Copy)]
pub(crate) enum ContentCheck<'a> {
    Skip,
    Read,
    Live(&'a LivePayload),
}

impl Evidence {
    pub(crate) fn capture(file: &File, digest: Option<[u8; 32]>) -> Result<Self> {
        let metadata = file.metadata()?;
        Ok(Self {
            identity: RootIdentity::from_file(file)?,
            stamp: Stamp::of(&metadata),
            directory: metadata.is_dir(),
            digest,
        })
    }

    pub(crate) fn check(&self, file: &File, renamed: bool) -> Result<()> {
        let metadata = file.metadata()?;
        let stamp = Stamp::of(&metadata);
        let same_stamp = if renamed {
            stamp.same_after_rename(self.stamp)
        } else {
            stamp.same_after_remount(self.stamp)
        };
        if !same_stamp
            || metadata.is_dir() != self.directory
            || (metadata.is_file() && metadata.nlink() != 1)
            || RootIdentity::from_file(file)? != self.identity
        {
            return Err(changed());
        }
        Ok(())
    }

    pub(crate) fn digest(&self) -> Option<[u8; 32]> {
        self.digest
    }

    pub(crate) fn check_digest(&self, digest: [u8; 32]) -> Result<()> {
        if self.digest != Some(digest) {
            return Err(changed());
        }
        Ok(())
    }

    pub(crate) fn check_file_digest(
        &self,
        file: File,
        limits: Limits,
        cancel: &Cancellation,
    ) -> Result<()> {
        self.check_digest(digest_file(file, limits, cancel)?)
    }

    pub(crate) fn observe(
        &self,
        at: &Location,
        limits: Limits,
        cancel: &Cancellation,
        renamed: bool,
        content: ContentCheck<'_>,
    ) -> LocationState {
        observe((|| {
            cancel.check()?;
            let dir = at.open()?;
            let Some(file) = at.read(&dir)? else {
                return Ok(false);
            };
            self.check(&file, renamed)?;
            if matches!(content, ContentCheck::Skip) {
                return Ok(true);
            }
            let snapshot = Stamp::of(&file.metadata()?);
            if self.digest.is_some() {
                if self.directory {
                    let payload = Dir::from_file(file.try_clone()?)?;
                    if let ContentCheck::Live(proof) = content {
                        self.check_digest(proof.tree.content_digest())?;
                        proof.verify(&payload, cancel)?;
                    } else {
                        self.check_digest(scan_dir(&payload, limits, cancel)?.content_digest())?;
                    }
                } else {
                    self.check_file_digest(file.try_clone()?, limits, cancel)?;
                }
            }
            self.check(&file, renamed)?;
            at.validate_handle(&dir)?;
            // Ensure the name still denotes the file scanned above.
            let current = at.read(&dir)?.ok_or_else(changed)?;
            self.check(&current, renamed)?;
            if Stamp::of(&current.metadata()?) != snapshot {
                return Err(changed());
            }
            Ok(true)
        })())
    }
}

fn digest_file(mut file: File, limits: Limits, cancel: &Cancellation) -> Result<[u8; 32]> {
    let length = file.metadata()?.len();
    if length > limits.bytes {
        return Err(problem(Issue::Limit, "recovery file exceeds byte limit"));
    }
    let mut remaining = length;
    let mut buffer = vec![0u8; 256 * 1024];
    let mut digest = Sha256::new();
    while remaining > 0 {
        cancel.check()?;
        let size = remaining.min(buffer.len() as u64) as usize;
        file.read_exact(&mut buffer[..size])?;
        digest.update(&buffer[..size]);
        remaining -= size as u64;
    }
    Ok(digest.finalize().into())
}

fn observe(result: Result<bool>) -> LocationState {
    match result {
        Ok(true) => LocationState::Expected,
        Ok(false) => LocationState::Missing,
        Err(error)
            if matches!(
                issue(&error),
                Issue::Conflict | Issue::SourceChanged | Issue::UnsafePath
            ) =>
        {
            LocationState::Conflict
        }
        Err(_) => LocationState::Unavailable,
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct TrashInfo {
    pub(crate) location: Location,
    identity: RootIdentity,
    body: String,
}

impl TrashInfo {
    pub(crate) fn prepare(location: Location, dir: &Dir, body: String) -> Result<(Self, File)> {
        location.require_empty(dir)?;
        // Fix the identity before SQLite commits the intent. An interrupted
        // preparation leaves no named file in the system trash.
        let mut file = dir.create_unnamed_file(0o600)?;
        file.write_all(body.as_bytes())?;
        file.sync_all()?;
        let info = Self {
            location,
            identity: RootIdentity::from_file(&file)?,
            body,
        };
        Ok((info, file))
    }

    pub(crate) fn check(&self, file: File) -> Result<()> {
        let metadata = file.metadata()?;
        if !metadata.is_file()
            || metadata.nlink() != 1
            || metadata.len() != self.body.len() as u64
            || metadata.uid() != unsafe { libc::geteuid() }
            || RootIdentity::from_file(&file)? != self.identity
        {
            return Err(changed());
        }
        let mut bytes = Vec::with_capacity(self.body.len());
        file.take(self.body.len() as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes != self.body.as_bytes() {
            return Err(changed());
        }
        Ok(())
    }

    pub(crate) fn observe(&self) -> LocationState {
        observe((|| {
            let dir = self.location.open()?;
            let Some(file) = self.location.read(&dir)? else {
                return Ok(false);
            };
            self.check(file)?;
            self.location.validate_handle(&dir)?;
            Ok(true)
        })())
    }
}
