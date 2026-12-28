use super::{OwnedScope, CGROUP2_SUPER_MAGIC};
use crate::process::{self, ProcessIdentity, RunIdentity, GAME_TOKEN, STEAM_TOKEN};
use crate::steam_game::SteamFreezeProof;
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, RawFd},
        unix::{
            fs::{FileExt, OpenOptionsExt},
            process::CommandExt,
        },
    },
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    sync::{atomic::Ordering, Arc},
    thread,
    time::{Duration, Instant},
};

const WAIT: Duration = Duration::from_millis(400);
const POLL_INTERVAL: Duration = Duration::from_millis(8);
const FREEZER_FD: &str = "WDECK_FREEZER_FD";
const PROGRESS_FD: &str = "WDECK_FREEZER_PROGRESS_FD";
const ARMED: u8 = b'A';
const FROZEN: u8 = b'F';

/// Exclusive freezer for the verified game processes in one owned scope.
/// Its operations perform blocking I/O and must run on a worker.
pub struct GameFreezer {
    scope: Arc<OwnedScope>,
    authority: Authority,
    active: Option<ActiveFreeze>,
}

enum Authority {
    Local(RunIdentity),
    Steam(SteamFreezeProof),
}

impl GameFreezer {
    pub(crate) fn claim(scope: Arc<OwnedScope>, run: RunIdentity) -> Option<Self> {
        Self::claim_with(scope, Authority::Local(run))
    }

    pub(crate) fn claim_steam(scope: Arc<OwnedScope>, proof: SteamFreezeProof) -> Option<Self> {
        Self::claim_with(scope, Authority::Steam(proof))
    }

    fn claim_with(scope: Arc<OwnedScope>, authority: Authority) -> Option<Self> {
        if scope.freezer_claimed.swap(true, Ordering::AcqRel) {
            return None;
        }
        Some(Self {
            scope,
            authority,
            active: None,
        })
    }

    pub fn pending(&self) -> bool {
        self.active.is_some()
    }

    pub fn freeze(&mut self) -> bool {
        if self.pending() {
            return self.frozen();
        }
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        self.freeze_with(Command::new(exe).arg("--guard-freeze"))
    }

    fn freeze_with(&mut self, command: &mut Command) -> bool {
        let Some(members) = self.authority.verified_members(&self.scope) else {
            return false;
        };
        let Ok(mut pending) = self.scope.freeze_pending.try_lock() else {
            return false;
        };
        let Ok(files) = FreezeFiles::open(&self.scope) else {
            return false;
        };
        if *pending || !files.is_released() {
            return false;
        }
        let Ok(guard) = Guard::start(command, &files.request) else {
            return false;
        };
        self.active = Some(ActiveFreeze {
            files,
            guard: Some(guard),
            must_clear: false,
            confirmed: false,
            members,
        });
        *pending = true;
        drop(pending);
        let active = self.active.as_mut().unwrap();
        if wait_until(|| {
            let guard = active.guard.as_mut().unwrap();
            if guard.read_progress().is_err() || !guard.running() {
                return Some(false);
            }
            (guard.progress == FROZEN && active.files.is_frozen()).then_some(true)
        }) == Some(true)
        {
            let current = self.authority.verified_members(&self.scope);
            let active = self.active.as_mut().unwrap();
            active.confirmed = current.as_ref() == Some(&active.members);
            return self.frozen();
        }
        self.thaw();
        false
    }

    /// Recheck the confirmed freeze and release it if any of its evidence changed.
    pub fn frozen(&mut self) -> bool {
        self.check_frozen(false)
    }

    /// Revalidate ownership after a process update, including helpers outside the scope.
    pub fn verify_frozen(&mut self) -> bool {
        self.check_frozen(true)
    }

    fn check_frozen(&mut self, verify_ownership: bool) -> bool {
        let Some(active) = self.active.as_mut() else {
            return false;
        };
        if active.confirmed
            && active.guard.as_mut().is_some_and(Guard::running)
            && self
                .authority
                .members_intact(&self.scope, &active.members, verify_ownership)
            && active.files.is_frozen()
        {
            return true;
        }
        self.thaw();
        false
    }

    pub fn thaw(&mut self) -> bool {
        let Some(active) = self.active.as_mut() else {
            return true;
        };
        active.confirmed = false;
        if let Some(guard) = &mut active.guard {
            let Some(status) = guard.stop() else {
                // The guard can still write 1. Keep the reserved fd and retry.
                return false;
            };
            if guard.read_progress().is_ok() && guard.progress == 0 {
                // It never attempted a freeze. Do not clear someone else's request.
                return self.released();
            }
            active.must_clear = !status.success();
            active.guard = None;
        }
        if active.must_clear {
            if set_request(&active.files.request, false).is_err() && !active.files.is_gone() {
                return false;
            }
            active.must_clear = false;
        }
        if wait_until(|| (active.files.is_released() || active.files.is_gone()).then_some(()))
            .is_none()
        {
            return false;
        }
        self.released()
    }

    fn released(&mut self) -> bool {
        let Ok(mut pending) = self.scope.freeze_pending.lock() else {
            return false;
        };
        self.active = None;
        *pending = false;
        true
    }
}

impl Authority {
    fn verified_members(&self, scope: &OwnedScope) -> Option<Vec<ProcessIdentity>> {
        match self {
            Self::Local(run) => verified_local_members(scope, run),
            Self::Steam(proof) => proof.verified_members(scope),
        }
    }

    fn members_intact(
        &self,
        scope: &OwnedScope,
        members: &[ProcessIdentity],
        verify_ownership: bool,
    ) -> bool {
        match self {
            Self::Local(run) if !verify_ownership => members_intact(scope, run, members),
            _ => self.verified_members(scope).as_deref() == Some(members),
        }
    }
}

fn verified_local_members(scope: &OwnedScope, run: &RunIdentity) -> Option<Vec<ProcessIdentity>> {
    let (group, pids) = scope.members(run).ok()?;
    let processes = process::snapshot().ok()?;
    let mut members = Vec::with_capacity(pids.len());
    for process in processes
        .values()
        .filter(|p| !p.dead() && p.identity.start_ticks >= run.root.start_ticks)
    {
        let listed = pids.contains(&process.identity.pid);
        let environment = process::environment(process);
        let belongs = process::is_descendant(&processes, process, run.root)
            || environment
                .as_ref()
                .and_then(|env| env.get(GAME_TOKEN))
                .and_then(|token| uuid::Uuid::parse_str(token).ok())
                == Some(run.run_id);
        if listed {
            if !belongs
                || process.cgroup.as_deref() != Some(group.as_str())
                || crate::steam::main_candidate(process)
                || environment
                    .as_ref()
                    .is_some_and(|env| env.get(STEAM_TOKEN).is_some())
            {
                return None;
            }
            members.push(process.identity);
        } else if belongs {
            // A root, descendant or token-bearing helper escaped this scope.
            return None;
        }
    }
    (!members.is_empty() && members.len() == pids.len() && members_intact(scope, run, &members))
        .then_some(members)
}

impl Drop for GameFreezer {
    fn drop(&mut self) {
        if self.thaw() {
            self.scope.freezer_claimed.store(false, Ordering::Release);
        }
    }
}

fn members_intact(scope: &OwnedScope, run: &RunIdentity, expected: &[ProcessIdentity]) -> bool {
    let Ok((group, pids)) = scope.members(run) else {
        return false;
    };
    expected.len() == pids.len()
        && expected.iter().zip(pids).all(|(expected, pid)| {
            pid == expected.pid
                && process::info(pid).is_some_and(|p| {
                    p.identity == *expected
                        && !p.dead()
                        && p.cgroup.as_deref() == Some(group.as_str())
                })
        })
}

struct ActiveFreeze {
    files: FreezeFiles,
    guard: Option<Guard>,
    must_clear: bool,
    confirmed: bool,
    members: Vec<ProcessIdentity>,
}

pub(super) fn scope_is_released(scope: &OwnedScope) -> bool {
    FreezeFiles::open_request(scope, false).is_ok_and(|files| files.is_released())
}

struct FreezeFiles {
    request: File,
    events: File,
}

impl FreezeFiles {
    fn open(scope: &OwnedScope) -> io::Result<Self> {
        Self::open_request(scope, true)
    }

    fn open_request(scope: &OwnedScope, writable: bool) -> io::Result<Self> {
        let directory = scope.pinned_path();
        Ok(Self {
            request: File::options()
                .read(true)
                .write(writable)
                .custom_flags(libc::O_NOFOLLOW)
                .open(directory.join("cgroup.freeze"))?,
            events: File::options()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(directory.join("cgroup.events"))?,
        })
    }

    fn is_frozen(&self) -> bool {
        request_state(&self.request) == Some(true) && self.event_state().is_ok_and(|frozen| frozen)
    }

    fn is_released(&self) -> bool {
        request_state(&self.request) == Some(false)
            && self.event_state().is_ok_and(|frozen| !frozen)
    }

    fn is_gone(&self) -> bool {
        // The pinned kernfs file reports ENODEV when its original scope is removed.
        self.event_state()
            .is_err_and(|error| error.raw_os_error() == Some(libc::ENODEV))
    }

    fn event_state(&self) -> io::Result<bool> {
        let mut buffer = [0; 256];
        let count = self.events.read_at(&mut buffer, 0)?;
        buffer[..count]
            .split(|byte| *byte == b'\n')
            .find_map(|line| match line {
                b"frozen 0" => Some(false),
                b"frozen 1" => Some(true),
                _ => None,
            })
            .ok_or_else(|| io::ErrorKind::InvalidData.into())
    }
}

fn request_state(file: &File) -> Option<bool> {
    let mut buffer = [0; 2];
    file.read_exact_at(&mut buffer, 0).ok()?;
    match &buffer {
        b"0\n" => Some(false),
        b"1\n" => Some(true),
        _ => None,
    }
}

fn set_request(file: &File, freeze: bool) -> io::Result<()> {
    file.write_all_at(if freeze { b"1" } else { b"0" }, 0)
}

struct Guard {
    child: Child,
    control: Option<File>,
    replies: File,
    progress: u8,
}

impl Guard {
    fn start(command: &mut Command, request: &File) -> io::Result<Self> {
        let (control, keepalive) = pipe(0)?;
        let (replies, progress) = pipe(libc::O_NONBLOCK)?;
        let request = duplicate_for_exec(request)?;
        let progress = duplicate_for_exec(&progress)?;
        command
            .env_clear()
            .env(FREEZER_FD, request.as_raw_fd().to_string())
            .env(PROGRESS_FD, progress.as_raw_fd().to_string())
            .process_group(0)
            .stdin(Stdio::from(control))
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // Only the guard inherits the capabilities. Parent-side descriptors stay
        // CLOEXEC even if another thread concurrently launches a game or helper.
        unsafe {
            command.pre_exec(move || {
                for fd in [request.as_raw_fd(), progress.as_raw_fd()] {
                    if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let child = command.spawn()?;
        Ok(Self {
            child,
            control: Some(keepalive),
            replies,
            progress: 0,
        })
    }

    fn running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn read_progress(&mut self) -> io::Result<()> {
        let mut bytes = [0; 2];
        loop {
            match self.replies.read(&mut bytes) {
                Ok(count) => {
                    if let Some(last) = bytes[..count].last() {
                        self.progress = *last;
                    }
                    return Ok(());
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) => return Err(error),
            }
        }
    }

    fn stop(&mut self) -> Option<ExitStatus> {
        self.control.take();
        wait_until(|| self.child.try_wait().ok().flatten()).or_else(|| {
            let _ = self.child.kill();
            wait_until(|| self.child.try_wait().ok().flatten())
        })
    }
}

fn pipe(flags: libc::c_int) -> io::Result<(File, File)> {
    let mut fds = [-1; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), flags | libc::O_CLOEXEC) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) })
}

fn duplicate_for_exec(file: &File) -> io::Result<File> {
    let fd = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
    if fd == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn wait_until<T>(mut check: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(result) = check() {
            return Some(result);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        thread::sleep(POLL_INTERVAL.min(remaining));
    }
}

/// Entry point for the session's `--guard-freeze` subprocess. This process
/// does not open a target by name and needs no session state after exec.
pub fn guard_freeze() -> bool {
    run_guard().unwrap_or(false)
}

fn run_guard() -> io::Result<bool> {
    let request = inherited_fd(FREEZER_FD)?;
    let progress = inherited_fd(PROGRESS_FD)?;
    if request == progress {
        return Ok(false);
    }
    let request = unsafe { File::from_raw_fd(request) };
    let mut progress = unsafe { File::from_raw_fd(progress) };
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    let is_freeze_file = unsafe {
        libc::fstatfs(request.as_raw_fd(), stat.as_mut_ptr()) == 0
            && stat.assume_init().f_type as libc::c_long == CGROUP2_SUPER_MAGIC
    } && fs::read_link(format!("/proc/self/fd/{}", request.as_raw_fd()))
        .is_ok_and(|path| path.file_name() == Path::new("cgroup.freeze").file_name());
    let mut control = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    if !is_freeze_file
        || request_state(&request) != Some(false)
        || unsafe { libc::poll(&mut control, 1, 0) } != 0
    {
        return Ok(false);
    }

    // Notify the owner before the first possible write. Once armed, every
    // exit path clears the request through the same fd, including EOF on
    // normal release and when the session process dies.
    progress.write_all(&[ARMED])?;
    let acknowledged = set_request(&request, true).is_ok() && progress.write_all(&[FROZEN]).is_ok();
    if acknowledged {
        let _ = io::stdin().lock().read(&mut [0]);
    }
    let cleared = set_request(&request, false).is_ok();
    Ok(acknowledged && cleared)
}

fn inherited_fd(key: &str) -> io::Result<RawFd> {
    let fd = std::env::var(key)
        .ok()
        .and_then(|value| value.parse::<RawFd>().ok())
        .filter(|&fd| fd >= 3)
        .ok_or(io::ErrorKind::InvalidInput)?;
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

#[cfg(test)]
mod tests;
