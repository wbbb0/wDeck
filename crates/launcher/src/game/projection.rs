//! Pin every source before changing the mount view. Loose files need a
//! writable directory so tmp-file + rename works. Reattach all other original
//! children by descriptor, including game binaries and unselected positions.
use super::{File, LauncherError, Path, PathBuf, Result, SaveMount};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::CString,
    os::fd::{AsRawFd, FromRawFd},
    os::unix::{ffi::OsStrExt, fs::MetadataExt, process::CommandExt},
    process::Command,
};
use uuid::Uuid;

pub(super) struct Mount {
    source: File,
    target: PathBuf,
}

// Bound the work even on machines with very high limits. Leave headroom
// for concurrent session activity and for the remaining exec arguments.
const MAX_MOUNTS: usize = 4096;
fn budget() -> Result<(usize, usize)> {
    let open = std::fs::read_dir("/proc/self/fd")
        .map_err(|_| LauncherError::InvalidInstall)?
        .count();
    let limit = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
    let bytes = unsafe { libc::sysconf(libc::_SC_ARG_MAX) };
    Ok((
        (limit.max(0) as usize)
            .saturating_sub(open + 64)
            .min(MAX_MOUNTS),
        bytes.max(0) as usize / 2,
    ))
}

fn pin(parent: Option<&File>, path: &Path) -> Result<File> {
    let name =
        CString::new(path.as_os_str().as_bytes()).map_err(|_| LauncherError::InvalidInstall)?;
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (libc::O_CLOEXEC | libc::O_PATH) as u64;
    how.resolve = libc::RESOLVE_NO_SYMLINKS | libc::RESOLVE_NO_MAGICLINKS;
    if parent.is_some() {
        how.resolve |= libc::RESOLVE_NO_XDEV | libc::RESOLVE_BENEATH;
    }
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            parent.map_or(libc::AT_FDCWD, AsRawFd::as_raw_fd),
            name.as_ptr(),
            &how,
            std::mem::size_of_val(&how),
        )
    };
    if fd < 0 {
        return Err(LauncherError::InvalidInstall);
    }
    let file = unsafe { File::from_raw_fd(fd as i32) };
    let meta = file.metadata().map_err(|_| LauncherError::InvalidInstall)?;
    if !(meta.is_dir() || meta.is_file() && meta.nlink() == 1) {
        return Err(LauncherError::InvalidInstall);
    }
    Ok(file)
}
pub(super) fn plan(id: Uuid, root: &Path, mounts: &[SaveMount<'_>]) -> Result<Vec<Mount>> {
    build(id, root, mounts, false)?
        .into_iter()
        .map(|(target, source)| {
            Ok(Mount {
                target,
                source: source.ok_or(LauncherError::InvalidInstall)?,
            })
        })
        .collect()
}

// A preview can precede publication of newly discovered private slots and
// creation of owned mount points. Still count them, and pin every real sibling.
pub(super) fn build(
    id: Uuid,
    root: &Path,
    mounts: &[SaveMount<'_>],
    preview: bool,
) -> Result<BTreeMap<PathBuf, Option<File>>> {
    const BAD: LauncherError = LauncherError::InvalidInstall;
    if mounts.is_empty() {
        return Ok(BTreeMap::new());
    }
    let (limit, bytes) = budget()?;
    let private = |path: &Path| -> Result<Option<File>> {
        if preview && !path.try_exists().map_err(|_| BAD)? {
            Ok(None)
        } else {
            pin(None, path).map(Some)
        }
    };
    let mut sources = BTreeMap::new();
    let mut parents = BTreeMap::new();
    let mut enabled = BTreeSet::new();
    for item in mounts {
        enabled.insert(item.target);
        if item.directory {
            sources.insert(item.target.to_owned(), private(item.source)?);
            continue;
        }
        let relative = item.target.strip_prefix(root).map_err(|_| BAD)?;
        if !item.source.ends_with(
            Path::new(&id.to_string())
                .join("player/game")
                .join(relative),
        ) {
            return Err(BAD);
        }
        let from = item.source.parent().ok_or(BAD)?;
        let to = item.target.parent().ok_or(BAD)?;
        if to.parent().is_none() || parents.insert(to, from).is_some_and(|p| p != from) {
            return Err(BAD);
        }
    }
    for (&target, &source) in &parents {
        sources.insert(target.to_owned(), private(source)?);
        if preview && !target.try_exists().map_err(|_| BAD)? {
            continue;
        }
        let dir = pin(None, target)?;
        let entries =
            std::fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd())).map_err(|_| BAD)?;
        for entry in entries {
            let name = entry.map_err(|_| BAD)?.file_name();
            let dest = target.join(&name);
            if enabled.contains(dest.as_path()) || parents.contains_key(dest.as_path()) {
                continue;
            }
            if sources.len() >= limit {
                return Err(BAD);
            }
            let sibling = pin(Some(&dir), Path::new(&name))?;
            // A placeholder left in the private view cannot redirect a later
            // bind through a link or turn a game file into a directory.
            match std::fs::symlink_metadata(source.join(&name)) {
                Ok(meta)
                    if meta.is_symlink()
                        || meta.is_dir() != sibling.metadata().map_err(|_| BAD)?.is_dir()
                        || !(meta.is_dir() || meta.is_file() && meta.nlink() == 1) =>
                {
                    return Err(BAD)
                }
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(BAD),
                _ => {}
            }
            sources.insert(dest, Some(sibling));
        }
    }
    // Each bind needs three argv pointers, its switch, descriptor and path.
    if sources.len() > limit
        || sources
            .keys()
            .map(|p| p.as_os_str().len() + 48)
            .sum::<usize>()
            > bytes
    {
        return Err(BAD);
    }
    // Path component order puts parents before children.
    Ok(sources)
}

pub(super) fn apply(command: &mut Command, mounts: Vec<Mount>) {
    if mounts.is_empty() {
        return;
    }
    for mount in &mounts {
        command
            .arg("--bind-fd")
            .arg(mount.source.as_raw_fd().to_string())
            .arg(&mount.target);
    }
    // Keep CLOEXEC in the parent and in every unrelated concurrent launch.
    // Only this child inherits the sources. Bubblewrap consumes the fds.
    unsafe {
        command.pre_exec(move || {
            for mount in &mounts {
                if libc::fcntl(mount.source.as_raw_fd(), libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;
    struct Fixture {
        _tmp: tempfile::TempDir,
        id: Uuid,
        game: PathBuf,
        private: PathBuf,
    }
    impl Fixture {
        fn new() -> std::io::Result<Self> {
            let tmp = tempfile::tempdir()?;
            let id = Uuid::new_v4();
            let game = tmp.path().join("game");
            let private = tmp.path().join(id.to_string()).join("player/game");
            for root in [&game, &private] {
                fs::create_dir_all(root.join("nested"))?;
                fs::create_dir_all(root.join("profile"))?;
                fs::write(root.join("progress.sav"), b"seed")?;
                fs::write(root.join("nested/slot.sav"), b"seed")?;
            }
            fs::write(private.join("progress.sav"), b"local")?;
            fs::write(game.join("asset"), b"game")?;
            fs::write(game.join("excluded.sav"), b"excluded")?;
            fs::write(game.join("nested/resource"), b"data")?;
            Ok(Self {
                _tmp: tmp,
                id,
                game,
                private,
            })
        }
        fn plan(&self) -> Result<Vec<Mount>> {
            let paths = ["progress.sav", "nested/slot.sav", "profile"]
                .map(|name| (self.private.join(name), self.game.join(name)));
            let mounts = paths.each_ref().map(|(source, target)| SaveMount {
                source,
                target,
                directory: source.is_dir(),
            });
            super::super::validate_mounts(&self.game, None, &mounts)?;
            plan(self.id, &self.game, &mounts)
        }
    }
    #[test]
    fn preview_and_launch_reject_an_oversized_view_without_touching_saves() -> std::io::Result<()> {
        let f = Fixture::new()?;
        let slot = f.private.join("progress.sav");
        let target = f.game.join("progress.sav");
        let mounts = [SaveMount {
            source: &slot,
            target: &target,
            directory: false,
        }];
        for i in 0..MAX_MOUNTS {
            File::create(f.game.join(format!("resource-{i}")))?;
        }
        assert!(super::super::preview_save_mounts(f.id, &f.game, None, &mounts, true).is_err());
        assert!(plan(f.id, &f.game, &mounts).is_err());
        assert_eq!(fs::read(slot)?, b"local");
        assert_eq!(fs::read(target)?, b"seed");
        Ok(())
    }

    #[test]
    fn preview_only_allows_new_targets_on_owned_storage() -> std::io::Result<()> {
        let f = Fixture::new()?;
        let slot = f.private.join("absent/progress.sav");
        let target = f.game.join("absent/progress.sav");
        let mounts = [SaveMount {
            source: &slot,
            target: &target,
            directory: false,
        }];
        let preview =
            |owned| super::super::preview_save_mounts(f.id, &f.game, None, &mounts, owned);
        assert!(preview(true).is_ok());
        assert!(preview(false).is_err());
        assert!(!slot.exists() && !target.exists());
        assert!(plan(f.id, &f.game, &mounts).is_err());
        symlink("missing", f.game.join("absent"))?;
        assert!(preview(true).is_err());
        Ok(())
    }

    #[test]
    fn loose_view_pins_original_siblings_and_never_binds_the_slot() -> std::io::Result<()> {
        let f = Fixture::new()?;
        let mounts = f.plan().unwrap();
        let destinations: Vec<_> = mounts
            .iter()
            .map(|m| m.target.strip_prefix(&f.game).unwrap().to_string_lossy())
            .collect();
        assert_eq!(
            destinations,
            [
                "",
                "asset",
                "excluded.sav",
                "nested",
                "nested/resource",
                "profile"
            ]
        );
        fs::rename(f.game.join("asset"), f.game.join("before"))?;
        symlink("/dev/null", f.game.join("asset"))?;
        assert_eq!(
            fs::read(format!("/proc/self/fd/{}", mounts[1].source.as_raw_fd()))?,
            b"game"
        );
        assert!(f.plan().is_err());
        let mut cmd = Command::new("/usr/bin/bwrap");
        apply(&mut cmd, mounts);
        assert_eq!(cmd.get_args().filter(|arg| *arg == "--bind-fd").count(), 6);
        Ok(())
    }
    #[test]
    fn loose_parent_requires_the_current_install_and_same_relative_path() -> std::io::Result<()> {
        let f = Fixture::new()?;
        let source = f.private.join("progress.sav");
        let target = f.game.join("progress.sav");
        let alternate = f.game.join("asset");
        assert!(plan(
            Uuid::new_v4(),
            &f.game,
            &[SaveMount {
                source: &source,
                target: &target,
                directory: false
            }]
        )
        .is_err());
        assert!(plan(
            f.id,
            &f.game,
            &[SaveMount {
                source: &source,
                target: &alternate,
                directory: false
            }]
        )
        .is_err());
        Ok(())
    }

    #[test]
    fn private_symlinks_cannot_redirect_sibling_mounts() -> std::io::Result<()> {
        let f = Fixture::new()?;
        symlink("/dev/null", f.private.join("asset"))?;
        assert!(f.plan().is_err());
        Ok(())
    }

    #[test]
    #[ignore = "requires permission to create an isolated mount namespace"]
    fn private_namespace_allows_atomic_loose_writes() -> std::io::Result<()> {
        // Open the pinned descriptors *in* the dedicated test namespace.
        if unsafe { libc::unshare(libc::CLONE_NEWNS) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let f = Fixture::new()?;
        for name in ["asset", "excluded.sav", "nested/resource"] {
            fs::write(f.private.join(name), b"")?;
        }
        let mounts = f.plan().unwrap();
        let bindings: Vec<_> = mounts
            .iter()
            .map(|m| {
                (
                    CString::new(format!("/proc/self/fd/{}", m.source.as_raw_fd())).unwrap(),
                    CString::new(m.target.as_os_str().as_bytes()).unwrap(),
                )
            })
            .collect();
        let mut child = Command::new("/bin/sh");
        child
            .arg("-ec")
            .arg(
                r#"cd "$1"
            test "$(cat progress.sav)" = local
            test "$(cat asset)" = game
            test "$(cat excluded.sav)" = excluded
            test "$(cat nested/resource)" = data
            printf played > progress.tmp
            mv progress.tmp progress.sav
            printf nested > nested/tmp
            mv nested/tmp nested/slot.sav
            printf directory > profile/save
            "#,
            )
            .arg("fixture")
            .arg(&f.game);
        unsafe {
            child.pre_exec(move || {
                let none = std::ptr::null();
                if libc::mount(
                    none,
                    c"/".as_ptr(),
                    none,
                    libc::MS_REC | libc::MS_PRIVATE,
                    none.cast(),
                ) != 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                for (src, dst) in &bindings {
                    if libc::mount(src.as_ptr(), dst.as_ptr(), none, libc::MS_BIND, none.cast())
                        != 0
                    {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let result = child.status();
        let dest = CString::new(f.game.as_os_str().as_bytes()).unwrap();
        if unsafe { libc::umount2(dest.as_ptr(), libc::MNT_DETACH) } != 0 && result.is_ok() {
            return Err(std::io::Error::last_os_error());
        }
        assert!(result?.success());
        assert_eq!(fs::read(f.private.join("progress.sav"))?, b"played");
        assert_eq!(fs::read(f.private.join("nested/slot.sav"))?, b"nested");
        assert_eq!(fs::read(f.private.join("profile/save"))?, b"directory");
        assert_eq!(fs::read(f.game.join("progress.sav"))?, b"seed");
        assert_eq!(fs::read(f.game.join("nested/slot.sav"))?, b"seed");
        assert!(!f.game.join("profile/save").exists());
        Ok(())
    }
}
