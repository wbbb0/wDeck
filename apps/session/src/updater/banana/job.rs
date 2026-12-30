//! A worker may stage files, but the session must approve the final rename.
//! Cancellation never depends on a network read or an AppRun message arriving.
use super::{Event, Result};
use crate::updater::Progress;
use crossbeam_channel::{bounded, Sender};
use serde::{de::DeserializeOwned, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{DirBuilderExt, OpenOptionsExt},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

pub(super) const CANCELLED: &str = "操作已取消，原版本和存档保持不变";
pub(super) const STORAGE: &str = "运行器目录不可用，请检查存储空间和权限";
pub(super) const CHANGED: &str = "游戏、运行器或来源已变化，请重新检查";

pub(super) struct Job {
    pub events: Sender<Event>,
    pub cancelled: Arc<AtomicBool>,
}

impl Job {
    /// Short offline checks on the launch worker have no interactive task.
    pub fn silent() -> Self {
        Self {
            events: bounded(0).0,
            cancelled: Arc::default(),
        }
    }

    pub fn progress(&self, progress: impl Into<Progress>) {
        let _ = self.events.try_send(Event::Progress(progress.into()));
    }

    pub fn stage(&self, progress: impl Into<Progress>) {
        let _ = self.events.send(Event::Progress(progress.into()));
    }

    pub fn check(&self) -> Result<()> {
        if self.cancelled.load(Ordering::Acquire) {
            Err(CANCELLED)
        } else {
            Ok(())
        }
    }

    pub fn permit(&self) -> Result<()> {
        self.check()?;
        let (tx, rx) = bounded(1);
        self.events.send(Event::Commit(tx)).map_err(|_| CANCELLED)?;
        rx.recv().map_err(|_| CANCELLED)?
    }

    pub fn run(
        &self,
        cmd: &mut Command,
        seconds: u64,
        limit: usize,
        error: &'static str,
        consume: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        self.run_checked(cmd, seconds, limit, error, || Ok(()), consume)
    }

    pub fn run_checked(
        &self,
        cmd: &mut Command,
        seconds: u64,
        mut limit: usize,
        error: &'static str,
        current: impl Fn() -> Result<()>,
        mut consume: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        self.check()?;
        current()?;
        let mut child = cmd
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .process_group(0)
            .spawn()
            .map_err(|_| error)?;
        let mut pipe = child.stdout.take().expect("piped stdout");
        let deadline = Instant::now() + Duration::from_secs(seconds);
        let mut buf = [0u8; 64 * 1024];
        let mut poll = libc::pollfd {
            fd: pipe.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let mut eof = false;
        let result = (|| loop {
            self.check()?;
            current()?;
            if Instant::now() >= deadline {
                return Err("操作已超时，请检查网络、代理或设备状态");
            }
            if eof {
                if let Some(status) = child.try_wait().map_err(|_| error)? {
                    return Ok(status.success());
                }
                std::thread::sleep(Duration::from_millis(40));
                continue;
            }
            // SAFETY: one live pollfd and a uniquely owned pipe until exit.
            let ready = unsafe { libc::poll(&mut poll, 1, 150) };
            if ready < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
            if ready <= 0 {
                continue;
            }
            let n = pipe.read(&mut buf).map_err(|_| error)?;
            if n == 0 {
                eof = true;
                continue;
            }
            limit = limit.checked_sub(n).ok_or("运行器响应超过限制")?;
            consume(&buf[..n])?;
        })();
        match result {
            Ok(true) => Ok(()),
            Ok(false) => Err(error),
            Err(e) => {
                // No wait has reaped this group leader. The private bwrap PID
                // namespace and --die-with-parent cover its detached helpers.
                unsafe {
                    libc::kill(-(child.id() as i32), libc::SIGKILL);
                }
                let _ = child.wait();
                Err(e)
            }
        }
    }

    pub fn output(
        &self,
        cmd: &mut Command,
        seconds: u64,
        limit: usize,
        error: &'static str,
    ) -> Result<Vec<u8>> {
        let mut result = Vec::new();
        self.run(cmd, seconds, limit, error, |bytes| {
            result.extend_from_slice(bytes);
            Ok(())
        })?;
        Ok(result)
    }
}

pub(super) fn private(root: &Path, name: &str) -> Result<PathBuf> {
    if root.canonicalize().as_deref().ok() != Some(root) {
        return Err(STORAGE);
    }
    let dir = root.join(name);
    if let Err(e) = fs::DirBuilder::new().mode(0o700).create(&dir) {
        if e.kind() != io::ErrorKind::AlreadyExists {
            return Err(STORAGE);
        }
    }
    if !fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir())
        || dir.canonicalize().as_ref().ok() != Some(&dir)
    {
        return Err(STORAGE);
    }
    Ok(dir)
}

pub(super) fn space(dir: &Path, needed: u64) -> Result<()> {
    let f = File::open(dir).map_err(|_| STORAGE)?;
    let mut v = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: f owns a valid descriptor; fstatvfs initializes v on success.
    if unsafe { libc::fstatvfs(f.as_raw_fd(), v.as_mut_ptr()) } != 0 {
        return Err(STORAGE);
    }
    let v = unsafe { v.assume_init() };
    if v.f_bavail.saturating_mul(v.f_frsize) < needed {
        Err("存储空间不足，请清理空间后重试")
    } else {
        Ok(())
    }
}

pub(super) fn file(path: &Path) -> Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|_| STORAGE)?;
    if f.metadata().is_ok_and(|m| m.is_file()) {
        Ok(f)
    } else {
        Err(STORAGE)
    }
}

pub(super) fn read(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file(path)?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| STORAGE)?;
    if bytes.len() > limit {
        return Err(STORAGE);
    }
    Ok(bytes)
}

pub(super) fn json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    serde_json::from_slice(&read(path, 64 * 1024)?).map_err(|_| STORAGE)
}

pub(super) fn atomic_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let dir = path.parent().ok_or(STORAGE)?;
    let scratch = super::slots::stage(dir, uuid::Uuid::new_v4())?;
    let mut tmp = tempfile::NamedTempFile::new_in(scratch.path()).map_err(|_| STORAGE)?;
    serde_json::to_writer(&mut tmp, value).map_err(|_| STORAGE)?;
    tmp.flush()
        .and_then(|_| tmp.as_file().sync_all())
        .map_err(|_| STORAGE)?;
    tmp.persist(path).map_err(|_| STORAGE)?;
    // Rename is the commit point. A directory fsync failure must not leave
    // the in-memory pointer on a different release from the on-disk file.
    let _ = File::open(dir).and_then(|d| d.sync_all());
    Ok(())
}
