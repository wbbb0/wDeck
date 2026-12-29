//! Until a submission is durable, files live only under a fresh private
//! directory. The normal digest cache never participates in rollback.
use super::*;
use std::sync::{mpsc, OnceLock};
use wdeck_storage::fs::{Identity, Stamp};

const BASE: &str = ".import-staging";
const RECEIPT: &str = ".selected";
const PENDING: &str = ".creating";
const THUMB: &str = "thumb-v1-384.png";

#[derive(Serialize, Deserialize)]
struct Receipt<T> {
    id: Uuid,
    dir: Identity,
    files: Vec<(String, T, [u8; 32])>,
}

pub(crate) fn stage_id(root: &Path, path: &Path) -> Option<Uuid> {
    let folder = path.parent()?;
    if folder.parent()? != root.join(BASE) {
        return None;
    }
    let name = folder.file_name()?.to_str()?;
    Uuid::parse_str(name).ok().filter(|u| u.to_string() == name)
}

fn open_base(root: &Path) -> Result<Dir> {
    let target = Dir::open(root)?;
    target.check_private()?;
    let base = target.ensure_child(OsStr::new(BASE), 0o700)?;
    base.check_private()?;
    target.sync()?;
    Ok(base)
}

// Anonymous files are linked only after the write-ahead receipt is
// durable. On filesystems without O_TMPFILE, reserve empty, exclusive
// names instead. No image data is written ahead of the ownership record.
struct Reserved<'a> {
    dir: &'a Dir,
    name: &'a OsStr,
    file: File,
    exposed: bool,
}

impl<'a> Reserved<'a> {
    fn new(dir: &'a Dir, name: &'a OsStr) -> Result<Self> {
        let file = match dir.create_unnamed_file(0o600) {
            Ok(file) => file,
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(libc::EOPNOTSUPP | libc::EISDIR | libc::EINVAL)
                ) =>
            {
                dir.create_file(name, 0o600)?
            }
            Err(e) => return Err(e.into()),
        };
        Ok(Self {
            dir,
            name,
            file,
            exposed: false,
        })
    }

    fn expose(mut self) -> Result<Stamp> {
        if self.file.metadata()?.nlink() == 0 {
            self.dir.link_unnamed_file(&self.file, self.name)?;
        }
        let meta = self.file.metadata()?;
        ensure!(
            meta.nlink() == 1
                && Identity::of(&self.file)? == Identity::of(&self.dir.read(self.name)?)?,
            "artwork replaced"
        );
        self.exposed = true;
        Ok(Stamp::of(&meta))
    }
}

impl Drop for Reserved<'_> {
    fn drop(&mut self) {
        // A named fallback may be empty or partially written on failure.
        // Its pinned descriptor still proves ownership during normal unwind.
        if !self.exposed {
            retract(self.dir, self.name, &self.file);
        }
    }
}

impl<T: Serialize> Receipt<T> {
    fn save(&self, dir: &Dir, marker: &str) -> Result<Stamp> {
        let name = OsStr::new(marker);
        let mut output = Reserved::new(dir, name)?;
        serde_json::to_writer(&mut output.file, self)?;
        output.file.sync_all()?;
        let stamp = output.expose()?;
        dir.sync()?;
        Ok(stamp)
    }
}

pub(super) fn write_batch<'a>(
    dir: &Dir,
    id: Uuid,
    source: &Dir,
    assets: impl Iterator<Item = &'a Asset>,
) -> Result<()> {
    dir.check_private()?;
    let mut pending = Receipt {
        id,
        dir: dir.identity()?,
        files: Vec::new(),
    };
    let mut outputs = Vec::new();
    for asset in assets {
        ensure!(outputs.len() < 8, "too many images");
        let name = asset
            .name
            .to_str()
            .ok_or_else(|| anyhow!("invalid image name"))?;
        let output = Reserved::new(dir, &asset.name)?;
        pending
            .files
            .push((name.to_owned(), Identity::of(&output.file)?, asset.digest));
        outputs.push((asset, output));
    }
    let claim = pending.save(dir, PENDING)?;
    let mut receipt = Receipt {
        id,
        dir: pending.dir,
        files: Vec::new(),
    };
    for ((asset, mut output), (name, _, digest)) in outputs.into_iter().zip(pending.files) {
        asset.copy(source, &mut output.file)?;
        receipt.files.push((name, output.expose()?, digest));
    }
    receipt.save(dir, RECEIPT)?;
    checked(dir, PENDING, claim)?;
    dir.unlink(OsStr::new(PENDING), false)?;
    dir.sync()?;
    Ok(())
}

impl DraftCache {
    pub(crate) fn stage(&self, root: &Path, id: Uuid, selected: &[String]) -> Result<Vec<String>> {
        let base = open_base(root)?;
        let name = id.to_string();
        let dir = base.mkdir(OsStr::new(&name), 0o700)?;
        let output = self.publish_into(&root.join(BASE).join(&name), selected, Some((&dir, id)));
        if output.is_err() && base.child(OsStr::new(&name))?.identity()? == dir.identity()? {
            // Only an empty directory can be removed without a receipt.
            let _ = base.unlink(OsStr::new(&name), true);
        }
        base.sync()?;
        output
    }
}

fn read<T: serde::de::DeserializeOwned>(
    dir: &Dir,
    id: Uuid,
    marker: &str,
) -> Result<(Receipt<T>, Stamp)> {
    let file = dir.read(OsStr::new(marker))?;
    let meta = file.metadata()?;
    ensure!(
        meta.len() <= 16384 && meta.nlink() == 1,
        "invalid artwork marker"
    );
    let receipt: Receipt<T> = serde_json::from_reader(file.take(16384))?;
    ensure!(
        receipt.id == id && receipt.dir == dir.identity()? && receipt.files.len() <= 8,
        "invalid artwork batch"
    );
    for (name, _, _) in &receipt.files {
        let Some((digest, ext)) = name.split_once('.') else {
            anyhow::bail!("invalid image name");
        };
        ensure!(
            digest.len() == 64
                && digest.bytes().all(|b| b.is_ascii_hexdigit())
                && matches!(ext, "png" | "jpg" | "webp" | "bmp" | "ico" | THUMB),
            "invalid image name"
        );
    }
    Ok((receipt, Stamp::of(&meta)))
}

fn checked(dir: &Dir, name: &str, stamp: Stamp) -> Result<u64> {
    let meta = dir.read(OsStr::new(name))?.metadata()?;
    ensure!(
        meta.is_file()
            && meta.nlink() == 1
            && meta.len() <= IMAGE_INPUT_MAX
            && Stamp::of(&meta) == stamp,
        "staged artwork changed"
    );
    Ok(meta.len())
}

// Use the same non-replacing, digest-checked publisher used by normal edits.
// A previous selection can leave unrelated, even missing, pairs in the batch.
pub(crate) fn promote(root: &Path, id: Uuid, selected: &[&str]) -> Result<()> {
    let base = open_base(root)?;
    let target = Dir::open(root)?;
    let dir = base.child(OsStr::new(&id.to_string()))?;
    dir.check_private()?;
    let (receipt, _) = read::<Stamp>(&dir, id, RECEIPT)?;
    let mut assets = BTreeMap::new();
    for slot in selected {
        let (key, _) = slot
            .split_once('.')
            .ok_or_else(|| anyhow!("invalid image name"))?;
        let mut counts = [0, 0];
        for (name, stamp, digest) in &receipt.files {
            let (stem, ext) = name.split_once('.').unwrap();
            if stem == key {
                counts[usize::from(ext == THUMB)] += 1;
                assets.insert(
                    name.as_str(),
                    Asset {
                        name: name.into(),
                        digest: *digest,
                        bytes: checked(&dir, name, *stamp)?,
                    },
                );
            }
        }
        ensure!(
            counts == [1, 1] && assets.contains_key(*slot),
            "missing selected image pair"
        );
    }
    let _guard = PUBLISH.lock().unwrap_or_else(|e| e.into_inner());
    for asset in assets.values() {
        asset.publish(&dir, &target)?;
    }
    target.sync()?;
    Ok(())
}

fn discard(root: &Path, id: Uuid) -> Result<()> {
    let target = Dir::open(root)?;
    if !target.has_name(OsStr::new(BASE))? {
        return Ok(());
    }
    target.check_private()?;
    let base = target.child(OsStr::new(BASE))?;
    base.check_private()?;
    let folder = id.to_string();
    let name = OsStr::new(&folder);
    if !base.has_name(name)? {
        base.sync()?;
        return Ok(());
    }
    let dir = base.child(name)?;
    dir.check_private()?;
    let identity = dir.identity()?;
    let pending = dir
        .has_name(OsStr::new(PENDING))?
        .then(|| read::<Identity>(&dir, id, PENDING))
        .transpose()?;
    let sealed = dir
        .has_name(OsStr::new(RECEIPT))?
        .then(|| read::<Stamp>(&dir, id, RECEIPT))
        .transpose()?;
    if let Some((receipt, _)) = &sealed {
        for (name, stamp, _) in &receipt.files {
            if dir.has_name(OsStr::new(name))? {
                checked(&dir, name, *stamp)?;
                dir.unlink(OsStr::new(name), false)?;
            }
        }
    } else if let Some((receipt, _)) = &pending {
        for (name, owner, digest) in &receipt.files {
            let path = OsStr::new(name);
            if dir.has_name(path)? {
                let file = dir.read(path)?;
                let meta = file.metadata()?;
                ensure!(
                    meta.nlink() == 1
                        && Identity::of(&file)? == *owner
                        && <[u8; 32]>::from(file_digest(file, IMAGE_INPUT_MAX)?) == *digest,
                    "unfinished artwork replaced"
                );
                checked(&dir, name, Stamp::of(&meta))?;
                dir.unlink(path, false)?;
            }
        }
    } else {
        anyhow::bail!("missing artwork receipt");
    }
    ensure!(
        dir.entries(2)?.len() == usize::from(sealed.is_some()) + usize::from(pending.is_some()),
        "unexpected artwork files"
    );
    ensure!(
        base.child(name)?.identity()? == identity,
        "artwork directory replaced"
    );
    if let Some((_, stamp)) = pending {
        checked(&dir, PENDING, stamp)?;
        dir.unlink(OsStr::new(PENDING), false)?;
    }
    if let Some((_, stamp)) = sealed {
        checked(&dir, RECEIPT, stamp)?;
        dir.unlink(OsStr::new(RECEIPT), false)?;
    }
    base.unlink(name, true)?;
    base.sync()?;
    Ok(())
}

type Cleanup = (PathBuf, Uuid, crossbeam_channel::Sender<crate::WorkerEvent>);

pub(crate) fn reap(root: &Path, id: Uuid, events: &crossbeam_channel::Sender<crate::WorkerEvent>) {
    static QUEUE: OnceLock<mpsc::SyncSender<Cleanup>> = OnceLock::new();
    let queue = QUEUE.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<Cleanup>(64);
        let _ = std::thread::Builder::new()
            .name("release-selected-art".into())
            .spawn(move || {
                for (root, id, send) in rx {
                    let removed = discard(&root, id).is_ok();
                    let _ = send.send(crate::WorkerEvent {
                        key: String::new(),
                        completion: crate::Completion::DiscardedArt(id, removed),
                    });
                }
            });
        tx
    });
    let _ = queue.try_send((root.to_owned(), id, events.clone()));
}
