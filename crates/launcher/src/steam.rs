use crate::{
    app_id,
    catalogue::{default_steam_root, scan_manifests, SteamLibrary},
    game::{executable, sanitize_environment},
    process::{
        self, Environment, Process, ProcessEvidence, ProcessIdentity, ProcessMatch, GAME_TOKEN,
        STEAM_TOKEN,
    },
    LauncherError, Result,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};
use uuid::Uuid;
use wdeck_proxy::{Route, Scope, Settings as ProxySettings};

const START_TIMEOUT: Duration = Duration::from_secs(180);
pub const STEAM_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(60);
const IDLE_LOG_WINDOW: Duration = Duration::from_secs(5);

#[cfg(target_os = "linux")]
use crate::steam_game::{SteamGameBroker, SteamRun};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SteamSettings {
    pub steam_root: PathBuf,
    pub wrapper: PathBuf,
    pub display: String,
}

impl SteamSettings {
    pub fn armada(steam_root: PathBuf, display: String) -> Self {
        Self {
            steam_root,
            wrapper: PathBuf::from("/usr/libexec/armada/launch-steam"),
            display,
        }
    }

    pub fn for_current_session() -> Result<Self> {
        let root = default_steam_root().ok_or(LauncherError::SteamUnavailable)?;
        let display = std::env::var("DISPLAY").map_err(|_| LauncherError::SteamUnavailable)?;
        Ok(Self::armada(root, display))
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SteamStatus {
    Stopped,
    Starting,
    Ready { client: ProcessIdentity },
    External,
    Stopping,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SteamShutdown {
    Requested,
    Waiting,
    Complete,
    TimedOut,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SteamAppRun {
    pub app_id: String,
    pub client: ProcessIdentity,
    pub request: ProcessIdentity,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SteamProcess {
    pub evidence: ProcessEvidence,
    pub app_id: Option<String>,
    pub game_id: Option<String>,
}

// On Armada the wrapper execs the main Steam binary even for -ifrunning.
// Keep the actual child and its birth identity until reaped. Arguments or
// inherited environment alone must never excuse another Steam instance.
struct ControlRequest {
    child: Child,
    identity: Option<ProcessIdentity>,
}

pub struct SteamClient {
    settings: SteamSettings,
    root_identity: (u64, u64),
    token: String,
    bootstrap: Option<Child>,
    started: Option<Instant>,
    restart_requested: Option<Instant>,
    relaunched: u8,
    helpers: Vec<ControlRequest>,
    stopping: Option<Instant>,
    #[cfg(target_os = "linux")]
    game_broker: Option<SteamGameBroker>,
}

impl SteamClient {
    pub fn new(mut settings: SteamSettings) -> Result<Self> {
        settings.steam_root = settings
            .steam_root
            .canonicalize()
            .map_err(|_| LauncherError::SteamUnavailable)?;
        if !settings.steam_root.join("steamapps").is_dir() || !valid_display(&settings.display) {
            return Err(LauncherError::SteamUnavailable);
        }
        settings.wrapper =
            executable(&settings.wrapper).map_err(|_| LauncherError::SteamUnavailable)?;
        Ok(Self {
            root_identity: steam_root_identity(&settings.steam_root)?,
            settings,
            token: Uuid::new_v4().to_string(),
            bootstrap: None,
            started: None,
            restart_requested: None,
            relaunched: 0,
            helpers: Vec::new(),
            stopping: None,
            #[cfg(target_os = "linux")]
            game_broker: None,
        })
    }

    pub fn status(&mut self) -> Result<SteamStatus> {
        self.status_with(process::snapshot)
    }

    fn status_with(
        &mut self,
        mut snapshot: impl FnMut() -> Result<BTreeMap<u32, Process>>,
    ) -> Result<SteamStatus> {
        self.reap_helpers();
        let (processes, state) = self.census_with(&mut snapshot)?;
        match state {
            SteamStatus::External | SteamStatus::Ready { .. } | SteamStatus::Stopping => {
                self.restart_requested = None;
                self.started = None;
                return Ok(state);
            }
            SteamStatus::Starting | SteamStatus::Stopped => {}
        }
        let bootstrap_status = self.reap_bootstrap()?;
        // Only the actual child's exit status requests a restart. Helpers can
        // outlive it briefly. Retain the intent until they drain, never grant
        // another instance control and never run an old intent indefinitely.
        if bootstrap_status.is_some_and(|status| status.code() == Some(42)) {
            if self.relaunched >= 2 {
                return Err(LauncherError::SteamNotReady);
            }
            self.restart_requested = Some(Instant::now());
        }
        if let Some(since) = self.restart_requested {
            if since.elapsed() >= STEAM_SHUTDOWN_TIMEOUT {
                self.restart_requested = None;
                return Err(LauncherError::SteamNotReady);
            }
            if self.has_steam_helpers(&processes) {
                return Ok(SteamStatus::Starting);
            }
            let (fresh, state) = self.census_with(snapshot)?;
            if state != SteamStatus::Stopped {
                self.restart_requested = None;
                return Ok(state);
            }
            if self.has_steam_helpers(&fresh) {
                return Ok(SteamStatus::Starting);
            }
            self.restart_requested = None;
            self.relaunched += 1;
            self.bootstrap = Some(self.spawn_control(&[])?);
            self.started = Some(Instant::now());
            return Ok(SteamStatus::Starting);
        }
        if self
            .started
            .is_some_and(|started| started.elapsed() >= START_TIMEOUT)
        {
            // A verified native updater can spend minutes downloading. The
            // deadline on a queued game or install request is independent.
            if self.starting_tree(&processes) {
                self.started = Some(Instant::now());
                return Ok(SteamStatus::Starting);
            }
            self.started = None;
            if self.bootstrap.is_some() {
                return Err(LauncherError::SteamNotReady);
            }
        }
        if self.bootstrap.is_some() || self.has_steam_helpers(&processes) {
            return Ok(SteamStatus::Starting);
        }
        self.started = None;
        Ok(SteamStatus::Stopped)
    }

    pub fn start(&mut self) -> Result<SteamStatus> {
        match self.status()? {
            SteamStatus::External => Err(LauncherError::SteamExternalClient),
            SteamStatus::Stopped => {
                // Check again immediately before invoking a wrapper that may hand off to an
                // existing client. Any remaining Steam helpers also make the instance ambiguous.
                let (processes, state) = self.census()?;
                if state != SteamStatus::Stopped || self.has_steam_helpers(&processes) {
                    return Err(LauncherError::SteamExternalClient);
                }
                self.root_identity = steam_root_identity(&self.settings.steam_root)?;
                self.token = Uuid::new_v4().to_string();
                self.relaunched = 0;
                #[cfg(target_os = "linux")]
                {
                    self.game_broker = None;
                    if std::env::var_os("WDECK_MANAGED").as_deref()
                        == Some(std::ffi::OsStr::new("1"))
                    {
                        self.game_broker = Some(
                            SteamGameBroker::start(self.settings.clone(), self.token.clone())
                                .map_err(|_| LauncherError::ControllerIsolation)?,
                        );
                    }
                }
                self.bootstrap = Some(self.spawn_control(&[])?);
                self.started = Some(Instant::now());
                Ok(SteamStatus::Starting)
            }
            state => Ok(state),
        }
    }

    pub fn manage(&mut self) -> Result<SteamStatus> {
        let state = self.start()?;
        if let SteamStatus::Ready { client } = state {
            self.send(client, &["-ifrunning", "steam://open/library"])?;
        }
        Ok(state)
    }

    pub fn open_library_before(
        &mut self,
        client: ProcessIdentity,
        deadline: Instant,
    ) -> Result<()> {
        self.send_before(
            client,
            &["-ifrunning", "steam://open/library"],
            Some(deadline),
        )?;
        Ok(())
    }

    pub fn install_in_client(
        &mut self,
        id: u32,
        root: &Path,
        client: ProcessIdentity,
        deadline: Instant,
        check: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let id = app_id(&id.to_string())?;
        if root != self.settings.steam_root || steam_root_identity(root)? != self.root_identity {
            return Err(LauncherError::SteamActivityUnknown);
        }
        let root_identity = self.root_identity;
        self.send_checked(
            client,
            &["-ifrunning", &format!("steam://install/{id}")],
            Some(deadline),
            || {
                check()?;
                if steam_root_identity(root)? != root_identity {
                    return Err(LauncherError::SteamActivityUnknown);
                }
                if process::inspect_process(client.pid).ok() != Some(client) {
                    return Err(LauncherError::SteamExternalClient);
                }
                Ok(())
            },
        )?;
        Ok(())
    }

    pub fn open_app(&mut self, id: &str) -> Result<SteamAppRun> {
        self.open_app_before(id, Instant::now() + START_TIMEOUT)
    }
    pub fn open_app_before(&mut self, id: &str, deadline: Instant) -> Result<SteamAppRun> {
        let id = app_id(id)?.to_string();
        let client = self.ready()?;
        let uri = format!("steam://rungameid/{id}");
        let request = self.send_before(client, &["-ifrunning", &uri], Some(deadline))?;
        Ok(SteamAppRun {
            app_id: id,
            client,
            request,
        })
    }

    pub fn show_install(&mut self, id: &str) -> Result<()> {
        self.show_install_before(id, Instant::now() + START_TIMEOUT)
    }
    pub fn show_install_before(&mut self, id: &str, deadline: Instant) -> Result<()> {
        let id = app_id(id)?;
        let client = self.ready()?;
        self.send_before(
            client,
            &["-ifrunning", &format!("steam://install/{id}")],
            Some(deadline),
        )?;
        Ok(())
    }

    /// Includes games started from the managed Steam window. Consumers also check window
    /// provenance before applying any per-install routing or settings.
    pub fn game_processes(&self, id: &str) -> Result<Vec<SteamProcess>> {
        let id = app_id(id)?.to_string();
        let (processes, state) = self.census()?;
        let owner = Self::owner_from(state)?;
        Ok(processes
            .values()
            .filter_map(|process| {
                self.app_process(&processes, owner, process)
                    .filter(|evidence| evidence.app_id.as_deref() == Some(&id))
            })
            .collect())
    }

    /// One /proc snapshot for the managed Steam client, its UI helpers, and its games.
    /// The compositor still decides which of these PIDs actually owns a window.
    pub fn owned_processes(&self) -> Result<Vec<SteamProcess>> {
        let (processes, state) = self.census()?;
        self.owned_in(&processes, &state)
    }

    fn owned_in(
        &self,
        processes: &BTreeMap<u32, Process>,
        state: &SteamStatus,
    ) -> Result<Vec<SteamProcess>> {
        let owner = if *state == SteamStatus::Stopping {
            processes
                .values()
                .find(|process| main_candidate(process))
                .map(|process| process.identity)
                .ok_or(LauncherError::SteamNotReady)?
        } else {
            Self::owner_from(state.clone())?
        };
        Ok(processes
            .values()
            .filter_map(|process| {
                if process.dead() || process.identity.start_ticks < owner.start_ticks {
                    return None;
                }
                if process.identity == owner
                    || steam_helper(process)
                        && (process::is_descendant(processes, process, owner)
                            || process::environment(process)
                                .is_some_and(|env| env.matches(STEAM_TOKEN, &self.token)))
                {
                    Some(SteamProcess {
                        evidence: process.evidence(ProcessMatch::SteamClient),
                        app_id: None,
                        game_id: None,
                    })
                } else {
                    self.app_process(processes, owner, process)
                }
            })
            .collect())
    }

    /// Game windows eligible for per-instance input and pause, sampled by the run worker.
    #[cfg(target_os = "linux")]
    pub fn isolated_runs(&mut self) -> Vec<SteamRun> {
        if !self
            .game_broker
            .as_ref()
            .is_some_and(SteamGameBroker::has_runs)
        {
            return Vec::new();
        }
        self.owned_processes_with_runs()
            .map(|(_, runs)| runs)
            .unwrap_or_default()
    }

    /// Publish Steam window ownership and per-run authorities from the same procfs census.
    #[cfg(target_os = "linux")]
    pub fn owned_processes_with_runs(&mut self) -> Result<(Vec<SteamProcess>, Vec<SteamRun>)> {
        let (processes, state) = self.census()?;
        let rows = self.owned_in(&processes, &state)?;
        let runs = match (&self.game_broker, state) {
            (Some(broker), SteamStatus::Ready { client }) => broker.runs(client, &processes, &rows),
            _ => Vec::new(),
        };
        Ok((rows, runs))
    }

    pub fn identify_app_process(&self, identity: ProcessIdentity) -> Result<Option<SteamProcess>> {
        let (processes, state) = self.census()?;
        let owner = Self::owner_from(state)?;
        Ok(processes
            .get(&identity.pid)
            .filter(|process| process.identity == identity)
            .and_then(|process| self.app_process(&processes, owner, process)))
    }

    pub fn processes_for_launch(&self, launch: &SteamAppRun) -> Result<Vec<SteamProcess>> {
        let (processes, state) = self.census()?;
        let owner = Self::owner_from(state)?;
        if launch.client != owner {
            return Err(LauncherError::SteamExternalClient);
        }
        Ok(processes
            .values()
            .filter(|process| process.identity.start_ticks >= launch.request.start_ticks)
            .filter_map(|process| self.app_process(&processes, owner, process))
            .filter(|process| process.app_id.as_deref() == Some(&launch.app_id))
            .collect())
    }

    /// Additional activity known by the session core (such as an active routed Steam game)
    /// keeps the instance running even when the local manifest or process evidence is incomplete.
    pub fn shutdown(&mut self, active_game_known_to_session: bool) -> Result<SteamShutdown> {
        self.shutdown_checked(active_game_known_to_session, || Ok(()))
    }

    /// Allow the session to veto shutdown after the final ownership check.
    /// A rejected request must not enter the stopping state.
    pub fn shutdown_checked(
        &mut self,
        active_game_known_to_session: bool,
        check: impl FnOnce() -> Result<()>,
    ) -> Result<SteamShutdown> {
        if self.stopping.is_some() {
            return self.poll_shutdown();
        }
        let state = self.status()?;
        let SteamStatus::Ready { client } = state else {
            return match state {
                SteamStatus::Stopped => Ok(SteamShutdown::Complete),
                SteamStatus::External => Err(LauncherError::SteamExternalClient),
                _ => Err(LauncherError::SteamNotReady),
            };
        };
        if active_game_known_to_session {
            return Err(LauncherError::SteamActiveGame);
        }
        let (processes, state) = self.census()?;
        if Self::owner_from(state)? != client {
            return Err(LauncherError::SteamExternalClient);
        }
        if processes
            .values()
            .any(|process| self.app_process(&processes, client, process).is_some())
        {
            return Err(LauncherError::SteamActiveGame);
        }
        verify_idle(&self.settings.steam_root)?;
        self.send_checked(client, &["-ifrunning", "-shutdown"], None, check)?;
        self.stopping = Some(Instant::now());
        Ok(SteamShutdown::Requested)
    }

    pub fn poll_shutdown(&mut self) -> Result<SteamShutdown> {
        self.poll_shutdown_with(process::snapshot)
    }

    fn poll_shutdown_with(
        &mut self,
        snapshot: impl FnMut() -> Result<BTreeMap<u32, Process>>,
    ) -> Result<SteamShutdown> {
        self.reap_helpers();
        let _ = self.reap_bootstrap()?;
        let Some(since) = self.stopping else {
            return if self.status()? == SteamStatus::Stopped {
                Ok(SteamShutdown::Complete)
            } else {
                Err(LauncherError::SteamNotReady)
            };
        };
        let (processes, state) = self.census_with(snapshot)?;
        if state == SteamStatus::External {
            self.stopping = None;
            return Err(LauncherError::SteamExternalClient);
        }
        if !processes.values().any(main_candidate)
            && !self.has_steam_helpers(&processes)
            && self.bootstrap.is_none()
        {
            self.stopping = None;
            self.started = None;
            return Ok(SteamShutdown::Complete);
        }
        if since.elapsed() >= STEAM_SHUTDOWN_TIMEOUT {
            self.stopping = None;
            return Ok(SteamShutdown::TimedOut);
        }
        Ok(SteamShutdown::Waiting)
    }

    fn ready(&mut self) -> Result<ProcessIdentity> {
        match self.status()? {
            SteamStatus::Ready { client } => Ok(client),
            SteamStatus::External => Err(LauncherError::SteamExternalClient),
            _ => Err(LauncherError::SteamNotReady),
        }
    }

    fn census(&self) -> Result<(BTreeMap<u32, Process>, SteamStatus)> {
        self.census_with(process::snapshot)
    }

    fn census_with(
        &self,
        mut snapshot: impl FnMut() -> Result<BTreeMap<u32, Process>>,
    ) -> Result<(BTreeMap<u32, Process>, SteamStatus)> {
        let sample = |mut processes: BTreeMap<u32, Process>| {
            // Control children never own windows, games, or shutdown authority.
            // Filter every snapshot, including the retry and shutdown census.
            for helper in &self.helpers {
                if let Some(id) = helper.identity {
                    if processes.get(&id.pid).is_some_and(|p| {
                        p.identity == id
                            && p.ppid == std::process::id()
                            && helper.child.id() == id.pid
                    }) {
                        processes.remove(&id.pid);
                    }
                }
            }
            processes
        };
        let processes = sample(snapshot()?);
        let state = self.status_in(&processes);
        if state != SteamStatus::External {
            return Ok((processes, state));
        }
        // A candidate can exit during verification. Also, a freshly forked
        // helper can still have Steam's comm until it execs its own executable.
        let fresh = sample(snapshot()?);
        let state = self.status_in(&fresh);
        if state == SteamStatus::External {
            return Ok((fresh, state));
        }
        let unresolved = processes.values().filter(|p| main_candidate(p)).any(|old| {
            if let Some(new) = fresh
                .get(&old.identity.pid)
                .filter(|p| p.identity == old.identity)
            {
                // The fresh classification accepted its only Steam candidate
                // with the full ownership check, or this PID has become a helper.
                if main_candidate(new)
                    || new.exe().is_some_and(|exe| {
                        exe.file_name()
                            .is_some_and(|name| name != "steam" && name != "steam (deleted)")
                    })
                {
                    return false;
                }
            }
            !process::exited(old.identity)
        });
        Ok((
            fresh,
            if unresolved {
                SteamStatus::External
            } else {
                state
            },
        ))
    }

    fn status_in(&self, processes: &BTreeMap<u32, Process>) -> SteamStatus {
        let mut candidates = processes.values().filter(|process| main_candidate(process));
        if let Some(client) = candidates.next() {
            if candidates.next().is_some() || !self.owns(client) {
                // Native Steam can display its updater from a second "steam"
                // process for several seconds. Never dispatch or grant ownership
                // until the verified bootstrap tree has a single client again.
                return if self.starting_tree(processes) {
                    if self.stopping.is_some() {
                        SteamStatus::Stopping
                    } else {
                        SteamStatus::Starting
                    }
                } else {
                    SteamStatus::External
                };
            }
            return if self.stopping.is_some() {
                SteamStatus::Stopping
            } else {
                SteamStatus::Ready {
                    client: client.identity,
                }
            };
        }
        if self.stopping.is_some() {
            SteamStatus::Stopping
        } else if self.bootstrap.is_some() {
            SteamStatus::Starting
        } else {
            SteamStatus::Stopped
        }
    }

    fn starting_tree(&self, processes: &BTreeMap<u32, Process>) -> bool {
        let Some(root) = self.bootstrap.as_ref().and_then(|c| processes.get(&c.id())) else {
            return false;
        };
        // During replacement /proc reports the deleted original executable.
        // This evidence only permits waiting, never command dispatch.
        let Some(binary) = root.exe() else {
            return false;
        };
        main_candidate(root)
            && root.ppid == std::process::id()
            && binary.starts_with(&self.settings.steam_root)
            && (binary.ends_with("steam") || binary.ends_with("steam (deleted)"))
            && root.has_args(&["-steamdeck", "-nojoy"])
            && self.session_matches(root)
            && processes
                .values()
                .filter(|p| main_candidate(p) && p.identity != root.identity)
                .all(|p| {
                    process::is_descendant(processes, p, root.identity)
                        && (p.has_args(&["-steamdeck", "-nojoy"])
                            || p.has_args(&["-child-update-ui"]))
                        && self.session_matches(p)
                        && p.exe().as_ref() == Some(&binary)
                })
    }

    fn owner_from(state: SteamStatus) -> Result<ProcessIdentity> {
        match state {
            SteamStatus::Ready { client } => Ok(client),
            SteamStatus::External => Err(LauncherError::SteamExternalClient),
            _ => Err(LauncherError::SteamNotReady),
        }
    }

    fn owns(&self, client: &Process) -> bool {
        owns_client(&self.settings, &self.token, client)
    }

    fn session_matches(&self, client: &Process) -> bool {
        process::environment(client).is_some_and(|env| {
            env.matches(STEAM_TOKEN, &self.token) && env.matches("DISPLAY", &self.settings.display)
        })
    }

    fn has_steam_helpers(&self, processes: &BTreeMap<u32, Process>) -> bool {
        processes.values().any(|process| {
            !process.dead()
                && steam_helper(process)
                && !process::environment(process).is_some_and(|env| env.get(GAME_TOKEN).is_some())
        })
    }

    fn app_process(
        &self,
        processes: &BTreeMap<u32, Process>,
        owner: ProcessIdentity,
        process: &Process,
    ) -> Option<SteamProcess> {
        if process.dead()
            || process.identity.start_ticks < owner.start_ticks
            || process.identity == owner
            || main_candidate(process)
            || steam_helper(process)
        {
            return None;
        }
        let env = process::environment(process)?;
        if !env.matches(STEAM_TOKEN, &self.token)
            && !process::is_descendant(processes, process, owner)
        {
            return None;
        }
        let app = env
            .get("SteamAppId")
            .filter(|value| app_id(value).is_ok())
            .map(str::to_owned);
        let game = steam_game_id(&env).map(str::to_owned);
        if app.is_none() && game.is_none() {
            return None;
        }
        if app.as_ref().is_some_and(|app| !game_app_matches(&env, app)) {
            // Conflicting IDs do not establish a store-app association.
            return Some(SteamProcess {
                evidence: process.evidence(ProcessMatch::SteamApp),
                app_id: None,
                game_id: game,
            });
        }
        Some(SteamProcess {
            evidence: process.evidence(ProcessMatch::SteamApp),
            app_id: app,
            game_id: game,
        })
    }

    fn send(&mut self, expected: ProcessIdentity, args: &[&str]) -> Result<ProcessIdentity> {
        self.send_before(expected, args, None)
    }
    fn send_before(
        &mut self,
        expected: ProcessIdentity,
        args: &[&str],
        deadline: Option<Instant>,
    ) -> Result<ProcessIdentity> {
        self.send_checked(expected, args, deadline, || Ok(()))
    }
    fn send_checked(
        &mut self,
        expected: ProcessIdentity,
        args: &[&str],
        deadline: Option<Instant>,
        check: impl FnOnce() -> Result<()>,
    ) -> Result<ProcessIdentity> {
        if self.helpers.len() >= 8 {
            return Err(LauncherError::SteamNotReady);
        }
        let (_, state) = self.census()?;
        if Self::owner_from(state)? != expected {
            return Err(LauncherError::SteamExternalClient);
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(LauncherError::SteamNotReady);
        }
        check()?;
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(LauncherError::SteamNotReady);
        }
        let mut child = self.spawn_control(args)?;
        let identity = process::inspect_process(child.id());
        if !matches!(child.try_wait(), Ok(Some(_))) {
            self.helpers.push(ControlRequest {
                child,
                identity: identity.as_ref().ok().copied(),
            });
        }
        identity
    }

    fn spawn_control(&self, args: &[&str]) -> Result<Child> {
        let mut cmd = Command::new(&self.settings.wrapper);
        sanitize_environment(&mut cmd);
        for (key, _) in std::env::vars_os() {
            if key.to_str().is_some_and(|key| {
                key.starts_with("GAMESCOPE")
                    || key.starts_with("MANGO")
                    || matches!(
                        key,
                        "WAYLAND_DISPLAY"
                            | "ENABLE_GAMESCOPE_WSI"
                            | "CLIENTCMD"
                            | "REBOOT_SENTINEL"
                            | "SHUTDOWN_SENTINEL"
                            | "XCURSOR_THEME"
                            | "XCURSOR_SCALE"
                    )
            }) {
                cmd.env_remove(key);
            }
        }
        cmd.args(["--desktop", "-nojoy"])
            .args(args)
            .env(STEAM_TOKEN, &self.token)
            .env("STEAM_ROOT", &self.settings.steam_root)
            .env("DISPLAY", &self.settings.display)
            .env("XDG_CURRENT_DESKTOP", "wDeck")
            .env("XDG_SESSION_DESKTOP", "wdeck")
            .env("DESKTOP_SESSION", "wdeck")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if args.is_empty() {
            #[cfg(target_os = "linux")]
            if let Some(broker) = &self.game_broker {
                broker.configure(&mut cmd);
            }
            // Steam still blacklists Xbox hardware in its children's SDL
            // environment with -nojoy. Match the xb360 target leased by
            // Armada's controller.py. The session controls exclusive access.
            if std::env::var_os("WDECK_MANAGED").as_deref() == Some(std::ffi::OsStr::new("1")) {
                cmd.env("SUPPRESS_STEAM_OVERLAY", "1")
                    .env("SDL_GAMECONTROLLER_IGNORE_DEVICES_EXCEPT", "0x045e/0x028e");
            }
            let route = ProxySettings::load()
                .and_then(|settings| settings.route(Scope::Steam))
                .map_err(|_| LauncherError::SteamProxyInvalid)?;
            apply_proxy(&mut cmd, &route);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        cmd.spawn().map_err(|_| LauncherError::SteamUnavailable)
    }

    fn reap_helpers(&mut self) {
        self.helpers
            .retain_mut(|request| !matches!(request.child.try_wait(), Ok(Some(_))));
    }

    fn reap_bootstrap(&mut self) -> Result<Option<ExitStatus>> {
        let Some(child) = self.bootstrap.as_mut() else {
            return Ok(None);
        };
        let status = child
            .try_wait()
            .map_err(|_| LauncherError::SteamUnavailable)?;
        if status.is_some() {
            self.bootstrap = None;
        }
        Ok(status)
    }
}

fn apply_proxy(command: &mut Command, route: &Route) {
    route.apply(command);
    if let Some(authority) = route.bootstrap_proxy() {
        command.args(["-bootstrapperproxy", authority]);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn proxy_environment_and_bootstrap_arguments_follow_the_selected_mode() {
        use wdeck_proxy::PROXY_KEYS;
        let mut direct = Command::new("steam");
        direct.env("https_proxy", "http://session.example:80");
        apply_proxy(&mut direct, &Route::default());
        let removals = direct.get_envs().collect::<BTreeMap<_, _>>();
        for key in PROXY_KEYS {
            assert_eq!(removals.get(std::ffi::OsStr::new(key)), Some(&None));
        }
        assert_eq!(direct.get_args().count(), 0);

        for key in ["no_proxy", "NO_PROXY"] {
            assert_eq!(
                removals[std::ffi::OsStr::new(key)].unwrap(),
                "localhost,127.0.0.1,::1"
            );
        }
        for (bypass, expected_arg) in [
            ("localhost,127.0.0.1", true),
            ("localhost,CLIENT-UPDATE.STEAMSTATIC.com", false),
            ("localhost,steamstatic.com", false),
            ("localhost,.steamstatic.com", false),
            ("notsteamstatic.com", true),
            ("static.com", true),
            ("*", false),
        ] {
            let route = Route::Http {
                endpoint: "http://steam-proxy.example:7890".parse().unwrap(),
                no_proxy: bypass.into(),
            };
            let mut command = Command::new("steam");
            apply_proxy(&mut command, &route);
            let values = command
                .get_envs()
                .map(|(key, value)| (key.to_str().unwrap(), value.unwrap().to_str().unwrap()))
                .collect::<BTreeMap<_, _>>();
            for key in PROXY_KEYS {
                assert_eq!(values[key], "http://steam-proxy.example:7890");
            }
            for key in ["no_proxy", "NO_PROXY"] {
                assert_eq!(values[key], bypass);
            }
            let args: Vec<_> = command
                .get_args()
                .map(|arg| arg.to_str().unwrap())
                .collect();
            if expected_arg {
                assert_eq!(args, ["-bootstrapperproxy", "steam-proxy.example:7890"]);
            } else {
                assert!(args.is_empty());
            }
        }
    }

    fn blocked_process(binary: &Path) -> Child {
        assert!(Command::new("/bin/cp")
            .arg("/bin/cat")
            .arg(binary)
            .status()
            .unwrap()
            .success());
        Command::new(binary)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    }

    fn fixture_client(root: &Path) -> SteamClient {
        fs::create_dir(root.join("steamapps")).unwrap();
        SteamClient::new(SteamSettings {
            steam_root: root.to_owned(),
            wrapper: "/bin/true".into(),
            display: ":19".into(),
        })
        .unwrap()
    }

    #[test]
    fn replacement_and_relaunch_wait_for_the_owned_updater_and_helpers() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path();
        let mut client = fixture_client(root);
        let binary = root.join("steam");
        assert!(Command::new("/bin/cp")
            .arg("/bin/bash")
            .arg(&binary)
            .status()
            .unwrap()
            .success());
        let mut child = Command::new(&binary)
            .args([
                "-c",
                "read -r line; exit 42",
                "steam",
                "-steamdeck",
                "-nojoy",
            ])
            .env(STEAM_TOKEN, &client.token)
            .env("DISPLAY", &client.settings.display)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let p = process::info(child.id()).unwrap();
        let input = child.stdin.take();
        client.bootstrap = Some(child);
        client.started = Some(Instant::now() - START_TIMEOUT);
        // Linux appends " (deleted)" to the running executable during an update.
        fs::remove_file(binary).unwrap();
        let state = client.status_with(|| Ok(BTreeMap::from([(p.identity.pid, p.clone())])));
        assert_eq!(state, Ok(SteamStatus::Starting));
        assert!(client.started.unwrap().elapsed() < START_TIMEOUT);
        drop(input);
        client.bootstrap.as_mut().unwrap().wait().unwrap();
        let mut helper = blocked_process(&root.join("steamwebhelper"));
        let h = process::info(helper.id()).unwrap();
        assert_eq!(
            client.status_with(|| Ok(BTreeMap::from([(h.identity.pid, h.clone())]))),
            Ok(SteamStatus::Starting)
        );
        assert!(client.restart_requested.is_some());
        assert_eq!(client.relaunched, 0);
        drop(helper.stdin.take());
        helper.wait().unwrap();
        assert_eq!(
            client.status_with(|| Ok(BTreeMap::new())),
            Ok(SteamStatus::Starting)
        );
        assert!(client.restart_requested.is_none());
        assert_eq!(client.relaunched, 1);
        client.bootstrap.as_mut().unwrap().wait().unwrap();
        assert_eq!(
            client.status_with(|| Ok(BTreeMap::new())),
            Ok(SteamStatus::Stopped)
        );
    }

    #[test]
    fn delayed_relaunch_expires_and_never_overrides_an_external_client() {
        let fixture = tempfile::tempdir().unwrap();
        let mut client = fixture_client(fixture.path());
        client.restart_requested = Some(Instant::now() - STEAM_SHUTDOWN_TIMEOUT);
        assert_eq!(
            client.status_with(|| Ok(BTreeMap::new())),
            Err(LauncherError::SteamNotReady)
        );
        assert!(client.restart_requested.is_none());
        let mut other = blocked_process(&fixture.path().join("steam"));
        let p = process::info(other.id()).unwrap();
        client.restart_requested = Some(Instant::now());
        assert_eq!(
            client.status_with(|| Ok(BTreeMap::from([(p.identity.pid, p.clone())]))),
            Ok(SteamStatus::External)
        );
        assert!(client.restart_requested.is_none());
        drop(other.stdin.take());
        other.wait().unwrap();
        assert_eq!(
            client.status_with(|| Ok(BTreeMap::new())),
            Ok(SteamStatus::Stopped)
        );
    }

    #[test]
    fn exit_code_42_has_a_finite_restart_budget() {
        let fixture = tempfile::tempdir().unwrap();
        let mut client = fixture_client(fixture.path());
        client.relaunched = 2;
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exit 42"])
            .spawn()
            .unwrap();
        child.wait().unwrap();
        client.bootstrap = Some(child);
        assert_eq!(
            client.status_with(|| Ok(BTreeMap::new())),
            Err(LauncherError::SteamNotReady)
        );
        assert!(client.restart_requested.is_none());
        assert!(client.bootstrap.is_none());
        assert_eq!(
            client.status_with(|| Ok(BTreeMap::new())),
            Ok(SteamStatus::Stopped)
        );
    }

    #[test]
    fn shutdown_rechecks_an_exited_candidate_but_rejects_a_live_external_client() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path();
        let mut client = fixture_client(root);
        let mut process = blocked_process(&root.join("steam"));
        let candidate = process::info(process.id()).unwrap();
        assert!(main_candidate(&candidate));
        let census = BTreeMap::from([(candidate.identity.pid, candidate)]);

        client.stopping = Some(Instant::now());
        let mut calls = 0;
        assert_eq!(
            client.poll_shutdown_with(|| {
                calls += 1;
                Ok(census.clone())
            }),
            Err(LauncherError::SteamExternalClient)
        );
        assert_eq!(calls, 2);
        assert!(process.try_wait().unwrap().is_none());

        client.stopping = Some(Instant::now());
        let mut incomplete = [census.clone(), BTreeMap::new()].into_iter();
        assert_eq!(
            client.poll_shutdown_with(|| Ok(incomplete.next().unwrap())),
            Err(LauncherError::SteamExternalClient)
        );
        assert!(process.try_wait().unwrap().is_none());

        client.stopping = Some(Instant::now());
        drop(process.stdin.take());
        assert!(process.wait().unwrap().success());
        let mut samples = [census, BTreeMap::new()].into_iter();
        assert_eq!(
            client.poll_shutdown_with(|| Ok(samples.next().unwrap())),
            Ok(SteamShutdown::Complete)
        );
        assert!(samples.next().is_none());
    }

    #[test]
    fn fresh_census_checks_the_executable_of_a_renamed_live_candidate() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path();
        let client = fixture_client(root);
        for (binary, expected) in [
            ("helper", SteamStatus::Stopped),
            ("steam", SteamStatus::External),
        ] {
            let mut child = blocked_process(&root.join(binary));
            let process = process::info(child.id()).unwrap();
            let mut old = process.clone();
            old.comm = "steam".into();
            let mut fresh = process;
            fresh.comm = "helper".into();
            let mut samples = [
                BTreeMap::from([(child.id(), old)]),
                BTreeMap::from([(child.id(), fresh)]),
            ]
            .into_iter();
            assert_eq!(
                client
                    .census_with(|| Ok(samples.next().unwrap()))
                    .unwrap()
                    .1,
                expected
            );
            assert!(samples.next().is_none());
            assert!(child.try_wait().unwrap().is_none());
            drop(child.stdin.take());
            assert!(child.wait().unwrap().success());
        }
    }
}

pub(crate) fn main_candidate(process: &Process) -> bool {
    !process.dead() && process.comm == "steam"
}

pub(crate) fn owns_client(settings: &SteamSettings, token: &str, client: &Process) -> bool {
    client.exe().is_some_and(|binary| {
        binary.starts_with(&settings.steam_root)
            && binary.file_name().is_some_and(|name| name == "steam")
    }) && client.has_args(&["-steamdeck", "-nojoy"])
        && process::environment(client).is_some_and(|env| {
            env.matches(STEAM_TOKEN, token) && env.matches("DISPLAY", &settings.display)
        })
}

pub(crate) fn steam_helper(process: &Process) -> bool {
    matches!(
        process.comm.as_str(),
        "steamwebhelper"
            | "steam-runtime-l"
            | "steam-runtime-s"
            | "steamservice"
            | "steam_crash_upl"
    )
}

fn steam_root_identity(path: &Path) -> Result<(u64, u64)> {
    let meta = fs::symlink_metadata(path).map_err(|_| LauncherError::SteamUnavailable)?;
    if !meta.is_dir() {
        return Err(LauncherError::SteamUnavailable);
    }
    Ok((meta.dev(), meta.ino()))
}

fn valid_display(display: &str) -> bool {
    let Some(number) = display.strip_prefix(':') else {
        return false;
    };
    !number.is_empty()
        && number.len() < 12
        && number.split('.').count() <= 2
        && number
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

fn decimal_game_id(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('0')
        && id.bytes().all(|byte| byte.is_ascii_digit())
        && id.parse::<u64>().is_ok()
}

fn steam_game_id(env: &Environment) -> Option<&str> {
    env.get("SteamGameId")
        .filter(|value| decimal_game_id(value))
}

pub(crate) fn game_app_matches(env: &Environment, app: &str) -> bool {
    env.matches("SteamAppId", app) && steam_game_id(env).is_none_or(|id| id == app)
}

pub fn verify_idle(steam_root: &Path) -> Result<()> {
    let snapshot = scan_manifests(steam_root)?;
    if snapshot
        .entries
        .iter()
        .any(|manifest| manifest.app_running())
    {
        return Err(LauncherError::SteamActiveGame);
    }
    if snapshot
        .entries
        .iter()
        .any(|manifest| manifest.update_activity())
    {
        return Err(LauncherError::SteamBusy);
    }
    if !snapshot.complete {
        return Err(LauncherError::SteamActivityUnknown);
    }
    for SteamLibrary { root, available } in snapshot.libraries {
        if !available {
            return Err(LauncherError::SteamActivityUnknown);
        }
        match fs::read_dir(root.join("steamapps/downloading")) {
            Ok(mut entries) => {
                if entries.next().is_some() {
                    return Err(LauncherError::SteamBusy);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(LauncherError::SteamActivityUnknown),
        }
    }
    for file in ["cloud_log.txt", "content_log.txt"] {
        let age = fs::metadata(steam_root.join("logs").join(file))
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|time| time.elapsed().ok())
            .ok_or(LauncherError::SteamActivityUnknown)?;
        if age < IDLE_LOG_WINDOW {
            return Err(LauncherError::SteamBusy);
        }
    }
    Ok(())
}
