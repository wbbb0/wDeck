//! Passive observation of the verified base, independent of the layers
//! showing the numbers. Only the existing Session tick publishes to the UI.
use super::*;
use std::sync::{Arc, Mutex};

const FRAME_AGE: Duration = Duration::from_millis(750);
const PROCESS_AGE: Duration = Duration::from_millis(2500);
const DEVICE_AGE: Duration = Duration::from_secs(5);
const HISTORY: usize = 512;
const MIN_FRAMES: usize = 6;
const MIN_FRAME_NS: u64 = 1_000_000;
const MAX_FRAME_NS: u64 = 200_000_000;
const UPDATE: Duration = Duration::from_millis(300);
const SECOND: Duration = Duration::from_secs(1);

// Include only the displayed template. Dock, ordering and inactive edits
// never change the readers or invalidate a continuous interval history.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Demand {
    fps: bool,
    time: bool,
    curve: bool,
    cpu: bool,
    queue: bool,
    gpu: bool,
    gpu_frame: bool,
    temperature: bool,
    battery: bool,
    cpu_temperature: bool,
    gpu_temperature: bool,
}

impl Demand {
    fn from_config(config: &HudConfig) -> Self {
        let mut want = Self::default();
        if !config.enabled {
            return want;
        }
        let layout = config.layout;
        for item in config.items(layout).iter().take(layout.capacity()) {
            match item {
                HudItem::Fps => want.fps = true,
                HudItem::FrameTime => want.time = true,
                HudItem::Gpu => want.gpu = true,
                HudItem::GpuFrame => want.gpu_frame = true,
                HudItem::Cpu => want.cpu = true,
                HudItem::Queue => want.queue = true,
                HudItem::Temperature => want.temperature = true,
                HudItem::Battery => want.battery = true,
                HudItem::CpuTemperature => want.cpu_temperature = true,
                HudItem::GpuTemperature => want.gpu_temperature = true,
            }
        }
        want.curve = layout == HudLayout::Vertical && want.frame_metrics();
        want
    }

    fn frame_metrics(self) -> bool {
        self.fps || self.time || self.gpu_frame
    }

    fn application(self) -> bool {
        self.frame_metrics() || self.cpu || self.queue || self.gpu
    }

    fn power(self) -> bool {
        self.temperature || self.battery
    }

    fn device(self) -> bool {
        self.power() || self.cpu_temperature || self.gpu_temperature
    }

    fn readers(self, process: bool, feedback: bool) -> (bool, perf::CounterSelection) {
        let work = self.gpu_frame && process && feedback;
        let frames = feedback && (self.fps || self.time || work);
        let counters = perf::CounterSelection {
            cpu: process && self.cpu,
            queue: process && self.queue,
            gpu: process && (self.gpu || work),
        };
        (frames, counters)
    }
}

// Both duration rows use one decimal millisecond. Quantize once before
// comparing snapshots or queuing IPC. Keep raw intervals for the graph.
fn display_us(us: u32) -> u32 {
    (us.saturating_add(50) / 100) * 100
}

#[derive(Default)]
struct Frames {
    history: VecDeque<(Instant, u64)>,
}

impl Frames {
    fn push(&mut self, at: Instant, ns: u64) -> bool {
        // A reply can be early after a late one. Only reject a sustained
        // burst faster than the shortest supported presentation interval.
        if !(MIN_FRAME_NS..=MAX_FRAME_NS).contains(&ns)
            || (self.history.len() >= MIN_FRAMES
                && at.saturating_duration_since(self.history[self.history.len() - MIN_FRAMES].0)
                    < Duration::from_nanos(MIN_FRAME_NS * MIN_FRAMES as u64))
        {
            self.history.clear();
            return false;
        }
        // Break the curve across a pause even when the socket is healthy.
        if self.history.back().is_some_and(|&(previous, _)| {
            at.saturating_duration_since(previous) > Duration::from_nanos(MAX_FRAME_NS)
        }) {
            self.history.clear();
        }
        if self.history.len() == HISTORY {
            self.history.pop_front();
        }
        self.history.push_back((at, ns));
        true
    }

    fn span(&self, start: Instant, end: Instant, counter_window: bool) -> Option<(u64, u64)> {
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
        // GPU work belongs to a fixed counter window and needs both edges.
        // Rolling FPS only needs aggregate coverage: delivery jitter at a
        // window boundary need not match a single presentation interval.
        if counter_window {
            let (head, head_ns) = first?;
            let (tail, tail_ns) = last?;
            if head.duration_since(start) > Duration::from_nanos(head_ns + 3_000_000)
                || end.duration_since(tail) > Duration::from_nanos(tail_ns + 3_000_000)
            {
                return None;
            }
        }
        let expected = elapsed.as_nanos() as u64;
        (count >= MIN_FRAMES as u64 && total.abs_diff(expected) <= expected / 10)
            .then_some((count, total))
    }

    fn count(&self, start: Instant, end: Instant) -> Option<u64> {
        self.span(start, end, true).map(|(count, _)| count)
    }

    fn gpu_average(&self, start: Instant, end: Instant, work: Option<u64>) -> Option<u32> {
        let divisor = self.count(start, end)? * 1000;
        u32::try_from(work?.checked_add(divisor / 2)? / divisor).ok()
    }

    fn project(&self, now: Instant, data: &mut HudSample, curve: bool) {
        let Some(&(end, _)) = self.history.back() else {
            return;
        };
        let Some(&(first, duration)) = self.history.front() else {
            return;
        };
        if now.saturating_duration_since(end) > FRAME_AGE {
            return;
        }
        let start = first
            .checked_sub(Duration::from_nanos(duration))
            .unwrap_or(first);
        let start = start.max(end.checked_sub(SECOND).unwrap_or(start));
        let Some((count, total)) = self.span(start, end, false) else {
            return;
        };
        data.fps_tenths = Some(((10_000_000_000 * count + total / 2) / total) as u32);
        data.frame_us = Some(((total + count * 500) / (count * 1000)) as u32);
        if !curve {
            return;
        }
        let visible = (count as usize).min(HudSample::MAX_INTERVALS);
        data.intervals_us.extend(
            self.history
                .iter()
                .skip(self.history.len() - visible)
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
            result.cpu_temperature_tenths_c = None;
            result.gpu_temperature_tenths_c = None;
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
    counters: perf::CounterSelection,
    frames: bool,
}

#[derive(Clone)]
struct DeviceReading {
    at: Instant,
    power: wdeck_device::PowerState,
    chips: wdeck_device::ChipTemperatures,
}

#[derive(Default)]
struct Measurements {
    device: Option<DeviceReading>,
    verified: Option<Instant>,
    process: Option<(Instant, Instant)>,
    counters: perf::CounterDelta,
}

impl Measurements {
    fn current(&self, now: Instant) -> bool {
        self.verified
            .is_some_and(|at| now.saturating_duration_since(at) <= PROCESS_AGE)
    }

    fn read(&mut self, source: &Source, previous: &mut Option<(Instant, perf::Reading)>) {
        let before = Instant::now();
        if !source.counters.any() {
            if perf::Reading::matches(source.pid, source.start) {
                self.verified = Some(before);
            }
            return;
        }
        let Some((now, mut reading)) =
            perf::Reading::read(source.pid, source.start, source.counters)
        else {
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

    fn report(&self, frames: &Frames, now: Instant, demand: Demand) -> Report {
        let mut data = HudSample::default();
        let device = self.device.as_ref().map(|reading| {
            if demand.temperature {
                data.temperature_tenths_c = reading.power.temperature_tenths_c;
            }
            if demand.battery {
                data.battery_percent = reading.power.battery_percent;
            }
            if demand.cpu_temperature {
                data.cpu_temperature_tenths_c = reading.chips.cpu_tenths_c;
            }
            if demand.gpu_temperature {
                data.gpu_temperature_tenths_c = reading.chips.gpu_tenths_c;
            }
            reading.at
        });
        if self.current(now) {
            if demand.cpu {
                data.cpu_percent = self.counters.cpu_percent;
            }
            if demand.queue {
                data.queue_ms_per_sec = self.counters.queue_ms_per_sec;
            }
            if demand.gpu {
                data.gpu_percent = self.counters.gpu_percent;
            }
            frames.project(now, &mut data, demand.curve);
            if demand.gpu_frame && data.frame_us.is_some() {
                if let Some((start, end)) = self.process {
                    data.gpu_frame_us = frames
                        .gpu_average(start, end, self.counters.gpu_ns)
                        .map(display_us);
                }
            }
            // The graph requires both time and FPS as proof of coverage.
            if !demand.fps && !demand.curve {
                data.fps_tenths = None;
            }
            data.frame_us = data
                .frame_us
                .filter(|_| demand.time || demand.curve)
                .map(display_us);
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
    demand: Demand,
    source: Option<Source>,
    mailbox: Mailbox,
    stop: Sender<()>,
    handle: thread::JoinHandle<()>,
}

fn counters(
    demand: Demand,
    source: Option<&Source>,
    runtime: &std::path::Path,
    stop: &Receiver<()>,
    mut publish: impl FnMut(Measurements) -> bool,
) {
    let mut previous = None;
    let mut device: Option<DeviceReading> = None;
    while matches!(stop.try_recv(), Err(crossbeam_channel::TryRecvError::Empty)) {
        let now = Instant::now();
        let mut measurements = Measurements::default();
        // The external display helper owns this journal. Keep only a cheap
        // restoration check while dark, with no frame or counter baseline.
        if idle::developer_dark(runtime) {
            previous = None;
            device = None;
        } else {
            if demand.device()
                && device
                    .as_ref()
                    .is_none_or(|reading| now.duration_since(reading.at) >= SECOND * 2)
            {
                device = Some(DeviceReading {
                    at: now,
                    power: if demand.power() {
                        wdeck_device::power_state()
                    } else {
                        Default::default()
                    },
                    chips: wdeck_device::chip_temperatures(
                        demand.cpu_temperature,
                        demand.gpu_temperature,
                    ),
                });
            }
            measurements.device.clone_from(&device);
            if let Some(source) = source {
                measurements.read(source, &mut previous);
            }
        }
        let delay = if source.is_none() && device.is_some() {
            SECOND * 2
        } else {
            SECOND
        };
        if !publish(measurements)
            || stop.recv_deadline(now + delay) != Err(crossbeam_channel::RecvTimeoutError::Timeout)
        {
            return;
        }
    }
}

fn observe(
    demand: Demand,
    source: Option<Source>,
    runtime: PathBuf,
    mailbox: Mailbox,
    stop: Receiver<()>,
) {
    let Some(source) = source.as_ref().filter(|s| s.frames) else {
        let frames = Frames::default();
        counters(demand, source.as_ref(), &runtime, &stop, |sample| {
            *mailbox.lock().unwrap() = Some(sample.report(&frames, Instant::now(), demand));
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
                counters(demand, Some(source), &runtime, control, |sample| {
                    tx.send(sample).is_ok()
                });
            });
        if probes.is_ok() {
            feedback(demand, source.base.app_id, &mailbox, &stop, rx);
        }
    });
}

fn feedback(
    demand: Demand,
    app: u32,
    mailbox: &Mailbox,
    stop: &Receiver<()>,
    rx: Receiver<Measurements>,
) {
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
            let report = sample.report(&frames, now, demand);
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
    displayed: Option<HudSample>,
}

impl Sampling {
    pub(super) fn retire(&mut self) {
        if let Some(worker) = self.worker.take() {
            self.displayed = None;
            drop(worker.stop);
            self.retiring = Some(worker.handle);
        }
        self.report = Report::default();
    }

    fn role(
        &self,
        focus: &Focus,
        visible: Option<Role>,
        window: impl Fn(Role) -> Option<u32>,
    ) -> Option<Role> {
        visible.or_else(|| {
            // Before presentation the overlay still belongs to the committed
            // scene. Focus::commands may already point focus.overlay at the
            // candidate, so check the old layer against its live binding.
            if focus.confirmed
                || focus.displayed_scene().is_some()
                || self.worker.as_ref()?.handle.is_finished()
            {
                return None;
            }
            let current = focus.current.as_ref()?;
            if current.base != focus.target.as_ref()?.base {
                return None;
            }
            let layer = current.layer.as_ref()?;
            let role = layer.host();
            (window(role) == Some(layer.window)).then_some(role)
        })
    }

    fn update(
        &mut self,
        demand: Demand,
        desired: Option<Source>,
        runtime: &std::path::Path,
        confirmed: bool,
    ) {
        if self
            .worker
            .as_ref()
            .is_some_and(|w| w.demand != demand || w.source != desired || w.handle.is_finished())
        {
            self.retire();
        }
        if desired.is_none() && !demand.device() {
            return;
        }
        if self.worker.is_none() {
            // An in-flight handoff may keep consuming the same mailbox, but
            // cannot start a new reader (including a device-only fallback).
            if !confirmed
                || self
                    .retiring
                    .as_ref()
                    .is_some_and(|thread| !thread.is_finished())
            {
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
                .spawn(move || observe(demand, source, runtime, out, receiver))
            else {
                return;
            };
            self.worker = Some(Worker {
                demand,
                source: desired,
                mailbox,
                stop,
                handle,
            });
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
fn observation_base<'a>(
    focus: &'a Focus,
    prior: Option<&focus::Target>,
) -> Option<&'a focus::Target> {
    let base = &focus.current.as_ref()?.base;
    if focus.confirmed || (prior == Some(base) && &focus.target.as_ref()?.base == base) {
        Some(base)
    } else {
        None
    }
}

fn frame_app_matches(base: &focus::Target, app: u32) -> bool {
    app != 0
        && app == base.app_id
        && match base.role {
            Some(role) => role.is_builtin_app() && role.app_id() == app,
            None => !Role::reserved_app_id(app),
        }
}

// Gamescope's application-interval reply is keyed by AppID. The current
// Shell/Switcher surface can borrow STEAM_GAME from the base without being
// a second application. Only the registered layer may share that ID.
fn builtin_frame_feed(
    base: &focus::Target,
    host: Option<Role>,
    windows: &[platform::WindowInfo],
    verified: impl Fn(Role, &platform::WindowInfo) -> bool,
) -> bool {
    let Some(role) = host.filter(|role| role.is_layer()) else {
        return false;
    };
    let mut found = false;
    for window in windows
        .iter()
        .filter(|w| w.mapped && w.window != base.window)
    {
        if window.overlay && verified(role, window) {
            if found || (window.app_id != base.app_id && window.app_id != role.app_id()) {
                return false;
            }
            found = true;
        } else if window.app_id == base.app_id {
            return false;
        }
    }
    found
}

impl Core {
    fn hud_sampling_role(&self) -> Option<Role> {
        if !self.hud_enabled()
            || !self.monitor.seat.accepts_input()
            || self.control.idle.input_blocked()
            || self.control.idle.sleep_in_progress(Instant::now())
            || self.control.leaving.is_some()
            || self.done
        {
            return None;
        }
        self.monitor
            .hud_sampling
            .role(&self.focus, self.overlay_role(), |role| {
                self.ui.window(role)
            })
    }

    fn hud_source(&self, demand: Demand, host: Role) -> Option<Source> {
        if !demand.application() {
            return None;
        }
        let prior = self
            .monitor
            .hud_sampling
            .worker
            .as_ref()
            .and_then(|w| w.source.as_ref());
        let base = observation_base(&self.focus, prior.map(|s| &s.base))?;
        if !scene::owns_target(&self.ui, &self.tasks, base, &self.tasks.windows) {
            return None;
        }
        let window = self
            .tasks
            .windows
            .iter()
            .find(|w| w.window == base.window)?;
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
                census
                    && base.task != "steam"
                    && !self.tasks.nested.contains_key(&base.task)
                    && self.tasks.owner(window) == Some(base.task.as_str())
            }
        };
        let feedback = demand.frame_metrics()
            && self.managed
            && frame_app_matches(base, window.app_id)
            && (base.role.is_none()
                || builtin_frame_feed(
                    base,
                    Some(host),
                    &self.tasks.windows,
                    // Check the live client binding (XID, verified PID and start ticks).
                    |role, w| self.ui.verified(role, w),
                ));
        let (frames, counters) = demand.readers(count_process, feedback);
        if !frames && !counters.any() {
            return None;
        }
        let source = Source {
            base: base.clone(),
            client_epoch,
            pid: window.pid,
            start: window.start_time?,
            counters,
            frames,
        };
        (self.focus.confirmed || prior == Some(&source)).then_some(source)
    }

    pub(super) fn hud_sample(&self) -> HudSample {
        let sampler = &self.monitor.hud_sampling;
        let demand = Demand::from_config(&self.control.hud);
        let Some(host) = self.hud_sampling_role() else {
            return HudSample::default();
        };
        if sampler
            .worker
            .as_ref()
            .is_none_or(|w| w.demand != demand || w.source != self.hud_source(demand, host))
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
                || source
                    .base
                    .role
                    .is_some_and(|role| self.ui.epoch(role) != source.client_epoch)
        });
        if changed
            || self.hud_sampling_role().is_none()
            || worker.demand != Demand::from_config(&self.control.hud)
        {
            self.monitor.hud_sampling.retire();
        }
    }

    pub(super) fn hud_sampling_tick(&mut self) -> Result<()> {
        if !self.hud_enabled() && self.monitor.hud_sampling.worker.is_none() {
            return Ok(());
        }
        let sample = if let Some(host) = self.hud_sampling_role() {
            let demand = Demand::from_config(&self.control.hud);
            let source = self.hud_source(demand, host);
            self.monitor.hud_sampling.update(
                demand,
                source,
                &self.paths.runtime,
                self.focus.confirmed,
            );
            self.monitor.hud_sampling.report.fresh(Instant::now())
        } else {
            self.monitor.hud_sampling.retire();
            HudSample::default()
        };
        if self.monitor.hud_sampling.displayed.as_ref() != Some(&sample) {
            self.monitor.hud_sampling.displayed = Some(sample);
            self.sync_hud_host()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selection(layout: HudLayout, items: &[HudItem]) -> Demand {
        let mut config = HudConfig {
            enabled: true,
            layout,
            ..HudConfig::default()
        };
        *config.items_mut(layout) = items.to_vec();
        Demand::from_config(&config)
    }

    #[test]
    fn only_active_visible_items_can_request_readers() {
        use HudItem::*;
        for layout in HudLayout::ALL {
            for item in [CpuTemperature, GpuTemperature, Temperature] {
                let thermal = selection(layout, &[item]);
                assert!(thermal.device());
                assert!(!thermal.application());
                assert_eq!(thermal.power(), item == Temperature);
                assert_eq!(thermal.cpu_temperature, item == CpuTemperature);
                assert_eq!(thermal.gpu_temperature, item == GpuTemperature);
                assert_eq!(
                    thermal.readers(true, true),
                    (false, perf::CounterSelection::default())
                );
            }
            let battery = selection(layout, &[Battery]);
            assert!(battery.power());
            assert!(!battery.application());
            assert!(!battery.curve);
            assert_eq!(
                battery.readers(true, true),
                (false, perf::CounterSelection::default())
            );
            let cpu = selection(layout, &[Cpu]);
            let (frames, counters) = cpu.readers(true, true);
            assert!(!frames && counters.cpu && !counters.gpu && !counters.queue);
            assert!(!cpu.power());
            let (_, counters) = selection(layout, &[Queue]).readers(true, true);
            assert!(counters.queue && !counters.gpu);
            let (frames, counters) = selection(layout, &[Gpu]).readers(true, true);
            assert!(!frames && counters.gpu && !counters.cpu && !counters.queue);
            let fps = selection(layout, &[Fps]);
            assert_eq!(
                fps.readers(false, true),
                (true, perf::CounterSelection::default())
            );
            assert_eq!(fps.curve, layout == HudLayout::Vertical);
            let work = selection(layout, &[GpuFrame]);
            let (frames, counters) = work.readers(true, true);
            assert!(frames && counters.gpu && !counters.cpu);
            assert_eq!(
                work.readers(false, true),
                (false, perf::CounterSelection::default())
            );
            assert_eq!(
                work.readers(true, false),
                (false, perf::CounterSelection::default())
            );
        }
        let mut config = HudConfig {
            enabled: true,
            horizontal: vec![Battery, Temperature, Cpu, Queue, Fps],
            ..Default::default()
        };
        let demand = Demand::from_config(&config);
        assert!(!demand.fps);
        config.vertical = vec![GpuFrame];
        config.horizontal.swap(0, 1);
        assert_eq!(Demand::from_config(&config), demand);
        config.enabled = false;
        assert_eq!(Demand::from_config(&config), Demand::default());
    }

    #[test]
    fn hidden_readings_and_sub_display_changes_do_not_publish_updates() {
        use HudItem::*;
        let at = Instant::now();
        let now = at + SECOND;
        let mut frames = Frames::default();
        for i in 1..=60 {
            frames.push(at + Duration::from_micros(i * 16_666), 16_666_000);
        }
        let mut sample = Measurements {
            verified: Some(now),
            process: Some((at, now)),
            counters: perf::CounterDelta {
                gpu_ns: Some(450_000_000),
                gpu_percent: Some(45),
                cpu_percent: Some(17),
                queue_ms_per_sec: Some(5),
            },
            device: Some(DeviceReading {
                at: now,
                power: wdeck_device::PowerState {
                    battery_percent: Some(0),
                    temperature_tenths_c: Some(385),
                    ..Default::default()
                },
                chips: wdeck_device::ChipTemperatures {
                    cpu_tenths_c: Some(602),
                    gpu_tenths_c: Some(589),
                },
            }),
        };
        let fps = selection(HudLayout::Horizontal, &[Fps]);
        let first = sample.report(&frames, now, fps).data;
        assert_eq!(
            first,
            HudSample {
                fps_tenths: Some(600),
                ..Default::default()
            }
        );
        let mut settings = HudConfig {
            enabled: true,
            ..Default::default()
        };
        let default = Demand::from_config(&settings);
        let before = sample.report(&frames, now, default).data;
        assert!(before.intervals_us.is_empty());
        assert_eq!(before.frame_us, None);
        assert_eq!(before.gpu_frame_us, None);
        settings.layout = HudLayout::Vertical;
        let live = Demand::from_config(&settings);
        assert_ne!(live, default);
        let curve = sample.report(&frames, now, live).data;
        assert_eq!(curve.intervals_us, vec![16_666; 60]);
        assert_eq!(curve.frame_us, Some(16_700));
        assert_eq!(curve.gpu_frame_us, Some(7500));
        let compact = selection(HudLayout::Compact, &[GpuFrame, FrameTime]);
        let before = sample.report(&frames, now, compact).data;
        assert!(before.intervals_us.is_empty());
        sample.counters.gpu_ns = Some(451_000_000);
        assert_eq!(sample.report(&frames, now, compact).data, before);
        sample.counters.gpu_ns = Some(455_000_000);
        assert_ne!(sample.report(&frames, now, compact).data, before);
        let battery = selection(HudLayout::Vertical, &[Battery]);
        assert_eq!(
            sample.report(&frames, now, battery).data,
            HudSample {
                battery_percent: Some(0),
                ..Default::default()
            }
        );
        for (item, expected) in [
            (Temperature, (Some(385), None, None)),
            (CpuTemperature, (None, Some(602), None)),
            (GpuTemperature, (None, None, Some(589))),
        ] {
            let report = sample.report(&frames, now, selection(HudLayout::Compact, &[item]));
            assert_eq!(
                report.fresh(now + DEVICE_AGE),
                HudSample {
                    temperature_tenths_c: expected.0,
                    cpu_temperature_tenths_c: expected.1,
                    gpu_temperature_tenths_c: expected.2,
                    ..Default::default()
                }
            );
            assert_eq!(
                report.fresh(now + DEVICE_AGE + SECOND),
                HudSample::default()
            );
        }
    }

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
        frames.project(at, &mut sample, true);
        assert_eq!(sample.fps_tenths, Some(600));
        assert_eq!(sample.frame_us, Some(16_667));
        assert_eq!(&sample.intervals_us[..3], &[22_000, 8_000, 20_000]);
        assert_eq!(frames.count(start, at), Some(60));
        assert_eq!(frames.gpu_average(start, at, Some(240_000_000)), Some(4000));
        assert_eq!(frames.gpu_average(start, at, Some(0)), Some(0));
        frames.push(at + Duration::from_secs(1), 16_667_000);
        let mut next = HudSample::default();
        frames.project(at + Duration::from_secs(1), &mut next, true);
        assert_eq!(next, HudSample::default());
        assert_eq!(frames.gpu_average(start, at, Some(240_000_000)), None);
    }

    #[test]
    fn long_and_short_presentations_keep_their_order_despite_delivery_jitter() {
        let start = Instant::now();
        let mut at = start;
        let mut frames = Frames::default();
        for i in 0..60 {
            let (present, read) = match i {
                45 => (24_916, 18_893),
                46 => (8_299, 14_612),
                47 => (16_591, 15_185),
                _ => (16_667, 16_667),
            };
            at += Duration::from_micros(read);
            assert!(frames.push(at, present * 1000));
        }
        let mut sample = HudSample::default();
        frames.project(at, &mut sample, true);
        assert_eq!(sample.fps_tenths, Some(600));
        assert_eq!(&sample.intervals_us[45..48], &[24_916, 8_299, 16_591]);
        assert_eq!(frames.gpu_average(start, at, Some(240_000_000)), Some(4000));
    }

    #[test]
    fn paired_late_and_early_replies_keep_rolling_fps_but_not_incomplete_gpu_windows() {
        for (hz, ns) in [(60, 16_666_667), (120, 8_333_333)] {
            let start = Instant::now();
            let mut at = start;
            let mut frames = Frames::default();
            for i in 0..hz * 3 {
                let gap = if i % 2 == 0 {
                    2 * ns - 100_000
                } else {
                    100_000
                };
                at += Duration::from_nanos(gap);
                assert!(frames.push(at, ns));
                if i >= hz / 2 {
                    let mut sample = HudSample::default();
                    frames.project(at, &mut sample, false);
                    assert_eq!(sample.fps_tenths, Some(hz * 10));
                }
            }
            assert_eq!(frames.gpu_average(start, start + SECOND, Some(1000)), None);
        }
    }

    #[test]
    fn a_pause_starts_a_fresh_curve_without_waiting_for_a_reconnect() {
        let start = Instant::now();
        let mut frames = Frames::default();
        for i in 1..=60 {
            assert!(frames.push(start + Duration::from_millis(i * 10), 10_000_000));
        }
        let resumed = start + Duration::from_millis(820);
        assert!(frames.push(resumed, 20_000_000));
        let mut sample = HudSample::default();
        frames.project(resumed, &mut sample, true);
        assert_eq!(sample, HudSample::default());
        for i in 1..=13 {
            assert!(frames.push(resumed + Duration::from_millis(i * 20), 20_000_000));
        }
        let end = resumed + Duration::from_millis(260);
        frames.project(end, &mut sample, true);
        assert_eq!(sample.fps_tenths, Some(500));
        assert_eq!(sample.intervals_us, vec![20_000; 14]);
        assert_eq!(frames.gpu_average(start, end, Some(1000)), None);
    }

    #[test]
    fn recovered_curve_only_includes_the_covered_fps_window() {
        let mut at = Instant::now();
        let mut frames = Frames::default();
        for _ in 0..20 {
            at += Duration::from_millis(75);
            assert!(frames.push(at, 16_000_000));
        }
        let mut sample = HudSample::default();
        frames.project(at, &mut sample, true);
        assert_eq!(sample, HudSample::default());
        for _ in 0..50 {
            at += Duration::from_millis(20);
            assert!(frames.push(at, 20_000_000));
        }
        frames.project(at, &mut sample, true);
        assert_eq!(sample.fps_tenths, Some(500));
        assert_eq!(sample.intervals_us, vec![20_000; 50]);
    }

    #[test]
    fn immediate_replies_cannot_spin_forever_or_refresh_the_last_sample() {
        let at = Instant::now();
        let mut frames = Frames::default();
        for _ in 0..MIN_FRAMES {
            assert!(frames.push(at, 16_667_000));
        }
        assert!(!frames.push(at, 16_667_000));
        assert!(frames.history.is_empty());
        for ns in [0, MIN_FRAME_NS - 1, MAX_FRAME_NS + 1, u64::MAX] {
            assert!(!frames.push(at, ns));
            assert!(frames.history.is_empty());
        }
    }

    #[test]
    fn sparse_or_repeated_feedback_cannot_become_fps_or_per_frame_gpu_work() {
        for step in [1, 8, 25, 75] {
            let start = Instant::now();
            let mut frames = Frames::default();
            for i in 1..=60 {
                frames.push(start + Duration::from_millis(i * step), 16_667_000);
            }
            let end = start + Duration::from_millis(60 * step);
            let mut sample = HudSample::default();
            frames.project(end, &mut sample, true);
            assert_eq!(sample, HudSample::default());
            assert_eq!(frames.gpu_average(start, end, Some(20_000)), None);
        }
    }

    #[test]
    fn only_a_confirmed_base_can_start_and_layers_do_not_replace_it() {
        let mut focus = Focus::default();
        let home = focus::Target::ui(Role::Home, 41, "home".into());
        let scene = focus::Scene {
            base: home.clone(),
            layer: None,
        };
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
            focus.request(focus::Scene {
                layer: Some(layer),
                ..scene.clone()
            });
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
    fn layer_handoff_ticks_keep_the_verified_feed_and_do_not_start_a_power_reader() {
        let base = focus::Target::ui(Role::Home, 41, "home".into());
        let shell = focus::Layer::new(Role::Shell, 42, true);
        let window = platform::WindowInfo {
            window: shell.window,
            app_id: base.app_id,
            overlay: true,
            ..crate::tasks::tests::window()
        };
        let demand = selection(HudLayout::Vertical, &[HudItem::Fps, HudItem::Battery]);
        let source = Source {
            base: base.clone(),
            client_epoch: Some(11),
            pid: 1,
            start: 7,
            counters: perf::CounterSelection::default(),
            frames: true,
        };
        let mailbox = Mailbox::default();
        let (stop, receiver) = bounded(1);
        let handle = thread::spawn(move || {
            let _ = receiver.recv();
        });
        let mut sampling = Sampling {
            worker: Some(Worker {
                demand,
                source: Some(source.clone()),
                mailbox: mailbox.clone(),
                stop,
                handle,
            }),
            ..Default::default()
        };
        let mut focus = Focus::default();
        focus.current = Some(focus::Scene {
            base: base.clone(),
            layer: Some(shell.clone()),
        });
        focus.confirmed = true;
        let bound = |role| (role == Role::Shell).then_some(shell.window);
        let runtime = std::path::Path::new(".");
        for layer in [
            focus::Layer::new(Role::Shell, shell.window, false),
            focus::Layer::new(Role::Switcher, 43, false),
        ] {
            focus.overlay = Some(shell.clone());
            focus.request(focus::Scene {
                base: base.clone(),
                layer: Some(layer),
            });
            for phase in [focus::Phase::Release, focus::Phase::Compositor] {
                if phase == focus::Phase::Compositor {
                    let _ = focus.commands();
                }
                assert_eq!(focus.phase, phase);
                assert!(focus.displayed_scene().is_none());
                let role = sampling.role(&focus, None, bound);
                assert_eq!(role, Some(Role::Shell));
                assert_eq!(sampling.role(&focus, None, |_| None), None);
                assert_eq!(sampling.role(&focus, None, |_| Some(43)), None);
                let frames =
                    builtin_frame_feed(&base, role, std::slice::from_ref(&window), |role, w| {
                        bound(role) == Some(w.window)
                    });
                assert!(frames);
                let now = Instant::now();
                let mut pending = Report {
                    frame: Some(now),
                    ..Default::default()
                };
                pending.data.fps_tenths = Some(600);
                *mailbox.lock().unwrap() = Some(pending);
                let next = Source {
                    frames,
                    ..source.clone()
                };
                sampling.update(demand, Some(next), runtime, focus.confirmed);
                assert!(Arc::ptr_eq(
                    &sampling.worker.as_ref().unwrap().mailbox,
                    &mailbox
                ));
                assert_eq!(sampling.report.fresh(now).fps_tenths, Some(600));
                assert_eq!(sampling.report.fresh(now + SECOND).fps_tenths, None);
                assert!(sampling.retiring.is_none());
            }
        }
        focus.phase = focus::Phase::Output;
        assert_eq!(sampling.role(&focus, None, bound), None);
        assert_eq!(
            sampling.role(&focus, Some(Role::Switcher), bound),
            Some(Role::Switcher)
        );
        focus.request(focus::Scene {
            base: focus::Target::ui(Role::Files, 44, "files".into()),
            layer: Some(shell.clone()),
        });
        assert_eq!(sampling.role(&focus, None, bound), None);
        sampling.update(demand, None, runtime, focus.confirmed);
        assert!(sampling.worker.is_none());
        assert_eq!(sampling.report.data, HudSample::default());
        sampling.retiring.take().unwrap().join().unwrap();
        focus.request(focus.current.clone().unwrap());
        assert_eq!(sampling.role(&focus, None, bound), None);
        sampling.update(demand, None, runtime, focus.confirmed);
        assert!(sampling.worker.is_none());
    }

    #[test]
    fn an_app_id_alone_cannot_turn_a_layer_into_a_frame_source() {
        let home = focus::Target::ui(Role::Home, 41, "home".into());
        assert!(frame_app_matches(&home, Role::Home.app_id()));
        assert!(!frame_app_matches(&home, 0));
        assert!(!frame_app_matches(&home, Role::Files.app_id()));
        let mut game = focus::Target {
            task: "game".into(),
            role: None,
            window: 52,
            app_id: 150,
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
    fn only_the_current_verified_layer_can_borrow_the_builtin_app_id() {
        let home = focus::Target::ui(Role::Home, 41, "home".into());
        let base = platform::WindowInfo {
            window: home.window,
            app_id: home.app_id,
            ..crate::tasks::tests::window()
        };
        for role in [Role::Shell, Role::Switcher] {
            let host = platform::WindowInfo {
                window: 42,
                pid: 3,
                start_time: Some(2),
                overlay: true,
                ..base.clone()
            };
            // Model the registry entry independently from the window snapshot.
            let verified = |r: Role, w: &platform::WindowInfo| {
                r == role
                    && w.pid_verified
                    && w.window == host.window
                    && w.pid == host.pid
                    && w.start_time == host.start_time
            };
            let allowed = |current, candidate: &platform::WindowInfo| {
                builtin_frame_feed(&home, current, &[base.clone(), candidate.clone()], verified)
            };
            assert!(allowed(Some(role), &host));
            let mut candidate = host.clone();
            candidate.app_id = role.app_id();
            assert!(allowed(Some(role), &candidate));
            assert!(!allowed(None, &candidate));
            assert!(!allowed(None, &host));
            let other = if role == Role::Shell {
                Role::Switcher
            } else {
                Role::Shell
            };
            assert!(!allowed(Some(other), &host));
            for invalid in [
                platform::WindowInfo {
                    overlay: false,
                    ..host.clone()
                },
                platform::WindowInfo {
                    mapped: false,
                    ..host.clone()
                },
                platform::WindowInfo {
                    window: 77,
                    ..host.clone()
                },
                platform::WindowInfo {
                    pid_verified: false,
                    ..host.clone()
                },
                platform::WindowInfo {
                    pid: 4,
                    ..host.clone()
                },
                platform::WindowInfo {
                    start_time: None,
                    ..host.clone()
                },
                platform::WindowInfo {
                    start_time: Some(3),
                    ..host.clone()
                },
                platform::WindowInfo {
                    app_id: 0,
                    ..host.clone()
                },
                platform::WindowInfo {
                    app_id: other.app_id(),
                    ..host.clone()
                },
            ] {
                assert!(!allowed(Some(role), &invalid), "{invalid:?}");
            }
            let windows = std::slice::from_ref(&host);
            assert!(!builtin_frame_feed(&home, Some(role), windows, |_, _| {
                false
            }));
            assert!(!builtin_frame_feed(
                &home,
                Some(Role::Home),
                windows,
                |_, _| true
            ));
        }
    }

    #[test]
    fn an_extra_mapped_candidate_invalidates_the_feed_in_either_order() {
        let base = focus::Target::ui(Role::Files, 30, "files".into());
        let host = platform::WindowInfo {
            app_id: base.app_id,
            overlay: true,
            ..crate::tasks::tests::window()
        };
        let allowed = |windows: &[platform::WindowInfo]| {
            builtin_frame_feed(&base, Some(Role::Shell), windows, |_, w| {
                w.window == host.window
            })
        };
        assert!(!allowed(&[]));
        assert!(!allowed(&[host.clone(), host.clone()]));
        let mut other = platform::WindowInfo {
            window: 91,
            ..host.clone()
        };
        for overlay in [false, true] {
            other.overlay = overlay;
            assert!(!allowed(&[other.clone(), host.clone()]));
            assert!(!allowed(&[host.clone(), other.clone()]));
        }
        other.mapped = false;
        assert!(allowed(&[host.clone(), other.clone()]));
        other.mapped = true;
        other.app_id = Role::Home.app_id();
        assert!(allowed(&[host.clone(), other]));
    }

    #[test]
    fn a_verified_layer_cannot_supply_samples_on_its_own() {
        let demand = selection(HudLayout::Vertical, &[HudItem::Fps, HudItem::FrameTime]);
        let mut frames = Frames::default();
        let start = Instant::now();
        let sample = Measurements {
            verified: Some(start),
            ..Default::default()
        };
        // Repeated host projections over a stationary base receive no feedback.
        for i in 0..35 {
            let now = start + Duration::from_millis(i * 25);
            assert_eq!(
                sample.report(&frames, now, demand).data,
                HudSample::default()
            );
        }
        for i in 1..=120 {
            let now = start + SECOND + Duration::from_nanos(i * 8_333_333);
            assert!(frames.push(now, 8_333_333));
        }
        let now = start + SECOND * 2;
        let live = sample.report(&frames, now, demand);
        assert_eq!(live.data.fps_tenths, Some(1200));
        assert_eq!(
            live.data.intervals_us.len(),
            120.min(HudSample::MAX_INTERVALS)
        );
        assert_eq!(live.fresh(now + SECOND), HudSample::default());
    }

    #[test]
    fn removing_an_active_reader_invalidates_the_mailbox_before_the_next_tick() {
        let demand = selection(HudLayout::Vertical, &[HudItem::FrameTime]);
        let (stop, receiver) = bounded(1);
        let handle = thread::spawn(move || {
            let _ = receiver.recv_timeout(SECOND);
        });
        let mut sampling = Sampling {
            worker: Some(Worker {
                demand,
                source: None,
                mailbox: Mailbox::default(),
                stop,
                handle,
            }),
            displayed: Some(HudSample::default()),
            ..Default::default()
        };
        sampling.report.data.intervals_us = vec![15_900, 17_800];
        sampling.update(Demand::default(), None, std::path::Path::new("."), true);
        assert!(sampling.worker.is_none());
        assert!(sampling.displayed.is_none());
        assert_eq!(sampling.report.data, HudSample::default());
        sampling.retiring.take().unwrap().join().unwrap();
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
            worker: Some(Worker {
                demand: Demand::default(),
                source: None,
                mailbox,
                stop,
                handle,
            }),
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
        assert_eq!(
            frames.count(first, start + Duration::from_millis(1050)),
            None
        );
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
            counters: perf::CounterDelta {
                cpu_percent: Some(0),
                ..Default::default()
            },
            ..Default::default()
        })
        .unwrap();
        // Disconnect during the five-second retry window. A null ID never
        // attempts to open the user's compositor.
        drop(tx);
        feedback(
            selection(HudLayout::Compact, &[HudItem::Cpu]),
            0,
            &mailbox,
            &control,
            rx,
        );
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
            device: Some(DeviceReading {
                at,
                power: wdeck_device::PowerState {
                    battery_percent: Some(52),
                    ..Default::default()
                },
                chips: Default::default(),
            }),
            ..Default::default()
        };
        let now = at + Duration::from_secs(3);
        for i in 1..=60 {
            frames.push(now - SECOND + Duration::from_millis(i * 16), 16_000_000);
        }
        assert!(!metrics.current(now));
        let demand = selection(HudLayout::Compact, &[HudItem::Fps, HudItem::Battery]);
        let stale = metrics.report(&frames, now, demand).fresh(now);
        assert_eq!(stale.fps_tenths, None);
        assert_eq!(stale.battery_percent, Some(52));
        metrics.verified = Some(now);
        assert!(metrics.current(now));
        assert_eq!(
            metrics.report(&frames, now, demand).fresh(now).fps_tenths,
            Some(625)
        );
    }

    #[test]
    fn history_and_expiry_are_bounded_independently() {
        let mut frames = Frames::default();
        let start = Instant::now();
        for i in 1..=2000 {
            frames.push(start + Duration::from_millis(i * 5), 5_000_000);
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
        frames.project(at, &mut last.data, true);
        assert_eq!(last.data.intervals_us.len(), HudSample::MAX_INTERVALS);
        assert_eq!(frames.count(at - SECOND * 2, at - SECOND), Some(200));
        let stale = last.fresh(at + Duration::from_millis(751));
        assert_eq!(stale.gpu_frame_us, None);
        assert_eq!(stale.gpu_percent, Some(3));
        assert_eq!(stale.cpu_percent, Some(0));
        assert!(stale.intervals_us.is_empty());
        let device = last.fresh(at + Duration::from_secs(3));
        assert_eq!(device.cpu_percent, None);
        assert_eq!(device.battery_percent, Some(0));
        assert_eq!(
            last.fresh(at + Duration::from_secs(6)),
            HudSample::default()
        );
    }
}
