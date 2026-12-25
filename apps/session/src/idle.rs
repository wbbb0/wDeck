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

pub(crate) struct State {
    pub settings: Settings,
    pub generation: Arc<AtomicU64>,
    last: Instant,
    plugged: Option<bool>,
    reliable: Option<Instant>,
    probe_at: Option<Instant>,
    probe: Option<(Instant, Probe)>,
    pub dark: bool,
    pending: bool,
    gate_pending: Option<(u64, bool)>,
    sleeping: bool,
    wake_pending: bool,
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
            dark: false,
            pending: false,
            gate_pending: None,
            sleeping: false,
            wake_pending: false,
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
fn suspend_offset() -> Duration {
    fn read(clock: libc::clockid_t) -> Duration {
        let mut t = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        if unsafe { libc::clock_gettime(clock, &mut t) } != 0 {
            return Duration::ZERO;
        }
        Duration::new(t.tv_sec.max(0) as u64, t.tv_nsec as u32)
    }
    read(libc::CLOCK_BOOTTIME).saturating_sub(read(libc::CLOCK_MONOTONIC))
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
        } else if self.sleeping {
            "sleep-requested"
        } else if self.wake_pending {
            "wake-requested"
        } else if self.pending {
            "display-requested"
        } else if self.dark {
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
        self.dark || self.pending
    }
    fn reset(&mut self) {
        self.last = Instant::now();
        self.generation.fetch_add(1, Ordering::AcqRel);
    }
    fn observe_power(&mut self, plugged: Option<bool>, offset: Duration, now: Instant) -> bool {
        let changed = self.plugged != plugged
            || offset.abs_diff(self.suspend_offset) > Duration::from_secs(1);
        self.plugged = plugged;
        self.suspend_offset = offset;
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
        self.idle_wake();
        Ok(())
    }
    fn idle_wake(&mut self) {
        if (self.control.idle.dark || self.control.idle.pending) && !self.control.idle.wake_pending
        {
            self.control.idle.wake_pending = self.workers.queue(Work::WakeMain);
        }
    }
    pub(super) fn idle_input(&mut self, event: &InputEvent) -> Result<()> {
        match event {
            InputEvent::MainGate { awake: false } => {
                if let Some((expected, plugged)) = self.control.idle.gate_pending.take() {
                    let generation = self.control.idle.generation.clone();
                    if generation.load(Ordering::Acquire) == expected {
                        if !self.workers.queue(Work::SleepMain {
                            generation,
                            expected,
                            plugged,
                        }) {
                            self.idle_main(false)?;
                        }
                    } else {
                        self.idle_main(false)?;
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
            InputEvent::DeviceAdded(_)
            | InputEvent::DeviceRemoved { .. }
            | InputEvent::OutputLost { .. } => {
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
    pub(super) fn idle_resumed(&mut self, ok: Option<bool>) -> Result<()> {
        self.control.idle.sleeping = false;
        self.idle_activity()?;
        if ok == Some(false) {
            self.inform("系统未接受自动睡眠请求");
        }
        self.workers.queue(Work::Status);
        Ok(())
    }
    pub(super) fn idle_main(&mut self, dark: bool) -> Result<()> {
        self.control.idle.dark = dark;
        self.control.idle.pending = false;
        self.control.idle.gate_pending = None;
        self.control.idle.wake_pending = false;
        // A failed startup recovery must still have a physical wake path when
        // the policy itself is disabled. Stop that temporary observer on recovery.
        if !self.control.idle.settings.enabled {
            self.send_input(Input::SetIdleTracking(dark))?;
        }
        if !dark {
            self.control.idle.reset();
            self.workers.queue(Work::ReadMain);
        }
        self.send_input(Input::SetMainAwake(!dark))?;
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
            self.idle_wake();
            self.control.idle.probe = None;
        }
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
            .with(15, self.archives.busy())
            .with(16, probe.is_some_and(|(_, p)| !p.sleep_allowed))
            .with(17, self.control.startup.writing());
        let lit_blocked = display_blocks.any();
        let sleep_blocked = sleep_blocks.any() || probe.is_none();
        let developer = developer_dark(&self.paths.runtime);
        self.control.idle.diagnose(
            display_blocks.with(17, developer),
            Blockers(display_blocks.0 | sleep_blocks.0),
        );
        if sleep_blocked && self.control.idle.sleeping {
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
                if !self.control.idle.pending
                    && !self.control.idle.wake_pending
                    && !self.control.idle.sleeping =>
            {
                let generation = self.control.idle.generation.clone();
                let expected = generation.load(Ordering::Acquire);
                if self.workers.queue(Work::AutoSleep {
                    generation,
                    expected,
                    plugged: plugged.unwrap_or(false),
                }) {
                    self.control.idle.last = now;
                    self.control.idle.sleeping = true;
                }
            }
            Action::Display
                if !self.control.idle.dark && !self.control.idle.pending && !developer =>
            {
                let generation = self.control.idle.generation.clone();
                let expected = generation.load(Ordering::Acquire);
                self.control.idle.gate_pending = Some((expected, plugged.unwrap_or(false)));
                self.control.idle.pending = true;
                self.send_input(Input::SetMainAwake(false))?;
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
