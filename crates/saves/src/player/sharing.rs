//! Local web exchange. Only `Export` chooses destinations. The browser never
//! supplies a save path. The durable receipt belongs to Session, outside the
//! staging tree. Applying it re-exports the complete private baseline.
use super::*;
use crate::{exclusive_lock, snapshot::Content, ExclusiveLock, RootIdentity};
use anyhow::ensure;
use std::{
    collections::BTreeSet,
    fs::File,
    sync::atomic::{AtomicBool, Ordering},
};
use uuid::Uuid;
use wdeck_storage::fs::{remove_child, Stamp};

const AREA: &str = ".web-exchange";
const PROOF: &str = "owner.json";
const PAYLOAD: &str = "payload";
pub const MAX_BYTES: u64 = 512 * 1024 * 1024;
pub const MAX_CHANGES: usize = 64;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct Proof {
    id: Uuid,
    root: RootIdentity,
}

/// A lease prevents orphan collection while a transfer or restore is active.
pub struct Room {
    parent: Dir,
    dir: Dir,
    path: PathBuf,
    proof: Proof,
    _lease: ExclusiveLock,
    keep: AtomicBool,
}

fn area(store: &SaveStore) -> Result<Dir> {
    let root = store.root.ensure_child(AREA.as_ref(), 0o700)?;
    root.check_private()?;
    store.root.sync()?;
    Ok(root)
}

impl Room {
    pub fn new(store: &SaveStore) -> Result<Self> {
        let parent = area(store)?;
        let id = Uuid::new_v4();
        let name = id.to_string();
        let dir = parent.mkdir(name.as_ref(), 0o700)?;
        let lease = exclusive_lock(&dir, "lease".as_ref())?;
        let proof = Proof {
            id,
            root: RootIdentity::from_dir(&dir)?,
        };
        let room = Self {
            parent,
            dir,
            path: store.path.join(AREA).join(name),
            proof,
            _lease: lease,
            keep: AtomicBool::new(false),
        };
        snapshot::write_record(&room.dir, PROOF, &room.proof)?;
        room.parent.sync()?;
        Ok(room)
    }

    fn open(store: &SaveStore, id: Uuid) -> Result<Self> {
        let parent = area(store)?;
        let name = id.to_string();
        let dir = parent.child(name.as_ref())?;
        dir.check_private()?;
        ensure!(dir.has_name(PROOF.as_ref())? && dir.has_name("lease".as_ref())?);
        let lease = exclusive_lock(&dir, "lease".as_ref())?;
        let proof: Proof = snapshot::read_record(&dir, PROOF)?;
        ensure!(proof.id == id && proof.root == RootIdentity::from_dir(&dir)?);
        Ok(Self {
            parent,
            dir,
            path: store.path.join(AREA).join(name),
            proof,
            _lease: lease,
            keep: AtomicBool::new(true),
        })
    }

    fn verify(&self) -> Result<()> {
        ensure!(
            self.proof.root == RootIdentity::from_dir(&self.dir)?
                && self.proof.root == RootIdentity::capture(&self.path)?
        );
        Ok(())
    }

    pub fn directory(&self) -> &Dir {
        &self.dir
    }

    /// Call only once the Session has durably recorded the returned receipt.
    pub fn retain(&self) {
        self.keep.store(true, Ordering::Release)
    }

    fn remove(&self) -> Result<()> {
        self.verify()?;
        let name = self.proof.id.to_string();
        ensure!(self.parent.child(name.as_ref())?.identity()? == self.dir.identity()?);
        remove_child(&self.parent, name.as_ref(), 68)?;
        self.parent.sync()?;
        Ok(())
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        if !self.keep.load(Ordering::Acquire) {
            let _ = self.remove();
        }
    }
}

/// Lock *before* checking the current durable registry. A concurrent transfer
/// may finish between enumerating the directory and acquiring the lease.
pub fn collect(store: &SaveStore, retained: impl Fn(Uuid) -> Result<bool>) -> Result<()> {
    let parent = area(store)?;
    for name in parent.entries(512)? {
        let Some(id) = name.to_str().and_then(|n| Uuid::parse_str(n).ok()) else {
            continue;
        };
        if let Ok(room) = Room::open(store, id) {
            if !retained(id)? {
                room.remove()?;
            }
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct Version {
    install: Uuid,
    binding: Digest32,
    roots: Digest32,
    revision: Digest32,
    tree: Digest32,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Change {
    pub name: String,
    source: String,
    old: Content,
    new: Content,
}

impl Change {
    pub fn before(&self) -> u64 {
        self.old.bytes
    }
    pub fn after(&self) -> u64 {
        self.new.bytes
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Candidate {
    pub id: Uuid,
    pub install: Uuid,
    pub title: String,
    pub request: Uuid,
    pub changes: Vec<Change>,
    room: Proof,
    version: Version,
}

impl Candidate {
    pub fn bytes(&self) -> u64 {
        self.changes.iter().map(Change::after).sum()
    }

    /// Called after deleting the authoritative receipt. Missing content is
    /// already gone. Never delete a different room substituted under this ID.
    pub fn discard(&self, store: &SaveStore) -> Result<()> {
        ensure!(self.id == self.room.id);
        if !area(store)?.has_name(self.id.to_string().as_ref())? {
            return Ok(());
        }
        let room = Room::open(store, self.id)?;
        ensure!(room.proof == self.room);
        room.remove()
    }
}

/// Logical names are available only to the handheld. The adapter creates
/// listener-local opaque handles and anonymous emulator group names.
pub struct Item {
    pub name: String,
    pub bytes: u64,
    pub automatic: bool,
    content: Content,
}

pub struct Export {
    _room: Room,
    directory: Dir,
    version: Version,
    pub items: Vec<Item>,
    pub emulator: bool,
}

impl Export {
    pub fn open(&self, index: usize, cancel: &Cancellation) -> Result<(File, Stamp)> {
        use std::io::Seek;
        let item = self.items.get(index).ok_or_else(changed)?;
        let mut file = self.directory.read_path(Path::new(&item.name))?;
        let stamp = Stamp::of(&file.metadata()?);
        ensure!(snapshot::transfer(file.try_clone()?, None, item.bytes, cancel)? == item.content);
        file.rewind()?;
        Ok((file, stamp))
    }

    pub fn candidate(
        &self,
        room: &Room,
        request: Uuid,
        title: String,
        files: &[(usize, String)],
        cancel: &Cancellation,
    ) -> Result<Candidate> {
        ensure!(!self.emulator && (1..=MAX_CHANGES).contains(&files.len()));
        room.verify()?;
        let payload = room.dir.child(PAYLOAD.as_ref())?;
        ensure!(payload.entries(MAX_CHANGES)?.len() == files.len());
        let mut targets = BTreeSet::new();
        let mut sources = BTreeSet::new();
        let mut changes = Vec::new();
        let mut remaining = MAX_BYTES;
        for (index, source) in files {
            ensure!(
                targets.insert(*index)
                    && sources.insert(source)
                    && Path::new(source).file_name() == Some(OsStr::new(source))
            );
            let item = self.items.get(*index).ok_or_else(changed)?;
            let new = snapshot::transfer(
                payload.read_path(Path::new(source))?,
                None,
                remaining,
                cancel,
            )?;
            ensure!(new.bytes > 0 && new != item.content);
            remaining -= new.bytes;
            changes.push(Change {
                name: item.name.clone(),
                source: source.clone(),
                old: item.content,
                new,
            });
        }
        room.dir.sync()?;
        room.verify()?;
        Ok(Candidate {
            id: room.proof.id,
            install: self.version.install,
            request,
            title,
            changes,
            room: room.proof.clone(),
            version: self.version.clone(),
        })
    }
}

impl Player<'_> {
    pub fn web_validate(
        &self,
        binding: Digest32,
        export: &Export,
        cancel: &Cancellation,
    ) -> Result<()> {
        ensure!(
            self.lock.install == export.version.install
                && binding == export.version.binding
                && self.web_roots()? == export.version.roots
        );
        self.verify_revision(export.version.revision, cancel)
    }

    fn web_roots(&self) -> Result<Digest32> {
        let capture = |p: &Path| -> Result<Option<RootIdentity>> {
            Ok(optional(Dir::open(p))?
                .as_ref()
                .map(RootIdentity::from_dir)
                .transpose()?)
        };
        let roots = [&self.roots.game, &self.store.path, &self.root()].map(|p| capture(p));
        let roots = roots.into_iter().collect::<Result<Vec<_>>>()?;
        let prefix = self.roots.prefix.as_deref().map(capture).transpose()?;
        let emulator = self.roots.emulator.as_deref().map(capture).transpose()?;
        Ok(Sha256::digest(serde_json::to_vec(&(roots, prefix, emulator))?).into())
    }

    fn web_copy(
        &self,
        binding: Digest32,
        cancel: &Cancellation,
    ) -> Result<(Room, Dir, Version, Tree)> {
        let room = Room::new(self.store)?;
        let directory = room.dir.mkdir(PAYLOAD.as_ref(), 0o700)?;
        let path = room.path.join(PAYLOAD);
        let roots = self.web_roots()?;
        let revision = self.export(&path, cancel)?;
        ensure!(
            roots == self.web_roots()? && directory.identity()? == Dir::open(&path)?.identity()?
        );
        let tree = Tree::scan_incoming(&directory, self.store.limits, cancel)?;
        let version = Version {
            install: self.lock.install,
            binding,
            roots,
            revision,
            tree: tree.digest()?,
        };
        Ok((room, directory, version, tree))
    }

    pub fn web_export(&self, binding: Digest32, cancel: &Cancellation) -> Result<Export> {
        let report = self.prepare(cancel)?;
        ensure!(report.conflicts.is_empty() && report.bytes <= MAX_BYTES);
        let (room, directory, version, tree) = self.web_copy(binding, cancel)?;
        ensure!(version.revision == report.revision && tree.bytes <= MAX_BYTES);
        let emulator = self.roots.emulator.is_some();
        let automatic = report
            .locations
            .iter()
            .filter(|l| {
                l.source == Source::Automatic && rules::can_receive(&l.selection, l.directory)
            })
            .map(|l| wire(&l.selection))
            .collect::<BTreeSet<_>>();
        let mut items = Vec::new();
        for (path, content) in tree.entries {
            let Some(content) = content else { continue };
            let known = (automatic.contains(&path)
                || path.parent().is_some_and(|p| automatic.contains(p)))
                && path
                    .file_name()
                    .and_then(OsStr::to_str)
                    .is_some_and(rules::web_progress);
            items.push(Item {
                name: path.to_str().ok_or_else(unsafe_path)?.into(),
                bytes: content.bytes,
                automatic: known,
                content,
            });
        }
        Ok(Export {
            _room: room,
            directory,
            version,
            items,
            emulator,
        })
    }

    /// Use the exact same verified whole-tree transaction as cloud restore,
    /// passing its already checked inventory rather than trusting a later scan.
    pub fn web_restore(
        &self,
        binding: Digest32,
        receipt: &Candidate,
        cancel: &Cancellation,
        authorize: impl FnOnce() -> Result<()>,
    ) -> Result<Report> {
        self.restore_receipt(binding, receipt, cancel, authorize, false)
    }

    /// The session may retry a retained receipt after losing its final
    /// acknowledgement. Verify the whole post-image before settling it.
    pub fn web_restore_or_confirm(
        &self,
        binding: Digest32,
        receipt: &Candidate,
        cancel: &Cancellation,
        authorize: impl FnOnce() -> Result<()>,
    ) -> Result<Report> {
        self.restore_receipt(binding, receipt, cancel, authorize, true)
    }

    fn restore_receipt(
        &self,
        binding: Digest32,
        receipt: &Candidate,
        cancel: &Cancellation,
        authorize: impl FnOnce() -> Result<()>,
        confirm_applied: bool,
    ) -> Result<Report> {
        ensure!(
            self.roots.emulator.is_none()
                && self.lock.install == receipt.install
                && receipt.version.install == receipt.install
                && binding == receipt.version.binding
                && receipt.id == receipt.room.id
                && (1..=MAX_CHANGES).contains(&receipt.changes.len())
        );
        let source = Room::open(self.store, receipt.id)?;
        ensure!(source.proof == receipt.room);
        let payload = source.dir.child(PAYLOAD.as_ref())?;
        ensure!(payload.entries(MAX_CHANGES)?.len() == receipt.changes.len());
        let mut state = self.read(cancel)?;
        ensure!(!state.dirty && !state.slots.iter().any(|s| !s.row.disabled && s.conflict));
        let (_room, directory, version, mut tree) = self.web_copy(binding, cancel)?;
        if version != receipt.version {
            ensure!(confirm_applied && state.revision()? == version.revision);
            let report = self.report(&state)?;
            // The player transaction may have committed before Session saved
            // its acknowledgement. Prove the entire post-image by substituting
            // the old entries in memory. Never replay a replacement on retry.
            let mut seen = BTreeSet::new();
            for change in &receipt.changes {
                let target = Path::new(&change.name);
                let current = tree.entries.get_mut(target).ok_or_else(changed)?;
                ensure!(
                    seen.insert(target) && *current == Some(change.new) && change.old != change.new
                );
                let stored = state
                    .slots
                    .iter_mut()
                    .find_map(|slot| slot.live.entries.get_mut(target))
                    .ok_or_else(changed)?;
                ensure!(*stored == Some(change.new));
                *stored = Some(change.old);
                *current = Some(change.old);
            }
            // Exchanging the player directory changes its root identity.
            // The binding, room and full original revision still have to match.
            ensure!(
                tree.digest()? == receipt.version.tree
                    && state.revision()? == receipt.version.revision
            );
            source.verify()?;
            ensure!(self.web_roots()? == version.roots);
            self.verify_revision(version.revision, cancel)?;
            authorize()?;
            return Ok(report);
        }
        let mut seen = BTreeSet::new();
        for change in &receipt.changes {
            let target = Path::new(&change.name);
            ensure!(seen.insert(target) && change.old != change.new && change.new.bytes > 0);
            let entry = tree.entries.get_mut(target).ok_or_else(changed)?;
            ensure!(*entry == Some(change.old));
            tree.bytes = (tree.bytes - change.old.bytes)
                .checked_add(change.new.bytes)
                .ok_or_else(changed)?;
            ensure!(tree.bytes <= self.store.limits.max_bytes);
            let (parent, name) = directory.path_parent(target, false)?;
            parent.unlink(&name, false)?;
            tree::copy(
                &payload,
                Path::new(&change.source),
                &directory,
                target,
                Some(change.new),
                cancel,
            )?;
            *entry = Some(change.new);
        }
        ensure!(Tree::scan_incoming(&directory, self.store.limits, cancel)? == tree);
        self.replace(
            state,
            Some(sync::Incoming {
                directory,
                tree,
                owned_game: false,
            }),
            version.revision,
            cancel,
            || {
                source.verify()?;
                ensure!(
                    payload.entries(MAX_CHANGES)?.len() == receipt.changes.len()
                        && source.dir.child(PAYLOAD.as_ref())?.identity()? == payload.identity()?
                );
                ensure!(self.web_roots()? == version.roots);
                authorize()
            },
        )
    }
}
