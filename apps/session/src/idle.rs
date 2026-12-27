//! Session-only idle policy. Both deadlines start at the same physical activity.
use super::*;
use serde::{Deserialize, Serialize};
use std::sync::{atomic::AtomicU64, Arc};

pub(crate) const TIMES: &[u32] = &[0, 60, 120, 300, 600, 900, 1800, 3600];
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Settings {
    pub enabled: bool,
    pub battery_display: u32,
    pub battery_sleep: u32,
    pub ac_display: u32,
    pub ac_sleep: u32,
}
impl Settings {
    pub fn valid(&self) -> bool {
        [
            self.battery_display,
            self.battery_sleep,
            self.ac_display,
            self.ac_sleep,
        ]
        .iter()
        .all(|v| TIMES.contains(v))
    }
    fn deadlines(&self, ac: bool) -> (u32, u32) {
        if ac {
            (self.ac_display, self.ac_sleep)
        } else {
            (self.battery_display, self.battery_sleep)
        }
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Action {
    None,
    Display,
    Sleep,
}
fn due(
    settings: &Settings,
    ac: bool,
    elapsed: Duration,
    lit_blocked: bool,
    sleep_blocked: bool,
) -> Action {
    if !settings.enabled || lit_blocked {
        return Action::None;
    }
    let (display, sleep) = settings.deadlines(ac);
    // Independent deadlines: a shorter sleep interval goes directly to sleep.
    if !sleep_blocked && sleep != 0 && elapsed >= Duration::from_secs(sleep.into()) {
        Action::Sleep
    } else if display != 0 && elapsed >= Duration::from_secs(display.into()) {
        Action::Display
    } else {
        Action::None
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MainReply {
    Recovery(bool),
    Blanked(bool),
    Woke(bool),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Blank {
    Gate { expected: u64, plugged: bool },
    Running,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Wake {
    RetryAt(Instant),
    Running,
}

const WAKE_RETRY: Duration = Duration::from_millis(500);
const RESUME_DELTA: Duration = Duration::from_millis(20);
const SLEEP_REQUEST_GRACE: Duration = Duration::from_secs(15);

#[derive(Default)]
struct MainDisplay {
    dark: bool,
    blank: Option<Blank>,
    wake: Option<Wake>,
    gate_closed: bool,
    lit_since: Option<Duration>,
}
impl MainDisplay {
    fn blocked(&self) -> bool {
        self.dark || self.blank.is_some() || self.wake.is_some()
    }

    fn set_gate(&mut self, closed: bool, boot_time: Option<Duration>) {
        if self.gate_closed && !closed {
            self.lit_since = boot_time;
        }
        self.gate_closed = closed;
    }

    fn power_press_needs_wake(&self, pressed_at: Option<Duration>) -> bool {
        self.blocked()
            || pressed_at
                .zip(self.lit_since)
                .is_some_and(|(at, lit)| at <= lit)
    }

    fn request_wake(&mut self, now: Instant) {
        // While only the gate acknowledgment is pending, activity invalidates
        // the generation and the blank worker will never run.
        if self.dark || self.blank == Some(Blank::Running) {
            self.wake.get_or_insert(Wake::RetryAt(now));
        }
    }

    fn wake_due(&self, now: Instant) -> bool {
        matches!(self.wake, Some(Wake::RetryAt(at)) if at <= now)
    }

    fn wake_dispatched(&mut self, queued: bool, now: Instant) {
        self.wake = Some(if queued {
            Wake::Running
        } else {
            Wake::RetryAt(now + WAKE_RETRY)
        });
    }

    fn reply(&mut self, reply: MainReply, now: Instant) {
        match reply {
            MainReply::Recovery(dark) => self.dark = dark,
            MainReply::Blanked(dark) => {
                self.dark = dark;
                self.blank = None;
            }
            MainReply::Woke(dark) => {
                self.dark = dark;
                self.wake = dark.then_some(Wake::RetryAt(now + WAKE_RETRY));
            }
        }
        if !self.dark && self.blank.is_none() && matches!(self.wake, Some(Wake::RetryAt(_))) {
            self.wake = None;
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PowerPress {
    Lit,
    WakeOnly,
    SleepInProgress,
}

pub(crate) struct State {
    pub settings: Settings,
    pub generation: Arc<AtomicU64>,
    last: Instant,
    plugged: Option<bool>,
    reliable: Option<Instant>,
    probe_at: Option<Instant>,
    probe: Option<(Instant, Probe)>,
    display: MainDisplay,
    sleeping: Option<Duration>,
    explicit_sleeping: Option<Duration>,
    accepted_sleep_until: Option<Instant>,
    power_press: Option<PowerPress>,
    suspend_offset: Duration,
    diagnostic: Option<Diagnostic>,
}
impl Default for State {
    fn default() -> Self {
        Self {
            settings: Settings::default(),
            generation: Arc::new(AtomicU64::new(0)),
            last: Instant::now(),
            plugged: None,
            reliable: None,
            probe_at: None,
            probe: None,
            display: MainDisplay::default(),
            sleeping: None,
            explicit_sleeping: None,
            accepted_sleep_until: None,
            power_press: None,
            suspend_offset: suspend_offset(),
            diagnostic: None,
        }
    }
}
const REASONS: &[&str] = &[
    "activity-source-unavailable",
    "power-unknown",
    "focus-unconfirmed",
    "native-passthrough",
    "controls-unavailable",
    "session-leaving",
    "foreground-application",
    "probe-unavailable",
    "seat-inactive",
    "playback-or-unavailable",
    "application-running",
    "backup-write",
    "install",
    "launch",
    "import-write",
    "archive-write",
    "system-sleep-guard",
    "developer-display-protection",
    "disabled",
];
#[derive(Clone, Copy, Default)]
struct Blockers(u32);
impl Blockers {
    fn with(self, bit: u32, blocked: bool) -> Self {
        Self(self.0 | (u32::from(blocked) << bit))
    }
    fn any(self) -> bool {
        self.0 != 0
    }
}
impl std::fmt::Display for Blockers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0 == 0 {
            return f.write_str("none");
        }
        let mut separator = "";
        for (bit, name) in REASONS.iter().enumerate() {
            if self.0 & (1 << bit) != 0 {
                write!(f, "{separator}{name}")?;
                separator = ",";
            }
        }
        Ok(())
    }
}
#[derive(Clone, Copy, Eq, PartialEq)]
struct Diagnostic {
    display: u32,
    sleep: u32,
    plugged: Option<bool>,
    phase: &'static str,
    deadlines: (u32, u32),
}
fn clock_time(clock: libc::clockid_t) -> Option<Duration> {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(clock, &mut t) } != 0 {
        return None;
    }
    Some(Duration::new(t.tv_sec.max(0) as u64, t.tv_nsec as u32))
}

fn suspend_offset() -> Duration {
    // Preemption between reads can only lower a sample.
    (0..3)
        .filter_map(|_| {
            Some(
                clock_time(libc::CLOCK_BOOTTIME)?
                    .saturating_sub(clock_time(libc::CLOCK_MONOTONIC)?),
            )
        })
        .max()
        .unwrap_or_default()
}
impl State {
    fn diagnostic_changed(&mut self, diagnostic: Diagnostic) -> bool {
        if self.diagnostic == Some(diagnostic) {
            return false;
        }
        self.diagnostic = Some(diagnostic);
        true
    }
    fn diagnose(&mut self, display: Blockers, sleep: Blockers) {
        let phase = if !self.settings.enabled {
            "disabled"
        } else if self.sleep_in_progress(Instant::now()) {
            "sleep-requested"
        } else if self.display.wake.is_some() {
            "wake-requested"
        } else if self.display.blank.is_some() {
            "display-requested"
        } else if self.display.dark {
            "dark"
        } else {
            "armed"
        };
        let diagnostic = Diagnostic {
            display: display.0,
            sleep: sleep.0,
            plugged: self.plugged,
            phase,
            deadlines: self.settings.deadlines(self.plugged.unwrap_or(false)),
        };
        // No strings or messages are allocated on an unchanged actor tick.
        if self.diagnostic_changed(diagnostic) {
            eprintln!("wDeck idle phase={} power={} display_block={} sleep_block={} idle_s={} display_s={} sleep_s={}",
                phase, self.plugged.map_or("unknown", |ac| if ac { "ac" } else { "battery" }),
                display, sleep, self.last.elapsed().as_secs(), diagnostic.deadlines.0, diagnostic.deadlines.1);
        }
    }
    pub fn new(settings: Settings) -> Self {
        Self {
            settings,
            ..Default::default()
        }
    }
    pub fn input_blocked(&self) -> bool {
        self.display.blocked()
    }
    pub(super) fn power_down(&mut self, now: Instant, pressed_at: Option<Duration>) {
        let press = if self.sleep_in_progress(now) {
            PowerPress::SleepInProgress
        } else if self.display.power_press_needs_wake(pressed_at) {
            PowerPress::WakeOnly
        } else {
            PowerPress::Lit
        };
        self.power_press.get_or_insert(press);
    }
    pub(super) fn finish_power_press(&mut self) -> Option<PowerPress> {
        self.power_press.take()
    }
    pub(super) fn sleep_in_progress(&self, now: Instant) -> bool {
        self.sleeping.is_some() || self.explicit_sleep_pending(now)
    }
    pub(super) fn explicit_sleep_pending(&self, now: Instant) -> bool {
        self.explicit_sleeping.is_some()
            || self.accepted_sleep_until.is_some_and(|until| now < until)
    }
    pub(super) fn begin_explicit_sleep(&mut self) {
        self.explicit_sleeping = Some(suspend_offset());
    }
    pub(super) fn finish_explicit_sleep(&mut self, accepted: bool) {
        let requested = self.explicit_sleeping.take();
        self.sleep_result(requested, accepted, suspend_offset(), Instant::now());
    }
    fn sleep_result(
        &mut self,
        requested: Option<Duration>,
        accepted: bool,
        offset: Duration,
        now: Instant,
    ) {
        self.finish_power_press();
        // systemctl only acknowledges queuing the operation. Retire the
        // accepted state on real resume, or expire it if sleep never starts.
        if accepted && requested.is_some_and(|before| offset.saturating_sub(before) < RESUME_DELTA)
        {
            self.accepted_sleep_until = Some(now + SLEEP_REQUEST_GRACE);
        }
    }
    fn reset(&mut self) {
        self.last = Instant::now();
        self.generation.fetch_add(1, Ordering::AcqRel);
    }
    fn observe_power(&mut self, plugged: Option<bool>, offset: Duration, now: Instant) -> bool {
        let resumed = offset.saturating_sub(self.suspend_offset) >= RESUME_DELTA;
        let changed = self.plugged != plugged || resumed;
        if resumed {
            self.accepted_sleep_until = None;
            self.finish_power_press();
        }
        self.plugged = plugged;
        self.suspend_offset = self.suspend_offset.max(offset);
        if changed {
            self.last = now;
            self.generation.fetch_add(1, Ordering::AcqRel);
        }
        changed
    }
}
// Developer protection can be armed or released after login. Use the
// helper's live restore journal, not a stale entry ticket.
pub(super) fn developer_dark(runtime: &std::path::Path) -> bool {
    runtime.parent().is_some_and(|dir| {
        ["pds-oled-original", "odin-oled-original"]
            .iter()
            .any(|file| dir.join(file).is_file())
    })
}
impl Core {
    pub(super) fn idle_page(&self) -> Page {
        let settings = &self.control.idle.settings;
        let mut page = Page::new("idle-power", "电源与睡眠")
            .note(if developer_dark(&self.paths.runtime) {
                "仅在 wDeck 会话生效。当前主屏由开发暗屏保护管理。副屏时间在显示设置中调整，自动睡眠仍遵循下列时间。"
            } else {
                "仅在 wDeck 会话生效。前台应用或播放时保持亮屏，写入、下载和系统更新时不自动睡眠。主屏熄屏关闭背光，副屏时间在显示设置中调整。"
            })
            .fields([Field::new("idle.enabled", "自动熄屏与睡眠")
                .toggle(settings.enabled).unavailable_if(!self.managed, "预览中不控制电源")]);
        for (key, title, section, seconds) in [
            (
                "idle.battery.display",
                "主屏熄屏",
                "使用电池",
                settings.battery_display,
            ),
            (
                "idle.battery.sleep",
                "整机睡眠",
                "使用电池",
                settings.battery_sleep,
            ),
            (
                "idle.ac.display",
                "主屏熄屏",
                "连接电源",
                settings.ac_display,
            ),
            ("idle.ac.sleep", "整机睡眠", "连接电源", settings.ac_sleep),
        ] {
            page.push(
                Field::new(key, title)
                    .section(section)
                    .choice(
                        [
                            "从不",
                            "1 分钟",
                            "2 分钟",
                            "5 分钟",
                            "10 分钟",
                            "15 分钟",
                            "30 分钟",
                            "1 小时",
                        ],
                        TIMES.iter().position(|v| *v == seconds).unwrap_or(0),
                    )
                    .unavailable_if(!self.managed, "预览中不控制电源"),
            );
        }
        if self.startup_supported() {
            page.push(self.control.startup.field());
        }
        page
    }
    pub(super) fn idle_field(&mut self, role: Role, key: &str, value: &str) -> Result<()> {
        ensure!(self.managed, "requires managed seat");
        if key == "startup.default" {
            return self.set_startup(role, value);
        }
        let mut settings = self.control.idle.settings.clone();
        if key == "idle.enabled" {
            settings.enabled = match value {
                "true" => true,
                "false" => false,
                _ => return Ok(()),
            };
        } else {
            let seconds = value
                .parse::<usize>()
                .ok()
                .and_then(|v| TIMES.get(v))
                .copied();
            let Some(seconds) = seconds else {
                return Ok(());
            };
            match key {
                "idle.battery.display" => settings.battery_display = seconds,
                "idle.battery.sleep" => settings.battery_sleep = seconds,
                "idle.ac.display" => settings.ac_display = seconds,
                "idle.ac.sleep" => settings.ac_sleep = seconds,
                _ => return Ok(()),
            }
        }
        db::set(&self.db, "idle_power", &settings)?;
        let enabled = settings.enabled;
        self.control.idle.settings = settings;
        self.idle_activity()?;
        self.send_input(Input::SetIdleTracking(enabled))?;
        self.render_page(role)
    }
    pub(super) fn idle_activity(&mut self) -> Result<()> {
        self.control.idle.reset();
        self.control.idle.display.request_wake(Instant::now());
        self.idle_wake();
        Ok(())
    }
    fn idle_wake(&mut self) {
        let now = Instant::now();
        if self.control.idle.display.wake_due(now) {
            let queued = self.workers.queue(Work::WakeMain);
            self.control.idle.display.wake_dispatched(queued, now);
        }
    }
    pub(super) fn idle_input(&mut self, event: &InputEvent) -> Result<()> {
        match event {
            InputEvent::MainGate { awake: false } => {
                if let Some(Blank::Gate { expected, plugged }) = self.control.idle.display.blank {
                    let generation = self.control.idle.generation.clone();
                    if generation.load(Ordering::Acquire) == expected
                        && self.workers.queue(Work::SleepMain {
                            generation,
                            expected,
                            plugged,
                        })
                    {
                        self.control.idle.display.blank = Some(Blank::Running);
                    } else {
                        self.control.idle.display.blank = None;
                        self.idle_sync_main()?;
                    }
                }
            }
            InputEvent::Activity => self.idle_activity()?,
            InputEvent::ActivityCoverage { reliable } => {
                self.control.idle.reliable = reliable.then(Instant::now);
                if !reliable {
                    self.idle_activity()?;
                }
            }
            InputEvent::DeviceAdded(_) | InputEvent::DeviceRemoved { .. } => {
                self.idle_activity()?;
            }
            InputEvent::OutputLost { generation, .. } if *generation == self.focus.epoch => {
                self.idle_activity()?;
            }
            _ => {}
        }
        Ok(())
    }
    pub(super) fn idle_probe(&mut self, probe: Probe) {
        self.control.snapshot.power = probe.power.clone();
        self.control.idle.probe = Some((Instant::now(), probe));
    }
    pub(super) fn idle_sleep_report(&mut self, ok: Option<bool>) -> Result<()> {
        let requested = self.control.idle.sleeping.take();
        self.control.idle.sleep_result(
            requested,
            ok == Some(true),
            suspend_offset(),
            Instant::now(),
        );
        self.idle_activity()?;
        if ok == Some(false) {
            self.inform("系统未接受自动睡眠请求");
        }
        self.workers.queue(Work::Status);
        Ok(())
    }
    pub(super) fn idle_main(&mut self, reply: MainReply) -> Result<()> {
        self.control.idle.display.reply(reply, Instant::now());
        self.idle_sync_main()
    }
    fn idle_sync_main(&mut self) -> Result<()> {
        let blocked = self.control.idle.input_blocked();
        // A failed startup recovery must still have a physical wake path when
        // the policy itself is disabled. Stop that temporary observer on recovery.
        if !self.control.idle.settings.enabled {
            self.send_input(Input::SetIdleTracking(blocked))?;
        }
        if !blocked {
            self.control.idle.reset();
            self.workers.queue(Work::ReadMain);
        }
        if self.control.idle.display.gate_closed != blocked {
            self.send_input(Input::SetMainAwake(!blocked))?;
            if blocked {
                self.discard_covered_keyboard();
            }
            self.control
                .idle
                .display
                .set_gate(blocked, clock_time(libc::CLOCK_BOOTTIME));
        }
        Ok(())
    }
    pub(super) fn idle_tick(&mut self) -> Result<()> {
        if !self.managed {
            return Ok(());
        }
        let offset = suspend_offset();
        let plugged = self.control.snapshot.power.plugged;
        if self
            .control
            .idle
            .observe_power(plugged, offset, Instant::now())
        {
            self.control.idle.display.request_wake(Instant::now());
            self.control.idle.probe = None;
        }
        self.idle_wake();
        if !self.control.idle.settings.enabled {
            self.control.idle.diagnose(
                Blockers::default().with(18, true),
                Blockers::default().with(18, true),
            );
            return Ok(());
        }
        let now = Instant::now();
        if self
            .control
            .idle
            .probe_at
            .is_none_or(|at| now.duration_since(at) >= Duration::from_secs(5))
            && self.workers.queue(Work::IdleProbe)
        {
            self.control.idle.probe_at = Some(now);
        }
        let reliable = self
            .control
            .idle
            .reliable
            .is_some_and(|at| now.duration_since(at) < Duration::from_secs(3));
        let probe = self
            .control
            .idle
            .probe
            .as_ref()
            .filter(|(at, _)| now.duration_since(*at) < Duration::from_secs(12));
        // Conservatively keep applications bright: this also covers players
        // whose playback interface is unavailable. Never infer activity from UI.
        let application = self
            .focus
            .current
            .as_ref()
            .is_none_or(|s| s.base.role.is_none());
        let display_blocks = Blockers::default()
            .with(0, !reliable)
            .with(1, plugged.is_none())
            .with(2, !self.focus.confirmed)
            .with(3, self.monitor.native_active)
            .with(4, !self.monitor.controls_ready())
            .with(5, self.control.leaving.is_some())
            .with(6, application)
            .with(7, probe.is_none())
            .with(8, probe.is_some_and(|(_, p)| !p.active))
            .with(9, probe.is_some_and(|(_, p)| p.playing));
        let sleep_blocks = Blockers::default()
            .with(10, self.tasks.groups.keys().any(|k| k != "steam"))
            .with(11, !self.pending_backups.is_empty())
            .with(12, self.monitor.install_pending)
            .with(13, !self.pending_launch.is_empty())
            .with(14, self.workflow.busy())
            .with(
                15,
                self.archives.busy()
                    || self.disk.busy()
                    || self.files_tasks.busy()
                    || self.transfers.busy(),
            )
            .with(16, probe.is_some_and(|(_, p)| !p.sleep_allowed))
            .with(17, self.control.startup.writing())
            .with(18, self.run.steam_starting || self.updater.prevent_sleep());
        let lit_blocked = display_blocks.any();
        let sleep_blocked = sleep_blocks.any() || probe.is_none();
        let developer = developer_dark(&self.paths.runtime);
        self.control.idle.diagnose(
            display_blocks.with(17, developer),
            Blockers(display_blocks.0 | sleep_blocks.0),
        );
        if sleep_blocked && self.control.idle.sleeping.is_some() {
            self.control.idle.generation.fetch_add(1, Ordering::AcqRel);
        }
        if lit_blocked {
            // Unblocking begins a full new grace interval, including after a
            // device or seat reconnect. It also cancels queued auto-suspend.
            return self.idle_activity();
        }
        let action = due(
            &self.control.idle.settings,
            plugged.unwrap_or(false),
            now.duration_since(self.control.idle.last),
            false,
            sleep_blocked,
        );
        match action {
            Action::Sleep
                if self.control.idle.display.blank.is_none()
                    && self.control.idle.display.wake.is_none()
                    && !self.control.idle.sleep_in_progress(now) =>
            {
                let generation = self.control.idle.generation.clone();
                let expected = generation.load(Ordering::Acquire);
                if self.workers.queue(Work::AutoSleep {
                    generation,
                    expected,
                    plugged: plugged.unwrap_or(false),
                }) {
                    self.control.idle.last = now;
                    self.control.idle.sleeping = Some(offset);
                }
            }
            Action::Display
                if !self.control.idle.input_blocked()
                    && !self.control.idle.sleep_in_progress(now)
                    && !developer =>
            {
                let generation = self.control.idle.generation.clone();
                let expected = generation.load(Ordering::Acquire);
                self.control.idle.display.blank = Some(Blank::Gate {
                    expected,
                    plugged: plugged.unwrap_or(false),
                });
                self.idle_sync_main()?;
            }
            _ => {}
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Probe {
    pub active: bool,
    pub playing: bool,
    pub sleep_allowed: bool,
    pub power: wdeck_device::PowerState,
}
fn bus(args: &[&str]) -> Option<serde_json::Value> {
    use std::process::{Command, Stdio};
    let result = Command::new("/usr/bin/timeout")
        .args(["--kill-after=1", "2", "/usr/bin/busctl", "--timeout=500ms"])
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !result.status.success() || result.stdout.len() > 262144 {
        return None;
    }
    serde_json::from_slice(&result.stdout).ok()
}
fn inhibitors_allow(value: &serde_json::Value) -> Option<bool> {
    let rows = value.get("data")?.get(0)?.as_array()?;
    let mut allowed = true;
    for row in rows {
        let row = row.as_array()?;
        if row.len() != 6 {
            return None;
        }
        let what = row[0].as_str()?;
        let mode = row[3].as_str()?;
        if !matches!(mode, "block" | "delay") {
            return None;
        }
        // Delay inhibitors are preparation hooks (NetworkManager commonly
        // keeps one open permanently). logind honours them during suspend.
        if mode == "block" && what.split(':').any(|v| matches!(v, "sleep" | "idle")) {
            allowed = false;
        }
    }
    Some(allowed)
}
pub(crate) fn sleep_allowed() -> bool {
    bus(&[
        "--system",
        "--json=short",
        "call",
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
        "ListInhibitors",
    ])
    .and_then(|v| inhibitors_allow(&v))
    .unwrap_or(false)
}
pub(crate) fn work_idle() -> bool {
    use std::process::{Command, Stdio};
    let Ok(core) = std::env::current_exe() else {
        return false;
    };
    let check = |flag| {
        Command::new("/usr/bin/timeout")
            .args(["--kill-after=1", "3"])
            .arg(&core)
            .arg(flag)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    };
    check("--check-system-idle")
        && (wdeck_launcher::default_steam_root().is_none() || check("--check-steam-idle"))
}
pub(crate) fn playing() -> bool {
    let started = Instant::now();
    (|| {
        let names = bus(&[
            "--user",
            "--json=short",
            "call",
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "ListNames",
        ])?;
        let names = names.get("data")?.get(0)?.as_array()?;
        let names: Vec<_> = names.iter().map(|v| v.as_str()).collect::<Option<_>>()?;
        let players: Vec<_> = names
            .into_iter()
            .filter(|v| v.starts_with("org.mpris.MediaPlayer2."))
            .collect();
        if players.len() > 16 {
            return None;
        }
        for name in players {
            if started.elapsed() > Duration::from_secs(1) {
                return None;
            }
            let status = bus(&[
                "--user",
                "--json=short",
                "get-property",
                name,
                "/org/mpris/MediaPlayer2",
                "org.mpris.MediaPlayer2.Player",
                "PlaybackStatus",
            ])?;
            if status.get("data")?.get(0)?.as_str()? == "Playing" {
                return Some(true);
            }
        }
        Some(false)
    })()
    .unwrap_or(true)
}
pub(crate) fn probe(device: &wdeck_device::Device) -> Probe {
    let playing = playing();
    Probe {
        active: device.active(),
        playing,
        sleep_allowed: sleep_allowed() && work_idle(),
        power: device.local_status().power,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn independent_deadlines_and_power_sources() {
        let mut settings = Settings {
            enabled: true,
            battery_display: 60,
            battery_sleep: 300,
            ac_display: 600,
            ac_sleep: 120,
        };
        let d = Duration::from_secs;
        assert_eq!(due(&settings, false, d(59), false, false), Action::None);
        assert_eq!(due(&settings, false, d(60), false, false), Action::Display);
        assert_eq!(due(&settings, false, d(300), false, false), Action::Sleep);
        assert_eq!(due(&settings, true, d(120), false, false), Action::Sleep);
        assert_eq!(due(&settings, true, d(120), false, true), Action::None);
        assert_eq!(due(&settings, false, d(600), false, true), Action::Display);
        assert_eq!(due(&settings, false, d(600), true, false), Action::None);
        settings.battery_display = 0;
        settings.battery_sleep = 0;
        assert_eq!(
            due(&settings, false, d(u32::MAX.into()), false, false),
            Action::None
        );
        settings.enabled = false;
        assert_eq!(due(&settings, true, d(600), false, false), Action::None);
    }
    #[test]
    fn defaults_disable_new_policy_and_reject_invalid_timers() {
        let settings: Settings = serde_json::from_str("{}").unwrap();
        assert!(!settings.enabled && settings.valid());
        assert!(!Settings {
            ac_sleep: 1,
            ..settings
        }
        .valid());
    }
    #[test]
    fn activity_cancels_a_queued_operation() {
        let mut state = State::default();
        let expected = state.generation.load(Ordering::Acquire);
        state.reset();
        assert_ne!(expected, state.generation.load(Ordering::Acquire));
    }

    #[test]
    fn power_short_latches_the_display_phase_until_release() {
        let mut state = State::default();
        let now = state.last;
        assert_eq!(state.finish_power_press(), None);
        state.power_down(now, None);
        assert_eq!(state.finish_power_press(), Some(PowerPress::Lit));

        state.display.blank = Some(Blank::Gate {
            expected: 0,
            plugged: true,
        });
        state.power_down(now, None);
        state.reset();
        assert_ne!(state.generation.load(Ordering::Acquire), 0);
        state.display.request_wake(now);
        assert!(state.display.wake.is_none());
        // The stale gate acknowledgment canceled the blank before any work ran.
        state.display.blank = None;
        assert!(!state.input_blocked());
        state.power_down(now, None); // A duplicate edge cannot reclassify the gesture.
        assert_eq!(state.finish_power_press(), Some(PowerPress::WakeOnly));
        assert_eq!(state.finish_power_press(), None);
    }

    #[test]
    fn a_power_press_buffered_during_touch_wake_uses_the_kernel_edge_time() {
        let mut state = State::default();
        let now = state.last;
        let lit_at = Duration::from_secs(40);
        state.display.reply(MainReply::Recovery(true), now);
        state.display.set_gate(true, Some(Duration::from_secs(39)));
        state.display.request_wake(now);
        state.display.wake_dispatched(true, now);
        assert!(state.input_blocked());

        // Touch has already requested wake. The physical power press occurs
        // during that wake, but its pipe message arrives after the readback.
        let pressed_at = lit_at - Duration::from_millis(20);
        state.display.reply(MainReply::Woke(false), now);
        state.display.set_gate(false, Some(lit_at));
        assert!(!state.input_blocked());
        state.power_down(now, Some(pressed_at));
        assert_eq!(state.finish_power_press(), Some(PowerPress::WakeOnly));
        state.power_down(now, Some(lit_at));
        assert_eq!(state.finish_power_press(), Some(PowerPress::WakeOnly));

        // A repeated lit readback must not move the boundary forward.
        state
            .display
            .set_gate(false, Some(lit_at + Duration::from_secs(1)));
        state.power_down(now, Some(lit_at + Duration::from_micros(1)));
        assert_eq!(state.finish_power_press(), Some(PowerPress::Lit));
        state.power_down(now, None);
        assert_eq!(state.finish_power_press(), Some(PowerPress::Lit));
    }

    #[test]
    fn late_blank_and_wake_retries_cannot_turn_the_same_press_into_sleep() {
        let mut state = State::default();
        let now = state.last;
        state.display.blank = Some(Blank::Running);
        state.power_down(now, None);
        state.display.request_wake(now);
        assert!(state.display.wake_due(now));
        state.display.wake_dispatched(true, now);
        state.display.reply(MainReply::Blanked(false), now);
        assert!(state.input_blocked());
        assert_eq!(state.display.wake, Some(Wake::Running));
        state.display.reply(MainReply::Woke(true), now);
        assert!(state.input_blocked());
        assert!(!state.display.wake_due(now));
        let retry = now + WAKE_RETRY;
        assert!(state.display.wake_due(retry));
        state.display.wake_dispatched(false, retry);
        assert!(!state.display.wake_due(retry));
        let next = retry + WAKE_RETRY;
        assert!(state.display.wake_due(next));
        state.display.wake_dispatched(true, next);
        state.display.reply(MainReply::Woke(false), next);
        assert!(!state.input_blocked());
        assert_eq!(state.finish_power_press(), Some(PowerPress::WakeOnly));
        state.power_down(next, None);
        assert_eq!(state.finish_power_press(), Some(PowerPress::Lit));
    }

    #[test]
    fn sleep_in_progress_and_resume_do_not_reuse_a_hardware_press() {
        let mut state = State {
            explicit_sleeping: Some(Duration::ZERO),
            ..State::default()
        };
        let now = state.last;
        state.power_down(now, None);
        assert_eq!(
            state.finish_power_press(),
            Some(PowerPress::SleepInProgress)
        );
        state.explicit_sleeping = None;
        state.sleeping = Some(Duration::ZERO);
        state.power_down(now, None);
        assert_eq!(
            state.finish_power_press(),
            Some(PowerPress::SleepInProgress)
        );
        state.sleeping = None;
        state.display.reply(MainReply::Recovery(true), state.last);
        state.power_down(now, None);
        state.observe_power(
            Some(false),
            state.suspend_offset + Duration::from_secs(5),
            state.last,
        );
        assert_eq!(state.finish_power_press(), None);
        assert!(state.input_blocked());
    }

    #[test]
    fn accepted_sleep_stays_busy_until_real_resume_or_timeout() {
        let mut state = State::default();
        let now = state.last;
        let offset = state.suspend_offset;
        state.sleep_result(Some(offset), true, offset, now);
        state.power_down(now, None);
        assert_eq!(
            state.finish_power_press(),
            Some(PowerPress::SleepInProgress)
        );
        assert!(state.sleep_in_progress(now + SLEEP_REQUEST_GRACE - Duration::from_millis(1)));
        assert!(!state.sleep_in_progress(now + SLEEP_REQUEST_GRACE));

        let resumed = offset + Duration::from_millis(100);
        state.observe_power(Some(false), resumed, now + Duration::from_secs(1));
        assert!(!state.sleep_in_progress(now + Duration::from_secs(1)));
        // A sleep reply delivered after the actor observed the clock jump
        // cannot re-arm the acceptance deadline for that completed request.
        state.sleep_result(Some(offset), true, resumed, now + Duration::from_secs(1));
        assert!(!state.sleep_in_progress(now + Duration::from_secs(1)));
    }
    #[test]
    fn blockers_log_only_on_changed_policy_source_or_reason() {
        let mut state = State::default();
        let mut snapshot = Diagnostic {
            display: 1,
            sleep: 1,
            plugged: Some(true),
            phase: "armed",
            deadlines: (60, 0),
        };
        assert!(state.diagnostic_changed(snapshot));
        for _ in 0..1000 {
            assert!(!state.diagnostic_changed(snapshot));
        }
        snapshot.display = 0;
        assert!(state.diagnostic_changed(snapshot));
        assert!(!state.diagnostic_changed(snapshot));
        snapshot.phase = "dark";
        assert!(state.diagnostic_changed(snapshot));
        assert_eq!(
            Blockers::default().with(0, true).with(3, true).to_string(),
            "activity-source-unavailable,native-passthrough"
        );
        assert_eq!(Blockers::default().to_string(), "none");
    }
    #[test]
    fn ac_changes_and_resume_restart_both_deadlines_and_cancel_pending_sleep() {
        let mut state = State::default();
        let offset = state.suspend_offset;
        let now = state.last;
        let epoch = state.generation.load(Ordering::Acquire);
        assert!(state.observe_power(Some(false), offset, now));
        assert!(!state.observe_power(Some(false), offset, now + Duration::from_secs(20)));
        assert_eq!(state.last, now);
        let ac = now + Duration::from_secs(30);
        assert!(state.observe_power(Some(true), offset, ac));
        assert_eq!(state.last, ac);
        let resumed = ac + Duration::from_secs(1);
        assert!(state.observe_power(Some(true), offset + Duration::from_secs(40), resumed));
        assert_eq!(state.last, resumed);
        assert!(state.generation.load(Ordering::Acquire) >= epoch + 3);
    }
    #[test]
    fn sleep_inhibitors_are_conservative_and_handle_keys_are_independent() {
        use serde_json::json;
        assert_eq!(inhibitors_allow(&json!({"data": [[]]})), Some(true));
        assert_eq!(
            inhibitors_allow(
                &json!({"data": [[["handle-power-key", "wDeck", "", "block", 1000, 123]]]})
            ),
            Some(true)
        );
        assert_eq!(
            inhibitors_allow(
                &json!({"data": [[["sleep:idle", "player", "", "block", 1000, 123]]]})
            ),
            Some(false)
        );
        assert_eq!(
            inhibitors_allow(
                &json!({"data": [[["sleep", "NetworkManager", "", "delay", 0, 123]]]})
            ),
            Some(true)
        );
        assert!(inhibitors_allow(&json!({"data": [[[]]]})).is_none());
        assert!(inhibitors_allow(&json!({})).is_none());
    }
}
