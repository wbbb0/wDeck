use crate::{process, read_bounded, LauncherError, Result};
use std::{
    collections::BTreeSet,
    ffi::CString,
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
            process::CommandExt,
        },
    },
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::{atomic::AtomicBool, Mutex, MutexGuard},
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

pub(crate) mod freezer;
pub(crate) mod resources;

const ROOT: &str = "/sys/fs/cgroup";
const CGROUP2_SUPER_MAGIC: libc::c_long = 0x6367_7270;

pub(crate) struct OwnedScope {
    path: PathBuf,
    directory: File,
    device: u64,
    inode: u64,
    uid: u32,
    freezer_claimed: AtomicBool,
    // A guard can still request a freeze even before the kernel reports it.
    freeze_pending: Mutex<bool>,
}

impl OwnedScope {
    fn create(parent: &Path, run: Uuid) -> Option<Self> {
        let path = parent.join(format!("wdeck-{run}.scope"));
        fs::create_dir(&path).ok()?;
        // Pin the original directory so replacement of its name cannot recycle
        // its inode or redirect later membership reads.
        let directory = File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&path)
            .ok()?;
        let metadata = directory.metadata().ok()?;
        if metadata.uid() != unsafe { libc::geteuid() } {
            return None;
        }
        Some(Self {
            path,
            directory,
            device: metadata.dev(),
            inode: metadata.ino(),
            uid: metadata.uid(),
            freezer_claimed: AtomicBool::new(false),
            freeze_pending: Mutex::new(false),
        })
    }

    pub(crate) fn still_owned(&self) -> bool {
        fs::symlink_metadata(&self.path).is_ok_and(|metadata| {
            metadata.is_dir()
                && metadata.dev() == self.device
                && metadata.ino() == self.inode
                && metadata.uid() == self.uid
        }) && self.uid == unsafe { libc::geteuid() }
    }

    fn pinned_path(&self) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", self.directory.as_raw_fd()))
    }

    fn empty_and_owned(&self) -> bool {
        self.still_owned() && unpopulated(&self.pinned_path())
    }

    pub(crate) fn create_steam(run_id: Uuid) -> Option<Self> {
        Self::create(&delegated_root()?, run_id)
    }

    pub(crate) fn member_file(&self) -> Option<PathBuf> {
        (self.still_owned() && is_cgroup2(&self.pinned_path()))
            .then(|| self.path.join("cgroup.procs"))
    }

    pub(crate) fn remove_if_empty(&self) -> bool {
        self.empty_and_owned() && fs::remove_dir(&self.path).is_ok()
    }

    pub(crate) fn members(&self, run: &process::RunIdentity) -> Result<(String, BTreeSet<u32>)> {
        let group = scope_path(&self.path).ok_or(LauncherError::CgroupUnavailable)?;
        if run.dedicated_cgroup.as_deref() != Some(group.as_str())
            || run.cgroup.as_deref() != Some(group.as_str())
        {
            return Err(LauncherError::CgroupUnavailable);
        }
        self.members_for(run.run_id)
    }

    pub(crate) fn members_for(&self, run_id: Uuid) -> Result<(String, BTreeSet<u32>)> {
        let group = scope_path(&self.path).ok_or(LauncherError::CgroupUnavailable)?;
        let parent = Path::new(&group)
            .parent()
            .and_then(Path::to_str)
            .ok_or(LauncherError::CgroupUnavailable)?;
        let current = process::cgroup_for_proc(Path::new("/proc/self/cgroup"))
            .ok_or(LauncherError::CgroupUnavailable)?;
        let pinned = self.pinned_path();
        if self.path.file_name().and_then(|name| name.to_str())
            != Some(format!("wdeck-{run_id}.scope").as_str())
            || !process::cgroup_contains(parent, &current)
            || process::cgroup_contains(&group, &current)
            || !self.still_owned()
            || !is_cgroup2(&pinned)
        {
            return Err(LauncherError::CgroupUnavailable);
        }
        let members = leaf_members(&pinned)?;
        if !self.still_owned() {
            return Err(LauncherError::CgroupUnavailable);
        }
        Ok((group, members))
    }

    pub(crate) fn lock_thawed(&self) -> Result<MutexGuard<'_, bool>> {
        let pending = self
            .freeze_pending
            .try_lock()
            .map_err(|_| LauncherError::ProcessUnavailable)?;
        if *pending || !self.still_owned() || !freezer::scope_is_released(self) {
            return Err(LauncherError::ProcessUnavailable);
        }
        Ok(pending)
    }
}

impl Drop for OwnedScope {
    fn drop(&mut self) {
        // A cgroup becoming populated after the check causes rmdir to fail.
        let _ = self.remove_if_empty();
    }
}

pub(crate) struct ScopeLaunch {
    group: String,
    adopted: Option<File>,
    owned: Option<OwnedScope>,
}

impl ScopeLaunch {
    pub(crate) fn finish(self) -> (Option<String>, Option<OwnedScope>) {
        let placed = self.adopted.is_none_or(|mut adopted| {
            let mut state = [0];
            matches!(adopted.read(&mut state), Ok(1)) && state[0] == 1
        });
        (placed.then_some(self.group), self.owned)
    }
}

pub(crate) fn configure_scope(
    command: &mut Command,
    explicit: Option<&Path>,
    managed: bool,
    run: Uuid,
) -> Result<Option<ScopeLaunch>> {
    if let Some(path) = explicit {
        return prepare(command, path, None).map(Some);
    }
    if !managed {
        return Ok(None);
    }
    let Some(owned) = delegated_root().and_then(|root| OwnedScope::create(&root, run)) else {
        return Ok(None);
    };
    let path = owned.path.clone();
    Ok(prepare(command, &path, Some(owned)).ok())
}

fn leaf_members(path: &Path) -> Result<BTreeSet<u32>> {
    let stats = read_bounded(&path.join("cgroup.stat"), 4096)
        .map_err(|_| LauncherError::CgroupUnavailable)?;
    if !stats
        .split(|byte| *byte == b'\n')
        .any(|line| line == b"nr_descendants 0")
    {
        return Err(LauncherError::CgroupUnavailable);
    }
    let bytes = read_bounded(&path.join("cgroup.procs"), 256 * 1024)
        .map_err(|_| LauncherError::CgroupUnavailable)?;
    let text = std::str::from_utf8(&bytes).map_err(|_| LauncherError::ProcessUnavailable)?;
    text.lines()
        .map(|line| {
            line.parse::<u32>()
                .ok()
                .filter(|&pid| pid > 1 && pid != std::process::id())
                .ok_or(LauncherError::ProcessUnavailable)
        })
        .collect()
}

fn prepare(command: &mut Command, path: &Path, owned: Option<OwnedScope>) -> Result<ScopeLaunch> {
    let path = path
        .canonicalize()
        .map_err(|_| LauncherError::CgroupUnavailable)?;
    let group = scope_path(&path).ok_or(LauncherError::CgroupUnavailable)?;
    if !is_cgroup2(&path) || !unpopulated(&path) {
        return Err(LauncherError::CgroupUnavailable);
    }
    let member = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path.join("cgroup.procs"))
        .map_err(|_| LauncherError::CgroupUnavailable)?;
    let adopted = install_migration(command, member, owned.is_some())
        .map_err(|_| LauncherError::CgroupUnavailable)?;
    Ok(ScopeLaunch {
        group,
        adopted,
        owned,
    })
}

fn install_migration(
    command: &mut Command,
    member: File,
    optional: bool,
) -> io::Result<Option<File>> {
    let (adopted, progress) = if optional {
        let mut fds = [-1; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
            return Err(io::Error::last_os_error());
        }
        unsafe {
            (
                Some(File::from_raw_fd(fds[0])),
                Some(File::from_raw_fd(fds[1])),
            )
        }
    } else {
        (None, None)
    };
    unsafe {
        command.pre_exec(move || {
            let placed = libc::write(member.as_raw_fd(), b"0".as_ptr().cast(), 1) == 1;
            if let Some(progress) = &progress {
                let state = [u8::from(placed)];
                libc::write(progress.as_raw_fd(), state.as_ptr().cast(), 1);
                Ok(())
            } else if placed {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        });
    }
    Ok(adopted)
}

fn unpopulated(path: &Path) -> bool {
    read_bounded(&path.join("cgroup.events"), 4096)
        .ok()
        .is_some_and(|events| {
            events
                .split(|byte| *byte == b'\n')
                .any(|line| line == b"populated 0")
        })
}

fn scope_path(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    if !name.starts_with("wdeck-") || !name.ends_with(".scope") {
        return None;
    }
    Some(format!("/{}", path.strip_prefix(ROOT).ok()?.to_str()?))
}

fn is_cgroup2(path: &Path) -> bool {
    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut info = std::mem::MaybeUninit::<libc::statfs>::uninit();
    unsafe {
        libc::statfs(path.as_ptr(), info.as_mut_ptr()) == 0
            && info.assume_init().f_type as libc::c_long == CGROUP2_SUPER_MAGIC
    }
}

fn nearest_unit(group: &str) -> Option<&Path> {
    let group = Path::new(group);
    if !group.is_absolute()
        || group
            .components()
            .skip(1)
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return None;
    }
    group.ancestors().find(|path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                !name.starts_with('-') && (name.ends_with(".service") || name.ends_with(".scope"))
            })
    })
}

fn delegated_root() -> Option<PathBuf> {
    let current = process::cgroup_for_proc(Path::new("/proc/self/cgroup"))?;
    let unit = nearest_unit(&current)?;
    let path = Path::new(ROOT).join(unit.strip_prefix("/").ok()?);
    let uid = unsafe { libc::geteuid() };
    if path.canonicalize().ok()? != path
        || !is_cgroup2(&path)
        || !fs::symlink_metadata(&path)
            .is_ok_and(|metadata| metadata.is_dir() && metadata.uid() == uid)
    {
        return None;
    }
    if delegated_marker(&path)
        || [true, false]
            .into_iter()
            .any(|user| systemd_delegated(unit, user))
    {
        Some(path)
    } else {
        None
    }
}

fn delegated_marker(path: &Path) -> bool {
    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut value = [0u8];
    unsafe {
        libc::getxattr(
            path.as_ptr(),
            c"user.delegate".as_ptr(),
            value.as_mut_ptr().cast(),
            1,
        ) == 1
            && value == *b"1"
    }
}

fn systemd_delegated(unit_group: &Path, user: bool) -> bool {
    let Some(unit) = unit_group.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let mut command = Command::new("/usr/bin/systemctl");
    if user {
        command.arg("--user");
    }
    crate::game::sanitize_environment(&mut command);
    command
        .args([
            "show",
            "--no-pager",
            "--property=Delegate",
            "--property=ControlGroup",
            "--",
            unit,
        ])
        .env("LC_ALL", "C")
        .env_remove("DBUS_SYSTEM_BUS_ADDRESS")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let Ok(mut child) = command.spawn() else {
        return false;
    };
    let deadline = Instant::now() + Duration::from_millis(250);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => return false,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(8)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
    let Some(output) = child.stdout.take() else {
        return false;
    };
    let mut text = String::new();
    output.take(4096).read_to_string(&mut text).is_ok() && verified_delegation(&text, unit_group)
}

fn verified_delegation(text: &str, unit_group: &Path) -> bool {
    text.lines().any(|line| line == "Delegate=yes")
        && text.lines().any(|line| {
            line.strip_prefix("ControlGroup=")
                .is_some_and(|path| Path::new(path) == unit_group)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_the_current_nearest_unit_without_accepting_a_sibling() {
        let current = "/user.slice/user@1000.service/app.slice/wdeck.service/supervisor";
        let unit = nearest_unit(current).unwrap();
        assert_eq!(
            unit,
            Path::new("/user.slice/user@1000.service/app.slice/wdeck.service")
        );
        assert!(verified_delegation(
            &format!("ControlGroup={}\nDelegate=yes\n", unit.display()),
            unit
        ));
        assert!(!verified_delegation(
            "ControlGroup=/other/wdeck.service\nDelegate=yes\n",
            unit
        ));
        assert!(!verified_delegation(
            &format!("ControlGroup={}\nDelegate=no\n", unit.display()),
            unit
        ));
        assert!(nearest_unit("/../supervisor.service").is_none());
        assert!(nearest_unit("/").is_none());
    }

    #[test]
    fn does_not_remove_a_foreign_replacement_or_populated_scope() {
        let root = tempfile::tempdir().unwrap();
        let scope = OwnedScope::create(root.path(), Uuid::new_v4()).unwrap();
        let events = scope.path.join("cgroup.events");
        fs::write(&events, "populated 1\n").unwrap();
        assert!(!scope.empty_and_owned());
        fs::write(events, "populated 0\n").unwrap();
        assert!(scope.empty_and_owned());
        let old = root.path().join("old");
        fs::rename(&scope.path, old).unwrap();
        fs::create_dir(&scope.path).unwrap();
        assert!(!scope.empty_and_owned());
    }

    #[test]
    fn validates_complete_leaf_membership_and_rejects_nested_groups() {
        let root = tempfile::tempdir().unwrap();
        let stats = root.path().join("cgroup.stat");
        let members = root.path().join("cgroup.procs");
        fs::write(&stats, "nr_descendants 0\nnr_dying_descendants 1\n").unwrap();
        fs::write(&members, "100\n200\n").unwrap();
        assert_eq!(
            leaf_members(root.path()).unwrap(),
            BTreeSet::from([100, 200])
        );
        fs::write(&members, "100\n1\n").unwrap();
        assert_eq!(
            leaf_members(root.path()),
            Err(LauncherError::ProcessUnavailable)
        );
        fs::write(&stats, "nr_descendants 1\n").unwrap();
        assert_eq!(
            leaf_members(root.path()),
            Err(LauncherError::CgroupUnavailable)
        );
    }

    #[test]
    fn optional_migration_failure_executes_the_command_once() {
        let root = tempfile::tempdir().unwrap();
        let report = root.path().join("report");
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "printf '%s\\n' run >> \"$1\"", "wdeck"])
            .arg(&report);
        let failing = File::options().write(true).open("/dev/full").unwrap();
        let mut state = install_migration(&mut command, failing, true)
            .unwrap()
            .unwrap();
        let mut child = command.spawn().unwrap();
        drop(command);
        let mut byte = [1];
        state.read_exact(&mut byte).unwrap();
        assert_eq!(byte, [0]);
        assert!(child.wait().unwrap().success());
        assert_eq!(fs::read_to_string(report).unwrap(), "run\n");
    }
}
