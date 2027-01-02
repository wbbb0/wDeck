use crate::{
    app_id,
    catalogue::{default_steam_root, scan_manifests, SteamLibrary},
    game::{executable, sanitize_environment},
    process::{
        self, Environment, Process, ProcessEvidence, ProcessIdentity, ProcessMatch, GAME_TOKEN,
        STEAM_TOKEN,
    },
    LauncherError, Result, SteamRoot,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};
use uuid::Uuid;
use wdeck_proxy::{Route, Scope};

const START_TIMEOUT: Duration = Duration::from_secs(180);
pub const STEAM_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(60);
const IDLE_LOG_WINDOW: Duration = Duration::from_secs(5);

#[cfg(target_os = "linux")]
use crate::steam_game::{SteamGameBroker, SteamRun};
#[cfg(target_os = "linux")]
mod native;
#[cfg(target_os = "linux")]
pub(crate) use native::{native_client_running, NativeSession};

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
        let display = std::env::var("DISPLAY").map_err(|_| LauncherError::SteamUnavailable)?;
        #[cfg(target_os = "linux")]
        if crate::gamescope_x86() {
            let discovered = crate::steam_root_state();
            let root = discovered
                .ready()
                .ok_or(LauncherError::SteamActivityUnknown)?;
            return Ok(Self {
                steam_root: root.path().to_owned(),
                wrapper: native::system_launcher()?,
                display,
            });
        }
        let root = default_steam_root().ok_or(LauncherError::SteamUnavailable)?;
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

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SteamClientLease {
    pub generation: Uuid,
    pub client: ProcessIdentity,
    pub root: SteamRoot,
}

#[cfg(target_os = "linux")]
pub struct SteamObservation {
    pub status: SteamStatus,
    pub lease: Option<SteamClientLease>,
    pub processes: Vec<SteamProcess>,
    pub isolated: Vec<SteamRun>,
}

// On Armada the wrapper execs the main Steam binary even for -ifrunning.
// Keep the actual child and its birth identity until reaped. Arguments or
// inherited environment alone must never excuse another Steam instance.
struct ControlRequest {
    child: Child,
    identity: Option<ProcessIdentity>,
}

impl ControlRequest {
    fn matches(&self, p: &Process) -> bool {
        self.identity == Some(p.identity)
            && self.child.id() == p.identity.pid
            && p.ppid == std::process::id()
    }
}

#[derive(Default)]
struct DirectChildren {
    bootstrap: Option<Child>,
    helpers: Vec<ControlRequest>,
}

// The broker and the client consult the same unreaped handles. Never hold
// this lock across a process scan, spawn, or blocking wait.
#[derive(Clone, Default)]
pub(crate) struct SteamChildren(Arc<Mutex<DirectChildren>>);

impl SteamChildren {
    fn direct(&self) -> std::sync::MutexGuard<'_, DirectChildren> {
        self.0.lock().unwrap()
    }

    #[cfg(test)]
    fn wait_for_bootstrap(&self) {
        let mut child = self.direct().bootstrap.take().unwrap();
        child.wait().unwrap();
        self.direct().bootstrap = Some(child);
    }

    fn bootstrap(&self) -> Option<u32> {
        self.direct().bootstrap.as_ref().map(Child::id)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn is_control(&self, p: &Process) -> bool {
        self.direct()
            .helpers
            .iter()
            .any(|request| request.matches(p))
    }

    pub(crate) fn owns_armada(&self, settings: &SteamSettings, token: &str, p: &Process) -> bool {
        owns_client(settings, token, p) && self.bootstrap() == Some(p.identity.pid)
    }

    fn empty(&self) -> bool {
        let children = self.direct();
        children.bootstrap.is_none() && children.helpers.is_empty()
    }
}

pub struct SteamClient {
    settings: SteamSettings,
    root: SteamRoot,
    generation: Uuid,
    token: String,
    #[cfg(target_os = "linux")]
    native: Option<NativeSession>,
    children: SteamChildren,
    started: Option<Instant>,
    restart_requested: Option<Instant>,
    update_ui: Option<(ProcessIdentity, ProcessIdentity)>,
    relaunched: u8,
    update_watch: Option<crate::steam_update::Watch>,
    stopping: Option<Instant>,
    #[cfg(target_os = "linux")]
    game_broker: Option<SteamGameBroker>,
}

impl Drop for SteamClient {
    fn drop(&mut self) {
        self.reap_detached();
    }
}

impl SteamClient {
    /// Revoke the client immediately. While any command reaper is alive a
    /// wrapper can still exec -ifrunning against a newly started client.
    pub fn detach(self) -> Weak<()> {
        self.reap_detached()
    }

    fn reap_detached(&self) -> Weak<()> {
        // Detach revokes ownership immediately. A long-lived bootstrap must
        // not prevent a short-lived command from being reaped, or vice versa.
        let children = std::mem::take(&mut *self.children.direct());
        let reap = |mut child: Child, command: Option<Arc<()>>| {
            if matches!(child.try_wait(), Ok(None)) {
                let _ = std::thread::Builder::new()
                    .name("steam-reap".into())
                    .spawn(move || {
                        let _ = child.wait();
                        drop(command);
                    });
            }
        };
        if let Some(child) = children.bootstrap {
            reap(child, None);
        }
        if children.helpers.is_empty() {
            return Weak::new();
        }
        let pending = Arc::new(());
        for request in children.helpers {
            reap(request.child, Some(pending.clone()));
        }
        Arc::downgrade(&pending)
    }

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
        let root = SteamRoot::capture(&settings.steam_root)
            .map_err(|_| LauncherError::SteamUnavailable)?;
        #[cfg(target_os = "linux")]
        let native = if crate::gamescope_x86() {
            if crate::steam_root_state().ready() != Some(&root)
                || native::system_launcher()? != settings.wrapper
            {
                return Err(LauncherError::SteamActivityUnknown);
            }
            Some(NativeSession::new(root.clone()))
        } else {
            None
        };
        let generation = Uuid::new_v4();
        Ok(Self {
            settings,
            root,
            generation,
            token: generation.to_string(),
            #[cfg(target_os = "linux")]
            native,
            children: SteamChildren::default(),
            started: None,
            restart_requested: None,
            update_ui: None,
            relaunched: 0,
            update_watch: None,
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
        snapshot: impl FnMut() -> Result<BTreeMap<u32, Process>>,
    ) -> Result<SteamStatus> {
        self.sample_with(snapshot).map(|(_, status)| status)
    }

    fn sample_with(
        &mut self,
        mut snapshot: impl FnMut() -> Result<BTreeMap<u32, Process>>,
    ) -> Result<(BTreeMap<u32, Process>, SteamStatus)> {
        self.reap_helpers();
        let (processes, mut state) = self.census_with(&mut snapshot)?;
        if !self.native_profile() && self.stopping.is_none() {
            state = self.armada_progress(&processes, state);
        }
        #[cfg(target_os = "linux")]
        if state == SteamStatus::Stopped
            && self.native.as_ref().is_some_and(NativeSession::had_owner)
        {
            let _ = self.reap_bootstrap()?;
            self.started = None;
            return Ok((processes, state));
        }
        match state {
            SteamStatus::External | SteamStatus::Ready { .. } | SteamStatus::Stopping => {
                if state == SteamStatus::External {
                    self.reap_bootstrap()?;
                    #[cfg(target_os = "linux")]
                    if let Some(native) = &self.native {
                        native.retire();
                    }
                }
                self.restart_requested = None;
                self.started = None;
                return Ok((processes, state));
            }
            SteamStatus::Starting | SteamStatus::Stopped => {}
        }
        let bootstrap_status = self.reap_bootstrap()?;
        // Only the actual child's exit status requests a restart. Helpers can
        // outlive it briefly. Retain the intent until they drain, never grant
        // another instance control and never run an old intent indefinitely.
        if !self.native_profile()
            && bootstrap_status.is_some_and(|status| status.code() == Some(42))
        {
            if self.relaunched >= 2 {
                return Err(LauncherError::SteamNotReady);
            }
            self.restart_requested = Some(Instant::now());
        }
        if let Some(since) = self.restart_requested {
            if since.elapsed() >= STEAM_SHUTDOWN_TIMEOUT {
                self.restart_requested = None;
                self.update_ui = None;
                return Err(LauncherError::SteamNotReady);
            }
            if processes.values().any(main_candidate) || self.has_steam_helpers(&processes) {
                return Ok((processes, SteamStatus::Starting));
            }
            let (fresh, state) = self.census_with(snapshot)?;
            if state != SteamStatus::Stopped {
                self.restart_requested = None;
                return Ok((fresh, state));
            }
            if self.has_steam_helpers(&fresh) {
                return Ok((fresh, SteamStatus::Starting));
            }
            self.restart_requested = None;
            self.update_ui = None;
            self.relaunched += 1;
            let child = self.spawn_bootstrap()?;
            self.children.direct().bootstrap = Some(child);
            self.started = Some(Instant::now());
            return Ok((processes, SteamStatus::Starting));
        }
        if self
            .started
            .is_some_and(|started| started.elapsed() >= START_TIMEOUT)
        {
            // A verified native updater can spend minutes downloading. The
            // deadline on a queued game or install request is independent.
            #[cfg(target_os = "linux")]
            let native_updater = self
                .native
                .as_ref()
                .map(|native| native.verified_updater(&processes, &self.settings, &self.token));
            #[cfg(not(target_os = "linux"))]
            let native_updater: Option<bool> = None;
            let updater = native_updater.unwrap_or_else(|| self.starting_tree(&processes));
            if updater {
                self.started = Some(Instant::now());
                return Ok((processes, SteamStatus::Starting));
            }
            self.started = None;
            #[cfg(target_os = "linux")]
            if let Some(native) = &self.native {
                native.retire();
                return Err(LauncherError::SteamNotReady);
            }
            if self.children.bootstrap().is_some() {
                return Err(LauncherError::SteamNotReady);
            }
        }
        #[cfg(target_os = "linux")]
        if self.started.is_some()
            && self.native.as_ref().is_some_and(|native| {
                native.bootstrap_pending(&processes, &self.settings, &self.token)
            })
        {
            return Ok((processes, SteamStatus::Starting));
        }
        if self.children.bootstrap().is_some() {
            return Ok((processes, SteamStatus::Starting));
        }
        // After a shutdown timeout a lingering command still blocks start()
        // and shutdown completion, but there is no client being started.
        if self.has_steam_helpers(&processes) {
            if self.started.is_some() {
                return Ok((processes, SteamStatus::Starting));
            }
            if self.native_profile() {
                return Ok((processes, SteamStatus::External));
            }
        }
        self.started = None;
        Ok((processes, SteamStatus::Stopped))
    }

    pub fn start(&mut self) -> Result<SteamStatus> {
        match self.status()? {
            SteamStatus::External => Err(LauncherError::SteamExternalClient),
            SteamStatus::Stopped => {
                // Check again immediately before invoking a wrapper that may hand off to an
                // existing client. Any remaining Steam helpers also make the instance ambiguous.
                let (processes, state) = self.census()?;
                if state != SteamStatus::Stopped
                    || !self.children.empty()
                    || self.has_steam_helpers(&processes)
                {
                    return Err(LauncherError::SteamExternalClient);
                }
                let current_root = SteamRoot::capture(&self.settings.steam_root)
                    .map_err(|_| LauncherError::SteamActivityUnknown)?;
                if self.native_profile() && current_root != self.root {
                    return Err(LauncherError::SteamActivityUnknown);
                }
                self.root = current_root;
                self.generation = Uuid::new_v4();
                self.token = self.generation.to_string();
                self.relaunched = 0;
                #[cfg(target_os = "linux")]
                if let Some(native) = &self.native {
                    native.reset();
                }
                #[cfg(target_os = "linux")]
                {
                    self.game_broker = None;
                    if std::env::var_os("WDECK_MANAGED").as_deref()
                        == Some(std::ffi::OsStr::new("1"))
                        && (self.native.is_none()
                            || executable(Path::new("/usr/bin/bwrap")).is_ok())
                    {
                        self.game_broker = Some(
                            SteamGameBroker::start_with_native(
                                self.settings.clone(),
                                self.token.clone(),
                                self.native.clone(),
                                self.children.clone(),
                            )
                            .map_err(|_| LauncherError::ControllerIsolation)?,
                        );
                    }
                }
                let child = self.spawn_bootstrap()?;
                #[cfg(target_os = "linux")]
                if let Some(native) = &self.native {
                    native.set_bootstrap(child.id());
                }
                self.children.direct().bootstrap = Some(child);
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

    pub fn open_library_for(&mut self, lease: &SteamClientLease, deadline: Instant) -> Result<()> {
        self.check_lease(lease)?;
        self.open_library_before(lease.client, deadline)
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
        if root != self.root.path() || SteamRoot::capture(root).ok().as_ref() != Some(&self.root) {
            return Err(LauncherError::SteamActivityUnknown);
        }
        let root_identity = self.root.clone();
        self.send_checked(
            client,
            &["-ifrunning", &format!("steam://install/{id}")],
            Some(deadline),
            || {
                check()?;
                if SteamRoot::capture(root).ok().as_ref() != Some(&root_identity) {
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
        self.open_app_in(client, id, deadline)
    }

    pub fn open_app_for(
        &mut self,
        lease: &SteamClientLease,
        id: &str,
        deadline: Instant,
    ) -> Result<SteamAppRun> {
        self.check_lease(lease)?;
        self.open_app_in(lease.client, app_id(id)?.to_string(), deadline)
    }

    fn open_app_in(
        &mut self,
        client: ProcessIdentity,
        id: String,
        deadline: Instant,
    ) -> Result<SteamAppRun> {
        let uri = format!("steam://rungameid/{id}");
        let request = self.send_before(client, &["-ifrunning", &uri], Some(deadline))?;
        Ok(SteamAppRun {
            app_id: id,
            client,
            request,
        })
    }

    pub fn require_ready(&self, lease: &SteamClientLease) -> Result<()> {
        self.check_lease(lease)?;
        match self.census()?.1 {
            SteamStatus::Ready { client } if client == lease.client => Ok(()),
            _ => Err(LauncherError::SteamExternalClient),
        }
    }

    /// Deliver termination only to the independently owned game container.
    /// The caller must obtain confirmation and release any active pause first.
    #[cfg(target_os = "linux")]
    pub fn terminate_game_for(
        &self,
        lease: &SteamClientLease,
        app: &str,
        run: Uuid,
        deadline: Instant,
    ) -> Result<crate::EndDelivery> {
        self.terminate_game_checked(lease, app, run, deadline, || true)
    }

    #[cfg(target_os = "linux")]
    pub fn terminate_game_checked(
        &self,
        lease: &SteamClientLease,
        app: &str,
        run: Uuid,
        deadline: Instant,
        authorize: impl FnOnce() -> bool,
    ) -> Result<crate::EndDelivery> {
        if Instant::now() >= deadline {
            return Err(LauncherError::ProcessUnavailable);
        }
        app_id(app)?;
        self.require_ready(lease)?;
        if SteamRoot::capture(lease.root.path()).ok().as_ref() != Some(&lease.root) {
            return Err(LauncherError::SteamExternalClient);
        }
        self.game_broker
            .as_ref()
            .ok_or(LauncherError::CgroupUnavailable)?
            .terminate(lease.client, app, run, deadline, authorize)
    }

    fn check_lease(&self, lease: &SteamClientLease) -> Result<()> {
        if lease.generation == self.generation && lease.root == self.root {
            Ok(())
        } else {
            Err(LauncherError::SteamExternalClient)
        }
    }

    pub fn show_install(&mut self, id: &str) -> Result<()> {
        self.show_install_before(id, Instant::now() + START_TIMEOUT)
    }
    pub fn show_install_before(&mut self, id: &str, deadline: Instant) -> Result<()> {
        let id = app_id(id)?;
        let client = self.ready()?;
        self.show_install_in(client, id, deadline)
    }

    pub fn show_install_for(
        &mut self,
        lease: &SteamClientLease,
        id: &str,
        deadline: Instant,
    ) -> Result<()> {
        self.check_lease(lease)?;
        self.show_install_in(lease.client, app_id(id)?, deadline)
    }

    fn show_install_in(
        &mut self,
        client: ProcessIdentity,
        id: u32,
        deadline: Instant,
    ) -> Result<()> {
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
        let owner = Self::owner_from(state.clone())?;
        Ok(processes
            .values()
            .filter_map(|process| {
                if process.dead() || process.identity.start_ticks < owner.start_ticks {
                    return None;
                }
                if process.identity == owner
                    || steam_helper(process)
                        && self.owned_member(
                            processes,
                            process,
                            owner,
                            process::environment(process).as_ref(),
                        )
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

    #[cfg(target_os = "linux")]
    pub fn observe(&mut self) -> Result<SteamObservation> {
        self.observe_with(process::snapshot, false)
    }

    /// The bootstrap executable can be live before its updater even starts.
    /// A first game URI must wait for the client's UI, including in the tray.
    #[cfg(target_os = "linux")]
    pub fn observe_for_game_start(&mut self) -> Result<SteamObservation> {
        self.observe_with(process::snapshot, true)
    }

    #[cfg(target_os = "linux")]
    fn observe_with(
        &mut self,
        snapshot: impl FnMut() -> Result<BTreeMap<u32, Process>>,
        wait_for_ui: bool,
    ) -> Result<SteamObservation> {
        let (sample, status) = self.sample_with(snapshot)?;
        let mut observation = SteamObservation {
            status,
            lease: None,
            processes: Vec::new(),
            isolated: Vec::new(),
        };
        if let SteamStatus::Ready { client } = observation.status {
            if wait_for_ui && !self.native_profile() && !self.has_client_ui(&sample, client) {
                observation.status = SteamStatus::Starting;
                return Ok(observation);
            }
            observation.processes = self.owned_in(&sample, &observation.status)?;
            if !observation
                .processes
                .iter()
                .any(|row| row.evidence.identity == client)
            {
                return Err(LauncherError::SteamExternalClient);
            }
            if let Some(broker) = &self.game_broker {
                observation.isolated = broker.runs(client, &sample, &observation.processes);
            }
            observation.lease = Some(SteamClientLease {
                generation: self.generation,
                client,
                root: self.root.clone(),
            });
        }
        Ok(observation)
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
        self.shutdown_with(
            None,
            active_game_known_to_session,
            check,
            None::<fn() -> Result<()>>,
        )
    }

    pub fn shutdown_checked_for(
        &mut self,
        lease: &SteamClientLease,
        active_game_known_to_session: bool,
        check: impl FnOnce() -> Result<()>,
        final_check: impl FnOnce() -> Result<()>,
    ) -> Result<SteamShutdown> {
        self.check_lease(lease)?;
        self.shutdown_with(
            Some(lease.client),
            active_game_known_to_session,
            check,
            Some(final_check),
        )
    }

    fn shutdown_with(
        &mut self,
        expected: Option<ProcessIdentity>,
        active_game_known_to_session: bool,
        check: impl FnOnce() -> Result<()>,
        final_check: Option<impl FnOnce() -> Result<()>>,
    ) -> Result<SteamShutdown> {
        if self.stopping.is_some() {
            return if expected.is_some() {
                Err(LauncherError::SteamNotReady)
            } else {
                self.poll_shutdown()
            };
        }
        let state = if let Some(expected) = expected {
            let (processes, state) = self.census()?;
            if state == SteamStatus::Stopped {
                self.reap_helpers();
                self.reap_bootstrap()?;
                if !process::exited(expected)
                    || !self.children.empty()
                    || self.has_steam_helpers(&processes)
                {
                    return Err(LauncherError::SteamNotReady);
                }
                crate::steam_paths::verify_native_game_activity(&processes, None)?;
                return Ok(SteamShutdown::Complete);
            }
            state
        } else {
            self.status()?
        };
        let SteamStatus::Ready { client } = state else {
            return match state {
                SteamStatus::Stopped if self.children.empty() => Ok(SteamShutdown::Complete),
                SteamStatus::External => Err(LauncherError::SteamExternalClient),
                _ => Err(LauncherError::SteamNotReady),
            };
        };
        if expected.is_some_and(|owner| owner != client) {
            return Err(LauncherError::SteamExternalClient);
        }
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
        let guarded = self.native_profile() || expected.is_some();
        if guarded {
            crate::steam_paths::verify_native_game_activity(&processes, Some(client))?;
        }
        verify_idle(&self.settings.steam_root)?;
        self.send_revalidated(
            client,
            &["-ifrunning", "-shutdown"],
            None,
            || {
                check()?;
                if guarded {
                    crate::steam_paths::verify_native_game_activity(
                        &process::snapshot()?,
                        Some(client),
                    )?;
                }
                Ok(())
            },
            final_check,
        )?;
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
            return if self.status()? == SteamStatus::Stopped && self.children.empty() {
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
            && self.children.empty()
        {
            self.stopping = None;
            self.started = None;
            return Ok(SteamShutdown::Complete);
        }
        if since.elapsed() >= STEAM_SHUTDOWN_TIMEOUT {
            self.stopping = None;
            self.started = None;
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
            for helper in &self.children.direct().helpers {
                let pid = helper.child.id();
                if processes.get(&pid).is_some_and(|p| helper.matches(p)) {
                    processes.remove(&pid);
                }
            }
            #[cfg(target_os = "linux")]
            if let Some(native) = &self.native {
                let controls: Vec<_> = processes
                    .values()
                    .filter(|process| {
                        main_candidate(process)
                            && native.control_process(
                                &processes,
                                &self.settings,
                                &self.token,
                                process,
                            )
                    })
                    .map(|process| process.identity.pid)
                    .collect();
                for pid in controls {
                    processes.remove(&pid);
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
        #[cfg(target_os = "linux")]
        if let Some(native) = &self.native {
            if !native.root_is_current() {
                return SteamStatus::External;
            }
            let status = native.classify(
                processes,
                &self.settings,
                &self.token,
                self.stopping.is_some(),
            );
            return if status == SteamStatus::Stopped
                && self.children.bootstrap().is_some()
                && !native.had_owner()
            {
                SteamStatus::Starting
            } else {
                status
            };
        }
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
        } else if self.children.bootstrap().is_some() {
            SteamStatus::Starting
        } else {
            SteamStatus::Stopped
        }
    }

    fn starting_tree(&self, processes: &BTreeMap<u32, Process>) -> bool {
        let Some(root) = self
            .children
            .bootstrap()
            .and_then(|pid| processes.get(&pid))
        else {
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
            && update_binary(&binary)
            && armada_client_args(root)
            && armada_session(&self.settings, &self.token, root)
            && processes
                .values()
                .filter(|p| main_candidate(p) && p.identity != root.identity)
                .all(|p| {
                    let updater = update_ui_args(p);
                    process::is_descendant(processes, p, root.identity)
                        && (armada_client_args(p) || updater)
                        && armada_session(&self.settings, &self.token, p)
                        && p.exe().is_some_and(|child| {
                            child == binary
                                || updater
                                    && child.parent() == binary.parent()
                                    && update_binary(&child)
                        })
                })
    }

    fn armada_progress(
        &mut self,
        processes: &BTreeMap<u32, Process>,
        state: SteamStatus,
    ) -> SteamStatus {
        // A gap in a census is not evidence that a known updater exited.
        if let Some((_, child)) = self.update_ui {
            if !processes
                .get(&child.pid)
                .is_some_and(|p| p.identity == child && main_candidate(p))
                && !process::exited(child)
            {
                self.update_ui = None;
                return SteamStatus::External;
            }
        }
        if state == SteamStatus::External
            && self.retiring_armada_tree(processes)
            && (self.restart_requested.is_some()
                || self.started.get_or_insert_with(Instant::now).elapsed() < START_TIMEOUT
                || self
                    .update_ui
                    .is_some_and(|(root, _)| process::exited(root)))
        {
            // A verified updater can outlive its parent at the startup
            // deadline. Only waitpid can start the bounded exit-42 handoff.
            return SteamStatus::Starting;
        }
        self.update_ui = match state {
            SteamStatus::Starting => self.observed_update_ui(processes),
            _ => None,
        };
        state
    }

    // Only called after starting_tree validated every Steam candidate in
    // this snapshot. Retain one explicit updater, never a whole process group.
    fn observed_update_ui(
        &self,
        processes: &BTreeMap<u32, Process>,
    ) -> Option<(ProcessIdentity, ProcessIdentity)> {
        let root = processes.get(&self.children.bootstrap()?)?;
        let mut children = processes
            .values()
            .filter(|p| main_candidate(p) && p.identity != root.identity);
        let child = children.next()?;
        (children.next().is_none() && update_ui_args(child))
            .then_some((root.identity, child.identity))
    }

    fn retiring_armada_tree(&self, processes: &BTreeMap<u32, Process>) -> bool {
        let bootstrap = self.children.bootstrap();
        let known = self
            .update_ui
            .filter(|(root, _)| bootstrap == Some(root.pid) || self.restart_requested.is_some());
        let mut waiting = false;
        for p in processes.values().filter(|p| main_candidate(p)) {
            let direct = bootstrap == Some(p.identity.pid) && p.ppid == std::process::id();
            let updater = known.is_some_and(|(_, child)| p.identity == child);
            if !direct && !updater {
                return false;
            }
            // Read exe last. The process can drop its mm between these
            // reads, leaving both environ and cmdline inaccessible.
            let matches = armada_session(&self.settings, &self.token, p)
                && (!direct || armada_client_args(p))
                && (!updater || update_ui_args(p));
            let Some(binary) = p.exe() else {
                // Linux can drop exe, cmdline and environ before the direct
                // child becomes waitable. Never lose its actual exit status.
                waiting = true;
                continue;
            };
            if !matches || !binary.starts_with(&self.settings.steam_root) || !update_binary(&binary)
            {
                return false;
            }
            if updater && known.is_some_and(|(root, _)| process::exited(root)) {
                waiting = true;
            }
        }
        waiting
    }

    #[cfg(target_os = "linux")]
    fn has_client_ui(&self, processes: &BTreeMap<u32, Process>, client: ProcessIdentity) -> bool {
        processes.values().any(|p| {
            p.comm == "steamwebhelper"
                && !p.dead()
                && p.identity.start_ticks >= client.start_ticks
                && p.exe().is_some_and(|path| path.ends_with("steamwebhelper"))
                && process::environment(p).is_some_and(|env| {
                    env.get(GAME_TOKEN).is_none()
                        && (process::is_descendant(processes, p, client)
                            || p.pgrp == client.pid && env.matches(STEAM_TOKEN, &self.token))
                })
        })
    }

    fn owner_from(state: SteamStatus) -> Result<ProcessIdentity> {
        match state {
            SteamStatus::Ready { client } => Ok(client),
            SteamStatus::External => Err(LauncherError::SteamExternalClient),
            _ => Err(LauncherError::SteamNotReady),
        }
    }

    fn native_profile(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.native.is_some()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    fn owns(&self, client: &Process) -> bool {
        #[cfg(target_os = "linux")]
        if let Some(native) = &self.native {
            return native.owns_client(&self.settings, &self.token, client);
        }
        // Armada execs the client in place. The unreaped Child pins its PID
        // through startup, the ready state and each exit-42 replacement.
        self.children
            .owns_armada(&self.settings, &self.token, client)
    }

    fn owned_member(
        &self,
        processes: &BTreeMap<u32, Process>,
        member: &Process,
        owner: ProcessIdentity,
        environment: Option<&Environment>,
    ) -> bool {
        #[cfg(target_os = "linux")]
        if let Some(native) = &self.native {
            return environment.is_some_and(|env| env.matches(STEAM_TOKEN, &self.token))
                && native.game_ancestry(processes, member, owner, &self.settings, &self.token);
        }
        process::is_descendant(processes, member, owner)
            || environment.is_some_and(|env| env.matches(STEAM_TOKEN, &self.token))
    }

    fn has_steam_helpers(&self, processes: &BTreeMap<u32, Process>) -> bool {
        if !self.children.direct().helpers.is_empty() {
            return true;
        }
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
        if !self.owned_member(processes, process, owner, Some(&env)) {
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
        self.send_revalidated(expected, args, deadline, check, None::<fn() -> Result<()>>)
    }

    fn send_revalidated(
        &mut self,
        expected: ProcessIdentity,
        args: &[&str],
        deadline: Option<Instant>,
        check: impl FnOnce() -> Result<()>,
        final_check: Option<impl FnOnce() -> Result<()>>,
    ) -> Result<ProcessIdentity> {
        if self.children.direct().helpers.len() >= 8 {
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
        if self.native_profile() || final_check.is_some() {
            let (_, status) = self.census()?;
            if Self::owner_from(status)? != expected {
                return Err(LauncherError::SteamExternalClient);
            }
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(LauncherError::SteamNotReady);
        }
        if let Some(check) = final_check {
            check()?;
        }
        let mut child = self.spawn_control(args)?;
        let identity = process::inspect_process(child.id());
        if !matches!(child.try_wait(), Ok(Some(_))) {
            self.children.direct().helpers.push(ControlRequest {
                child,
                identity: identity.as_ref().ok().copied(),
            });
        }
        #[cfg(target_os = "linux")]
        if let (Some(native), Ok(identity)) = (&self.native, &identity) {
            native.control_started(*identity);
        }
        identity
    }

    pub fn take_update_watch(&mut self) -> Option<crate::steam_update::Watch> {
        self.update_watch.take()
    }

    fn spawn_bootstrap(&mut self) -> Result<Child> {
        let mut watch = crate::steam_update::Watch::before_spawn(&self.root, self.generation);
        let child = self.spawn_control(&[])?;
        watch.spawned(child.id());
        self.update_watch = Some(watch);
        Ok(child)
    }

    fn spawn_control(&self, args: &[&str]) -> Result<Child> {
        let mut command = self.control_command(args);
        if args.is_empty() {
            let Ok(wdeck_proxy::PolicyRoute::Apply(route)) =
                wdeck_proxy::network::launch_policy(Scope::Steam)
            else {
                return Err(LauncherError::SteamProxyInvalid);
            };
            apply_proxy(&mut command, &route);
        }
        command.spawn().map_err(|_| LauncherError::SteamUnavailable)
    }

    fn control_command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(&self.settings.wrapper);
        sanitize_environment(&mut cmd);
        for (key, _) in std::env::vars_os() {
            if key.to_str().is_some_and(|key| {
                key.starts_with("GAMESCOPE")
                    || key.starts_with("MANGO")
                    || matches!(
                        key,
                        "ENABLE_GAMESCOPE_WSI"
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
        if self.native_profile() {
            if args.is_empty() && self.game_broker_enabled() {
                cmd.arg("-nojoy");
            }
        } else {
            // Armada's --desktop injects -steamdeck. Without either switch
            // the vendor wrapper still supplies its runtime, but would write
            // a Gamescope alias if it inherited the compositor socket.
            cmd.arg("-nojoy")
                .env("STEAM_ROOT", &self.settings.steam_root)
                .env("XDG_CURRENT_DESKTOP", "wDeck")
                .env("XDG_SESSION_DESKTOP", "wdeck")
                .env("DESKTOP_SESSION", "wdeck");
        }
        cmd.args(args)
            .env(STEAM_TOKEN, &self.token)
            .env("DISPLAY", &self.settings.display)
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
            if std::env::var_os("WDECK_MANAGED").as_deref() == Some(std::ffi::OsStr::new("1"))
                && (!self.native_profile() || self.game_broker_enabled())
            {
                cmd.env("SUPPRESS_STEAM_OVERLAY", "1")
                    .env("SDL_GAMECONTROLLER_IGNORE_DEVICES_EXCEPT", "0x045e/0x028e");
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        cmd
    }

    fn game_broker_enabled(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.game_broker.is_some()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    fn reap_helpers(&mut self) {
        self.children
            .direct()
            .helpers
            .retain_mut(|request| !matches!(request.child.try_wait(), Ok(Some(_))));
    }

    fn reap_bootstrap(&mut self) -> Result<Option<ExitStatus>> {
        let mut children = self.children.direct();
        let Some(child) = children.bootstrap.as_mut() else {
            return Ok(None);
        };
        let status = child
            .try_wait()
            .map_err(|_| LauncherError::SteamUnavailable)?;
        if status.is_some() {
            children.bootstrap = None;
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

    #[cfg(target_os = "linux")]
    #[test]
    fn native_control_arguments_do_not_use_armada_wrapper_flags() {
        let temporary = tempfile::tempdir().unwrap();
        let mut client = fixture_client(temporary.path());
        let args = ["-ifrunning", "-shutdown"];
        let armada = client.control_command(&args);
        assert_eq!(
            armada.get_args().collect::<Vec<_>>(),
            ["-nojoy", "-ifrunning", "-shutdown"]
        );
        assert!(armada
            .get_envs()
            .any(|(key, value)| key == "STEAM_ROOT" && value.is_some()));
        client.native = Some(NativeSession::new(client.root.clone()));
        let native = client.control_command(&args);
        assert_eq!(native.get_args().collect::<Vec<_>>(), args);
        assert!(!native
            .get_envs()
            .any(|(key, value)| key == "STEAM_ROOT" && value.is_some()));
        assert!(native
            .get_envs()
            .any(|(key, value)| key == "DISPLAY" && value == Some(":19".as_ref())));
    }

    #[test]
    fn armada_cold_start_and_requests_share_the_clean_desktop_environment() {
        let temporary = tempfile::tempdir().unwrap();
        let client = fixture_client(temporary.path());
        for request in [
            &[][..],
            &["-ifrunning", "steam://open/library"],
            &["-ifrunning", "steam://rungameid/42"],
            &["-ifrunning", "steam://install/42"],
            &["-ifrunning", "-shutdown"],
        ] {
            let mut cmd = client.control_command(request);
            if request.is_empty() {
                apply_proxy(&mut cmd, &Route::default());
            }
            let mut args = cmd.get_args();
            assert_eq!(args.next(), Some("-nojoy".as_ref()));
            assert!(args.eq(request.iter().map(std::ffi::OsStr::new)));
            let env = cmd.get_envs().collect::<BTreeMap<_, _>>();
            let value = |key: &str| env[std::ffi::OsStr::new(key)];
            assert_eq!(value("WAYLAND_DISPLAY"), None);
            assert_eq!(value("WAYLAND_SOCKET"), None);
            assert_eq!(value("GAMESCOPE_WAYLAND_DISPLAY"), None);
            assert_eq!(value("MOZ_ENABLE_WAYLAND"), Some("0".as_ref()));
            assert_eq!(value("GDK_BACKEND"), Some("x11".as_ref()));
            assert_eq!(value("QT_QPA_PLATFORM"), Some("xcb".as_ref()));
            assert_eq!(value("STEAM_ROOT"), Some(temporary.path().as_os_str()));
            assert_eq!(value("DISPLAY"), Some(":19".as_ref()));
            assert_eq!(value("XDG_SESSION_DESKTOP"), Some("wdeck".as_ref()));
            assert_eq!(value(STEAM_TOKEN), Some(client.token.as_ref()));
        }
    }

    fn armada_child(client: &SteamClient, args: &[&str]) -> (Child, Process) {
        let binary = client.settings.steam_root.join("steam");
        if !binary.exists() {
            assert!(Command::new("/bin/cp")
                .arg("/bin/bash")
                .arg(&binary)
                .status()
                .unwrap()
                .success());
        }
        let mut child = Command::new(&binary)
            .args(["-c", "echo ready; read -r line", "steam"])
            .args(args)
            .env(STEAM_TOKEN, &client.token)
            .env("DISPLAY", &client.settings.display)
            .env("XDG_SESSION_DESKTOP", "wdeck")
            .env_remove("GAMESCOPE_WAYLAND_DISPLAY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        ready(&mut std::io::BufReader::new(child.stdout.take().unwrap()));
        let process = process::info(child.id()).unwrap();
        (child, process)
    }

    #[test]
    fn armada_controls_updaters_and_lookalikes_cannot_take_the_client_lease() {
        let temporary = tempfile::tempdir().unwrap();
        let client = fixture_client(temporary.path());
        for (args, owner, control) in [
            (&["-nojoy"][..], true, false),
            (&["-nojoy", "-ifrunning", "-shutdown"], false, true),
            (&["-nojoy", "-child-update-ui"], false, false),
            (&["-nojoy", "-steamdeck"], false, false),
            (&["-steamdeck"], false, false),
            (&["-nojoy-extra"], false, false),
        ] {
            let (child, p) = armada_child(&client, args);
            let sample = BTreeMap::from([(child.id(), p.clone())]);
            // A matching direct child alone cannot replace the bootstrap.
            assert_eq!(client.status_in(&sample), SteamStatus::External);
            assert_eq!(owns_control(&client.settings, &client.token, &p), control);
            client.children.direct().bootstrap = Some(child);
            assert_eq!(client.owns(&p), owner);
            if owner {
                assert_eq!(
                    client.status_in(&sample),
                    SteamStatus::Ready { client: p.identity }
                );
                let mut stale = p.clone();
                stale.identity.start_ticks += 1;
                assert!(!client.owns(&stale));
                let mut detached = p.clone();
                detached.ppid = 1;
                assert!(!client.owns(&detached));
                assert!(!owns_client(&client.settings, "other", &p));
                let mut other = client.settings.clone();
                other.display = ":77".into();
                assert!(!owns_client(&other, &client.token, &p));
                other = client.settings.clone();
                other.steam_root = temporary.path().join("other");
                assert!(!owns_client(&other, &client.token, &p));
            } else {
                assert_eq!(client.status_in(&sample), SteamStatus::External);
            }
            let mut child = client.children.direct().bootstrap.take().unwrap();
            drop(child.stdin.take());
            child.wait().unwrap();
        }
    }

    fn wait_reaped(id: ProcessIdentity) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while process::info(id.pid).is_some_and(|p| p.identity == id) {
            assert!(Instant::now() < deadline, "unreaped child {id:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn armada_broker_and_client_reject_unregistered_controls_and_detach_without_killing() {
        let root = tempfile::tempdir().unwrap();
        let mut client = fixture_client(root.path());
        let (mut main, p) = armada_child(&client, &["-nojoy"]);
        let args = ["-nojoy", "-ifrunning", "-shutdown"];
        let (mut command, c) = armada_child(&client, &args);
        let (mut other, foreign) = armada_child(&client, &args);
        let (main_gate, command_gate) = (main.stdin.take(), command.stdin.take());
        let broker = crate::steam_game::fixture_owner(
            p.identity,
            client.settings.clone(),
            client.token.clone(),
            client.children.clone(),
        );
        let mut sample = BTreeMap::from([(main.id(), p.clone())]);
        assert!(!broker(&sample));
        client.children.direct().bootstrap = Some(main);
        assert!(broker(&sample));
        sample.insert(command.id(), c.clone());
        assert!(!broker(&sample));
        client.children.direct().helpers.push(ControlRequest {
            child: command,
            identity: Some(c.identity),
        });
        assert!(broker(&sample));
        assert_eq!(
            client.status_with(|| Ok(sample.clone())),
            Ok(SteamStatus::Ready { client: p.identity })
        );
        sample.insert(other.id(), foreign);
        assert!(!broker(&sample));
        assert_eq!(
            client.status_with(|| Ok(sample.clone())),
            Ok(SteamStatus::External)
        );
        sample.remove(&other.id());
        drop(client);
        assert!(!broker(&sample));
        drop(command_gate);
        wait_reaped(c.identity);
        assert!(process::same_process(p.identity));
        drop(main_gate);
        wait_reaped(p.identity);
        assert!(other.try_wait().unwrap().is_none());
        drop(other.stdin.take());
        other.wait().unwrap();
    }

    #[test]
    fn timed_out_command_does_not_turn_into_an_unbounded_client_start() {
        let root = tempfile::tempdir().unwrap();
        let mut client = fixture_client(root.path());
        let (mut child, p) = armada_child(&client, &["-nojoy", "-ifrunning", "-shutdown"]);
        let gate = child.stdin.take();
        client.children.direct().helpers.push(ControlRequest {
            child,
            identity: Some(p.identity),
        });
        let census = || Ok(BTreeMap::from([(p.identity.pid, p.clone())]));
        client.started = Some(Instant::now());
        client.stopping = Some(Instant::now() - STEAM_SHUTDOWN_TIMEOUT);
        assert_eq!(
            client.poll_shutdown_with(census),
            Ok(SteamShutdown::TimedOut)
        );
        for _ in 0..3 {
            assert_eq!(client.status_with(census), Ok(SteamStatus::Stopped));
        }
        assert!(client.has_steam_helpers(&BTreeMap::new()));
        assert!(!client.children.empty());
        assert!(process::same_process(p.identity));
        drop(client);
        drop(gate);
        wait_reaped(p.identity);
    }

    #[test]
    fn shutdown_waits_for_the_direct_command_even_after_the_client_has_gone() {
        let root = tempfile::tempdir().unwrap();
        let mut client = fixture_client(root.path());
        let (mut child, p) = armada_child(&client, &["-nojoy", "-ifrunning", "-shutdown"]);
        let gate = child.stdin.take();
        client.children.direct().helpers.push(ControlRequest {
            child,
            identity: Some(p.identity),
        });
        client.stopping = Some(Instant::now());
        assert_eq!(
            client.poll_shutdown_with(|| Ok(BTreeMap::new())),
            Ok(SteamShutdown::Waiting)
        );
        drop(gate);
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let state = client.poll_shutdown_with(|| Ok(BTreeMap::new())).unwrap();
            if state == SteamShutdown::Complete {
                break;
            }
            assert_eq!(state, SteamShutdown::Waiting);
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(client.children.empty());
        assert!(process::info(p.identity.pid).is_none());
    }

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
        use std::io::{BufReader, Write};

        let mut child = Command::new(binary)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.as_mut().unwrap().write_all(b"ready\n").unwrap();
        ready(&mut BufReader::new(child.stdout.take().unwrap()));
        child
    }

    fn ready(output: &mut impl std::io::BufRead) {
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        assert_eq!(line, "ready\n");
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
    fn cold_game_ui_must_belong_to_the_current_client() {
        let dir = tempfile::tempdir().unwrap();
        let client = fixture_client(dir.path());
        let root = process::info(std::process::id()).unwrap();
        let mut helper = blocked_process(&dir.path().join("steamwebhelper"));
        let p = process::info(helper.id()).unwrap();
        let mut sample =
            BTreeMap::from([(root.identity.pid, root.clone()), (helper.id(), p.clone())]);
        assert!(client.has_client_ui(&sample, root.identity));
        assert!(!client.has_client_ui(
            &sample,
            ProcessIdentity {
                start_ticks: p.identity.start_ticks + 1,
                ..root.identity
            }
        ));
        sample.get_mut(&helper.id()).unwrap().ppid = 0;
        assert!(!client.has_client_ui(&sample, root.identity));
        drop(helper.stdin.take());
        helper.wait().unwrap();
        sample.insert(helper.id(), p);
        assert!(!client.has_client_ui(&sample, root.identity));
    }

    #[test]
    fn an_update_ui_cannot_authorize_restart_or_hide_a_missing_peer() {
        let dir = tempfile::tempdir().unwrap();
        let mut client = fixture_client(dir.path());
        let (mut bootstrap, root) = armada_child(&client, &["-nojoy"]);
        let (mut helper, mut ui) = armada_child(&client, &["-nojoy", "-child-update-ui"]);
        let gate = bootstrap.stdin.take();
        // A verified tree followed by a reparented updater while the
        // original executable exits with a failure, not a restart request.
        ui.ppid = bootstrap.id();
        let sample = BTreeMap::from([(bootstrap.id(), root.clone()), (helper.id(), ui.clone())]);
        client.children.direct().bootstrap = Some(bootstrap);
        assert_eq!(
            client.status_with(|| Ok(sample.clone())),
            Ok(SteamStatus::Starting)
        );
        assert_eq!(client.update_ui, Some((root.identity, ui.identity)));
        assert_eq!(
            client.status_with(|| Ok(BTreeMap::from([(root.identity.pid, root.clone())]))),
            Ok(SteamStatus::External)
        );
        assert_eq!(
            client.status_with(|| Ok(sample.clone())),
            Ok(SteamStatus::Starting)
        );
        drop(gate);
        client.children.wait_for_bootstrap();
        ui.ppid = 1;
        let orphan = BTreeMap::from([(helper.id(), ui.clone())]);
        let mut stale = ui.clone();
        stale.identity.start_ticks += 1;
        assert!(!client.retiring_armada_tree(&BTreeMap::from([(helper.id(), stale)])));
        assert!(client.retiring_armada_tree(&orphan));
        assert_eq!(
            client.status_with(|| Ok(orphan.clone())),
            Ok(SteamStatus::Stopped)
        );
        assert!(client.restart_requested.is_none() && client.children.empty());
        assert_eq!(client.relaunched, 0);
        assert_eq!(
            client.status_with(|| Ok(orphan.clone())),
            Ok(SteamStatus::External)
        );
        drop(helper.stdin.take());
        helper.wait().unwrap();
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
                "printf 'ready\\n'; read -r line; exit 42",
                "steam",
                "-nojoy",
            ])
            .env(STEAM_TOKEN, &client.token)
            .env("DISPLAY", &client.settings.display)
            .env("XDG_SESSION_DESKTOP", "wdeck")
            .env_remove("GAMESCOPE_WAYLAND_DISPLAY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        ready(&mut std::io::BufReader::new(child.stdout.take().unwrap()));
        let p = process::info(child.id()).unwrap();
        let input = child.stdin.take();
        let (mut updater, mut ui) = armada_child(&client, &["-nojoy", "-child-update-ui"]);
        ui.ppid = child.id();
        client.children.direct().bootstrap = Some(child);
        client.started = Some(Instant::now() - START_TIMEOUT);
        // Linux appends " (deleted)" to the running executable during an update.
        fs::remove_file(binary).unwrap();
        let state = client.status_with(|| Ok(BTreeMap::from([(p.identity.pid, p.clone())])));
        assert_eq!(state, Ok(SteamStatus::Starting));
        assert!(client.started.unwrap().elapsed() < START_TIMEOUT);
        let tree = BTreeMap::from([(p.identity.pid, p.clone()), (updater.id(), ui.clone())]);
        assert_eq!(
            client.status_with(|| Ok(tree.clone())),
            Ok(SteamStatus::Starting)
        );
        assert_eq!(client.update_ui, Some((p.identity, ui.identity)));
        client.started = Some(Instant::now() - START_TIMEOUT);
        drop(input);
        client.children.wait_for_bootstrap();
        // Both censuses captured stat before exit. By the time ownership
        // is checked /proc has dropped exe, arguments and environment.
        assert_eq!(
            client.status_with(|| Ok(tree.clone())),
            Ok(SteamStatus::Starting)
        );
        let since = client
            .restart_requested
            .expect("direct child requested restart");
        ui.ppid = 1;
        let orphan = BTreeMap::from([(updater.id(), ui)]);
        assert_eq!(
            client.status_with(|| Ok(orphan.clone())),
            Ok(SteamStatus::Starting)
        );
        assert_eq!(client.restart_requested, Some(since));
        drop(updater.stdin.take());
        updater.wait().unwrap();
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
        client.children.wait_for_bootstrap();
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
        client.children.direct().bootstrap = Some(child);
        assert_eq!(
            client.status_with(|| Ok(BTreeMap::new())),
            Err(LauncherError::SteamNotReady)
        );
        assert!(client.restart_requested.is_none());
        assert!(client.children.bootstrap().is_none());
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

fn armada_session(settings: &SteamSettings, token: &str, client: &Process) -> bool {
    process::environment(client).is_some_and(|env| {
        env.matches(STEAM_TOKEN, token)
            && env.matches("DISPLAY", &settings.display)
            && env.matches("XDG_SESSION_DESKTOP", "wdeck")
            && env.get("GAMESCOPE_WAYLAND_DISPLAY").is_none()
    })
}

fn armada_client_args(client: &Process) -> bool {
    client.matches_args(
        &["-nojoy"],
        &["-steamdeck", "-ifrunning", "-child-update-ui"],
    )
}

fn update_binary(path: &Path) -> bool {
    path.ends_with("steam") || path.ends_with("steam (deleted)")
}

fn update_ui_args(p: &Process) -> bool {
    p.matches_args(&["-child-update-ui"], &["-steamdeck", "-ifrunning"])
}

fn armada_child(settings: &SteamSettings, token: &str, child: &Process) -> bool {
    child.ppid == std::process::id()
        && child.exe().is_some_and(|binary| {
            binary.starts_with(&settings.steam_root)
                && binary.file_name().is_some_and(|name| name == "steam")
        })
        && armada_session(settings, token, child)
}

pub(crate) fn owns_client(settings: &SteamSettings, token: &str, client: &Process) -> bool {
    armada_child(settings, token, client) && armada_client_args(client)
}

#[cfg(target_os = "linux")]
pub(crate) fn owns_control(settings: &SteamSettings, token: &str, control: &Process) -> bool {
    armada_child(settings, token, control)
        && control.matches_args(
            &["-nojoy", "-ifrunning"],
            &["-steamdeck", "-child-update-ui"],
        )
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
    verify_idle_except(steam_root, &[])
}

pub(crate) fn verify_idle_except(steam_root: &Path, planned_apps: &[u32]) -> Result<()> {
    let snapshot = scan_manifests(steam_root)?;
    if snapshot
        .entries
        .iter()
        .any(|manifest| manifest.app_running() && !planned_apps.contains(&manifest.id))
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
