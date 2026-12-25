use crate::{
    app_id,
    catalogue::{default_steam_root, scan_manifests, SteamLibrary},
    game::{executable, sanitize_environment},
    process::{
        self, Process, ProcessEvidence, ProcessIdentity, ProcessMatch, GAME_TOKEN, STEAM_TOKEN,
    },
    LauncherError, Result,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};
use uuid::Uuid;
use wdeck_proxy::{Route, Settings as ProxySettings, SystemProxy, PROXY_KEYS};

const START_TIMEOUT: Duration = Duration::from_secs(180);
pub const STEAM_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(60);
const IDLE_LOG_WINDOW: Duration = Duration::from_secs(5);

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
    token: String,
    bootstrap: Option<Child>,
    started: Option<Instant>,
    relaunched: u8,
    helpers: Vec<ControlRequest>,
    stopping: Option<Instant>,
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
            settings,
            token: Uuid::new_v4().to_string(),
            bootstrap: None,
            started: None,
            relaunched: 0,
            helpers: Vec::new(),
            stopping: None,
        })
    }

    pub fn status(&mut self) -> Result<SteamStatus> {
        self.reap_helpers();
        let (processes, state) = self.census()?;
        match state {
            SteamStatus::External | SteamStatus::Ready { .. } | SteamStatus::Stopping => {
                return Ok(state)
            }
            SteamStatus::Starting | SteamStatus::Stopped => {}
        }
        let bootstrap_status = self.reap_bootstrap()?;
        if bootstrap_status.is_some_and(|status| status.code() == Some(42))
            && self.relaunched < 2
            && !self.has_steam_helpers(&processes)
        {
            let (fresh, state) = self.census()?;
            if state != SteamStatus::Stopped {
                return Ok(state);
            }
            if self.has_steam_helpers(&fresh) {
                return Ok(SteamStatus::Starting);
            }
            self.relaunched += 1;
            self.bootstrap = Some(self.spawn_control(&[])?);
            return Ok(SteamStatus::Starting);
        }
        if self
            .started
            .is_some_and(|started| started.elapsed() >= START_TIMEOUT)
        {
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
                self.token = Uuid::new_v4().to_string();
                self.relaunched = 0;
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
        let owner = if state == SteamStatus::Stopping {
            processes
                .values()
                .find(|process| main_candidate(process))
                .map(|process| process.identity)
                .ok_or(LauncherError::SteamNotReady)?
        } else {
            Self::owner_from(state)?
        };
        Ok(processes
            .values()
            .filter_map(|process| {
                if process.dead() || process.identity.start_ticks < owner.start_ticks {
                    return None;
                }
                if process.identity == owner
                    || steam_helper(process)
                        && (process::is_descendant(&processes, process, owner)
                            || process::environment(process)
                                .is_some_and(|env| env.matches(STEAM_TOKEN, &self.token)))
                {
                    Some(SteamProcess {
                        evidence: process.evidence(ProcessMatch::SteamClient),
                        app_id: None,
                        game_id: None,
                    })
                } else {
                    self.app_process(&processes, owner, process)
                }
            })
            .collect())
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
            if candidates.next().is_some() {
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
            if !self.owns(client) {
                return SteamStatus::External;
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
        main_candidate(root)
            && root.ppid == std::process::id()
            && self.owns(root)
            && processes
                .values()
                .filter(|p| main_candidate(p) && p.identity != root.identity)
                .all(|p| {
                    process::is_descendant(processes, p, root.identity)
                        && self.owns(p)
                        && p.exe() == root.exe()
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
        client.exe().is_some_and(|binary| {
            binary.starts_with(&self.settings.steam_root)
                && binary.file_name().is_some_and(|name| name == "steam")
        }) && client.has_args(&["-steamdeck", "-nojoy"])
            && process::environment(client).is_some_and(|env| {
                env.matches(STEAM_TOKEN, &self.token)
                    && env.matches("DISPLAY", &self.settings.display)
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
        let game = env
            .get("SteamGameId")
            .filter(|value| decimal_game_id(value))
            .map(str::to_owned);
        if app.is_none() && game.is_none() {
            return None;
        }
        if game
            .as_ref()
            .is_some_and(|game| app.as_ref().is_some_and(|app| app != game))
        {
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
            // Steam still blacklists Xbox hardware in its children's SDL
            // environment with -nojoy. Match the xb360 target leased by
            // Armada's controller.py. The session controls exclusive access.
            if std::env::var_os("WDECK_MANAGED").as_deref() == Some(std::ffi::OsStr::new("1")) {
                cmd.env("SUPPRESS_STEAM_OVERLAY", "1")
                    .env("SDL_GAMECONTROLLER_IGNORE_DEVICES_EXCEPT", "0x045e/0x028e");
            }
            let route = ProxySettings::load()
                .and_then(|proxy| proxy.steam_route(&SystemProxy::current()))
                .map_err(|_| LauncherError::SteamProxyInvalid)?;
            let bootstrap_proxy = route.as_ref().is_some_and(|route| route.bootstrap_proxy);
            apply_proxy(
                &mut cmd,
                route.as_ref().map(|route| &route.route),
                bootstrap_proxy,
            );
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

fn apply_proxy(command: &mut Command, route: Option<&Route>, bootstrap_proxy: bool) {
    match route {
        None => {}
        Some(Route::Direct) => {
            for key in PROXY_KEYS {
                command.env_remove(key);
            }
        }
        Some(Route::Http { endpoint, no_proxy }) => {
            for key in PROXY_KEYS {
                command.env(key, endpoint.url());
            }
            command.env("no_proxy", no_proxy).env("NO_PROXY", no_proxy);
            if bootstrap_proxy && !bypasses_steam_updater(no_proxy) {
                command.args(["-bootstrapperproxy", endpoint.authority()]);
            }
        }
    }
}

fn bypasses_steam_updater(no_proxy: &str) -> bool {
    no_proxy.split(',').any(|host| {
        host.trim_end_matches('.')
            .eq_ignore_ascii_case("client-update.steamstatic.com")
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn proxy_environment_and_bootstrap_arguments_follow_the_selected_mode() {
        let mut inherited = Command::new("steam");
        inherited.env("https_proxy", "http://session.example:80");
        apply_proxy(&mut inherited, None, false);
        assert_eq!(inherited.get_envs().count(), 1);
        assert_eq!(inherited.get_args().count(), 0);

        let mut direct = Command::new("steam");
        apply_proxy(&mut direct, Some(&Route::Direct), false);
        let removals = direct.get_envs().collect::<BTreeMap<_, _>>();
        for key in PROXY_KEYS {
            assert_eq!(removals.get(std::ffi::OsStr::new(key)), Some(&None));
        }
        assert_eq!(direct.get_args().count(), 0);

        for (bootstrap, bypass, expected_arg) in [
            (true, "localhost,127.0.0.1", true),
            (false, "localhost,127.0.0.1", false),
            (true, "localhost,CLIENT-UPDATE.STEAMSTATIC.com", false),
            (true, "localhost,steamstatic.com", true),
            (false, "*", false),
        ] {
            let route = Route::Http {
                endpoint: "http://steam-proxy.example:7890".parse().unwrap(),
                no_proxy: bypass.into(),
            };
            let mut command = Command::new("steam");
            apply_proxy(&mut command, Some(&route), bootstrap);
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

fn main_candidate(process: &Process) -> bool {
    !process.dead() && process.comm == "steam"
}

fn steam_helper(process: &Process) -> bool {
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
