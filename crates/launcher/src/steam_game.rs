//! Steam's outer client and launch helpers keep their original process group.
//! The final Bubblewrap invocation takes a separate leaf before it starts the game.
mod proof;
mod wrapper;

use self::wrapper::{game_invocation, install_script, Peer, Permit, BROKER, BWRAP, WRAPPER_MODE};
use crate::{
    app_id,
    cgroup::{freezer::GameFreezer, OwnedScope},
    process::{self, Process, ProcessIdentity, GAME_TOKEN, STEAM_TOKEN},
    read_bounded,
    steam::{game_app_matches, main_candidate, owns_client, SteamProcess, SteamSettings},
};
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs::{self, Permissions},
    io,
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use tempfile::TempDir;
use uuid::Uuid;
use wdeck_input::Gamepad;

pub(crate) use proof::{FileIdentity, PrivateNode, SteamFreezeProof};
pub use wrapper::game_bwrap;

const MAX_RESERVATIONS: usize = 12;
const RESERVATION_TIMEOUT: Duration = Duration::from_secs(45);
const REAP_INTERVAL_MS: i32 = 1000;

pub struct SteamRun {
    pub app_id: String,
    pub run_id: Uuid,
    pub pad: Arc<Gamepad>,
    /// Exact PIDs + birth times whose own mount namespace exposes the private node.
    pub members: Vec<ProcessIdentity>,
    /// The independent cgroup proof can change while a private pad remains usable.
    pub can_freeze: bool,
    /// Exclusive until the previous holder has thawed and released its claim.
    pub freezer: Option<GameFreezer>,
}

pub(super) struct SteamGameBroker {
    directory: Arc<TempDir>,
    registry: Arc<Registry>,
    // Closing this end wakes the worker even when no game is active.
    _keepalive: UnixStream,
}

impl SteamGameBroker {
    pub(super) fn start(settings: SteamSettings, token: String) -> io::Result<Self> {
        let directory = Arc::new(
            tempfile::Builder::new()
                .prefix("wdeck-steam-")
                .permissions(Permissions::from_mode(0o700))
                .tempdir_in("/tmp")?,
        );
        let executable = std::env::current_exe()?;
        install_script(&directory.path().join("bwrap"), &executable)?;
        let wrapper = Executable::open(&executable)?;
        let bwrap = Executable::open(Path::new(BWRAP)).ok();
        let socket = directory.path().join("games.sock");
        let listener = UnixListener::bind(&socket)?;
        fs::set_permissions(socket, Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        let (keepalive, stop) = UnixStream::pair()?;
        let registry = Arc::new(Registry::default());
        let worker = BrokerWorker {
            listener,
            stop,
            _directory: Arc::clone(&directory),
            registry: Arc::clone(&registry),
            settings,
            token,
            wrapper,
            bwrap,
        };
        thread::Builder::new()
            .name("wdeck-steam-games".into())
            .spawn(move || worker.serve())?;
        Ok(Self {
            directory,
            registry,
            _keepalive: keepalive,
        })
    }

    pub(super) fn configure(&self, cmd: &mut Command) {
        cmd.env("PRESSURE_VESSEL_BWRAP", self.directory.path().join("bwrap"))
            .env(BROKER, self.directory.path().join("games.sock"));
    }

    pub(super) fn has_runs(&self) -> bool {
        !self.registry.runs.lock().unwrap().is_empty()
    }

    pub(super) fn runs(
        &self,
        client: ProcessIdentity,
        processes: &BTreeMap<u32, Process>,
        reported: &[SteamProcess],
    ) -> Vec<SteamRun> {
        let runs = self.registry.snapshot();
        if runs.is_empty() {
            return Vec::new();
        }
        let known = reported
            .iter()
            .filter_map(|p| {
                Some((
                    p.evidence.identity.pid,
                    (p.evidence.identity, p.app_id.as_deref()?),
                ))
            })
            .collect::<BTreeMap<_, _>>();
        runs.into_iter()
            .filter_map(|run| {
                let mut proof = run.sample(processes, client)?;
                proof
                    .private_members
                    .retain(|id| known.get(&id.pid) == Some(&(*id, run.app.as_str())));
                if proof.private_members.is_empty() {
                    return None;
                }
                let pad = {
                    let mut state = run.state.lock().unwrap();
                    let pad = state.pad.as_ref()?.clone();
                    state.confirmed = true;
                    pad
                };
                if !self.registry.unique(&run) {
                    return None;
                }
                let safe_scope = run
                    .scope
                    .as_ref()
                    .filter(|scope| proof.freezer_members(scope, run.id).is_some());
                if !self.registry.unique(&run) {
                    return None;
                }
                let freezer = safe_scope.and_then(|scope| {
                    GameFreezer::claim_steam(
                        Arc::clone(scope),
                        SteamFreezeProof::new(&run, &self.registry),
                    )
                });
                Some(SteamRun {
                    app_id: run.app.clone(),
                    run_id: run.id,
                    pad,
                    members: proof.private_members,
                    can_freeze: safe_scope.is_some(),
                    freezer,
                })
            })
            .collect()
    }
}

#[derive(Default)]
struct Registry {
    runs: Mutex<Vec<Arc<Reservation>>>,
}

impl Registry {
    fn snapshot(&self) -> Vec<Arc<Reservation>> {
        self.runs.lock().unwrap().clone()
    }

    fn unique(&self, run: &Reservation) -> bool {
        let runs = self.runs.lock().unwrap();
        let mut matching = runs.iter().filter(|other| other.app == run.app);
        matching.next().is_some_and(|found| found.id == run.id) && matching.next().is_none()
    }

    fn remove(&self, id: Uuid) {
        self.runs.lock().unwrap().retain(|run| run.id != id);
    }

    fn reap(&self) {
        for run in self.snapshot() {
            let exited = process::exited(run.wrapper);
            let mut state = run.state.lock().unwrap();
            if exited || (!state.confirmed && run.created.elapsed() >= RESERVATION_TIMEOUT) {
                // Keep the scope available for recovery while it is occupied.
                // Never offer the same output for a subsequent launch.
                state.pad.take();
            }
            let unused = state.pad.is_none();
            drop(state);
            if unused
                && run
                    .scope
                    .as_ref()
                    .is_none_or(|scope| !scope.still_owned() || scope.remove_if_empty())
            {
                self.remove(run.id);
            }
        }
    }
}

struct Reservation {
    id: Uuid,
    app: String,
    wrapper: ProcessIdentity,
    owner: SteamOwner,
    scope: Option<Arc<OwnedScope>>,
    state: Mutex<ReservationState>,
    node: PrivateNode,
    created: Instant,
}

impl Reservation {
    fn has_pad(&self) -> bool {
        self.state.lock().unwrap().pad.is_some()
    }
}

struct ReservationState {
    pad: Option<Arc<Gamepad>>,
    confirmed: bool,
}

#[derive(Clone)]
struct Executable {
    device: u64,
    inode: u64,
}

impl Executable {
    fn open(path: &Path) -> io::Result<Self> {
        let meta = fs::metadata(path)?;
        Ok(Self {
            device: meta.dev(),
            inode: meta.ino(),
        })
    }

    fn is_process(&self, process: &Process) -> bool {
        Self::open(&PathBuf::from(format!(
            "/proc/{}/exe",
            process.identity.pid
        )))
        .is_ok_and(|actual| self.device == actual.device && self.inode == actual.inode)
            && process::same_process(process.identity)
    }
}

struct SteamOwner {
    client: ProcessIdentity,
    settings: SteamSettings,
    token: String,
    bwrap: Executable,
}

impl SteamOwner {
    fn still_owned(&self, processes: &BTreeMap<u32, Process>) -> bool {
        let mut found_owner = false;
        for process in processes.values().filter(|process| main_candidate(process)) {
            if process.identity == self.client {
                found_owner = owns_client(&self.settings, &self.token, process);
            } else if !control_process(&self.settings, &self.token, process) {
                return false;
            }
        }
        found_owner
    }
}

fn control_process(settings: &SteamSettings, token: &str, process: &Process) -> bool {
    process.ppid == std::process::id()
        && process.has_args(&["-ifrunning"])
        && owns_client(settings, token, process)
}

struct BrokerWorker {
    listener: UnixListener,
    stop: UnixStream,
    _directory: Arc<TempDir>,
    registry: Arc<Registry>,
    settings: SteamSettings,
    token: String,
    wrapper: Executable,
    bwrap: Option<Executable>,
}

impl BrokerWorker {
    fn serve(self) {
        let mut fds = [
            libc::pollfd {
                fd: self.stop.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: self.listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        loop {
            let timeout = if self.registry.runs.lock().unwrap().is_empty() {
                -1
            } else {
                REAP_INTERVAL_MS
            };
            let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
            if ready < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if fds[0].revents != 0
                || fds[1].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
            {
                break;
            }
            self.registry.reap();
            if fds[1].revents & libc::POLLIN != 0 {
                if let Ok((mut stream, _)) = self.listener.accept() {
                    if let Some((run, permit)) = self.allocate(&stream) {
                        let id = run.id;
                        self.registry.runs.lock().unwrap().push(Arc::new(run));
                        if permit.send(&mut stream).is_err() {
                            self.registry.remove(id);
                        }
                    }
                }
            }
        }
        // The session's freezer guards own their thaw recovery independently.
        self.registry.runs.lock().unwrap().clear();
    }

    fn allocate(&self, stream: &UnixStream) -> Option<(Reservation, Permit)> {
        if self.registry.runs.lock().unwrap().len() >= MAX_RESERVATIONS {
            return None;
        }
        let bwrap = self.bwrap.as_ref()?.clone();
        let peer = Peer::inspect(stream)?;
        let connection = process::info(peer.pid)?;
        if !self.wrapper.is_process(&connection) || !wrapper_arguments(peer.pid) {
            return None;
        }
        let env = process::environment(&connection)?;
        let app = env.get("SteamAppId")?;
        app_id(app).ok()?;
        if !env.matches("STEAM_COMPAT_APP_ID", app)
            || !game_app_matches(&env, app)
            || !env.matches(STEAM_TOKEN, &self.token)
            || env.get(GAME_TOKEN).is_some()
        {
            return None;
        }
        let processes = process::snapshot().ok()?;
        let wrapper = processes.get(&peer.pid)?;
        if wrapper.identity != connection.identity || wrapper.dead() {
            return None;
        }
        let client = processes.values().find(|process| {
            main_candidate(process)
                && !control_process(&self.settings, &self.token, process)
                && process::is_descendant(&processes, wrapper, process.identity)
        })?;
        let owner = SteamOwner {
            client: client.identity,
            settings: self.settings.clone(),
            token: self.token.clone(),
            bwrap,
        };
        if !owner.still_owned(&processes) {
            return None;
        }
        let id = Uuid::new_v4();
        let scope = OwnedScope::create_steam(id).map(Arc::new);
        let pad = Gamepad::create().ok()?;
        let node = PrivateNode::capture(pad.node())?;
        if !peer.connected(stream)
            || !self.wrapper.is_process(wrapper)
            || !process::same_process(owner.client)
        {
            return None;
        }
        let permit = Permit {
            id,
            node: pad.node().into(),
            device_identity: node.identity(),
            scope_procs: scope.as_ref().and_then(|scope| scope.member_file()),
        };
        Some((
            Reservation {
                id,
                app: app.into(),
                wrapper: wrapper.identity,
                owner,
                scope,
                state: Mutex::new(ReservationState {
                    pad: Some(pad),
                    confirmed: false,
                }),
                node,
                created: Instant::now(),
            },
            permit,
        ))
    }
}

fn wrapper_arguments(pid: u32) -> bool {
    let path = PathBuf::from(format!("/proc/{pid}/cmdline"));
    let Ok(cmdline) = read_bounded(&path, 64 * 1024) else {
        return false;
    };
    let mut args = cmdline.split(|&byte| byte == 0).map(OsStr::from_bytes);
    args.nth(1).is_some_and(|mode| mode == WRAPPER_MODE)
        && game_invocation(&args.take(3).collect::<Vec<_>>()).is_some()
}
