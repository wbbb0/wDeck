//! An x86 login can lose its seat while the game stays alive. The controller
//! watcher publishes an atomic file per grant. Pin it until both grabs and all
//! output (including asynchronous feedback) have been released.
use super::devices::Targets;
use crate::{wake::readable, SeatActivity, SeatActivityState as State, SeatTicket};
use std::{
    collections::VecDeque,
    ffi::CString,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

const AUTHORITY: &str = "controller-seat";
const TARGETS: &[u8] = b"controller-targets\0";
const AUTHORITY_EVENT: &[u8] = b"controller-seat\0";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Marker {
    revision: u64,
    state: State,
    changed_at: u64,
    lost_at: u64,
}

fn runtime_root() -> io::Result<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .map(|path| path.join("wdeck"))
        .ok_or_else(|| io::Error::other("missing runtime directory"))
}

fn private_root(root: &Path) -> Option<(u64, u64)> {
    let meta = fs::symlink_metadata(root).ok()?;
    (root.is_absolute()
        && meta.is_dir()
        && meta.uid() == unsafe { libc::geteuid() }
        && meta.mode() & 0o077 == 0)
        .then_some((meta.dev(), meta.ino()))
}

fn process_start(pid: i32) -> Option<u64> {
    let bytes = fs::read(format!("/proc/{pid}/stat")).ok()?;
    let close = bytes.iter().rposition(|byte| *byte == b')')?;
    std::str::from_utf8(&bytes[(close + 1)..])
        .ok()?
        .split_ascii_whitespace()
        .nth(19)?
        .parse()
        .ok()
}

fn pidfd(pid: i32) -> io::Result<OwnedFd> {
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) as RawFd };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn live_marker(root: &Path, scope: SeatTicket) -> Option<Marker> {
    if private_root(root)? != scope.root {
        return None;
    }
    let path = root.join(AUTHORITY);
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&path)
        .ok()?;
    let stamp = |meta: fs::Metadata| {
        (
            meta.dev(),
            meta.ino(),
            meta.len(),
            meta.mtime(),
            meta.mtime_nsec(),
        )
    };
    let meta = file.metadata().ok()?;
    if !meta.is_file()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o077 != 0
        || meta.len() > 128
    {
        return None;
    }
    let before = stamp(meta);
    let mut data = String::new();
    (&file).take(129).read_to_string(&mut data).ok()?;
    if data.len() > 128
        || !data.ends_with('\n')
        || data.lines().count() != 1
        || stamp(fs::symlink_metadata(path).ok()?) != before
        || private_root(root)? != scope.root
    {
        return None;
    }
    let mut fields = data.split_ascii_whitespace();
    if fields.next()? != "seat1"
        || fields.next()?.parse::<i32>().ok()? != scope.pid
        || fields.next()?.parse::<u64>().ok()? != scope.start
    {
        return None;
    }
    let revision = fields.next()?.parse().ok().filter(|value| *value != 0)?;
    let state = match fields.next()? {
        "active" => State::Active,
        "inactive" => State::Inactive,
        "unknown" => State::Unknown,
        _ => return None,
    };
    let changed_at = fields.next()?.parse().ok()?;
    let lost_at = fields.next()?.parse().ok()?;
    (fields.next().is_none()
        && changed_at > 0
        && lost_at <= changed_at
        && monotonic_ns().is_some_and(|now| now >= changed_at))
    .then_some(Marker {
        revision,
        state,
        changed_at,
        lost_at,
    })
}

#[cfg(target_arch = "x86_64")]
pub(crate) fn ticket_active(ticket: SeatTicket) -> bool {
    let Ok(root) = runtime_root() else {
        return false;
    };
    ticket_active_in(&root, ticket)
}

#[cfg(target_arch = "x86_64")]
fn ticket_active_in(root: &Path, ticket: SeatTicket) -> bool {
    let Ok(owner) = pidfd(ticket.pid) else {
        return false;
    };
    if process_start(ticket.pid) != Some(ticket.start)
        || !live_marker(root, ticket).is_some_and(|marker| {
            marker.state == State::Active && marker.revision == ticket.revision
        })
    {
        return false;
    }
    let mut fd = readable(owner.as_raw_fd());
    unsafe { libc::poll(&mut fd, 1, 0) == 0 }
}

pub(super) fn monotonic_ns() -> Option<u64> {
    let mut stamp = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut stamp) } != 0 {
        return None;
    }
    u64::try_from(stamp.tv_sec)
        .ok()?
        .checked_mul(1_000_000_000)?
        .checked_add(u64::try_from(stamp.tv_nsec).ok()?)
}

fn elapsed_edge(wire_ns: u64, now: Instant) -> Instant {
    if let Some(delta) = monotonic_ns().and_then(|value| value.checked_sub(wire_ns)) {
        now.checked_sub(Duration::from_nanos(delta)).unwrap_or(now)
    } else {
        now
    }
}

#[derive(Default)]
struct Changes {
    targets: bool,
    authority: bool,
    overflow: bool,
}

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
        Ok(Self {
            events,
            owner: pidfd(pid)?,
        })
    }

    fn changed(&mut self) -> io::Result<Changes> {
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
            return Ok(Changes::default());
        }
        let mut dirty = Changes::default();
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
                dirty.targets |= name.starts_with(TARGETS);
                dirty.authority |= name.starts_with(AUTHORITY_EVENT);
                dirty.overflow |= event.mask & libc::IN_Q_OVERFLOW != 0;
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
    scope: SeatTicket,
    watch: Option<Watch>,
    active: Option<File>,
    retiring: Option<File>,
    retired: Option<File>,
    releasing: bool,
    revalidate_same_target: bool,
    targets_dirty: bool,
    authority_dirty: bool,
    overflow: bool,
    cleanup_failed: bool,
    marker: Option<Marker>,
    wanted: State,
    reported: Option<(State, Option<SeatTicket>)>,
    sequence: u64,
    published: Arc<AtomicU64>,
    events: VecDeque<SeatActivity>,
    last_active: Option<Instant>,
}

impl Drop for Seat {
    fn drop(&mut self) {
        self.published.store(0, Ordering::Release);
    }
}

pub(super) enum Change {
    Same,
    Revoke,
    Issue(Targets),
}

impl Seat {
    pub(super) fn managed() -> io::Result<Option<Self>> {
        if !cfg!(target_arch = "x86_64")
            || std::env::var("WDECK_MANAGED").as_deref() != Ok("1")
            || std::env::var("WDECK_PLATFORM").as_deref() != Ok("gamescope-x86_64")
        {
            return Ok(None);
        }
        let root = runtime_root()?;
        let pid = std::env::var("WDECK_CONTROLLER_PID")
            .ok()
            .and_then(|pid| pid.parse().ok())
            .filter(|&pid| pid > 1)
            .ok_or_else(|| io::Error::other("missing controller watcher"))?;
        Self::open(root, pid).map(Some)
    }

    fn open(root: PathBuf, pid: i32) -> io::Result<Self> {
        let scope = SeatTicket {
            pid,
            start: process_start(pid)
                .ok_or_else(|| io::Error::other("controller process identity unavailable"))?,
            root: private_root(&root)
                .ok_or_else(|| io::Error::other("controller directory unavailable"))?,
            revision: 0,
        };
        let watch = Watch::open(&root, pid)?;
        if process_start(pid) != Some(scope.start) || private_root(&root) != Some(scope.root) {
            return Err(io::Error::other("controller watcher changed during setup"));
        }
        Ok(Self {
            root,
            scope,
            watch: Some(watch),
            active: None,
            retiring: None,
            retired: None,
            releasing: false,
            revalidate_same_target: false,
            targets_dirty: true,
            authority_dirty: true,
            overflow: false,
            cleanup_failed: false,
            marker: None,
            wanted: State::Unknown,
            reported: None,
            sequence: 0,
            published: Arc::default(),
            events: VecDeque::new(),
            last_active: None,
        })
    }

    pub(super) fn fds(&self) -> impl Iterator<Item = RawFd> + '_ {
        self.watch.iter().flat_map(Watch::fds)
    }

    pub(super) fn active(&self) -> bool {
        self.active.is_some() && self.authority_active()
    }

    pub(super) fn authority_active(&self) -> bool {
        self.reported
            .is_some_and(|(state, _)| state == State::Active)
    }

    pub(super) fn active_sequence(&self) -> Option<u64> {
        self.authority_active().then_some(self.sequence)
    }

    pub(super) fn activity(&mut self) -> Option<SeatActivity> {
        self.events.pop_front()
    }

    fn report(&mut self, state: State, ticket: Option<SeatTicket>, observed_at: Instant) {
        if self.reported == Some((state, ticket)) {
            return;
        }
        self.reported = Some((state, ticket));
        self.sequence = self.sequence.saturating_add(1);
        self.published.store(self.sequence, Ordering::Release);
        self.events.push_back(SeatActivity {
            published: self.published.clone(),
            sequence: self.sequence,
            state,
            observed_at,
            ticket,
        });
    }

    // Waiting for X may span a seat change. Consume only the watch events
    // here, leaving all lease transitions to refresh(), including overflow.
    fn observe_changes(&mut self) {
        if let Some(watch) = &mut self.watch {
            match watch.changed() {
                Ok(changed) => {
                    self.overflow |= changed.overflow;
                    self.authority_dirty |= changed.authority || changed.overflow;
                    self.targets_dirty |= changed.targets || changed.overflow;
                }
                Err(e) => {
                    eprintln!("wDeck controller authority unavailable: {e}");
                    self.watch = None;
                    self.authority_dirty = true;
                }
            }
        }
    }

    pub(super) fn owns_output(&mut self, expected: Option<u64>) -> bool {
        self.observe_changes();
        !self.authority_dirty && expected.is_some() && self.active_sequence() == expected
    }

    pub(super) fn can_inject(&mut self, expected: Option<u64>) -> bool {
        // Withdrawal of the device pair stops new output. The same active
        // seat can still neutralize the old pair before acknowledging it.
        self.owns_output(expected)
            && !self.cleanup_failed
            && !(self.targets_dirty && self.active.is_some())
    }

    pub(super) fn refresh(&mut self, now: Instant) -> Change {
        self.observe_changes();
        let overflow = std::mem::take(&mut self.overflow);
        let was_active = self.authority_active();
        let previous = self.marker;
        if self.authority_dirty {
            self.authority_dirty = false;
            let incoming = self
                .watch
                .as_ref()
                .and_then(|_| live_marker(&self.root, self.scope))
                .filter(|new| {
                    previous.is_none_or(|old| *new == old || new.revision > old.revision)
                });
            self.wanted = incoming.map_or(State::Unknown, |proof| proof.state);
            if incoming != previous || self.wanted != State::Active {
                self.revalidate_same_target = false;
            }
            if let Some(proof) = incoming {
                self.marker = Some(proof);
            }
            let skipped_loss = was_active
                && previous.zip(incoming).is_some_and(|(old, new)| {
                    new.state == State::Active && old.lost_at != new.lost_at
                });
            if was_active && (overflow || skipped_loss || self.wanted != State::Active) {
                let edge = match (previous, incoming) {
                    (Some(old), Some(new))
                        if !overflow
                            && new.revision.saturating_sub(old.revision) <= 2
                            && new.lost_at != 0 =>
                    {
                        elapsed_edge(new.lost_at, now)
                    }
                    _ => self.last_active.unwrap_or(now),
                };
                let blocked = if self.wanted == State::Active {
                    State::Unknown
                } else {
                    self.wanted
                };
                self.report(blocked, None, edge);
            }
        }
        if self.cleanup_failed {
            self.wanted = State::Unknown;
        }
        if self.wanted != State::Active {
            self.report(self.wanted, None, now);
        }
        let lost = was_active && !self.authority_active();
        if !self.releasing && (lost || (self.targets_dirty && self.active.is_some())) {
            self.releasing = true;
            // An overflow may be unrelated to either private file. Only the
            // same confirmed seat revision can revalidate an unchanged target
            // after the old output has been retired.
            self.revalidate_same_target =
                overflow && self.wanted == State::Active && self.marker == previous;
            self.retiring = self.active.take();
            self.targets_dirty = true;
            return Change::Revoke;
        }
        if self.releasing || self.cleanup_failed || self.wanted != State::Active {
            return Change::Same;
        }
        if let Some(marker) = self.marker {
            self.report(
                State::Active,
                Some(SeatTicket {
                    revision: marker.revision,
                    ..self.scope
                }),
                now,
            );
            self.last_active = Some(now);
        }
        if self.targets_dirty {
            self.targets_dirty = false;
            if let Some((targets, file)) = Targets::open_manifest(&self.root) {
                if self
                    .retired
                    .as_ref()
                    .is_some_and(|old| same_file(old, &file))
                {
                    return Change::Same;
                }
                self.retired = None;
                self.active = Some(file);
                return Change::Issue(targets);
            }
        }
        Change::Same
    }

    pub(super) fn refresh_due(&self) -> bool {
        self.authority_dirty
            || (self.targets_dirty && !self.releasing && self.wanted == State::Active)
    }

    pub(super) fn cleanup_failed(&mut self) {
        self.cleanup_failed = true;
    }

    pub(super) fn finish(&mut self, clean: bool) {
        if !self.releasing {
            return;
        }
        self.releasing = false;
        self.cleanup_failed |= !clean;
        let revalidate = std::mem::take(&mut self.revalidate_same_target) && !self.cleanup_failed;
        if let Some(old) = self.retiring.take() {
            if !self.cleanup_failed {
                if let Err(error) = self.acknowledge(&old) {
                    eprintln!("wDeck controller release receipt: {error}");
                }
            }
            self.retired = (!revalidate).then_some(old);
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

fn same_file(old: &File, new: &File) -> bool {
    match (old.metadata(), new.metadata()) {
        (Ok(old), Ok(new)) => old.dev() == new.dev() && old.ino() == new.ino(),
        _ => true,
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    const VALID: &str = "xb360 event21 /sys/devices/virtual/input/input20/event21 2 3 4\nkeyboard event23 /sys/devices/virtual/input/input22/event23 5 6 7\n";

    fn atomic_file(path: &Path, value: &str) -> io::Result<()> {
        let mut fresh = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
        fresh.write_all(value.as_bytes())?;
        fs::rename(fresh.path(), path)
    }

    fn write_state(seat: &Seat, revision: u64, state: &str, lost_at: u64) -> io::Result<()> {
        let changed_at = monotonic_ns().unwrap();
        atomic_file(
            &seat.root.join(AUTHORITY),
            &format!(
                "seat1 {} {} {revision} {state} {changed_at} {lost_at}\n",
                seat.scope.pid, seat.scope.start,
            ),
        )
    }

    fn fixture(pid: i32) -> io::Result<(tempfile::TempDir, Seat)> {
        let root = tempfile::tempdir()?;
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))?;
        let seat = Seat::open(root.path().to_path_buf(), pid)?;
        Ok((root, seat))
    }

    pub(in crate::linux) fn active_fixture() -> io::Result<(tempfile::TempDir, Seat)> {
        let (root, mut seat) = fixture(std::process::id() as _)?;
        write_state(&seat, 1, "active", 0)?;
        atomic_file(&root.path().join("controller-targets"), VALID)?;
        assert!(matches!(seat.refresh(Instant::now()), Change::Issue(_)));
        Ok((root, seat))
    }

    #[test]
    fn pending_output_checks_preserve_changes_for_normal_seat_refresh() -> io::Result<()> {
        let (root, mut seat) = active_fixture()?;
        let sequence = seat.active_sequence();
        assert!(seat.can_inject(sequence));
        assert!(!seat.can_inject(None));
        fs::remove_file(root.path().join("controller-targets"))?;
        assert!(!seat.can_inject(sequence));
        assert!(seat.owns_output(sequence));
        assert!(matches!(seat.refresh(Instant::now()), Change::Revoke));
        seat.finish(true);
        assert!(root.path().join("controller-neutral").is_file());
        let lost = monotonic_ns().unwrap();
        write_state(&seat, 2, "inactive", lost)?;
        write_state(&seat, 3, "active", lost)?;
        assert!(!seat.owns_output(sequence));
        assert!(matches!(seat.refresh(Instant::now()), Change::Revoke));
        seat.finish(true);
        assert!(matches!(seat.refresh(Instant::now()), Change::Same));
        assert!(!seat.can_inject(sequence));
        assert!(seat.can_inject(seat.active_sequence()));
        Ok(())
    }

    #[test]
    fn power_requests_expire_before_the_actor_drains_a_republished_grant() -> io::Result<()> {
        let (_root, mut seat) = fixture(std::process::id() as _)?;
        let now = Instant::now();
        let ticket = SeatTicket {
            revision: 3,
            ..seat.scope
        };
        seat.report(State::Active, Some(ticket), now);
        let old = seat.activity().unwrap();
        let queued = old.clone();
        assert!(queued.current());
        seat.report(State::Unknown, None, now);
        assert!(!queued.current());
        // An overflow can revalidate the same marker. The old ticket must
        // stay unusable, even though neither new event has been drained.
        seat.report(State::Active, Some(ticket), now);
        assert!(!old.current());
        let lost = seat.activity().unwrap();
        assert_eq!(lost.state, State::Unknown);
        assert!(!lost.current());
        let resumed = seat.activity().unwrap();
        assert_eq!(old.ticket(), resumed.ticket());
        assert!(resumed.current());
        drop(seat);
        assert!(!resumed.current());
        Ok(())
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn seat_activity_is_independent_of_the_device_pair_and_old_sleep_ticket() -> io::Result<()> {
        let (root, mut seat) = fixture(std::process::id() as _)?;
        let target = root.path().join("controller-targets");
        let ack = root.path().join("controller-neutral");
        assert!(matches!(seat.refresh(Instant::now()), Change::Same));
        assert_eq!(seat.activity().unwrap().state, State::Unknown);
        write_state(&seat, 1, "active", 0)?;
        assert!(matches!(seat.refresh(Instant::now()), Change::Same));
        let first = seat.activity().unwrap();
        let ticket = first.ticket().unwrap();
        assert!(ticket_active_in(root.path(), ticket));
        assert!(!seat.active());
        atomic_file(&target, VALID)?;
        assert!(matches!(seat.refresh(Instant::now()), Change::Issue(_)));
        let old = fs::metadata(&target)?;
        fs::remove_file(&target)?;
        assert!(matches!(seat.refresh(Instant::now()), Change::Revoke));
        assert!(seat.activity().is_none());
        assert!(ticket_active_in(root.path(), ticket));
        seat.finish(true);
        assert_eq!(
            fs::read_to_string(&ack)?,
            format!("neutral {} {}\n", old.dev(), old.ino())
        );
        atomic_file(&target, VALID)?;
        assert!(matches!(seat.refresh(Instant::now()), Change::Issue(_)));

        let now = monotonic_ns().unwrap();
        write_state(&seat, 2, "inactive", now)?;
        write_state(&seat, 3, "active", now)?;
        atomic_file(&target, VALID)?;
        assert!(!ticket_active_in(root.path(), ticket));
        assert!(matches!(seat.refresh(Instant::now()), Change::Revoke));
        let stopped = seat.activity().unwrap();
        assert_eq!(stopped.state, State::Unknown);
        assert!(!seat.active() && seat.activity().is_none());
        assert!(matches!(seat.refresh(Instant::now()), Change::Same));
        seat.finish(true);
        assert!(matches!(seat.refresh(Instant::now()), Change::Issue(_)));
        let resumed = seat.activity().unwrap();
        assert_eq!(resumed.state, State::Active);
        assert!(resumed.sequence > stopped.sequence && stopped.sequence > first.sequence);
        assert!(ticket_active_in(root.path(), resumed.ticket().unwrap()));
        Ok(())
    }

    #[test]
    fn failed_cleanup_and_untrusted_status_do_not_reopen_the_seat() -> io::Result<()> {
        let (root, mut seat) = fixture(std::process::id() as _)?;
        let target = root.path().join("controller-targets");
        let authority = root.path().join(AUTHORITY);
        write_state(&seat, 1, "active", 0)?;
        atomic_file(&target, VALID)?;
        assert!(matches!(seat.refresh(Instant::now()), Change::Issue(_)));
        assert_eq!(seat.activity().unwrap().state, State::Active);
        fs::remove_file(&authority)?;
        symlink("controller-targets", &authority)?;
        assert!(matches!(seat.refresh(Instant::now()), Change::Revoke));
        assert_eq!(seat.activity().unwrap().state, State::Unknown);
        seat.finish(false);
        write_state(&seat, 2, "active", 0)?;
        atomic_file(&target, VALID)?;
        assert!(matches!(seat.refresh(Instant::now()), Change::Same));
        assert!(!seat.active());
        assert!(seat.activity().is_none());
        assert!(!root.path().join("controller-neutral").exists());
        Ok(())
    }

    #[test]
    fn watcher_death_revokes_an_active_seat_without_a_device() -> io::Result<()> {
        let mut child = std::process::Command::new("/bin/sleep").arg("5").spawn()?;
        let (_root, mut seat) = fixture(child.id() as _)?;
        write_state(&seat, 1, "active", 0)?;
        assert!(matches!(seat.refresh(Instant::now()), Change::Same));
        assert_eq!(seat.activity().unwrap().state, State::Active);
        child.kill()?;
        child.wait()?;
        assert!(matches!(seat.refresh(Instant::now()), Change::Revoke));
        assert_eq!(seat.activity().unwrap().state, State::Unknown);
        seat.finish(true);
        write_state(&seat, 2, "active", 0)?;
        assert!(matches!(seat.refresh(Instant::now()), Change::Same));
        assert!(!seat.authority_active());
        Ok(())
    }
}
