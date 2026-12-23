//! Process ownership is resolved off the UI and input paths. A launcher PID
//! exiting does not imply the end of the application.
use crate::db::{Paths, Record};
use crossbeam_channel::{bounded, Receiver, Sender};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;
use wdeck_launcher::{
    self as launch, ProcessIdentity as Process, ProcessMatch, SteamClient, SteamSettings,
    SteamShutdown, SteamStatus,
};
use wdeck_protocol::Runner;

pub enum Start {
    Game(Box<Record>, wdeck_archive_ui::Policy),
    Desktop(wdeck_browse::DesktopApp),
    Client,
    Steam { app: String, installed: bool },
    ShutdownSteam { busy: bool },
    Windows(Vec<Process>),
    Stop,
}
pub enum Update {
    Processes(String, Vec<Process>),
    Finished(String),
    Error(String, &'static str),
    Steam {
        ready: bool,
        clients: Vec<Process>,
        games: HashMap<String, Vec<Process>>,
    },
    Backup {
        task: String,
        failed: bool,
    },
}
pub struct Runtime {
    pub requests: Sender<Start>,
    pub messages: Receiver<Update>,
}
struct Native {
    handle: launch::LaunchedGame,
    guard: wdeck_saves::InstallGuard,
    roots: wdeck_saves::SaveRoots,
    policy: wdeck_archive_ui::Policy,
    empty: Option<Instant>,
    last: Vec<Process>,
}
#[derive(Default)]
struct Steam {
    client: Option<SteamClient>,
    live: bool,
    ready: bool,
    shutdown: bool,
    pending: Option<(String, bool, Instant)>,
    last: Option<(Vec<Process>, HashMap<String, Vec<Process>>)>,
}
fn reason(e: launch::LauncherError) -> &'static str {
    use launch::LauncherError::*;
    match e {
        RuntimeUnavailable => "未找到可用的 Proton ARM64 和 Steam Linux Runtime 4",
        RuntimeUpdating => "运行器正在更新，请稍后重试",
        RuntimeChanged => "运行器版本已变化，请在游戏设置中重新确认",
        PrefixUnavailable => "无法打开独立前缀",
        InstallBusy => "该安装已在使用",
        InvalidWorkingDirectory => "工作目录不可用",
        InvalidEntry | InvalidInstall => "游戏位置或启动程序不可用",
        InvalidArguments => "启动参数无效",
        InvalidLocale => "语言设置无效",
        SteamExternalClient => "检测到其他会话的 Steam，未接管该实例",
        SteamBusy => "Steam 正在下载、更新或同步",
        SteamActiveGame => "请先退出 Steam 游戏",
        SteamActivityUnknown => "暂时不能确认 Steam 是否已空闲",
        SteamNotReady => "Steam 仍在启动或退出",
        SteamUnavailable => "未找到可用的 Steam 客户端",
        InvalidGraphics | GraphicsUnavailable => "当前合成器不支持所选缩放，请恢复默认值",
        _ => "启动失败，未获得有效的进程标识",
    }
}
fn start_game(
    paths: &Paths,
    r: &Record,
    policy: wdeck_archive_ui::Policy,
) -> Result<Native, &'static str> {
    let g = &r.install;
    let roots = r.roots(paths);
    let guard = wdeck_archive_ui::before_launch(&paths.saves, g.id, &roots)
        .map_err(|_| "存档占用或上次恢复尚未完成")?;
    let runner = match g.runner {
        Runner::Proton => launch::Runner::ProtonArm64 {
            steam_root: launch::default_steam_root().ok_or("未找到运行器目录")?,
        },
        Runner::Native => launch::Runner::Native,
        Runner::Java => launch::Runner::Java {
            executable: if r.options.java.is_empty() {
                "/usr/bin/java".into()
            } else {
                r.options.java.clone().into()
            },
        },
        Runner::Steam => return Err("Steam 安装需要官方客户端"),
    };
    let entry = if g.entry.is_absolute() {
        g.entry
            .strip_prefix(&g.root)
            .map_err(|_| "入口不在游戏目录内")?
            .to_owned()
    } else {
        g.entry.clone()
    };
    let s = launch::LaunchSpec {
        install_id: g.id,
        install_root: g.root.clone(),
        entry,
        runner,
        working_dir: (!r.options.working_dir.is_empty())
            .then(|| PathBuf::from(&r.options.working_dir)),
        args: shlex::split(&r.options.args).ok_or("启动参数中有未闭合的引号")?,
        locale: (!r.options.locale.is_empty()).then(|| r.options.locale.clone()),
        prefix_root: paths.prefixes.clone(),
        expected_runtime: r.options.runtime.clone(),
        cgroup: None,
    };
    let handle = if r.options.graphics == Default::default() {
        launch::launch(&s)
    } else {
        launch::launch_nested(&s, &r.options.graphics, 1920, 1080)
    }
    .map_err(reason)?;
    Ok(Native {
        handle,
        guard,
        roots,
        policy,
        empty: None,
        last: vec![],
    })
}
fn desktop_token(id: Process, token: Uuid) -> bool {
    use std::io::Read;
    if launch::inspect_process(id.pid).ok() != Some(id) {
        return false;
    }
    let Ok(file) = fs::File::open(format!("/proc/{}/environ", id.pid)) else {
        return false;
    };
    let mut buf = vec![];
    if file.take(192 * 1024).read_to_end(&mut buf).is_err() {
        return false;
    }
    let needle = format!("WDECK_APP_RUN_ID={token}");
    buf.split(|&b| b == 0).any(|s| s == needle.as_bytes())
        && launch::inspect_process(id.pid).ok() == Some(id)
}
impl Steam {
    fn init(&mut self) -> launch::Result<&mut SteamClient> {
        if self.client.is_none() {
            self.client = Some(SteamClient::new(SteamSettings::for_current_session()?)?);
        }
        Ok(self.client.as_mut().unwrap())
    }
    fn start(&mut self, game: Option<(String, bool)>) -> launch::Result<()> {
        let manager = game.is_none();
        let client = self.init()?;
        if manager {
            client.manage()?;
        } else {
            client.start()?;
        }
        self.live = true;
        if let Some((app, installed)) = game {
            self.pending = Some((app, installed, Instant::now()));
        }
        Ok(())
    }
    fn close(&mut self, busy: bool) -> launch::Result<()> {
        let active = self.pending.is_some() || busy;
        self.init()?.shutdown(active)?;
        self.shutdown = true;
        Ok(())
    }
    fn poll(&mut self, tx: &Sender<Update>) -> launch::Result<()> {
        if !self.live {
            return Ok(());
        }
        let Some(client) = self.client.as_mut() else {
            return Ok(());
        };
        if self.shutdown {
            match client.poll_shutdown()? {
                SteamShutdown::Complete => self.shutdown = false,
                SteamShutdown::TimedOut => {
                    self.shutdown = false;
                    let _ = tx.send(Update::Error("steam".into(), "Steam 尚未退出，已停止等待"));
                }
                _ => return Ok(()),
            }
        }
        match client.status()? {
            SteamStatus::Starting | SteamStatus::Stopping => return Ok(()),
            SteamStatus::Stopped | SteamStatus::External => {
                self.ready = false;
                self.live = false;
                self.last = None;
                if let Some((app, _, _)) = self.pending.take() {
                    let _ = tx.send(Update::Error(steam_task(&app), "Steam 未能完成启动"));
                }
                let _ = tx.send(Update::Finished("steam".into()));
                return Ok(());
            }
            SteamStatus::Ready { .. } => {}
        }
        if let Some((app, installed, start)) = self.pending.take() {
            let action = if installed {
                client.open_app(&app).map(|_| ())
            } else {
                client.show_install(&app)
            };
            if let Err(e) = action {
                if e == launch::LauncherError::SteamNotReady
                    && start.elapsed() < Duration::from_secs(45)
                {
                    self.pending = Some((app, installed, start));
                } else {
                    let _ = tx.send(Update::Error(steam_task(&app), reason(e)));
                }
            }
        }
        let mut clients = vec![];
        let mut games = HashMap::<String, Vec<Process>>::new();
        for p in client.owned_processes()? {
            if p.evidence.matched_by == ProcessMatch::SteamClient {
                clients.push(p.evidence.identity);
            } else if let Some(app) = p.app_id {
                games.entry(app).or_default().push(p.evidence.identity);
            }
        }
        if self
            .last
            .as_ref()
            .is_none_or(|(a, b)| *a != clients || *b != games)
            || !self.ready
        {
            self.last = Some((clients.clone(), games.clone()));
            self.ready = true;
            let _ = tx.send(Update::Steam {
                ready: true,
                clients,
                games,
            });
        }
        Ok(())
    }
}
fn steam_task(app: &str) -> String {
    crate::db::steam_id(app).map_or_else(|| "steam".into(), |id| id.to_string())
}
struct Desktop {
    token: Uuid,
    start: Instant,
    seen: bool,
    last: Vec<Process>,
}
impl Runtime {
    pub fn spawn(paths: Paths) -> Self {
        let (requests, commands) = bounded::<Start>(32);
        let (tx, messages) = bounded(100);
        thread::spawn(move || {
            let mut active = HashMap::<String, Native>::new();
            let mut desktop = HashMap::<String, Desktop>::new();
            let mut steam = Steam::default();
            let mut windows = vec![];
            let mut last_tick = Instant::now();
            let mut last_steam = Instant::now();
            let (open_tx, open_rx) = bounded::<(String, Result<Native, &'static str>)>(4);
            let mut starting = HashSet::new();
            loop {
                let idle =
                    active.is_empty() && !steam.live && desktop.is_empty() && starting.is_empty();
                let incoming = if idle {
                    commands.recv().ok()
                } else {
                    match commands.recv_timeout(Duration::from_millis(145)) {
                        Ok(v) => Some(v),
                        Err(crossbeam_channel::RecvTimeoutError::Timeout) => None,
                        Err(_) => break,
                    }
                };
                let mut force = false;
                if let Some(action) = incoming {
                    match action {
                        Start::Stop => break,
                        Start::Windows(ids) => {
                            if windows != ids {
                                windows = ids;
                                force = true;
                            }
                        }
                        Start::Game(record, policy) => {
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
                                let _ = result.send((task, start_game(&paths, &record, policy)));
                            });
                        }
                        Start::Desktop(app) => {
                            let token = Uuid::new_v4();
                            let task = format!("app:{}", app.id);
                            let tx = tx.clone();
                            desktop.insert(
                                task.clone(),
                                Desktop {
                                    token,
                                    start: Instant::now(),
                                    seen: false,
                                    last: vec![],
                                },
                            );
                            thread::spawn(move || {
                                if app.launch(token).is_err() {
                                    let _ = tx.send(Update::Error(task, "无法打开该应用"));
                                }
                            });
                        }
                        Start::Client => {
                            if let Err(e) = steam.start(None) {
                                let _ = tx.send(Update::Error("steam".into(), reason(e)));
                            }
                        }
                        Start::Steam { app, installed } => {
                            if let Err(e) = steam.start(Some((app.clone(), installed))) {
                                let _ = tx.send(Update::Error(steam_task(&app), reason(e)));
                            }
                        }
                        Start::ShutdownSteam { busy } => {
                            if let Err(e) = steam.close(busy) {
                                let _ = tx.send(Update::Error("steam".into(), reason(e)));
                            }
                        }
                    }
                } else if idle {
                    break;
                }
                for (task, result) in open_rx.try_iter() {
                    starting.remove(&task);
                    match result {
                        Ok(game) => {
                            active.insert(task, game);
                            force = true;
                        }
                        Err(e) => {
                            let _ = tx.send(Update::Error(task, e));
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
                if steam.live
                    && (force
                        || last_steam.elapsed()
                            >= Duration::from_millis(if steam.ready { 1250 } else { 450 }))
                {
                    last_steam = Instant::now();
                    if let Err(e) = steam.poll(&tx) {
                        if e == launch::LauncherError::SteamExternalClient {
                            steam.live = false;
                        }
                        let _ = tx.send(Update::Error("steam".into(), reason(e)));
                    }
                }
                desktop.retain(|key, app| {
                    let current = windows
                        .iter()
                        .filter(|id| desktop_token(**id, app.token))
                        .copied()
                        .collect::<Vec<_>>();
                    if current != app.last {
                        app.last = current.clone();
                        let _ = tx.send(Update::Processes(key.clone(), current));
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
                    let retain = app.start.elapsed() < grace || !app.last.is_empty();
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
                    let _ = game.handle.try_wait();
                }
                let Ok(snapshot) = launch::ProcessSnapshot::capture() else {
                    continue;
                };
                for (key, game) in &mut active {
                    let group = game.handle.processes_in(&snapshot);
                    let ids: Vec<_> = group.into_iter().map(|p| p.identity).collect();
                    if ids != game.last {
                        game.last = ids.clone();
                        let _ = tx.send(Update::Processes(key.clone(), ids));
                    }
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
                    let _ = tx.send(Update::Finished(key.clone()));
                    let root = paths.saves.clone();
                    let report = tx.clone();
                    thread::spawn(move || {
                        let status = wdeck_archive_ui::after_exit(
                            &root,
                            game.guard,
                            &game.roots,
                            game.policy,
                        );
                        let _ = report.send(Update::Backup {
                            task: key,
                            failed: status.is_err(),
                        });
                    });
                }
            }
        });
        Self { requests, messages }
    }
}
impl Drop for Runtime {
    fn drop(&mut self) {
        let _ = self.requests.try_send(Start::Stop);
    }
}
