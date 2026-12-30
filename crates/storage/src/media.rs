//! Session-owned media. Only the worker follows paths. Display metadata never
//! grants access to a path or a second file with a matching name.
mod codec;
mod publication;
mod scan;

use crate::file_actions::{self, Folder, Intent};
use crate::fs::{Dir, RootIdentity, Stamp};
use crate::{relocation, Cancellation, Result};
use anyhow::{ensure, Context};
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use uuid::Uuid;

pub use publication::Prepared;
pub use scan::Retention;

pub const MAX_BATCH: usize = 256;
const MAX_INDEX: usize = 65_536;
const MAX_RECORD: u64 = 16 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Game {
    pub title: String,
    pub platform: Option<String>,
    pub game_id: Option<String>,
    pub installation: Option<Uuid>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shot {
    pub captured_ms: i64,
    pub game: Option<Game>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Png,
    Jpeg(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Image,
    Video,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Metadata {
    version: u8,
    uuid: Uuid,
    kind: Kind,
    width: u32,
    height: u32,
    #[serde(flatten)]
    shot: Shot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Root {
    path: PathBuf,
    identity: RootIdentity,
    mount: u64,
}

impl Root {
    fn open(&self) -> Result<Dir> {
        let dir = self.identity.open_verified(&self.path)?;
        relocation::owned(&dir.metadata()?)?;
        ensure!(dir.mount_id()? == self.mount, "media mount changed");
        Ok(dir)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub id: String,
    pub kind: Kind,
    pub title: String,
    pub captured_ms: i64,
    pub width: u32,
    pub height: u32,
    pub bytes: u64,
    root: Arc<Root>,
    name: String,
    image: Stamp,
    package: Option<Box<Package>>,
    trashable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Package {
    folder: String,
    folder_stamp: Stamp,
    json: Stamp,
}

impl Entry {
    pub fn matches(&self, other: &Self) -> bool {
        self == other
    }

    /// Returns a pinned, read-only descriptor, never a path to reopen later.
    pub fn open(&self) -> Result<File> {
        Ok(self.open_pinned()?.0)
    }

    /// Keep the package handle for streams that must observe recycling even
    /// though moving an entire package does not change the image's own stamp.
    pub fn open_pinned(&self) -> Result<(File, Option<Dir>)> {
        let root = self.root.open()?;
        let directory = match &self.package {
            Some(pkg) => {
                let dir = root.child(OsStr::new(&pkg.folder))?;
                ensure!(
                    Stamp::of(&dir.metadata()?) == pkg.folder_stamp,
                    "media package changed"
                );
                dir
            }
            None => root,
        };
        let file = regular(&directory, &self.name)?;
        ensure!(Stamp::of(&file.metadata()?) == self.image, "media changed");
        Ok((file, self.package.is_some().then_some(directory)))
    }

    pub fn can_trash(&self) -> bool {
        self.trashable
    }

    pub fn root(&self) -> &Path {
        &self.root.path
    }

    pub fn verify_selection(&self) -> Result<()> {
        ensure!(self.can_trash(), "media requires review");
        self.open()?;
        if let Some(pkg) = &self.package {
            let dir = self.root.open()?.child(OsStr::new(&pkg.folder))?;
            let json = format!("{}.json", pkg.folder);
            ensure!(
                pair(&dir, &self.name, &json)
                    && Stamp::of(&regular(&dir, &json)?.metadata()?) == pkg.json
                    && Stamp::of(&dir.metadata()?) == pkg.folder_stamp,
                "media package changed"
            );
        }
        Ok(())
    }

    pub fn review_trash(
        &self,
        home: &Path,
        protected: &[PathBuf],
        cancel: &Cancellation,
    ) -> Result<Intent> {
        cancel.check()?;
        self.verify_selection()?;
        let folder = Folder::capture(self.root(), home)?;
        let leaf = self.package.as_ref().map_or(&self.name, |pkg| &pkg.folder);
        let row = folder
            .rows([leaf.clone()])?
            .pop()
            .flatten()
            .context("media unavailable")?;
        let intent = file_actions::review(
            file_actions::Request {
                kind: file_actions::Kind::Trash,
                source: Some(&row),
                target: None,
            },
            protected,
            cancel,
        )?;
        self.verify_selection()?;
        Ok(intent)
    }
}

fn pair(dir: &Dir, image: &str, json: &str) -> bool {
    dir.entries(2)
        .is_ok_and(|names| names.len() == 2 && names.iter().all(|s| s == image || s == json))
}

fn regular(dir: &Dir, name: &str) -> Result<File> {
    let file = dir.read(OsStr::new(name))?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.nlink() == 1 && metadata.uid() == unsafe { libc::geteuid() },
        "invalid media file"
    );
    Ok(file)
}

fn write_record<T: Serialize>(dir: &Dir, name: &str, data: &T) -> Result<()> {
    let bytes = serde_json::to_vec(data)?;
    ensure!(bytes.len() as u64 <= MAX_RECORD, "media record too large");
    let mut file = dir.create_unnamed_file(0o600)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    dir.link_unnamed_file(&file, OsStr::new(name))?;
    dir.sync()?;
    Ok(())
}

fn read_record<T: serde::de::DeserializeOwned>(dir: &Dir, name: &str) -> Result<T> {
    let file = regular(dir, name)?;
    let mut bytes = Vec::new();
    file.take(MAX_RECORD + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= MAX_RECORD, "media record too large");
    Ok(serde_json::from_slice(&bytes)?)
}

#[derive(Clone, Debug)]
pub struct Library {
    root: PathBuf,
    data: PathBuf,
}

struct OpenLibrary {
    root: Arc<Root>,
    dir: Dir,
    index: Dir,
    pending: Dir,
}

impl Library {
    pub fn new(root: PathBuf, data: PathBuf) -> Self {
        Self { root, data }
    }

    /// Open the bound media directory for same-volume publication of external files.
    pub fn open_root(&self) -> Result<Dir> {
        Ok(self.open()?.dir)
    }

    fn open(&self) -> Result<OpenLibrary> {
        ensure!(
            !self.data.starts_with(&self.root),
            "media index must be private"
        );
        let data = RootIdentity::open_local_dir(&self.data)?;
        data.check_private()?;
        let index = data.ensure_child(OsStr::new("media-index"), 0o700)?;
        index.check_private()?;
        data.sync()?;
        let pending = index.ensure_child(OsStr::new("pending"), 0o700)?;
        pending.check_private()?;
        index.sync()?;
        let binding = "origin";
        let dir = if index.has_name(OsStr::new(binding))? {
            let origin: RootIdentity = read_record(&index, binding)?;
            origin.open_verified(&self.root)?
        } else {
            let parent = self.root.parent().context("missing media parent")?;
            let pictures = match RootIdentity::open_local_dir(parent) {
                Ok(dir) => dir,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    let home =
                        RootIdentity::open_local_dir(parent.parent().context("missing home")?)?;
                    relocation::owned(&home.metadata()?)?;
                    let dir =
                        home.ensure_child(parent.file_name().context("missing pictures")?, 0o700)?;
                    home.sync()?;
                    dir
                }
                Err(error) => return Err(error.into()),
            };
            relocation::owned(&pictures.metadata()?)?;
            let dir = pictures
                .ensure_child(self.root.file_name().context("missing media root")?, 0o700)?;
            pictures.sync()?;
            check_root(&dir)?;
            let origin = RootIdentity::from_dir(&dir)?;
            if let Err(error) = write_record(&index, binding, &origin) {
                if !error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::AlreadyExists)
                {
                    return Err(error);
                }
                ensure!(
                    origin == read_record::<RootIdentity>(&index, binding)?,
                    "media root changed"
                );
            }
            dir
        };
        check_root(&dir)?;
        let root = Arc::new(Root {
            path: self.root.clone(),
            identity: RootIdentity::from_dir(&dir)?,
            mount: dir.mount_id()?,
        });
        root.open()?;
        Ok(OpenLibrary {
            root,
            dir,
            index,
            pending,
        })
    }
}

fn check_root(dir: &Dir) -> Result<()> {
    let meta = dir.metadata()?;
    relocation::owned(&meta)?;
    ensure!(
        meta.mode() & 0o700 == 0o700 && dir.supports_live_stamps(),
        "unsupported media directory"
    );
    Ok(())
}

#[cfg(test)]
mod tests;
