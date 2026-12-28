use super::*;
use crate::{relocation::owned, tree::check_space, WorkOptions, WorkPhase};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsStr,
    fs::{File, Metadata, Permissions},
    io::{Read, Write},
    os::unix::fs::PermissionsExt,
};

/// Recovery evidence only. A stored path never grants cleanup permission.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StageIdentity {
    pub path: PathBuf,
    pub origin: RootIdentity,
}

#[derive(Clone, Copy)]
pub(super) struct Item {
    pub stamp: Stamp,
    pub digest: Option<[u8; 32]>,
    pub original: Option<[u8; 32]>,
}

pub(super) struct Stage {
    pub identity: StageIdentity,
    pub dir: Dir,
    parent: Dir,
    // Flat names are derived solely from local member slots. Never recursively
    // remove this directory, even when preparation was interrupted.
    pub items: HashMap<MemberId, Item>,
    pub review: bool,
    pub buffer: Vec<u8>,
}

pub(super) fn name(id: MemberId) -> OsString {
    id.slot.to_string().into()
}

pub(super) fn regular(info: &Metadata) -> Result<Stamp> {
    if !info.is_file() || info.nlink() != 1 {
        return Err(changed());
    }
    Ok(Stamp::of(info))
}

// Stream exactly the recorded length, including when a writer appends forever.
// The same loop verifies a copy and fingerprints an existing replacement.
fn stream(
    mut file: File,
    stamp: Stamp,
    buffer: &mut [u8],
    cancel: &Cancellation,
    mut consume: impl FnMut(&[u8]) -> Result<()>,
) -> Result<[u8; 32]> {
    let info = file.metadata()?;
    if regular(&info)? != stamp {
        return Err(changed());
    }
    let mut left = info.len();
    let mut hash = Sha256::new();
    while left > 0 {
        cancel.check()?;
        let n = left.min(buffer.len() as u64) as usize;
        file.read_exact(&mut buffer[..n])?;
        consume(&buffer[..n])?;
        hash.update(&buffer[..n]);
        left -= n as u64;
    }
    cancel.check()?;
    if regular(&file.metadata()?)? != stamp {
        return Err(changed());
    }
    Ok(hash.finalize().into())
}

// A same-size rewrite can preserve coarse timestamps. Plan equality binds
// ordered member identities, paths and lengths. Fold a fixed-width hash per
// file in that order, without retaining one digest per index entry.
pub(super) fn selected_digest(
    folder: &Folder,
    plan: &Preview,
    cancel: &Cancellation,
) -> Result<[u8; 32]> {
    let source = folder.open_current()?;
    let options = WorkOptions {
        progress: cancel.progress.clone(),
        ..Default::default()
    };
    let mut buffer = vec![0; 256 * 1024];
    let mut hash = Sha256::new();
    let mut bytes = 0;
    for (i, change) in plan.changes.iter().enumerate() {
        cancel.check()?;
        let member = folder.index.member(change.member)?;
        if member.bytes.is_none() {
            continue;
        }
        hash.update(stream(
            source.read_path(&member.path)?,
            member.stamp.ok_or_else(changed)?,
            &mut buffer,
            cancel,
            |chunk| {
                bytes += chunk.len() as u64;
                options.progress_with_total(WorkPhase::VerifySource, bytes, i, Some(plan.bytes));
                Ok(())
            },
        )?);
    }
    Ok(hash.finalize().into())
}

// Never interrupt verification between an atomic exchange and its outcome.
// Rename changes ctime, so the remaining stamp alone cannot prove content.
pub(super) fn matches_renamed(
    dir: &Dir,
    leaf: &OsStr,
    observed: Stamp,
    expected: Stamp,
    digest: Option<[u8; 32]>,
    buffer: &mut [u8],
) -> Result<bool> {
    if !observed.same_after_rename(expected) {
        return Ok(false);
    }
    let file = dir.read(leaf)?;
    owned(&file.metadata()?)?;
    if let Some(expected) = digest {
        return Ok(
            stream(file, observed, buffer, &Cancellation::default(), |_| Ok(()))? == expected,
        );
    }
    let child = Dir::from_file(file)?;
    Ok(Stamp::of(&child.metadata()?) == observed && child.read_dir()?.next().is_none())
}

// Preview and publication use the same owner and mode policy. Traversing
// an existing directory does not require modifying its direct children.
pub(super) fn directory_mode(info: &Metadata, write: bool) -> Result<()> {
    owned(info)?;
    let required = if write { 0o700 } else { 0o500 };
    if info.mode() & required != required {
        return Err(problem(
            Issue::UnsafePath,
            "insufficient patch directory permissions",
        ));
    }
    Ok(())
}

pub(super) fn replacement_mode(info: &Metadata) -> Result<u32> {
    owned(info)?;
    if info.mode() & 0o7000 != 0 || info.mode() & 0o400 == 0 {
        return Err(problem(
            Issue::UnsafePath,
            "unsafe patch target permissions",
        ));
    }
    Ok(info.mode() & 0o777)
}

pub(super) fn staging_parent(plan: &Preview) -> Result<Dir> {
    let parent = RootIdentity::open_local_dir(plan.game.parent().ok_or_else(changed)?)?;
    directory_mode(&parent.metadata()?, true)?;
    if parent.mount_id()? != plan.mount || !parent.supports_live_stamps() {
        return Err(problem(
            Issue::Unsupported,
            "patch requires a local writable sibling",
        ));
    }
    let game = parent.child(plan.game.file_name().ok_or_else(changed)?)?;
    let info = game.metadata()?;
    directory_mode(&info, false)?;
    if Stamp::of(&info) != plan.game_stamp {
        return Err(changed());
    }
    Ok(parent)
}

impl Stage {
    pub fn new(plan: &Preview) -> Result<Self> {
        let parent = staging_parent(plan)?;
        check_space(&parent, plan.peak_bytes, 0)?;
        let path = plan
            .game
            .with_file_name(format!(".wdeck-patch-{}", Uuid::new_v4()));
        absolute_path(&path)?;
        let dir = parent.mkdir(path.file_name().ok_or_else(changed)?, 0o700)?;
        dir.check_private()?;
        let origin = RootIdentity::from_dir(&dir)?;
        Ok(Self {
            identity: StageIdentity { path, origin },
            dir,
            parent,
            items: HashMap::new(),
            review: false,
            buffer: vec![0; 256 * 1024],
        })
    }

    fn leaf(&self) -> &OsStr {
        self.identity
            .path
            .file_name()
            .expect("generated stage name")
    }

    pub fn current_parent(&self) -> Result<&Dir> {
        let parent =
            RootIdentity::open_local_dir(self.identity.path.parent().ok_or_else(changed)?)?;
        let current = parent.child(self.leaf())?;
        if parent.mount_id()? != self.parent.mount_id()?
            || parent.identity()? != self.parent.identity()?
            || current.identity()? != self.dir.identity()?
        {
            return Err(changed());
        }
        directory_mode(&parent.metadata()?, true)?;
        current.check_private()?;
        Ok(&self.parent)
    }

    pub fn fill(&mut self, folder: &Folder, plan: &Preview, cancel: &Cancellation) -> Result<()> {
        let source = folder.open_current()?;
        let game = self
            .current_parent()?
            .child(plan.game.file_name().ok_or_else(changed)?)?;
        if Stamp::of(&game.metadata()?) != plan.game_stamp {
            return Err(changed());
        }
        let options = WorkOptions {
            progress: cancel.progress.clone(),
            ..Default::default()
        };
        let mut copied = 0;
        let mut selected = plan.selected_digest.map(|_| Sha256::new());
        let mut remaining = folder.index.limits.bytes;
        for (i, change) in plan.changes.iter().enumerate() {
            cancel.check()?;
            let id = change.member;
            let leaf = name(id);
            let member = folder.index.member(id)?;
            let item = match change.action {
                Action::MergeDirectory => continue,
                Action::CreateDirectory => {
                    let child = self.dir.mkdir(&leaf, 0o700)?;
                    child
                        .duplicate_file()?
                        .set_permissions(Permissions::from_mode(0o755))?;
                    child.sync()?;
                    Item {
                        stamp: Stamp::of(&child.metadata()?),
                        digest: None,
                        original: None,
                    }
                }
                Action::Add | Action::Replace => {
                    let (mode, original) = if let Some(expected) = change.previous {
                        let file = game.read_path(&change.destination)?;
                        let info = file.metadata()?;
                        let mode = replacement_mode(&info)?;
                        remaining = remaining.checked_sub(info.len()).ok_or_else(limit)?;
                        let original =
                            stream(file, expected, &mut self.buffer, cancel, |_| Ok(()))?;
                        (mode, Some(original))
                    } else {
                        (0o644, None)
                    };
                    // A cancelled partial file has no directory entry.
                    let mut output = self.dir.create_unnamed_file(0o600)?;
                    let digest = stream(
                        source.read_path(&member.path)?,
                        member.stamp.ok_or_else(changed)?,
                        &mut self.buffer,
                        cancel,
                        |chunk| {
                            output.write_all(chunk)?;
                            copied += chunk.len() as u64;
                            options.progress_with_total(
                                WorkPhase::Copy,
                                copied,
                                i,
                                Some(plan.bytes),
                            );
                            Ok(())
                        },
                    )?;
                    if let Some(hash) = &mut selected {
                        hash.update(digest);
                    }
                    output.set_permissions(Permissions::from_mode(mode))?;
                    output.sync_all()?;
                    self.dir.link_unnamed_file(&output, &leaf)?;
                    let stamp = regular(&output.metadata()?)?;
                    Item {
                        stamp,
                        digest: Some(digest),
                        original,
                    }
                }
            };
            self.items.insert(id, item);
            if let Some(expected) = item.digest {
                if stream(
                    self.dir.read(&leaf)?,
                    item.stamp,
                    &mut self.buffer,
                    cancel,
                    |_| Ok(()),
                )? != expected
                {
                    return Err(changed());
                }
            }
        }
        cancel.check()?;
        if selected.map(|hash| hash.finalize().into()) != plan.selected_digest {
            return Err(changed());
        }
        options.progress_with_total(
            WorkPhase::Copy,
            copied,
            plan.changes.len(),
            Some(plan.bytes),
        );
        cancel.check()?;
        check_space(&self.dir, 0, folder.index.limits.keep_free_bytes)?;
        self.dir.sync()?;
        self.current_parent()?.sync()?;
        Ok(())
    }

    pub fn clean(&mut self) -> Result<()> {
        // An interrupted exchange, failed sync or failed cleanup must leave
        // the evidence intact. Drop must never retry an ambiguous operation.
        if self.review {
            return Err(problem(Issue::Review, "patch stage requires review"));
        }
        self.review = true;
        self.current_parent()?;
        for (&id, item) in &self.items {
            let leaf = name(id);
            let info = self.dir.probe_child(&leaf)?.metadata()?;
            if Stamp::of(&info) != item.stamp || (info.is_file() && info.nlink() != 1) {
                return Err(changed());
            }
            self.dir.unlink(&leaf, info.is_dir())?;
        }
        self.dir.sync()?;
        self.current_parent()?.unlink(self.leaf(), true)?;
        self.parent.sync()?;
        Ok(())
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        if !self.review {
            let _ = self.clean();
        }
    }
}
