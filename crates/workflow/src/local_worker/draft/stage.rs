//! Until a submission is durable, files live only under a fresh private
//! directory. The normal digest cache never participates in rollback.
use super::*;
use std::sync::{mpsc, OnceLock};
use wdeck_storage::fs::{Identity, Stamp};

const BASE: &str = ".import-staging";
const RECEIPT: &str = ".selected";

#[derive(Serialize, Deserialize)]
pub(super) struct Receipt {
    id: Uuid,
    dir: Identity,
    files: Vec<(String, Stamp, [u8; 32])>,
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

impl Receipt {
    pub(super) fn add(&mut self, asset: &Asset, file: &File) -> Result<()> {
        let meta = file.metadata()?;
        ensure!(
            self.files.len() < 8 && meta.is_file() && meta.nlink() == 1,
            "unexpected artwork file"
        );
        self.files.push((
            asset
                .name
                .to_str()
                .ok_or_else(|| anyhow!("invalid image name"))?
                .to_owned(),
            Stamp::of(&meta),
            asset.digest,
        ));
        Ok(())
    }

    pub(super) fn save(&self, dir: &Dir) -> Result<()> {
        let mut marker = dir.create_file(OsStr::new(RECEIPT), 0o600)?;
        serde_json::to_writer(&mut marker, self)?;
        marker.sync_all()?;
        Ok(())
    }
}

impl DraftCache {
    pub(crate) fn stage(&self, root: &Path, id: Uuid, selected: &[String]) -> Result<Vec<String>> {
        let base = open_base(root)?;
        let dir = base.mkdir(OsStr::new(&id.to_string()), 0o700)?;
        let mut receipt = Receipt {
            id,
            dir: dir.identity()?,
            files: Vec::new(),
        };
        let output = self.publish_into(
            &root.join(BASE).join(id.to_string()),
            selected,
            Some((&dir, &mut receipt)),
        )?;
        base.sync()?;
        Ok(output)
    }
}

fn read(base: &Dir, id: Uuid) -> Result<(Dir, Receipt)> {
    let dir = base.child(OsStr::new(&id.to_string()))?;
    dir.check_private()?;
    let file = dir.read(OsStr::new(RECEIPT))?;
    ensure!(
        file.metadata()?.len() <= 16384 && file.metadata()?.nlink() == 1,
        "invalid artwork marker"
    );
    let receipt: Receipt = serde_json::from_reader(file.take(16384))?;
    ensure!(
        receipt.id == id && receipt.dir == dir.identity()? && receipt.files.len() <= 8,
        "invalid artwork batch"
    );
    for (name, stamp, _) in &receipt.files {
        let Some((digest, ext)) = name.split_once('.') else {
            anyhow::bail!("invalid image name");
        };
        ensure!(
            digest.len() == 64
                && digest.bytes().all(|b| b.is_ascii_hexdigit())
                && matches!(
                    ext,
                    "png" | "jpg" | "webp" | "bmp" | "ico" | "thumb-v1-384.png"
                ),
            "invalid image name"
        );
        let meta = dir.read(OsStr::new(name))?.metadata()?;
        ensure!(
            meta.is_file()
                && meta.nlink() == 1
                && meta.len() <= IMAGE_INPUT_MAX
                && Stamp::of(&meta) == *stamp,
            "staged artwork changed"
        );
    }
    Ok((dir, receipt))
}

// Use the same non-replacing, digest-checked publisher used by normal edits.
// Other imports may adopt a published digest; only private files are removed.
pub(crate) fn promote(root: &Path, id: Uuid, selected: &[&str]) -> Result<()> {
    let base = open_base(root)?;
    let target = Dir::open(root)?;
    let (dir, receipt) = read(&base, id)?;
    ensure!(
        selected
            .iter()
            .all(|slot| receipt.files.iter().any(|(name, _, _)| name == slot)),
        "missing selected image"
    );
    let _guard = PUBLISH.lock().unwrap_or_else(|e| e.into_inner());
    for (name, stamp, digest) in receipt.files {
        if !selected
            .iter()
            .any(|slot| name.split_once('.').map(|s| s.0) == slot.split_once('.').map(|s| s.0))
        {
            continue;
        }
        let name = OsString::from(name);
        let meta = dir.read(&name)?.metadata()?;
        ensure!(Stamp::of(&meta) == stamp, "selected artwork changed");
        Asset {
            name,
            digest,
            bytes: meta.len(),
        }
        .publish(&dir, &target)?;
    }
    target.sync()?;
    Ok(())
}

fn discard(root: &Path, id: Uuid) -> Result<()> {
    let base = open_base(root)?;
    let (dir, receipt) = read(&base, id)?;
    let _guard = PUBLISH.lock().unwrap_or_else(|e| e.into_inner());
    for (name, stamp, _) in receipt.files {
        let name = OsStr::new(&name);
        ensure!(
            Stamp::of(&dir.read(name)?.metadata()?) == stamp,
            "artwork replaced"
        );
        dir.unlink(name, false)?;
    }
    dir.unlink(OsStr::new(RECEIPT), false)?;
    let name = id.to_string();
    ensure!(
        base.child(OsStr::new(&name))?.identity()? == receipt.dir,
        "artwork directory replaced"
    );
    base.unlink(OsStr::new(&name), true)?;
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
                    // Even if a changed file prevents cleanup, retire the claim.
                    // Never retry a mismatching identity against a future file.
                    let _ = discard(&root, id);
                    let _ = send.send(crate::WorkerEvent {
                        key: String::new(),
                        completion: crate::Completion::DiscardedArt(id),
                    });
                }
            });
        tx
    });
    let _ = queue.try_send((root.to_owned(), id, events.clone()));
}
