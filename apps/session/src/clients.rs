pub(super) mod diagnostics;

use anyhow::{ensure, Result};
use crossbeam_channel::{bounded, Receiver, Sender};
use std::{
    collections::{HashMap, VecDeque},
    io,
    os::{fd::OwnedFd, unix::net::UnixStream},
    path::Path,
    process::{Child, Command as Process, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};
use wdeck_launcher::ProcessIdentity;
use wdeck_platform::WindowInfo;
use wdeck_protocol::*;

pub enum Update {
    Request(Role, u64, Request),
    Lost(Role, u64),
}

pub struct Reaped {
    pub role: Role,
    pub epoch: u64,
    pub success: bool,
}

struct Client {
    epoch: u64,
    socket: UnixStream,
    tx: Sender<Event>,
    snapshots: Arc<AtomicUsize>,
    child: Child,
    process: ProcessIdentity,
    exit_sent: Arc<AtomicBool>,
    seq: u64,
    main_closed: u64,
    content: std::cell::Cell<u64>,
    failed: Arc<AtomicBool>,
    window: u32,
    bound: bool,
    standby: bool,
    spawned: Instant,
    probe: Option<(u64, Instant)>,
    healthy: Instant,
}
impl Client {
    fn matches(&self, role: Role, w: &WindowInfo) -> bool {
        self.window != 0
            && self.window == w.window
            && same_process(self.process, w)
            && (role.is_layer() || (w.mapped && w.app_id == role.app_id()))
    }
}

struct Retiring {
    process: ProcessIdentity,
    window: u32,
    planned: bool,
    reopen: bool,
    reaped: bool,
}

fn same_process(process: ProcessIdentity, w: &WindowInfo) -> bool {
    w.pid_verified && w.pid == process.pid && w.start_time == Some(process.start_ticks)
}

fn excludes(process: ProcessIdentity, window: u32, w: &WindowInfo) -> bool {
    // A different verified owner may legitimately reuse the same XID or PID.
    if w.pid_verified && w.start_time.is_some() {
        return same_process(process, w);
    }
    (window != 0 && w.window == window) || process.pid == w.pid
}

pub struct Clients {
    pub(super) artwork: Option<std::path::PathBuf>,
    pub resources: crate::resources::Policy,
    next: u64,
    main_gate: Option<u64>,
    active: HashMap<Role, Client>,
    starts: HashMap<Role, VecDeque<(u64, Instant)>>,
    retiring: HashMap<(Role, u64), Retiring>,
    sink: Sender<Update>,
    reaper: Sender<Reaped>,
    pub exits: Receiver<Reaped>,
}
impl Clients {
    pub fn new(sink: Sender<Update>) -> Self {
        let (reaper, exits) = bounded(64);
        Self {
            reaper,
            exits,
            artwork: None,
            resources: Default::default(),
            next: 0,
            main_gate: None,
            active: HashMap::new(),
            starts: HashMap::new(),
            retiring: HashMap::new(),
            sink,
        }
    }
    pub fn start(&mut self, dir: &Path, role: Role, theme: &Theme, status: &Status) -> Result<()> {
        if let Some(client) = self.active.get_mut(&role) {
            if std::mem::take(&mut client.standby) {
                client.spawned = Instant::now();
                self.emit(role, Event::ShowSwitcher);
            }
            return Ok(());
        }
        // Core retains the original opening intent until the matching wait()
        // completes. Never attach work to a host that has already received Exit.
        if let Some((_, old)) = self
            .retiring
            .iter_mut()
            .find(|((r, _), c)| *r == role && c.planned && !c.reaped)
        {
            old.reopen = true;
            return Ok(());
        }
        self.spawn(dir, role, theme, status, false)
    }
    /// A preview worker must not map a window or take input from the game.
    pub fn standby_switcher(&mut self, dir: &Path, theme: &Theme, status: &Status) -> Result<()> {
        if !self.alive(Role::Switcher) {
            self.spawn(dir, Role::Switcher, theme, status, true)?;
        }
        Ok(())
    }
    fn spawn(
        &mut self,
        dir: &Path,
        role: Role,
        theme: &Theme,
        status: &Status,
        standby: bool,
    ) -> Result<()> {
        let starts = self.starts.entry(role).or_default();
        while starts
            .front()
            .is_some_and(|(_, t)| t.elapsed() > Duration::from_secs(45))
        {
            starts.pop_front();
        }
        ensure!(starts.len() < 4, "UI restart limit reached");
        self.next += 1;
        let epoch = self.next;
        starts.push_back((epoch, Instant::now()));
        let (input, peer) = UnixStream::pair()?;
        let binary = dir.join(role.program());
        let mut cmd = if role == Role::Bottom {
            let mut cmd = Process::new("/usr/bin/armada-run-bottom");
            cmd.arg("--").arg(&binary).arg("--bottom");
            cmd
        } else {
            Process::new(&binary)
        };
        cmd.env_remove("WDECK_SWITCHER_STANDBY");
        if standby {
            cmd.env("WDECK_SWITCHER_STANDBY", "1");
        }
        cmd.env_remove("WDECK_LOGO_DIR");
        if role == Role::Home {
            if let Some(art) = &self.artwork {
                cmd.env("WDECK_LOGO_DIR", art.join("logo-masks"));
            }
        }
        let fd: OwnedFd = peer.into();
        cmd.env("WDECK_PIPE", "stdin")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("GAMESCOPE_WAYLAND_DISPLAY")
            .env_remove("STEAM_GAME")
            .env_remove("SDL_GAMECONTROLLERCONFIG")
            .env_remove("WDECK_HANDOFF_SOCKET")
            .env_remove("WDECK_HANDOFF_INCOMING")
            .env_remove("WDECK_HEARTBEAT")
            .env_remove("WDECK_PERF_JOURNAL")
            .stdin(Stdio::from(fd))
            .stdout(Stdio::null());
        let parent = std::process::id();
        // A UI may never outlive this incarnation of the session.
        unsafe {
            use std::os::unix::process::CommandExt;
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() as u32 != parent {
                    return Err(io::Error::from_raw_os_error(libc::EPIPE));
                }
                Ok(())
            });
        }
        let output = input.try_clone()?;
        let socket = input.try_clone()?;
        output.set_write_timeout(Some(Duration::from_secs(3)))?;
        let group = self.resources.prepare(&mut cmd);
        let mut child = cmd.spawn()?;
        let process = match wdeck_launcher::inspect_process(child.id()) {
            Ok(process) => process,
            Err(error) => {
                let _ = child.kill();
                thread::spawn(move || {
                    let _scope = group;
                    let _ = child.wait();
                });
                return Err(error.into());
            }
        };
        if let Some(group) = group {
            self.resources.bind(role.task(), group);
        }
        let tx_sink = self.sink.clone();
        let rx_sink = self.sink.clone();
        let (tx, rx) = bounded(64);
        let snapshots = Arc::new(AtomicUsize::new(0));
        let outstanding = snapshots.clone();
        let failed = Arc::new(AtomicBool::new(false));
        let bad = failed.clone();
        let exit_sent = Arc::new(AtomicBool::new(false));
        let delivered = exit_sent.clone();
        thread::spawn(move || {
            let mut writer = EventWriter::new(&output);
            for event in rx {
                if writer.send(&event).is_err() {
                    break;
                }
                if matches!(event, Event::Library { .. } | Event::Applications { .. }) {
                    outstanding.fetch_sub(1, Ordering::Relaxed);
                }
                if matches!(event, Event::Exit) {
                    delivered.store(true, Ordering::Release);
                    break;
                }
            }
            let _ = output.shutdown(std::net::Shutdown::Both);
            let _ = tx_sink.send(Update::Lost(role, epoch));
        });
        thread::spawn(move || {
            while let Ok(r) = receive::<_, Request>(&input, REQUEST_LIMIT) {
                if bad.load(Ordering::Acquire)
                    || rx_sink.send(Update::Request(role, epoch, r)).is_err()
                {
                    break;
                }
            }
            bad.store(true, Ordering::Release);
            let _ = rx_sink.send(Update::Lost(role, epoch));
        });
        self.active.insert(
            role,
            Client {
                epoch,
                child,
                process,
                exit_sent,
                window: 0,
                bound: false,
                standby,
                tx,
                snapshots,
                socket,
                seq: 0,
                main_closed: 0,
                content: Default::default(),
                failed,
                spawned: Instant::now(),
                probe: None,
                healthy: Instant::now(),
            },
        );
        self.emit(
            role,
            Event::Hello {
                role,
                theme: theme.clone(),
                status: status.clone(),
            },
        );
        // A replacement or a new passive layer inherits the gate before it
        // can receive activation, a keyboard, or a clickable notification.
        if let Some(ticket) = self.main_gate.filter(|_| role != Role::Bottom) {
            self.emit(
                role,
                Event::MainInput {
                    ticket,
                    blocked: true,
                },
            );
        }
        Ok(())
    }
    pub(super) fn set_main_input_blocked(&mut self, blocked: bool) {
        if self.main_gate.is_some() == blocked {
            return;
        }
        let ticket = if blocked {
            self.next += 1;
            self.main_gate = Some(self.next);
            self.next
        } else {
            self.main_gate.take().unwrap()
        };
        for &role in self.active.keys() {
            if role != Role::Bottom {
                self.emit(role, Event::MainInput { ticket, blocked });
            }
        }
    }
    pub(super) fn main_input_closed(&mut self, role: Role, epoch: u64, ticket: u64) -> bool {
        if role == Role::Bottom || self.main_gate != Some(ticket) {
            return false;
        }
        let Some(c) = self.active.get_mut(&role) else {
            return false;
        };
        if c.epoch != epoch || c.main_closed == ticket || c.failed.load(Ordering::Acquire) {
            return false;
        }
        c.main_closed = ticket;
        true
    }
    pub(super) fn main_input_ready(&self) -> bool {
        self.main_gate.is_some_and(|ticket| {
            self.active.iter().all(|(&role, c)| {
                role == Role::Bottom || c.main_closed == ticket && !c.failed.load(Ordering::Acquire)
            })
        })
    }
    #[cfg(test)]
    pub(super) fn main_input_ticket(&self) -> Option<u64> {
        self.main_gate
    }
    pub fn alive(&self, role: Role) -> bool {
        self.active.contains_key(&role)
    }
    pub fn epoch(&self, role: Role) -> Option<u64> {
        self.active.get(&role).map(|c| c.epoch)
    }
    pub fn window(&self, role: Role) -> Option<u32> {
        self.bound(role).map(|(window, _)| window)
    }
    pub(super) fn bound(&self, role: Role) -> Option<(u32, ProcessIdentity)> {
        self.active
            .get(&role)
            .filter(|c| c.bound && !c.failed.load(Ordering::Acquire))
            .map(|c| (c.window, c.process))
    }
    pub fn owns(&self, w: &WindowInfo) -> bool {
        self.active
            .iter()
            .any(|(&role, c)| role != Role::Bottom && excludes(c.process, c.window, w))
            || self
                .retiring
                .iter()
                .any(|(&(role, _), c)| role != Role::Bottom && excludes(c.process, c.window, w))
    }
    pub fn verified(&self, role: Role, w: &WindowInfo) -> bool {
        self.active
            .get(&role)
            .is_some_and(|c| c.bound && !c.failed.load(Ordering::Acquire) && c.matches(role, w))
    }
    pub fn observe_windows(&mut self, windows: &[WindowInfo]) {
        for (&role, c) in &mut self.active {
            if role != Role::Bottom && c.window != 0 {
                c.bound = windows.iter().any(|w| c.matches(role, w));
            }
        }
        self.retiring
            .retain(|_, c| !c.reaped || windows.iter().any(|w| excludes(c.process, c.window, w)));
    }
    #[cfg(test)]
    pub(super) fn fixture_window(&mut self, role: Role, window: u32) -> ProcessIdentity {
        assert!(self.online(role, window));
        let client = self.active.get_mut(&role).unwrap();
        client.bound = true;
        client.process
    }
    pub fn online(&mut self, role: Role, window: u32) -> bool {
        if window <= 1
            || role != Role::Bottom
                && self
                    .active
                    .iter()
                    .any(|(&r, c)| r != Role::Bottom && c.window == window)
        {
            return false;
        }
        let Some(c) = self.active.get_mut(&role) else {
            return false;
        };
        if c.window != 0 {
            return false;
        }
        c.window = window;
        // Bottom has a separate X server. Only its dedicated child pipe is
        // usable here. The diagnostic driver also verifies the secondary display.
        c.bound = role == Role::Bottom;
        true
    }
    pub fn valid(&mut self, role: Role, epoch: u64, serial: u64) -> bool {
        let Some(c) = self.active.get_mut(&role) else {
            return false;
        };
        if c.epoch != epoch || c.seq.checked_add(1) != Some(serial) {
            return false;
        }
        c.seq = serial;
        true
    }
    pub fn lost(&mut self, role: Role, epoch: u64) -> bool {
        if self.active.get(&role).is_some_and(|c| c.epoch == epoch) {
            self.remove(role, false);
            true
        } else {
            false
        }
    }
    pub fn content(&self, role: Role) -> Option<u64> {
        self.active.get(&role).map(|c| c.content.get())
    }
    pub fn emit(&self, role: Role, event: Event) {
        if let Some(c) = self.active.get(&role) {
            // Reserve before assigning content. Never replace an enqueued
            // snapshot or let a slow peer retain 64 complete catalogs.
            let event = if matches!(event, Event::Library { .. } | Event::Applications { .. }) {
                if c.snapshots.load(Ordering::Relaxed) >= 3 {
                    Event::SnapshotFailed {
                        library: matches!(event, Event::Library { .. }),
                    }
                } else {
                    c.snapshots.fetch_add(1, Ordering::Relaxed);
                    event
                }
            } else {
                event
            };
            c.content.set(event.frame_content(c.content.get()));
            if c.tx.try_send(event).is_err() && !c.failed.swap(true, Ordering::AcqRel) {
                let _ = c.socket.shutdown(std::net::Shutdown::Both);
            }
        }
    }
    pub fn broadcast(&self, event: Event) {
        for role in self.active.keys() {
            self.emit(*role, event.clone());
        }
    }
    pub fn pong(&mut self, role: Role, challenge: u64) {
        if let Some(c) = self.active.get_mut(&role) {
            if c.probe.is_some_and(|(id, _)| id == challenge) {
                c.probe = None;
                c.healthy = Instant::now();
            }
        }
    }
    pub fn frame_received(&mut self, role: Role, epoch: u64) {
        if let Some(c) = self.active.get_mut(&role).filter(|c| c.epoch == epoch) {
            c.probe = None;
            c.healthy = Instant::now();
        }
    }
    pub fn slow(&mut self, drawing: Option<(Role, u64)>) -> Vec<(Role, u64)> {
        let mut stale = Vec::new();
        for (&role, c) in &mut self.active {
            // A synchronous first draw cannot answer Ping. Its own bounded
            // deadline applies only to this exact client until FrameReady.
            if drawing == Some((role, c.epoch)) {
                continue;
            }
            if !c.bound && !c.standby {
                if c.spawned.elapsed() > Duration::from_secs(14) {
                    stale.push((role, c.epoch));
                }
            } else if let Some((_, at)) = c.probe {
                if at.elapsed() > Duration::from_secs(8) {
                    stale.push((role, c.epoch));
                }
            } else if c.healthy.elapsed() > Duration::from_secs(5) {
                self.next += 1;
                if c.tx.try_send(Event::Ping(self.next)).is_ok() {
                    c.probe = Some((self.next, Instant::now()));
                } else {
                    stale.push((role, c.epoch));
                }
            }
        }
        stale
    }
    pub fn retire(&mut self, role: Role) {
        debug_assert!(role.is_builtin_app() && role != Role::Home);
        self.remove(role, true);
    }
    /// Return true only once, when an intentional retirement unblocks a new open.
    pub fn reaped(&mut self, role: Role, epoch: u64, success: bool) -> bool {
        let Some(old) = self.retiring.get_mut(&(role, epoch)) else {
            return false;
        };
        if std::mem::replace(&mut old.reaped, true) {
            return false;
        }
        if old.planned && success {
            if let Some(starts) = self.starts.get_mut(&role) {
                starts.retain(|&(id, _)| id != epoch);
            }
        }
        old.reopen
    }
    pub(super) fn drain_for_switch(&mut self) -> Result<()> {
        self.resources.keyboard(None);
        self.resources.select("");
        for role in self.active.keys().copied().collect::<Vec<_>>() {
            self.remove(role, true);
        }
        let deadline = Instant::now() + Duration::from_secs(4);
        while self.retiring.values().any(|client| !client.reaped) {
            let exit = self.exits.recv_deadline(deadline)?;
            self.reaped(exit.role, exit.epoch, exit.success);
        }
        Ok(())
    }

    fn remove(&mut self, role: Role, requested: bool) {
        let Some(mut c) = self.active.remove(&role) else {
            return;
        };
        let scope = self.resources.forget(role.task());
        let epoch = c.epoch;
        let planned = requested
            && !c.failed.load(Ordering::Acquire)
            && matches!(c.child.try_wait(), Ok(None));
        self.retiring.insert(
            (role, epoch),
            Retiring {
                process: c.process,
                window: c.window,
                planned,
                reopen: false,
                reaped: false,
            },
        );
        let clean = planned && c.bound && c.tx.try_send(Event::Exit).is_ok();
        drop(c.tx);
        if !clean {
            let _ = c.socket.shutdown(std::net::Shutdown::Both);
        }
        let sink = self.reaper.clone();
        thread::spawn(move || {
            // Only a successfully delivered Exit followed by a clean wait is
            // refundable. The pinned scope outlives the real child.
            let mut status = None;
            for _ in 0..25 {
                status = c.child.try_wait().ok().flatten();
                if status.is_some() {
                    break;
                }
                thread::sleep(Duration::from_millis(40));
            }
            if status.is_none() {
                let _ = c.child.kill();
                let _ = c.child.wait();
            }
            let success =
                clean && status.is_some_and(|s| s.success()) && c.exit_sent.load(Ordering::Acquire);
            drop(scope);
            let _ = sink.send(Reaped {
                role,
                epoch,
                success,
            });
        });
    }
}
impl Drop for Clients {
    fn drop(&mut self) {
        for r in self.active.keys().copied().collect::<Vec<_>>() {
            self.remove(r, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retire_does_not_refund_an_unconfirmed_exit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (tx, _rx) = bounded(64);
        let mut clients = Clients::new(tx);
        let role = Role::Files;
        std::os::unix::fs::symlink("/bin/cat", dir.path().join(role.program()))?;
        clients.start(dir.path(), role, &Theme::default(), &Status::default())?;
        clients.retire(role);
        assert_eq!(clients.starts[&role].len(), 1);
        Ok(())
    }

    #[test]
    fn a_window_cannot_be_registered_to_two_different_clients() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (tx, _rx) = bounded(64);
        let mut clients = Clients::new(tx);
        std::os::unix::fs::symlink("/bin/cat", dir.path().join(Role::Home.program()))?;
        let settings = Role::App(ManagementKind::Settings);
        for role in [Role::Home, settings] {
            clients.start(dir.path(), role, &Theme::default(), &Status::default())?;
        }
        assert!(clients.online(Role::Home, 51));
        assert!(!clients.online(settings, 51));
        assert!(!clients.online(Role::Home, 52));
        Ok(())
    }

    #[test]
    fn launching_and_retired_ids_exclude_only_the_original_owner() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (tx, _rx) = bounded(64);
        let mut clients = Clients::new(tx);
        let role = Role::App(ManagementKind::Settings);
        std::os::unix::fs::symlink("/bin/cat", dir.path().join(role.program()))?;
        clients.start(dir.path(), role, &Theme::default(), &Status::default())?;
        let c = &clients.active[&role];
        let epoch = c.epoch;
        let mut w = crate::tasks::tests::window();
        w.pid = c.process.pid;
        w.start_time = Some(c.process.start_ticks);
        assert!(clients.owns(&w));
        assert!(!clients.verified(role, &w));
        assert!(clients.online(role, w.window));
        w.app_id = Role::Home.app_id();
        assert!(!clients.verified(role, &w));
        clients.observe_windows(std::slice::from_ref(&w));
        assert_eq!(clients.window(role), None);
        w.app_id = role.app_id();
        clients.observe_windows(std::slice::from_ref(&w));
        assert_eq!(clients.window(role), Some(w.window));
        assert!(clients.verified(role, &w));
        w.pid_verified = false;
        assert!(!clients.verified(role, &w));
        w.pid_verified = true;
        let mut reused = w.clone();
        reused.start_time = w.start_time.map(|t| t + 1);
        assert!(!clients.verified(role, &reused));
        clients.retire(role);
        assert!(!clients.verified(role, &w));
        w.app_id = 0;
        clients.reaped(role, epoch, false);
        clients.observe_windows(std::slice::from_ref(&w));
        assert!(clients.owns(&w));
        assert!(!clients.owns(&reused));
        clients.observe_windows(&[reused]);
        assert!(clients.retiring.is_empty());
        Ok(())
    }

    #[test]
    fn reaping_an_expired_generation_cannot_refund_a_later_crash() {
        let (tx, _rx) = bounded(1);
        let mut clients = Clients::new(tx);
        let role = Role::Import;
        clients
            .starts
            .insert(role, VecDeque::from([(2, Instant::now())]));
        clients.retiring.insert(
            (role, 1),
            Retiring {
                process: ProcessIdentity {
                    pid: 4,
                    start_ticks: 9,
                },
                window: 5,
                planned: true,
                reopen: false,
                reaped: false,
            },
        );
        assert!(!clients.reaped(role, 1, true));
        assert_eq!(clients.starts[&role][0].0, 2);
    }

    #[test]
    fn only_the_pending_frame_can_extend_its_clients_probe() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (tx, _rx) = bounded(64);
        let mut clients = Clients::new(tx);
        for role in [Role::Home, Role::Files] {
            std::os::unix::fs::symlink("/bin/cat", dir.path().join(role.program()))?;
            clients.start(dir.path(), role, &Theme::default(), &Status::default())?;
            assert!(clients.online(role, role.app_id()));
            clients.active.get_mut(&role).unwrap().bound = true;
            clients.active.get_mut(&role).unwrap().probe =
                Some((1, Instant::now() - Duration::from_secs(9)));
        }
        let home = clients.epoch(Role::Home).unwrap();
        let files = clients.epoch(Role::Files).unwrap();
        assert_eq!(
            clients.slow(Some((Role::Home, home))),
            vec![(Role::Files, files)]
        );
        clients.frame_received(Role::Home, home + 1);
        assert!(clients.slow(None).contains(&(Role::Home, home)));
        clients.frame_received(Role::Home, home);
        assert_eq!(clients.slow(None), vec![(Role::Files, files)]);
        Ok(())
    }

    #[test]
    fn planned_closes_do_not_consume_or_reset_the_crash_budget() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (tx, _rx) = bounded(64);
        let mut clients = Clients::new(tx);
        for role in [
            Role::Files,
            Role::Import,
            Role::App(ManagementKind::Settings),
        ] {
            // cat drains the socket without needing an X server.
            std::os::unix::fs::symlink("/bin/cat", dir.path().join(role.program()))?;
            let start = |clients: &mut Clients| {
                clients.start(dir.path(), role, &Theme::default(), &Status::default())
            };
            start(&mut clients)?;
            let old = clients.epoch(role).unwrap();
            assert!(clients.lost(role, old));
            for _ in 0..6 {
                start(&mut clients)?;
                assert!(!clients.lost(role, old));
                assert!(!clients.valid(role, old, 1));
                let epoch = clients.epoch(role).unwrap();
                let mut w = crate::tasks::tests::window();
                let process = clients.active[&role].process;
                w.pid = process.pid;
                w.start_time = Some(process.start_ticks);
                w.app_id = role.app_id();
                assert!(clients.online(role, w.window));
                clients.observe_windows(&[w]);
                clients.retire(role);
                clients.retire(role);
                assert!(!clients.alive(role));
                start(&mut clients)?;
                assert!(!clients.alive(role), "previous child is still retiring");
                loop {
                    let exit = clients.exits.recv_timeout(Duration::from_secs(3))?;
                    let reopen = clients.reaped(exit.role, exit.epoch, exit.success);
                    if (exit.role, exit.epoch) == (role, epoch) {
                        assert!(exit.success && reopen);
                        assert!(!clients.reaped(role, epoch, true));
                        break;
                    }
                }
                assert_eq!(clients.starts[&role].len(), 1);
                assert_eq!(clients.starts[&role][0].0, old);
                clients.observe_windows(&[]);
            }
            start(&mut clients)?;
            let child = &mut clients.active.get_mut(&role).unwrap().child;
            child.kill()?;
            child.wait()?;
            clients.retire(role);
            for _ in 0..2 {
                start(&mut clients)?;
                assert!(clients.lost(role, clients.epoch(role).unwrap()));
            }
            assert!(start(&mut clients).is_err());
        }
        Ok(())
    }
}
