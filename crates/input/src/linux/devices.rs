use super::gamepad;
use crate::*;
use evdev::{
    raw_stream::RawDevice, AbsoluteAxisCode, EventSummary, InputEvent, KeyCode, SynchronizationCode,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Read as _},
    os::{
        fd::{AsFd, AsRawFd, OwnedFd},
        unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

pub(super) const VIRTUAL_NAME: &str = "wDeck Virtual Gamepad";
mod reports;
use reports::{ReportOrder, HALF_FRAME_TIMEOUT};

const SCAN_INTERVAL: Duration = Duration::from_millis(750);
const HAT_X: u16 = 0x10;
const HAT_Y: u16 = 0x11;
const MANAGED_TARGET: &str = "inputplumber:";
const SYS_INPUT: &str = "/sys/class/input";

#[derive(Clone, Copy, Eq, PartialEq)]
struct NodeId {
    dev: u64,
    inode: u64,
    rdev: u64,
}

impl From<fs::Metadata> for NodeId {
    fn from(meta: fs::Metadata) -> Self {
        Self {
            dev: meta.dev(),
            inode: meta.ino(),
            rdev: meta.rdev(),
        }
    }
}

#[derive(Clone, Eq, PartialEq)]
struct Target {
    node: PathBuf,
    sys_event: PathBuf,
    identity: NodeId,
}

impl Target {
    fn present(&self, node: &Path, sys: &Path) -> bool {
        self.node == node
            && fs::symlink_metadata(node).is_ok_and(|meta| {
                meta.file_type().is_char_device() && NodeId::from(meta) == self.identity
            })
            && fs::canonicalize(sys.join(node.file_name().unwrap_or_default()))
                .is_ok_and(|sys_event| sys_event == self.sys_event)
    }
}

#[derive(Default)]
pub(super) struct Targets(BTreeMap<String, Target>);

impl Targets {
    fn load(selectors: &[DeviceSelector]) -> Self {
        if std::env::var("WDECK_MANAGED").as_deref() != Ok("1")
            || !selectors
                .iter()
                .any(|selector| managed_kind(selector).is_some())
        {
            return Self::default();
        }
        Self::load_manifest()
    }

    fn load_manifest() -> Self {
        let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) else {
            return Self::default();
        };
        let root = runtime.join("wdeck");
        Self::open_manifest(&root)
            .map(|(targets, _)| targets)
            .unwrap_or_default()
    }

    pub(super) fn open_manifest(root: &Path) -> Option<(Self, fs::File)> {
        let uid = unsafe { libc::geteuid() };
        if !root.is_absolute()
            || !fs::symlink_metadata(root)
                .is_ok_and(|meta| meta.is_dir() && meta.uid() == uid && meta.mode() & 0o077 == 0)
        {
            return None;
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(root.join("controller-targets"))
            .ok()?;
        const MAX: u64 = 512;
        if !file.metadata().is_ok_and(|meta| {
            meta.is_file() && meta.uid() == uid && meta.mode() & 0o077 == 0 && meta.len() <= MAX
        }) {
            return None;
        }
        let mut value = String::new();
        if (&file).take(MAX + 1).read_to_string(&mut value).is_err() || value.len() as u64 > MAX {
            return None;
        }
        Some((Self::parse(&value)?, file))
    }

    fn parse(value: &str) -> Option<Self> {
        let mut targets = BTreeMap::new();
        for line in value.lines() {
            let mut fields = line.split_ascii_whitespace();
            let kind = fields.next()?;
            let event = fields.next()?;
            let sys_event = Path::new(fields.next()?);
            let virtual_input = sys_event
                .parent()?
                .strip_prefix("/sys/devices/virtual/input")
                .ok()?;
            if !matches!(kind, "keyboard" | "xb360")
                || !numbered(event, "event")
                || !virtual_input
                    .to_str()
                    .is_some_and(|input| numbered(input, "input"))
                || sys_event
                    != Path::new("/sys/devices/virtual/input")
                        .join(virtual_input)
                        .join(event)
            {
                return None;
            }
            let identity = NodeId {
                dev: fields.next()?.parse().ok()?,
                inode: fields.next()?.parse().ok()?,
                rdev: fields.next()?.parse().ok()?,
            };
            let node = Path::new("/dev/input").join(event);
            if fields.next().is_some()
                || targets.values().any(|t: &Target| t.node == node)
                || targets
                    .insert(
                        kind.to_owned(),
                        Target {
                            node,
                            sys_event: sys_event.to_owned(),
                            identity,
                        },
                    )
                    .is_some()
            {
                return None;
            }
        }
        (targets.len() == 2).then_some(Self(targets))
    }

    fn target(&self, selector: &DeviceSelector) -> Option<&Target> {
        managed_kind(selector).and_then(|kind| self.0.get(kind))
    }
}

/// The activity observer may rely on leased physical sources only while both
/// destination nodes still have the supervisor's exact identities. The session
/// separately requires the engine's successful exclusive grabs before idling.
pub(super) fn activity_targets_current() -> bool {
    if std::env::var("WDECK_MANAGED").as_deref() != Ok("1") {
        return false;
    }
    let targets = Targets::load_manifest();
    targets.0.len() == 2
        && targets
            .0
            .values()
            .all(|target| target.present(&target.node, Path::new(SYS_INPUT)))
}

fn managed_kind(selector: &DeviceSelector) -> Option<&str> {
    selector.path.as_deref()?.strip_prefix(MANAGED_TARGET)
}

// EVIOCSCLOCKID = _IOW('E', 0xa0, int) on Linux x86_64 and aarch64.
// If the kernel denies this, ordinary controls still work. A sidebar edge
// without a verified time will be consumed as Unknown.
const EVIOCSCLOCKID: libc::c_ulong = 0x4004_45a0;

#[derive(Clone, Copy)]
struct EventClock {
    now: Instant,
    stamp: Duration,
}
impl EventClock {
    fn sample() -> Option<Self> {
        let now = Instant::now();
        let stamp = Duration::from_nanos(super::seat::monotonic_ns()?);
        (now.elapsed() + Duration::from_micros(1) <= DEVICE_PRESS_WINDOW)
            .then_some(Self { now, stamp })
    }
}

fn timed(event: PhysicalEvent, timestamp: SystemTime, clock: Option<EventClock>) -> PhysicalEvent {
    // evdev exposes timeval as a SystemTime even for an explicitly monotonic fd.
    let Some(at) = clock.and_then(|sample| {
        let stamp = timestamp.duration_since(SystemTime::UNIX_EPOCH).ok()?;
        sample.now.checked_sub(sample.stamp.checked_sub(stamp)?)
    }) else {
        return event;
    };
    let Some((device, sample)) = event.sample() else {
        return event;
    };
    PhysicalEvent::Timed { device, at, sample }
}

struct Device {
    raw: RawDevice,
    monotonic: bool,
    info: DeviceInfo,
    identity: NodeId,
    keys: BTreeMap<u16, Button>,
    axes: BTreeMap<u16, (Axis, AxisCalibration)>,
    hat: [Option<Button>; 2],
    has_hat: [bool; 2],
    selector: usize,
    frame: Vec<InputEvent>,
    frame_retired: bool,
    partial_since: Option<Instant>,
    last_stamp: Option<SystemTime>,
}

impl Device {
    fn open(
        path: &Path,
        raw: RawDevice,
        identity: NodeId,
        selector: &DeviceSelector,
        selector_index: usize,
        id: u64,
    ) -> io::Result<Self> {
        gamepad::set_nonblocking(raw.as_raw_fd())?;
        let raw_keys = raw.supported_keys();
        let raw_abs = raw.supported_absolute_axes();
        let has_hat = [HAT_X, HAT_Y]
            .map(|code| raw_abs.is_some_and(|axes| axes.contains(AbsoluteAxisCode(code))));
        let mut keys = BTreeMap::new();
        for &button in Button::ALL {
            let code = selector
                .buttons
                .get(&button)
                .copied()
                .unwrap_or_else(|| default_button(button));
            if let Some(code) =
                code.filter(|code| raw_keys.is_some_and(|keys| keys.contains(KeyCode(*code))))
            {
                if let Some(earlier) = keys.insert(code, button) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("event code {code} maps to both {earlier:?} and {button:?}"),
                    ));
                }
            }
        }
        let abs = raw_abs.map(|_| raw.get_abs_state()).transpose()?;
        let mut axes = BTreeMap::new();
        for &axis in Axis::ALL {
            let code = selector
                .axes
                .get(&axis)
                .copied()
                .unwrap_or_else(|| Some(default_axis(axis)));
            let Some(code) = code
                .filter(|code| raw_abs.is_some_and(|axes| axes.contains(AbsoluteAxisCode(*code))))
            else {
                continue;
            };
            if code == HAT_X || code == HAT_Y {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "hat code cannot be used as a continuous axis",
                ));
            }
            let Some(info) = abs
                .as_ref()
                .and_then(|states| states.get(usize::from(code)))
            else {
                continue;
            };
            let center = ((i64::from(info.minimum) + i64::from(info.maximum)) / 2) as i32;
            let calibration = selector
                .calibration
                .get(&axis)
                .copied()
                .unwrap_or(AxisCalibration {
                    minimum: info.minimum,
                    center,
                    maximum: info.maximum,
                    invert: false,
                });
            if !calibration.valid(axis) {
                if selector.calibration.contains_key(&axis) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("invalid {axis:?} calibration"),
                    ));
                }
                continue;
            }
            if axes.insert(code, (axis, calibration)).is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("event code {code} maps to multiple axes"),
                ));
            }
        }
        let analog_left = axes.values().any(|(axis, _)| *axis == Axis::LeftTrigger);
        let analog_right = axes.values().any(|(axis, _)| *axis == Axis::RightTrigger);
        keys.retain(|_, button| match button {
            Button::LeftTrigger => !analog_left,
            Button::RightTrigger => !analog_right,
            Button::Left | Button::Right => !has_hat[0],
            Button::Up | Button::Down => !has_hat[1],
            _ => true,
        });
        if keys.is_empty() && axes.is_empty() && !has_hat.iter().any(|value| *value) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "device has no selected controls",
            ));
        }
        let mut buttons: BTreeSet<_> = keys.values().copied().collect();
        if analog_left {
            buttons.insert(Button::LeftTrigger);
        }
        if analog_right {
            buttons.insert(Button::RightTrigger);
        }
        if has_hat[0] {
            buttons.extend([Button::Left, Button::Right]);
        }
        if has_hat[1] {
            buttons.extend([Button::Up, Button::Down]);
        }
        let info = DeviceInfo {
            id,
            name: raw.name().unwrap_or("Unknown controller").to_owned(),
            path: selector
                .path
                .clone()
                .unwrap_or_else(|| path.display().to_string()),
            buttons: buttons.into_iter().collect(),
            axes: axes.values().map(|(axis, _)| *axis).collect(),
        };
        let clock = libc::CLOCK_MONOTONIC;
        // SAFETY: this fd is live and the ioctl reads one initialized clock id.
        let monotonic = unsafe { libc::ioctl(raw.as_raw_fd(), EVIOCSCLOCKID as _, &clock) } == 0;
        let mut device = Self {
            raw,
            monotonic,
            info,
            identity,
            keys,
            axes,
            hat: [None; 2],
            has_hat,
            selector: selector_index,
            frame: Vec::new(),
            frame_retired: false,
            partial_since: None,
            last_stamp: None,
        };
        device.raw.grab()?;
        Ok(device)
    }

    fn snapshot(&mut self) -> io::Result<PhysicalEvent> {
        let (held, axes, _) = self.read_state(None)?;
        Ok(PhysicalEvent::Connect {
            info: self.info.clone(),
            held,
            axes,
        })
    }

    fn recover(
        &mut self,
        native: Option<&mut Vec<PhysicalEvent>>,
    ) -> io::Result<(PhysicalEvent, [i32; 6])> {
        let (held, axes, raw) = self.read_state(native)?;
        self.frame.clear();
        self.frame_retired = false;
        self.partial_since = None;
        Ok((
            PhysicalEvent::Resynchronized {
                device: self.info.id,
                held,
                axes,
            },
            raw,
        ))
    }

    fn read_state(
        &mut self,
        native: Option<&mut Vec<PhysicalEvent>>,
    ) -> io::Result<(Vec<Button>, [f32; 6], [i32; 6])> {
        let keys = self.raw.get_key_state()?;
        let mut held = Vec::new();
        for (&code, &button) in &self.keys {
            if keys.contains(KeyCode(code)) {
                held.push(button);
            }
        }
        let mut axes = [0.0; 6];
        let mut raw = [0; 6];
        // Key-only InputPlumber targets, including the reserved-key keyboard,
        // have no absolute state to query or resynchronize.
        if native.is_some() || !self.axes.is_empty() || self.has_hat.iter().any(|present| *present)
        {
            let abs = self.raw.get_abs_state()?;
            for (index, code) in [HAT_X, HAT_Y].into_iter().enumerate() {
                self.hat[index] = self.has_hat[index]
                    .then(|| hat_button(index, abs[usize::from(code)].value))
                    .flatten();
                held.extend(self.hat[index]);
            }
            for (&code, &(axis, calibration)) in &self.axes {
                raw[axis.index()] = abs[usize::from(code)].value;
                axes[axis.index()] = calibration.normalize(axis, raw[axis.index()]);
            }
            if let Some(report) = native {
                // The engine and the native pad must see the same raw snapshot.
                native_snapshot(
                    self.info.id,
                    &keys,
                    |code| abs[usize::from(code)].value,
                    report,
                );
            }
        }
        Ok((held, axes, raw))
    }

    fn decode(&mut self, event: EventSummary, mut output: impl FnMut(PhysicalEvent)) {
        let device = self.info.id;
        match event {
            EventSummary::Key(_, code, value @ (0 | 1)) => {
                if let Some(&button) = self.keys.get(&code.0) {
                    output(PhysicalEvent::Button {
                        device,
                        button,
                        pressed: value == 1,
                    });
                }
            }
            EventSummary::AbsoluteAxis(_, code, raw) => {
                if let Some(&(axis, calibration)) = self.axes.get(&code.0) {
                    let normalized = calibration.normalize(axis, raw);
                    output(PhysicalEvent::Axis {
                        device,
                        axis,
                        raw,
                        normalized,
                    });
                } else if matches!(code.0, HAT_X | HAT_Y) {
                    let index = usize::from(code.0 == HAT_Y);
                    if !self.has_hat[index] {
                        return;
                    }
                    let next = hat_button(index, raw);
                    let prior = std::mem::replace(&mut self.hat[index], next);
                    if prior == next {
                        return;
                    }
                    if let Some(button) = prior {
                        output(PhysicalEvent::Button {
                            device,
                            button,
                            pressed: false,
                        });
                    }
                    if let Some(button) = next {
                        output(PhysicalEvent::Button {
                            device,
                            button,
                            pressed: true,
                        });
                    }
                }
            }
            _ => (),
        }
    }
}

pub(super) struct NativeSource {
    pub xbox: u64,
    pub keyboard: u64,
    pub feedback: Option<Arc<OwnedFd>>,
    target: Target,
    reserved: Target,
}

const MAX_MAPPED_REPORT: usize = 64;

// Return whether we discarded additional input. An empty queue is only
// safe at a report boundary. Never spin on a busy fd.
fn drain_reports(raw: &mut RawDevice, batch: &[InputEvent]) -> Option<bool> {
    let mut last = batch.last().copied();
    let mut discarded = false;
    for _ in 0..32 {
        match raw.fetch_events() {
            Ok(events) => {
                last = None;
                for event in events {
                    if matches!(
                        event.destructure(),
                        EventSummary::Synchronization(_, SynchronizationCode::SYN_DROPPED, _)
                    ) {
                        // A second overrun invalidates the recovery boundary.
                        return None;
                    }
                    last = Some(event);
                }
                if last.is_none() {
                    break;
                }
                discarded = true;
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                return last
                    .is_none_or(|e| {
                        matches!(
                            e.destructure(),
                            EventSummary::Synchronization(_, SynchronizationCode::SYN_REPORT, _)
                        )
                    })
                    .then_some(discarded);
            }
            Err(_) => break,
        }
    }
    None
}

fn native_snapshot(
    device: u64,
    keys: &evdev::AttributeSet<KeyCode>,
    axis: impl Fn(u16) -> i32,
    report: &mut Vec<PhysicalEvent>,
) {
    let mut push = |kind, code, value| {
        report.push(PhysicalEvent::NativeControl {
            device,
            kind,
            code,
            value,
        });
    };
    for (_, code) in XBOX_KEYS {
        push(1, code, i32::from(keys.contains(KeyCode(code))));
    }
    for code in Axis::ALL
        .iter()
        .copied()
        .map(default_axis)
        .chain([HAT_X, HAT_Y])
    {
        push(3, code, axis(code));
    }
}

fn decode_managed(
    device: &mut Device,
    input: InputEvent,
    time: SystemTime,
    clock: Option<EventClock>,
    xbox: bool,
    capture_private: bool,
    ordered: &mut Vec<(SystemTime, bool, PhysicalEvent)>,
) {
    let stamp = input.timestamp();
    let first_read = device.partial_since;
    device.decode(input.destructure(), |event| {
        let event = match timed(event, stamp, clock) {
            PhysicalEvent::Timed {
                device,
                at,
                sample:
                    DeviceSample::Button {
                        button: Button::QuickAccess,
                        pressed,
                    },
            } if !xbox => PhysicalEvent::QuickEdge {
                device,
                at,
                stamp: stamp
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .expect("verified stamp"),
                pressed,
            },
            event @ PhysicalEvent::Button { button, .. } if button.reserved() => event,
            event @ (PhysicalEvent::Button { .. } | PhysicalEvent::Axis { .. }) => {
                let (device, sample) = event.sample().expect("decoded control");
                PhysicalEvent::Buffered {
                    device,
                    at: first_read.expect("report in progress"),
                    sample,
                }
            }
            event => event,
        };
        ordered.push((time, xbox, event))
    });
    let (kind, code, value) = (input.event_type().0, input.code(), input.value());
    if capture_private && xbox && gamepad::Controls::accepts(kind, code, value) {
        ordered.push((
            time,
            xbox,
            PhysicalEvent::NativeControl {
                device: device.info.id,
                kind,
                code,
                value,
            },
        ));
    }
}

fn resynchronize(
    device: &mut Device,
    path: &Path,
    generation: &mut u64,
    output: &mut Vec<Result<PhysicalEvent, String>>,
) -> bool {
    output.push(Ok(PhysicalEvent::Disconnect {
        device: device.info.id,
    }));
    device.frame.clear();
    device.frame_retired = false;
    device.partial_since = None;
    device.last_stamp = None;
    *generation += 1;
    device.info.id = *generation;
    match device.snapshot() {
        Ok(snapshot) => {
            output.push(Ok(snapshot));
            true
        }
        Err(error) => {
            output.push(Err(format!("resynchronize {}: {error}", path.display())));
            false
        }
    }
}

fn unordered_conflict(
    pending: &[(SystemTime, bool, PhysicalEvent)],
    modifier: Option<Button>,
    peer_idle: impl Fn(bool) -> bool,
) -> bool {
    let layer_input = |event: &PhysicalEvent| event.sample().is_some();
    if let Some((_, xbox, _)) = pending.iter().find(|(_, _, event)| {
        modifier.is_some_and(|modifier| engine::modifier_sample(event, modifier).is_some())
            || event.sample().is_some_and(|(_, sample)| {
                matches!(
                    sample,
                    DeviceSample::Button {
                        button: Button::BackRight
                            | Button::Up
                            | Button::Right
                            | Button::Down
                            | Button::Left,
                        ..
                    }
                )
            })
    }) {
        return !peer_idle(!xbox)
            || pending
                .iter()
                .any(|(_, node, event)| node != xbox && layer_input(event));
    }
    // An unread peer can still supply a modifier edge. Check once per source,
    // never once per report on a busy stick.
    [true, false].into_iter().any(|node| {
        pending
            .iter()
            .any(|(_, xbox, event)| *xbox == node && layer_input(event))
            && !peer_idle(!node)
    })
}

fn queue_empty(fd: std::os::fd::BorrowedFd<'_>) -> bool {
    let mut poll = crate::wake::readable(fd.as_raw_fd());
    // An interrupted poll is not proof of an empty queue.
    // SAFETY: one initialized pollfd and its borrowed fd are live for this call.
    unsafe { libc::poll(&mut poll, 1, 0) == 0 }
}

pub(super) struct Devices {
    selectors: Vec<DeviceSelector>,
    // An active seat lease pins one issuance, even across in-place node reuse.
    issued: Option<Targets>,
    opened: BTreeMap<PathBuf, Device>,
    next_scan: Option<Instant>,
    failed: BTreeSet<PathBuf>,
    generation: u64,
    recovered_axes: Option<[i32; 6]>,
    mapped_sources: Option<[u64; 2]>,
    order: ReportOrder,
    raw_events: Vec<InputEvent>,
}

impl Devices {
    pub fn new(selectors: Vec<DeviceSelector>) -> Self {
        Self {
            selectors,
            issued: None,
            opened: BTreeMap::new(),
            next_scan: None,
            failed: BTreeSet::new(),
            generation: 0,
            recovered_axes: None,
            mapped_sources: None,
            order: ReportOrder::default(),
            raw_events: Vec::new(),
        }
    }

    pub fn issue(&mut self, targets: Targets) {
        self.issued = Some(targets);
        self.next_scan = None;
        self.failed.clear();
    }

    pub fn detach(&mut self) -> Vec<PhysicalEvent> {
        self.next_scan = None;
        self.failed.clear();
        self.order.clear();
        let mut opened = std::mem::take(&mut self.opened);
        let events = opened
            .values()
            .map(|device| PhysicalEvent::Disconnect {
                device: device.info.id,
            })
            .collect();
        if self.issued.is_some() && opened.len() == 2 {
            // Each grabbed evdev close can block for a kernel grace period.
            // Overlap the two closes but join before acknowledging the lease.
            // If spawning fails the captured handle is dropped here instead.
            std::thread::scope(|scope| {
                let peer = opened.pop_last();
                let _ = std::thread::Builder::new().spawn_scoped(scope, move || drop(peer));
                drop(opened);
            });
        }
        events
    }

    pub fn fds(&self) -> impl Iterator<Item = libc::c_int> + '_ {
        self.opened.values().map(|device| device.raw.as_raw_fd())
    }

    pub fn capture_private(&mut self, mapped: Option<[u64; 2]>) {
        self.retire_reports();
        self.recovered_axes = None;
        self.mapped_sources = mapped;
    }

    pub fn keyboard_read_before(&self) -> Option<(u64, Duration)> {
        self.order.keyboard
    }

    pub fn retire_reports(&mut self) {
        let pending = !self.order.pending.is_empty();
        self.order.clear();
        for device in self.opened.values_mut() {
            if managed_kind(&self.selectors[device.selector]).is_some() {
                device.frame_retired |= pending || !device.frame.is_empty();
            }
        }
    }

    pub fn scan_wait(&self, now: Instant) -> Duration {
        let scan = self
            .next_scan
            .map_or(Duration::ZERO, |next| next.saturating_duration_since(now));
        self.order.wait(now).map_or(scan, |wait| scan.min(wait))
    }

    pub fn pair_ready(&self) -> bool {
        self.issued.as_ref().is_none_or(|targets| {
            self.opened.len() == 2
                && targets.0.len() == 2
                && targets.0.values().all(|target| {
                    self.opened.get(&target.node).is_some_and(|device| {
                        device.identity == target.identity && device.raw.is_grabbed()
                    })
                })
        })
    }

    pub fn native_source(&self) -> Result<(NativeSource, gamepad::Controls), OutputLoss> {
        let targets = Targets::load(&self.selectors);
        let verified = |kind| {
            let target = targets.0.get(kind)?;
            let device = self.opened.get(&target.node)?;
            (device.identity == target.identity
                && managed_kind(&self.selectors[device.selector]) == Some(kind)
                && device.raw.is_grabbed()
                && target.present(&target.node, Path::new(SYS_INPUT)))
            .then_some((target, device))
        };
        let (target, xbox) = verified("xb360")
            .ok_or_else(|| OutputLoss::Device("verified Xbox source is unavailable".into()))?;
        let (reserved, keyboard) = verified("keyboard").ok_or_else(|| {
            OutputLoss::Device("verified reserved-key source is unavailable".into())
        })?;
        let id = xbox.raw.input_id();
        if id.vendor() != 0x045e || id.product() != 0x028e {
            return Err(OutputLoss::Device(
                "verified Xbox source changed type".into(),
            ));
        }
        let feedback = if xbox
            .raw
            .supported_ff()
            .is_some_and(|codes| codes.contains(evdev::FFEffectCode::FF_RUMBLE))
        {
            Some(Arc::new(xbox.raw.as_fd().try_clone_to_owned().map_err(
                |error| OutputLoss::Device(format!("clone Xbox feedback source: {error}")),
            )?))
        } else {
            None
        };
        let controls = gamepad::Controls::read(&xbox.raw)
            .map_err(|error| OutputLoss::Device(format!("read native Xbox state: {error}")))?;
        Ok((
            NativeSource {
                xbox: xbox.info.id,
                keyboard: keyboard.info.id,
                feedback,
                target: target.clone(),
                reserved: reserved.clone(),
            },
            controls,
        ))
    }

    pub fn verify_native_source(
        &self,
        source: &NativeSource,
        verify_manifest: bool,
    ) -> Result<(), OutputLoss> {
        let sys = Path::new(SYS_INPUT);
        let current = |target: &Target, id| {
            self.opened.get(&target.node).is_some_and(|device| {
                device.info.id == id
                    && device.raw.is_grabbed()
                    && (!verify_manifest || target.present(&target.node, sys))
            })
        };
        if !current(&source.target, source.xbox) || !current(&source.reserved, source.keyboard) {
            return Err(OutputLoss::Device(
                "verified InputPlumber source changed".into(),
            ));
        }
        if verify_manifest {
            let targets = Targets::load(&self.selectors);
            if targets.0.get("xb360") != Some(&source.target)
                || targets.0.get("keyboard") != Some(&source.reserved)
            {
                return Err(OutputLoss::Device(
                    "verified InputPlumber source was replaced".into(),
                ));
            }
        }
        Ok(())
    }

    /// Present for one poll only, after a real Xbox overrun and a complete
    /// keyboard read extending through the Xbox snapshot.
    pub fn recovered_axes(&self) -> Option<[i32; 6]> {
        self.recovered_axes
    }

    pub(super) fn observing(&self, path: &Path) -> bool {
        self.opened.contains_key(path)
    }
    pub(super) fn remote_boundary(&self) -> bool {
        self.order.pending.is_empty() && self.opened.values().all(|device| device.frame.is_empty())
    }
    pub(super) fn remote_trusted(&self, proxy: bool) -> bool {
        self.failed.is_empty()
            && self.pair_ready()
            && (self.issued.is_none() || proxy)
            && (!proxy
                || ["inputplumber:xb360", "inputplumber:keyboard"]
                    .iter()
                    .all(|name| {
                        self.opened
                            .values()
                            .any(|d| d.info.path == *name && d.raw.is_grabbed())
                    }))
    }
    pub fn native_queue_drained(&self, source: &NativeSource) -> Result<bool, OutputLoss> {
        let mut fds = [&source.target, &source.reserved].map(|target| {
            crate::wake::readable(
                self.opened
                    .get(&target.node)
                    .map_or(-1, |device| device.raw.as_raw_fd()),
            )
        });
        crate::wake::wait(&mut fds, Some(Duration::ZERO))
            .map_err(|error| OutputLoss::Device(format!("check Xbox event backlog: {error}")))?;
        Ok(self.order.pending.is_empty()
            && fds.iter().all(|fd| fd.fd >= 0 && fd.revents == 0)
            && self
                .opened
                .values()
                .filter(|device| device.info.id == source.xbox || device.info.id == source.keyboard)
                .all(|device| device.frame.is_empty()))
    }

    pub fn configure(&mut self, selectors: Vec<DeviceSelector>) -> Vec<PhysicalEvent> {
        if self.selectors == selectors {
            return Vec::new();
        }
        self.selectors = selectors;
        self.detach()
    }

    pub fn calibrate(
        &mut self,
        id: u64,
        axis: Axis,
        calibration: AxisCalibration,
    ) -> Result<Vec<PhysicalEvent>, String> {
        if !calibration.valid(axis) {
            return Err(format!("invalid {axis:?} calibration"));
        }
        let device = self
            .opened
            .values_mut()
            .find(|device| device.info.id == id)
            .ok_or("input device disconnected")?;
        let (code, (_, previous)) = device
            .axes
            .iter()
            .find(|(_, (candidate, _))| *candidate == axis)
            .map(|(code, mapping)| (*code, *mapping))
            .ok_or("input device does not have this axis")?;
        device.axes.insert(code, (axis, calibration));
        let snapshot = match device.snapshot() {
            Ok(snapshot) => snapshot,
            Err(error) => {
                device.axes.insert(code, (axis, previous));
                return Err(format!("read calibration snapshot: {error}"));
            }
        };
        self.selectors[device.selector]
            .calibration
            .insert(axis, calibration);
        self.retire_reports();
        // A calibration update does not change the device ID used by the editor.
        Ok(vec![PhysicalEvent::Disconnect { device: id }, snapshot])
    }

    // The two fds have no common snapshot ioctl. Read the Xbox levels first,
    // then prove that the keyboard read covered that instant, in either fd
    // order. Only the worker may decide if these levels can still be forwarded.
    fn recover_pair(
        &mut self,
        mut preserve_keyboard: bool,
        out: &mut Vec<Result<PhysicalEvent, String>>,
    ) -> bool {
        let mut raw = Vec::new();
        let mut axes = None;
        for kind in ["xb360", "keyboard"] {
            let Some(device) = self
                .opened
                .values_mut()
                .find(|device| managed_kind(&self.selectors[device.selector]) == Some(kind))
            else {
                return false;
            };
            let Some(discarded) = drain_reports(&mut device.raw, &device.frame) else {
                return false;
            };
            if kind == "keyboard"
                && preserve_keyboard
                && !discarded
                && device.frame.is_empty()
                && !device.frame_retired
            {
                // Preserve complete modifier transitions, including a tap whose
                // final level is up. recover_managed_pair consumes these without
                // launching shortcuts. Never replay superseded Xbox reports.
                self.recovered_axes = axes;
                for (_, xbox, event) in self.order.pending.drain(..) {
                    if !xbox
                        && !matches!(
                            event,
                            PhysicalEvent::MappedFrameStart { .. }
                                | PhysicalEvent::MappedFrameEnd { .. }
                        )
                    {
                        out.push(Ok(event));
                    }
                }
                continue;
            }
            let xbox = self
                .mapped_sources
                .is_some_and(|ids| ids[0] == device.info.id);
            let Ok((snapshot, values)) = device.recover(xbox.then_some(&mut raw)) else {
                return false;
            };
            if kind == "xb360" {
                // KEY and ABS use separate ioctls. New input during either
                // read may leave us with levels that never coexisted.
                preserve_keyboard &= xbox && queue_empty(device.raw.as_fd());
                axes = Some(values);
            }
            out.push(Ok(snapshot));
        }
        self.order.clear();
        out.extend(raw.into_iter().map(Ok));
        true
    }

    pub fn poll(&mut self, now: Instant, modifier: Option<Button>, out: &mut worker::Batch) {
        debug_assert!(out.is_empty());
        self.recovered_axes = None;
        let mut recovered = Vec::new();
        if self.next_scan.is_none_or(|next| now >= next) {
            self.next_scan = Some(now + SCAN_INTERVAL);
            if !self.selectors.is_empty() {
                self.scan(out);
            }
        }
        self.order.begin();
        let mut lost = false;
        let mut overrun = false;
        let mut disconnected = false;
        let mut paired_clock = true;
        for device in self
            .opened
            .values()
            .filter(|d| managed_kind(&self.selectors[d.selector]).is_some())
        {
            paired_clock &= device.monotonic;
            if device
                .partial_since
                .is_some_and(|since| now.saturating_duration_since(since) >= HALF_FRAME_TIMEOUT)
            {
                lost = true;
            }
        }
        self.opened.retain(|path, device| {
            self.raw_events.clear();
            let managed = managed_kind(&self.selectors[device.selector]);
            let before = managed
                .and_then(|_| super::seat::monotonic_ns())
                .map(|ns| SystemTime::UNIX_EPOCH + Duration::from_micros(ns / 1000));
            match device.raw.fetch_events() {
                Ok(events) => self.raw_events.extend(events),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => (),
                Err(error) => {
                    disconnected |= managed.is_some();
                    out.push(Ok(PhysicalEvent::Disconnect {
                        device: device.info.id,
                    }));
                    if error.raw_os_error() != Some(libc::ENODEV) {
                        out.push(Err(format!("read {}: {error}", path.display())));
                    }
                    return false;
                }
            }
            let clock = if device.monotonic && !self.raw_events.is_empty() {
                EventClock::sample()
            } else {
                None
            };
            if self.raw_events.iter().any(|event| {
                matches!(
                    event.destructure(),
                    EventSummary::Synchronization(_, SynchronizationCode::SYN_DROPPED, _)
                )
            }) {
                if managed.is_some() {
                    overrun = true;
                    lost |= drain_reports(&mut device.raw, &self.raw_events).is_none();
                    // Even an all-up keyboard snapshot can hide a complete
                    // modifier tap. Retire the edge stream until we read levels.
                    device.frame_retired = true;
                    device.frame.clear();
                    device.partial_since = None;
                    device.last_stamp = None;
                    return true;
                }
                return resynchronize(device, path, &mut self.generation, out);
            }
            if let Some(kind) = managed {
                let xbox = kind == "xb360";
                // A partially timed pair cannot supply evidence for a
                // chassis hold. Decoded ordinary buttons are still usable.
                let clock = clock.filter(|_| paired_clock);
                let mapped = self
                    .mapped_sources
                    .is_some_and(|ids| ids.contains(&device.info.id));
                let id = device.info.id;
                let read = !self.raw_events.is_empty();
                if device.frame_retired {
                    // Do not migrate a buffered edge to a new lease. Read
                    // levels once the report is complete, without new presses.
                    if read && drain_reports(&mut device.raw, &self.raw_events).is_none() {
                        lost = true;
                        return true;
                    }
                    return match device.recover((mapped && xbox).then_some(&mut recovered)) {
                        Ok((snapshot, _)) => {
                            out.push(Ok(snapshot));
                            true
                        }
                        Err(_) => resynchronize(device, path, &mut self.generation, out),
                    };
                }
                for event in self.raw_events.drain(..) {
                    let at = event.timestamp();
                    if device.monotonic
                        && (device.last_stamp.is_some_and(|last| last > at)
                            || at.duration_since(SystemTime::UNIX_EPOCH).is_err()
                            || clock
                                .is_some_and(|sample| at > SystemTime::UNIX_EPOCH + sample.stamp))
                    {
                        lost = true;
                        break;
                    }
                    device.last_stamp = Some(at);
                    if !matches!(
                        event.destructure(),
                        EventSummary::Synchronization(_, SynchronizationCode::SYN_REPORT, _)
                    ) {
                        if device.frame.len() == MAX_MAPPED_REPORT {
                            lost = true;
                            break;
                        }
                        device.partial_since.get_or_insert(now);
                        device.frame.push(event);
                        continue;
                    }
                    if device.frame.is_empty() {
                        continue;
                    }
                    // A wall clock can jump between reports. Keep fd order,
                    // never compare it to the other node's monotonic stamps.
                    let at = if paired_clock {
                        at
                    } else {
                        SystemTime::UNIX_EPOCH
                    };
                    self.order.pending.push((
                        at,
                        xbox,
                        PhysicalEvent::MappedFrameStart { device: id },
                    ));
                    let mut frame = std::mem::take(&mut device.frame);
                    for input in frame.drain(..) {
                        decode_managed(
                            device,
                            input,
                            at,
                            clock,
                            xbox,
                            mapped,
                            &mut self.order.pending,
                        );
                    }
                    device.frame = frame;
                    device.partial_since = None;
                    self.order.pending.push((
                        at,
                        xbox,
                        PhysicalEvent::MappedFrameEnd { device: id },
                    ));
                }
                if paired_clock {
                    let mut fd = [crate::wake::readable(device.raw.as_raw_fd())];
                    let drained = !read
                        || crate::wake::wait(&mut fd, Some(Duration::ZERO)).is_ok()
                            && fd[0].revents == 0;
                    if let Some(before) = before {
                        self.order.observe(
                            before,
                            device.last_stamp,
                            drained,
                            device
                                .frame
                                .first()
                                .zip(device.partial_since)
                                .map(|(event, since)| (event.timestamp(), since)),
                            (!xbox).then_some(id),
                        );
                    } else {
                        lost = true;
                    }
                }
            } else {
                for event in self.raw_events.drain(..) {
                    let stamp = event.timestamp();
                    device.decode(event.destructure(), |event| {
                        out.push(Ok(timed(event, stamp, clock)))
                    });
                }
            }
            true
        });
        // A login grant covers a pair. Never expose one half (even Home or a
        // keyboard shortcut) while the other half cannot be grabbed. Carry
        // only disconnects/errors across this boundary and retry at scan cadence.
        if !self.pair_ready() {
            self.order.clear();
            out.retain(|ev| matches!(ev, Err(_) | Ok(PhysicalEvent::Disconnect { .. })));
            for (_, device) in std::mem::take(&mut self.opened) {
                out.push(Ok(PhysicalEvent::Disconnect {
                    device: device.info.id,
                }));
            }
            return;
        }
        if disconnected {
            // Without a seat lease the surviving fd is still valid. Revoke
            // the missing source and retire its pair's queued reports only.
            self.retire_reports();
            return;
        }
        if !paired_clock && !lost && !overrun {
            overrun = unordered_conflict(&self.order.pending, modifier, |xbox| {
                let kind = if xbox { "xb360" } else { "keyboard" };
                self.opened.values().any(|device| {
                    managed_kind(&self.selectors[device.selector]) == Some(kind)
                        && device.frame.is_empty()
                        && !device.frame_retired
                        && queue_empty(device.raw.as_fd())
                })
            });
        }
        if overrun && !lost {
            // Preserve keyboard history only with a verified read boundary.
            if self.recover_pair(paired_clock && self.mapped_sources.is_some(), out) {
                return;
            }
            lost = true;
        }
        if lost || !self.order.publish(out) {
            self.order.clear();
            // Discard both halves together. Reopening reads levels, with all
            // held controls blocked. No raw HAT can escape ahead of its Fn.
            self.opened.retain(|_, device| {
                if managed_kind(&self.selectors[device.selector]).is_none() {
                    return true;
                }
                out.push(Ok(PhysicalEvent::Disconnect {
                    device: device.info.id,
                }));
                false
            });
            self.next_scan = None;
            return;
        }
        // Physical release barrier only. Retired reports never authorize output.
        out.extend(recovered.into_iter().map(Ok));
    }

    fn scan(&mut self, out: &mut Vec<Result<PhysicalEvent, String>>) {
        let sys = Path::new(SYS_INPUT);
        let loaded;
        let targets = match &self.issued {
            Some(t) => t,
            None => {
                loaded = Targets::load(&self.selectors);
                &loaded
            }
        };
        let selectors = &self.selectors;
        let Ok(paths) = scan_paths(selectors, targets, || {
            Ok(fs::read_dir("/dev/input")?
                .flatten()
                .map(|entry| entry.path()))
        }) else {
            return;
        };
        self.failed.retain(|path| paths.contains(path));
        self.opened.retain(|path, device| {
            let same = paths.contains(path)
                && fs::metadata(path).is_ok_and(|meta| NodeId::from(meta) == device.identity)
                && selector_path(path, &selectors[device.selector], targets, sys);
            if !same {
                if managed_kind(&selectors[device.selector]).is_some() {
                    self.order.clear();
                }
                out.push(Ok(PhysicalEvent::Disconnect {
                    device: device.info.id,
                }));
            }
            same
        });
        for path in paths {
            if self.opened.contains_key(&path) {
                continue;
            }
            // Opening unrelated evdev nodes can wake I2C sensors and block
            // the output thread for hundreds of milliseconds. Use sysfs as
            // a negative filter only. Always verify the opened fd again.
            if !candidate(&path, &self.selectors, targets, sys) {
                continue;
            }
            let raw = match RawDevice::open(&path) {
                Ok(raw) => raw,
                Err(error) => {
                    if self.selectors.iter().any(|selector| {
                        selector
                            .path
                            .as_ref()
                            .is_some_and(|_| selector_path(&path, selector, targets, sys))
                    }) && self.failed.insert(path.clone())
                    {
                        out.push(Err(format!("open {}: {error}", path.display())));
                    }
                    continue;
                }
            };
            if raw.name() == Some(VIRTUAL_NAME) {
                continue;
            }
            let Ok(meta) = fs::metadata(format!("/proc/self/fd/{}", raw.as_raw_fd())) else {
                continue;
            };
            if !meta.file_type().is_char_device() {
                continue;
            }
            let identity = NodeId::from(meta);
            if !fs::metadata(&path).is_ok_and(|meta| NodeId::from(meta) == identity) {
                continue;
            }
            let Some((index, selector)) =
                self.selectors.iter().enumerate().find(|(_, selector)| {
                    matches(&raw, selector)
                        && selector_path(&path, selector, targets, sys)
                        && targets
                            .target(selector)
                            .is_none_or(|target| target.identity == identity)
                })
            else {
                continue;
            };
            self.generation += 1;
            match Device::open(&path, raw, identity, selector, index, self.generation).and_then(
                |mut device| {
                    let snapshot = device.snapshot()?;
                    Ok((device, snapshot))
                },
            ) {
                Ok((device, snapshot)) => {
                    self.failed.remove(&path);
                    self.opened.insert(path, device);
                    out.push(Ok(snapshot));
                }
                Err(error) if self.failed.insert(path.clone()) => {
                    out.push(Err(format!("activate {}: {error}", path.display())))
                }
                Err(_) => (),
            }
        }
    }
}

fn scan_paths<I: Iterator<Item = PathBuf>>(
    selectors: &[DeviceSelector],
    targets: &Targets,
    discover: impl FnOnce() -> io::Result<I>,
) -> io::Result<BTreeSet<PathBuf>> {
    // The supervisor already identified the exact managed nodes. Retain the
    // identity and grab checks in scan even when discovery is unnecessary.
    let mut paths: BTreeSet<_> = selectors
        .iter()
        .filter_map(|selector| targets.target(selector).map(|target| target.node.clone()))
        .collect();
    if selectors
        .iter()
        .any(|selector| managed_kind(selector).is_none())
    {
        paths.extend(discover()?.filter(|path| is_event(path)));
    }
    Ok(paths)
}

fn candidate(path: &Path, selectors: &[DeviceSelector], targets: &Targets, sys: &Path) -> bool {
    let Some(event) = path.file_name() else {
        return false;
    };
    let mut name = None;
    selectors.iter().any(|s| {
        if !selector_path(path, s, targets, sys) {
            return false;
        }
        if s.name.is_empty() {
            return s.path.is_some();
        }
        let name = name
            .get_or_insert_with(|| fs::read_to_string(sys.join(event).join("device/name")).ok());
        name.as_deref()
            .is_some_and(|n| n.trim_end_matches(['\r', '\n']) == s.name)
    })
}

fn matches(device: &RawDevice, selector: &DeviceSelector) -> bool {
    let id = device.input_id();
    // A wildcard is never a valid source. A stable path alone is explicit selection.
    (!selector.name.is_empty() || selector.path.is_some())
        && (selector.name.is_empty() || device.name() == Some(selector.name.as_str()))
        && selector.vendor.is_none_or(|vendor| id.vendor() == vendor)
        && selector
            .product
            .is_none_or(|product| id.product() == product)
}

fn selector_path(path: &Path, selector: &DeviceSelector, targets: &Targets, sys: &Path) -> bool {
    if managed_kind(selector).is_some() {
        return targets
            .target(selector)
            .is_some_and(|target| target.present(path, sys));
    }
    selector
        .path
        .as_deref()
        .is_none_or(|source| path_matches(path, source, sys))
}

fn path_matches(path: &Path, source: &str, sys: &Path) -> bool {
    let source = Path::new(source);
    if fs::canonicalize(source).is_ok_and(|candidate| candidate == path) {
        return true;
    }
    source.starts_with("/sys/devices")
        && fs::canonicalize(
            sys.join(path.file_name().unwrap_or_default())
                .join("device"),
        )
        .is_ok_and(|candidate| candidate.starts_with(source))
}

fn is_event(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| numbered(name, "event"))
}

fn numbered(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix).is_some_and(|suffix| {
        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
    })
}

fn hat_button(axis: usize, value: i32) -> Option<Button> {
    match (axis, value.signum()) {
        (0, -1) => Some(Button::Left),
        (0, 1) => Some(Button::Right),
        (1, -1) => Some(Button::Up),
        (1, 1) => Some(Button::Down),
        _ => None,
    }
}

pub(super) fn default_button(button: Button) -> Option<u16> {
    Some(match button {
        // xpad exposes X as BTN_X (alias of BTN_NORTH) and Y as BTN_Y (BTN_WEST).
        Button::South => 0x130,
        Button::East => 0x131,
        Button::West => 0x133,
        Button::North => 0x134,
        Button::LeftShoulder => 0x136,
        Button::RightShoulder => 0x137,
        Button::LeftTrigger => 0x138,
        Button::RightTrigger => 0x139,
        Button::Select => 0x13a,
        Button::Start => 0x13b,
        Button::Home => 0x13c,
        Button::LeftStick => 0x13d,
        Button::RightStick => 0x13e,
        Button::Up => 0x220,
        Button::Down => 0x221,
        Button::Left => 0x222,
        Button::Right => 0x223,
        Button::BackLeft
        | Button::BackRight
        | Button::QuickAccess
        | Button::Share
        | Button::Dots
        | Button::Extra => return None,
    })
}

pub(super) fn default_axis(axis: Axis) -> u16 {
    match axis {
        Axis::LeftX => 0,
        Axis::LeftY => 1,
        Axis::LeftTrigger => 2,
        Axis::RightX => 3,
        Axis::RightY => 4,
        Axis::RightTrigger => 5,
    }
}

#[cfg(test)]
mod filter_tests {
    use super::*;

    const MODIFIER: Option<Button> = Some(Button::BackLeft);

    #[test]
    fn unordered_isolated_edges_do_not_retire_the_pair() {
        for (xbox, button) in [(true, Button::Up), (false, Button::BackLeft)] {
            for pressed in [true, false] {
                let events = [(
                    SystemTime::UNIX_EPOCH,
                    xbox,
                    PhysicalEvent::Buffered {
                        device: if xbox { 1 } else { 2 },
                        at: Instant::now(),
                        sample: DeviceSample::Button { button, pressed },
                    },
                )];
                assert!(
                    !unordered_conflict(&events, MODIFIER, |peer| peer != xbox),
                    "{button:?} {pressed}"
                );
                assert!(unordered_conflict(&events, MODIFIER, |_| false));
            }
        }
    }

    #[test]
    fn an_unclocked_stick_report_cannot_prove_its_fn_layer() {
        let mut reports = [
            (
                SystemTime::UNIX_EPOCH,
                false,
                PhysicalEvent::Button {
                    device: 1,
                    button: Button::BackLeft,
                    pressed: true,
                },
            ),
            (
                SystemTime::UNIX_EPOCH,
                true,
                PhysicalEvent::Axis {
                    device: 2,
                    axis: Axis::LeftX,
                    raw: 2000,
                    normalized: 0.06,
                },
            ),
        ];
        for _ in 0..2 {
            assert!(unordered_conflict(&reports, MODIFIER, |xbox| xbox));
            assert!(unordered_conflict(&reports, MODIFIER, |_| false));
            // An unread paired node may carry the independent direction key,
            // including when the layout has disabled its Fn source.
            assert!(unordered_conflict(&reports, None, |_| false));
            reports.reverse();
        }
    }

    #[test]
    fn unclocked_layout_must_honor_a_trigger_modifier_and_extra_override() {
        let reports = [
            (
                SystemTime::UNIX_EPOCH,
                false,
                PhysicalEvent::Button {
                    device: 1,
                    button: Button::Extra,
                    pressed: true,
                },
            ),
            (
                SystemTime::UNIX_EPOCH,
                true,
                PhysicalEvent::Axis {
                    device: 2,
                    axis: Axis::RightTrigger,
                    raw: 200,
                    normalized: 0.78,
                },
            ),
        ];
        for modifier in [Button::Extra, Button::RightTrigger] {
            assert!(unordered_conflict(&reports, Some(modifier), |_| { true }));
        }
        assert!(!unordered_conflict(&reports, MODIFIER, |_| true));
    }

    #[test]
    fn unordered_reports_never_guess_a_cross_node_chord() {
        use std::{io::Write, os::unix::net::UnixStream};
        let (mut writer, reader) = UnixStream::pair().unwrap();
        let idle = |_| queue_empty(reader.as_fd());
        let key = |xbox, button| {
            (
                SystemTime::UNIX_EPOCH,
                xbox,
                PhysicalEvent::Button {
                    device: if xbox { 1 } else { 2 },
                    button,
                    pressed: true,
                },
            )
        };
        let mut reports = [key(true, Button::Up), key(false, Button::BackLeft)];
        for _ in 0..2 {
            assert!(unordered_conflict(&reports, MODIFIER, idle));
            assert!(!unordered_conflict(&reports[..1], MODIFIER, idle));
            reports.reverse();
        }
        writer.write_all(&[1]).unwrap();
        assert!(unordered_conflict(&reports[..1], MODIFIER, idle));
        assert!(unordered_conflict(&reports[1..], MODIFIER, idle));
        assert!(unordered_conflict(
            &[key(true, Button::South)],
            MODIFIER,
            idle
        ));
        drop(writer);
        assert!(!idle(false));
    }

    #[test]
    fn repeated_axis_reports_reuse_the_warmed_output_batch() {
        let mut devices = Devices::new(Vec::new());
        let mut out = worker::Batch::new();
        let now = Instant::now();
        for raw in 1..=32 {
            let capacity = out.capacity();
            devices.order.pending.push((
                SystemTime::UNIX_EPOCH,
                true,
                PhysicalEvent::Axis {
                    device: 1,
                    axis: Axis::LeftX,
                    raw,
                    normalized: raw as f32 / 32767.,
                },
            ));
            devices.poll(now, None, &mut out);
            assert!(
                matches!(out.as_slice(),[Ok(PhysicalEvent::ReportGroup(Some(_))), Ok(PhysicalEvent::Axis {raw:value,..}), Ok(PhysicalEvent::ReportGroup(None))] if *value == raw)
            );
            if raw > 1 {
                assert_eq!(out.capacity(), capacity);
            }
            out.clear();
        }
    }

    #[test]
    fn native_snapshot_restores_levels_without_synthesizing_shortcut_edges() {
        let mut keys = evdev::AttributeSet::new();
        keys.insert(KeyCode(304));
        keys.insert(KeyCode(316)); // Guide must never be forwarded.
        let mut report = Vec::new();
        native_snapshot(
            17,
            &keys,
            |code| if code == 2 { 190 } else { 0 },
            &mut report,
        );
        let mut controls = gamepad::Controls::default();
        controls.update(1, 305, 1);
        controls.update(3, 0, 16000);
        controls.update(3, HAT_Y, -1);
        let mut changed = Vec::new();
        for event in report {
            let PhysicalEvent::NativeControl {
                device,
                kind,
                code,
                value,
            } = event
            else {
                panic!("snapshot must not generate shortcut presses");
            };
            assert_eq!(device, 17);
            assert!(gamepad::Controls::accepts(kind, code, value));
            if controls.update(kind, code, value) {
                changed.push((kind, code, value));
            }
        }
        assert_eq!(
            changed,
            [
                (1, 304, 1),
                (1, 305, 0),
                (3, 0, 0),
                (3, 2, 190),
                (3, HAT_Y, 0)
            ]
        );
    }

    #[test]
    fn managed_scan_uses_only_leased_paths_and_direct_selectors_still_discover() {
        use std::cell::Cell;

        let targets = Targets::parse(concat!(
            "keyboard event9 /sys/devices/virtual/input/input11/event9 3 42 2\n",
            "xb360 event12 /sys/devices/virtual/input/input51/event12 3 43 3\n",
        ))
        .unwrap();
        let mut selectors = ["keyboard", "xb360"]
            .map(|kind| DeviceSelector {
                path: Some(format!("inputplumber:{kind}")),
                ..Default::default()
            })
            .to_vec();
        let examined = Cell::new(0);
        let discover = || {
            Ok((0..64).map(|index| {
                examined.set(examined.get() + 1);
                PathBuf::from(format!("/dev/input/event{index}"))
            }))
        };
        assert_eq!(
            scan_paths(&selectors, &targets, discover).unwrap(),
            BTreeSet::from(["/dev/input/event9", "/dev/input/event12"].map(PathBuf::from))
        );
        assert!(scan_paths(&selectors, &Targets::default(), discover)
            .unwrap()
            .is_empty());
        assert_eq!(examined.get(), 0);

        selectors.push(DeviceSelector {
            name: "External controller".into(),
            ..Default::default()
        });
        let candidates = scan_paths(&selectors, &targets, discover).unwrap();
        assert_eq!(examined.get(), 64);
        assert_eq!(candidates.len(), 64);
        assert!(candidates.contains(Path::new("/dev/input/event42")));
    }

    #[test]
    fn device_press_uses_the_input_stamp_even_when_the_frame_was_read_later() {
        let now = Instant::now();
        let stamp = SystemTime::UNIX_EPOCH + Duration::from_secs(3);
        let clock = EventClock {
            now,
            stamp: Duration::from_millis(3020),
        };
        let edge = || PhysicalEvent::Button {
            device: 7,
            button: Button::QuickAccess,
            pressed: true,
        };
        assert!(matches!(timed(edge(), stamp, Some(clock)),
            PhysicalEvent::Timed { at, device: 7, .. } if at + Duration::from_millis(20) == now));
        assert!(matches!(
            timed(edge(), stamp, None),
            PhysicalEvent::Button { .. }
        ));
        assert!(matches!(
            timed(edge(), stamp + Duration::from_secs(1), Some(clock)),
            PhysicalEvent::Button { .. }
        ));
    }

    #[test]
    fn polling_does_not_open_unrelated_devices() {
        let sys = std::env::temp_dir().join(format!("wdeck-devices-{}", std::process::id()));
        fs::create_dir(&sys).unwrap();
        let dev = sys.join("event9/device");
        fs::create_dir_all(&dev).unwrap();
        let selectors = [DeviceSelector {
            name: "InputPlumber Keyboard".into(),
            ..Default::default()
        }];
        let path = Path::new("/dev/input/event9");
        let targets = Targets::default();
        assert!(!candidate(path, &selectors, &targets, &sys));
        fs::write(dev.join("name"), "pmic_pwrkey\n").unwrap();
        assert!(!candidate(path, &selectors, &targets, &sys));
        fs::write(dev.join("name"), "InputPlumber Keyboard\n").unwrap();
        assert!(candidate(path, &selectors, &targets, &sys));
        assert!(!candidate(
            path,
            &[DeviceSelector::default()],
            &targets,
            &sys
        ));
        fs::remove_dir_all(sys).unwrap();
    }

    #[test]
    fn inputplumber_target_manifest_binds_unique_virtual_nodes() {
        let manifest = concat!(
            "keyboard event9 /sys/devices/virtual/input/input11/event9 3 42 2\n",
            "xb360 event12 /sys/devices/virtual/input/input51/event12 3 43 3\n",
        );
        let targets = Targets::parse(manifest).unwrap();
        let selector = DeviceSelector {
            name: "Microsoft X-Box 360 pad".into(),
            path: Some("inputplumber:xb360".into()),
            ..Default::default()
        };
        assert_eq!(
            targets.target(&selector).unwrap().node,
            Path::new("/dev/input/event12")
        );
        assert!(Targets::parse(&manifest.replace("input51/event12", "input51/event13")).is_none());
        assert!(Targets::parse(&manifest.replace("event12", "event9")).is_none());
        assert!(Targets::parse(&manifest.replace("/virtual/", "/platform/")).is_none());
        assert!(Targets::parse(&manifest.replace("xb360 ", "keyboard ")).is_none());
        assert!(!selector_path(
            Path::new("/dev/input/event12"),
            &selector,
            &Targets::default(),
            Path::new(SYS_INPUT),
        ));
    }

    #[test]
    fn replacement_sysfs_or_device_node_revokes_matching_target() {
        use std::os::unix::fs::symlink;
        let sys = std::env::temp_dir().join(format!("wdeck-targets-{}", std::process::id()));
        fs::create_dir(&sys).unwrap();
        let original = sys.join("original");
        let replacement = sys.join("replacement");
        fs::create_dir(&original).unwrap();
        fs::create_dir(&replacement).unwrap();
        let node = PathBuf::from("/dev/null");
        let mut target = Target {
            sys_event: original.clone(),
            identity: fs::symlink_metadata(&node).unwrap().into(),
            node,
        };
        symlink(&original, sys.join("null")).unwrap();
        assert!(target.present(&target.node, &sys));
        target.identity.inode += 1;
        assert!(!target.present(&target.node, &sys));
        target.identity.inode -= 1;
        fs::remove_file(sys.join("null")).unwrap();
        symlink(&replacement, sys.join("null")).unwrap();
        assert!(!target.present(&target.node, &sys));
        fs::remove_dir_all(sys).unwrap();
    }
}
