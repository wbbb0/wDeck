//! The session actor owns SQLite, the navigation stacks and focus generations.
//! Slow work reports back through private queues, never through a public socket.
#![recursion_limit = "256"]
mod absolute;
mod activity;
mod applications;
mod audio;
mod brightness;
mod catalog;
mod clients;
mod db;
mod disk;
mod downloads;
mod file_requests;
mod file_tasks;
mod focus;
mod frame;
mod gamepads;
mod handheld;
mod handoff;
mod hardware;
mod hud_sample;
mod idle;
mod imports;
mod interaction;
mod legacy;
mod library;
mod library_transfer;
mod local_sources;
mod management;
mod memory;
mod motion;
mod network;
mod notices;
#[cfg(test)]
#[path = "../../../tests/fixtures/nup.rs"]
mod nup;
mod osk;
mod overlay;
mod pages;
mod patch_jobs;
mod patch_picker;
mod patches;
mod pause;
mod playtime;
mod previews;
mod proxy_health;
mod remote_input;
mod repair;
mod resources;
mod routes;
mod run;
mod save_settings;
mod save_sync;
mod scene;
pub(crate) mod share;
mod showcase;
mod startup;
mod steam_list;
mod switch_tasks;
mod tasks;
#[cfg(test)]
mod test_process;
mod update_guard;
mod updater;
mod warnings;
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
    Network,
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
    networks: routes::Networks,
    _chassis: Option<hardware::Chassis>,
    display: mpsc::Sender<platform::Command>,
    input: wdeck_input::InputCommands,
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
        system_keys: wdeck_input::SystemKeys,
    ) -> Result<Self> {
        let display = std::env::var("DISPLAY").context("DISPLAY is required")?;
        let mut devices = vec![];
        if managed {
            let cfg = paths.platform.join("devices.json");
            if cfg.is_file() {
                devices = serde_json::from_slice(&fs::read(cfg)?)?;
            }
            if wdeck_launcher::gamescope_x86() {
                handheld::ally_controls(&mut devices)?;
            }
            wdeck_layouts::apply_saved_calibrations(db, &mut devices)?;
        }
        let control = if managed {
            platform::FocusControl::SessionOwner
        } else {
            platform::FocusControl::Shared
        };
        let x = platform::spawn_with_focus(Some(display.clone()), control)?;
        let pad = wdeck_input::spawn(wdeck_input::InputOptions {
            system_keys,
            devices,
            display: Some(display),
        })?;
        let journal = paths.runtime.join(if managed {
            "performance.json"
        } else {
            "preview-performance.json"
        });
        if managed && perf::system_controls_supported() {
            ensure!(
                std::env::var_os("WDECK_PERF_JOURNAL").as_deref() == Some(journal.as_os_str()),
                "performance journal does not match supervisor"
            );
        }
        let power = perf::spawn(perf::Options::from_environment(
            journal,
            managed && perf::system_controls_supported() && enabled("WDECK_FPS_EXCLUSIVE"),
        ))?;
        forward("display", x.events, tx.clone(), Signal::Display);
        forward("input", pad.events, tx.clone(), Signal::Controller);
        forward("power", power.events, tx.clone(), Signal::Power);
        if managed {
            let _ = power.commands.send(perf::Command::Restore);
            let _ = power.commands.send(perf::Command::Probe);
        }
        Ok(Self {
            networks: routes::Networks::start(managed, tx.clone()),
            _chassis: if managed && !wdeck_launcher::gamescope_x86() {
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
    memory: memory::Sampling,
    hud_sampling: hud_sample::Sampling,
    playtime: playtime::Clock,
    seat: scene::SeatEvidence,
    motion: motion::Motion,
    files_preview: previews::FilesPreview,
    builtin_previews: previews::BuiltinPreviews,
    preview_timer: Option<Receiver<Instant>>,
    departing_preview: Option<u64>,
    heartbeat: Option<PathBuf>,
    home_focused: bool,
    frame: Option<frame::Plan>,
    sequence: u64,
    next: Option<Instant>,
    status: Option<Instant>,
    input_failures: VecDeque<Instant>,
    home_failures: VecDeque<Instant>,
    launch_gate: library::LaunchGate,
    // Until the first window or exit, a shortcut startup belongs to LaunchGate,
    // even after its original user intent or automatic deadline has elapsed.
    shortcut_starts: HashSet<String>,
    shortcuts: scene::shortcuts::Targets,
    directions: scene::directions::Directions,
    launch_timer: Option<Receiver<Instant>>,
    game_launches: HashMap<String, library::GameLaunch>,
    launch_intent: Option<library::intent::LaunchIntent>,
    home_runs: HashMap<String, GameState>,
    home_imports: std::collections::BTreeMap<String, Game>,
    last_scan: Option<Instant>,
    catalog: catalog::ScanState,
    legacy: legacy::LegacyView,
    install_pending: bool,
    pending_shortcut: Option<(u64, overlay::Pending, Instant)>,
    errors: HashSet<&'static str>,
    low: bool,
    controller_nodes: HashMap<String, u64>,
    controller_missing: Option<Instant>,
    controller_notified: bool,
    route: gamepads::Route,
    pad_routes: scene::Routes,
    input_history: gamepads::History,
    warnings: warnings::Warnings,
    power_failed: bool,
}
impl Monitoring {
    fn entered_low_battery(&mut self, power: &wdeck_device::PowerState) -> bool {
        let was_low = self.low;
        self.low = match (power.plugged, power.battery_percent) {
            (Some(true), _) => false,
            (Some(false), Some(percent)) => percent <= 12,
            _ => return false,
        };
        self.low && !was_low
    }

    fn interactive(&self, managed: bool) -> bool {
        self.frame.is_none() && (!managed || self.sequence != 0)
    }

    fn accepts(&self, managed: bool, cmd: &Command) -> bool {
        self.interactive(managed) || matches!(cmd, Command::Pong(_) | Command::Online { .. })
    }

    fn controls_ready(&self) -> bool {
        !self.power_failed && self.controllers_grabbed()
    }

    fn controllers_grabbed(&self) -> bool {
        ["inputplumber:xb360", "inputplumber:keyboard"]
            .iter()
            .all(|key| self.controller_nodes.contains_key(*key))
    }

    fn clear_control_loss(&mut self) {
        self.controller_missing = None;
        self.controller_notified = false;
    }

    fn control_timeout(
        &mut self,
        managed: bool,
        gamescope: bool,
        now: Instant,
    ) -> (Option<&'static str>, bool) {
        if !managed || !self.home_focused || !self.seat.checks_control_timeout() {
            self.clear_control_loss();
            return (None, false);
        }
        if self.controls_ready() {
            let notice = self.controller_notified.then_some("手柄已重新连接");
            self.clear_control_loss();
            return (notice, false);
        }
        let elapsed = now.saturating_duration_since(*self.controller_missing.get_or_insert(now));
        let can_wait = self.sequence > 0 && gamescope;
        let warn = elapsed >= Duration::from_secs(3) && !self.controller_notified;
        self.controller_notified |= warn;
        let notice = warn.then_some(if can_wait {
            "手柄暂不可用，可继续使用触摸或键鼠"
        } else {
            "设备控制异常，任务结束后将返回原会话"
        });
        (notice, !can_wait && elapsed >= Duration::from_secs(15))
    }

    fn can_publish(&self, managed: bool, home_frame: bool) -> bool {
        // Startup requires confirmed focus AND both exclusive device grabs.
        // Later disconnections use the reconnection grace period while keeping
        // the watchdog alive, so a running game does not lose the whole seat.
        self.home_focused
            && (self.sequence > 0
                || !managed
                || (home_frame && self.seat.accepts_input() && self.controls_ready()))
    }
}
#[cfg(test)]
mod monitoring_tests {
    use super::*;
    #[test]
    fn missing_power_does_not_rearm_the_low_battery_notice() {
        let mut monitor = Monitoring::default();
        let low = wdeck_device::PowerState {
            plugged: Some(false),
            battery_percent: Some(10),
            ..Default::default()
        };
        assert!(monitor.entered_low_battery(&low));
        assert!(!monitor.entered_low_battery(&Default::default()));
        assert!(!monitor.entered_low_battery(&low));
    }

    #[test]
    fn low_battery_warns_once_until_charging_or_recovery() {
        let mut monitor = Monitoring::default();
        let mut sample = |percent, plugged| {
            monitor.entered_low_battery(&wdeck_device::PowerState {
                battery_percent: Some(percent),
                plugged: Some(plugged),
                ..Default::default()
            })
        };
        assert!(!sample(13, false));
        assert!(sample(12, false));
        assert!(!sample(8, false));
        assert!(!sample(8, true));
        assert!(sample(8, false));
        assert!(!sample(13, false));
        assert!(sample(12, false));
    }

    #[test]
    fn exclusive_devices_and_focus_alone_cannot_publish_startup() {
        let mut m = Monitoring {
            home_focused: true,
            ..Default::default()
        };
        m.controller_nodes.insert("inputplumber:xb360".into(), 1);
        m.controller_nodes.insert("inputplumber:keyboard".into(), 2);
        assert!(!m.can_publish(true, false));
        assert!(!m.accepts(true, &Command::Open(Route::Add)));
    }

    #[test]
    fn no_launch_or_import_while_the_first_heartbeat_is_pending() {
        let mut m = Monitoring {
            home_focused: true,
            ..Default::default()
        };
        m.controller_nodes.insert("inputplumber:xb360".into(), 1);
        let play = Command::Game {
            id: "test".into(),
            action: GameAction::Play,
        };
        let add = Command::Open(Route::Add);
        assert!(!m.can_publish(true, true));
        assert!(m.accepts(true, &Command::Pong(1)));
        assert!(m.accepts(true, &Command::Online { window: 1 }));
        assert!(!m.accepts(true, &play) && !m.accepts(true, &add));
        assert!(m.accepts(false, &play));
        m.controller_nodes.insert("inputplumber:keyboard".into(), 2);
        assert!(m.can_publish(true, true) && !m.accepts(true, &play));
        m.sequence = 1;
        assert!(m.accepts(true, &play) && m.accepts(true, &add));
    }

    #[test]
    fn only_a_published_gamescope_session_can_wait_out_a_continuous_loss() {
        let now = Instant::now();
        let at = |seconds| now + Duration::from_secs(seconds);
        for (gamescope, sequence, expires) in [(false, 1, true), (true, 0, true), (true, 1, false)]
        {
            let mut m = Monitoring {
                home_focused: true,
                sequence,
                ..Default::default()
            };
            assert_eq!(m.control_timeout(true, gamescope, now), (None, false));
            assert_eq!(m.control_timeout(true, gamescope, at(2)), (None, false));
            assert!(m.control_timeout(true, gamescope, at(3)).0.is_some());
            assert_eq!(m.control_timeout(true, gamescope, at(14)), (None, false));
            assert_eq!(m.control_timeout(true, gamescope, at(15)), (None, expires));
            m.controller_nodes.insert("inputplumber:keyboard".into(), 1);
            m.controller_nodes.insert("inputplumber:xb360".into(), 2);
            assert_eq!(
                m.control_timeout(true, gamescope, at(16)),
                (Some("手柄已重新连接"), false)
            );
            m.controller_nodes.clear();
            assert_eq!(m.control_timeout(true, gamescope, at(16)), (None, false));
            assert_eq!(m.control_timeout(false, gamescope, at(60)), (None, false));
            assert!(m.controller_missing.is_none() && !m.controller_notified);
        }
    }

    #[test]
    fn readiness_waits_for_both_grabs_and_keeps_heartbeats_during_rebinding() {
        let mut m = Monitoring::default();
        assert!(!m.can_publish(false, false));
        m.home_focused = true;
        assert!(m.can_publish(false, false));
        assert!(!m.can_publish(true, true));
        m.controller_nodes.insert("inputplumber:keyboard".into(), 1);
        assert!(!m.can_publish(true, true));
        m.controller_nodes.insert("inputplumber:xb360".into(), 2);
        assert!(m.can_publish(true, true));
        m.power_failed = true;
        assert!(!m.can_publish(true, true));
        m.power_failed = false;
        m.sequence = 1;
        m.controller_nodes.remove("inputplumber:xb360");
        assert!(m.can_publish(true, true) && !m.controls_ready());
        m.controller_nodes.insert("inputplumber:xb360".into(), 3);
        assert!(m.controls_ready());
    }
}
#[derive(Default)]
struct Controls {
    fan: pages::fan::Controller,
    keyboard: osk::Keyboard,
    double_home: bool,
    power_menu: bool,
    power_exit: Option<pages::power::Exit>,
    power_confirm: Option<(u64, String)>,
    startup: startup::Startup,
    leaving: Option<Role>,
    transition: Option<(Role, workers::SystemAction, scene::PowerSeat)>,
    suspended_at: Option<Instant>,
    close_after_focus: Option<(u64, library::CloseRequest)>,
    snapshot: wdeck_device::DeviceSnapshot,
    brightness: brightness::Quick,
    quick_layout: pages::QuickLayout,
    hud: HudConfig,
    idle: idle::State,
    debug_dark: workers::debug_dark::State,
    audio: audio::Controls,
    capabilities: perf::Capabilities,
    profile_generation: Option<u64>,
    profile_access: interaction::ProfileAccess,
    nested: perf::NestedCapabilities,
    runtime: catalog::RuntimeState,
    applied: Option<(String, u32, perf::Settings)>,
    layout_override: Option<wdeck_layouts::BuiltinLayout>,
    profile_override: Option<perf::Profile>,
    cpu_pending: bool,
    applying: Option<(u64, String, u32, perf::Settings)>,
    control_serial: u64,
    frame_target: Option<(String, u32)>,
    restore_pending: bool,
    bottom_lit: bool,
    bottom_timeout: u32,
    bottom_requested: bool,
    bottom_disabled: bool,
}
struct Core {
    health: proxy_health::State,
    paths: Paths,
    managed: bool,
    db: rusqlite::Connection,
    theme: Theme,
    status: Status,
    ui: clients::Clients,
    services: Services,
    workers: workers::Workers,
    run: run::Runtime,
    pause: pause::State,
    workflow: wdeck_workflow::Workflow,
    imports: imports::Views,
    network: network::State,
    save_config: save_settings::Config,
    sync: save_sync::State,
    repair: repair::State,
    archives: wdeck_archive_ui::Archives,
    files_tasks: file_tasks::FileTasks,
    pub(crate) patch_jobs: patch_jobs::Jobs,
    patches: patches::Patches,
    transfers: library_transfer::Transfers,
    steam_list: steam_list::State,
    remote_input: remote_input::State,
    share: share::State,
    gallery: pages::gallery::State,
    downloads: downloads::State,
    download_ui: pages::download::Ui,
    download_notices: downloads::notices::State,
    browser_downloads: downloads::firefox::State,
    disk: disk::State,
    layouts: wdeck_layouts::Layouts,
    notices: notices::Notices,
    focus: Focus,
    focus_guard: scene::FocusGuard,
    tasks: Tasks,
    pages: Pages,
    control: Controls,
    monitor: Monitoring,
    updater: updater::Center,
    switching: pages::switch::State,
    switch_close: switch_tasks::Execution,
    games: Vec<db::Record>,
    maker_aliases: HashMap<String, Vec<String>>,
    apps: Vec<wdeck_browse::DesktopApp>,
    icons: DesktopIcons,
    steam_icon: Option<String>,
    app_preferences: applications::Preferences,
    blurred_apps: HashSet<String>,
    launching: Option<String>,
    pending_launch: HashMap<String, Instant>,
    move_guards: HashMap<uuid::Uuid, wdeck_saves::InstallGuard>,
    dispatched: HashSet<String>,
    pending_player: HashMap<String, uuid::Uuid>,
    activity: activity::History,
    steam_roots: Vec<PathBuf>,
    file_requests: file_requests::Requests,
    local_sources: local_sources::Sources,
    patch_picker: patch_picker::Service,
    overlays: overlay::Overlays,
    volume_indicator: audio::Indicator,
    waiting: Option<(Role, String, bool, Instant)>,
    management: management::Instances,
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
        let quick_layout = pages::QuickLayout::load(&db)?;
        let hud = pages::hud::load(&db)?;
        let (device_kind, _device_name) = handheld::detect()?;
        let keyboard = osk::Keyboard::load(&db, device_kind)?;
        let (clock, weekday) = clock_and_weekday();
        let status = Status {
            auto_keyboard: keyboard.auto,
            keyboard_routing: managed,
            capture_guard: managed,
            observe_overlay_bounds: hud.enabled,
            clock,
            weekday,
            ..Default::default()
        };
        let mut ui = clients::Clients::new(updates);
        ui.artwork = Some(paths.art.clone());
        if managed {
            ui.resources.enable();
        }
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
        let services = Services::open(
            &paths,
            tx,
            &db,
            managed,
            wdeck_layouts::system_keys(device_kind),
        )?;
        let bottom_timeout = db::preference::<u32>(&db, "bottom_timeout")?
            .filter(|v| *v == 0 || (5..=3600).contains(v))
            .unwrap_or(60);
        let idle_settings = db::preference::<idle::Settings>(&db, "idle_power")?
            .filter(idle::Settings::valid)
            .unwrap_or_default();
        let debug_dark =
            workers::debug_dark::State::open(&db, &paths, device_kind, seat.as_deref())?;
        services
            .input
            .send(Input::SetIdleTracking(managed && idle_settings.enabled))?;
        services
            .input
            .send(Input::SetBottomTimeout(bottom_timeout))?;
        let changed_at = Instant::now();
        services.input.send(Input::RecordSidebarBanner {
            changed_at,
            banner: wdeck_input::SidebarBanner::None,
        })?;
        let double_home = db::preference(&db, "double_home")?.unwrap_or(true);
        services.input.send(Input::SetDoubleClick(double_home))?;
        let games = db::list(&db)?;
        let maker_aliases = wdeck_workflow::makers::aliases(&db)?;
        let mut blurred_apps: HashSet<String> =
            db::preference(&db, "blurred_apps")?.unwrap_or_default();
        blurred_apps.remove(":files");
        blurred_apps.remove(":gallery");
        let app_preferences = applications::Preferences::load(&db)?;
        let stored_steam_roots: Vec<PathBuf> =
            db::preference(&db, "steam_roots")?.unwrap_or_default();
        let steam = wdeck_launcher::gamescope_x86().then(wdeck_launcher::steam_root_discovery);
        let steam_roots = steam.as_ref().map_or_else(
            || stored_steam_roots.clone(),
            |steam| catalog::merge_steam_roots(&stored_steam_roots, steam, None, true, true),
        );
        let (library_root, move_roots) = db::workflow_roots(&db, &paths)?;
        let transfers = library_transfer::Transfers::open(&db, &paths.data)?;
        let files_tasks = file_tasks::FileTasks::open(&db, &paths.data, Some(&transfers))?;
        let protected = library::protected_roots(&paths, &games, &steam_roots);
        let mut start_protected = protected.clone();
        start_protected.extend(files_tasks.claims());
        start_protected.extend(transfers.claims());
        let mut workflow = wdeck_workflow::Workflow::open_with_roots(
            &db,
            library_root,
            paths.art.clone(),
            start_protected,
            move_roots,
        )?;
        workflow.set_protected_roots(protected)?;
        let protection_complete = steam.as_ref().is_none_or(|steam| steam.protection_complete);
        workflow.set_source_protection_complete(protection_complete);
        if wdeck_launcher::gamescope_x86() {
            workflow.set_source_protection_probe(catalog::steam_protection_now);
        }
        workflow.set_file_action_roots(
            files_tasks
                .claims()
                .into_iter()
                .chain(transfers.claims())
                .collect(),
        )?;
        let network =
            network::State::open(&db, &mut workflow, paths.data.join("network-credentials"))?;
        let archives = wdeck_archive_ui::Archives::open(paths.saves.clone())?;
        let run = run::Runtime::spawn(paths.clone(), ui.resources.groups.clone());
        let workers = workers::Workers::new(&paths, seat);
        workers.queue(Work::Scan);
        workers.queue(Work::Apps);
        workers.queue(Work::Status);
        let notices = notices::Notices::open(paths.platform.join("notifications.py"), managed);
        ui.start(&paths.bin, Role::Home, &theme, &status)?;
        let mut updater = updater::Center::new(&db, managed);
        updater.attach_frontend(&paths);
        updater.set_network_epoch(
            services.networks.epoch.clone(),
            services.networks.wdeck.clone(),
        );
        workflow.set_network_epoch(services.networks.wdeck.clone());
        updater.frontend.gate_startup();
        let mut core = Self {
            health: proxy_health::State::default(),
            save_config: save_settings::load(&db)?,
            sync: save_sync::State::open(&db)?,
            patch_jobs: patch_jobs::Jobs::open(&db)?,
            steam_list: steam_list::State::new(&paths.data, paths.home.clone()),
            remote_input: remote_input::State::new(
                &db,
                services.input.remote(),
                workers.reports.clone(),
                managed && idle::developer_dark(&paths.runtime),
            )?,
            share: share::State::new(&paths),
            gallery: pages::gallery::State::new(&paths, &db)?,
            downloads: downloads::State::load(&db)?,
            download_ui: Default::default(),
            download_notices: Default::default(),
            browser_downloads: downloads::firefox::State::open(managed, &paths, &db)?,
            paths,
            managed,
            pause: pause::State::new(db::preference(&db, "game-pause")?.unwrap_or_default()),
            updater,
            switching: Default::default(),
            switch_close: Default::default(),
            db,
            theme,
            status,
            ui,
            services,
            workers,
            run,
            imports: imports::Views::new(&workflow),
            workflow,
            network,
            archives,
            files_tasks,
            patches: Default::default(),
            transfers,
            disk: disk::State::default(),
            layouts: wdeck_layouts::Layouts::new(false)
                .with_native(managed)
                .with_device(device_kind),
            notices,
            focus: Default::default(),
            focus_guard: Default::default(),
            tasks: Default::default(),
            pages: Default::default(),
            control: Controls {
                keyboard,
                double_home,
                quick_layout,
                hud,
                bottom_timeout,
                idle: idle::State::new(idle_settings),
                debug_dark,
                runtime: catalog::RuntimeState {
                    steam: steam.map(|steam| steam.state),
                    protection_complete,
                    ..Default::default()
                },
                ..Default::default()
            },
            monitor: Monitoring {
                heartbeat,
                seat: scene::SeatEvidence::new(managed && wdeck_launcher::gamescope_x86()),
                status: Some(Instant::now()),
                last_scan: Some(Instant::now()),
                ..Default::default()
            },
            games,
            maker_aliases,
            apps: vec![],
            icons: Default::default(),
            steam_icon: None,
            app_preferences,
            blurred_apps,
            launching: None,
            pending_launch: HashMap::new(),
            move_guards: HashMap::new(),
            dispatched: HashSet::new(),
            steam_roots,
            pending_player: HashMap::new(),
            activity: Default::default(),
            file_requests: Default::default(),
            local_sources: Default::default(),
            patch_picker: patch_picker::Service::start()?,
            repair: repair::State::default(),
            overlays: overlay::Overlays::new(changed_at),
            volume_indicator: Default::default(),
            waiting: None,
            management: management::Instances::default(),
            remove_after: HashSet::new(),
            last_scene: HashMap::new(),
            bottom_events: 0,
            done: false,
        };
        if core.updater.writable && pages::switch::registered(&core.paths)? {
            core.switching.gate_activation();
        } else {
            core.resume_uninstalls()?;
        }
        core.library();
        if managed && matches!(device_kind, DeviceKind::Odin3 | DeviceKind::PocketDs) {
            core.start_fan(device_kind == DeviceKind::PocketDs);
        }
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
        // Journald splits an inherited stderr stream when the writer PID
        // changes. Emit each measurement in one write, including its newline.
        let us = ts.tv_sec * 1_000_000 + ts.tv_nsec / 1000;
        let _ = std::io::Write::write_all(
            &mut std::io::stderr(),
            format!("timing session {what} {us}\n").as_bytes(),
        );
    }
    fn inform(&mut self, text: impl Into<String>) {
        let text = text.into();
        if let Some(role) = self.focus.active().and_then(|t| t.role) {
            self.emit_page(role, Event::Message(text));
        } else {
            self.local_banner("wDeck", &text);
        }
    }
    fn checkpoint(&mut self, home_frame: bool) -> Result<()> {
        if self.monitor.can_publish(self.managed, home_frame)
            && self.monitor.next.is_none_or(|t| t <= Instant::now())
        {
            let sequence = self.monitor.sequence + 1;
            if let Some(path) = &self.monitor.heartbeat {
                let tmp = path.with_extension("part");
                fs::write(&tmp, format!("{} {}\n", std::process::id(), sequence))?;
                fs::rename(tmp, path)?;
            }
            self.monitor.sequence = sequence;
            self.trace("heartbeat");
            self.monitor.next = Some(Instant::now() + Duration::from_secs(6));
            if self.monitor.sequence == 1 {
                eprintln!("wDeck ready");
                self.activate_running_core()?;
            }
        }
        Ok(())
    }
    fn status(&mut self) {
        let mut s = self.control.snapshot.status();
        (s.clock, s.weekday) = clock_and_weekday();
        s.play_minutes = self
            .monitor
            .playtime
            .sidebar_minutes(&self.focus, Instant::now());
        s.auto_keyboard = self.control.keyboard.auto;
        s.keyboard_routing = self.managed;
        s.capture_guard = self.managed;
        s.observe_overlay_bounds = self.observe_overlay_bounds();
        s.bottom_keyboard =
            self.control.keyboard.auto_bottom() && self.ui.window(Role::Bottom).is_some();
        s.has_warnings = self.monitor.warnings.visible();
        if self.status != s {
            self.status = s;
            self.ui.broadcast(Event::Status(self.status.clone()));
        }
    }
    fn tick(&mut self) -> Result<()> {
        self.share_ap_tick();
        self.proxy_health_tick()?;
        self.fan_tick();
        self.monitor.playtime.checkpoint(&self.db, Instant::now());
        self.write_game_visits();
        self.app_preferences.flush(&self.db);
        self.pause_tick()?;
        self.network_tick();
        self.browser_tick()?;
        self.download_tick()?;
        self.sync_tick()?;
        self.refresh_warnings()?;
        self.update_tick()?;
        self.switch_tick()?;
        self.power_tick()?;
        self.keyboard_tick()?;
        self.refresh_focus_guard()?;
        self.check_frame_timeout()?;
        self.checkpoint(false)?;
        self.idle_tick()?;
        self.hud_sampling_tick()?;
        self.refresh_game_input()?;
        self.release_unused_importer();
        self.file_request_tick()?;
        self.expire_patch_queries()?;
        for event in self.poll_patch_jobs() {
            self.patch_job_event(event)?;
        }
        let drawing = self.monitor.frame.as_ref().and_then(frame::Plan::drawing);
        for (role, epoch) in self.ui.slow(drawing) {
            self.lost(role, epoch)?;
        }
        if let Some((role, _, _, at)) = self.waiting.clone() {
            if self.monitor.seat.checks_focus_timeout() && at.elapsed() > Duration::from_secs(15) {
                self.cancel_launch_host(role);
                if let Some(epoch) = self.ui.epoch(role) {
                    self.lost(role, epoch)?;
                } else {
                    self.go("home")?;
                }
            }
        }
        if self.monitor.seat.checks_focus_timeout()
            && self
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
        let (expired, end_timeout) = self.activity.expire();
        if end_timeout {
            self.inform("游戏尚未结束，请检查任务状态");
        }
        if expired {
            self.cards();
            self.refresh_activity()?;
        }
        if self.overlays.live().is_some_and(|n| {
            n.visible_until <= Instant::now() || !self.notices.active(&n.id, n.generation)
        }) {
            self.hide_toast()?;
        }
        self.expire_volume_indicator()?;
        self.status();
        self.check_controls();
        Ok(())
    }
    fn check_controls(&mut self) {
        let now = Instant::now();
        let (notice, expired) =
            self.monitor
                .control_timeout(self.managed, wdeck_launcher::gamescope_x86(), now);
        if let Some(text) = notice {
            self.inform(text);
        }
        if expired {
            self.restore_main_on_control_loss();
        }
        if expired
            && self.control.leaving.is_none()
            && !self.control.idle.sleep_in_progress(now)
            && !self.busy()
            && self.can_leave_unattended()
        {
            eprintln!("wDeck control lease unavailable, returning to stock");
            self.done = true;
        }
    }

    /// Validate a normal exit while the queues and current UI are still live.
    /// Returning a zero status would log the user out just as surely as a
    /// successful request. Losing this grant must instead resume the session.
    fn serve_until_exit(
        &mut self,
        signals: Receiver<Signal>,
        clients: Receiver<clients::Update>,
    ) -> Result<Option<workers::SystemAction>> {
        loop {
            let outcome = self.serve(&signals, &clients);
            self.remote_input.stop();
            outcome?;
            let Some((role, action, seat)) = self.control.transition.take() else {
                return Ok(None);
            };
            if STOP.load(Ordering::Acquire) {
                return Ok(None);
            }
            if matches!(action, workers::SystemAction::SwitchCore(_)) {
                if seat.still_active() && self.may_switch_core() {
                    return Ok(Some(action));
                }
                self.done = false;
                self.reject_core_exit()?;
                continue;
            }
            if seat.current() && self.may_finish_power(role, action) && seat.still_active() {
                return Ok(Some(action));
            }
            self.done = false;
            self.reject_power("会话或任务状态已变化，已取消电源操作")?;
        }
    }

    fn serve(
        &mut self,
        signals: &Receiver<Signal>,
        clients: &Receiver<clients::Update>,
    ) -> Result<()> {
        let ticker = crossbeam_channel::tick(Duration::from_millis(350));
        let jobs = self.workflow.events().clone();
        let network = self.network.rx.clone();
        let sync_events = self.sync.rx.clone();
        let repairs = self.repair.receive.clone();
        let saves = self.archives.events().clone();
        let file_actions = self.files_tasks.reports.clone();
        let picker_reports = self.patch_picker.reports.clone();
        let transfer_reports = self.transfers.reports.clone();
        let steam_list_reports = self.steam_list.reports.clone();
        let gallery_reports = self.gallery.reports.clone();
        let system = self.notices.events().clone();
        let exits = self.ui.exits.clone();
        let mut diagnostics = clients::diagnostics::Server::open(self);
        let never = crossbeam_channel::never();
        while !self.done && !STOP.load(Ordering::Acquire) {
            let foreground = self
                .focus
                .current
                .as_ref()
                .filter(|scene| self.focus.confirmed && scene.active_host() == Some(Role::Import))
                .map(|scene| scene.base.task.as_str());
            self.workflow.set_foreground_import(foreground);
            self.check_share();
            self.check_remote_input()?;
            self.gallery_tick()?;
            self.refresh_capture();
            let pause_due = self.pause.timer.as_ref().unwrap_or(&never);
            let preview = self.monitor.preview_timer.as_ref().unwrap_or(&never);
            let launched = self.monitor.launch_timer.as_ref().unwrap_or(&never);
            let motion = self.monitor.motion.timer.as_ref().unwrap_or(&never);
            let keyboard = self.control.keyboard.events();
            let keyboard_exit = self.control.keyboard.exit.as_ref().unwrap_or(&never);
            let mut memory_tick = None;
            crossbeam_channel::select! {
                recv(self.downloads.events)->event=>self.download_event(event?)?,
                recv(self.browser_downloads.inbox.connections)->event=>self.firefox_event(event)?,
                recv(self.downloads.io)->report=>self.download_io(report?)?,
                recv(self.share.events)->call=>(call?)(self),
                recv(self.overlays.capture.events)->event=>self.capture_report(event.ok())?,
                recv(self.disk.scan)->report=>self.disk_report(report.ok())?,
                recv(self.disk.work)->event=>self.disk_completion(event.ok())?,
                recv(keyboard)->event=>self.keyboard_hint(event.ok())?,
                recv(keyboard_exit)->_=>self.finish_keyboard_exit()?,
                recv(motion)->_=>self.finish_motion()?,
                recv(preview)->_=>self.capture_stable_preview(),
                recv(ticker)->_=>{
                    self.tick()?;
                    memory_tick = Some(Instant::now());
                },
                recv(pause_due)->_=>self.pause_due(),
                recv(self.pause.events())->event=>self.pause_reply(event?)?,
                recv(launched)->_=>{
                    self.find_launch()?;
                },
                recv(exits)->exit=>self.client_reaped(exit?)?,
                recv(diagnostics.requests)->request=>diagnostics.answer(self, request),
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
                    Signal::Network => self.network_changed()?,
                    Signal::Chassis(button) => {
                        if matches!(button,hardware::Button::Disconnected|hardware::Button::RecoveryFailed) {
                            self.monitor.power_failed=true;
                        }
                        self.chassis(button)?;
                    }
                    Signal::Ended(name)=>anyhow::bail!("required service stopped: {name}"),
                    Signal::Controller(msg)=>{
                        match &msg {
                            wdeck_input::InputEvent::DeviceAdded(d) => {
                                self.monitor.input_history.invalidate();
                                self.monitor.route.clear_evidence();
                                self.monitor.controller_nodes.insert(d.path.clone(),d.id);
                                if self.monitor.controls_ready() {
                                    // A new loss can arrive before the next periodic tick.
                                    self.check_controls();
                                }
                                self.release_frame_output()?;
                            },
                            wdeck_input::InputEvent::DeviceRemoved{device} => {
                                self.monitor.input_history.invalidate();
                                self.monitor.route.clear_evidence();
                                self.monitor.controller_nodes.retain(|_,id| id!=device);
                            },
                            _ => {}
                        }
                        self.input(msg)?
                    },
                    Signal::Power(msg)=>self.power(msg)?,
                    Signal::Display(msg)=>self.display(msg)?,
                },
                recv(self.run.messages)->ev=>self.runtime(ev?)?,
                recv(self.workers.rx)->ev=>self.work(ev?)?,
                recv(repairs)->ev=>self.repair_complete(ev?)?,
                recv(network)->ev=>self.network_result(ev?),
                recv(sync_events)->ev=>self.sync_message(ev?)?,
                recv(jobs)->ev=>{
                    match self.workflow.handle(&self.db,ev?,db::register_workflow){
                        Ok(out)=>self.import_result(out,false)?,
                        Err(error)=>{
                            eprintln!("wDeck import stage=workflow error={}", kind(&error));
                            self.inform("导入未完成，已保留任务记录");
                        }
                    }
                },
                recv(saves)->ev=>match self.archives.handle(&self.db,ev?){
                    Ok(out)=>self.save_result(out)?,Err(_)=>self.inform("存档操作未完成，请检查存档位置"),
                },
                recv(file_actions)->ev=>self.file_report(ev?)?,
                recv(picker_reports)->ev=>self.patch_query_result(ev?)?,
                recv(transfer_reports)->ev=>self.transfer_report(ev?)?,
                recv(steam_list_reports)->ev=>self.steam_list_report(ev?)?,
                recv(gallery_reports)->ev=>self.gallery_report(ev?)?,
                recv(system)->ev=>self.system_notice(ev?)?,
            }
            if self.monitor.route.epoch().is_some() {
                self.sync_private_gamepad()?;
            }
            self.sync_directions()?;
            self.revoke_stale_switch()?;
            self.revoke_stale_power()?;
            self.retire_stale_hud();
            self.sync_memory(memory_tick);
            self.track_playtime();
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
    clock_and_weekday().0
}
fn clock_and_weekday() -> (String, Option<u8>) {
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut t = std::mem::zeroed();
        if libc::localtime_r(&now, &mut t).is_null() {
            return (String::new(), None);
        }
        (
            format!("{:02}:{:02}", t.tm_hour, t.tm_min),
            u8::try_from(t.tm_wday).ok(),
        )
    }
}
fn verify_rollback_installations(input: impl std::io::Read) -> Result<()> {
    use std::io::Read;
    #[derive(serde::Deserialize)]
    struct Binding {
        root: PathBuf,
        entry: PathBuf,
        origin: wdeck_storage::RootIdentity,
    }
    const LIMIT: u64 = 8 * 1024 * 1024;
    let mut bytes = Vec::new();
    input.take(LIMIT + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= LIMIT,
        "rollback installation proof exceeds limit"
    );
    let targets: Vec<Binding> = serde_json::from_slice(&bytes)?;
    for target in targets {
        ensure!(
            target.entry.components().next().is_some()
                && target
                    .entry
                    .components()
                    .all(|part| matches!(part, std::path::Component::Normal(_))),
            "invalid relative rollback entry"
        );
        let entry = target.root.join(&target.entry);
        wdeck_storage::open_installed_entry(&target.root, &target.origin, &entry)
            .context("rollback installation no longer matches its disk location")?;
    }
    Ok(())
}

#[test]
fn rollback_verifier_checks_the_real_installation_path() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("game");
    std::fs::create_dir(&path)?;
    std::fs::write(path.join("game.exe"), b"isolated fixture")?;
    let origin = wdeck_storage::RootIdentity::capture(&path)?;
    let proof = serde_json::to_vec(&[serde_json::json!({
        "root": path,
        "entry": "game.exe",
        "origin": origin,
    })])?;
    verify_rollback_installations(proof.as_slice())?;
    std::fs::rename(&path, root.path().join("previous"))?;
    std::fs::create_dir(&path)?;
    std::fs::write(path.join("game.exe"), b"isolated fixture")?;
    assert!(verify_rollback_installations(proof.as_slice()).is_err());
    Ok(())
}

fn main() -> Result<std::process::ExitCode> {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--download-worker")) {
        downloads::transfer::worker()?;
        return Ok(std::process::ExitCode::SUCCESS);
    }
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--proxy-entry")) {
        wdeck_proxy::integration::proxy_entry(std::env::args_os().skip(2))?;
        return Ok(std::process::ExitCode::SUCCESS);
    }
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--showcase")) {
        showcase::run()?;
        return Ok(std::process::ExitCode::SUCCESS);
    }
    if std::env::args_os().nth(1).as_deref()
        == Some(std::ffi::OsStr::new("--verify-rollback-installations"))
    {
        verify_rollback_installations(std::io::stdin().lock())?;
        return Ok(std::process::ExitCode::SUCCESS);
    }
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--game-bwrap")) {
        wdeck_launcher::game_bwrap()
    }
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--guard-freeze")) {
        return Ok(std::process::ExitCode::from(u8::from(
            !wdeck_launcher::guard_freeze(),
        )));
    }
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--network-reader")) {
        return Ok(wdeck_remote::reader_main());
    }
    let mut action = None;
    run_session(&mut action)?;
    let status = if STOP.load(Ordering::Acquire) {
        0
    } else {
        action.map_or(0, workers::SystemAction::exit_code)
    };
    Ok(std::process::ExitCode::from(status))
}

#[derive(Debug, PartialEq, Eq)]
enum SessionEntry {
    Managed,
    Preview,
    Bottom,
    MainIdle,
    Audio,
}

fn session_entry(arg: Option<&str>, managed: bool, gamescope_x86: bool) -> Result<SessionEntry> {
    match (arg, managed, gamescope_x86) {
        (None, true, _) => Ok(SessionEntry::Managed),
        (Some("--preview"), false, _) => Ok(SessionEntry::Preview),
        (Some("--recover-bottom"), true, false) => Ok(SessionEntry::Bottom),
        (Some("--recover-main-idle"), true, false) => Ok(SessionEntry::MainIdle),
        (Some("--recover-audio"), true, false) => Ok(SessionEntry::Audio),
        (Some("--recover-audio"), _, _) => {
            anyhow::bail!("--recover-audio requires an Armada supervisor")
        }
        _ => anyhow::bail!("unsupported session command or platform"),
    }
}

#[test]
fn session_entry_rejects_foreign_recovery_and_mode_combinations() {
    use SessionEntry::*;
    assert_eq!(session_entry(None, true, true).unwrap(), Managed);
    assert_eq!(
        session_entry(Some("--preview"), false, false).unwrap(),
        Preview
    );
    for (arg, expected) in [
        ("--recover-audio", Audio),
        ("--recover-main-idle", MainIdle),
        ("--recover-bottom", Bottom),
    ] {
        assert_eq!(session_entry(Some(arg), true, false).unwrap(), expected);
    }
    for arg in [
        "--recover-audio",
        "--recover-main-idle",
        "--recover-bottom",
        "--recover-unknown",
        "--check-unknown",
    ] {
        assert!(session_entry(Some(arg), true, true).is_err());
        assert!(session_entry(Some(arg), false, false).is_err());
    }
    assert!(session_entry(Some("--preview"), true, false).is_err());
    assert!(session_entry(None, false, false).is_err());
}

fn run_session(action: &mut Option<workers::SystemAction>) -> Result<()> {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--close-inner")) {
        return run::deliver_inner_close();
    }
    unsafe {
        libc::umask(0o077);
        libc::signal(libc::SIGTERM, terminate as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, terminate as *const () as libc::sighandler_t);
        libc::signal(libc::SIGHUP, terminate as *const () as libc::sighandler_t);
    }
    let mut arguments = std::env::args_os().skip(1);
    let first = arguments.next();
    if first.as_deref() == Some(std::ffi::OsStr::new("--firefox-native-host")) {
        let action = arguments.next().context("Firefox host action required")?;
        ensure!(
            arguments.next().is_none(),
            "unexpected Firefox host arguments"
        );
        return downloads::firefox::bridge::maintain(&action);
    }
    if first.as_deref() == Some(std::ffi::OsStr::new("--firefox-download-tools")) {
        let dest = arguments.next().context("new output directory required")?;
        ensure!(arguments.next().is_none(), "unexpected export arguments");
        return downloads::firefox::bridge::export(std::path::Path::new(&dest));
    }
    ensure!(arguments.next().is_none(), "unexpected session arguments");
    let arg = first
        .as_ref()
        .map(|s| s.to_str().context("invalid session argument"))
        .transpose()?;
    match arg {
        Some("--check-system-idle") => {
            return update_guard::check().map_err(|e| anyhow::anyhow!("{}", run::reason(e)));
        }
        Some("--check-steam-idle") => {
            return wdeck_launcher::verify_session_steam_idle()
                .map_err(|e| anyhow::anyhow!("{}", run::reason(e)));
        }
        Some("--check-login") => {
            return wdeck_launcher::verify_login_steam_stopped()
                .map_err(|e| anyhow::anyhow!("{}", run::reason(e)));
        }
        Some("--check-runtime") => return catalog::check_runtime(),
        Some("--check-btrfs-origins") => return db::origins::run(false),
        Some("--repair-btrfs-origins") => return db::origins::run(true),
        _ => {}
    }
    let managed = enabled("WDECK_MANAGED");
    let gamescope_x86 = wdeck_launcher::gamescope_x86();
    let entry = session_entry(arg, managed, gamescope_x86)?;
    if managed && cfg!(target_arch = "x86_64") {
        handheld::verify_login()?;
    }
    let paths = Paths::open()?;
    let mut startup = if entry == SessionEntry::Managed && !gamescope_x86 && !enabled("WDECK_TRIAL")
    {
        handoff::Channel::connect(&paths)?
    } else {
        None
    };
    let lock = match startup.as_mut().and_then(|start| start.lock.take()) {
        Some(file) => file,
        None => paths.lock()?,
    };
    match entry {
        SessionEntry::Bottom => {
            return workers::recover_backlight(&paths, std::env::var("WDECK_SESSION_ID")?);
        }
        SessionEntry::MainIdle => {
            return workers::recover_main(&paths, std::env::var("WDECK_SESSION_ID")?);
        }
        SessionEntry::Audio => {
            return wdeck_device::recover_interrupted_audio().map_err(Into::into);
        }
        SessionEntry::Managed if !gamescope_x86 => {
            if let Err(e) = wdeck_device::recover_interrupted_audio() {
                eprintln!("wDeck: audio recovery pending: {e}");
            }
        }
        SessionEntry::Managed | SessionEntry::Preview => {}
    }
    paths.verify_selection(enabled("WDECK_TRIAL"))?;
    let (tx, rx) = bounded(512);
    let (update, clients) = bounded(192);
    let mut core = Core::create(paths, managed, tx, update)?;
    if let Some(start) = startup {
        core.attach_handoff(start, lock.try_clone()?)?;
    }
    let result = core.serve_until_exit(rx, clients);
    core.shutdown_capture();
    // Release the native messaging socket and its lease before a successor
    // can accept Firefox connections. Firefox owns all native transfers.
    drop(std::mem::take(&mut core.browser_downloads));
    core.monitor.playtime.finish(&core.db, Instant::now());
    core.app_preferences.finish(&core.db);
    core.notices.shutdown();
    *action = result?;
    if matches!(*action, Some(workers::SystemAction::SwitchCore(_))) {
        let channel = core.switching.channel.clone().context("missing handoff")?;
        core.release_switch_input()?;
        core.ui.drain_for_switch()?;
        // Keep the original locked description until all core-owned resources
        // and the last SQLite handle have been released.
        drop(core.services);
        drop(core.workers);
        core.run.drain_for_switch()?;
        core.db.close().map_err(|(_, err)| err)?;
        ensure!(!STOP.load(Ordering::Acquire), "interrupted handoff");
        channel.commit()?;
    }
    Ok(())
}
