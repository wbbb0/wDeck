use super::format::{self, invalid, unsafe_path, Package, MAX_PACKAGE};
use crate::snapshot::write_record;
use crate::{check_cancel, fail, Cancellation, Result, SaveIssue, SaveStore};
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use uuid::Uuid;
use wdeck_storage::fs::{Dir, Identity, Stamp};

const MARKER: &str = "wdeck-save-directory.json";
const LIMIT_ENTRIES: usize = 256;
const STAGING: &str = ".exchange-staging";

pub(super) struct Stage {
    parent: Dir,
    id: Uuid,
    identity: Identity,
    reader: File,
    named: bool,
    retained: bool,
}

impl Stage {
    fn directory(store: &SaveStore) -> Result<Dir> {
        let parent = store.root.ensure_child(OsStr::new(STAGING), 0o700)?;
        parent.check_private()?;
        store.root.sync()?;
        Ok(parent)
    }

    pub fn create(store: &SaveStore, persistent: Option<Uuid>) -> Result<(Self, File)> {
        let parent = Self::directory(store)?;
        let id = persistent.unwrap_or_else(Uuid::new_v4);
        let name = id.to_string();
        if persistent.is_some() && parent.has_name(OsStr::new(&name))? {
            // The caller holds the installation lock and checked that there is
            // no publication intent referencing this private name.
            ordinary(&parent, &name)?;
            parent.unlink(OsStr::new(&name), false)?;
        }
        let file = parent.create_file(OsStr::new(&name), 0o600)?;
        let identity = Identity::of(&file)?;
        let reader = ordinary(&parent, &name)?;
        if persistent.is_none() {
            parent.unlink(OsStr::new(&name), false)?;
        }
        Ok((
            Self {
                parent,
                id,
                identity,
                reader,
                named: persistent.is_some(),
                retained: false,
            },
            file,
        ))
    }

    pub fn reopen(store: &SaveStore, id: Uuid) -> Result<Self> {
        let parent = Self::directory(store)?;
        let reader = ordinary(&parent, &id.to_string())?;
        let identity = Identity::of(&reader)?;
        Ok(Self {
            parent,
            id,
            identity,
            reader,
            named: true,
            retained: true,
        })
    }

    pub fn id(&self) -> Uuid {
        self.id
    }

    pub fn open(&self) -> Result<File> {
        let mut file = self.reader.try_clone()?;
        file.seek(SeekFrom::Start(0))?;
        Ok(file)
    }

    pub fn retain(&mut self) -> Result<()> {
        self.parent.sync()?;
        self.retained = true;
        Ok(())
    }

    pub fn release(&mut self) {
        self.retained = false;
    }

    pub fn package(&self, cancel: &Cancellation) -> Result<Package> {
        format::read(&mut self.open()?, |_| Ok(None), cancel)
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let name = self.id.to_string();
        if self.named
            && !self.retained
            && ordinary(&self.parent, &name)
                .and_then(|reader| Ok(Identity::of(&reader)?))
                .ok()
                == Some(self.identity)
        {
            let _ = self.parent.unlink(OsStr::new(&name), false);
            let _ = self.parent.sync();
        }
    }
}

pub(super) fn changed() -> anyhow::Error {
    fail(SaveIssue::Changed, "save package or location changed")
}

fn ordinary(dir: &Dir, name: &str) -> Result<File> {
    let file = dir.read(OsStr::new(name))?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 || metadata.len() > MAX_PACKAGE {
        return Err(invalid());
    }
    Ok(file)
}

fn copy_stable(input: &mut File, output: &mut File, cancel: &Cancellation) -> Result<()> {
    let original = input.metadata()?;
    let before = Stamp::of(&original);
    let mut remaining = original.len();
    let mut buffer = vec![0; 128 * 1024];
    while remaining > 0 {
        check_cancel(cancel)?;
        let len = remaining.min(buffer.len() as u64) as usize;
        let count = input.read(&mut buffer[..len])?;
        if count == 0 {
            return Err(changed());
        }
        output.write_all(&buffer[..count])?;
        remaining -= count as u64;
    }
    if input.read(&mut [0u8; 1])? != 0 || Stamp::of(&input.metadata()?) != before {
        return Err(changed());
    }
    output.sync_all()?;
    Ok(())
}

fn check_protection(path: &Path, protected: &[PathBuf], cancel: &Cancellation) -> Result<()> {
    check_cancel(cancel)?;
    wdeck_storage::check_disjoint(&[path.to_owned()], protected, cancel)
        .map_err(|_| unsafe_path())?;
    check_cancel(cancel)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Marker {
    version: u32,
    id: Uuid,
}

pub struct Directory {
    path: PathBuf,
    directory: Dir,
    identity: Identity,
    mount: u64,
    marker: Option<Marker>,
}

impl std::fmt::Debug for Directory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SaveDirectory").finish_non_exhaustive()
    }
}

impl Directory {
    fn open(path: &Path, protected: &[PathBuf], cancel: &Cancellation) -> Result<Self> {
        if path.file_name().is_none() {
            return Err(unsafe_path());
        }
        check_protection(path, protected, cancel)?;
        let directory = Dir::open(path)?;
        Ok(Self {
            path: path.to_owned(),
            identity: directory.identity()?,
            mount: directory.mount_id()?,
            directory,
            marker: None,
        })
    }

    pub fn export(path: &Path, protected: &[PathBuf], cancel: &Cancellation) -> Result<Self> {
        Self::open(path, protected, cancel)
    }

    pub fn sync(path: &Path, protected: &[PathBuf], cancel: &Cancellation) -> Result<Self> {
        let mut result = Self::open(path, protected, cancel)?;
        if Dir::open(path.parent().ok_or_else(unsafe_path)?)?.mount_id()? != result.mount {
            return Err(unsafe_path());
        }
        result.marker = result.read_marker()?;
        if result.marker.is_none() && !result.directory.entries(LIMIT_ENTRIES)?.is_empty() {
            return Err(fail(
                SaveIssue::UnsafePath,
                "sync needs an empty or previously selected directory",
            ));
        }
        Ok(result)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn duplicate(&self) -> Result<Self> {
        Ok(Self {
            path: self.path.clone(),
            directory: self.directory.clone_handle()?,
            identity: self.identity,
            mount: self.mount,
            marker: self.marker,
        })
    }

    pub fn id(&self) -> Option<Uuid> {
        self.marker.map(|marker| marker.id)
    }

    fn read_marker(&self) -> Result<Option<Marker>> {
        if !self.directory.has_name(OsStr::new(MARKER))? {
            return Ok(None);
        }
        let file = ordinary(&self.directory, MARKER)?;
        if file.metadata()?.len() > 256 {
            return Err(invalid());
        }
        let marker: Marker = serde_json::from_reader(file.take(257)).map_err(|_| invalid())?;
        if marker.version != 1 || marker.id.is_nil() {
            return Err(invalid());
        }
        Ok(Some(marker))
    }

    fn mounted(&self) -> Result<()> {
        let reopened = Dir::open(&self.path)?;
        if reopened.mount_id()? != self.mount || reopened.identity()? != self.identity {
            return Err(changed());
        }
        Ok(())
    }

    pub fn recheck(&self, protected: &[PathBuf], cancel: &Cancellation) -> Result<()> {
        check_protection(&self.path, protected, cancel)?;
        self.mounted()?;
        if self.marker.is_some() && self.read_marker()? != self.marker {
            return Err(changed());
        }
        Ok(())
    }

    pub fn initialize(&mut self, id: Uuid, cancel: &Cancellation) -> Result<()> {
        self.mounted()?;
        if let Some(marker) = self.read_marker()? {
            if marker.id != id || self.marker.is_some_and(|old| old != marker) {
                return Err(changed());
            }
            self.marker = Some(marker);
            return Ok(());
        }
        check_cancel(cancel)?;
        if self.marker.is_some() || !self.directory.entries(LIMIT_ENTRIES)?.is_empty() {
            return Err(changed());
        }
        let marker = Marker { id, version: 1 };
        // The marker is also a no-replace publication. Another device may have
        // initialized the directory while this request was being reviewed.
        write_record(&self.directory, MARKER, &marker)?;
        self.marker = Some(marker);
        self.mounted()
    }

    pub(super) fn list(&self, cancel: &Cancellation) -> Result<Vec<(Uuid, u64, String)>> {
        self.mounted()?;
        if self.read_marker()? != self.marker {
            return Err(changed());
        }
        let mut names = Vec::new();
        for name in self.directory.entries(LIMIT_ENTRIES)? {
            check_cancel(cancel)?;
            if let Some(name) = name.to_str() {
                if let Some((origin, sequence)) = parse_name(name) {
                    names.push((origin, sequence, name.to_owned()));
                }
            }
        }
        Ok(names)
    }

    pub(super) fn receive(
        &self,
        store: &SaveStore,
        name: &str,
        cancel: &Cancellation,
    ) -> Result<Stage> {
        self.mounted()?;
        if self.marker.is_some() && self.read_marker()? != self.marker {
            return Err(changed());
        }
        let mut input = ordinary(&self.directory, name)?;
        let original = Identity::of(&input)?;
        let (stage, mut output) = Stage::create(store, None)?;
        if store.root.available()? < input.metadata()?.len() {
            return Err(fail(
                SaveIssue::NoSpace,
                "not enough private space for save package",
            ));
        }
        copy_stable(&mut input, &mut output, cancel)?;
        self.mounted()?;
        if Identity::of(&ordinary(&self.directory, name)?)? != original
            || (self.marker.is_some() && self.read_marker()? != self.marker)
        {
            return Err(changed());
        }
        Ok(stage)
    }

    pub(super) fn publish(
        &self,
        stage: &Stage,
        name: &str,
        fingerprint: [u8; 32],
        cancel: &Cancellation,
    ) -> Result<()> {
        self.mounted()?;
        if self.marker.is_some() && self.read_marker()? != self.marker {
            return Err(changed());
        }
        let destination = OsStr::new(name);
        if self.directory.has_name(destination)? {
            return self.verify_published(name, fingerprint, cancel);
        }
        if self.marker.is_some()
            && self.directory.entries(LIMIT_ENTRIES)?.len() >= LIMIT_ENTRIES - 1
        {
            return Err(fail(SaveIssue::Limit, "save sync directory is full"));
        }
        let temporary = format!(".wdeck-save-{}.part", Uuid::new_v4());
        let temp = OsStr::new(&temporary);
        let mut input = stage.open()?;
        if self.directory.available()? < input.metadata()?.len() {
            return Err(fail(
                SaveIssue::NoSpace,
                "not enough space for save package",
            ));
        }
        let mut output = self.directory.create_file(temp, 0o600)?;
        let identity = Identity::of(&output)?;
        let result = (|| {
            copy_stable(&mut input, &mut output, cancel)?;
            check_cancel(cancel)?;
            self.mounted()?;
            if Identity::of(&ordinary(&self.directory, &temporary)?)? != identity
                || (self.marker.is_some() && self.read_marker()? != self.marker)
            {
                return Err(changed());
            }
            self.directory
                .rename_noreplace(temp, &self.directory, destination)?;
            self.directory.sync()?;
            self.verify_published(name, fingerprint, cancel)
        })();
        if result.is_err() && self.directory.check_private().is_ok() {
            if let Ok(current) =
                ordinary(&self.directory, &temporary).and_then(|f| Ok(Identity::of(&f)?))
            {
                if current == identity {
                    let _ = self.directory.unlink(temp, false);
                    let _ = self.directory.sync();
                }
            }
        }
        result
    }

    pub(super) fn verify_published(
        &self,
        name: &str,
        fingerprint: [u8; 32],
        cancel: &Cancellation,
    ) -> Result<()> {
        let mut file = ordinary(&self.directory, name)?;
        let stamp = Stamp::of(&file.metadata()?);
        let result = format::read(&mut file, |_| Ok(None), cancel)?;
        self.mounted()?;
        if self.marker.is_some() && self.read_marker()? != self.marker {
            return Err(changed());
        }
        if result.fingerprint != fingerprint
            || Stamp::of(&ordinary(&self.directory, name)?.metadata()?) != stamp
        {
            return Err(changed());
        }
        Ok(())
    }
}

pub(super) fn receive(
    store: &SaveStore,
    path: &Path,
    protected: &[PathBuf],
    cancel: &Cancellation,
) -> Result<Stage> {
    check_protection(path, protected, cancel)?;
    let parent = path.parent().ok_or_else(unsafe_path)?;
    let dir = Directory::open(parent, &[], cancel)?;
    let name = path
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(unsafe_path)?;
    dir.receive(store, name, cancel)
}

fn parse_name(name: &str) -> Option<(Uuid, u64)> {
    let (origin, sequence) = name.strip_suffix(".wdsave")?.split_once('_')?;
    let identity = Uuid::parse_str(origin).ok()?;
    let number = sequence.parse().ok()?;
    (sync_name(identity, number) == name && number != 0).then_some((identity, number))
}

pub(super) fn sync_name(origin: Uuid, sequence: u64) -> String {
    format!("{origin}_{sequence:020}.wdsave")
}
