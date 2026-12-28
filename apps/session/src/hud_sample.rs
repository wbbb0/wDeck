//! Passive observation of the verified base, independent of the layers
//! showing the numbers. Only the existing Session tick publishes to the UI.
use super::*;
use std::sync::{Arc, Mutex};

const FRAME_AGE: Duration = Duration::from_millis(750);
const PROCESS_AGE: Duration = Duration::from_millis(2500);
const DEVICE_AGE: Duration = Duration::from_secs(5);
const HISTORY: usize = 512;
const UPDATE: Duration = Duration::from_millis(300);
const SECOND: Duration = Duration::from_secs(1);

#[derive(Default)]
struct Frames {
    history: VecDeque<(Instant, u64)>,
}

impl Frames {
    fn push(&mut self, at: Instant, ns: u64) -> bool {
        if !(1_000_000..=200_000_000).contains(&ns) {
            self.history.clear();
            return false;
        }
        if let Some(&(previous, _)) = self.history.back() {
            let gap = at.saturating_duration_since(previous).as_nanos();
            // An immediate repeat of the last value is not a new frame.
            // A missing interval ends the line instead of bridging a pause.
            if gap < u128::from(ns / 4) || gap > u128::from(ns + (ns / 2).max(3_000_000)) {
                self.history.clear();
                return false;
            }
        }
        if self.history.len() == HISTORY {
            self.history.pop_front();
        }
        self.history.push_back((at, ns));
        true
    }

    fn span(&self, start: Instant, end: Instant) -> Option<(u64, u64)> {
        let elapsed = end.checked_duration_since(start)?;
        if elapsed < Duration::from_millis(250) || elapsed > SECOND * 2 {
            return None;
        }
        let mut total = 0_u64;
        let mut count = 0_u64;
        let mut first = None;
        let mut last = None;
        for &(at, ns) in self.history.iter().rev() {
            if at <= start {
                break;
            }
            if at <= end {
                first = Some((at, ns));
                last.get_or_insert((at, ns));
                total += ns;
                count += 1;
            }
        }
        // Compare actual coverage, not the number of worker wakeups. Allow
        // for the two partial intervals at the edges of a counter window.
        let (head, head_ns) = first?;
        let (tail, tail_ns) = last?;
        if head.duration_since(start) > Duration::from_nanos(head_ns + 3_000_000)
            || end.duration_since(tail) > Duration::from_nanos(tail_ns + 3_000_000)
        {
            return None;
        }
        let expected = elapsed.as_nanos() as u64;
        (count >= 6 && total.abs_diff(expected) <= expected / 10).then_some((count, total))
    }

    fn count(&self, start: Instant, end: Instant) -> Option<u64> {
        self.span(start, end).map(|(count, _)| count)
    }

    fn gpu_average(&self, start: Instant, end: Instant, work: Option<u64>) -> Option<u32> {
        let divisor = self.count(start, end)? * 1000;
        u32::try_from(work?.checked_add(divisor / 2)? / divisor).ok()
    }

    fn project(&self, now: Instant, data: &mut HudSample) {
        let Some(&(end, _)) = self.history.back() else {
            return;
        };
        let Some(&(first, duration)) = self.history.front() else {
            return;
        };
        if now.saturating_duration_since(end) > FRAME_AGE {
            return;
        }
        let start = first.checked_sub(Duration::from_nanos(duration)).unwrap_or(first);
        let start = start.max(end.checked_sub(SECOND).unwrap_or(start));
        let Some((count, total)) = self.span(start, end) else {
            return;
        };
        data.fps_tenths = Some(((10_000_000_000 * count + total / 2) / total) as u32);
        data.frame_us = Some(((total + count * 500) / (count * 1000)) as u32);
        data.intervals_us.extend(
            self.history
                .iter()
                .skip(self.history.len().saturating_sub(HudSample::MAX_INTERVALS))
                .map(|&(_, ns)| ((ns + 500) / 1000) as u32),
        );
    }
}

#[derive(Default)]
struct Report {
    device: Option<Instant>,
    process: Option<Instant>,
    frame: Option<Instant>,
    data: HudSample,
}

impl Report {
    fn fresh(&self, now: Instant) -> HudSample {
        let expired = |at: Option<Instant>, age| {
            at.is_none_or(|time| now.saturating_duration_since(time) > age)
        };
        let mut result = self.data.clone();
        if expired(self.frame, FRAME_AGE) {
            result.fps_tenths = None;
            result.frame_us = None;
            result.intervals_us.clear();
            result.gpu_frame_us = None;
        }
        if expired(self.process, PROCESS_AGE) {
            result.cpu_percent = None;
            result.queue_ms_per_sec = None;
            result.gpu_percent = None;
            result.gpu_frame_us = None;
        }
        if expired(self.device, DEVICE_AGE) {
            result.temperature_tenths_c = None;
            result.battery_percent = None;
        }
        result
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Source {
    base: focus::Target,
    client_epoch: Option<u64>,
    pid: u32,
    start: u64,
    count_process: bool,
    frames: bool,
}

#[derive(Default)]
struct Measurements {
    power: Option<(Instant, wdeck_device::PowerState)>,
    verified: Option<Instant>,
    process: Option<(Instant, Instant)>,
    counters: perf::CounterDelta,
}

impl Measurements {
    fn current(&self, now: Instant) -> bool {
        self.verified.is_some_and(|at| now.saturating_duration_since(at) <= PROCESS_AGE)
    }

    fn read(&mut self, source: &Source, previous: &mut Option<(Instant, perf::Reading)>) {
        let before = Instant::now();
        if !source.count_process {
            if perf::Reading::matches(source.pid, source.start) {
                self.verified = Some(before);
            }
            return;
        }
        let Some((now, mut reading)) = perf::Reading::read(source.pid, source.start) else {
            *previous = None;
            return;
        };
        self.verified = Some(now);
        if let Some((at, prior)) = previous {
            if let Ok(elapsed) = u64::try_from(now.duration_since(*at).as_nanos()) {
                self.counters = reading.delta(prior, elapsed);
                self.process = Some((*at, now));
            }
        }
        *previous = Some((now, reading));
    }

    fn report(&self, frames: &Frames, now: Instant) -> Report {
        let mut data = HudSample::default();
        let device = self.power.as_ref().map(|(at, power)| {
            data.temperature_tenths_c = power.temperature_tenths_c;
            data.battery_percent = power.battery_percent;
            *at
        });
        if self.current(now) {
            data.cpu_percent = self.counters.cpu_percent;
            data.queue_ms_per_sec = self.counters.queue_ms_per_sec;
            data.gpu_percent = self.counters.gpu_percent;
            frames.project(now, &mut data);
            if let (Some(_), Some((start, end))) = (data.frame_us, self.process) {
                data.gpu_frame_us = frames.gpu_average(start, end, self.counters.gpu_ns);
            }
        }
        Report {
            device,
            process: self.process.map(|(_, end)| end),
            frame: frames.history.back().map(|&(at, _)| at),
            data,
        }
    }
}

// One controller per active source. Closing the channel wakes idle readers.
// A previous controller must finish before its replacement can start. A late
// reply can only reach the retired mailbox, never the new source's UI.
type Mailbox = Arc<Mutex<Option<Report>>>;

struct Worker {
    source: Option<Source>,
    mailbox: Mailbox,
    stop: Sender<()>,
    handle: thread::JoinHandle<()>,
}

fn counters(
    source: Option<&Source>,
    runtime: &std::path::Path,
    stop: &Receiver<()>,
    mut publish: impl FnMut(Measurements) -> bool,
) {
    let mut previous = None;
    let mut power: Option<(Instant, wdeck_device::PowerState)> = None;
    while matches!(stop.try_recv(), Err(crossbeam_channel::TryRecvError::Empty)) {
        let now = Instant::now();
        let mut measurements = Measurements::default();
        // The external display helper owns this journal. Keep only a cheap
        // restoration check while dark, with no frame or counter baseline.
        if idle::developer_dark(runtime) {
            previous = None;
            power = None;
        } else {
            if power.as_ref().is_none_or(|&(at, _)| now.duration_since(at) >= SECOND * 2) {
                power = Some((now, wdeck_device::power_state()));
            }
            measurements.power.clone_from(&power);
            if let Some(source) = source {
                measurements.read(source, &mut previous);
            }
        }
        if !publish(measurements)
            || stop.recv_deadline(now + SECOND) != Err(crossbeam_channel::RecvTimeoutError::Timeout)
        {
            return;
        }
    }
}

fn observe(source: Option<Source>, runtime: PathBuf, mailbox: Mailbox, stop: Receiver<()>) {
    let Some(source) = source.as_ref().filter(|s| s.frames) else {
        let frames = Frames::default();
        counters(source.as_ref(), &runtime, &stop, |sample| {
            *mailbox.lock().unwrap() = Some(sample.report(&frames, Instant::now()));
            true
        });
        return;
    };
    // Reading /proc must not hold up the next presentation request. Only a
    // verified frame source needs both readers, and both share one lifetime.
    thread::scope(|scope| {
        let (tx, rx) = bounded(1);
        let control = &stop;
        let probes = thread::Builder::new()
            .name("hud-counters".into())
            .spawn_scoped(scope, move || {
                counters(Some(source), &runtime, control, |sample| tx.send(sample).is_ok());
            });
        if probes.is_ok() {
            feedback(source.base.app_id, &mailbox, &stop, rx);
        }
    });
}

fn feedback(app: u32, mailbox: &Mailbox, stop: &Receiver<()>, rx: Receiver<Measurements>) {
    let mut frames = Frames::default();
    let mut reader = None;
    let mut next_update = Instant::now();
    let mut retry = next_update;
    let Ok(mut sample) = rx.recv() else {
        return;
    };
    while matches!(stop.try_recv(), Err(crossbeam_channel::TryRecvError::Empty)) {
        let now = Instant::now();
        let ready = sample.current(now);
        if !ready {
            frames.history.clear();
            reader = None;
        }
        if now >= next_update || reader.is_none() {
            let report = sample.report(&frames, now);
            *mailbox.lock().unwrap() = Some(report);
            next_update = now + UPDATE;
        }
        if ready && now >= retry {
            let opening = reader.is_none();
            if opening {
                reader = perf::FrameReader::open(app);
            }
            if let Some(wire) = &mut reader {
                // The first interval may have started before this application
                // was verified. Subsequent requests consume exactly one reply.
                let interval = wire.interval_ns();
                if !interval.is_some_and(|ns| opening || frames.push(Instant::now(), ns)) {
                    frames.history.clear();
                    reader = None;
                    retry = Instant::now() + SECOND;
                    continue;
                }
            } else {
                retry = Instant::now() + SECOND * 5;
            }
        }
        if reader.is_some() {
            match rx.try_recv() {
                Ok(new) => sample = new,
                Err(crossbeam_channel::TryRecvError::Disconnected) => return,
                Err(crossbeam_channel::TryRecvError::Empty) => {}
            }
        } else if ready {
            match rx.recv_deadline(retry) {
                Ok(new) => sample = new,
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return,
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            }
        } else if let Ok(new) = rx.recv() {
            sample = new;
        } else {
            return;
        }
    }
}

#[derive(Default)]
pub(super) struct Sampling {
    worker: Option<Worker>,
    retiring: Option<thread::JoinHandle<()>>,
    report: Report,
    displayed: HudSample,
}

impl Sampling {
    pub(super) fn retire(&mut self) {
        if let Some(worker) = self.worker.take() {
            drop(worker.stop);
            self.retiring = Some(worker.handle);
        }
        self.report = Report::default();
    }

    fn update(&mut self, desired: Option<Source>, runtime: &std::path::Path) {
        if self.worker.as_ref().is_some_and(|w| w.source != desired || w.handle.is_finished()) {
            self.retire();
        }
        if self.worker.is_none() {
            if self.retiring.as_ref().is_some_and(|thread| !thread.is_finished()) {
                return;
            }
            self.retiring = None;
            let mailbox = Mailbox::default();
            let (stop, receiver) = bounded(1);
            let source = desired.clone();
            let out = mailbox.clone();
            let runtime = runtime.to_owned();
            let Ok(handle) = thread::Builder::new()
                .name("hud-observe".into())
                .spawn(move || observe(source, runtime, out, receiver))
            else {
                return;
            };
            self.worker = Some(Worker { source: desired, mailbox, stop, handle });
        }
        if let Some(worker) = &self.worker {
            if let Ok(mut slot) = worker.mailbox.try_lock() {
                if let Some(report) = slot.take() {
                    self.report = report;
                }
            }
        }
    }
}

// During a layer-only handoff, the prior verified base remains on screen.
// Never start observing an unconfirmed candidate, even in the Present phase.
fn observation_base<'a>(focus: &'a Focus, prior: Option<&focus::Target>) -> Option<&'a focus::Target> {
    let base = &focus.current.as_ref()?.base;
    if focus.confirmed || (prior == Some(base) && &focus.target.as_ref()?.base == base) {
        Some(base)
    } else {
        None
    }
}

fn frame_app_matches(base: &focus::Target, app: u32) -> bool {
    app != 0 && app == base.app_id && match base.role {
        Some(role) => role.is_builtin_app() && role.app_id() == app,
        None => !Role::reserved_app_id(app),
    }
}

impl Core {
    fn hud_sampling_allowed(&self) -> bool {
        self.hud_enabled()
            && self.monitor.seat.accepts_input()
            && !self.control.idle.input_blocked()
            && !self.control.idle.sleep_in_progress(Instant::now())
            && self.control.leaving.is_none()
            && !self.done
    }

    fn hud_source(&self) -> Option<Source> {
        let prior = self.monitor.hud_sampling.worker.as_ref()
            .and_then(|w| w.source.as_ref());
        let base = observation_base(&self.focus, prior.map(|s| &s.base))?;
        if !scene::owns_target(&self.ui, &self.tasks, base, &self.tasks.windows) {
            return None;
        }
        let window = self.tasks.windows.iter().find(|w| w.window == base.window)?;
        if !window.pid_verified || window.pid == 0 || window.overlay {
            return None;
        }
        let client_epoch = match base.role {
            Some(role) if role.is_builtin_app() => Some(self.ui.epoch(role)?),
            Some(_) => return None,
            None => None,
        };
        let count_process = match base.role {
            // Shared hosts cannot apportion CPU or GPU counters to a draft.
            Some(role) => matches!(
                role.instance_policy(),
                InstancePolicy::Home | InstancePolicy::Singleton
            ),
            None => {
                let census = if self.tasks.steam_games.contains(&base.task) {
                    self.tasks.steam_census_current
                } else {
                    !self.tasks.local_census_lost
                };
                census && base.task != "steam"
                    && !self.tasks.nested.contains_key(&base.task)
                    && self.tasks.owner(window) == Some(base.task.as_str())
            }
        };
        let source = Source {
            base: base.clone(),
            client_epoch,
            pid: window.pid,
            start: window.start_time?,
            count_process,
            frames: self.managed && frame_app_matches(base, window.app_id),
        };
        (self.focus.confirmed || prior == Some(&source)).then_some(source)
    }

    pub(super) fn hud_sample(&self) -> HudSample {
        let sampler = &self.monitor.hud_sampling;
        if !self.hud_sampling_allowed()
            || sampler.worker.as_ref().is_none_or(|w| w.source != self.hud_source())
        {
            return HudSample::default();
        }
        sampler.report.fresh(Instant::now())
    }

    // A rapid A -> B -> A or disable -> enable can fit between two 350 ms
    // ticks. Retire the old mailbox at the event boundary in that case.
    pub(super) fn retire_stale_hud(&mut self) {
        let Some(worker) = &self.monitor.hud_sampling.worker else {
            return;
        };
        let changed = worker.source.as_ref().is_some_and(|source| {
            observation_base(&self.focus, Some(&source.base)) != Some(&source.base)
                || source.base.role.is_some_and(|role| self.ui.epoch(role) != source.client_epoch)
        });
        if changed || !self.hud_sampling_allowed() {
            self.monitor.hud_sampling.retire();
        }
    }

    pub(super) fn hud_sampling_tick(&mut self) -> Result<()> {
        let sample = if self.hud_sampling_allowed() {
            let source = self.hud_source();
            self.monitor.hud_sampling.update(source, &self.paths.runtime);
            self.monitor.hud_sampling.report.fresh(Instant::now())
        } else {
            self.monitor.hud_sampling.retire();
            HudSample::default()
        };
        if self.monitor.hud_sampling.displayed != sample {
            self.monitor.hud_sampling.displayed = sample;
            self.sync_hud_host()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordered_frames_need_coverage_and_restart_after_interruptions() {
        let start = Instant::now();
        let mut frames = Frames::default();
        let mut at = start;
        for _ in 0..20 {
            for ms in [22, 8, 20] {
                at += Duration::from_millis(ms);
                frames.push(at, ms * 1_000_000);
            }
        }
        let mut sample = HudSample::default();
        frames.project(at, &mut sample);
        assert_eq!(sample.fps_tenths, Some(600));
        assert_eq!(sample.frame_us, Some(16_667));
        assert_eq!(&sample.intervals_us[..3], &[22_000, 8_000, 20_000]);
        assert_eq!(frames.count(start, at), Some(60));
        assert_eq!(frames.gpu_average(start, at, Some(240_000_000)), Some(4000));
        assert_eq!(frames.gpu_average(start, at, Some(0)), Some(0));
        frames.push(at + Duration::from_secs(1), 16_667_000);
        let mut next = HudSample::default();
        frames.project(at + Duration::from_secs(1), &mut next);
        assert_eq!(next, HudSample::default());
        assert_eq!(frames.gpu_average(start, at, Some(240_000_000)), None);
    }

    #[test]
    fn sparse_or_repeated_feedback_cannot_become_fps_or_per_frame_gpu_work() {
        for step in [1, 75] {
            let start = Instant::now();
            let mut frames = Frames::default();
            for i in 1..=60 {
                frames.push(start + Duration::from_millis(i * step), 16_667_000);
            }
            let end = start + Duration::from_millis(60 * step);
            let mut sample = HudSample::default();
            frames.project(end, &mut sample);
            assert_eq!(sample, HudSample::default());
            assert_eq!(frames.gpu_average(start, end, Some(20_000)), None);
        }
    }

    #[test]
    fn only_a_confirmed_base_can_start_and_layers_do_not_replace_it() {
        let mut focus = Focus::default();
        let home = focus::Target::ui(Role::Home, 41, "home".into());
        let scene = focus::Scene { base: home.clone(), layer: None };
        focus.request(scene.clone());
        assert_eq!(observation_base(&focus, None), None);
        focus.current = Some(scene.clone());
        focus.target = None;
        focus.confirmed = true;
        assert_eq!(observation_base(&focus, None), Some(&home));
        for layer in [
            focus::Layer::new(Role::Switcher, 42, false),
            focus::Layer::new(Role::Shell, 43, false),
            focus::Layer::keyboard(43),
        ] {
            focus.request(focus::Scene { layer: Some(layer), ..scene.clone() });
            assert_eq!(observation_base(&focus, Some(&home)), Some(&home));
            assert_eq!(observation_base(&focus, None), None);
        }
        focus.request(focus::Scene {
            base: focus::Target::ui(Role::Files, 55, "files".into()),
            layer: None,
        });
        assert_eq!(observation_base(&focus, Some(&home)), None);
        focus.target = None;
        assert_eq!(observation_base(&focus, Some(&home)), None);
    }

    #[test]
    fn an_app_id_alone_cannot_turn_a_layer_into_a_frame_source() {
        let home = focus::Target::ui(Role::Home, 41, "home".into());
        assert!(frame_app_matches(&home, Role::Home.app_id()));
        assert!(!frame_app_matches(&home, 0));
        assert!(!frame_app_matches(&home, Role::Files.app_id()));
        let mut game = focus::Target {
            task: "game".into(), role: None, window: 52, app_id: 150,
        };
        assert!(frame_app_matches(&game, 150));
        for app in [Role::Shell, Role::Switcher, Role::Bottom, Role::Home] {
            game.app_id = app.app_id();
            assert!(!frame_app_matches(&game, app.app_id()));
        }
        let shell = focus::Target::ui(Role::Shell, 42, "shell".into());
        assert!(!frame_app_matches(&shell, Role::Shell.app_id()));
    }

    #[test]
    fn retirement_wakes_the_worker_and_discards_even_a_late_publication() {
        let (stop, receiver) = bounded(1);
        let mailbox = Mailbox::default();
        let late = mailbox.clone();
        let handle = thread::spawn(move || {
            assert_eq!(
                receiver.recv_timeout(SECOND),
                Err(crossbeam_channel::RecvTimeoutError::Disconnected)
            );
            let mut report = Report::default();
            report.data.fps_tenths = Some(600);
            *late.lock().unwrap() = Some(report);
        });
        let mut sampling = Sampling {
            worker: Some(Worker { source: None, mailbox, stop, handle }),
            ..Default::default()
        };
        sampling.report.data.battery_percent = Some(80);
        sampling.retire();
        sampling.retiring.take().unwrap().join().unwrap();
        assert!(sampling.worker.is_none());
        assert_eq!(sampling.report.data, HudSample::default());
    }

    #[test]
    fn missing_edges_of_a_counter_window_exclude_per_frame_gpu_work() {
        let start = Instant::now();
        let mut frames = Frames::default();
        for i in 7..=100 {
            frames.push(start + Duration::from_millis(i * 10), 10_000_000);
        }
        assert_eq!(frames.gpu_average(start, start + SECOND, Some(1000)), None);
        let first = start + Duration::from_millis(60);
        assert_eq!(frames.count(first, start + SECOND), Some(94));
        assert_eq!(frames.count(first, start + Duration::from_millis(1050)), None);
    }

    #[test]
    fn a_missing_frame_endpoint_does_not_delay_shutdown_or_suppress_other_metrics() {
        let mailbox = Mailbox::default();
        let (stop, control) = bounded(1);
        let (tx, rx) = bounded(1);
        let at = Instant::now();
        tx.send(Measurements {
            verified: Some(at),
            process: Some((at - SECOND, at)),
            counters: perf::CounterDelta { cpu_percent: Some(0), ..Default::default() },
            ..Default::default()
        }).unwrap();
        // Disconnect during the five-second retry window. A null ID never
        // attempts to open the user's compositor.
        drop(tx);
        feedback(0, &mailbox, &control, rx);
        drop(stop);
        let sample = mailbox.lock().unwrap().take().unwrap().fresh(at);
        assert_eq!(sample.cpu_percent, Some(0));
        assert_eq!(sample.fps_tenths, None);
    }

    #[test]
    fn a_stalled_process_probe_revokes_feedback_without_losing_device_readings() {
        let at = Instant::now();
        let mut frames = Frames::default();
        let mut metrics = Measurements {
            verified: Some(at),
            power: Some((at, wdeck_device::PowerState {
                battery_percent: Some(52), ..Default::default()
            })),
            ..Default::default()
        };
        let now = at + Duration::from_secs(3);
        for i in 1..=60 {
            frames.push(now - SECOND + Duration::from_millis(i * 16), 16_000_000);
        }
        assert!(!metrics.current(now));
        let stale = metrics.report(&frames, now).fresh(now);
        assert_eq!(stale.fps_tenths, None);
        assert_eq!(stale.battery_percent, Some(52));
        metrics.verified = Some(now);
        assert!(metrics.current(now));
        assert_eq!(metrics.report(&frames, now).fresh(now).fps_tenths, Some(625));
    }

    #[test]
    fn history_and_expiry_are_bounded_independently() {
        let mut frames = Frames::default();
        let start = Instant::now();
        for i in 1..=1000 {
            frames.push(start + Duration::from_millis(i * 10), 10_000_000);
        }
        assert!(frames.history.len() <= HISTORY);
        let at = start + Duration::from_secs(10);
        let mut last = Report {
            device: Some(at),
            process: Some(at),
            frame: Some(at),
            data: HudSample {
                cpu_percent: Some(0),
                gpu_percent: Some(3),
                gpu_frame_us: Some(0),
                battery_percent: Some(0),
                temperature_tenths_c: None,
                ..Default::default()
            },
        };
        frames.project(at, &mut last.data);
        assert_eq!(last.data.intervals_us.len(), HudSample::MAX_INTERVALS);
        let stale = last.fresh(at + Duration::from_millis(751));
        assert_eq!(stale.gpu_frame_us, None);
        assert_eq!(stale.gpu_percent, Some(3));
        assert_eq!(stale.cpu_percent, Some(0));
        assert!(stale.intervals_us.is_empty());
        let device = last.fresh(at + Duration::from_secs(3));
        assert_eq!(device.cpu_percent, None);
        assert_eq!(device.battery_percent, Some(0));
        assert_eq!(last.fresh(at + Duration::from_secs(6)), HudSample::default());
    }
}
