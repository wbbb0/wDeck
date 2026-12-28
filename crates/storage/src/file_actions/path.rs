use crate::fs::{Dir, Identity, RootIdentity, Stamp};
use crate::operations::evidence::Location;
use crate::relocation::owned;
use crate::{names, problem, Cancellation, Issue, Result};
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub const STAGING: &str = ".wdeck-file-actions";
pub const TRANSFER_STAGING: &str = ".wdeck-library-transfer";

pub fn private_component(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name == ".wdeck-staging"
        || name.starts_with(".wdeck-save-")
        || matches!(name.as_str(), STAGING | TRANSFER_STAGING)
}

fn trash_component(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name == ".trash" || name.starts_with(".trash-")
}

pub(super) fn unsafe_path() -> anyhow::Error {
    problem(
        Issue::UnsafePath,
        "file action is outside a user data location",
    )
}

pub(super) fn changed() -> anyhow::Error {
    problem(
        Issue::SourceChanged,
        "file action location or contents changed",
    )
}

pub(super) fn user_leaf(name: &str) -> Result<String> {
    if matches!(name, "." | "..") || private_component(name) || trash_component(name) {
        return Err(unsafe_path());
    }
    names::component_key(name)
}

pub(super) fn user_path(path: &Path) -> Result<()> {
    names::absolute_path(path)?;
    if path
        .ancestors()
        .any(|ancestor| ancestor.ends_with(Path::new(".local/share/Trash")))
    {
        return Err(unsafe_path());
    }
    for component in path.components().skip(1) {
        let name = component.as_os_str().to_str().ok_or_else(unsafe_path)?;
        if private_component(name) || trash_component(name) || name.chars().any(char::is_control) {
            return Err(unsafe_path());
        }
    }
    Ok(())
}

pub(crate) fn verify_tree_name(path: &Path) -> Result<()> {
    for component in path.components() {
        user_leaf(component.as_os_str().to_str().ok_or_else(unsafe_path)?)?;
    }
    Ok(())
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub struct ListedDirectory(Identity, Stamp, u64);

impl ListedDirectory {
    /// A new listing may observe changed contents in the same directory.
    /// Selecting or changing a listed item still requires full equality.
    pub fn same_directory(self, other: Self) -> bool {
        self.0 == other.0 && self.2 == other.2
    }

    pub fn from_dir(directory: &Dir) -> std::io::Result<Self> {
        Ok(Self(
            directory.identity()?,
            Stamp::of(&directory.metadata()?),
            directory.mount_id()?,
        ))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Folder {
    path: PathBuf,
    origin: RootIdentity,
    mount: u64,
}

impl Folder {
    /// Called off the session thread, for a delivered local browse page.
    pub fn capture(path: &Path, home: &Path) -> Result<Self> {
        user_path(path)?;
        let handle = RootIdentity::open_local_dir(path)?;
        owned(&handle.metadata()?)?;
        let point = handle.local_mount_point()?;
        if !path.starts_with(home) && (point == Path::new("/") || !path.starts_with(&point)) {
            return Err(unsafe_path());
        }
        let found = Self {
            path: path.to_owned(),
            origin: RootIdentity::from_dir(&handle)?,
            mount: handle.mount_id()?,
        };
        found.open_live()?;
        Ok(found)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn open_durable(&self) -> Result<Dir> {
        let dir = self.origin.open_verified(&self.path)?;
        owned(&dir.metadata()?)?;
        Ok(dir)
    }

    pub(super) fn open_live(&self) -> Result<Dir> {
        let dir = self.open_durable()?;
        if dir.mount_id()? != self.mount {
            return Err(changed());
        }
        Ok(dir)
    }

    pub fn rows(&self, names: impl IntoIterator<Item = String>) -> Result<Vec<Option<Row>>> {
        let dir = self.open_live()?;
        let rows = names
            .into_iter()
            .map(|name| self.capture_child(&dir, name).ok())
            .collect();
        self.open_live()?;
        Ok(rows)
    }

    pub fn listed_rows(
        &self,
        listed: ListedDirectory,
        names: impl IntoIterator<Item = (String, u64)>,
    ) -> Result<Vec<Option<Row>>> {
        let dir = self.open_live()?;
        if ListedDirectory::from_dir(&dir)? != listed {
            return Err(changed());
        }
        let rows = names
            .into_iter()
            .map(|(name, inode)| {
                let row = self.capture_child(&dir, name).ok()?;
                (row.stamp.object().1 == inode).then_some(row)
            })
            .collect();
        if ListedDirectory::from_dir(&self.open_live()?)? != listed {
            return Err(changed());
        }
        Ok(rows)
    }

    fn capture_child(&self, dir: &Dir, name: String) -> Result<Row> {
        user_leaf(&name)?;
        let file = dir.read(OsStr::new(&name))?;
        let metadata = file.metadata()?;
        owned(&metadata)?;
        if !(metadata.is_dir() || metadata.is_file() && metadata.nlink() == 1) {
            return Err(unsafe_path());
        }
        Ok(Row {
            folder: self.clone(),
            name,
            stamp: Stamp::of(&metadata),
            directory: metadata.is_dir(),
            size: metadata.len(),
        })
    }

    pub(super) fn target(
        &self,
        name: &str,
        allowed_old_name: Option<&str>,
        protected: &[PathBuf],
        cancel: &Cancellation,
    ) -> Result<(Dir, Location)> {
        let key = user_leaf(name)?;
        let path = self.path.join(name);
        crate::check_disjoint(std::slice::from_ref(&path), protected, cancel)?;
        let dir = self.open_live()?;
        for entry in dir.entries(crate::Limits::default().entries)? {
            cancel.check()?;
            if entry.to_str() != allowed_old_name
                && entry
                    .to_str()
                    .and_then(|name| names::component_key(name).ok())
                    .as_ref()
                    == Some(&key)
            {
                return Err(problem(
                    Issue::Conflict,
                    "file action destination already exists",
                ));
            }
        }
        let at = Location::capture(path, &dir)?;
        Ok((dir, at))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Row {
    folder: Folder,
    name: String,
    stamp: Stamp,
    directory: bool,
    size: u64,
}

impl Row {
    pub fn path(&self) -> PathBuf {
        self.folder.path.join(&self.name)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn directory(&self) -> bool {
        self.directory
    }

    pub fn size(&self) -> Option<u64> {
        (!self.directory).then_some(self.size)
    }

    pub(super) fn mount(&self) -> u64 {
        self.folder.mount
    }

    pub(super) fn open(
        &self,
        protected: &[PathBuf],
        cancel: &Cancellation,
    ) -> Result<(Dir, File, Location)> {
        let path = self.path();
        user_path(&path)?;
        crate::check_disjoint(std::slice::from_ref(&path), protected, cancel)?;
        let parent = self.folder.open_live()?;
        let at = Location::capture(path, &parent)?;
        let file = parent.read(OsStr::new(&self.name))?;
        let meta = file.metadata()?;
        owned(&meta)?;
        if Stamp::of(&meta) != self.stamp
            || self.directory != meta.is_dir()
            || (!self.directory && (!meta.is_file() || meta.nlink() != 1))
        {
            return Err(changed());
        }
        Ok((parent, file, at))
    }
}
