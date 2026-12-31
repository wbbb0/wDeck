use super::*;
use crossbeam_channel::RecvTimeoutError;
use std::{
    collections::HashMap,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use wdeck_device::{AudioCommand, DeviceError};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DeviceLane {
    Local,
    Audio,
    Wireless,
    Information,
    RadioStatus,
    WifiScan,
}

impl DeviceLane {
    const ALL: [Self; 6] = [
        Self::Local,
        Self::Audio,
        Self::Wireless,
        Self::Information,
        Self::RadioStatus,
        Self::WifiScan,
    ];
    const STATUS: [Self; 3] = [Self::Local, Self::Audio, Self::RadioStatus];

    pub fn for_section(section: &str) -> Self {
        match section {
            "wifi" | "network" | "bluetooth" => Self::Wireless,
            "audio" => Self::Audio,
            "update" | "updates" => Self::Information,
            _ => Self::Local,
        }
    }

    fn for_work(work: &Work) -> Self {
        match work {
            Work::WifiScan { .. } => Self::WifiScan,
            Work::WifiSubmit { .. } | Work::HotspotLease(_) => Self::Wireless,
            Work::Devices { section, .. } => Self::for_section(section),
            Work::Apply { lane, .. } => *lane,
            Work::Volume(_) | Work::VolumeStep { .. } => Self::Audio,
            Work::QuickToggle {
                target: QuickTarget::Mute(_),
                ..
            } => Self::Audio,
            Work::QuickToggle { .. } => Self::RadioStatus,
            _ => Self::Local,
        }
    }
}

struct Lane {
    jobs: Sender<Work>,
    status_queued: Arc<AtomicBool>,
}

#[cfg(test)]
impl Workers {
    pub(crate) fn fixture_audio(&mut self) -> Receiver<Work> {
        let (jobs, pending) = bounded(64);
        self.devices.lanes[DeviceLane::Audio as usize].jobs = jobs;
        pending
    }
}

impl Lane {
    fn queue_status(&self) -> bool {
        if self.status_queued.swap(true, Ordering::AcqRel) {
            return true;
        }
        if self.jobs.try_send(Work::ReadStatus).is_ok() {
            true
        } else {
            self.status_queued.store(false, Ordering::Release);
            false
        }
    }
}

fn reset_audio(job: &Work) -> bool {
    matches!(job, Work::Apply { lane: DeviceLane::Audio, key, .. } if key == wdeck_device::RESET_AUDIO)
}
pub(super) struct DeviceWorkers {
    resetting: AtomicBool,
    lanes: [Lane; DeviceLane::ALL.len()],
}

impl DeviceWorkers {
    pub fn new(report: Sender<Update>, seat: Option<String>, runtime: PathBuf) -> Self {
        Self::start(|lane, incoming, pending| {
            let (report, seat, runtime) = (report.clone(), seat.clone(), runtime.clone());
            thread::spawn(move || Worker::new(lane, seat, report, pending).run(incoming, &runtime));
        })
    }

    fn start(mut launch: impl FnMut(DeviceLane, Receiver<Work>, Arc<AtomicBool>)) -> Self {
        let lanes = DeviceLane::ALL.map(|lane| {
            let (jobs, incoming) = bounded(if lane == DeviceLane::Audio { 64 } else { 32 });
            let status_queued = Arc::new(AtomicBool::new(false));
            launch(lane, incoming, status_queued.clone());
            Lane {
                jobs,
                status_queued,
            }
        });
        Self {
            lanes,
            resetting: AtomicBool::new(false),
        }
    }

    pub fn finish_audio_reset(&self) {
        self.resetting.store(false, Ordering::Release);
    }
    pub fn queue(&self, job: Work) -> bool {
        if matches!(job, Work::Status) {
            let mut accepted = true;
            for lane in DeviceLane::STATUS {
                accepted &= self.lanes[lane as usize].queue_status();
            }
            return accepted;
        }
        if let Work::Refresh(lane) = job {
            return DeviceLane::STATUS.contains(&lane) && self.lanes[lane as usize].queue_status();
        }
        let lane = DeviceLane::for_work(&job);
        if lane == DeviceLane::Audio
            && self.resetting.load(Ordering::Acquire)
            && !matches!(job, Work::Devices { .. })
        {
            return false;
        }
        let reset = reset_audio(&job);
        if self.lanes[lane as usize].jobs.try_send(job).is_err() {
            return false;
        }
        // Only the session thread queues work and consumes the completion.
        if reset {
            self.resetting.store(true, Ordering::Release);
        }
        true
    }
}

struct Panel {
    device: Device,
    scope: audio::Scope,
    pairing_view: Option<u64>,
}

struct Worker {
    lane: DeviceLane,
    seat: Option<String>,
    device: Device,
    panels: HashMap<Role, Panel>,
    wifi: WifiSlots,
    report: Sender<Update>,
    status_queued: Arc<AtomicBool>,
}

/// One join per adapter. Forget and isolated AP transitions conflict with
/// every adapter. An established hotspot does not retain this lease.
#[derive(Default)]
struct WifiSlots(HashMap<Option<String>, std::sync::Weak<()>>);

impl WifiSlots {
    fn acquire(&mut self, adapter: Option<&str>) -> Result<Arc<()>, DeviceError> {
        self.0.retain(|_, lease| lease.strong_count() != 0);
        let key = adapter.map(str::to_owned);
        if self.0.contains_key(&None)
            || self.0.contains_key(&key)
            || (key.is_none() && !self.0.is_empty())
        {
            return Err(DeviceError::Busy);
        }
        let lease = Arc::new(());
        self.0.insert(key, Arc::downgrade(&lease));
        Ok(lease)
    }
}

impl Worker {
    fn new(
        lane: DeviceLane,
        seat: Option<String>,
        report: Sender<Update>,
        status_queued: Arc<AtomicBool>,
    ) -> Self {
        Self {
            lane,
            device: open_device(seat.clone()),
            seat,
            panels: HashMap::new(),
            wifi: WifiSlots::default(),
            report,
            status_queued,
        }
    }

    fn run(mut self, jobs: Receiver<Work>, runtime: &Path) {
        let mut next_poll = Instant::now();
        let mut next_job = None;
        loop {
            let pairing = self.panels.values().any(|panel| panel.device.is_pairing());
            if pairing && Instant::now() >= next_poll {
                for (&role, panel) in &mut self.panels {
                    let page = panel.device.poll_pairing();
                    if let (Some(view), Some(page)) = (panel.pairing_view, page) {
                        if panel.scope.live()
                            && self
                                .report
                                .send(Update::Pairing {
                                    role,
                                    view,
                                    page: Box::new(page),
                                })
                                .is_err()
                        {
                            return;
                        }
                    }
                }
                next_poll = Instant::now() + Duration::from_millis(200);
            }
            let action = if let Some(action) = next_job.take() {
                action
            } else if pairing {
                match jobs.recv_timeout(next_poll.saturating_duration_since(Instant::now())) {
                    Ok(action) => action,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            } else {
                let Ok(action) = jobs.recv() else { return };
                action
            };
            // Queue the result before releasing the lease gate, preserving
            // the order observed by the session even at an idle timeout.
            let _panel = match &action {
                Work::Apply { key, .. } if key == "device.display.bottom" => {
                    Some(super::backlight::transaction())
                }
                Work::Apply { key, .. } if key == "device.display.main" => {
                    Some(super::backlight::main_transaction())
                }
                Work::Brightness(_) => Some(super::backlight::main_transaction()),
                _ => None,
            };
            let reset = reset_audio(&action);
            let update = if let Work::VolumeStep { target, up, permit } = action {
                if permit.as_ref().is_some_and(|p| !p.live()) {
                    continue;
                }
                let mut steps = vec![up];
                while steps.len() < 32 {
                    match jobs.try_recv() {
                        Ok(Work::VolumeStep {
                            target: following,
                            up,
                            permit: next,
                        }) if following == target
                            && next.as_ref().map(|p| &p.scope)
                                == permit.as_ref().map(|p| &p.scope) =>
                        {
                            steps.push(up)
                        }
                        Ok(other) => {
                            next_job = Some(other);
                            break;
                        }
                        Err(_) => break,
                    }
                }
                Some(self.volume(target, AudioCommand::Steps(&steps), None, permit))
            } else {
                self.apply(action, runtime)
            };
            if reset {
                let message = match &update {
                    Some(Update::Page {
                        result: Ok(page), ..
                    }) if !page.error.is_empty() => page.error.clone(),
                    Some(Update::Page {
                        result: Ok(page), ..
                    }) => page.note.clone(),
                    _ => "音频设备已变化，请重新打开声音设置".into(),
                };
                if self.report.send(Update::AudioReset(message)).is_err() {
                    return;
                }
            }
            if let Some(update) = update {
                if self.report.send(update).is_err() {
                    return;
                }
            }
        }
    }

    fn apply(&mut self, action: Work, runtime: &Path) -> Option<Update> {
        Some(match action {
            Work::ReadStatus => {
                self.status_queued.store(false, Ordering::Release);
                match self.lane {
                    DeviceLane::Local => Update::Local(Instant::now(), self.device.local_status()),
                    DeviceLane::Audio => Update::Audio(self.device.audio_status()),
                    DeviceLane::RadioStatus => Update::Radio(self.device.radio_status()),
                    DeviceLane::Wireless | DeviceLane::Information | DeviceLane::WifiScan => {
                        return None
                    }
                }
            }
            Work::WifiScan {
                role,
                scan,
                automatic,
            } => {
                // Waiting for LastScan must not stall Bluetooth pairing or the quick controls.
                if !scan.live() {
                    return None;
                }
                let result = self.device.scan_wifi(automatic, || scan.live());
                Update::WifiScanned { role, scan, result }
            }
            Work::HotspotLease(reply) => {
                let grant = self
                    .seat
                    .clone()
                    .ok_or(DeviceError::Inactive)
                    .and_then(|seat| self.wifi.acquire(None).map(|lease| (seat, lease)));
                let _ = reply.try_send(grant);
                return None;
            }
            Work::WifiSubmit {
                role,
                ticket,
                revision,
                key,
                value,
                scope,
                operation,
            } => {
                // The session checked the foreground grant before enqueueing.
                // Dropping the view now affects presentation only. Never use a
                // replacement panel (even if it happens to have the same revision).
                let start = (|| {
                    let panel = self
                        .panels
                        .get_mut(&role)
                        .filter(|p| p.scope == scope)
                        .ok_or(DeviceError::Changed)?;
                    let job = panel.device.wifi_job(revision, &key, value)?;
                    let lease = self.wifi.acquire(job.adapter())?;
                    let report = self.report.clone();
                    thread::Builder::new()
                        .name("wifi-operation".into())
                        .spawn(move || {
                            let result = job.run(|| operation.live());
                            drop(lease);
                            let _ = report.send(Update::WifiCompleted {
                                role,
                                ticket,
                                result,
                            });
                        })
                        .map_err(|_| DeviceError::Busy)?;
                    Ok::<_, DeviceError>(())
                })();
                let Err(error) = start else { return None };
                Update::WifiCompleted {
                    role,
                    ticket,
                    result: Err(error),
                }
            }
            Work::Devices {
                role,
                ticket,
                section,
                profile_uuid,
                pairing,
                scope,
            } => {
                if !scope.live() {
                    return None;
                }
                let mut device = self
                    .panels
                    .remove(&role)
                    .map(|p| p.device)
                    .unwrap_or_else(|| open_device(self.seat.clone()));
                let pairing_view = pairing.as_ref().map(|_| ticket);
                let page = device.load_target(
                    &section,
                    pairing.unwrap_or_default(),
                    profile_uuid.map(|id| id.to_string()).as_deref(),
                );
                let audio = (self.lane == DeviceLane::Audio).then(|| device.active_audio());
                let wifi_scan_due = device.wifi_scan_due();
                self.panels.insert(
                    role,
                    Panel {
                        device,
                        scope,
                        pairing_view,
                    },
                );
                Update::Page {
                    role,
                    ticket,
                    wifi_scan_due,
                    bottom_adjusted: false,
                    audio,
                    result: Ok(Box::new(page)),
                }
            }
            Work::Apply {
                role,
                revision,
                key,
                value,
                ticket,
                scope,
                ..
            } => {
                let panel = self.panels.get_mut(&role)?;
                // Confirmation transfers ownership to the audio lane. Closing the
                // panel revokes ordinary edits but cannot cancel a profile reset.
                let confirmed = self.lane == DeviceLane::Audio && key == wdeck_device::RESET_AUDIO;
                if panel.scope != scope || (!confirmed && !scope.live()) {
                    return None;
                }
                if role == crate::pages::SETTINGS
                    && key.starts_with("device.wifi.proxy.")
                    && value.is_empty()
                {
                    if let Ok(target) = panel.device.wifi_proxy(revision, &key) {
                        return Some(Update::WifiProxy(ticket, Box::new(target)));
                    }
                }
                let start = Instant::now();
                let result = if key == "device.display.main" && crate::idle::developer_dark(runtime)
                {
                    Err(DeviceError::Busy)
                } else {
                    panel.device.apply_scoped(revision, &key, &value, || {
                        (confirmed || scope.live())
                            && (key != "device.display.main"
                                || !crate::idle::developer_dark(runtime))
                    })
                };
                let mut result = if key == "device.display.main" {
                    let light = panel.device.main_backlight();
                    brightness::log(
                        "settings",
                        ticket,
                        value.parse().unwrap_or(0),
                        light.as_ref(),
                        result.as_ref().err().copied(),
                        start,
                    );
                    self.report.send(Update::Main(light)).ok()?;
                    result.or_else(|error| Ok(reload_failed(&mut panel.device, "display", error)))
                } else if self.lane == DeviceLane::Audio {
                    result.or_else(|error| Ok(reload_failed(&mut panel.device, "audio", error)))
                } else {
                    result
                };
                let audio = (self.lane == DeviceLane::Audio).then(|| panel.device.active_audio());
                if let Ok(page) = &mut result {
                    panel.device.prepare_wifi_menu(page);
                }
                Update::Page {
                    role,
                    ticket,
                    audio,
                    wifi_scan_due: key == "device.wifi.power"
                        && value == "true"
                        && result.is_ok()
                        && panel.device.wifi_scan_due(),
                    bottom_adjusted: key == "device.display.bottom" && result.is_ok(),
                    result: result.map(Box::new).map_err(|e| e.to_string()),
                }
            }
            Work::Volume(write) => {
                let (ticket, target, level) = write.take();
                if !target.scope.live() {
                    return None;
                }
                self.volume(
                    target.device,
                    AudioCommand::Absolute(level),
                    Some((ticket, target.scope)),
                    None,
                )
            }
            Work::QuickToggle {
                ticket,
                target,
                on,
                scope,
            } => {
                let live = || scope.live();
                let result = match target {
                    QuickTarget::Wifi => self
                        .device
                        .set_wifi_power(on, live)
                        .map(QuickReadback::Radio),
                    QuickTarget::Bluetooth(adapter) => self
                        .device
                        .set_bluetooth_power(&adapter, on, live)
                        .map(QuickReadback::Radio),
                    QuickTarget::Mute(target) => self
                        .device
                        .change_audio(&target, AudioCommand::Mute(on), live)
                        .map(|reading| {
                            let mut audio = self.device.audio_status();
                            if audio
                                .output
                                .as_ref()
                                .is_some_and(|current| current.target == reading.target)
                            {
                                audio.output = Some(reading);
                            }
                            QuickReadback::Audio(audio)
                        }),
                };
                Update::QuickToggle(ticket, result)
            }
            Work::Brightness(write) => Update::Brightness(write.apply(&self.device, runtime)),
            Work::ReadMain => Update::Main(self.device.main_backlight()),
            _ => return None,
        })
    }

    fn volume(
        &self,
        target: AudioTarget,
        change: AudioCommand<'_>,
        origin: Option<(u64, audio::Scope)>,
        permit: Option<audio::StepPermit>,
    ) -> Update {
        let input = target.input();
        let result = match change {
            AudioCommand::Steps(steps) => self.device.step_output_volume(&target, steps, || {
                permit.as_ref().is_none_or(audio::StepPermit::live)
            }),
            _ => self
                .device
                .change_audio(&target, change, || {
                    origin.as_ref().is_none_or(|(_, scope)| scope.live())
                })
                .map(|reading| (reading, false)),
        };
        let (reading, error, output_stepped) = match result {
            Ok((reading, stepped)) => (Some(reading), None, stepped),
            Err(error) => (self.device.audio_reading(input), Some(error), false),
        };
        let (ticket, scope) = match origin {
            Some((ticket, scope)) => (Some(ticket), Some(scope)),
            None => (None, permit.map(|p| p.scope)),
        };
        Update::Volume(audio::Readback {
            input,
            ticket,
            scope,
            reading,
            error,
            output_stepped,
        })
    }
}

fn reload_failed(device: &mut Device, section: &str, error: DeviceError) -> Page {
    let mut page = device.load(section);
    page.error = error.to_string();
    page
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotspot_transition_uses_the_wireless_slot_and_releases_on_lost_reply() {
        let mut worker = Worker::new(
            DeviceLane::Wireless,
            None,
            bounded(1).0,
            Arc::new(AtomicBool::new(false)),
        );
        let request = |worker: &mut Worker| {
            let (reply, result) = bounded(1);
            let work = Work::HotspotLease(reply);
            assert_eq!(DeviceLane::for_work(&work), DeviceLane::Wireless);
            assert!(worker.apply(work, Path::new("")).is_none());
            result.try_recv().unwrap()
        };
        assert_eq!(request(&mut worker), Err(DeviceError::Inactive));
        worker.seat = Some("25".into());
        let join = worker.wifi.acquire(Some("wifi0")).unwrap();
        assert_eq!(request(&mut worker), Err(DeviceError::Busy));
        drop(join);
        let (seat, lease) = request(&mut worker).unwrap();
        assert_eq!(seat, "25");
        assert_eq!(worker.wifi.acquire(Some("wifi1")), Err(DeviceError::Busy));
        assert_eq!(worker.wifi.acquire(None), Err(DeviceError::Busy));
        drop(lease);
        let (tx, rx) = bounded(1);
        drop(rx);
        worker.apply(Work::HotspotLease(tx), Path::new(""));
        assert!(worker.wifi.acquire(Some("wifi0")).is_ok());
    }

    #[test]
    fn wifi_leases_keep_cancellation_cleanup_exclusive_without_blocking_another_adapter() {
        let mut slots = WifiSlots::default();
        let first = slots.acquire(Some("wifi0")).unwrap();
        let other = slots.acquire(Some("wifi1")).unwrap();
        assert_eq!(slots.acquire(Some("wifi0")), Err(DeviceError::Busy));
        assert_eq!(slots.acquire(None), Err(DeviceError::Busy));
        drop((first, other));
        let forget = slots.acquire(None).unwrap();
        assert_eq!(slots.acquire(Some("wifi1")), Err(DeviceError::Busy));
        drop(forget);
        assert!(slots.acquire(Some("wifi1")).is_ok());
    }

    #[test]
    fn reset_owns_audio_writes_until_completion_even_if_the_panel_closes() {
        let mut receivers = Vec::new();
        let workers = DeviceWorkers::start(|_, rx, _| receivers.push(rx));
        let scope = audio::Scope::default();
        let reset = || Work::Apply {
            role: Role::Home,
            key: wdeck_device::RESET_AUDIO.into(),
            value: String::new(),
            revision: 1,
            ticket: 1,
            lane: DeviceLane::Audio,
            scope: scope.clone(),
        };
        let step = || Work::VolumeStep {
            target: audio::tests::target(47),
            up: true,
            permit: None,
        };
        assert!(workers.queue(reset()));
        scope.revoke();
        assert!(!workers.queue(reset()));
        assert!(!workers.queue(step()));
        assert!(workers.queue(Work::ReadMain));
        workers.finish_audio_reset();
        assert!(workers.queue(step()));
    }

    #[test]
    fn blocked_wireless_lane_does_not_delay_short_controls_and_combines_status_requests() {
        use crossbeam_channel::unbounded;
        let (events, observed) = unbounded::<(DeviceLane, &'static str)>();
        let (release, wire_block) = bounded(0);
        let mut threads = Vec::new();
        let workers = DeviceWorkers::start(|lane, incoming, pending| {
            let (wire_block, events) = (wire_block.clone(), events.clone());
            threads.push(thread::spawn(move || {
                for work in incoming {
                    let name = match work {
                        Work::Devices { .. } => {
                            events.send((lane, "scan-started")).unwrap();
                            wire_block.recv().unwrap();
                            "scan-ended"
                        }
                        Work::Apply { key, .. } if key == "device.cancel" => "cancel",
                        Work::Apply { key, .. } if key == "device.confirm.apply" => "confirm",
                        Work::VolumeStep { .. } => "volume-step",
                        Work::ReadMain => "brightness",
                        Work::ReadStatus => {
                            pending.store(false, Ordering::Release);
                            "status"
                        }
                        _ => panic!("unexpected control job"),
                    };
                    events.send((lane, name)).unwrap();
                }
            }));
        });
        let scope = audio::Scope::default();
        let apply = |key: &str| Work::Apply {
            role: Role::Home,
            key: key.into(),
            value: String::new(),
            ticket: 2,
            revision: 1,
            lane: DeviceLane::Wireless,
            scope: scope.clone(),
        };
        let expect = || observed.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(workers.queue(Work::Devices {
            role: Role::Home,
            ticket: 1,
            section: "wifi".into(),
            profile_uuid: None,
            pairing: None,
            scope: scope.clone(),
        }));
        assert_eq!(expect(), (DeviceLane::Wireless, "scan-started"));
        assert!(workers.queue(apply("device.cancel")));
        assert!(workers.queue(apply("device.confirm.apply")));
        for _ in 0..30 {
            assert!(workers.queue(Work::Status));
        }
        assert!(workers.queue(Work::ReadMain));
        assert!(workers.queue(Work::VolumeStep {
            target: audio::tests::target(47),
            up: true,
            permit: None,
        }));
        let mut lanes = std::collections::HashSet::new();
        while lanes.len() < 2 {
            match expect() {
                (_, "status") => {}
                (DeviceLane::Audio, "volume-step") => {
                    lanes.insert("volume");
                }
                (DeviceLane::Local, "brightness") => {
                    lanes.insert("brightness");
                }
                event => panic!("unexpected event from blocked lane: {event:?}"),
            }
        }
        release.send(()).unwrap();
        let mut wireless = Vec::new();
        while wireless.len() < 3 {
            if let (DeviceLane::Wireless, event) = expect() {
                wireless.push(event);
            }
        }
        assert_eq!(wireless, ["scan-ended", "cancel", "confirm"]);
        drop(workers);
        for thread in threads {
            thread.join().unwrap();
        }
        assert!(observed
            .try_iter()
            .all(|(lane, _)| lane != DeviceLane::Wireless));
    }

    #[test]
    fn wifi_scan_wait_is_separate_from_pairing_and_quick_controls() {
        let mut lanes = HashMap::new();
        let workers = DeviceWorkers::start(|lane, jobs, _| {
            lanes.insert(lane as usize, jobs);
        });
        let scope = audio::Scope::default();
        assert!(workers.queue(Work::WifiScan {
            role: Role::Home,
            scan: scope.clone(),
            automatic: true,
        }));
        assert!(workers.queue(Work::Devices {
            role: Role::Shell,
            ticket: 2,
            section: "bluetooth".into(),
            profile_uuid: None,
            scope: scope.clone(),
            pairing: Some(PairingScope::default()),
        }));
        assert!(workers.queue(Work::QuickToggle {
            ticket: 3,
            target: QuickTarget::Wifi,
            scope,
            on: false,
        }));
        assert!(matches!(
            lanes[&(DeviceLane::Wireless as usize)].try_recv(),
            Ok(Work::Devices { .. })
        ));
        assert!(matches!(
            lanes[&(DeviceLane::RadioStatus as usize)].try_recv(),
            Ok(Work::QuickToggle { .. })
        ));
        assert!(matches!(
            lanes[&(DeviceLane::WifiScan as usize)].try_recv(),
            Ok(Work::WifiScan { .. })
        ));
    }

    #[test]
    fn blocked_radio_status_cannot_hold_pairing_confirm_or_cancel() {
        let (started, status) = crossbeam_channel::unbounded();
        let (release, blocked) = bounded(0);
        let (seen, pairing) = bounded(2);
        let mut threads = Vec::new();
        let workers = DeviceWorkers::start(|lane, incoming, pending| {
            let (started, blocked, seen) = (started.clone(), blocked.clone(), seen.clone());
            threads.push(thread::spawn(move || {
                let mut first_status = true;
                for work in incoming {
                    match (lane, work) {
                        (DeviceLane::RadioStatus, Work::ReadStatus) => {
                            pending.store(false, Ordering::Release);
                            started.send(()).unwrap();
                            if std::mem::take(&mut first_status) {
                                blocked.recv().unwrap();
                            }
                        }
                        (DeviceLane::Wireless, Work::Apply { key, .. }) => seen.send(key).unwrap(),
                        work => panic!("unexpected work: {:?}", work.0),
                    }
                }
            }));
        });
        let scope = audio::Scope::default();
        assert!(workers.queue(Work::Refresh(DeviceLane::RadioStatus)));
        status.recv_timeout(Duration::from_secs(2)).unwrap();
        for _ in 0..30 {
            assert!(workers.queue(Work::Refresh(DeviceLane::RadioStatus)));
        }
        for key in ["device.bt.confirm", "device.cancel"] {
            assert!(workers.queue(Work::Apply {
                role: Role::Home,
                key: key.into(),
                value: String::new(),
                ticket: 2,
                revision: 1,
                lane: DeviceLane::Wireless,
                scope: scope.clone(),
            }));
            assert_eq!(pairing.recv_timeout(Duration::from_secs(2)).unwrap(), key);
        }
        release.send(()).unwrap();
        drop(release);
        drop(workers);
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(status.try_iter().count(), 1);
    }
}
