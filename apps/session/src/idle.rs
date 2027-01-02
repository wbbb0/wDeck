//! Session-only idle policy. Both deadlines start at the same physical activity.
use super::*;
use serde::{Deserialize, Serialize};
use std::sync::{
    atomic::{AtomicU64, AtomicU8},
    Arc,
};

pub(crate) const TIMES: &[u32] = &[0, 60, 120, 300, 600, 900, 1800, 3600];
const PROBE_INTERVAL: Duration = Duration::from_secs(5);
const PROBE_VALID: Duration = Duration::from_secs(12);
const COVERAGE_VALID: Duration = Duration::from_secs(3);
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
    fn deadlines(&self, ac: bool, display_control: bool) -> (u32, u32) {
        let (display, sleep) = if ac {
            (self.ac_display, self.ac_sleep)
        } else {
            (self.battery_display, self.battery_sleep)
        };
        (if display_control { display } else { 0 }, sleep)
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
    display_control: bool,
    sleep_blocked: bool,
) -> Action {
    if !settings.enabled {
        return Action::None;
    }
    let (display, sleep) = settings.deadlines(ac, display_control);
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SleepReply {
    Cancelled,
    Deferred(u64),
    Requested(bool),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Blank {
    Gate {
        expected: u64,
        plugged: bool,
    },
    Hosts {
        expected: u64,
        plugged: bool,
        until: Instant,
    },
    Running,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Wake {
    RetryAt(Instant),
    Running,
}

const WAKE_RETRY: Duration = Duration::from_millis(500);
const HOST_CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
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

    fn press_needs_wake(&self, pressed_at: Option<Duration>) -> bool {
        self.blocked()
            || pressed_at
                .zip(self.lit_since)
                .is_some_and(|(at, lit)| at <= lit)
    }

    fn request_wake(&mut self, now: Instant) -> bool {
        // While only the gate acknowledgment is pending, activity invalidates
        // the generation and the blank worker will never run.
        if self.wake.is_some() || !(self.dark || self.blank == Some(Blank::Running)) {
            return false;
        }
        self.wake = Some(Wake::RetryAt(now));
        true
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

/// The worker can finish its checks concurrently with a menu or lid request.
/// Once either path wins, the other cannot dispatch a second suspend on resume.
#[derive(Clone, Default)]
pub(super) struct SleepClaim(Arc<AtomicU8>);

impl SleepClaim {
    const OPEN: u8 = 0;
    const DISPATCHED: u8 = 1;
    const RETIRED: u8 = 2;

    pub(super) fn take(&self) -> bool {
        self.0
            .compare_exchange(
                Self::OPEN,
                Self::DISPATCHED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    // The worker may already have passed its final generation check. A task
    // must win this same claim before it starts, even between two actor ticks.
    fn retire(&self) -> bool {
        self.0.compare_exchange(
            Self::OPEN,
            Self::RETIRED,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) != Err(Self::DISPATCHED)
    }

    fn taken(&self) -> bool {
        self.0.load(Ordering::Acquire) == Self::DISPATCHED
    }
}

struct PendingSleep {
    offset: Duration,
    claim: SleepClaim,
}
impl PendingSleep {
    fn new(offset: Duration) -> Self {
        Self {
            offset,
            claim: SleepClaim::default(),
        }
    }
}

pub(crate) struct State {
    pub settings: Settings,
    pub generation: Arc<AtomicU64>,
    last: Instant,
    blocked: bool,
    power_at: Option<Instant>,
    confirmed_power: Option<bool>,
    coverage: Option<wdeck_input::ActivityCoverage>,
    pub(super) power_key: bool,
    no_wake_since: Option<Instant>,
    probe_at: Option<Instant>,
    observed_at: Instant,
    probe: Option<SeatPlayback>,
    display: MainDisplay,
    display_control: bool,
    sleeping: Option<PendingSleep>,
    sleep_checking: Option<u64>,
    sleep_check: Option<(Instant, bool)>,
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
            blocked: false,
            power_at: None,
            confirmed_power: None,
            coverage: None,
            power_key: false,
            no_wake_since: None,
            probe_at: None,
            observed_at: Instant::now(),
            probe: None,
            display: MainDisplay::default(),
            display_control: controls_display(),
            sleeping: None,
            sleep_checking: None,
            sleep_check: None,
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
    "player-check",
    "install",
    "launch",
    "import-write",
    "archive-write",
    "system-sleep-guard",
    "developer-display-protection",
    "disabled",
    "system-display-policy",
    "startup-write",
    "steam-start-or-update",
    "wake-source-unavailable",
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
pub(super) fn clock_time(clock: libc::clockid_t) -> Option<Duration> {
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
    fn diagnose(&mut self, plugged: Option<bool>, display: Blockers, sleep: Blockers) {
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
            plugged,
            phase,
            deadlines: plugged.map_or((0, 0), |ac| {
                self.settings.deadlines(ac, self.display_control)
            }),
        };
        // No strings or messages are allocated on an unchanged actor tick.
        if self.diagnostic_changed(diagnostic) {
            eprintln!("wDeck idle phase={} power={} display_block={} sleep_block={} idle_s={} display_s={} sleep_s={} generation={}",
                phase, plugged.map_or("unknown", |ac| if ac { "ac" } else { "battery" }),
                display, sleep, self.last.elapsed().as_secs(), diagnostic.deadlines.0, diagnostic.deadlines.1,
                self.generation.load(Ordering::Acquire));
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
    pub(super) fn volume_needs_wake(&self, pressed_at: Duration) -> bool {
        self.display.press_needs_wake(Some(pressed_at))
    }
    pub(super) fn power_down(&mut self, now: Instant, pressed_at: Option<Duration>) {
        let press = if self.explicit_sleep_pending(now)
            || self
                .sleeping
                .as_ref()
                .is_some_and(|pending| pending.claim.taken())
        {
            PowerPress::SleepInProgress
        } else if self.display.press_needs_wake(pressed_at) {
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
    pub(super) fn claim_explicit_sleep(&self) -> bool {
        self.sleeping
            .as_ref()
            .is_none_or(|pending| pending.claim.take())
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
    pub(super) fn reset(&mut self) {
        self.reset_at(Instant::now());
    }
    fn reset_at(&mut self, now: Instant) {
        self.last = self.last.max(now);
        self.sleep_check = None;
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    fn wake_for(&mut self, reason: &'static str) {
        if self.display.request_wake(Instant::now()) {
            eprintln!(
                "wDeck idle wake={} generation={}",
                reason,
                self.generation.load(Ordering::Acquire)
            );
        }
    }

    fn coverage_at(&self, now: Instant) -> Option<wdeck_input::ActivityCoverage> {
        self.coverage
            .filter(|v| now.duration_since(v.observed_at) < COVERAGE_VALID)
    }

    fn has_wake_source(&self, now: Instant, controllers: bool) -> bool {
        self.power_key
            || self
                .coverage_at(now)
                .is_some_and(|c| c.direct || c.proxy && controllers)
    }

    fn guard_dark(&mut self, now: Instant, can_wake: bool) {
        // A brief rescan gap can hide every observer. Bound that gap even
        // when the observer has stopped reporting altogether.
        if !self.display.dark || can_wake {
            self.no_wake_since = None;
        } else if now.duration_since(*self.no_wake_since.get_or_insert(now)) >= COVERAGE_VALID {
            self.wake_for("wake-source-lost");
        }
    }

    fn settle_sleep_check(&mut self, expected: u64, allowed: bool, current: bool, now: Instant) {
        if self.sleep_checking != Some(expected) {
            return;
        }
        self.sleep_checking = None;
        if current && self.generation.load(Ordering::Acquire) == expected {
            self.sleep_check = Some((now, allowed));
        }
    }

    fn sleep_check_due(&self, now: Instant) -> bool {
        self.sleep_checking.is_none()
            && self
                .sleep_check
                .is_none_or(|(at, _)| now - at >= PROBE_INTERVAL)
    }

    fn sleep_ready(&self, now: Instant) -> bool {
        self.sleep_check
            .is_some_and(|(at, allowed)| allowed && now - at < PROBE_INTERVAL)
    }

    fn sleep_guard_blocked(&self) -> bool {
        self.sleep_check.is_some_and(|(_, allowed)| !allowed)
    }

    fn action_after_sleep_check(&self, action: Action, now: Instant, plugged: bool) -> Action {
        if action != Action::Sleep || self.sleep_ready(now) {
            action
        } else if self.sleep_guard_blocked() {
            due(
                &self.settings,
                plugged,
                now - self.last,
                self.display_control,
                true,
            )
        } else {
            // Blanking can reset the idle interval on failure. Let the first
            // sleep verdict arrive before starting a competing blank request.
            Action::None
        }
    }

    fn interrupt_auto_sleep(&mut self) -> bool {
        if self
            .sleeping
            .as_ref()
            .is_some_and(|pending| !pending.claim.retire())
        {
            return false;
        }
        let expected = self.generation.load(Ordering::Acquire);
        let ready = self.sleep_check.is_some_and(|(_, allowed)| allowed);
        if self.sleeping.is_some() || self.sleep_checking == Some(expected) || ready {
            self.sleep_check = self.sleep_check.filter(|(_, allowed)| !*allowed);
            self.generation.fetch_add(1, Ordering::AcqRel);
        }
        true
    }

    pub(super) fn admit_work(&mut self) -> bool {
        !self.explicit_sleep_pending(Instant::now()) && self.interrupt_auto_sleep()
    }

    pub(super) fn seat_changed(&mut self, active: bool, observed_at: Instant) {
        self.reset_at(observed_at);
        self.observed_at = self.observed_at.max(observed_at);
        self.probe = None;
        self.probe_at = (!active).then_some(observed_at);
        self.coverage = None;
        self.no_wake_since = None;
    }

    fn observe_resume(&mut self, offset: Duration, now: Instant) -> bool {
        let resumed = offset.saturating_sub(self.suspend_offset) >= RESUME_DELTA;
        self.suspend_offset = self.suspend_offset.max(offset);
        if resumed {
            self.accepted_sleep_until = None;
            self.finish_power_press();
            self.observed_at = now;
            self.probe = None;
            self.reset_at(now);
            self.wake_for("resume");
        }
        resumed
    }

    fn observe_power(&mut self, prior: Option<bool>, plugged: Option<bool>, at: Instant) -> bool {
        if self.power_at.is_some_and(|last| at <= last) {
            return false;
        }
        self.power_at = Some(at);
        if prior != plugged {
            self.reset();
        }
        if let Some(ac) = plugged {
            if self
                .confirmed_power
                .replace(ac)
                .is_some_and(|was| was != ac)
            {
                self.wake_for("power-edge");
            }
        }
        true
    }

    fn fresh_probe(&self, now: Instant) -> Option<&SeatPlayback> {
        self.probe
            .as_ref()
            .filter(|_| now.duration_since(self.observed_at) < PROBE_VALID)
    }
}
pub(super) fn controls_display() -> bool {
    !wdeck_launcher::gamescope_x86()
}

fn timer_supported(key: &str, display: bool) -> bool {
    display || !matches!(key, "idle.ac.display" | "idle.battery.display")
}

fn timer_page(settings: &Settings, managed: bool, display: bool, protected: bool) -> Page {
    let mut page = Page::new("idle-power", if display { "熄屏与睡眠" } else { "自动睡眠" })
            .note(if !display {
                "只在 wDeck 空闲时自动睡眠。运行游戏、播放媒体、传输文件或更新时保持唤醒。熄屏由系统管理。"
            } else if protected {
                "仅在 wDeck 会话生效。当前主屏由开发暗屏保护管理。副屏时间在显示设置中调整，自动睡眠仍遵循下列时间。"
            } else {
                "仅在 wDeck 会话生效。前台应用或播放时保持亮屏，写入、下载和系统更新时不自动睡眠。主屏熄屏关闭背光，副屏时间在显示设置中调整。"
            })
            .fields([Field::new("idle.enabled", if display {"自动熄屏与睡眠"} else {"自动睡眠"})
                .toggle(settings.enabled).unavailable_if(!managed, "预览中不控制电源")]);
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
            if display { "" } else { "使用电池" },
            settings.battery_sleep,
        ),
        (
            "idle.ac.display",
            "主屏熄屏",
            "连接电源",
            settings.ac_display,
        ),
        (
            "idle.ac.sleep",
            "整机睡眠",
            if display { "" } else { "连接电源" },
            settings.ac_sleep,
        ),
    ] {
        if !timer_supported(key, display) {
            continue;
        }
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
                .unavailable_if(!managed, "预览中不控制电源"),
        );
    }
    page
}

// Developer protection can be armed or released after login. Use the
// helper's live restore journal, not a stale entry ticket.
pub(super) fn developer_dark(runtime: &std::path::Path) -> bool {
    controls_display()
        && runtime.parent().is_some_and(|dir| {
            ["pds-oled-original", "odin-oled-original"]
                .iter()
                .any(|file| dir.join(file).is_file())
        })
}
impl Core {
    pub(super) fn idle_page(&self) -> Page {
        timer_page(
            &self.control.idle.settings,
            self.managed,
            self.control.idle.display_control,
            developer_dark(&self.paths.runtime),
        )
    }
    pub(super) fn idle_field(&mut self, role: Role, key: &str, value: &str) -> Result<()> {
        ensure!(self.managed, "requires managed seat");
        if !timer_supported(key, self.control.idle.display_control) {
            return Ok(());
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
        self.control.idle.reset();
        self.control.idle.wake_for("interaction");
        self.idle_wake();
        self.send_input(Input::SetIdleTracking(
            enabled || self.control.idle.input_blocked(),
        ))?;
        self.render_page(role)
    }
    pub(super) fn idle_activity(&mut self) {
        self.control.idle.reset();
        self.control.idle.wake_for("physical");
        self.idle_wake();
    }
    pub(super) fn restore_main_on_control_loss(&mut self) {
        self.control.audio.retire_steps();
        self.control.idle.wake_for("control-timeout");
        self.idle_wake();
    }
    fn idle_wake(&mut self) {
        let now = Instant::now();
        if self.control.idle.display.wake_due(now) && self.monitor.seat.accepts_input() {
            let queued = self.workers.queue(Work::WakeMain);
            self.control.idle.display.wake_dispatched(queued, now);
        }
    }
    pub(super) fn idle_gate(&mut self, awake: bool) -> Result<()> {
        // Only one close can be outstanding. Even on cancellation it owns
        // this slot until the ordered input worker drains its acknowledgment.
        let Some(Blank::Gate { expected, plugged }) = self.control.idle.display.blank else {
            return Ok(());
        };
        if awake {
            return Ok(());
        }
        // The input worker and the application event loops close in parallel.
        // Only the worker lacks a ticket, so always drain it before rearming.
        self.control.idle.display.blank = Some(Blank::Hosts {
            expected,
            plugged,
            until: Instant::now() + HOST_CLOSE_TIMEOUT,
        });
        self.idle_hosts_closed()
    }
    pub(super) fn idle_hosts_closed(&mut self) -> Result<()> {
        let Some(Blank::Hosts {
            expected,
            plugged,
            until,
        }) = self.control.idle.display.blank
        else {
            return Ok(());
        };
        let generation = self.control.idle.generation.clone();
        let now = Instant::now();
        let valid = now < until
            && generation.load(Ordering::Acquire) == expected
            && self.control.idle.settings.enabled
            && !self.control.idle.display.dark
            && self.control.idle.display.wake.is_none()
            && !self.idle_display_blockers(now).any()
            && self.focus.current.as_ref().is_some_and(|scene| {
                scene.base.role.and_then(|role| self.ui.window(role)) == Some(scene.base.window)
                    && scene
                        .layer
                        .as_ref()
                        .is_none_or(|layer| self.ui.window(layer.host()) == Some(layer.window))
            });
        let seat = self.monitor.seat.power_seat().filter(|_| valid);
        if seat.is_some() && !self.ui.main_input_ready() {
            return Ok(());
        }
        let queued = seat.is_some_and(|seat| {
            self.workers.queue(Work::SleepMain {
                seat,
                generation,
                expected,
                plugged,
            })
        });
        self.control.idle.display.blank = queued.then_some(Blank::Running);
        if !queued {
            self.idle_sync_main()?;
        }
        Ok(())
    }
    pub(super) fn idle_input(&mut self, event: &InputEvent) {
        match event {
            InputEvent::Activity => self.idle_activity(),
            InputEvent::ActivityCoverage(coverage) => {
                let idle = &mut self.control.idle;
                idle.coverage = Some(*coverage);
                if !coverage.reliable
                    || !idle.has_wake_source(Instant::now(), self.monitor.controllers_grabbed())
                {
                    idle.reset();
                }
            }
            InputEvent::DeviceAdded(_) | InputEvent::DeviceRemoved { .. } => {
                if !self.monitor.controls_ready() {
                    self.control.audio.retire_steps();
                }
                self.control.idle.reset();
            }
            InputEvent::OutputLost { generation, .. } if *generation == self.focus.epoch => {
                self.control.idle.reset();
            }
            _ => {}
        }
    }
    pub(super) fn idle_power(&mut self, at: Instant, power: wdeck_device::PowerState) {
        if !self
            .control
            .idle
            .observe_power(self.control.snapshot.power.plugged, power.plugged, at)
        {
            return;
        }
        if self.monitor.entered_low_battery(&power) {
            self.local_banner("电量较低", "请接入电源或保存游戏");
        }
        self.control.snapshot.power = power;
    }
    pub(super) fn idle_probe(&mut self, probe: Probe) {
        // Local status also samples power. It cannot supersede a playback
        // or seat observation, even if its power sample is more recent.
        self.idle_power(probe.sampled_at, probe.power);
        let idle = &mut self.control.idle;
        if probe.started_at <= idle.observed_at {
            return;
        }
        idle.observed_at = probe.started_at;
        if !probe.active || probe.playing != Some(false) {
            idle.reset();
        }
        idle.probe = Some(SeatPlayback {
            active: probe.active,
            playing: probe.playing,
        });
    }
    pub(super) fn idle_sleep_checked(&mut self, expected: u64, allowed: bool, current: bool) {
        self.control
            .idle
            .settle_sleep_check(expected, allowed, current, Instant::now());
    }
    pub(super) fn idle_sleep_report(&mut self, reply: SleepReply, current: bool) {
        let requested = self
            .control
            .idle
            .sleeping
            .take()
            .map(|request| request.offset);
        let accepted = match reply {
            SleepReply::Requested(accepted) => accepted,
            SleepReply::Deferred(expected) => {
                if current && self.control.idle.generation.load(Ordering::Acquire) == expected {
                    self.control.idle.sleep_check = Some((Instant::now(), false));
                }
                return;
            }
            SleepReply::Cancelled => {
                self.workers.queue(Work::Status);
                return;
            }
        };
        self.control
            .idle
            .sleep_result(requested, accepted, suspend_offset(), Instant::now());
        if current {
            self.control.idle.reset();
            if !accepted {
                self.inform("系统未接受自动睡眠请求");
            }
        }
        self.workers.queue(Work::Status);
    }
    pub(super) fn idle_main(&mut self, reply: MainReply) -> Result<()> {
        self.control.idle.display.reply(reply, Instant::now());
        if reply == MainReply::Recovery(true) {
            self.control.idle.wake_for("startup-recovery");
        }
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
            if blocked {
                self.cancel_shortcut_launch();
                self.control.audio.retire_steps();
                self.stop_layout_observation()?;
            }
            self.ui.set_main_input_blocked(blocked);
            self.send_input(Input::SetMainAwake(!blocked))?;
            if blocked {
                self.suspend_keyboard_input()?;
            }
            self.control
                .idle
                .display
                .set_gate(blocked, clock_time(libc::CLOCK_BOOTTIME));
        }
        Ok(())
    }
    fn idle_display_blockers(&self, now: Instant) -> Blockers {
        let idle = &self.control.idle;
        let probe = idle.fresh_probe(now);
        let application = self
            .focus
            .current
            .as_ref()
            .is_none_or(|s| s.base.role.is_none());
        Blockers::default()
            .with(0, !idle.coverage_at(now).is_some_and(|c| c.reliable))
            .with(1, self.control.snapshot.power.plugged.is_none())
            .with(2, !self.focus.confirmed)
            .with(3, self.monitor.route.forwarding())
            .with(4, !self.monitor.controls_ready())
            .with(5, self.control.leaving.is_some())
            .with(6, application)
            .with(7, probe.is_none())
            .with(8, probe.is_some_and(|p| !p.active))
            .with(9, probe.is_some_and(|p| p.playing != Some(false)))
            .with(
                22,
                !idle.has_wake_source(now, self.monitor.controllers_grabbed()),
            )
    }
    pub(super) fn idle_tick(&mut self) -> Result<()> {
        if !self.managed {
            return Ok(());
        }
        let now = Instant::now();
        let offset = suspend_offset();
        if self.control.idle.observe_resume(offset, now) {
            self.stop_remote_input()?;
            self.control.audio.retire_steps();
            self.sync.wake();
            self.monitor.hud_sampling.retire();
            self.stop_layout_observation()?;
        }
        if let Some(Blank::Hosts {
            expected, until, ..
        }) = self.control.idle.display.blank
        {
            if now >= until
                || self.control.idle.generation.load(Ordering::Acquire) != expected
                || !self.monitor.seat.accepts_input()
                || !self.focus.confirmed
            {
                self.control.idle.display.blank = None;
                self.idle_sync_main()?;
            }
        }
        let plugged = self.control.snapshot.power.plugged;
        let Some(seat) = self.monitor.seat.power_seat() else {
            let blocked = Blockers::default().with(8, true);
            self.control.idle.diagnose(plugged, blocked, blocked);
            return Ok(());
        };
        let idle = &mut self.control.idle;
        idle.guard_dark(
            now,
            idle.has_wake_source(now, self.monitor.controllers_grabbed()),
        );
        if self.focus.confirmed
            && self
                .focus
                .current
                .as_ref()
                .is_some_and(|s| s.base.role.is_none())
        {
            idle.wake_for("foreground-application");
        } else if idle
            .fresh_probe(now)
            .is_some_and(|p| p.active && p.playing == Some(true))
        {
            idle.wake_for("playback");
        }
        self.idle_wake();
        let display_control = self.control.idle.display_control;
        let developer = display_control
            && (self.control.idle.settings.enabled || self.remote_panel().enabled)
            && developer_dark(&self.paths.runtime);
        self.remote_input.dark = developer;
        if !self.control.idle.settings.enabled {
            self.control.idle.diagnose(
                plugged,
                Blockers::default().with(18, true),
                Blockers::default().with(18, true),
            );
            return Ok(());
        }
        if self
            .control
            .idle
            .probe_at
            .is_none_or(|at| now.duration_since(at) >= PROBE_INTERVAL)
            && self.workers.queue(Work::IdleProbe(seat.clone()))
        {
            self.control.idle.probe_at = Some(now);
        }
        let display_blocks = self.idle_display_blockers(now);
        let sleep_blocks = Blockers::default()
            .with(10, self.tasks.groups.keys().any(|k| k != "steam"))
            .with(11, !self.pending_player.is_empty())
            .with(
                12,
                self.monitor.install_pending || self.steam_list.blocks_power(),
            )
            .with(13, !self.pending_launch.is_empty())
            .with(14, self.workflow.busy())
            .with(
                15,
                self.archives.busy()
                    || self.disk.busy()
                    || self.files_tasks.busy()
                    || self.share.working()
                    || self.patch_jobs.has_work()
                    || self.transfers.busy()
                    || self.downloads.busy()
                    || self.network.writing()
                    || self.sync.busy(),
            )
            .with(20, self.control.startup.writing())
            .with(
                21,
                self.control.power_exit.is_some()
                    || self.switching.exclusive()
                    || self.run.steam_starting
                    || self.updater.prevent_sleep(),
            );
        let lit_blocked = display_blocks.any();
        let sleep_blocked = sleep_blocks.any();
        let guarded = self.control.idle.sleep_guard_blocked();
        self.control.idle.diagnose(
            plugged,
            display_blocks
                .with(17, developer)
                .with(19, !display_control),
            Blockers(display_blocks.0 | sleep_blocks.0).with(16, guarded),
        );
        if sleep_blocked || lit_blocked {
            self.control.idle.interrupt_auto_sleep();
        }
        if self.control.idle.blocked != lit_blocked {
            self.control.idle.blocked = lit_blocked;
            self.control.idle.reset_at(now);
        }
        if lit_blocked {
            return Ok(());
        }
        let Some(plugged) = plugged else {
            return Ok(());
        };
        let due_action = due(
            &self.control.idle.settings,
            plugged,
            now.duration_since(self.control.idle.last),
            display_control,
            sleep_blocked,
        );
        if due_action == Action::Sleep
            && !self.control.idle.sleep_ready(now)
            && !self.control.idle.sleep_in_progress(now)
            && self.control.idle.sleep_check_due(now)
        {
            let generation = self.control.idle.generation.clone();
            let expected = generation.load(Ordering::Acquire);
            if self.workers.queue(Work::IdleSleepCheck {
                seat: seat.clone(),
                generation,
                expected,
                plugged,
            }) {
                self.control.idle.sleep_checking = Some(expected);
            }
        }
        let action = self
            .control
            .idle
            .action_after_sleep_check(due_action, now, plugged);
        match action {
            Action::Sleep
                if self.control.idle.display.blank.is_none()
                    && self.control.idle.display.wake.is_none()
                    && !self.control.idle.sleep_in_progress(now) =>
            {
                let generation = self.control.idle.generation.clone();
                let expected = generation.load(Ordering::Acquire);
                let pending = PendingSleep::new(offset);
                self.control.audio.retire_steps();
                self.stop_layout_observation()?;
                if self.workers.queue(Work::AutoSleep {
                    claim: pending.claim.clone(),
                    seat,
                    generation,
                    expected,
                    plugged,
                }) {
                    self.control.idle.sleep_check = None;
                    self.control.idle.sleeping = Some(pending);
                }
            }
            Action::Display
                if !self.control.idle.input_blocked()
                    && !self.control.idle.sleep_in_progress(now)
                    && !developer =>
            {
                let generation = self.control.idle.generation.clone();
                let expected = generation.load(Ordering::Acquire);
                self.control.idle.display.blank = Some(Blank::Gate { expected, plugged });
                self.idle_sync_main()?;
            }
            _ => {}
        }
        Ok(())
    }
}

struct SeatPlayback {
    active: bool,
    playing: Option<bool>,
}

#[derive(Clone, Debug)]
pub(crate) struct Probe {
    pub started_at: Instant,
    pub sampled_at: Instant,
    pub active: bool,
    pub playing: Option<bool>,
    pub power: wdeck_device::PowerState,
}
#[cfg(test)]
impl Default for Probe {
    fn default() -> Self {
        Self {
            started_at: Instant::now(),
            sampled_at: Instant::now(),
            active: false,
            playing: Some(false),
            power: Default::default(),
        }
    }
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
pub(super) fn sleep_allowed() -> bool {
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
fn work_idle() -> bool {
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
    check("--check-system-idle") && check("--check-steam-idle")
}

pub(crate) fn sleep_preflight(current: impl Fn() -> bool, eligible: impl FnOnce() -> bool) -> bool {
    check_sleep_work(current, sleep_allowed, work_idle, eligible)
}

fn check_sleep_work(
    current: impl Fn() -> bool,
    inhibitors_allow: impl Fn() -> bool,
    work_idle: impl FnOnce() -> bool,
    eligible: impl FnOnce() -> bool,
) -> bool {
    current()
        && inhibitors_allow()
        && current()
        && work_idle()
        && current()
        && inhibitors_allow()
        && current()
        && eligible()
        && current()
}
pub(crate) fn playing() -> Option<bool> {
    let started = Instant::now();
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
        match status.get("data")?.get(0)?.as_str()? {
            "Playing" => return Some(true),
            "Stopped" | "Paused" => (),
            _ => return None,
        }
    }
    Some(false)
}
impl Probe {
    pub(super) fn allows_sleep(&self, plugged: bool) -> bool {
        self.active && self.playing == Some(false) && self.power.plugged == Some(plugged)
    }
}

pub(crate) fn probe(device: &wdeck_device::Device) -> Probe {
    let started_at = Instant::now();
    let playing = playing();
    Probe {
        started_at,
        active: device.active(),
        playing,
        sampled_at: Instant::now(),
        power: wdeck_device::power_state(),
    }
}

#[cfg(test)]
mod regression;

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
        assert_eq!(due(&settings, false, d(59), true, false), Action::None);
        assert_eq!(due(&settings, false, d(60), true, false), Action::Display);
        assert_eq!(due(&settings, false, d(300), true, false), Action::Sleep);
        assert_eq!(due(&settings, true, d(120), true, false), Action::Sleep);
        assert_eq!(due(&settings, true, d(120), true, true), Action::None);
        assert_eq!(due(&settings, false, d(600), true, true), Action::Display);
        assert_eq!(due(&settings, false, d(60), false, false), Action::None);
        settings.battery_display = 0;
        settings.battery_sleep = 0;
        assert_eq!(
            due(&settings, false, d(u32::MAX.into()), true, false),
            Action::None
        );
        settings.enabled = false;
        assert_eq!(due(&settings, true, d(600), true, false), Action::None);
    }

    #[test]
    fn delayed_sleep_preflight_does_not_restart_the_display_or_sleep_deadlines() {
        let start = Instant::now();
        let now = start + Duration::from_secs(300);
        let mut state = State {
            settings: Settings {
                enabled: true,
                battery_display: 60,
                battery_sleep: 300,
                ..Settings::default()
            },
            last: start,
            ..State::default()
        };
        state.sleep_checking = Some(1);
        state.settle_sleep_check(1, false, true, now);
        assert!(
            !state.sleep_guard_blocked(),
            "a stale reply cannot block sleep"
        );
        state.sleep_checking = Some(0);
        state.settle_sleep_check(0, false, true, now);
        assert_eq!(state.last, start);
        let action = |at| {
            due(
                &state.settings,
                false,
                at - state.last,
                true,
                !state.sleep_ready(at),
            )
        };
        assert_eq!(action(now), Action::Display);
        assert!(!state.sleep_check_due(now));
        let retry = now + PROBE_INTERVAL;
        assert!(state.sleep_check_due(retry));
        assert!(state.sleep_guard_blocked());
        assert_eq!(action(retry), Action::Display);
        state.sleep_checking = Some(0);
        assert!(
            state.sleep_guard_blocked(),
            "the last verdict stays during a retry"
        );
        state.settle_sleep_check(0, true, true, retry);
        assert!(state.sleep_ready(retry));
        assert!(!state.sleep_guard_blocked());
        state.reset();
        assert!(!state.sleep_ready(retry));
    }

    #[test]
    fn simultaneous_deadlines_wait_for_the_first_sleep_verdict_before_blanking() {
        let start = Instant::now();
        let now = start + Duration::from_secs(60);
        let mut state = State {
            settings: Settings {
                enabled: true,
                battery_display: 60,
                battery_sleep: 60,
                ..Settings::default()
            },
            last: start,
            display_control: true,
            ..State::default()
        };
        let scheduled = due(&state.settings, false, now - start, true, false);
        let action = |state: &State, at| state.action_after_sleep_check(scheduled, at, false);
        assert_eq!(scheduled, Action::Sleep);
        assert_eq!(action(&state, now), Action::None);
        assert_eq!(
            state.action_after_sleep_check(Action::Display, now, false),
            Action::Display,
        );

        state.sleep_checking = Some(0);
        assert_eq!(action(&state, now), Action::None);
        state.settle_sleep_check(0, false, true, now);
        assert_eq!(action(&state, now), Action::Display);

        let retry = now + PROBE_INTERVAL;
        state.sleep_checking = Some(0);
        assert_eq!(action(&state, retry), Action::Display);
        state.settle_sleep_check(0, true, true, retry);
        assert_eq!(state.last, start);
        assert_eq!(action(&state, retry), Action::Sleep);
    }

    #[test]
    fn due_sleep_checks_inhibitors_before_and_after_update_and_steam_work() {
        use std::cell::Cell;

        let inhibitor_reads = Cell::new(0);
        let work_reads = Cell::new(0);
        let allow_before_work = || {
            inhibitor_reads.set(inhibitor_reads.get() + 1);
            inhibitor_reads.get() == 1
        };
        let check_work = || {
            work_reads.set(work_reads.get() + 1);
            true
        };

        assert!(!check_sleep_work(
            || false,
            allow_before_work,
            check_work,
            || true
        ));
        assert_eq!((inhibitor_reads.get(), work_reads.get()), (0, 0));
        assert!(!check_sleep_work(
            || true,
            allow_before_work,
            check_work,
            || true
        ));
        assert_eq!((inhibitor_reads.get(), work_reads.get()), (2, 1));
        assert!(!check_sleep_work(
            || true,
            allow_before_work,
            check_work,
            || true
        ));
        assert_eq!((inhibitor_reads.get(), work_reads.get()), (3, 1));
    }

    #[test]
    fn sleep_preflight_observes_power_changes_during_the_slow_check() {
        let plugged = std::cell::Cell::new(false);
        assert!(!check_sleep_work(
            || true,
            || true,
            || {
                plugged.set(true);
                true
            },
            || {
                let mut observed = Probe {
                    active: true,
                    ..Probe::default()
                };
                observed.power.plugged = Some(plugged.get());
                observed.allows_sleep(false)
            },
        ));
    }

    #[test]
    fn pending_preflight_and_late_denial_preserve_the_physical_power_gesture() {
        for (dark, held, expected_press) in [
            (false, false, PowerPress::Lit),
            (false, true, PowerPress::Lit),
            (true, false, PowerPress::WakeOnly),
        ] {
            let mut state = State::default();
            let now = state.last;
            if dark {
                state.display.reply(MainReply::Recovery(true), now);
            }
            let allowed = std::thread::scope(|scope| {
                let (entered, begin) = std::sync::mpsc::channel();
                let (finish, unblock) = std::sync::mpsc::channel();
                let worker = scope.spawn(move || {
                    check_sleep_work(
                        || true,
                        || true,
                        || {
                            entered.send(()).unwrap();
                            unblock.recv().unwrap_or(false)
                        },
                        || true,
                    )
                });
                begin.recv().unwrap();
                state.sleep_checking = Some(0);
                assert!(!state.sleep_in_progress(now));
                state.power_down(now, None);
                state.reset(); // PowerDown activity revokes the preflight generation.
                finish.send(false).unwrap();
                worker.join().unwrap()
            });
            let release = now
                + if held {
                    Duration::from_secs(2)
                } else {
                    Duration::ZERO
                };
            assert!(!allowed);
            state.settle_sleep_check(0, allowed, true, release);
            let press = state.finish_power_press();
            assert_eq!(press, Some(expected_press));
            if held {
                assert!(matches!(
                    press,
                    Some(PowerPress::Lit | PowerPress::WakeOnly)
                ));
            }
            assert!(state.sleep_checking.is_none());
            assert!(!state.sleep_guard_blocked());
        }
    }
    #[test]
    fn system_display_policy_keeps_old_timers_without_ever_turning_off_the_panel() {
        let settings = Settings {
            enabled: true,
            battery_display: 60,
            ac_display: 60,
            battery_sleep: 120,
            ac_sleep: 300,
        };
        let page = timer_page(&settings, true, false, true);
        assert_eq!(
            page.fields
                .iter()
                .map(|f| f.key.as_str())
                .collect::<Vec<_>>(),
            ["idle.enabled", "idle.battery.sleep", "idle.ac.sleep"]
        );
        assert!(!timer_supported("idle.battery.display", false));
        assert!(!timer_supported("idle.ac.display", false));
        assert!(!page.note.contains("开发"));
        assert!(timer_page(&settings, false, false, false)
            .fields
            .iter()
            .all(|f| f.disabled));
        assert_eq!(timer_page(&settings, true, true, false).fields.len(), 5);
        for (ac, sleep) in [(true, 300), (false, 120)] {
            assert_eq!(settings.deadlines(ac, true).0, 60);
            assert_eq!(
                due(&settings, ac, Duration::from_secs(60), false, false),
                Action::None
            );
            assert_eq!(
                due(&settings, ac, Duration::from_secs(sleep), false, false),
                Action::Sleep
            );
            assert_eq!(
                due(&settings, ac, Duration::from_secs(sleep), false, true),
                Action::None
            );
        }
    }

    #[test]
    fn final_probe_requires_matching_power_an_active_seat_and_no_playback() {
        let mut probe = Probe {
            active: true,
            ..Default::default()
        };
        assert!(!probe.allows_sleep(false));
        probe.power.plugged = Some(false);
        assert!(probe.allows_sleep(false));
        assert!(!probe.allows_sleep(true));
        probe.playing = Some(true);
        assert!(!probe.allows_sleep(false));
        probe.playing = None;
        assert!(!probe.allows_sleep(false));
        probe.playing = Some(false);
        probe.active = false;
        assert!(!probe.allows_sleep(false));
    }

    #[test]
    fn manual_sleep_and_final_automatic_dispatch_have_just_one_winner() {
        for manual_first in [false, true] {
            let state = State {
                sleeping: Some(PendingSleep::new(Duration::ZERO)),
                ..State::default()
            };
            let worker = state.sleeping.as_ref().unwrap().claim.clone();
            let (manual, auto) = if manual_first {
                (state.claim_explicit_sleep(), worker.take())
            } else {
                let claimed = worker.take();
                (state.claim_explicit_sleep(), claimed)
            };
            assert_eq!((manual, auto), (manual_first, !manual_first));
            assert!(
                !worker.take(),
                "a rejected manual queue must not revive the old worker"
            );
            assert!(!state.claim_explicit_sleep());
        }
    }

    #[test]
    fn starting_work_retires_only_a_queued_automatic_request() {
        let mut state = State::default();
        let first = state.generation.load(Ordering::Acquire);
        state.interrupt_auto_sleep();
        assert_eq!(state.generation.load(Ordering::Acquire), first);
        state.sleeping = Some(PendingSleep::new(state.suspend_offset));
        state.interrupt_auto_sleep();
        assert_ne!(state.generation.load(Ordering::Acquire), first);
        assert!(
            !state.sleeping.as_ref().unwrap().claim.take(),
            "the worker may already have passed its last generation check"
        );
        assert!(
            state.sleeping.is_some(),
            "the reply must still drain the pending request"
        );
    }

    #[test]
    fn work_and_final_sleep_dispatch_have_only_one_winner() {
        for work_first in [true, false] {
            let mut state = State {
                sleeping: Some(PendingSleep::new(Duration::ZERO)),
                ..State::default()
            };
            let worker = state.sleeping.as_ref().unwrap().claim.clone();
            let (work, sleep) = if work_first {
                (state.admit_work(), worker.take())
            } else {
                let sleep = worker.take();
                (state.admit_work(), sleep)
            };
            assert_eq!((work, sleep), (work_first, !work_first));
            assert_eq!(state.admit_work(), work_first);
            state.sleeping = None;
            state.begin_explicit_sleep();
            assert!(!state.admit_work());
            state.finish_explicit_sleep(false);
            assert!(state.admit_work());
        }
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
        state.sleeping = Some(PendingSleep::new(Duration::ZERO));
        state.power_down(now, None);
        assert_eq!(state.finish_power_press(), Some(PowerPress::Lit));
        assert!(state.sleeping.as_ref().unwrap().claim.take());
        state.power_down(now, None);
        assert_eq!(
            state.finish_power_press(),
            Some(PowerPress::SleepInProgress)
        );
        state.sleeping = None;
        state.display.reply(MainReply::Recovery(true), state.last);
        state.power_down(now, None);
        state.observe_resume(state.suspend_offset + Duration::from_secs(5), state.last);
        assert_eq!(state.finish_power_press(), None);
        assert!(state.input_blocked());
    }

    #[test]
    fn seat_transition_invalidates_idle_evidence_without_discarding_pending_sleep() {
        let mut state = State::default();
        let before = state.last;
        let edge = before + Duration::from_secs(1);
        state.coverage = Some(wdeck_input::ActivityCoverage {
            observed_at: before,
            reliable: true,
            direct: true,
            proxy: false,
        });
        state.probe_at = Some(before);
        state.probe = Some(SeatPlayback {
            active: true,
            playing: Some(false),
        });
        state.sleeping = Some(PendingSleep::new(Duration::ZERO));
        let previous = state.generation.load(Ordering::Acquire);
        state.seat_changed(false, edge);
        assert_eq!(state.generation.load(Ordering::Acquire), previous + 1);
        assert_eq!(state.last, edge);
        assert_eq!(state.probe_at, Some(edge));
        assert!(state.coverage.is_none() && state.probe.is_none());
        assert_eq!(state.sleeping.as_ref().unwrap().offset, Duration::ZERO);
        state.seat_changed(true, edge + Duration::from_secs(20));
        assert_eq!(state.generation.load(Ordering::Acquire), previous + 2);
        assert!(state.probe_at.is_none());
        assert_eq!(state.last, edge + Duration::from_secs(20));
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
        state.observe_resume(resumed, now + Duration::from_secs(1));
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
        assert!(state.observe_power(None, Some(false), now));
        let start = state.last;
        assert!(state.observe_power(Some(false), Some(false), now + Duration::from_secs(20)));
        assert_eq!(state.last, start);
        let ac = now + Duration::from_secs(30);
        assert!(state.observe_power(Some(false), Some(true), ac));
        assert!(state.last >= start);
        let resumed = ac + Duration::from_secs(1);
        assert!(state.observe_resume(offset + Duration::from_secs(40), resumed));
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
