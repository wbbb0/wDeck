//! Read-only, on-demand identity proof for the private trial desktop.
//! The worker accepts no payload. Only the actor knows the current input scope.
use super::*;
use crate::{scene::PowerSeat, Core};
use crossbeam_channel::{never, RecvError};
use serde::Serialize;
use std::{
    io::Write,
    os::{fd::AsRawFd, unix::net::UnixListener},
    path::PathBuf,
};

#[derive(Serialize)]
struct Binding {
    pid: u32,
    start: u64,
    epoch: u64,
    window: u32,
}

#[derive(Serialize)]
struct Host {
    role: Role,
    app_id: u32,
    program: &'static str,
    binding: Option<Binding>,
}

#[derive(Serialize)]
struct Scope {
    generation: u64,
    keyboard: u32,
    graphics: (u32, u32),
    bottom: Option<u32>,
    gamepad: bool,
    #[serde(skip)]
    seat: PowerSeat,
}

#[derive(Serialize)]
pub(crate) struct Snapshot {
    session: ProcessIdentity,
    hosts: Vec<Host>,
    scope: Option<Scope>,
}

fn hosts(clients: &Clients) -> Vec<Host> {
    Role::ALL
        .iter()
        .map(|&role| Host {
            role,
            app_id: role.app_id(),
            program: role.program(),
            binding: clients.window(role).map(|window| {
                let c = &clients.active[&role];
                Binding {
                    pid: c.process.pid,
                    start: c.process.start_ticks,
                    epoch: c.epoch,
                    window,
                }
            }),
        })
        .collect()
}

fn scope(core: &Core) -> Option<Scope> {
    let scene = core.focus.current.as_ref()?;
    if !core.focus.confirmed
        || core.focus.phase != crate::focus::Phase::Idle
        || !core.monitor.interactive(core.managed)
        || core.control.leaving.is_some()
        || core.monitor.motion.closing(core.focus.epoch)
        || !crate::scene::owns_scene(&core.ui, &core.tasks, scene, &core.tasks.windows)
    {
        return None;
    }
    let keyboard = scene.owner().window;
    let bottom = core
        .ui
        .window(Role::Bottom)
        .filter(|_| core.control.bottom_lit && scene.layer.as_ref().is_none_or(|l| l.passive()));
    Some(Scope {
        generation: core.focus.epoch,
        keyboard,
        graphics: (scene.base.window, scene.base.app_id),
        bottom,
        gamepad: core.monitor.controls_ready() && !core.control.keyboard.holds_surface(),
        seat: core.monitor.seat.power_seat()?,
    })
}

struct Endpoint {
    listener: UnixListener,
    path: PathBuf,
    session: ProcessIdentity,
}
impl Drop for Endpoint {
    fn drop(&mut self) {
        // Wake the worker blocked in accept on its duplicate descriptor.
        unsafe { libc::shutdown(self.listener.as_raw_fd(), libc::SHUT_RDWR) };
        let _ = std::fs::remove_file(&self.path);
    }
}

pub(crate) struct Server {
    pub requests: Receiver<Sender<Snapshot>>,
    endpoint: Option<Endpoint>,
}

impl Server {
    pub fn open(core: &Core) -> Self {
        if core.managed && crate::enabled("WDECK_TRIAL") {
            if let Ok(server) = Self::bind(&core.paths.runtime) {
                return server;
            }
            eprintln!("wDeck: diagnostic window bindings unavailable");
        }
        Self {
            requests: never(),
            endpoint: None,
        }
    }

    fn bind(runtime: &Path) -> Result<Self> {
        // Paths::open has verified the private 0700 runtime directory. Never
        // replace a pre-existing socket, even after a previous session crashed.
        let session = wdeck_launcher::inspect_process(std::process::id())?;
        let path = runtime.join(format!(
            "focus-{}-{}.sock",
            session.pid, session.start_ticks
        ));
        let endpoint = Endpoint {
            listener: UnixListener::bind(&path)?,
            path,
            session,
        };
        let incoming = endpoint.listener.try_clone()?;
        let (tx, requests) = bounded(1);
        thread::Builder::new()
            .name("focus-check".into())
            .spawn(move || serve(incoming, tx))?;
        Ok(Self {
            requests,
            endpoint: Some(endpoint),
        })
    }

    pub fn answer(&mut self, core: &Core, request: Result<Sender<Snapshot>, RecvError>) {
        if let (Some(endpoint), Ok(reply)) = (&self.endpoint, request) {
            let _ = reply.try_send(Snapshot {
                session: endpoint.session,
                hosts: hosts(&core.ui),
                scope: scope(core),
            });
        } else {
            self.requests = never();
            self.endpoint = None;
        }
    }
}

fn serve(listener: UnixListener, requests: Sender<Sender<Snapshot>>) {
    let timeout = Duration::from_millis(250);
    while let Ok((mut stream, _)) = listener.accept() {
        let (tx, rx) = bounded(1);
        if stream.set_write_timeout(Some(timeout)).is_err() || requests.try_send(tx).is_err() {
            continue;
        }
        if let Ok(mut value) = rx.recv_timeout(timeout) {
            // A seat edge may have been published before its actor event.
            value.scope = value.scope.filter(|scope| scope.seat.still_active());
            if let Ok(bytes) = serde_json::to_vec(&value) {
                let _ = stream.write_all(&bytes);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_probe_accepts_no_commands_and_returns_only_the_current_snapshot() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let server = Server::bind(dir.path())?;
        let endpoint = server.endpoint.as_ref().unwrap();
        let path = endpoint.path.clone();
        assert!(Server::bind(dir.path()).is_err());
        let (tx, _rx) = bounded(1);
        let clients = Clients::new(tx);
        for _ in 0..2 {
            let stream = UnixStream::connect(&path)?;
            stream.set_read_timeout(Some(Duration::from_secs(2)))?;
            let reply = server.requests.recv_timeout(Duration::from_secs(2))?;
            assert!(reply
                .try_send(Snapshot {
                    session: endpoint.session,
                    hosts: hosts(&clients),
                    scope: None,
                })
                .is_ok());
            let result: serde_json::Value = serde_json::from_reader(stream)?;
            assert_eq!(result["session"]["pid"], std::process::id());
            assert_eq!(result["hosts"].as_array().unwrap().len(), Role::ALL.len());
            assert!(result["scope"].is_null());
        }
        drop(server);
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn inventory_comes_from_the_registry_and_omits_unverified_or_retiring_hosts() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (tx, _rx) = bounded(16);
        let mut clients = Clients::new(tx);
        let role = Role::App(ManagementKind::Settings);
        std::os::unix::fs::symlink("/bin/cat", dir.path().join(role.program()))?;
        clients.start(dir.path(), role, &Theme::default(), &Status::default())?;
        let mut w = crate::tasks::tests::window();
        let process = clients.active[&role].process;
        w.pid = process.pid;
        w.start_time = Some(process.start_ticks);
        w.app_id = role.app_id();
        assert!(clients.online(role, w.window));
        assert!(hosts(&clients).iter().all(|h| h.binding.is_none()));
        clients.observe_windows(&[w]);
        let inventory = hosts(&clients);
        assert_eq!(inventory.len(), Role::ALL.len());
        let bound = inventory.iter().find(|h| h.role == role).unwrap();
        assert_eq!(bound.binding.as_ref().unwrap().pid, process.pid);
        assert_eq!(bound.program, Role::Home.program());
        assert_eq!(bound.app_id, role.app_id());
        clients.retire(role);
        assert!(hosts(&clients).iter().all(|h| h.binding.is_none()));
        Ok(())
    }
}
