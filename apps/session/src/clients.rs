use anyhow::{ensure, Result};
use crossbeam_channel::{bounded, Sender};
use std::{
    collections::{HashMap, VecDeque},
    io,
    os::{fd::OwnedFd, unix::net::UnixStream},
    path::Path,
    process::{Child, Command as Process, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};
use wdeck_protocol::*;

pub enum Update {
    Request(Role, u64, Request),
    Lost(Role, u64),
}
struct Client {
    epoch: u64,
    socket: UnixStream,
    tx: Sender<Event>,
    child: Child,
    seq: u64,
    content: std::cell::Cell<u64>,
    failed: Arc<AtomicBool>,
    window: u32,
    private_surface: bool,
    standby: bool,
    spawned: Instant,
    probe: Option<(u64, Instant)>,
    healthy: Instant,
}
pub struct Clients {
    pub(super) artwork: Option<std::path::PathBuf>,
    pub resources: crate::resources::Policy,
    next: u64,
    active: HashMap<Role, Client>,
    starts: HashMap<Role, VecDeque<Instant>>,
    sink: Sender<Update>,
}
impl Clients {
    pub fn new(sink: Sender<Update>) -> Self {
        Self {
            artwork: None,
            resources: Default::default(),
            next: 0,
            active: HashMap::new(),
            starts: HashMap::new(),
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
            .is_some_and(|t| t.elapsed() > Duration::from_secs(45))
        {
            starts.pop_front();
        }
        ensure!(starts.len() < 4, "UI restart limit reached");
        starts.push_back(Instant::now());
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
        let child = cmd.spawn()?;
        if let Some(group) = group {
            self.resources.bind(role.task(), group);
        }
        self.next += 1;
        let epoch = self.next;
        let tx_sink = self.sink.clone();
        let rx_sink = self.sink.clone();
        let (tx, rx) = bounded(64);
        let failed = Arc::new(AtomicBool::new(false));
        let bad = failed.clone();
        thread::spawn(move || {
            for event in rx {
                if send(&output, &event, EVENT_LIMIT).is_err() {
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
            let _ = rx_sink.send(Update::Lost(role, epoch));
        });
        self.active.insert(
            role,
            Client {
                epoch,
                child,
                window: 0,
                private_surface: false,
                standby,
                tx,
                socket,
                seq: 0,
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
        Ok(())
    }
    pub fn alive(&self, role: Role) -> bool {
        self.active.contains_key(&role)
    }
    pub fn epoch(&self, role: Role) -> Option<u64> {
        self.active.get(&role).map(|c| c.epoch)
    }
    pub fn window(&self, role: Role) -> Option<u32> {
        self.active
            .get(&role)
            .map(|c| c.window)
            .filter(|id| *id != 0)
    }
    pub fn private_surface(&mut self, role: Role, private: bool) {
        if let Some(c) = self.active.get_mut(&role) {
            c.private_surface = private;
        }
    }
    pub fn preview_allowed(&self, role: Role) -> bool {
        self.active.get(&role).is_some_and(|c| !c.private_surface)
    }
    pub fn owns(&self, window: u32, pid: u32) -> bool {
        self.active
            .iter()
            .any(|(r, c)| *r != Role::Bottom && (c.window == window || c.child.id() == pid))
    }
    pub fn pid(&self, role: Role) -> Option<u32> {
        self.active.get(&role).map(|c| c.child.id())
    }
    pub fn online(&mut self, role: Role, window: u32) -> bool {
        if window == 0 {
            return false;
        }
        let Some(c) = self.active.get_mut(&role) else {
            return false;
        };
        if c.window != 0 {
            return false;
        }
        c.window = window;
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
            self.remove(role);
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
            if c.window == 0 && !c.standby {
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
    /// An intentional close must not consume a restart attempt. Earlier
    /// unexpected exits of this role still count in the same time window.
    pub fn retire(&mut self, role: Role) {
        let Some(client) = self.active.get_mut(&role) else {
            return;
        };
        // Lost can still be in the queue when a window is retired.
        if !client.failed.load(Ordering::Acquire) && matches!(client.child.try_wait(), Ok(None)) {
            if let Some(starts) = self.starts.get_mut(&role) {
                starts.pop_back();
            }
        }
        self.remove(role);
    }
    fn remove(&mut self, role: Role) {
        if let Some(mut c) = self.active.remove(&role) {
            let scope = self.resources.forget(role.task());
            let _ = c.tx.try_send(Event::Exit);
            drop(c.tx);
            let _ = c.socket.shutdown(std::net::Shutdown::Both);
            thread::spawn(move || {
                // Keep the pinned scope until wait() has reaped this client.
                // Removing a populated cgroup would leave it behind on each restart.
                let _scope = scope;
                for _ in 0..25 {
                    if c.child.try_wait().ok().flatten().is_some() {
                        return;
                    }
                    thread::sleep(Duration::from_millis(40));
                }
                // This handle belongs strictly to a wDeck child, never a game.
                let _ = c.child.kill();
                let _ = c.child.wait();
            });
        }
    }
}
impl Drop for Clients {
    fn drop(&mut self) {
        for r in self.active.keys().copied().collect::<Vec<_>>() {
            self.remove(r);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_pending_frame_can_extend_its_clients_probe() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (tx, _rx) = bounded(64);
        let mut clients = Clients::new(tx);
        for role in [Role::Home, Role::Files] {
            std::os::unix::fs::symlink("/bin/cat", dir.path().join(role.program()))?;
            clients.start(dir.path(), role, &Theme::default(), &Status::default())?;
            assert!(clients.online(role, 7));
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
        for role in [Role::Files, Role::Import] {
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
                clients.retire(role);
                clients.retire(role);
                assert!(!clients.alive(role));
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
