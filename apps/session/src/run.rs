//! Process ownership is resolved off the UI and input paths. A launcher PID
//! exiting does not imply the end of the application.
#[cfg(test)]
mod desktop_tests;
#[cfg(test)]
mod steam_list_tests;
#[cfg(test)]
mod steam_runtime_tests;
use crate::db::{Paths, Record};
use crate::switch_tasks::{DesktopRun, ExitProof, Permit, Probe, SteamClose, Verdict};
use crate::updater::banana::Ticket;
use crossbeam_channel::{bounded, Receiver, Sender};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;
use wdeck_launcher::{
    self as launch, ProcessIdentity as Process, ProcessMatch, SteamClient, SteamSettings,
    SteamShutdown, SteamStatus,
};
use wdeck_protocol::Runner;

pub const LAUNCH_TIMEOUT: Duration = Duration::from_secs(90);
const EXPIRED: &str = "启动准备超时，已取消";
pub struct InstallPage {
    pub url: url::Url,
    pub existing: Option<Uuid>,
}

pub enum Start {
    CloseNested {
        task: String,
        run: Uuid,
        switch: Option<(Permit, Sender<Verdict>)>,
    },
    Terminate {
        deadline: Instant,
        task: String,
        run: Uuid,
        steam: Option<String>,
        permit: Option<Permit>,
    },
    Game(Box<Record>, Instant, Option<Ticket>),
    Desktop(wdeck_browse::DesktopApp, Instant, Option<InstallPage>),
    Client,
    SteamLibrary(Instant),
    SteamListInstall(Box<crate::steam_list::Install>),
    Steam {
        task: String,
        app: String,
        installed: bool,
        expected_root: Option<launch::SteamRoot>,
        deadline: Instant,
    },
    ShutdownSteam {
        busy: bool,
        restart: Option<(Instant, Box<crate::updater::SteamRestart>)>,
        switch: Option<SteamClose>,
    },
    SwitchProbe {
        probe: Probe,
        permit: Option<Permit>,
        reply: Sender<Verdict>,
    },
    SwitchExitProof {
        proof: ExitProof,
        reply: Sender<Verdict>,
    },
    SwitchWindowSeat {
        permit: Permit,
        reply: Sender<Result<Instant, &'static str>>,
    },
    RestoreDesktops(Vec<DesktopRun>),
    Stop,
}
pub enum Update {
    Freezer(String, Uuid, Box<launch::GameFreezer>),
    Controller(String, crate::gamepads::Binding),
    Resources(String, wdeck_launcher::ResourceGroup),
    Nested(String, Uuid),
    StopOffer(String, Option<Uuid>),
    EndResult {
        deadline: Instant,
        task: String,
        run: Uuid,
        result: launch::Result<launch::EndDelivery>,
    },
    Warning(&'static str),
    LocalCensusLost(bool),
    SteamProofLost {
        isolation_lost: bool,
    },
    SteamWatch(Box<launch::steam_update::Watch>),
    SteamStarting,
    SteamRestartReady(Instant),
    SteamCloseFailed(&'static str),
    Dispatched(String),
    GameStarted(String),
    InstallSubmitted(Option<&'static str>),
    SteamListSubmitted(crate::steam_list::Receipt, Option<&'static str>),
    Processes {
        task: String,
        run: Option<Uuid>,
        members: Vec<Process>,
    },
    Finished(String),
    LocalExited {
        task: String,
        run: Uuid,
    },
    DesktopRun {
        task: String,
        run: Option<DesktopRun>,
    },
    DesktopsRestored(Vec<DesktopRun>),
    Error(String, &'static str),
    RuntimeRejected(String, launch::LauncherError),
    Steam {
        ready: bool,
        lease: launch::SteamClientLease,
        clients: Vec<Process>,
        games: HashMap<String, Vec<Process>>,
        unassigned_steam: Vec<Process>,
        isolated: Vec<launch::SteamRun>,
    },
    ProjectionUnavailable {
        task: String,
        run: Uuid,
    },
    PlayerSettled {
        task: String,
        run: Uuid,
        result: Result<(), &'static str>,
    },
}
pub struct Runtime {
    pub requests: Sender<Start>,
    pub messages: Receiver<Update>,
    retired: Receiver<()>,
    window_updates: WindowUpdates,
    // The last observed bootstrap state. It grants no window or shutdown rights.
    pub(super) steam_starting: bool,
}

type WindowSnapshot = Arc<Mutex<Option<Vec<Process>>>>;

struct WindowUpdates {
    latest: WindowSnapshot,
    wake: Sender<()>,
}

impl WindowUpdates {
    fn new() -> (Self, WindowSnapshot, Receiver<()>) {
        let (wake, ready) = bounded(1);
        let latest = WindowSnapshot::default();
        (
            Self {
                latest: latest.clone(),
                wake,
            },
            latest,
            ready,
        )
    }

    fn publish(&self, mut processes: Vec<Process>) {
        processes.sort_unstable_by_key(|id| (id.pid, id.start_ticks));
        processes.dedup();
        *self.latest.lock().unwrap() = Some(processes);
        // A full channel already has a wakeup for the latest snapshot.
        let _ = self.wake.try_send(());
    }
}
struct Native {
    handle: launch::LaunchedGame,
    _ticket: Option<Ticket>,
    imported_conflict: bool,
    owned: bool,
    guard: wdeck_saves::InstallGuard,
    roots: wdeck_saves::SaveRoots,
    empty: Option<Instant>,
    last: Vec<Process>,
    controller_members: Vec<Process>,
    offer: Option<Uuid>,
    retry_offer: Option<(Instant, Duration)>,
}
impl Native {
    fn publish_controller(&mut self, key: &str, members: Vec<Process>, tx: &Sender<Update>) {
        if members == self.controller_members {
            return;
        }
        self.controller_members.clone_from(&members);
        if let Some(pad) = self.handle.gamepad() {
            let _ = tx.send(Update::Controller(
                key.to_owned(),
                crate::gamepads::Binding {
                    run: self.handle.identity().run_id,
                    pad,
                    members,
                    can_freeze: false,
                },
            ));
        }
    }

    // Scope membership and observable run PIDs can change independently.
    // Back off while the proof is unavailable, then republish on recovery.
    fn refresh_offer(&mut self, key: &str, changed: bool, tx: &Sender<Update>) {
        let now = Instant::now();
        let retry = if changed {
            Duration::from_secs(1)
        } else {
            let Some((due, interval)) = self.retry_offer else {
                return;
            };
            if due > now {
                return;
            }
            (interval * 2).min(Duration::from_secs(8))
        };
        let eligible = !self.last.is_empty() && self.handle.resources().is_some();
        let next = (eligible && self.handle.can_terminate()).then(|| self.handle.identity().run_id);
        self.retry_offer = (eligible && next.is_none()).then(|| (Instant::now() + retry, retry));
        if self.offer != next {
            self.offer = next;
            let _ = tx.send(Update::StopOffer(key.to_owned(), next));
        }
    }
}
#[derive(Clone)]
struct SteamOpen {
    task: String,
    app: String,
    installed: bool,
    expected_root: Option<launch::SteamRoot>,
    deadline: Instant,
}
impl SteamOpen {
    fn verify_root(&self) -> launch::Result<()> {
        if launch::gamescope_x86()
            && self
                .expected_root
                .as_ref()
                .is_none_or(|expected| launch::steam_root_state().ready() != Some(expected))
        {
            return Err(launch::LauncherError::SteamLibraryChanged);
        }
        Ok(())
    }

    fn dispatch(
        &self,
        client: &mut SteamClient,
        lease: &launch::SteamClientLease,
    ) -> launch::Result<()> {
        self.verify_root()?;
        if let Some(expected) = &self.expected_root {
            if lease.root != *expected {
                return Err(launch::LauncherError::SteamLibraryChanged);
            }
            let app = launch::app_id(&self.app)?;
            if self.installed {
                let now = launch::SteamPresence::for_app(expected.path(), app)?;
                now.verify_installed(app, self.deadline)?;
                self.verify_root()?;
            } else {
                return client.install_in_client(
                    app,
                    expected.path(),
                    lease.client,
                    self.deadline,
                    || {
                        let now = launch::SteamPresence::for_app(expected.path(), app)?;
                        now.verify_absent(app, self.deadline)
                            .map_err(|_| launch::LauncherError::SteamLibraryChanged)?;
                        self.verify_root()
                    },
                );
            }
        }
        if self.installed {
            client
                .open_app_for(lease, &self.app, self.deadline)
                .map(|_| ())
        } else {
            client.show_install_for(lease, &self.app, self.deadline)
        }
    }

    fn result(self, error: Option<&'static str>) -> Update {
        if !self.installed {
            Update::InstallSubmitted(error)
        } else if let Some(why) = error {
            Update::Error(self.task, why)
        } else {
            Update::Dispatched(self.task)
        }
    }
}
#[derive(Clone, Default, PartialEq)]
struct SteamGroups {
    clients: Vec<Process>,
    games: HashMap<String, Vec<Process>>,
    unassigned_steam: Vec<Process>,
}

struct SteamBinding {
    app: String,
    members: Vec<Process>,
    can_freeze: bool,
}

impl SteamGroups {
    fn observe(
        processes: Vec<launch::SteamProcess>,
        isolated_members: impl IntoIterator<Item = Process>,
    ) -> Self {
        let isolated = isolated_members.into_iter().collect::<HashSet<_>>();
        let mut groups = Self::default();
        for process in processes {
            let identity = process.evidence.identity;
            match process.evidence.matched_by {
                ProcessMatch::SteamClient => groups.clients.push(identity),
                ProcessMatch::SteamApp => {
                    if let Some(app) = process.app_id.filter(|id| launch::app_id(id).is_ok()) {
                        groups.games.entry(app).or_default().push(identity);
                    } else if process
                        .game_id
                        .as_deref()
                        .is_some_and(|id| id.parse::<u64>().is_ok_and(|id| id != 0))
                        && !isolated.contains(&identity)
                    {
                        // A process in a game context alone can still be a launcher.
                        // The session corroborates this observation with a main window.
                        groups.unassigned_steam.push(identity);
                    }
                }
                _ => {}
            }
        }
        groups
            .unassigned_steam
            .sort_unstable_by_key(|p| (p.pid, p.start_ticks));
        groups.unassigned_steam.dedup();
        groups
    }
}
#[derive(Default)]
struct Steam {
    client: Option<SteamClient>,
    retired_commands: std::sync::Weak<()>,
    lease: Option<launch::SteamClientLease>,
    live: bool,
    ready: bool,
    shutdown: bool,
    restart: Option<Instant>,
    switch_close: Option<Sender<Verdict>>,
    pending: Option<SteamOpen>,
    library: Option<Instant>,
    last: Option<SteamGroups>,
    verified: HashMap<Uuid, SteamBinding>,
}

// A wedged inner X server must not stall process tracking or save discovery. Run a
// single, time-limited X11 query without any of the UI control sockets.
fn request_inner_close(
    target: launch::NestedWindows,
    switch: bool,
    authorize: impl FnOnce() -> bool,
) -> bool {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Ok(data) = serde_json::to_vec(&(target.display, target.owners, switch)) else {
        return false;
    };
    if data.len() > 64 * 1024 {
        return false;
    }
    let Ok(mut child) = Command::new("/usr/bin/timeout")
        .args(["-k", "1", "3"])
        .arg(exe)
        .arg("--close-inner")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let sent = child
        .stdin
        .take()
        .is_some_and(|mut pipe| authorize() && pipe.write_all(&data).is_ok());
    child.wait().is_ok_and(|s| s.success()) && sent
}

pub(super) fn deliver_inner_close() -> anyhow::Result<()> {
    use std::io::Read;
    let (display, owners, switch): (String, Vec<Process>, bool) =
        serde_json::from_reader(std::io::stdin().take(64 * 1024 + 1))?;
    let identities: Vec<_> = owners.iter().map(|p| (p.pid, p.start_ticks)).collect();
    if switch {
        wdeck_platform::close_inner_window_for_switch(&display, &identities)
    } else {
        wdeck_platform::close_inner_window(&display, &identities)
    }
    .map_err(anyhow::Error::msg)
}
pub(crate) fn reason(e: launch::LauncherError) -> &'static str {
    use launch::LauncherError::*;
    match e {
        SaveIsolation => ISOLATION_FAILED,
        ControllerIsolation => "无法建立独立手柄环境，请检查 Bubblewrap",
        RuntimeUnavailable if launch::gamescope_x86() => {
            "未找到完整的 Proton 和 Steam Linux Runtime，请在运行器检查中查看"
        }
        RuntimeUnavailable => "未找到可用的 Proton ARM64 和 Steam Linux Runtime 4",
        RuntimeApprovalRequired => "请先在运行设置中确认 Proton 运行器",
        RuntimeUpdating => "运行器正在更新，请稍后重试",
        RuntimeChanged => "运行器版本已变化，请在运行设置中重新确认",
        PrefixUnavailable => "无法打开独立前缀",
        InstallBusy => "该安装已在使用",
        InvalidWorkingDirectory => "工作目录不可用",
        InvalidEntry | InvalidInstall => "游戏位置或启动程序不可用",
        InvalidArguments => "启动参数无效",
        InvalidLocale => "无法准备所选语言，请检查运行库或切换为跟随系统",
        SteamExternalClient => "检测到其他会话的 Steam，未接管该实例",
        SystemUpdating => crate::update_guard::BUSY,
        SystemActivityUnknown => crate::update_guard::UNKNOWN,
        SteamBusy => "Steam 正在下载、更新或同步",
        SteamActiveGame => "请先退出 Steam 游戏",
        SteamActivityUnknown => "暂时不能确认 Steam 是否已空闲",
        SteamLibraryChanged => "Steam 库或安装状态已变化，请重新检查",
        SteamNotReady => "Steam 仍在启动或退出",
        SteamUnavailable => "未找到可用的 Steam 客户端",
        SteamProxyInvalid => "Steam 代理配置不可用，请检查网络代理设置",
        InvalidGraphics | GraphicsUnavailable => "当前合成器不支持所选缩放，请恢复默认值",
        _ => "启动失败，未获得有效的进程标识",
    }
}
enum GameOpenError {
    Text(&'static str),
    Runtime(launch::LauncherError),
}

impl From<&'static str> for GameOpenError {
    fn from(message: &'static str) -> Self {
        Self::Text(message)
    }
}

const ISOLATION_FAILED: &str =
    "无法安全映射存档。请检查同目录的链接、特殊文件和文件数量，或在存档管理中排除该组。";

pub(crate) fn owned_game(g: &wdeck_workflow::Installation) -> bool {
    g.managed_location()
        && g.managed
            .as_ref()
            .is_some_and(|library| library.origin.open_verified(&library.root).is_ok())
}

fn save_mounts(data: &wdeck_saves::player::Report) -> Vec<launch::SaveMount<'_>> {
    data.binds
        .iter()
        .map(|b| launch::SaveMount {
            source: &b.source,
            target: &b.target,
            directory: b.directory,
        })
        .collect()
}

pub(crate) fn preview_projection(
    id: Uuid,
    roots: &wdeck_saves::SaveRoots,
    data: &wdeck_saves::player::Report,
    owned: bool,
) -> launch::Result<()> {
    launch::preview_save_mounts(
        id,
        &roots.game,
        roots.prefix.as_deref(),
        &save_mounts(data),
        owned,
    )
}

fn start_game(
    paths: &Paths,
    r: &Record,
    deadline: Instant,
    ticket: Option<Ticket>,
) -> Result<Native, GameOpenError> {
    let g = &r.install;
    if Instant::now() >= deadline {
        return Err(EXPIRED.into());
    }
    if !g.verify_origin() {
        return Err("游戏目录或存储卷已变化，请检查原位置".into());
    }
    let prepared = ticket.as_ref().map(|t| t.runner(paths, r)).transpose()?;
    let roots = r.roots(paths);
    if matches!(g.runner, Runner::Steam) || r.steam.is_some() {
        return Err("Steam 安装需要官方客户端".into());
    }
    let store = wdeck_saves::SaveStore::open(&paths.saves).map_err(|_| "无法打开存档目录")?;
    let guard = store
        .lock_for(g.id, &roots, g.origin.as_ref())
        .map_err(|_| "存档占用或目录已变化")?;
    let owned = owned_game(g);
    let data = store
        .player(&guard, &roots)
        .and_then(|player| player.prepare_launch(owned, &Default::default()))
        .map_err(|_| "无法安全分离存档，请检查存档管理")?;
    let mounts = save_mounts(&data);
    let runner = match g.runner {
        Runner::Proton => launch::Runner::proton_for_current_session(
            launch::default_steam_root().ok_or_else(|| {
                if launch::gamescope_x86() {
                    GameOpenError::Runtime(launch::LauncherError::RuntimeUnavailable)
                } else {
                    "未找到运行器目录".into()
                }
            })?,
        ),
        Runner::Native => launch::Runner::Native,
        Runner::Emulated(wdeck_protocol::PlatformId::Switch2) => {
            prepared.ok_or("请先检查运行器并准备游戏")?
        }
        Runner::Java => launch::Runner::Java {
            executable: if r.options.java.is_empty() {
                "/usr/bin/java".into()
            } else {
                r.options.java.clone().into()
            },
        },
        Runner::Steam => return Err("Steam 安装需要官方客户端".into()),
    };
    let entry = g
        .relative_entry()
        .map_err(|_| "入口不在游戏目录内")?
        .to_path_buf();
    let s = launch::LaunchSpec {
        install_id: g.id,
        install_root: g.root.clone(),
        entry,
        runner,
        working_dir: (ticket.is_none() && !r.options.working_dir.is_empty())
            .then(|| PathBuf::from(&r.options.working_dir)),
        args: if ticket.is_some() {
            vec![]
        } else {
            shlex::split(&r.options.args).ok_or("启动参数中有未闭合的引号")?
        },
        locale: (ticket.is_none() && !r.options.locale.is_empty())
            .then(|| r.options.locale.clone()),
        prefix_root: paths.prefixes.clone(),
        expected_runtime: r.options.runtime.clone(),
        cgroup: None,
    };
    let handle = launch::launch_with_saves(&s, &r.options.graphics, 1920, 1080, &mounts, || {
        if !g.verify_origin() {
            return Err(launch::LauncherError::InvalidInstall);
        }
        if Instant::now() >= deadline {
            return Err(launch::LauncherError::LaunchFailed);
        }
        Ok(())
    })
    .map_err(|e| {
        if Instant::now() >= deadline {
            EXPIRED.into()
        } else if ticket.is_some() && matches!(e, launch::LauncherError::RuntimeUnavailable) {
            "Banana 运行器不可用，请在更新中心检查".into()
        } else if launch::gamescope_x86()
            && matches!(
                e,
                launch::LauncherError::RuntimeUnavailable
                    | launch::LauncherError::RuntimeUpdating
                    | launch::LauncherError::RuntimeChanged
                    | launch::LauncherError::RuntimeApprovalRequired
            )
        {
            GameOpenError::Runtime(e)
        } else {
            reason(e).into()
        }
    })?;
    Ok(Native {
        handle,
        _ticket: ticket,
        imported_conflict: !data.conflicts.is_empty(),
        owned,
        guard,
        roots,
        empty: None,
        last: vec![],
        controller_members: vec![],
        retry_offer: None,
        offer: None,
    })
}
fn desktop_token(id: Process) -> Option<Uuid> {
    use std::io::Read;
    if launch::inspect_process(id.pid).ok() != Some(id) {
        return None;
    }
    let file = fs::File::open(format!("/proc/{}/environ", id.pid)).ok()?;
    let mut buf = vec![];
    file.take(192 * 1024).read_to_end(&mut buf).ok()?;
    let token = buf.split(|&b| b == 0).find_map(|entry| {
        let bytes = entry.strip_prefix(b"WDECK_APP_RUN_ID=")?;
        let token = Uuid::try_parse_ascii(bytes).ok()?;
        (bytes
            == token
                .hyphenated()
                .encode_lower(&mut Uuid::encode_buffer())
                .as_bytes())
        .then_some(token)
    })?;
    (launch::inspect_process(id.pid).ok() == Some(id)).then_some(token)
}

fn desktop_processes(
    windows: &[Process],
    mut read: impl FnMut(Process) -> Option<Uuid>,
) -> HashMap<Uuid, Vec<Process>> {
    let mut groups = HashMap::<_, Vec<_>>::new();
    for &process in windows {
        if let Some(token) = read(process) {
            groups.entry(token).or_default().push(process);
        }
    }
    groups
}
impl Steam {
    fn terminate_game(
        &self,
        task: &str,
        app: &str,
        run: Uuid,
        deadline: Instant,
        permit: Option<&Permit>,
    ) -> launch::Result<launch::EndDelivery> {
        use launch::LauncherError::{ProcessUnavailable, SteamNotReady};

        if !self.live || !self.ready || self.shutdown {
            return Err(SteamNotReady);
        }
        if crate::db::steam_id(app).is_none_or(|id| id.to_string() != task) {
            return Err(ProcessUnavailable);
        }
        let lease = self.lease.as_ref().ok_or(SteamNotReady)?;
        if permit.is_some_and(|permit| permit.steam.as_ref() != Some(lease)) {
            return Err(SteamNotReady);
        }
        let groups = self.last.as_ref().ok_or(ProcessUnavailable)?;
        let group = groups.games.get(app).ok_or(ProcessUnavailable)?;
        let binding = self.verified.get(&run).ok_or(ProcessUnavailable)?;
        if !groups.clients.contains(&lease.client)
            || binding.app != app
            || !binding.can_freeze
            || binding.members.is_empty()
            || !binding.members.iter().all(|member| group.contains(member))
        {
            return Err(ProcessUnavailable);
        }
        self.client
            .as_ref()
            .ok_or(SteamNotReady)?
            .terminate_game_checked(lease, app, run, deadline, || {
                permit.is_none_or(Permit::active)
            })
    }

    fn init(&mut self) -> launch::Result<&mut SteamClient> {
        if self.retired_commands.strong_count() != 0 {
            return Err(launch::LauncherError::SteamBusy);
        }
        if self.client.is_none() {
            self.client = Some(SteamClient::new(SteamSettings::for_current_session()?)?);
        }
        Ok(self.client.as_mut().unwrap())
    }
    fn start_client(&mut self, tx: &Sender<Update>) -> launch::Result<SteamStatus> {
        let lease = self.lease.clone();
        let follow_existing = launch::gamescope_x86() && self.live;
        let client = self.init()?;
        if follow_existing {
            if let Some(lease) = lease {
                client.require_ready(&lease)?;
                return Ok(SteamStatus::Ready {
                    client: lease.client,
                });
            }
            return match client.status()? {
                state @ (SteamStatus::Ready { .. } | SteamStatus::Starting) => Ok(state),
                _ => Err(launch::LauncherError::SteamExternalClient),
            };
        }
        let state = client.start()?;
        if let Some(watch) = client.take_update_watch() {
            let _ = tx.send(Update::SteamWatch(Box::new(watch)));
        }
        // start() can reap an updater and start its replacement before the
        // next poll. Retire the old requests before queuing one for this boot.
        if lease.is_some_and(|old| match state {
            SteamStatus::Starting => launch::process_exited(old.client),
            SteamStatus::Ready { client } => client != old.client,
            _ => false,
        }) {
            self.retire_previous(tx);
        }
        Ok(state)
    }

    fn start(&mut self, game: Option<SteamOpen>, tx: &Sender<Update>) -> launch::Result<()> {
        if self.shutdown || game.is_some() && self.pending.is_some() {
            return Err(launch::LauncherError::SteamBusy);
        }
        if let Some(request) = &game {
            request.verify_root()?;
        }
        let state = self.start_client(tx)?;
        if game.is_none() {
            if let SteamStatus::Ready { client } = state {
                self.init()?
                    .open_library_before(client, Instant::now() + LAUNCH_TIMEOUT)?;
            }
        }
        if state == SteamStatus::Starting {
            self.starting(tx);
        }
        self.live = true;
        if game.is_some() {
            self.pending = game;
        }
        Ok(())
    }
    fn open_library(&mut self, deadline: Instant, tx: &Sender<Update>) -> launch::Result<()> {
        if self.shutdown || Instant::now() >= deadline {
            return Err(launch::LauncherError::SteamNotReady);
        }
        match self.start_client(tx)? {
            SteamStatus::Ready { client } => self.init()?.open_library_before(client, deadline)?,
            SteamStatus::Starting => {
                self.library = Some(deadline);
                self.starting(tx);
            }
            _ => return Err(launch::LauncherError::SteamNotReady),
        }
        self.live = true;
        Ok(())
    }

    fn install_from_list(&mut self, request: &crate::steam_list::Install) -> launch::Result<()> {
        if self.shutdown || self.pending.is_some() || !request.live() {
            return Err(launch::LauncherError::SteamNotReady);
        }
        let Some(client) = self.client.as_mut() else {
            return Err(launch::LauncherError::SteamNotReady);
        };
        if launch::gamescope_x86() {
            let lease = self
                .lease
                .as_ref()
                .filter(|lease| {
                    lease.client == request.receipt.client && lease.root.path() == request.root()
                })
                .ok_or(launch::LauncherError::SteamActivityUnknown)?;
            if launch::steam_root_state().ready() != Some(&lease.root) {
                return Err(launch::LauncherError::SteamActivityUnknown);
            }
        }
        request.verify()?;
        client.install_in_client(
            request.receipt.app,
            request.root(),
            request.receipt.client,
            request.deadline,
            || request.claim(),
        )
    }

    fn invalidate(&mut self, tx: &Sender<Update>) {
        let isolation_lost = !self.verified.is_empty();
        self.verified.clear();
        // Never retire tasks on a failed census. Invalidate the comparison
        // cache so a successful *identical* census also restores evidence.
        let census_lost = self.last.take().is_some_and(|groups| {
            self.ready || !groups.games.is_empty() || !groups.unassigned_steam.is_empty()
        });
        if isolation_lost || census_lost {
            let _ = tx.send(Update::SteamProofLost { isolation_lost });
        }
    }
    fn starting(&mut self, tx: &Sender<Update>) {
        self.invalidate(tx);
        if !self.live || self.ready {
            self.ready = false;
            let _ = tx.send(Update::SteamStarting);
        }
    }
    fn close(
        &mut self,
        busy: bool,
        restart: Option<(Instant, Box<crate::updater::SteamRestart>)>,
        tx: &Sender<Update>,
    ) -> launch::Result<()> {
        self.close_with(busy, restart, None, tx)
    }

    fn close_with(
        &mut self,
        busy: bool,
        restart: Option<(Instant, Box<crate::updater::SteamRestart>)>,
        switch: Option<SteamClose>,
        tx: &Sender<Update>,
    ) -> launch::Result<()> {
        if restart.as_ref().is_some_and(|(deadline, offer)| {
            *deadline <= Instant::now()
                || !self.ready
                || self.shutdown
                || self.lease.as_ref() != Some(&offer.lease)
                || switch.is_some()
        }) {
            return Err(launch::LauncherError::SteamNotReady);
        }
        if self.shutdown {
            return if switch.is_some() {
                Err(launch::LauncherError::SteamNotReady)
            } else {
                Ok(())
            };
        }
        let active = self.pending.is_some() || busy;
        let state = if let Some((deadline, offer)) = &restart {
            self.init()?.shutdown_checked_for(
                &offer.lease,
                active,
                crate::update_guard::check,
                || {
                    if Instant::now() < *deadline && offer.current() {
                        Ok(())
                    } else {
                        Err(launch::LauncherError::SteamNotReady)
                    }
                },
            )?
        } else if let Some(request) = switch {
            if !self.ready || self.lease.as_ref() != Some(&request.steam) {
                return Err(launch::LauncherError::SteamExternalClient);
            }
            let state = self.init()?.shutdown_checked_for(
                &request.steam,
                active,
                || {
                    crate::update_guard::check()?;
                    if request.permit.active() {
                        Ok(())
                    } else {
                        Err(launch::LauncherError::SteamNotReady)
                    }
                },
                || {
                    if Instant::now() < request.deadline && request.permit.current() {
                        Ok(())
                    } else {
                        Err(launch::LauncherError::SteamNotReady)
                    }
                },
            )?;
            self.switch_close = Some(request.receipt);
            state
        } else {
            self.init()?
                .shutdown_checked(active, crate::update_guard::check)?
        };
        // Only a shutdown actually dispatched to the verified client can
        // authorize restarting. An already stopped client is not a receipt.
        if state == SteamShutdown::Requested {
            self.restart = restart.map(|(deadline, _)| deadline);
        }
        self.shutdown_state(state, tx);
        Ok(())
    }
    fn detach(&mut self, tx: &Sender<Update>) {
        self.finish(tx, None);
    }
    fn finish(&mut self, tx: &Sender<Update>, restart: Option<Instant>) {
        let was_live = self.live || self.ready || self.shutdown;
        self.library = None;
        if let Some(request) = self.pending.take() {
            let _ = tx.send(request.result(Some("Steam 未能完成启动")));
        }
        self.switch_result(Err("Steam 客户端失去归属，无法确认已退出"));
        let retired_commands = self
            .client
            .take()
            .map(SteamClient::detach)
            .unwrap_or_else(|| std::mem::take(&mut self.retired_commands));
        *self = Self {
            retired_commands,
            ..Self::default()
        };
        if was_live {
            let _ = tx.send(match restart {
                Some(ticket) => Update::SteamRestartReady(ticket),
                None => Update::Finished("steam".into()),
            });
        }
    }
    fn failed(&mut self, tx: &Sender<Update>, task: String, error: launch::LauncherError) {
        if error == launch::LauncherError::SteamExternalClient {
            self.detach(tx);
        }
        let _ = tx.send(Update::Error(task, reason(error)));
    }
    // A background census or close request does not own a pending launch.
    // Only an explicit detach can invalidate the old client's game groups.
    fn monitor_failed(&mut self, tx: &Sender<Update>, error: launch::LauncherError) {
        self.invalidate(tx);
        if error == launch::LauncherError::SteamExternalClient
            || (launch::gamescope_x86()
                && !self.ready
                && error == launch::LauncherError::SteamNotReady)
        {
            self.detach(tx);
        }
        let _ = tx.send(Update::Warning(reason(error)));
    }
    fn close_failed(&mut self, tx: &Sender<Update>, error: launch::LauncherError) {
        if error == launch::LauncherError::SteamExternalClient {
            self.detach(tx);
        }
        let _ = tx.send(Update::SteamCloseFailed(reason(error)));
    }
    fn switch_result(&mut self, result: Verdict) {
        if let Some(reply) = self.switch_close.take() {
            let _ = reply.try_send(result);
        }
    }
    fn shutdown_state(&mut self, state: SteamShutdown, tx: &Sender<Update>) {
        match state {
            SteamShutdown::Requested | SteamShutdown::Waiting => self.shutdown = true,
            SteamShutdown::Complete => {
                let reply = self.switch_close.take();
                self.finish(tx, self.restart);
                if let Some(reply) = reply {
                    let _ = reply.try_send(Ok(()));
                }
            }
            SteamShutdown::TimedOut => {
                self.shutdown = false;
                self.restart = None;
                let message = "Steam 尚未退出，已停止等待";
                self.switch_result(Err(message));
                let _ = tx.send(Update::SteamCloseFailed(message));
            }
        }
    }
    fn retire_previous(&mut self, tx: &Sender<Update>) {
        self.lease = None;
        self.library = None;
        if let Some(request) = self.pending.take() {
            let _ = tx.send(request.result(Some("Steam 客户端已更换，请重新打开游戏")));
        }
        self.invalidate(tx);
    }
    fn poll(&mut self, tx: &Sender<Update>) -> launch::Result<()> {
        self.expire_pending(tx, Instant::now());
        if !self.live {
            return Ok(());
        }
        if self.shutdown {
            let result = self.init()?.poll_shutdown()?;
            self.shutdown_state(result, tx);
            return Ok(());
        }
        let Some(client) = self.client.as_mut() else {
            return Ok(());
        };
        let observation =
            if self.lease.is_none() && self.pending.as_ref().is_some_and(|r| r.installed) {
                client.observe_for_game_start()?
            } else {
                client.observe()?
            };
        if let Some(watch) = client.take_update_watch() {
            let _ = tx.send(Update::SteamWatch(Box::new(watch)));
        }
        match observation.status {
            SteamStatus::Starting => {
                if self.lease.is_some() {
                    if launch::gamescope_x86() {
                        return Err(launch::LauncherError::SteamExternalClient);
                    }
                    self.retire_previous(tx);
                }
                self.starting(tx);
                return Ok(());
            }
            SteamStatus::Stopping => {
                self.invalidate(tx);
                return Ok(());
            }
            SteamStatus::External => return Err(launch::LauncherError::SteamExternalClient),
            SteamStatus::Stopped => {
                self.detach(tx);
                return Ok(());
            }
            SteamStatus::Ready { .. } => {}
        }
        let Some(lease) = observation.lease else {
            return Err(launch::LauncherError::SteamNotReady);
        };
        if self
            .lease
            .as_ref()
            .is_some_and(|previous| *previous != lease)
        {
            if launch::gamescope_x86() {
                return Err(launch::LauncherError::SteamExternalClient);
            }
            self.retire_previous(tx);
        }
        self.lease = Some(lease.clone());
        let client = self
            .client
            .as_mut()
            .ok_or(launch::LauncherError::SteamNotReady)?;
        if let Some(deadline) = self.library.take() {
            if let Err(error) = client.open_library_for(&lease, deadline) {
                if error == launch::LauncherError::SteamExternalClient {
                    return Err(error);
                }
                let _ = tx.send(Update::Warning(reason(error)));
            }
        }
        if let Some(request) = self.pending.take() {
            let action = if Instant::now() >= request.deadline {
                Err(launch::LauncherError::SteamNotReady)
            } else {
                request.dispatch(client, &lease)
            };
            if let Err(e) = action {
                if e == launch::LauncherError::SteamExternalClient {
                    self.pending = Some(request);
                    return Err(e);
                }
                if e == launch::LauncherError::SteamNotReady && Instant::now() < request.deadline {
                    self.pending = Some(request);
                } else {
                    let message = if Instant::now() >= request.deadline {
                        EXPIRED
                    } else {
                        reason(e)
                    };
                    let _ = tx.send(request.result(Some(message)));
                }
            } else {
                let _ = tx.send(request.result(None));
            }
        }
        let isolated = observation.isolated;
        let groups = SteamGroups::observe(
            observation.processes,
            isolated.iter().flat_map(|run| run.members.iter().copied()),
        );
        let changed = isolated.len() != self.verified.len()
            || isolated.iter().any(|run| {
                run.freezer.is_some()
                    || self.verified.get(&run.run_id).is_none_or(|binding| {
                        binding.app != run.app_id
                            || binding.members != run.members
                            || binding.can_freeze != run.can_freeze
                    })
            });
        if changed || self.last.as_ref() != Some(&groups) || !self.ready {
            if crate::enabled("WDECK_TIMING") {
                eprintln!(
                    "wDeck Steam clients={} games={}",
                    groups.clients.len(),
                    groups.games.len()
                );
            }
            self.verified = isolated
                .iter()
                .map(|r| {
                    (
                        r.run_id,
                        SteamBinding {
                            app: r.app_id.clone(),
                            members: r.members.clone(),
                            can_freeze: r.can_freeze,
                        },
                    )
                })
                .collect();
            self.last = Some(groups.clone());
            self.ready = true;
            let _ = tx.send(Update::Steam {
                ready: true,
                lease,
                clients: groups.clients,
                games: groups.games,
                unassigned_steam: groups.unassigned_steam,
                isolated,
            });
        }
        Ok(())
    }
    fn prove_exit(&self, proof: ExitProof) -> Verdict {
        match proof {
            ExitProof::Client(lease) => {
                if self.live || self.lease.is_some() || !launch::process_exited(lease.client) {
                    return Err("Steam 原客户端仍在运行或已失去归属");
                }
                launch::verify_switch_steam(None, &[], &[]).map_err(reason)
            }
            ExitProof::Game {
                lease,
                app,
                members,
            } => {
                if !self.ready || self.shutdown || self.lease.as_ref() != Some(&lease) {
                    return Err("Steam 游戏失去原客户端归属");
                }
                let groups = self.last.as_ref().ok_or("无法核对 Steam 游戏进程")?;
                if groups.games.contains_key(&app.to_string())
                    || !groups.unassigned_steam.is_empty()
                    || members.is_empty()
                    || !members.into_iter().all(launch::process_exited)
                {
                    return Err("无法确认原 Steam 游戏已退出");
                }
                self.client
                    .as_ref()
                    .ok_or("无法核对 Steam 客户端")?
                    .require_ready(&lease)
                    .map_err(reason)
            }
        }
    }

    fn expire_pending(&mut self, tx: &Sender<Update>, now: Instant) {
        if self.pending.as_ref().is_some_and(|r| now >= r.deadline) {
            if let Some(r) = self.pending.take() {
                let _ = tx.send(r.result(Some(EXPIRED)));
            }
        }
    }
}
struct Desktop {
    id: String,
    token: Uuid,
    start: Instant,
    seen: bool,
    opening: bool,
    last: Vec<Process>,
}
impl Desktop {
    fn identity(&self) -> Option<DesktopRun> {
        (!self.last.is_empty()).then(|| DesktopRun {
            desktop_id: self.id.clone(),
            token: self.token,
            members: self.last.clone(),
        })
    }
}

fn probe_switch_state(
    steam: &Steam,
    active: &HashMap<String, Native>,
    starting: &HashSet<String>,
    desktop: &HashMap<String, Desktop>,
    probe: &Probe,
) -> Verdict {
    if !starting.is_empty()
        || desktop.values().any(|app| app.opening)
        || active
            .iter()
            .any(|(key, game)| probe.local.get(key) != Some(&game.handle.identity().run_id))
    {
        return Err("有启动中或尚未确认的游戏");
    }
    if steam.lease != probe.steam
        || steam.shutdown
        || steam.pending.is_some()
        || steam.library.is_some()
        || steam.live && !steam.ready
    {
        return Err("Steam 客户端或活动已经变化，请重新确认");
    }
    Ok(())
}

struct SwitchProbe {
    probe: Probe,
    permit: Option<Permit>,
    reply: Sender<Verdict>,
}

fn probe_switch(
    SwitchProbe {
        probe,
        permit,
        reply,
    }: SwitchProbe,
) {
    let verdict = (|| {
        let known_runs: Vec<_> = probe.local.into_values().collect();
        launch::verify_switch_local_games(&known_runs)
            .map_err(|_| "发现无法确认归属的本地游戏进程")?;
        let apps: Vec<_> = probe.steam_games.iter().map(|(app, _)| *app).collect();
        let members: Vec<_> = probe
            .steam_games
            .into_iter()
            .flat_map(|(_, members)| members)
            .collect();
        launch::verify_switch_steam(probe.steam.as_ref(), &apps, &members).map_err(reason)?;
        if probe.system_exit {
            crate::update_guard::check().map_err(reason)?;
        }
        if permit.as_ref().is_some_and(|permit| !permit.active()) {
            return Err("会话已失去座席或关闭许可");
        }
        Ok(())
    })();
    let _ = reply.try_send(verdict);
}

fn restore_desktops(
    desktop: &mut HashMap<String, Desktop>,
    apps: Vec<DesktopRun>,
) -> Vec<DesktopRun> {
    let mut verified = Vec::with_capacity(apps.len());
    for run in apps {
        let task = format!("app:{}", run.desktop_id);
        if desktop.contains_key(&task) {
            continue;
        }
        let last: Vec<_> = run
            .members
            .into_iter()
            .filter(|&member| desktop_token(member) == Some(run.token))
            .collect();
        if last.is_empty() {
            continue;
        }
        let app = Desktop {
            id: run.desktop_id,
            token: run.token,
            start: Instant::now(),
            seen: true,
            opening: false,
            last,
        };
        verified.extend(app.identity());
        desktop.insert(task, app);
    }
    verified
}

impl Runtime {
    pub(super) fn observe_windows(&self, processes: Vec<Process>) {
        self.window_updates.publish(processes);
    }

    pub(super) fn drain_for_switch(self) -> anyhow::Result<()> {
        // Disconnect the update receiver as well as the commands. A full
        // reply queue must not prevent the runtime from retiring its handles.
        let retired = self.retired.clone();
        drop(self);
        retired.recv_timeout(Duration::from_secs(2))?;
        Ok(())
    }

    pub fn spawn(paths: Paths, groups: Option<wdeck_launcher::SessionGroups>) -> Self {
        let (retire, retired) = bounded(1);
        let (requests, commands) = bounded::<Start>(32);
        let (tx, messages) = bounded(100);
        let (window_updates, window_snapshot, window_ready) = WindowUpdates::new();
        let (switch_probes, probe_jobs) = bounded::<SwitchProbe>(0);
        thread::spawn(move || {
            for job in probe_jobs {
                probe_switch(job);
            }
        });
        // Retain the physical lock until every writer has left. Serialize scans
        // so a shutdown involving several games cannot start unbounded disk work.
        let (settle, exited) = bounded::<(String, Uuid, Native)>(32);
        let root = paths.saves.clone();
        let report = tx.clone();
        thread::spawn(move || {
            for (task, run, game) in exited {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let failure = "存档检查未完成，请打开存档管理重试";
                    let store = wdeck_saves::SaveStore::open(&root).map_err(|_| failure)?;
                    let data = store
                        .player(&game.guard, &game.roots)
                        .and_then(|p| p.prepare(&Default::default()))
                        .map_err(|_| failure)?;
                    // A first run can create loose slots beside hundreds of
                    // resources. Warn while the new layout is still in hand.
                    if data.binds.iter().any(|b| !b.directory)
                        && preview_projection(
                            game.handle.identity().install_id,
                            &game.roots,
                            &data,
                            game.owned,
                        )
                        .is_err()
                    {
                        // The player copy was committed. A future launch
                        // warning must not reject shutdown or skip sync.
                        let _ = report.send(Update::ProjectionUnavailable {
                            task: task.clone(),
                            run,
                        });
                    }
                    Ok(())
                }))
                .unwrap_or(Err("存档检查未完成，请打开存档管理重试"));
                drop(game);
                let _ = report.send(Update::PlayerSettled { task, run, result });
            }
        });
        thread::spawn(move || {
            let mut active = HashMap::<String, Native>::new();
            let mut desktop = HashMap::<String, Desktop>::new();
            let mut steam = Steam::default();
            let mut windows = vec![];
            let mut last_tick = Instant::now();
            let mut last_steam = Instant::now();
            let mut local_census_lost = false;
            let (open_tx, open_rx) = bounded::<(String, Result<Native, GameOpenError>)>(4);
            let (desk_tx, desk_rx) = bounded::<(String, Uuid, Result<(), &'static str>)>(16);
            let mut starting = HashSet::new();
            let timer = crossbeam_channel::tick(Duration::from_millis(145));
            let never = crossbeam_channel::never();
            let mut force = false;
            loop {
                let idle =
                    active.is_empty() && !steam.live && desktop.is_empty() && starting.is_empty();
                let tick = if idle { &never } else { &timer };
                let incoming = crossbeam_channel::select! {
                    recv(commands) -> result => match result {
                        Ok(action) => Some(action),
                        Err(_) => break,
                    },
                    recv(window_ready) -> signal => {
                        if signal.is_err() {
                            break;
                        }
                        let snapshot = window_snapshot.lock().unwrap().take();
                        if let Some(ids) = snapshot.filter(|ids| ids != &windows) {
                            windows = ids;
                            force = true;
                        }
                        None
                    },
                    recv(tick) -> _ => None,
                };
                if let Some(action) = incoming {
                    match action {
                        Start::CloseNested { task, run, switch } => {
                            let target = active
                                .get(&task)
                                .filter(|g| {
                                    g.handle.identity().run_id == run && g.handle.is_nested()
                                })
                                .ok_or(launch::LauncherError::ProcessUnavailable)
                                .and_then(|game| game.handle.nested_windows());
                            let report = tx.clone();
                            thread::spawn(move || {
                                let message = "无法确认游戏窗口，请在游戏中退出";
                                let delivered = target.is_ok_and(|target| {
                                    request_inner_close(target, switch.is_some(), || {
                                        switch.as_ref().is_none_or(|(permit, _)| permit.active())
                                    })
                                });
                                if let Some((_, receipt)) = switch {
                                    let _ = receipt.try_send(if delivered {
                                        Ok(())
                                    } else {
                                        Err(message)
                                    });
                                } else if !delivered {
                                    let _ = report.send(Update::Warning(message));
                                }
                            });
                        }
                        Start::Terminate {
                            task,
                            run,
                            steam: app,
                            deadline,
                            permit,
                        } => {
                            let result = if Instant::now() >= deadline
                                || permit.as_ref().is_some_and(|p| !p.current())
                            {
                                Err(launch::LauncherError::ProcessUnavailable)
                            } else if let Some(app) = app {
                                steam.terminate_game(&task, &app, run, deadline, permit.as_ref())
                            } else if let Some(game) = active
                                .get_mut(&task)
                                .filter(|g| g.handle.identity().run_id == run)
                            {
                                let result = game.handle.terminate_owned_checked(deadline, || {
                                    permit.as_ref().is_none_or(Permit::active)
                                });
                                if !matches!(result, Ok(launch::EndDelivery::Complete)) {
                                    game.refresh_offer(&task, true, &tx);
                                }
                                result
                            } else {
                                Err(launch::LauncherError::ProcessUnavailable)
                            };
                            let _ = tx.send(Update::EndResult {
                                task,
                                run,
                                deadline,
                                result,
                            });
                            force = true;
                        }
                        Start::Stop => break,
                        Start::Game(record, deadline, ticket) => {
                            let task = record.id();
                            if active.contains_key(&task) || !starting.insert(task.clone()) {
                                continue;
                            }
                            if starting.len() > 3 {
                                starting.remove(&task);
                                let _ = tx.send(Update::Error(task, "已有多个启动任务"));
                                continue;
                            }
                            let (result, paths) = (open_tx.clone(), paths.clone());
                            thread::spawn(move || {
                                let _ = result
                                    .send((task, start_game(&paths, &record, deadline, ticket)));
                            });
                        }
                        Start::Desktop(app, deadline, install) => {
                            let task = format!("app:{}", app.id);
                            let result = desk_tx.clone();
                            let existing = install.as_ref().and_then(|page| page.existing);
                            let (token, members, group) = if let Some(token) = existing {
                                let Some(run) = desktop.get_mut(&task).filter(|run| {
                                    run.token == token && !run.opening && !run.last.is_empty()
                                }) else {
                                    let _ =
                                        tx.send(Update::Warning("Firefox 状态已变化，请稍后重试"));
                                    continue;
                                };
                                run.opening = true;
                                (token, run.last.clone(), None)
                            } else {
                                let token = Uuid::new_v4();
                                desktop.insert(
                                    task.clone(),
                                    Desktop {
                                        id: app.id.clone(),
                                        token,
                                        start: Instant::now(),
                                        seen: false,
                                        opening: true,
                                        last: vec![],
                                    },
                                );
                                (token, vec![], groups.as_ref().and_then(|g| g.child()))
                            };
                            if let Some(group) = &group {
                                let _ = tx.send(Update::Resources(task.clone(), group.clone()));
                            }
                            thread::spawn(move || {
                                let mut reason = "无法打开该应用";
                                let launched = app.launch_with(token, deadline, |cmd| {
                                    launch::configure_x11(cmd);
                                    let route = wdeck_proxy::network::launch_policy(
                                        wdeck_proxy::Scope::System,
                                    )
                                    .inspect_err(|_| {
                                        reason = "无法确认网络或代理，请在网络代理中重新选择";
                                    })?;
                                    if let wdeck_proxy::PolicyRoute::Apply(route) = route {
                                        route.apply(cmd);
                                    }
                                    if let Some(page) = install {
                                        reason = "无法打开 Firefox 扩展安装页";
                                        anyhow::ensure!(
                                            page.existing.is_none()
                                                || members
                                                    .iter()
                                                    .any(|&p| desktop_token(p) == Some(token))
                                        );
                                        cmd.arg(page.url.as_str());
                                    }
                                    if let Some(group) = group {
                                        group.attach(cmd);
                                    }
                                    Ok(())
                                });
                                let _ = result.send((task, token, launched.map_err(|_| reason)));
                            });
                        }
                        Start::Client => {
                            if let Err(e) = steam.start(None, &tx) {
                                steam.failed(&tx, "steam".into(), e);
                            } else {
                                let _ = tx.send(Update::Dispatched("steam".into()));
                            }
                        }
                        Start::SteamLibrary(deadline) => {
                            if let Err(error) = steam.open_library(deadline, &tx) {
                                steam.failed(&tx, "steam".into(), error);
                            } else {
                                let _ = tx.send(Update::Dispatched("steam".into()));
                            }
                        }
                        Start::SteamListInstall(request) => {
                            let error = steam.install_from_list(&request).err().map(reason);
                            let _ = tx.send(Update::SteamListSubmitted(request.receipt, error));
                        }
                        Start::Steam {
                            task,
                            app,
                            installed,
                            expected_root,
                            deadline,
                        } => {
                            let request = SteamOpen {
                                task,
                                app,
                                installed,
                                expected_root,
                                deadline,
                            };
                            if Instant::now() >= deadline {
                                let _ = tx.send(request.result(Some(EXPIRED)));
                            } else if let Err(error) = steam.start(Some(request.clone()), &tx) {
                                if error == launch::LauncherError::SteamExternalClient {
                                    steam.detach(&tx);
                                }
                                let _ = tx.send(request.result(Some(reason(error))));
                            }
                        }
                        Start::ShutdownSteam {
                            busy,
                            restart,
                            switch,
                        } => {
                            let receipt = switch.as_ref().map(|request| request.receipt.clone());
                            let result = if switch.is_some() {
                                steam.close_with(busy, restart, switch, &tx)
                            } else {
                                steam.close(busy, restart, &tx)
                            };
                            if let Err(e) = result {
                                if let Some(receipt) = receipt {
                                    let _ = receipt.try_send(Err(reason(e.clone())));
                                }
                                steam.close_failed(&tx, e);
                            }
                            force = true;
                        }
                        Start::SwitchProbe {
                            probe,
                            permit,
                            reply,
                        } => {
                            match probe_switch_state(&steam, &active, &starting, &desktop, &probe) {
                                Ok(()) => {
                                    if let Err(error) = switch_probes.try_send(SwitchProbe {
                                        probe,
                                        permit,
                                        reply,
                                    }) {
                                        let _ = error
                                            .into_inner()
                                            .reply
                                            .try_send(Err("应用核验任务繁忙"));
                                    }
                                }
                                Err(message) => {
                                    let _ = reply.try_send(Err(message));
                                }
                            }
                        }
                        Start::SwitchWindowSeat { permit, reply } => {
                            let result = if permit.active() {
                                Ok(Instant::now() + Duration::from_millis(750))
                            } else {
                                Err("会话已失去座席或关闭许可")
                            };
                            let _ = reply.try_send(result);
                        }
                        Start::SwitchExitProof { proof, reply } => {
                            let _ = reply.try_send(steam.prove_exit(proof));
                        }
                        Start::RestoreDesktops(apps) => {
                            let verified = restore_desktops(&mut desktop, apps);
                            let _ = tx.send(Update::DesktopsRestored(verified));
                            force = true;
                        }
                    }
                }
                for (task, token, result) in desk_rx.try_iter() {
                    let Some(app) = desktop.get_mut(&task).filter(|a| a.token == token) else {
                        continue;
                    };
                    app.opening = false;
                    app.start = Instant::now();
                    if let Err(reason) = result {
                        if app.seen {
                            let _ = tx.send(Update::Warning(reason));
                        } else {
                            desktop.remove(&task);
                            let _ = tx.send(Update::Error(task, reason));
                        }
                    }
                }
                for (task, result) in open_rx.try_iter() {
                    starting.remove(&task);
                    match result {
                        Ok(game) => {
                            if game.handle.is_nested() {
                                let _ = tx.send(Update::Nested(
                                    task.clone(),
                                    game.handle.identity().run_id,
                                ));
                            }
                            if let Some(freezer) = game.handle.freezer() {
                                let _ = tx.send(Update::Freezer(
                                    task.clone(),
                                    game.handle.identity().run_id,
                                    Box::new(freezer),
                                ));
                            }
                            if let Some(group) = game.handle.resources() {
                                let _ = tx.send(Update::Resources(task.clone(), group));
                            }
                            if game.imported_conflict {
                                let _ = tx.send(Update::Warning(
                                    "发现不同的导入存档，已沿用本机进度。可在存档管理中选择版本",
                                ));
                            }
                            let _ = tx.send(Update::GameStarted(task.clone()));
                            active.insert(task, game);
                            force = true;
                        }
                        Err(GameOpenError::Text(message)) => {
                            let _ = tx.send(Update::Error(task, message));
                        }
                        Err(GameOpenError::Runtime(error)) => {
                            let _ = tx.send(Update::RuntimeRejected(task, error));
                        }
                    }
                }
                if !force && last_tick.elapsed() < Duration::from_millis(650) {
                    continue;
                }
                if force && last_tick.elapsed() < Duration::from_millis(105) {
                    continue;
                }
                last_tick = Instant::now();
                let force = std::mem::take(&mut force);
                if steam.live
                    && (force
                        || last_steam.elapsed()
                            >= Duration::from_millis(if steam.ready { 1250 } else { 450 }))
                {
                    last_steam = Instant::now();
                    if let Err(e) = steam.poll(&tx) {
                        steam.monitor_failed(&tx, e);
                    }
                }
                let mut desktop_groups = if desktop.is_empty() {
                    HashMap::new()
                } else {
                    desktop_processes(&windows, desktop_token)
                };
                desktop.retain(|key, app| {
                    let mut current = desktop_groups.remove(&app.token).unwrap_or_default();
                    // An application can temporarily leave no mapped windows.
                    // Keep only revalidated members that still carry its run marker.
                    for &member in &app.last {
                        if !current.contains(&member) && desktop_token(member) == Some(app.token) {
                            current.push(member);
                        }
                    }
                    current.sort_unstable_by_key(|p| (p.pid, p.start_ticks));
                    if current != app.last {
                        app.last = current;
                        let _ = tx.send(Update::DesktopRun {
                            task: key.clone(),
                            run: app.identity(),
                        });
                    }
                    if !app.last.is_empty() {
                        app.seen = true;
                        app.start = Instant::now();
                    }
                    let grace = if app.seen {
                        Duration::from_secs(2)
                    } else {
                        Duration::from_secs(15)
                    };
                    let retain = app.opening || app.start.elapsed() < grace || !app.last.is_empty();
                    if !retain {
                        let _ = tx.send(Update::Finished(key.clone()));
                    }
                    retain
                });
                let mut finished = vec![];
                if active.is_empty() {
                    continue;
                }
                for game in active.values_mut() {
                    // Reap the launcher, but retain its lock until the entire group is gone.
                    let _ = game.handle.try_wait();
                }
                let Ok(snapshot) = launch::ProcessSnapshot::capture() else {
                    if !std::mem::replace(&mut local_census_lost, true) {
                        let _ = tx.send(Update::LocalCensusLost(true));
                    }
                    for (key, game) in &mut active {
                        game.publish_controller(key, vec![], &tx);
                        if game.offer.take().is_some() {
                            let _ = tx.send(Update::StopOffer(key.clone(), None));
                        }
                    }
                    continue;
                };
                let census_restored = std::mem::take(&mut local_census_lost);
                if census_restored {
                    let _ = tx.send(Update::LocalCensusLost(false));
                }
                for (key, game) in &mut active {
                    let group = game.handle.processes_in(&snapshot);
                    let ids: Vec<_> = group.iter().map(|p| p.identity).collect();
                    let members = game.handle.controller_members(&ids);
                    game.publish_controller(key, members, &tx);
                    let changed = ids != game.last;
                    if changed {
                        game.last = ids.clone();
                        let _ = tx.send(Update::Processes {
                            task: key.clone(),
                            run: Some(game.handle.identity().run_id),
                            members: ids,
                        });
                    }
                    game.refresh_offer(key, changed || census_restored, &tx);
                    if game.last.is_empty() {
                        if game.empty.get_or_insert_with(Instant::now).elapsed()
                            > Duration::from_millis(1000)
                        {
                            finished.push(key.clone());
                        }
                    } else {
                        game.empty = None;
                    }
                }
                for key in finished {
                    let Some(game) = active.remove(&key) else {
                        continue;
                    };
                    let run = game.handle.identity().run_id;
                    let _ = tx.send(Update::LocalExited {
                        task: key.clone(),
                        run,
                    });
                    let _ = tx.send(Update::Finished(key.clone()));
                    if let Err(full) = settle.try_send((key, run, game)) {
                        let (task, run, game) = full.into_inner();
                        drop(game);
                        let _ = tx.send(Update::PlayerSettled {
                            task,
                            run,
                            result: Err("存档检查繁忙，请打开存档管理重试"),
                        });
                    }
                }
            }
            drop((active, steam, desktop, groups));
            let _ = retire.send(());
        });
        Self {
            requests,
            messages,
            retired,
            window_updates,
            steam_starting: false,
        }
    }
}
impl Drop for Runtime {
    fn drop(&mut self) {
        let _ = self.requests.try_send(Start::Stop);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_waits_for_tracking_handles_to_retire() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        Runtime::spawn(fixture_paths(home.path()), None).drain_for_switch()
    }

    #[test]
    fn window_snapshot_keeps_the_final_unmap_when_commands_are_full() {
        let (requests, commands) = bounded(2);
        let (_, messages) = bounded(1);
        let (window_updates, snapshot, ready) = WindowUpdates::new();
        let runtime = Runtime {
            retired: crossbeam_channel::never(),
            requests,
            messages,
            window_updates,
            steam_starting: false,
        };
        let process = |pid| Process {
            pid,
            start_ticks: 1,
        };
        assert!(runtime.requests.try_send(Start::Client).is_ok());
        assert!(runtime.requests.try_send(Start::Stop).is_ok());
        assert!(runtime.requests.is_full());
        runtime.observe_windows(vec![process(1)]);
        runtime.observe_windows(vec![process(2)]);
        runtime.observe_windows(vec![]);
        assert_eq!(ready.try_recv(), Ok(()));
        assert_eq!(snapshot.lock().unwrap().take(), Some(vec![]));
        assert!(ready.is_empty());
        assert!(matches!(commands.try_recv(), Ok(Start::Client)));
        assert!(matches!(commands.try_recv(), Ok(Start::Stop)));

        runtime.observe_windows(vec![process(2)]);
        assert_eq!(ready.try_recv(), Ok(()));
        assert_eq!(snapshot.lock().unwrap().take(), Some(vec![process(2)]));
    }

    #[test]
    fn desktop_windows_read_each_process_identity_once_per_round() {
        let (updates, snapshot, ready) = WindowUpdates::new();
        let process = |pid, start_ticks| Process { pid, start_ticks };
        let first = process(1, 2);
        let replacement = process(1, 3);
        let second = process(2, 2);
        let unknown = process(3, 2);
        updates.publish(vec![unknown, first, second, first, replacement, second]);
        ready.try_recv().unwrap();
        let ids = snapshot.lock().unwrap().take().unwrap();
        let app = Uuid::new_v4();
        let other = Uuid::new_v4();
        let mut seen = HashSet::new();
        let groups = desktop_processes(&ids, |id| {
            assert!(seen.insert(id), "duplicate observation of {id:?}");
            if id == first || id == second {
                Some(app)
            } else if id == replacement {
                Some(other)
            } else {
                None
            }
        });
        assert_eq!(seen.len(), 4);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[&app], [first, second]);
        assert_eq!(groups[&other], [replacement]);
    }

    fn with_desktop<T>(token: Uuid, observe: impl FnOnce(Process) -> T) -> anyhow::Result<T> {
        use std::{
            io::{Read, Write},
            process::{Command, Stdio},
        };
        let mut child = Command::new("/usr/bin/cat")
            .env("WDECK_APP_RUN_ID", token.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        // The executable can have a PID before /proc exposes its environment.
        let result = (|| {
            child.stdin.as_mut().unwrap().write_all(b"ready")?;
            let mut echo = [0; 5];
            child.stdout.as_mut().unwrap().read_exact(&mut echo)?;
            anyhow::ensure!(&echo == b"ready");
            Ok(observe(launch::inspect_process(child.id())?))
        })();
        // wait closes stdin, letting cat exit even if observation failed.
        anyhow::ensure!(child.wait()?.success());
        result
    }

    #[test]
    fn desktop_token_is_tied_to_the_observed_process_identity() -> anyhow::Result<()> {
        let token = Uuid::new_v4();
        let observed = with_desktop(token, |id| {
            let stale = Process {
                start_ticks: id.start_ticks + 1,
                ..id
            };
            (desktop_token(id), desktop_token(stale))
        })?;
        assert_eq!(observed, (Some(token), None));
        Ok(())
    }

    #[test]
    fn restored_desktop_requires_the_original_birth_identity_and_marker() -> anyhow::Result<()> {
        let token = Uuid::new_v4();
        let (desktop, id, verified) = with_desktop(token, |id| {
            let mut desktop = HashMap::new();
            let verified = restore_desktops(
                &mut desktop,
                vec![
                    DesktopRun {
                        desktop_id: "correct.desktop".into(),
                        token,
                        members: vec![id],
                    },
                    DesktopRun {
                        desktop_id: "wrong-marker.desktop".into(),
                        token: Uuid::new_v4(),
                        members: vec![id],
                    },
                    DesktopRun {
                        desktop_id: "wrong-birth.desktop".into(),
                        token,
                        members: vec![Process {
                            start_ticks: id.start_ticks + 1,
                            ..id
                        }],
                    },
                ],
            );
            (desktop, id, verified)
        })?;
        assert_eq!(desktop.len(), 1);
        assert_eq!(desktop["app:correct.desktop"].last, vec![id]);
        assert_eq!(verified.len(), 1);
        assert_eq!(verified[0].desktop_id, "correct.desktop");
        assert_eq!(verified[0].members, vec![id]);
        Ok(())
    }

    #[test]
    fn switch_steam_requires_a_completion_receipt_even_if_finished_is_emitted() {
        let (events, rx) = bounded(4);
        let (receipt, result) = bounded(1);
        let mut steam = Steam {
            live: true,
            ready: true,
            switch_close: Some(receipt),
            ..Default::default()
        };
        steam.detach(&events);
        assert!(matches!(rx.try_recv(), Ok(Update::Finished(task)) if task == "steam"));
        assert!(result.try_recv().unwrap().is_err());

        let (receipt, result) = bounded(1);
        let mut steam = Steam {
            live: true,
            shutdown: true,
            switch_close: Some(receipt),
            ..Default::default()
        };
        steam.shutdown_state(SteamShutdown::Complete, &events);
        assert!(matches!(rx.try_recv(), Ok(Update::Finished(task)) if task == "steam"));
        assert_eq!(result.try_recv(), Ok(Ok(())));
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ExitFixture {
        Normal,
        UnsafeSibling,
        DetachedWriter,
        Stopped,
    }

    #[test]
    fn discovery_waits_for_the_detached_writer() -> anyhow::Result<()> {
        exercise_game_exit(ExitFixture::DetachedWriter)
    }

    #[test]
    fn unsafe_sibling_warns_without_failing_first_play_data_commit() -> anyhow::Result<()> {
        exercise_game_exit(ExitFixture::UnsafeSibling)
    }

    #[test]
    fn a_normal_game_exit_discovers_first_play_data() -> anyhow::Result<()> {
        exercise_game_exit(ExitFixture::Normal)
    }

    #[test]
    #[ignore = "requires an isolated cgroup-v2 delegated unit and WDECK_MANAGED=1"]
    fn ending_a_managed_game_reaps_before_player_discovery() -> anyhow::Result<()> {
        exercise_game_exit(ExitFixture::Stopped)
    }

    fn fixture_paths(base: &std::path::Path) -> Paths {
        Paths {
            home: base.to_owned(),
            data: base.join("data"),
            prefixes: base.join("prefixes"),
            saves: base.join("saves"),
            art: base.join("art"),
            runtime: base.join("runtime"),
            bin: base.join("bin"),
            platform: base.join("platform"),
        }
    }

    #[test]
    fn rejected_stop_requests_still_return_their_original_receipt() -> anyhow::Result<()> {
        use launch::LauncherError::{ProcessUnavailable, SteamNotReady};

        let temporary = tempfile::tempdir()?;
        let runtime = Runtime::spawn(fixture_paths(temporary.path()), None);
        let future = Instant::now() + Duration::from_secs(3);
        let task = crate::db::steam_id("42").unwrap().to_string();
        for (steam, deadline, expected) in [
            (None, future, ProcessUnavailable),
            (Some("42".into()), future, SteamNotReady),
            (Some("42".into()), Instant::now(), ProcessUnavailable),
        ] {
            let run = Uuid::new_v4();
            runtime
                .requests
                .send(Start::Terminate {
                    task: task.clone(),
                    run,
                    steam,
                    deadline,
                    permit: None,
                })
                .unwrap();
            assert!(matches!(
                runtime.messages.recv_deadline(future)?,
                Update::EndResult {
                    task: reported_task, run: reported_run, deadline: reported_deadline,
                    result: Err(error)
                } if reported_task == task
                    && reported_run == run && reported_deadline == deadline && error == expected
            ));
        }
        Ok(())
    }

    fn check_retry_after_unavailable_stop_proof(
        game: &mut Native,
        task: &str,
    ) -> anyhow::Result<()> {
        use std::{
            path::Path,
            process::{Command, Stdio},
        };

        let deadline = Instant::now() + Duration::from_secs(5);
        while !game.handle.can_terminate() {
            anyhow::ensure!(
                Instant::now() < deadline,
                "initial process proof unavailable"
            );
            thread::sleep(Duration::from_millis(20));
        }
        game.last = game
            .handle
            .processes()?
            .iter()
            .map(|p| p.identity)
            .collect();
        let (tx, rx) = bounded(4);
        game.refresh_offer(task, true, &tx);
        assert!(matches!(rx.try_recv(), Ok(Update::StopOffer(_, Some(_)))));

        let group = game.handle.identity().dedicated_cgroup.as_ref().unwrap();
        let scope = Path::new("/sys/fs/cgroup").join(group.trim_start_matches('/'));
        let mut foreign = Command::new("/bin/cat").stdin(Stdio::piped()).spawn()?;
        fs::write(scope.join("cgroup.procs"), foreign.id().to_string())?;
        game.refresh_offer(task, true, &tx);
        assert!(matches!(rx.try_recv(), Ok(Update::StopOffer(_, None))));

        // The first retry still fails. The next one must remain armed even
        // though the recorded process list did not change.
        game.retry_offer.as_mut().unwrap().0 = Instant::now();
        game.refresh_offer(task, false, &tx);
        assert!(rx.is_empty());
        game.retry_offer.as_mut().unwrap().0 = Instant::now();
        assert!(foreign.wait()?.success());
        game.refresh_offer(task, false, &tx);
        assert!(matches!(rx.try_recv(), Ok(Update::StopOffer(_, Some(_)))));
        assert!(game.retry_offer.is_none());
        assert_eq!(
            game.handle
                .terminate_owned(Instant::now() + Duration::from_secs(3))?,
            launch::EndDelivery::Complete
        );
        game.handle.wait()?;
        Ok(())
    }

    fn exercise_game_exit(exit: ExitFixture) -> anyhow::Result<()> {
        use wdeck_saves::{RootIdentity, SaveStore};
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let paths = fixture_paths(&base);
        let game = base.join("game");
        fs::create_dir_all(game.join("入口"))?;
        if exit == ExitFixture::UnsafeSibling {
            std::os::unix::fs::symlink("入口/start", game.join("unsupported-link"))?;
        }
        if exit == ExitFixture::Normal {
            for i in 0..513 {
                fs::write(game.join(format!("asset-{i}")), b"content")?;
            }
        }
        let entry = game.join("入口/start");
        // Have a separate process install the script. Descriptors held by a
        // concurrent fork in this test binary can otherwise cause ETXTBSY.
        let wrapper = match exit {
            ExitFixture::Normal | ExitFixture::UnsafeSibling => {
                r#"#!/bin/sh
cd "$(dirname "$0")" || exit 2
mkdir -p save
printf late > save/slot.sav
printf first > ../Save01.dat
exec /bin/sleep 2
"#
            }
            ExitFixture::Stopped => {
                r#"#!/bin/sh
cd "$(dirname "$0")" || exit 2
mkdir -p save
trap '' TERM
printf late > save/slot.sav
exec /bin/sleep 18
"#
            }
            ExitFixture::DetachedWriter => {
                r#"#!/bin/sh
cd "$(dirname "$0")" || exit 2
mkdir -p save
/usr/bin/setsid /bin/sh -c '
  echo $$ > writer
  for n in $(seq 1 400); do
    if test -f release; then printf late > save/slot.sav; exit 7; fi
    sleep 0.04
  done
  exit 9
' &
exit 0
"#
            }
        };
        assert!(std::process::Command::new("/bin/sh")
            .args([
                "-c",
                "set -e; printf '%s' \"$2\" > \"$1\"; chmod 755 \"$1\"",
                "fixture"
            ])
            .arg(&entry)
            .arg(wrapper)
            .status()?
            .success());
        let id = Uuid::new_v4();
        let record = Record {
            install: wdeck_workflow::Installation {
                native_id: None,
                id,
                name: "fixture".into(),
                developer: String::new(),
                origin: Some(RootIdentity::capture(&game)?),
                root: game.clone(),
                entry,
                runner: Runner::Native,
                art: Default::default(),
                vndb_work: None,
                vndb_release: None,
                category: "OTHER".into(),
                details: Default::default(),
                managed: None,
                position_version: 0,
            },
            steam: None,
            options: Default::default(),
            title_override: false,
            art_overrides: 0,
            favorite: false,
            hidden: false,
            last_played: 0,
            added: 0,
            available: true,
        };
        let roots = record.roots(&paths);
        let store = SaveStore::open(&paths.saves)?;
        if exit == ExitFixture::Stopped {
            let mut game = start_game(
                &paths,
                &record,
                Instant::now() + Duration::from_secs(6),
                None,
            )
            .map_err(|error| {
                let message = match error {
                    GameOpenError::Text(message) => message,
                    GameOpenError::Runtime(error) => reason(error),
                };
                anyhow::anyhow!("game fixture launch failed: {message}")
            })?;
            check_retry_after_unavailable_stop_proof(&mut game, &record.id())?;
        }
        let runtime = Runtime::spawn(paths.clone(), None);
        let deadline = Instant::now() + Duration::from_secs(12);
        runtime
            .requests
            .send(Start::Game(Box::new(record), deadline, None))
            .unwrap();
        let mut warning = None;
        let mut saw_writer = false;
        let mut finished = false;
        loop {
            match runtime.messages.recv_deadline(deadline)? {
                Update::StopOffer(task, Some(run)) if exit == ExitFixture::Stopped => {
                    assert_eq!(task, id.to_string());
                    assert_eq!(fs::read(game.join("入口/save/slot.sav"))?, b"late");
                    assert!(store.lock(id).is_err());
                    runtime
                        .requests
                        .send(Start::Terminate {
                            task,
                            run,
                            steam: None,
                            deadline,
                            permit: None,
                        })
                        .unwrap();
                }
                Update::EndResult { task, result, .. } if exit == ExitFixture::Stopped => {
                    assert_eq!(task, id.to_string());
                    assert_eq!(result, Ok(launch::EndDelivery::Complete));
                    saw_writer = true;
                }
                Update::Processes { members, .. }
                    if matches!(exit, ExitFixture::Normal | ExitFixture::UnsafeSibling)
                        && !members.is_empty() =>
                {
                    saw_writer = true;
                }
                Update::Processes { members, .. }
                    if exit == ExitFixture::DetachedWriter && !saw_writer =>
                {
                    if let Ok(writer) = fs::read_to_string(game.join("入口/writer")) {
                        if members.iter().any(|p| p.pid.to_string() == writer.trim()) {
                            saw_writer = true;
                            fs::write(game.join("入口/release"), "")?;
                        }
                    }
                }
                Update::Finished(task) => {
                    assert_eq!(task, id.to_string());
                    assert!(saw_writer);
                    assert_eq!(fs::read(game.join("入口/save/slot.sav"))?, b"late");
                    finished = true;
                }
                Update::ProjectionUnavailable { task, run } => {
                    assert_eq!(task, id.to_string());
                    assert!(warning.replace(run).is_none());
                }
                Update::PlayerSettled { task, result, run } => {
                    assert_eq!(warning, (exit == ExitFixture::UnsafeSibling).then_some(run));
                    assert_eq!(task, id.to_string());
                    assert!(finished);
                    assert_eq!(result, Ok(()));
                    break;
                }
                Update::Error(_, why) => panic!("{why}"),
                _ => {}
            }
        }
        let lock = store.lock_for(id, &roots, None)?;
        let report = store.player(&lock, &roots)?.prepare(&Default::default())?;
        if matches!(exit, ExitFixture::Normal | ExitFixture::UnsafeSibling) {
            let slot = report.binds.iter().find(|b| !b.directory).unwrap();
            assert_eq!(fs::read(&slot.source)?, b"first");
        }
        assert!(report
            .binds
            .iter()
            .any(|b| fs::read(b.source.join("slot.sav")).ok().as_deref() == Some(b"late")));
        Ok(())
    }

    #[test]
    fn install_responses_never_impersonate_client_window_acknowledgements() {
        let request = SteamOpen {
            task: "steam".into(),
            app: "42".into(),
            installed: false,
            expected_root: None,
            deadline: Instant::now(),
        };
        assert!(matches!(
            request.clone().result(None),
            Update::InstallSubmitted(None)
        ));
        let (tx, rx) = bounded(4);
        let mut steam = Steam {
            pending: Some(request),
            ..Default::default()
        };
        steam.expire_pending(&tx, Instant::now());
        assert!(matches!(
            rx.try_recv(),
            Ok(Update::InstallSubmitted(Some(EXPIRED)))
        ));
        assert!(rx.is_empty());
    }
    #[test]
    fn losing_steam_ownership_forgets_every_live_task_and_shutdown_state_once() {
        let (tx, rx) = bounded(8);
        let mut state = Steam {
            live: true,
            ready: true,
            shutdown: true,
            last: Some(SteamGroups::default()),
            pending: Some(SteamOpen {
                task: "game".into(),
                app: "42".into(),
                installed: true,
                expected_root: None,
                deadline: Instant::now(),
            }),
            ..Default::default()
        };
        state.failed(
            &tx,
            "steam".into(),
            launch::LauncherError::SteamExternalClient,
        );
        assert!(!state.live && !state.ready && !state.shutdown);
        assert!(state.pending.is_none() && state.last.is_none() && state.client.is_none());
        assert!(matches!(rx.try_recv(),Ok(Update::Error(key,_)) if key=="game"));
        assert!(matches!(rx.try_recv(),Ok(Update::Finished(key)) if key=="steam"));
        assert!(matches!(rx.try_recv(),Ok(Update::Error(key,_)) if key=="steam"));
        state.detach(&tx);
        assert!(rx.is_empty());
    }
    #[test]
    fn polling_does_not_report_a_launch_error_for_a_different_request() {
        let (tx, rx) = bounded(8);
        let mut state = Steam {
            live: true,
            ready: true,
            ..Default::default()
        };
        state.monitor_failed(&tx, launch::LauncherError::SteamBusy);
        assert!(state.live && state.ready);
        assert!(matches!(rx.try_recv(), Ok(Update::Warning(_))));
        assert!(rx.is_empty());
        state.monitor_failed(&tx, launch::LauncherError::SteamExternalClient);
        assert!(!state.live && !state.ready);
        assert!(matches!(rx.try_recv(), Ok(Update::Finished(task)) if task == "steam"));
        assert!(matches!(rx.try_recv(), Ok(Update::Warning(_))));
        assert!(rx.is_empty());
    }
    #[test]
    fn rejected_steam_close_clears_only_the_exit_request() {
        let (tx, rx) = bounded(4);
        let mut steam = Steam {
            live: true,
            ready: true,
            ..Default::default()
        };
        steam.close_failed(&tx, launch::LauncherError::SystemUpdating);
        assert!(steam.live && steam.ready && !steam.shutdown);
        assert!(matches!(
            rx.try_recv(),
            Ok(Update::SteamCloseFailed(crate::update_guard::BUSY))
        ));
        steam.close_failed(&tx, launch::LauncherError::SteamExternalClient);
        assert!(!steam.live && !steam.ready);
        assert!(matches!(rx.try_recv(), Ok(Update::Finished(id)) if id=="steam"));
        assert!(matches!(rx.try_recv(), Ok(Update::SteamCloseFailed(_))));
        assert!(rx.is_empty());
    }

    #[test]
    fn only_a_clean_shutdown_can_return_the_requested_restart_ticket() {
        let (tx, rx) = bounded(8);
        let ticket = Instant::now() + launch::STEAM_SHUTDOWN_TIMEOUT;
        let stopping = || Steam {
            live: true,
            ready: true,
            shutdown: true,
            restart: Some(ticket),
            ..Default::default()
        };
        let mut state = stopping();
        state.monitor_failed(&tx, launch::LauncherError::SteamExternalClient);
        assert!(matches!(rx.try_recv(), Ok(Update::Finished(id)) if id=="steam"));
        assert!(matches!(rx.try_recv(), Ok(Update::Warning(_))));
        assert!(state.restart.is_none() && rx.is_empty());
        state = stopping();
        state.shutdown_state(SteamShutdown::TimedOut, &tx);
        state.detach(&tx);
        assert!(matches!(rx.try_recv(), Ok(Update::SteamCloseFailed(_))));
        assert!(matches!(rx.try_recv(), Ok(Update::Finished(id)) if id=="steam"));
        assert!(rx.is_empty());
        state = stopping();
        state.shutdown_state(SteamShutdown::Complete, &tx);
        state.detach(&tx);
        assert!(matches!(rx.try_recv(), Ok(Update::SteamRestartReady(t)) if t == ticket));
        assert!(rx.is_empty());
        assert!(state.restart.is_none());
    }

    #[test]
    fn a_long_client_bootstrap_retains_its_own_lifetime_after_the_uri_expires() {
        let (tx, rx) = bounded(8);
        let mut state = Steam::default();
        state.starting(&tx);
        state.live = true;
        state.pending = Some(SteamOpen {
            task: "steam".into(),
            app: "42".into(),
            installed: false,
            expected_root: None,
            deadline: Instant::now(),
        });
        state.expire_pending(&tx, Instant::now());
        state.starting(&tx);
        assert!(matches!(rx.try_recv(), Ok(Update::SteamStarting)));
        assert!(matches!(
            rx.try_recv(),
            Ok(Update::InstallSubmitted(Some(EXPIRED)))
        ));
        assert!(rx.is_empty() && state.live && !state.ready);
        state.ready = true;
        state.starting(&tx);
        assert!(matches!(rx.try_recv(), Ok(Update::SteamStarting)));
        state.detach(&tx);
        assert!(matches!(rx.try_recv(), Ok(Update::Finished(id)) if id=="steam"));
        assert!(rx.is_empty());
    }

    #[test]
    fn unassigned_steam_evidence_requires_a_game_marker_and_exact_unisolated_identity() {
        let identity = |pid, start_ticks| Process { pid, start_ticks };
        let row =
            |pid, start, matched_by, app: Option<&str>, game: Option<&str>| launch::SteamProcess {
                evidence: launch::ProcessEvidence {
                    identity: identity(pid, start),
                    parent_pid: 1,
                    process_group: 1,
                    cgroup: None,
                    matched_by,
                },
                app_id: app.map(str::to_owned),
                game_id: game.map(str::to_owned),
            };
        let groups = SteamGroups::observe(
            vec![
                row(1, 1, ProcessMatch::SteamClient, None, None),
                row(2, 1, ProcessMatch::SteamApp, Some("42"), Some("42")),
                row(3, 1, ProcessMatch::SteamApp, None, None),
                row(4, 1, ProcessMatch::SteamApp, None, Some("0")),
                row(5, 1, ProcessMatch::Descendant, None, Some("4294967296")),
                row(6, 1, ProcessMatch::SteamApp, None, Some("4294967296")),
                row(7, 2, ProcessMatch::SteamApp, None, Some("4294967296")),
                row(7, 2, ProcessMatch::SteamApp, None, Some("4294967296")),
                row(8, 1, ProcessMatch::SteamApp, Some("4294967296"), Some("99")),
            ],
            [identity(6, 1), identity(7, 1)],
        );
        assert_eq!(groups.clients, vec![identity(1, 1)]);
        assert_eq!(
            groups.games,
            HashMap::from([("42".into(), vec![identity(2, 1)])])
        );
        assert_eq!(
            groups.unassigned_steam,
            vec![identity(7, 2), identity(8, 1)]
        );
    }

    #[test]
    fn an_unavailable_census_expires_named_reports_and_requires_a_new_sample() {
        for isolated in [true, false] {
            let (tx, rx) = bounded(4);
            let process = Process {
                pid: 3,
                start_ticks: 12,
            };
            let observed = SteamGroups {
                games: HashMap::from([("42".into(), vec![process])]),
                ..Default::default()
            };
            let mut steam = Steam {
                last: Some(observed.clone()),
                ready: true,
                ..Default::default()
            };
            if isolated {
                steam.verified.insert(
                    Uuid::new_v4(),
                    SteamBinding {
                        app: "42".into(),
                        members: vec![process],
                        can_freeze: false,
                    },
                );
            }
            steam.invalidate(&tx);
            assert!(
                matches!(rx.try_recv(), Ok(Update::SteamProofLost { isolation_lost }) if isolation_lost == isolated)
            );
            assert!(steam.last.as_ref() != Some(&observed));
            assert!(steam.ready);
            steam.invalidate(&tx);
            assert!(rx.is_empty());
        }
    }

    #[test]
    fn lost_unassigned_evidence_does_not_revoke_isolated_state_or_block_reobservation() {
        let (tx, rx) = bounded(4);
        let client = Process {
            pid: 1,
            start_ticks: 2,
        };
        let game = Process {
            pid: 2,
            start_ticks: 3,
        };
        let observed = SteamGroups {
            clients: vec![client],
            games: HashMap::new(),
            unassigned_steam: vec![game],
        };
        let mut steam = Steam {
            last: Some(observed.clone()),
            ready: true,
            ..Default::default()
        };

        steam.invalidate(&tx);
        assert!(matches!(
            rx.try_recv(),
            Ok(Update::SteamProofLost {
                isolation_lost: false
            })
        ));
        assert!(steam.last.is_none());
        steam.invalidate(&tx);
        assert!(rx.is_empty());

        steam.last = Some(observed);
        steam.verified.insert(
            Uuid::new_v4(),
            SteamBinding {
                app: "42".into(),
                members: vec![game],
                can_freeze: false,
            },
        );
        steam.detach(&tx);
        assert!(steam.last.is_none());
        assert!(steam.verified.is_empty());
        assert!(matches!(rx.try_recv(), Ok(Update::Finished(name)) if name == "steam"));
    }

    #[test]
    fn shutdown_is_single_flight_and_a_timeout_leaves_the_client_observable() {
        let (tx, rx) = bounded(8);
        let mut state = Steam {
            live: true,
            ready: true,
            ..Default::default()
        };
        state.shutdown_state(SteamShutdown::Requested, &tx);
        state.close(false, None, &tx).unwrap();
        assert!(state.shutdown && state.client.is_none() && rx.is_empty());
        state.shutdown_state(SteamShutdown::TimedOut, &tx);
        assert!(state.live && state.ready && !state.shutdown);
        assert!(matches!(rx.try_recv(), Ok(Update::SteamCloseFailed(_))));
        state.shutdown_state(SteamShutdown::Complete, &tx);
        assert!(matches!(rx.try_recv(),Ok(Update::Finished(id)) if id=="steam"));
        assert!(!state.live && !state.ready && !state.shutdown);
    }

    #[test]
    fn an_expired_steam_uri_is_reported_once_and_cannot_be_sent_later() {
        let (tx, rx) = bounded(4);
        let now = Instant::now();
        let mut steam = Steam {
            pending: Some(SteamOpen {
                task: "sample".into(),
                app: "42".into(),
                installed: true,
                expected_root: None,
                deadline: now + Duration::from_secs(1),
            }),
            ..Default::default()
        };
        steam.expire_pending(&tx, now);
        assert!(steam.pending.is_some() && rx.is_empty());
        steam.expire_pending(&tx, now + Duration::from_secs(1));
        assert!(matches!(rx.try_recv(),Ok(Update::Error(id, EXPIRED)) if id=="sample"));
        steam.expire_pending(&tx, now + Duration::from_secs(2));
        assert!(steam.pending.is_none() && rx.is_empty());
    }
}
