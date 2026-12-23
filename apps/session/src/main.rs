//! The session actor owns SQLite, the navigation stacks and focus generations.
//! Slow work reports back through private queues, never through a public socket.
mod clients;
mod db;
mod focus;
mod hardware;
mod interaction;
mod library;
mod notices;
mod pages;
mod run;
mod scene;
mod tasks;
mod workers;

use anyhow::{ensure, Context as _, Result};
use crossbeam_channel::{bounded, Receiver, Sender};
use db::Paths;
use focus::Focus;
use pages::Pages;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use tasks::Tasks;
use wdeck_input::{InputCommand as Input, InputEvent};
use wdeck_performance as perf;
use wdeck_platform as platform;
use wdeck_protocol::*;
use workers::Work;

static STOP: AtomicBool = AtomicBool::new(false);
extern "C" fn terminate(_: i32) {
    STOP.store(true, Ordering::Release);
}
enum Signal {
    Chassis(hardware::Button),
    Display(platform::Event),
    Controller(InputEvent),
    Power(perf::Event),
    Ended(&'static str),
}
fn forward<T: Send + 'static>(
    name: &'static str,
    incoming: mpsc::Receiver<T>,
    out: Sender<Signal>,
    wrap: fn(T) -> Signal,
) {
    thread::spawn(move || {
        for value in incoming {
            if out.send(wrap(value)).is_err() {
                return;
            }
        }
        let _ = out.send(Signal::Ended(name));
    });
}
struct Services {
    _chassis: Option<hardware::Chassis>,
    display: mpsc::Sender<platform::Command>,
    input: mpsc::Sender<Input>,
    power: mpsc::Sender<perf::Command>,
    handles: Vec<thread::JoinHandle<()>>,
}
impl Drop for Services {
    fn drop(&mut self) {
        let _ = self.input.send(Input::Shutdown);
        let _ = self.power.send(perf::Command::Shutdown);
        let _ = self.display.send(platform::Command::Shutdown);
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
    }
}
fn enabled(key: &str) -> bool {
    std::env::var(key).as_deref() == Ok("1")
}
impl Services {
    fn open(
        paths: &Paths,
        tx: Sender<Signal>,
        db: &rusqlite::Connection,
        managed: bool,
    ) -> Result<Self> {
        let display = std::env::var("DISPLAY").context("DISPLAY is required")?;
        let mut devices = vec![];
        if managed {
            let cfg = paths.platform.join("devices.json");
            if cfg.is_file() {
                devices = serde_json::from_slice(&fs::read(cfg)?)?;
            }
            wdeck_layouts::apply_saved_calibrations(db, &mut devices)?;
        }
        let x = platform::spawn(Some(display.clone()))?;
        let pad = wdeck_input::spawn(wdeck_input::InputOptions {
            devices,
            display: Some(display),
            allow_virtual_gamepad: false,
        })?;
        let journal = paths.runtime.join(if managed {
            "performance.json"
        } else {
            "preview-performance.json"
        });
        if managed {
            ensure!(
                std::env::var_os("WDECK_PERF_JOURNAL").as_deref() == Some(journal.as_os_str()),
                "performance journal does not match supervisor"
            );
        }
        let power = perf::spawn(perf::Options::from_environment(
            journal,
            managed && enabled("WDECK_FPS_EXCLUSIVE"),
        ))?;
        forward("display", x.events, tx.clone(), Signal::Display);
        forward("input", pad.events, tx.clone(), Signal::Controller);
        forward("power", power.events, tx.clone(), Signal::Power);
        if managed {
            let _ = power.commands.send(perf::Command::Restore);
            let _ = power.commands.send(perf::Command::Probe);
        }
        Ok(Self {
            _chassis: if managed {
                hardware::Chassis::start(paths, tx)
                    .map_err(|_| eprintln!("wDeck chassis unavailable"))
                    .ok()
            } else {
                None
            },
            display: x.commands,
            input: pad.commands,
            power: power.commands,
            handles: vec![pad.thread, power.thread, x.thread],
        })
    }
}
#[derive(Default)]
struct Monitoring {
    heartbeat: Option<PathBuf>,
    ready: bool,
    sequence: u64,
    next: Option<Instant>,
    status: Option<Instant>,
    recently_failed: VecDeque<Instant>,
    last_scan: Option<Instant>,
    pending_shortcut: Option<(u64, platform::Shortcut, Instant)>,
    errors: HashSet<&'static str>,
    low: bool,
}
#[derive(Default)]
struct Controls {
    power_menu: bool,
    suspended_at: Option<Instant>,
    close_after_focus: Option<(u64, platform::Command)>,
    snapshot: wdeck_device::DeviceSnapshot,
    capabilities: perf::Capabilities,
    nested: perf::NestedCapabilities,
    fingerprint: Option<wdeck_launcher::RuntimeFingerprint>,
    applied: Option<(String, u32, perf::Settings)>,
    default_profile: Option<perf::Profile>,
    applying: Option<(u64, String, u32, perf::Settings)>,
    control_serial: u64,
    restore_pending: bool,
    bottom_lit: bool,
    bottom_requested: bool,
    bottom_disabled: bool,
}
struct Core {
    paths: Paths,
    managed: bool,
    db: rusqlite::Connection,
    theme: Theme,
    status: Status,
    ui: clients::Clients,
    services: Services,
    workers: workers::Workers,
    run: run::Runtime,
    workflow: wdeck_workflow::Workflow,
    archives: wdeck_archive_ui::Archives,
    layouts: wdeck_layouts::Layouts,
    notices: notices::Notices,
    focus: Focus,
    tasks: Tasks,
    pages: Pages,
    control: Controls,
    monitor: Monitoring,
    games: Vec<db::Record>,
    apps: Vec<wdeck_browse::DesktopApp>,
    pins: HashSet<String>,
    launching: Option<String>,
    pending_launch: HashMap<String, Instant>,
    pending_backups: HashSet<String>,
    played: HashSet<String>,
    steam_roots: Vec<PathBuf>,
    pending_files: Option<(Option<Pick>, PathBuf)>,
    notice: Option<wdeck_input::Notice>,
    deferred_toast: Option<Toast>,
    waiting: Option<(Role, String, bool, Instant)>,
    remove_after: HashSet<Role>,
    last_scene: HashMap<Role, (bool, String)>,
    bottom_events: u64,
    done: bool,
}
impl Core {
    fn create(
        paths: Paths,
        managed: bool,
        tx: Sender<Signal>,
        updates: Sender<clients::Update>,
    ) -> Result<Self> {
        let db = paths.database()?;
        let theme = db::theme(&db)?;
        let status = Status {
            clock: clock(),
            ..Default::default()
        };
        let mut ui = clients::Clients::new(updates);
        let seat = if managed {
            Some(std::env::var("WDECK_SESSION_ID")?)
        } else {
            None
        };
        let heartbeat = if managed {
            let path = paths.runtime.join("heartbeat");
            ensure!(
                std::env::var_os("WDECK_HEARTBEAT").as_deref() == Some(path.as_os_str()),
                "heartbeat mismatch"
            );
            Some(path)
        } else {
            None
        };
        let services = Services::open(&paths, tx, &db, managed)?;
        let _ = services.input.send(Input::SetQuiet(theme.quiet));
        let _ = services.input.send(Input::SetDoubleClick(
            db::preference(&db, "double_home")?.unwrap_or(true),
        ));
        let games = db::list(&db)?;
        let pins = db::preference(&db, "pins")?.unwrap_or_default();
        let workflow =
            wdeck_workflow::Workflow::open(&db, db::library_root(&db, &paths)?, paths.art.clone())?;
        let archives = wdeck_archive_ui::Archives::open(paths.saves.clone())?;
        let run = run::Runtime::spawn(paths.clone());
        let workers = workers::Workers::new(&paths, seat);
        workers.queue(Work::Scan);
        workers.queue(Work::Apps);
        workers.queue(Work::Status);
        let notices = notices::Notices::open(paths.platform.join("notifications.py"), managed);
        ui.start(&paths.bin, Role::Home, &theme, &status)?;
        let mut core = Self {
            paths,
            managed,
            db,
            theme,
            status,
            ui,
            services,
            workers,
            run,
            workflow,
            archives,
            layouts: wdeck_layouts::Layouts::new(false),
            notices,
            focus: Default::default(),
            tasks: Default::default(),
            pages: Default::default(),
            control: Controls {
                bottom_lit: true,
                ..Default::default()
            },
            monitor: Monitoring {
                heartbeat,
                status: Some(Instant::now()),
                last_scan: Some(Instant::now()),
                ..Default::default()
            },
            games,
            apps: vec![],
            pins,
            launching: None,
            pending_launch: HashMap::new(),
            steam_roots: vec![],
            pending_backups: HashSet::new(),
            played: HashSet::new(),
            pending_files: None,
            notice: None,
            deferred_toast: None,
            waiting: None,
            remove_after: HashSet::new(),
            last_scene: HashMap::new(),
            bottom_events: 0,
            done: false,
        };
        core.protect_roots()?;
        core.library();
        core.go("home")?;
        Ok(core)
    }
    fn trace(&self, what: &str) {
        if std::env::var_os("WDECK_TIMING").is_none() {
            return;
        }
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        unsafe {
            libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
        }
        eprintln!(
            "timing session {what} {}",
            ts.tv_sec * 1000000 + ts.tv_nsec / 1000
        );
    }
    fn inform(&mut self, text: impl Into<String>) {
        if let Some(role) = self.focus.active().and_then(|t| t.role) {
            self.ui.emit(role, Event::Message(text.into()));
        } else {
            self.banner(Toast {
                id: "home".into(),
                title: "wDeck".into(),
                body: text.into(),
                ..Default::default()
            });
        }
    }
    fn checkpoint(&mut self) -> Result<()> {
        if self.monitor.ready && self.monitor.next.is_none_or(|t| t <= Instant::now()) {
            self.monitor.sequence += 1;
            if let Some(path) = &self.monitor.heartbeat {
                let tmp = path.with_extension("part");
                fs::write(
                    &tmp,
                    format!("{} {}\n", std::process::id(), self.monitor.sequence),
                )?;
                fs::rename(tmp, path)?;
            }
            self.monitor.next = Some(Instant::now() + Duration::from_secs(6));
        }
        Ok(())
    }
    fn status(&mut self) {
        let mut s = self.control.snapshot.status();
        s.clock = clock();
        s.unread = self.notices.unread();
        if self.status != s {
            self.status = s;
            self.ui.broadcast(Event::Status(self.status.clone()));
        }
    }
    fn tick(&mut self) -> Result<()> {
        self.checkpoint()?;
        for (role, epoch) in self.ui.slow() {
            self.lost(role, epoch)?;
        }
        if let Some((role, _, _, at)) = self.waiting.clone() {
            if at.elapsed() > Duration::from_secs(15) {
                if let Some(epoch) = self.ui.epoch(role) {
                    self.lost(role, epoch)?;
                } else {
                    self.go("home")?;
                }
            }
        }
        if self
            .focus
            .since
            .is_some_and(|t| t.elapsed() > Duration::from_secs(17))
        {
            anyhow::bail!("focus transition timeout");
        }
        if self
            .monitor
            .status
            .is_none_or(|t| t.elapsed() > Duration::from_secs(22))
        {
            self.workers.queue(Work::Status);
            self.monitor.status = Some(Instant::now());
        }
        if self.tasks.steam_ready
            && self
                .monitor
                .last_scan
                .is_none_or(|t| t.elapsed() > Duration::from_secs(40))
        {
            self.workers.queue(Work::Scan);
            self.monitor.last_scan = Some(Instant::now());
        }
        self.expire_launches()?;
        if self.notice.as_ref().is_some_and(|n| {
            n.visible_until <= Instant::now() || !self.notices.active(&n.id, n.generation)
        }) {
            self.hide_toast()?;
        }
        self.status();
        Ok(())
    }
    fn serve(
        &mut self,
        signals: Receiver<Signal>,
        clients: Receiver<clients::Update>,
    ) -> Result<()> {
        let ticker = crossbeam_channel::tick(Duration::from_millis(350));
        let jobs = self.workflow.events().clone();
        let saves = self.archives.events().clone();
        let system = self.notices.events().clone();
        while !self.done && !STOP.load(Ordering::Acquire) {
            crossbeam_channel::select! {
                recv(ticker)->_=>self.tick()?,
                recv(clients)->event=>match event?{
                    clients::Update::Lost(r,e)=>self.lost(r,e)?,
                    clients::Update::Request(r,e,msg)=>{
                        if let Err(err)=self.request(r,e,msg){
                            // Do not emit user text, command arguments, paths or passwords.
                            if self.monitor.errors.insert("client"){eprintln!("wDeck rejected a UI action ({})",kind(&err));}
                            self.inform("未完成操作，请检查选项和文件状态");
                        }
                    }
                },
                recv(signals)->ev=>match ev?{
                    Signal::Chassis(button) => self.chassis(button)?,
                    Signal::Ended(name)=>anyhow::bail!("required service stopped: {name}"),
                    Signal::Controller(msg)=>self.input(msg)?,
                    Signal::Power(msg)=>self.power(msg)?,
                    Signal::Display(msg)=>self.display(msg)?,
                },
                recv(self.run.messages)->ev=>self.runtime(ev?)?,
                recv(self.workers.rx)->ev=>self.work(ev?)?,
                recv(jobs)->ev=>{
                    match self.workflow.handle(&self.db,ev?,db::register){
                        Ok(out)=>self.import_result(out,false)?,
                        Err(_)=>self.inform("导入未完成，已保留任务记录"),
                    }
                },
                recv(saves)->ev=>match self.archives.handle(&self.db,ev?){
                    Ok(out)=>self.save_result(out)?,Err(_)=>self.inform("存档操作未完成，请检查备份位置"),
                },
                recv(system)->ev=>{
                    if let Some(toast)=self.notices.handle(ev?){self.toast(toast);}
                    self.update_notices()?;
                },
            }
        }
        Ok(())
    }
}
fn kind(e: &anyhow::Error) -> &'static str {
    if e.is::<rusqlite::Error>() {
        "database"
    } else if e.is::<std::io::Error>() {
        "I/O"
    } else {
        "invalid or unavailable"
    }
}
fn clock() -> String {
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut t = std::mem::zeroed();
        if libc::localtime_r(&now, &mut t).is_null() {
            return String::new();
        }
        format!("{:02}:{:02}", t.tm_hour, t.tm_min)
    }
}
fn main() -> Result<()> {
    unsafe {
        libc::umask(0o077);
        libc::signal(libc::SIGTERM, terminate as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, terminate as *const () as libc::sighandler_t);
        libc::signal(libc::SIGHUP, terminate as *const () as libc::sighandler_t);
    }
    let managed = enabled("WDECK_MANAGED");
    ensure!(
        managed || std::env::args().nth(1).as_deref() == Some("--preview"),
        "Use the session supervisor or supply --preview on an isolated X display"
    );
    let paths = Paths::open()?;
    let _lock = paths.lock()?;
    if managed && std::env::args().nth(1).as_deref() == Some("--recover-bottom") {
        return workers::recover_backlight(&paths, std::env::var("WDECK_SESSION_ID")?);
    }
    let (tx, rx) = bounded(512);
    let (update, clients) = bounded(192);
    let mut core = Core::create(paths, managed, tx, update)?;
    let result = core.serve(rx, clients);
    core.notices.shutdown();
    result
}
