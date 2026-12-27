//! A private staging directory becomes its final UUID directory in one rename.
//! The marker survives a crash on either side of that rename. Never infer
//! ownership from a filename, or clean a directory that may have a live user.
use super::{
    job::{self, STORAGE},
    Result,
};
use std::{
    fs::{self, File},
    io::Write,
    os::fd::AsRawFd,
    path::Path,
};
use uuid::Uuid;

use wdeck_launcher::banana::STAGE_OWNER as OWNER;
const PREFIX: &str = ".stage-";
const BUSY: &str = "检测到其他会话仍在使用 Banana，请退出游戏后重试";

pub(super) fn lock(root: &Path) -> Result<File> {
    let lock = File::open(root).map_err(|_| STORAGE)?;
    lock.try_lock().map_err(|_| BUSY)?;
    Ok(lock)
}

fn mark(path: &Path, id: Uuid) -> Result<()> {
    let mut marker = File::create_new(path.join(OWNER)).map_err(|_| STORAGE)?;
    marker
        .write_all(id.as_bytes())
        .and_then(|_| marker.sync_all())
        .map_err(|_| STORAGE)
}

pub(super) fn stage(root: &Path, id: Uuid) -> Result<tempfile::TempDir> {
    let stage = tempfile::Builder::new()
        .prefix(&format!("{PREFIX}{id}"))
        .rand_bytes(0)
        .tempdir_in(root)
        .map_err(|_| STORAGE)?;
    mark(stage.path(), id)?;
    Ok(stage)
}

pub(super) fn publish(
    root: &Path,
    stage: &tempfile::TempDir,
    id: Uuid,
    pack: Option<u64>,
) -> Result<()> {
    let dest = root.join(id.to_string());
    if dest.try_exists().map_err(|_| STORAGE)? {
        return Err(job::CHANGED);
    }
    let from = match pack {
        Some(title) => {
            let pack = stage.path().join(format!("{title:016X}"));
            mark(&pack, id)?;
            pack
        }
        None => stage.path().to_owned(),
    };
    fs::rename(from, dest).map_err(|_| STORAGE)
}

/// bwrap holds a POSIX read lock on the installed entry and mounted pack.
pub(super) fn idle(path: &Path) -> Result<()> {
    let f = job::file(path)?;
    // SAFETY: all-zero is a valid flock starting at offset zero, to EOF.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = libc::F_WRLCK as _;
    lock.l_whence = libc::SEEK_SET as _;
    if unsafe { libc::fcntl(f.as_raw_fd(), libc::F_GETLK, &mut lock) } != 0
        || lock.l_type != libc::F_UNLCK as libc::c_short
    {
        return Err(BUSY);
    }
    Ok(())
}

/// Caller holds the parent directory lock and has loaded a valid current
/// selection (or proved it absent). Work is bounded per private directory.
pub(super) fn sweep(root: &Path, keep: &[Uuid], entry: &str) {
    let Ok(list) = fs::read_dir(root) else {
        return;
    };
    let mut budget = 4;
    for dir in list.take(64).flatten() {
        let name = dir.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let plain = name.strip_prefix(PREFIX).unwrap_or(name);
        let Ok(id) = plain.parse::<Uuid>() else {
            continue;
        };
        let path = dir.path();
        if plain != id.to_string()
            || (plain == name && keep.contains(&id))
            || !dir.file_type().is_ok_and(|t| t.is_dir())
            || path.canonicalize().as_ref().ok() != Some(&path)
            || job::read(&path.join(OWNER), 16).as_deref() != Ok(id.as_bytes())
            || idle(&path.join(OWNER)).is_err()
            || (plain == name && idle(&path.join(entry)).is_err())
        {
            continue;
        }
        let _ = fs::remove_dir_all(path);
        budget -= 1;
        if budget == 0 {
            break;
        }
    }
}
