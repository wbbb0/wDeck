use super::path::{changed, verify_tree_name, STAGING};
use super::{Execution, Intent, Kind, Object, PreservedPath};
use crate::fs::{Dir, RootIdentity, Stamp};
use crate::operations::evidence::{Evidence, Location};
use crate::tree::{Tree, TreeWalk};
use crate::{Cancellation, Result, WorkOptions, WorkPhase};
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub(super) fn scan_directory(dir: &Dir, cancel: &Cancellation) -> Result<Tree> {
    let options = WorkOptions::default();
    let mut walk = TreeWalk::for_user_files(&options, cancel, WorkPhase::Verify);
    walk.visit_dir(dir, Path::new(""), None)?;
    walk.finish()
}

pub(super) fn evidence(file: File, cancel: &Cancellation) -> Result<(Evidence, Tree)> {
    let options = WorkOptions::default();
    let tree = if file.metadata()?.is_dir() {
        scan_directory(&Dir::from_file(file.try_clone()?)?, cancel)?
    } else {
        let mut walk = TreeWalk::for_user_files(&options, cancel, WorkPhase::Verify);
        walk.visit_file(file.try_clone()?, Path::new("content"), None)?;
        walk.finish()?
    };
    let digest = if file.metadata()?.is_dir() {
        tree.user_content_digest()
    } else {
        tree.items
            .first()
            .and_then(|item| item.digest)
            .ok_or_else(changed)?
    };
    Ok((Evidence::capture(&file, Some(digest))?, tree))
}

pub(super) fn verify(object: &Object, renamed: bool, cancel: &Cancellation) -> Result<File> {
    let parent = object.at.open()?;
    let file = object.at.read(&parent)?.ok_or_else(changed)?;
    object.evidence.check(&file, renamed)?;
    if file.metadata()?.is_dir() {
        let opened = Dir::from_file(file.try_clone()?)?;
        let computed = scan_directory(&opened, cancel)?.user_content_digest();
        object.evidence.check_digest(computed)?;
    } else {
        object
            .evidence
            .check_file_digest(file.try_clone()?, Default::default(), cancel)?;
    }
    object.evidence.check(&file, renamed)?;
    object.at.validate_handle(&parent)?;
    let current = object.at.read(&parent)?.ok_or_else(changed)?;
    object.evidence.check(&current, renamed)?;
    Ok(current)
}

pub(super) fn published(object: &Object, renamed: bool, cancel: &Cancellation) -> Result<Object> {
    let found = verify(object, renamed, cancel)?;
    bind_after_verify(object, &found, renamed)
}

pub(super) fn bind_after_verify(object: &Object, found: &File, renamed: bool) -> Result<Object> {
    object.evidence.check(found, renamed)?;
    let evidence = Evidence::capture(found, object.evidence.digest())?;
    object.evidence.check(found, renamed)?;
    let parent = object.at.open()?;
    let current = object.at.read(&parent)?.ok_or_else(changed)?;
    evidence.check(&current, false)?;
    Ok(Object {
        at: object.at.clone(),
        evidence,
    })
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct StageRoom {
    folder: PathBuf,
    owner: Uuid,
    identity: RootIdentity,
    root: RootIdentity,
    created_root: bool,
}

impl StageRoom {
    pub fn allocate(intent: &Intent, parent: &Dir) -> Result<Self> {
        let path = intent
            .destination
            .as_ref()
            .ok_or_else(changed)?
            .path
            .parent()
            .ok_or_else(changed)?;
        let (stage_root, created_root) = match parent.mkdir(OsStr::new(STAGING), 0o700) {
            Ok(root) => (root, true),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                (parent.child(OsStr::new(STAGING))?, false)
            }
            Err(error) => return Err(error.into()),
        };
        stage_root.check_private()?;
        let name = intent.id.to_string();
        let room = stage_root.mkdir(OsStr::new(&name), 0o700)?;
        room.check_private()?;
        write_owner(&room, intent.id)?;
        room.sync()?;
        stage_root.sync()?;
        parent.sync()?;
        Ok(Self {
            folder: path.join(STAGING).join(&name),
            owner: intent.id,
            identity: RootIdentity::from_dir(&room)?,
            root: RootIdentity::from_dir(&stage_root)?,
            created_root,
        })
    }

    pub fn path(&self) -> &Path {
        &self.folder
    }

    fn root_path(&self) -> Result<&Path> {
        self.folder.parent().ok_or_else(changed)
    }

    fn open(&self) -> Result<(Dir, Dir, Stamp)> {
        let root = self.root.open_verified(self.root_path()?)?;
        root.check_private()?;
        let room = self.identity.open_verified(&self.folder)?;
        room.check_private()?;
        let name = self.folder.file_name().ok_or_else(changed)?;
        if root.child(name)?.identity()? != room.identity()? {
            return Err(changed());
        }
        let file = room.read(OsStr::new("owner"))?;
        let meta = file.metadata()?;
        let mut proof = String::new();
        (&file).take(37).read_to_string(&mut proof)?;
        if !meta.is_file()
            || meta.nlink() != 1
            || meta.len() != 36
            || proof != self.owner.to_string()
            || Stamp::of(&file.metadata()?) != Stamp::of(&meta)
        {
            return Err(changed());
        }
        Ok((root, room, Stamp::of(&meta)))
    }

    fn same_room(&self, root: &Dir, room: &Dir) -> Result<()> {
        if self.root.open_verified(self.root_path()?)?.identity()? != root.identity()?
            || root
                .child(self.folder.file_name().ok_or_else(changed)?)?
                .identity()?
                != room.identity()?
        {
            return Err(changed());
        }
        Ok(())
    }

    pub fn discard_empty(&self, cancel: &Cancellation) -> Result<()> {
        cancel.check()?;
        let (root, room, owner) = self.open()?;
        if room.entries(2)? != [OsStr::new("owner")] {
            return Err(crate::problem(
                crate::Issue::Review,
                "an interrupted staged copy needs manual review",
            ));
        }
        self.remove_owner_and_room(&root, &room, owner)
    }

    fn remove_owner_and_room(&self, root: &Dir, room: &Dir, owner: Stamp) -> Result<()> {
        self.same_room(root, room)?;
        if Stamp::of(&room.read(OsStr::new("owner"))?.metadata()?) != owner
            || room.entries(2)? != [OsStr::new("owner")]
        {
            return Err(changed());
        }
        room.unlink(OsStr::new("owner"), false)?;
        let name = self.folder.file_name().ok_or_else(changed)?;
        if let Err(error) = root.unlink(name, true) {
            if self.same_room(root, room).is_ok() {
                let _ = write_owner(room, self.owner).and_then(|()| Ok(room.sync()?));
            }
            return Err(error.into());
        }
        root.sync()?;
        self.remove_empty_root(root)
    }

    fn remove_empty_root(&self, root: &Dir) -> Result<()> {
        if !self.created_root || root.read_dir()?.next().is_some() {
            return Ok(());
        }
        let parent = RootIdentity::open_local_dir(self.root_path()?.parent().ok_or_else(changed)?)?;
        if parent.child(OsStr::new(STAGING))?.identity()? != root.identity()? {
            return Err(changed());
        }
        match parent.unlink(OsStr::new(STAGING), true) {
            Ok(()) => parent.sync()?,
            Err(error) if error.raw_os_error() == Some(libc::ENOTEMPTY) => {}
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    pub fn cleanup_after_publish(&self, cancel: &Cancellation) -> Result<()> {
        cancel.check()?;
        let parent = RootIdentity::open_local_dir(self.root_path()?.parent().ok_or_else(changed)?)?;
        let root = match parent.child(OsStr::new(STAGING)) {
            Ok(root) => root,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        if RootIdentity::from_dir(&root)? != self.root {
            return Err(changed());
        }
        root.check_private()?;
        let name = self.folder.file_name().ok_or_else(changed)?;
        match root.child(name) {
            Ok(_) => self.discard_empty(cancel),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                root.sync()?;
                self.remove_empty_root(&root)
            }
            Err(error) => Err(error.into()),
        }
    }
}

pub(super) fn observe_stage(
    saved: Option<&StageRoom>,
    target: &Location,
    id: Uuid,
    previous_root: Option<&RootIdentity>,
) -> Result<(PreservedPath, Option<RootIdentity>)> {
    let parent = target.open()?;
    let root = match parent.child(OsStr::new(STAGING)) {
        Ok(root) => root,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            target.validate_handle(&parent)?;
            return Ok((PreservedPath::Missing, None));
        }
        Err(error) => return Err(error.into()),
    };
    root.check_private()?;
    let root_identity = RootIdentity::from_dir(&root)?;
    if previous_root.is_some_and(|previous| previous != &root_identity) {
        return Err(changed());
    }
    if let Some(saved) = saved {
        if saved.root_path()?.parent() != target.path.parent()
            || saved.owner != id
            || saved.folder.file_name() != Some(OsStr::new(&id.to_string()))
            || root_identity != saved.root
        {
            return Err(changed());
        }
    }
    let name = id.to_string();
    let located = root.has_name(OsStr::new(&name))?;
    target.validate_handle(&parent)?;
    if parent.child(OsStr::new(STAGING))?.identity()? != root.identity()? {
        return Err(changed());
    }
    let state = if !located {
        PreservedPath::Missing
    } else if saved.is_some_and(|saved| saved.open().is_ok()) {
        PreservedPath::Verified
    } else {
        PreservedPath::Present
    };
    Ok((state, Some(root_identity)))
}

fn write_owner(room: &Dir, id: Uuid) -> Result<()> {
    let owner = room.create_file(OsStr::new("owner"), 0o600)?;
    (&owner).write_all(id.to_string().as_bytes())?;
    owner.sync_all()?;
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct Prepared {
    pub object: Object,
    room: StageRoom,
}

fn require_payload_room(room: &Dir, payload: &OsStr) -> Result<()> {
    let names = room.entries(3)?;
    if payload == "owner"
        || names.len() != 2
        || !names.iter().any(|name| name == "owner")
        || !names.iter().any(|name| name == payload)
    {
        return Err(changed());
    }
    Ok(())
}

impl Prepared {
    pub fn publish(&self, target: &Location, cancel: &Cancellation) -> Result<Object> {
        cancel.check()?;
        let (root, staged, owner) = self.room.open()?;
        let payload = self.object.at.leaf()?;
        require_payload_room(&staged, payload)?;
        verify(&self.object, false, cancel)?;
        let destination = target.open()?;
        target.require_empty(&destination)?;
        crate::relocation::same_mount(&staged, &destination)?;
        self.room.same_room(&root, &staged)?;
        require_payload_room(&staged, payload)?;
        if Stamp::of(&staged.read(OsStr::new("owner"))?.metadata()?) != owner {
            return Err(changed());
        }
        self.object.evidence.check(&staged.read(payload)?, false)?;
        cancel.check()?;
        staged.rename_noreplace(payload, &destination, target.leaf()?)?;
        staged.sync()?;
        destination.sync()?;
        let output = Object {
            at: target.clone(),
            evidence: self.object.evidence.clone(),
        };
        published(&output, true, cancel)
    }

    pub fn discard(
        &self,
        cancel: &Cancellation,
        before_delete: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        cancel.check()?;
        let (root, room, owner) = self.room.open()?;
        let payload = self.object.at.leaf()?;
        require_payload_room(&room, payload)?;
        let file = verify(&self.object, false, cancel)?;
        let metadata = file.metadata()?;
        let stamp = Stamp::of(&metadata);
        let recheck = || -> Result<()> {
            self.room.same_room(&root, &room)?;
            require_payload_room(&room, payload)?;
            if Stamp::of(&room.read(OsStr::new("owner"))?.metadata()?) != owner
                || Stamp::of(&room.read(payload)?.metadata()?) != stamp
            {
                return Err(changed());
            }
            cancel.check()
        };
        if metadata.is_dir() {
            let dir = Dir::from_file(file)?;
            let tree = scan_directory(&dir, cancel)?;
            self.object
                .evidence
                .check_digest(tree.user_content_digest())?;
            before_delete()?;
            recheck()?;
            for item in tree.items.iter().rev() {
                cancel.check()?;
                let (parent, leaf) = dir.path_parent(&item.path, false)?;
                let expected = item.stamp.ok_or_else(changed)?;
                let actual = Stamp::of(&parent.read(&leaf)?.metadata()?);
                if (item.is_file() && actual != expected)
                    || (!item.is_file() && actual.object() != expected.object())
                {
                    return Err(changed());
                }
                parent.unlink(&leaf, !item.is_file())?;
            }
            if room.child(payload)?.identity()? != dir.identity()? {
                return Err(changed());
            }
            room.unlink(payload, true)?;
        } else {
            before_delete()?;
            recheck()?;
            room.unlink(payload, false)?;
        }
        self.room.remove_owner_and_room(&root, &room, owner)
    }
}

pub(super) fn stage(intent: &Intent, owned: &StageRoom, run: &Execution<'_>) -> Result<Prepared> {
    let (_, room, _) = owned.open()?;
    if room.entries(2)? != [OsStr::new("owner")] {
        return Err(changed());
    }
    let leaf = OsStr::new("payload");
    let copied = if let Some(source) = &intent.source {
        let file = verify(source, false, run.cancel)?;
        let metadata = file.metadata()?;
        let mut walk = TreeWalk::for_user_files(run.options, run.cancel, WorkPhase::Copy);
        if metadata.is_dir() {
            let output = room.mkdir(leaf, 0o700)?;
            walk.visit_dir(&Dir::from_file(file)?, Path::new(""), Some(&output))?;
        } else {
            walk.visit_file(file, Path::new("content"), Some((&room, leaf)))?;
        }
        let written = walk.finish()?;
        let digest = if metadata.is_dir() {
            written.user_content_digest()
        } else {
            written
                .items
                .first()
                .and_then(|item| item.digest)
                .ok_or_else(changed)?
        };
        source.evidence.check_digest(digest)?;
        verify(source, false, run.cancel)?;
        Some((metadata.is_dir(), digest))
    } else if intent.kind == Kind::NewFolder {
        room.mkdir(leaf, 0o755)?.sync()?;
        None
    } else {
        room.create_file(leaf, 0o644)?.sync_all()?;
        None
    };
    room.sync()?;
    let at = Location::capture(owned.folder.join(leaf), &room)?;
    let file = room.read(leaf)?;
    let expected = if intent.kind == Kind::Copy {
        let (directory, digest) = copied.ok_or_else(changed)?;
        require_payload_room(&room, leaf)?;
        let metadata = file.metadata()?;
        if metadata.is_dir() != directory
            || (!directory
                && (!metadata.is_file() || metadata.nlink() != 1 || metadata.len() != intent.bytes))
        {
            return Err(changed());
        }
        // The journal records the approved contents. Publication still reads
        // and checks the synced payload before making its name visible.
        Evidence::capture(&file, Some(digest))?
    } else {
        let (verified, _) = evidence(file, run.cancel)?;
        if copied.is_some_and(|(_, digest)| verified.digest() != Some(digest)) {
            return Err(changed());
        }
        verified
    };
    run.cancel.check()?;
    Ok(Prepared {
        object: Object {
            at,
            evidence: expected,
        },
        room: owned.clone(),
    })
}

pub(crate) fn verify_name(path: &Path) -> Result<()> {
    verify_tree_name(path)
}
