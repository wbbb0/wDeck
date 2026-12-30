use super::path::{changed, unsafe_path};
use super::{payload, Object};
use crate::fs::{Dir, RootIdentity};
use crate::operations::evidence::{Location, TrashInfo};
use crate::relocation;
use crate::{problem, Cancellation, Issue, LocationState, Result};
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::fs::File;
use std::path::{Path, PathBuf};
use uuid::Uuid;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct Ticket {
    pub object: Object,
    info: TrashInfo,
}

impl Ticket {
    pub fn expected(&self, cancel: &Cancellation) -> bool {
        self.info.observe() == LocationState::Expected
            && payload::verify(&self.object, true, cancel).is_ok()
    }

    pub(super) fn unused(&self, original: &Object, cancel: &Cancellation) -> Result<()> {
        let trash = self.object.at.open()?;
        let info = self.info.location.open()?;
        self.object.at.require_empty(&trash)?;
        self.info.location.require_empty(&info)?;
        payload::verify(original, false, cancel)?;
        self.object.at.validate_handle(&trash)?;
        self.info.location.validate_handle(&info)?;
        self.object.at.require_empty(&trash)?;
        self.info.location.require_empty(&info)?;
        cancel.check()
    }

    /// A crash can leave the verified .trashinfo alone. It authorizes no
    /// move. Preserve it, and only conclude that the original stayed put
    /// after verifying both locations and the original content.
    pub(super) fn receipt_only(&self, original: &Object, cancel: &Cancellation) -> Result<()> {
        let trash = self.object.at.open()?;
        self.object.at.require_empty(&trash)?;
        let info = self.info.location.open()?;
        self.info
            .check(self.info.location.read(&info)?.ok_or_else(changed)?)?;
        payload::verify(original, false, cancel)?;
        self.object.at.validate_handle(&trash)?;
        self.info.location.validate_handle(&info)?;
        self.info
            .check(self.info.location.read(&info)?.ok_or_else(changed)?)?;
        self.object.at.require_empty(&trash)?;
        cancel.check()
    }

    pub(super) fn info_path(&self) -> &Path {
        &self.info.location.path
    }

    pub fn restore(&self, target: &Location, cancel: &Cancellation) -> Result<()> {
        let source = self.object.at.open()?;
        let info = self.info.location.open()?;
        let directory = target.open()?;
        let mut live = self.object.clone();
        let file = payload::verify(&live, true, cancel)?;
        live.evidence = payload::evidence(file, cancel)?.0;
        let mut guard = super::guard_object(&live, cancel)?;
        target.require_empty(&directory)?;
        relocation::same_mount(&source, &directory)?;
        self.info
            .check(self.info.location.read(&info)?.ok_or_else(changed)?)?;
        super::refresh_guard(&mut guard, &live, cancel)?;
        source.rename_noreplace(self.object.at.leaf()?, &directory, target.leaf()?)?;
        directory.sync()?;
        source.sync()?;
        // The user file was already put back. Unlink only the verified ticket.
        if let Some(metadata) = self.info.location.read(&info)? {
            self.info.check(metadata)?;
            info.unlink(self.info.location.leaf()?, false)?;
            info.sync()?;
        }
        Ok(())
    }

    pub fn restored(&self, target: &Location, cancel: &Cancellation) -> bool {
        let object = Object {
            at: target.clone(),
            evidence: self.object.evidence.clone(),
        };
        let source_missing = self
            .object
            .at
            .open()
            .and_then(|parent| self.object.at.read(&parent))
            .is_ok_and(|source| source.is_none());
        source_missing && payload::verify(&object, true, cancel).is_ok()
    }
}

pub(super) struct Prepared {
    pub record: Ticket,
    info: File,
}

impl Prepared {
    pub(super) fn publish_info(&self) -> Result<()> {
        let at = &self.record.info.location;
        let info = at.open()?;
        at.require_empty(&info)?;
        info.link_unnamed_file(&self.info, at.leaf()?)?;
        info.sync()?;
        self.record.info.check(at.read(&info)?.ok_or_else(changed)?)
    }

    pub fn apply(self, object: &Object, cancel: &Cancellation) -> Result<()> {
        let source = object.at.open()?;
        let trash = self.record.object.at.open()?;
        self.record.object.at.require_empty(&trash)?;
        relocation::same_mount(&source, &trash)?;
        cancel.check()?;
        self.publish_info()?;
        object
            .evidence
            .check(&object.at.read(&source)?.ok_or_else(changed)?, false)?;
        cancel.check()?;
        source.rename_noreplace(object.at.leaf()?, &trash, self.record.object.at.leaf()?)?;
        trash.sync()?;
        source.sync()?;
        Ok(())
    }
}

fn user_directory(root: &Dir, components: &[&str]) -> Result<Dir> {
    let mut dir = root.clone_handle()?;
    for component in components {
        let nested = dir.ensure_child(OsStr::new(component), 0o700)?;
        relocation::owned(&nested.metadata()?)?;
        dir.sync()?;
        dir = nested;
    }
    Ok(dir)
}

pub(super) fn prepare(
    home: &Path,
    source: &Object,
    protected: &[PathBuf],
    cancel: &Cancellation,
) -> Result<Prepared> {
    let parent = source.at.open()?;
    let home_dir = RootIdentity::open_local_dir(home)?;
    let (base, where_at, metadata_path): (PathBuf, Dir, PathBuf) =
        if home_dir.mount_id()? == parent.mount_id()? {
            (
                crate::trash::trash_path(home),
                home_dir,
                source.at.path.clone(),
            )
        } else {
            let point = parent.local_mount_point()?;
            if point == Path::new("/") || !source.at.path.starts_with(&point) {
                return Err(unsafe_path());
            }
            let name = format!(".Trash-{}", unsafe { libc::geteuid() });
            (
                point.join(name),
                RootIdentity::open_local_dir(&point)?,
                source.at.path.strip_prefix(point)?.to_path_buf(),
            )
        };
    crate::check_disjoint(std::slice::from_ref(&base), protected, cancel)?;
    relocation::same_mount(&where_at, &parent)?;
    let local = if base == crate::trash::trash_path(home) {
        user_directory(&where_at, &[".local", "share", "Trash"])?
    } else {
        let name = base
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or_else(changed)?;
        let directory = user_directory(&where_at, &[name])?;
        directory.check_private()?;
        directory
    };
    let files = user_directory(&local, &["files"])?;
    let info = user_directory(&local, &["info"])?;
    let id = Uuid::new_v4();
    let leaf = format!("wDeck-{id}");
    let retired = Location::capture(base.join("files").join(&leaf), &files)?;
    let metadata = Location::capture(base.join("info").join(format!("{leaf}.trashinfo")), &info)?;
    retired.require_empty(&files)?;
    let (proof, file) =
        TrashInfo::prepare(metadata, &info, crate::trash::trash_info(&metadata_path)?).map_err(
            |error| {
                if matches!(crate::issue(&error), Issue::Unsupported) {
                    problem(
                        Issue::Unsupported,
                        "volume does not support verified trash records",
                    )
                } else {
                    error
                }
            },
        )?;
    Ok(Prepared {
        record: Ticket {
            object: Object {
                at: retired,
                evidence: source.evidence.clone(),
            },
            info: proof,
        },
        info: file,
    })
}
