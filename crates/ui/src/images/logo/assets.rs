//! Fixed per-game assets. Only the reconciliation thread replaces or removes files.
use super::{dimensions, generate, GrayImage, Masks, Pixels};
use crossbeam_channel::{bounded, Sender};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tempfile::NamedTempFile;
use uuid::Uuid;

type Library = HashMap<Uuid, String>;
pub(in crate::images) struct Store {
    pending: Arc<Mutex<Option<Library>>>,
    wake: Sender<()>,
}

impl Store {
    pub(in crate::images) fn start(dir: PathBuf) -> Self {
        let (wake, rx) = bounded(1);
        let pending = Arc::new(Mutex::new(None));
        let requests = pending.clone();
        std::thread::spawn(move || {
            let mut known = HashMap::new();
            while rx.recv().is_ok() {
                let Some(games) = requests.lock().unwrap().take() else {
                    continue;
                };
                let changed = reconcile(&dir, &games, &mut known, || !rx.is_empty());
                if !changed.is_empty()
                    && slint::invoke_from_event_loop(move || super::super::refresh_logos(changed))
                        .is_err()
                {
                    break;
                }
            }
        });
        Self { pending, wake }
    }
    pub(in crate::images) fn sync(&self, games: &[wdeck_protocol::Game]) {
        let snapshot = games
            .iter()
            .filter(|g| !g.art.logo.is_empty())
            .filter_map(|g| Some((g.id.parse().ok()?, g.art.logo.clone())))
            .collect();
        *self.pending.lock().unwrap() = Some(snapshot);
        let _ = self.wake.try_send(());
    }
}

fn stamp(path: &str) -> Option<[u8; 32]> {
    let m = fs::symlink_metadata(path).ok()?;
    if !m.is_file() {
        return None;
    }
    let mut hash = Sha256::new();
    hash.update(b"wdeck-logo-mask-v1");
    hash.update(path.as_bytes());
    for v in [
        m.dev(),
        m.ino(),
        m.len(),
        m.mtime() as u64,
        m.mtime_nsec() as u64,
        m.ctime() as u64,
        m.ctime_nsec() as u64,
    ] {
        hash.update(v.to_le_bytes());
    }
    Some(hash.finalize().into())
}

fn file(dir: &Path, id: Uuid) -> PathBuf {
    dir.join(format!("{id}.mask"))
}

fn reconcile(
    dir: &Path,
    games: &Library,
    known: &mut HashMap<Uuid, [u8; 32]>,
    cancel: impl Fn() -> bool,
) -> Vec<Uuid> {
    let mut changed = Vec::new();
    if fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .is_err()
        || !fs::symlink_metadata(dir)
            .is_ok_and(|m| m.is_dir() && m.uid() == unsafe { libc::geteuid() })
    {
        return changed;
    }
    if known.is_empty() || known.keys().any(|id| !games.contains_key(id)) {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                if cancel() {
                    return changed;
                }
                let path = entry.path();
                let Some(id) = path
                    .file_stem()
                    .and_then(|s| s.to_str()?.parse::<Uuid>().ok())
                else {
                    continue;
                };
                if !games.contains_key(&id) && path == file(dir, id) {
                    let _ = fs::remove_file(path);
                }
            }
        }
        known.retain(|id, _| games.contains_key(id));
    }
    for (&id, path) in games {
        if cancel() {
            break;
        }
        let Some(key) = stamp(path) else {
            if known.insert(id, [0; 32]) != Some([0; 32]) {
                changed.push(id);
            }
            continue;
        };
        let target = file(dir, id);
        if known.get(&id) == Some(&key) && target.is_file() {
            continue;
        }
        if known.insert(id, key).is_some() {
            changed.push(id);
        }
        if load(&target, &key, None).is_some() {
            continue;
        }
        let Some(p) = super::super::decode(Path::new(path), super::super::Size::Logo(id)) else {
            known.remove(&id);
            continue;
        };
        let masks = generate(&p);
        if cancel()
            || stamp(path) != Some(key)
            || save(dir, &target, &key, dimensions(p.w, p.h), &masks).is_err()
        {
            known.remove(&id);
        }
    }
    changed
}

pub(super) fn read(id: Uuid, path: &str, p: &Pixels) -> Option<Masks> {
    let dir = directory()?;
    load(&file(&dir, id), &stamp(path)?, Some(dimensions(p.w, p.h)))
}

pub(in crate::images) fn directory() -> Option<PathBuf> {
    std::env::var_os("WDECK_LOGO_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

fn load(path: &Path, key: &[u8; 32], expected: Option<(u32, u32)>) -> Option<Masks> {
    let mut f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = f.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let mut header = [0; 35];
    f.read_exact(&mut header).ok()?;
    let flags = header[32];
    let w = u16::from_le_bytes([header[33], header[34]]) as u32;
    let h = 88;
    if !(41..=552).contains(&w) || expected.is_some_and(|size| size != (w, h)) {
        return None;
    }
    let len = (w * h) as usize;
    if header[..32] != key[..]
        || flags > 3
        || meta.len() != 35 + len as u64 * u64::from(flags.count_ones())
    {
        return None;
    }
    if expected.is_none() {
        return Some([None, None]);
    }
    let mut masks = [None, None];
    for (i, plane) in masks.iter_mut().enumerate() {
        if flags & (1 << i) != 0 {
            let mut image = GrayImage::new(w, h);
            f.read_exact(image.as_mut()).ok()?;
            *plane = Some(image);
        }
    }
    Some(masks)
}

fn save(
    dir: &Path,
    path: &Path,
    key: &[u8; 32],
    (width, _): (u32, u32),
    masks: &Masks,
) -> std::io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let mut tmp = NamedTempFile::new_in(dir)?;
    tmp.write_all(key)?;
    tmp.write_all(&[u8::from(masks[0].is_some()) | (u8::from(masks[1].is_some()) << 1)])?;
    tmp.write_all(&(width as u16).to_le_bytes())?;
    for mask in masks.iter().flatten() {
        tmp.write_all(mask.as_raw())?;
    }
    tmp.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fixed_assets_survive_restart_replace_on_same_path_and_follow_removal() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("masks");
        let src = tmp.path().join("source.png");
        let write = |v| {
            image::RgbaImage::from_fn(16, 8, |x, _| {
                image::Rgba([v, v, v, if x < 8 { 255 } else { 0 }])
            })
            .save(&src)
            .unwrap()
        };
        write(0u8);
        let id = Uuid::new_v4();
        let path = src.to_str().unwrap();
        let games = HashMap::from([(id, path.to_string())]);
        let target = file(&dir, id);
        let mut known = HashMap::new();
        let read = || load(&target, &stamp(path).unwrap(), Some(dimensions(16, 8))).unwrap();
        reconcile(&dir, &games, &mut known, || false);
        assert!(read()[0].is_some() && read()[1].is_none());
        let inode = fs::metadata(&target).unwrap().ino();
        known.clear();
        reconcile(&dir, &games, &mut known, || false);
        assert_eq!(fs::metadata(&target).unwrap().ino(), inode);
        fs::remove_file(&src).unwrap();
        write(255);
        assert_eq!(reconcile(&dir, &games, &mut known, || false), vec![id]);
        assert!(read()[1].is_some() && read()[0].is_none());
        fs::write(&target, b"partial").unwrap();
        known.clear();
        reconcile(&dir, &games, &mut known, || false);
        assert!(read()[1].is_some());
        fs::write(dir.join("other.mask"), b"unrelated").unwrap();
        reconcile(&dir, &Library::new(), &mut known, || false);
        assert!(!target.exists() && src.exists() && dir.join("other.mask").exists());
    }
}
