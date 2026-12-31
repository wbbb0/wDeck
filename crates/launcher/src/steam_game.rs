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
    steam::{
        game_app_matches, main_candidate, owns_control, NativeSession, SteamChildren, SteamProcess,
        SteamSettings,
    },
    EndDelivery, LauncherError, Result,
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
    pub(super) fn start_with_native(
        settings: SteamSettings,
        token: String,
        native: Option<NativeSession>,
        children: SteamChildren,
    ) -> io::Result<Self> {
        let location = if native.is_some() {
            native_runtime_dir()?
        } else {
            PathBuf::from("/tmp")
        };
        let directory = Arc::new(
            tempfile::Builder::new()
                .prefix("wdeck-steam-")
                .permissions(Permissions::from_mode(0o700))
                .tempdir_in(location)?,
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
            native,
            children,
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

    pub(super) fn terminate(
        &self,
        client: ProcessIdentity,
        app: &str,
        id: Uuid,
        deadline: Instant,
        authorize: impl FnOnce() -> bool,
    ) -> Result<EndDelivery> {
        let run = Registry::only_app(&self.registry.runs.lock().unwrap(), app)
            .filter(|run| run.id == id && run.owner.client == client)
            .cloned()
            .ok_or(LauncherError::ProcessUnavailable)?;
        let scope = run
            .scope
            .as_deref()
            .ok_or(LauncherError::CgroupUnavailable)?;
        let processes = process::snapshot()?;
        let proof = run
            .sample(&processes, client)
            .ok_or(LauncherError::ProcessUnavailable)?;
        let (group, members) = proof
            .exclusive_leaf(scope, id)
            .ok_or(LauncherError::ProcessUnavailable)?;
        let targets = process::pin_termination_targets(
            &group,
            run.wrapper,
            &processes,
            members.iter().copied(),
        )?;

        let fresh = process::snapshot()?;
        let proof = run
            .sample(&fresh, client)
            .ok_or(LauncherError::ProcessUnavailable)?;
        let (current_group, current) = proof
            .exclusive_leaf(scope, id)
            .ok_or(LauncherError::ProcessUnavailable)?;
        let fingerprint = |p: &&Process| (p.identity, p.ppid, p.pgrp);
        if group != current_group
            || !members
                .iter()
                .map(fingerprint)
                .eq(current.iter().map(fingerprint))
        {
            return Err(LauncherError::ProcessUnavailable);
        }

        // Keep the same reservation exclusive while delivering to its pinned
        // members. An unrelated Steam launch can have the same app ID.
        let runs = self.registry.runs.lock().unwrap();
        let state = run.state.lock().unwrap();
        if !Registry::only_app(&runs, app).is_some_and(|r| Arc::ptr_eq(r, &run))
            || !state.confirmed
            || state.pad.is_none()
            || !process::same_process(client)
        {
            return Err(LauncherError::ProcessUnavailable);
        }
        let _thawed = scope.lock_thawed()?;
        if !authorize() {
            return Err(LauncherError::ProcessUnavailable);
        }
        process::deliver_termination(&group, targets, deadline)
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
        Self::only_app(&runs, &run.app).is_some_and(|found| std::ptr::eq(found.as_ref(), run))
    }

    fn only_app<'a>(runs: &'a [Arc<Reservation>], app: &str) -> Option<&'a Arc<Reservation>> {
        let mut matching = runs.iter().filter(|run| run.app == app);
        let run = matching.next()?;
        matching.next().is_none().then_some(run)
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

fn native_runtime_dir() -> io::Result<PathBuf> {
    let requested = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or(io::ErrorKind::InvalidInput)?;
    let path = requested.canonicalize()?;
    let metadata = path.metadata()?;
    use std::os::unix::fs::MetadataExt;
    if path != requested
        || !metadata.is_dir()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.permissions().mode() & 0o077 != 0
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(path)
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
    native: Option<NativeSession>,
    children: SteamChildren,
    bwrap: Executable,
}

impl SteamOwner {
    fn game_ancestry(&self, processes: &BTreeMap<u32, Process>, member: &Process) -> bool {
        if let Some(native) = &self.native {
            return native.game_ancestry(
                processes,
                member,
                self.client,
                &self.settings,
                &self.token,
            );
        }
        process::is_descendant(processes, member, self.client)
    }

    fn still_owned(&self, processes: &BTreeMap<u32, Process>) -> bool {
        if self
            .native
            .as_ref()
            .is_some_and(|native| !native.root_is_current())
        {
            return false;
        }
        let mut found_owner = false;
        for process in processes.values().filter(|process| main_candidate(process)) {
            if process.identity == self.client {
                found_owner = if let Some(native) = &self.native {
                    native.owns_client(&self.settings, &self.token, process)
                } else {
                    self.children
                        .owns_armada(&self.settings, &self.token, process)
                };
            } else {
                let startup_helper = self.native.as_ref().is_some_and(|native| {
                    native.startup_helper(processes, &self.settings, &self.token, process)
                });
                if !startup_helper
                    && !control_process(
                        processes,
                        &self.settings,
                        &self.token,
                        self.native.as_ref(),
                        &self.children,
                        process,
                    )
                {
                    return false;
                }
            }
        }
        found_owner
    }
}

#[cfg(test)]
pub(crate) fn fixture_owner(
    client: ProcessIdentity,
    settings: SteamSettings,
    token: String,
    children: SteamChildren,
) -> impl Fn(&BTreeMap<u32, Process>) -> bool {
    let owner = SteamOwner {
        client,
        settings,
        token,
        children,
        native: None,
        bwrap: Executable::open(Path::new("/bin/sh")).unwrap(),
    };
    move |processes| owner.still_owned(processes)
}

fn control_process(
    processes: &BTreeMap<u32, Process>,
    settings: &SteamSettings,
    token: &str,
    native: Option<&NativeSession>,
    children: &SteamChildren,
    process: &Process,
) -> bool {
    if let Some(native) = native {
        return native.control_process(processes, settings, token, process);
    }
    children.is_control(process) && owns_control(settings, token, process)
}

struct BrokerWorker {
    listener: UnixListener,
    stop: UnixStream,
    _directory: Arc<TempDir>,
    registry: Arc<Registry>,
    settings: SteamSettings,
    token: String,
    native: Option<NativeSession>,
    children: SteamChildren,
    wrapper: Executable,
    bwrap: Option<Executable>,
}

enum Grant {
    Bootstrap,
    Game(Arc<Reservation>, Permit),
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
                    match self.allocate(&stream) {
                        Some(Grant::Bootstrap) => {
                            let _ = stream.set_write_timeout(Some(Duration::from_millis(100)));
                            let _ =
                                std::io::Write::write_all(&mut stream, wrapper::BOOTSTRAP_REPLY);
                        }
                        Some(Grant::Game(run, permit)) => {
                            let id = run.id;
                            self.registry.runs.lock().unwrap().push(run);
                            if permit.send(&mut stream).is_err() {
                                self.registry.remove(id);
                            }
                        }
                        None => {}
                    }
                }
            }
        }
        // The session's freezer guards own their thaw recovery independently.
        self.registry.runs.lock().unwrap().clear();
    }

    fn allocate(&self, stream: &UnixStream) -> Option<Grant> {
        let bwrap = self.bwrap.as_ref()?.clone();
        let peer = Peer::inspect(stream)?;
        let connection = process::info(peer.pid)?;
        if !self.wrapper.is_process(&connection) || !wrapper_arguments(peer.pid) {
            return None;
        }
        let env = process::environment(&connection)?;
        let app = match env.get("SteamAppId") {
            Some(app) => app,
            None => {
                let native = self.native.as_ref()?;
                if env.get("SteamGameId").is_some()
                    || env.get("STEAM_COMPAT_APP_ID").is_some()
                    || env.get(GAME_TOKEN).is_some()
                    || env.get(wrapper::SCOPE_TOKEN).is_some()
                    || !native.root_is_current()
                    || !bootstrap_command(connection.identity.pid, native.root.path())
                {
                    return None;
                }
                let processes = process::snapshot().ok()?;
                if !native.bootstrap_peer(&processes, &connection, &self.settings, &self.token)
                    || !peer.connected(stream)
                    || !self.wrapper.is_process(&connection)
                {
                    return None;
                }
                return Some(Grant::Bootstrap);
            }
        };
        if self.registry.runs.lock().unwrap().len() >= MAX_RESERVATIONS {
            return None;
        }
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
                && !control_process(
                    &processes,
                    &self.settings,
                    &self.token,
                    self.native.as_ref(),
                    &self.children,
                    process,
                )
                && if let Some(native) = &self.native {
                    native.game_ancestry(
                        &processes,
                        wrapper,
                        process.identity,
                        &self.settings,
                        &self.token,
                    )
                } else {
                    process::is_descendant(&processes, wrapper, process.identity)
                }
        })?;
        let owner = SteamOwner {
            client: client.identity,
            settings: self.settings.clone(),
            token: self.token.clone(),
            native: self.native.clone(),
            children: self.children.clone(),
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
        Some(Grant::Game(
            Arc::new(Reservation {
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
            }),
            permit,
        ))
    }
}

fn bootstrap_command(pid: u32, root: &Path) -> bool {
    let path = PathBuf::from(format!("/proc/{pid}/cmdline"));
    let Ok(bytes) = read_bounded(&path, 64 * 1024) else {
        return false;
    };
    bootstrap_argv(&bytes, root)
}

fn bootstrap_argv(bytes: &[u8], root: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let mut args = bytes.split(|byte| *byte == 0).skip(2);
    if args.next() != Some(b"--args")
        || args.next().is_none()
        || !args
            .next()
            .is_some_and(|path| Path::new(std::ffi::OsStr::from_bytes(path)).ends_with("pv-adverb"))
    {
        return false;
    }
    if !args.any(|arg| arg == b"--") {
        return false;
    }
    args.next().is_some_and(|arg| {
        let path = Path::new(std::ffi::OsStr::from_bytes(arg));
        path.is_absolute()
            && path
                .canonicalize()
                .is_ok_and(|target| target == root.join("steamrt64/steam"))
    })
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn only_the_installed_client_or_its_alias_can_enter_the_bootstrap() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("Steam");
        let steam = root.join("steamrt64/steam");
        fs::create_dir_all(steam.parent().unwrap()).unwrap();
        fs::write(&steam, b"fixture").unwrap();
        let alias = home.path().join("alias");
        symlink(&root, &alias).unwrap();
        let parse = |target: &Path| {
            let mut argv = b"wdeck-session\0--steam-game-bwrap\0--args\x0027\0/run/pressure-vessel/pv-adverb\0--\0".to_vec();
            argv.extend_from_slice(target.as_os_str().as_bytes());
            argv.push(0);
            bootstrap_argv(&argv, &root)
        };
        assert!(parse(&steam));
        assert!(parse(&alias.join("steamrt64/steam")));
        assert!(!parse(&root.join("other/steam")));
        assert!(!parse(Path::new("steamrt64/steam")));
        assert!(!bootstrap_argv(
            b"wdeck-session\0--steam-game-bwrap\0--version\0",
            &root
        ));
    }
}
