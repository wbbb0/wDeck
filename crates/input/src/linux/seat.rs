//! An x86 login can lose its seat while the game stays alive. The controller
//! watcher publishes an atomic file per grant. Pin it until both grabs and all
//! output (including asynchronous feedback) have been released.
use super::devices::Targets;
use crate::wake::readable;
use std::{
    ffi::CString,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::PathBuf,
};

struct Watch {
    events: File,
    owner: OwnedFd,
}

impl Watch {
    fn open(root: &std::path::Path, pid: i32) -> io::Result<Self> {
        let path = CString::new(root.as_os_str().as_encoded_bytes())?;
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let events = unsafe { File::from_raw_fd(fd) };
        let mask = libc::IN_ONLYDIR
            | libc::IN_DONT_FOLLOW
            | libc::IN_MOVE_SELF
            | libc::IN_DELETE_SELF
            | libc::IN_MOVED_TO
            | libc::IN_MOVED_FROM
            | libc::IN_CREATE
            | libc::IN_DELETE
            | libc::IN_MODIFY
            | libc::IN_ATTRIB
            | libc::IN_CLOSE_WRITE;
        if unsafe { libc::inotify_add_watch(fd, path.as_ptr(), mask) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) as RawFd };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            events,
            owner: unsafe { OwnedFd::from_raw_fd(fd) },
        })
    }

    fn changed(&mut self) -> io::Result<bool> {
        let mut fds = self.fds().map(readable);
        // An interrupted check must not dispatch a queued raw input batch.
        for retry in 0..4 {
            if unsafe { libc::poll(fds.as_mut_ptr(), 2, 0) } >= 0 {
                break;
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted || retry == 3 {
                return Err(error);
            }
        }
        if fds[1].revents != 0 || fds[0].revents & !libc::POLLIN != 0 {
            return Err(io::Error::other("controller watcher exited"));
        }
        if fds[0].revents == 0 {
            return Ok(false);
        }
        let mut dirty = false;
        // Bounded even under directory churn. Never reacquire from an
        // incomplete event stream or a different runtime directory.
        let mut buf = [0u8; 4096];
        for _ in 0..16 {
            let mut data = match self.events.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => &buf[..n],
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(dirty),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            while !data.is_empty() {
                let (header, rest) = data
                    .split_at_checked(size_of::<libc::inotify_event>())
                    .ok_or_else(|| io::Error::other("short controller event"))?;
                let event = unsafe {
                    header
                        .as_ptr()
                        .cast::<libc::inotify_event>()
                        .read_unaligned()
                };
                if event.mask
                    & (libc::IN_DELETE_SELF
                        | libc::IN_MOVE_SELF
                        | libc::IN_IGNORED
                        | libc::IN_UNMOUNT)
                    != 0
                    || (event.len == 0 && event.mask & libc::IN_ATTRIB != 0)
                {
                    return Err(io::Error::other("controller directory lost"));
                }
                let (name, tail) = rest
                    .split_at_checked(event.len as usize)
                    .ok_or_else(|| io::Error::other("short controller filename"))?;
                dirty |= event.mask & libc::IN_Q_OVERFLOW != 0
                    || name.starts_with(b"controller-targets\0");
                data = tail;
            }
        }
        Err(io::Error::other("controller event flood"))
    }

    fn fds(&self) -> [RawFd; 2] {
        [self.events.as_raw_fd(), self.owner.as_raw_fd()]
    }
}

pub(super) struct Seat {
    root: PathBuf,
    watch: Option<Watch>,
    active: Option<File>,
    retiring: Option<File>,
    reload: bool,
    cleanup_failed: bool,
}

pub(super) enum Change {
    Same,
    Revoke,
    Issue(Targets),
}

impl Seat {
    pub(super) fn managed() -> io::Result<Option<Self>> {
        if std::env::var("WDECK_MANAGED").as_deref() != Ok("1")
            || std::env::var("WDECK_PLATFORM").as_deref() != Ok("gamescope-x86_64")
        {
            return Ok(None);
        }
        let root = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or_else(|| io::Error::other("missing runtime directory"))?
            .join("wdeck");
        let pid = std::env::var("WDECK_CONTROLLER_PID")
            .ok()
            .and_then(|pid| pid.parse().ok())
            .filter(|&pid| pid > 1)
            .ok_or_else(|| io::Error::other("missing controller watcher"))?;
        Self::open(root, pid).map(Some)
    }

    fn open(root: PathBuf, pid: i32) -> io::Result<Self> {
        let watch = Some(Watch::open(&root, pid)?);
        Ok(Self {
            root,
            watch,
            active: None,
            retiring: None,
            reload: true,
            cleanup_failed: false,
        })
    }

    pub(super) fn fds(&self) -> impl Iterator<Item = RawFd> + '_ {
        self.watch.iter().flat_map(Watch::fds)
    }

    pub(super) fn active(&self) -> bool {
        self.active.is_some()
    }

    pub(super) fn refresh(&mut self) -> Change {
        if let Some(watch) = &mut self.watch {
            match watch.changed() {
                Ok(changed) => self.reload |= changed,
                Err(e) => {
                    eprintln!("wDeck controller authority unavailable: {e}");
                    self.watch = None;
                    self.reload = true;
                }
            }
        }
        if !self.reload || self.retiring.is_some() {
            return Change::Same;
        }
        if let Some(old) = self.active.take() {
            self.retiring = Some(old);
            return Change::Revoke;
        }
        self.reload = false;
        if self.watch.is_none() {
            return Change::Same;
        }
        if let Some((targets, file)) = Targets::open_manifest(&self.root) {
            self.active = Some(file);
            self.cleanup_failed = false;
            return Change::Issue(targets);
        }
        Change::Same
    }

    pub(super) fn refresh_due(&self) -> bool {
        self.reload && self.retiring.is_none()
    }

    pub(super) fn cleanup_failed(&mut self) {
        self.cleanup_failed = true;
    }

    pub(super) fn finish(&mut self, clean: bool) {
        let Some(old) = self
            .retiring
            .take()
            .filter(|_| clean && !self.cleanup_failed)
        else {
            return;
        };
        if let Err(error) = self.acknowledge(&old) {
            eprintln!("wDeck controller release receipt: {error}");
        }
    }

    fn acknowledge(&self, old: &File) -> io::Result<()> {
        let meta = old.metadata()?;
        let stage = self
            .root
            .join(format!(".neutral-{}-{}", std::process::id(), meta.ino()));
        let mut temp = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&stage)?;
        let result = writeln!(temp, "neutral {} {}", meta.dev(), meta.ino())
            .and_then(|()| fs::rename(&stage, self.root.join("controller-neutral")));
        if result.is_err() {
            let _ = fs::remove_file(stage);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    const VALID: &str = "xb360 event21 /sys/devices/virtual/input/input20/event21 2 3 4\nkeyboard event23 /sys/devices/virtual/input/input22/event23 5 6 7\n";

    #[test]
    fn missing_then_same_nodes_reissued_during_cleanup() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))?;
        let target = root.path().join("controller-targets");
        let receipt = root.path().join("controller-neutral");
        let mut watcher = Seat::open(root.path().to_path_buf(), std::process::id() as _)?;
        assert!(matches!(watcher.refresh(), Change::Same));
        assert!(!watcher.active());
        let publish = || -> io::Result<()> {
            let mut fresh = tempfile::NamedTempFile::new_in(root.path())?;
            fresh.write_all(VALID.as_bytes())?;
            fs::rename(fresh.path(), &target)
        };
        publish()?;
        assert!(matches!(watcher.refresh(), Change::Issue(_)));
        let meta = fs::metadata(&target)?;
        fs::write(root.path().join("heartbeat"), b"tick")?;
        assert!(matches!(watcher.refresh(), Change::Same));
        publish()?;
        assert!(matches!(watcher.refresh(), Change::Revoke));
        publish()?;
        assert!(matches!(watcher.refresh(), Change::Same));
        assert!(!watcher.active() && !receipt.exists());
        watcher.finish(true);
        assert_eq!(
            fs::read_to_string(&receipt)?,
            format!("neutral {} {}\n", meta.dev(), meta.ino())
        );
        assert!(matches!(watcher.refresh(), Change::Issue(_)));
        fs::remove_file(&receipt)?;
        watcher.cleanup_failed();
        publish()?;
        assert!(matches!(watcher.refresh(), Change::Revoke));
        watcher.finish(true);
        assert!(!receipt.exists());
        assert!(matches!(watcher.refresh(), Change::Issue(_)));
        fs::remove_file(&target)?;
        symlink("heartbeat", &target)?;
        assert!(matches!(watcher.refresh(), Change::Revoke));
        watcher.finish(false);
        assert!(matches!(watcher.refresh(), Change::Same));
        assert!(!watcher.active() && !receipt.exists());
        publish()?;
        assert!(matches!(watcher.refresh(), Change::Issue(_)));
        let renamed = root.path().with_extension("moved");
        fs::rename(root.path(), &renamed)?;
        fs::rename(&renamed, root.path())?;
        assert!(matches!(watcher.refresh(), Change::Revoke));
        watcher.finish(true);
        publish()?;
        assert!(matches!(watcher.refresh(), Change::Same));
        assert!(!watcher.active());
        Ok(())
    }
}
