use crate::*;
use evdev::{
    raw_stream::RawDevice, AbsoluteAxisCode, EventSummary, InputEvent, KeyCode, SynchronizationCode,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Read as _},
    os::{
        fd::AsRawFd,
        unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

pub(super) const VIRTUAL_NAME: &str = "wDeck Virtual Gamepad";
const SCAN_INTERVAL: Duration = Duration::from_millis(750);
const HAT_X: u16 = 0x10;
const HAT_Y: u16 = 0x11;
const MANAGED_TARGET: &str = "inputplumber:";
const SYS_INPUT: &str = "/sys/class/input";
const RELEASE_WAIT: Duration = Duration::from_millis(60);
const MAX_CENTER_TOLERANCE: i64 = 256;
const IDENTITY_RECHECK: Duration = Duration::from_millis(50);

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
struct Targets(BTreeMap<String, Target>);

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
        let uid = unsafe { libc::geteuid() };
        if !root.is_absolute()
            || !fs::symlink_metadata(&root)
                .is_ok_and(|meta| meta.is_dir() && meta.uid() == uid && meta.mode() & 0o077 == 0)
        {
            return Self::default();
        }
        let Ok(file) = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(root.join("controller-targets"))
        else {
            return Self::default();
        };
        const MAX: u64 = 512;
        if !file.metadata().is_ok_and(|meta| {
            meta.is_file() && meta.uid() == uid && meta.mode() & 0o077 == 0 && meta.len() <= MAX
        }) {
            return Self::default();
        }
        let mut value = String::new();
        if file.take(MAX + 1).read_to_string(&mut value).is_err() || value.len() as u64 > MAX {
            return Self::default();
        }
        Self::parse(&value).unwrap_or_default()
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

struct Device {
    raw: RawDevice,
    info: DeviceInfo,
    identity: NodeId,
    keys: BTreeMap<u16, Button>,
    axes: BTreeMap<u16, (Axis, AxisCalibration)>,
    hat: [Option<Button>; 2],
    has_hat: [bool; 2],
    selector: usize,
    reset_keys: BTreeSet<u16>,
    reset_axes: BTreeMap<u16, AxisReset>,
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
        set_nonblocking(&raw)?;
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
        let mut device = Self {
            raw,
            info,
            identity,
            keys,
            axes,
            hat: [None; 2],
            has_hat,
            selector: selector_index,
            reset_keys: BTreeSet::new(),
            reset_axes: BTreeMap::new(),
        };
        device.raw.grab()?;
        Ok(device)
    }

    fn snapshot(&mut self) -> io::Result<PhysicalEvent> {
        let keys = self.raw.get_key_state()?;
        let mut held = Vec::new();
        for (&code, &button) in &self.keys {
            if keys.contains(KeyCode(code)) {
                held.push(button);
            }
        }
        let mut axes = [0.0; 6];
        // Key-only InputPlumber targets, including the reserved-key keyboard,
        // have no absolute state to query or resynchronize.
        if !self.axes.is_empty() || self.has_hat.iter().any(|present| *present) {
            let abs = self.raw.get_abs_state()?;
            for (index, code) in [HAT_X, HAT_Y].into_iter().enumerate() {
                self.hat[index] = self.has_hat[index]
                    .then(|| hat_button(index, abs[usize::from(code)].value))
                    .flatten();
                held.extend(self.hat[index]);
            }
            for (&code, &(axis, calibration)) in &self.axes {
                axes[axis.index()] = calibration.normalize(axis, abs[usize::from(code)].value);
            }
        }
        Ok(PhysicalEvent::Connect {
            info: self.info.clone(),
            held,
            axes,
        })
    }

    fn discard_events(&mut self) -> io::Result<()> {
        for _ in 0..16 {
            match self.raw.fetch_events() {
                Ok(events) => {
                    let _ = events.count();
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::other("Xbox event backlog did not drain"))
    }

    fn decode(&mut self, event: EventSummary, mut output: impl FnMut(PhysicalEvent)) {
        let device = self.info.id;
        match event {
            EventSummary::Key(_, code, value @ (0 | 1)) => {
                if let Some(&button) = self.keys.get(&code.0) {
                    if self.reset_keys.contains(&code.0) {
                        if value == 0 {
                            return;
                        }
                        // A new down edge follows the kernel's reset. Retire the old
                        // held state before delivering the new physical press.
                        self.reset_keys.remove(&code.0);
                        output(PhysicalEvent::Button {
                            device,
                            button,
                            pressed: false,
                        });
                    }
                    output(PhysicalEvent::Button {
                        device,
                        button,
                        pressed: value == 1,
                    });
                }
            }
            EventSummary::AbsoluteAxis(_, code, raw) => {
                if let Some(reset) = self.reset_axes.get_mut(&code.0) {
                    if reset.suppress(raw) {
                        return;
                    }
                    if matches!(code.0, HAT_X | HAT_Y) {
                        let index = usize::from(code.0 == HAT_Y);
                        if let Some(button) = self.hat[index].take() {
                            output(PhysicalEvent::Button {
                                device,
                                button,
                                pressed: false,
                            });
                        }
                    }
                    self.reset_axes.remove(&code.0);
                }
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

struct AxisReset {
    neutral: i32,
    echo_pending: bool,
}

impl AxisReset {
    fn suppress(&mut self, raw: i32) -> bool {
        raw == self.neutral && std::mem::take(&mut self.echo_pending)
    }
}

#[derive(Default)]
struct Controls {
    keys: BTreeSet<u16>,
    axes: BTreeMap<u16, i32>,
}

impl Controls {
    fn read(raw: &RawDevice) -> io::Result<Self> {
        let keys = raw.get_key_state()?.iter().map(|code| code.0).collect();
        let abs = raw.get_abs_state()?;
        let axes = raw
            .supported_absolute_axes()
            .into_iter()
            .flatten()
            .filter_map(|code| {
                let state = abs[usize::from(code.0)];
                let (neutral, tolerance) = match code.0 {
                    0 | 1 | 3 | 4 => (
                        if state.minimum < 0 && state.maximum > 0 {
                            0
                        } else {
                            ((i64::from(state.minimum) + i64::from(state.maximum)) / 2) as i32
                        },
                        ((i64::from(state.maximum) - i64::from(state.minimum)) / 200)
                            .clamp(0, MAX_CENTER_TOLERANCE),
                    ),
                    2 | 5 => (state.minimum, 0),
                    HAT_X | HAT_Y => (0, 0),
                    _ => return None,
                };
                (i64::from(state.value).abs_diff(i64::from(neutral)) > tolerance as u64)
                    .then_some((code.0, neutral))
            })
            .collect();
        Ok(Self { keys, axes })
    }

    fn idle(&self) -> bool {
        self.keys.is_empty() && self.axes.is_empty()
    }

    fn release_events(&self) -> Vec<InputEvent> {
        self.keys
            .iter()
            .map(|&code| InputEvent::new(1, code, 0))
            .chain(
                self.axes
                    .iter()
                    .map(|(&code, &value)| InputEvent::new(3, code, value)),
            )
            .chain([InputEvent::new(0, 0, 0)])
            .collect()
    }
}

struct Passthrough {
    target: Target,
    keyboard: Target,
    released: bool,
    next_manifest_check: Instant,
    next_identity_check: Instant,
}

pub(super) struct Devices {
    selectors: Vec<DeviceSelector>,
    opened: BTreeMap<PathBuf, Device>,
    next_scan: Option<Instant>,
    failed: BTreeSet<PathBuf>,
    generation: u64,
    passthrough: Option<Passthrough>,
    recovering_xbox: bool,
    disconnected: Vec<u64>,
}

impl Devices {
    pub fn new(selectors: Vec<DeviceSelector>) -> Self {
        Self {
            selectors,
            opened: BTreeMap::new(),
            next_scan: None,
            failed: BTreeSet::new(),
            generation: 0,
            passthrough: None,
            recovering_xbox: false,
            disconnected: Vec::new(),
        }
    }

    pub fn any(&self) -> bool {
        !self.opened.is_empty()
    }

    pub fn request_passthrough(&mut self) -> Result<(), String> {
        if self.passthrough.is_some() || self.recovering_xbox {
            return Ok(());
        }
        let targets = Targets::load(&self.selectors);
        let target = targets
            .0
            .get("xb360")
            .ok_or("verified Xbox target unavailable")?;
        let device = self
            .opened
            .get(&target.node)
            .ok_or("Xbox target is not grabbed")?;
        let id = device.raw.input_id();
        let flags = unsafe { libc::fcntl(device.raw.as_raw_fd(), libc::F_GETFL) };
        if !target.present(&target.node, Path::new(SYS_INPUT))
            || device.identity != target.identity
            || managed_kind(&self.selectors[device.selector]) != Some("xb360")
            || id.vendor() != 0x045e
            || id.product() != 0x028e
            || !device.raw.is_grabbed()
            || flags < 0
            || flags & libc::O_ACCMODE != libc::O_RDWR
        {
            return Err("Xbox target is not a verified writable InputPlumber device".into());
        }
        let keyboard = targets
            .0
            .get("keyboard")
            .ok_or("verified InputPlumber keyboard unavailable")?;
        if !self.opened.get(&keyboard.node).is_some_and(|device| {
            device.identity == keyboard.identity
                && managed_kind(&self.selectors[device.selector]) == Some("keyboard")
                && device.raw.is_grabbed()
                && keyboard.present(&keyboard.node, Path::new(SYS_INPUT))
        }) {
            return Err("reserved-key InputPlumber keyboard is not grabbed".into());
        }
        self.passthrough = Some(Passthrough {
            target: target.clone(),
            keyboard: keyboard.clone(),
            released: false,
            next_manifest_check: Instant::now(),
            next_identity_check: Instant::now(),
        });
        Ok(())
    }

    pub fn maintain_passthrough(
        &mut self,
        now: Instant,
        verify_focus: impl FnOnce(bool) -> Result<(), String>,
    ) -> Result<(), String> {
        let Some(lease) = &mut self.passthrough else {
            return Ok(());
        };
        let device = self
            .opened
            .get_mut(&lease.target.node)
            .ok_or("Xbox target disconnected")?;
        let release = !lease.released
            && Controls::read(&device.raw)
                .map_err(|e| format!("read Xbox state: {e}"))?
                .idle();
        if release || now >= lease.next_identity_check {
            let sys = Path::new(SYS_INPUT);
            if !lease.target.present(&lease.target.node, sys)
                || !lease.keyboard.present(&lease.keyboard.node, sys)
            {
                return Err("InputPlumber target identity changed".into());
            }
            lease.next_identity_check = now + IDENTITY_RECHECK;
        }
        if release || now >= lease.next_manifest_check {
            let targets = Targets::load(&self.selectors);
            if targets.0.get("xb360") != Some(&lease.target)
                || targets.0.get("keyboard") != Some(&lease.keyboard)
            {
                return Err("InputPlumber controller lease changed".into());
            }
            lease.next_manifest_check = now + SCAN_INTERVAL;
        }
        verify_focus(release)?;
        if release {
            device
                .raw
                .ungrab()
                .map_err(|e| format!("release Xbox grab: {e}"))?;
            lease.released = true;
        }
        Ok(())
    }

    pub fn has_passthrough(&self) -> bool {
        self.passthrough.is_some()
    }

    pub fn revoke_passthrough(&mut self, wait: bool) -> Result<Vec<PhysicalEvent>, String> {
        let Some(lease) = self.passthrough.take().filter(|lease| lease.released) else {
            return Ok(Vec::new());
        };
        let Some(device) = self.opened.get_mut(&lease.target.node) else {
            return Err("released Xbox target disconnected".into());
        };
        let deadline = Instant::now() + if wait { RELEASE_WAIT } else { Duration::ZERO };
        let reset = (|| -> io::Result<_> {
            let mut controls = Controls::read(&device.raw)?;
            while !controls.idle() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(4));
                controls = Controls::read(&device.raw)?;
            }
            if controls.idle() {
                return Ok(None);
            }
            let verified = Targets::load(&self.selectors).0.get("xb360") == Some(&lease.target)
                && lease
                    .target
                    .present(&lease.target.node, Path::new(SYS_INPUT));
            if !verified {
                return Err(io::Error::other(
                    "Xbox identity changed before neutralization",
                ));
            }
            // Retire old events. Seed the engine with real held state and ignore
            // the artificial report that the same fd receives back from evdev.
            device.discard_events()?;
            let snapshot = device.snapshot()?;
            controls = Controls::read(&device.raw)?;
            if controls.idle() {
                return Ok(None);
            }
            let events = controls.release_events();
            device.reset_keys.extend(controls.keys);
            device
                .reset_axes
                .extend(controls.axes.into_iter().map(|(code, neutral)| {
                    (
                        code,
                        AxisReset {
                            neutral,
                            echo_pending: true,
                        },
                    )
                }));
            device.raw.send_events(&events)?;
            Ok(Some(snapshot))
        })();
        // Reacquire even if inspection or neutralization failed.
        if let Err(error) = device.raw.grab() {
            let id = device.info.id;
            self.forget_failed_xbox(lease.target.node, id);
            return Err(format!("reacquire Xbox grab: {error}"));
        }
        let mut snapshot = reset
            .and_then(|snapshot| match snapshot {
                Some(snapshot) => Ok(snapshot),
                None => {
                    device.discard_events()?;
                    device.snapshot()
                }
            })
            .map_err(|e| format!("neutralize Xbox handoff: {e}"))?;
        let prior = device.info.id;
        self.generation += 1;
        device.info.id = self.generation;
        if let PhysicalEvent::Connect { info, .. } = &mut snapshot {
            info.id = self.generation;
        }
        Ok(vec![PhysicalEvent::Disconnect { device: prior }, snapshot])
    }

    fn forget_failed_xbox(&mut self, node: PathBuf, id: u64) {
        self.disconnected.push(id);
        self.opened.remove(&node);
        self.failed.insert(node);
        self.recovering_xbox = true;
        self.next_scan = None;
    }

    pub fn configure(&mut self, selectors: Vec<DeviceSelector>) -> Vec<PhysicalEvent> {
        if self.selectors == selectors {
            return Vec::new();
        }
        self.selectors = selectors;
        self.next_scan = None;
        self.failed.clear();
        std::mem::take(&mut self.opened)
            .into_values()
            .map(|device| PhysicalEvent::Disconnect {
                device: device.info.id,
            })
            .collect()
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
        // A calibration update does not change the device ID used by the editor.
        Ok(vec![PhysicalEvent::Disconnect { device: id }, snapshot])
    }

    pub fn poll(&mut self, now: Instant) -> Vec<Result<PhysicalEvent, String>> {
        let mut out: Vec<_> = std::mem::take(&mut self.disconnected)
            .into_iter()
            .map(|device| Ok(PhysicalEvent::Disconnect { device }))
            .collect();
        if self.next_scan.is_none_or(|next| now >= next) {
            self.next_scan = Some(now + SCAN_INTERVAL);
            if !self.selectors.is_empty() && self.passthrough.is_none() {
                self.scan(&mut out);
            }
        }
        let mut managed_events = Vec::new();
        self.opened.retain(|path, device| {
            let batch = match device.raw.fetch_events() {
                Ok(events) => events.collect::<Vec<_>>(),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return true,
                Err(error) => {
                    out.push(Ok(PhysicalEvent::Disconnect {
                        device: device.info.id,
                    }));
                    if error.raw_os_error() != Some(libc::ENODEV) {
                        out.push(Err(format!("read {}: {error}", path.display())));
                    }
                    return false;
                }
            };
            if batch.iter().any(|event| {
                matches!(
                    event.destructure(),
                    EventSummary::Synchronization(_, SynchronizationCode::SYN_DROPPED, _)
                )
            }) {
                out.push(Ok(PhysicalEvent::Disconnect {
                    device: device.info.id,
                }));
                self.generation += 1;
                device.info.id = self.generation;
                return match device.snapshot() {
                    Ok(snapshot) => {
                        out.push(Ok(snapshot));
                        true
                    }
                    Err(error) => {
                        out.push(Err(format!("resynchronize {}: {error}", path.display())));
                        false
                    }
                };
            }
            let managed = managed_kind(&self.selectors[device.selector]).is_some();
            for event in batch {
                if managed {
                    let timestamp = event.timestamp();
                    device.decode(event.destructure(), |event| {
                        managed_events.push((timestamp, event))
                    });
                } else {
                    device.decode(event.destructure(), |event| out.push(Ok(event)));
                }
            }
            true
        });
        // The two InputPlumber nodes can report different keys in the same poll.
        // Deliver a modifier edge before a later control edge regardless of fd order.
        managed_events.sort_by_key(|(timestamp, _)| *timestamp);
        out.extend(managed_events.into_iter().map(|(_, event)| Ok(event)));
        out
    }

    fn scan(&mut self, out: &mut Vec<Result<PhysicalEvent, String>>) {
        let Ok(entries) = fs::read_dir("/dev/input") else {
            return;
        };
        let paths: BTreeSet<_> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| is_event(path))
            .collect();
        let sys = Path::new(SYS_INPUT);
        let targets = Targets::load(&self.selectors);
        let selectors = &self.selectors;
        self.failed.retain(|path| paths.contains(path));
        self.opened.retain(|path, device| {
            let same = paths.contains(path)
                && fs::metadata(path).is_ok_and(|meta| NodeId::from(meta) == device.identity)
                && selector_path(path, &selectors[device.selector], &targets, sys);
            if !same {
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
            if !candidate(&path, &self.selectors, &targets, sys) {
                continue;
            }
            let raw = match RawDevice::open(&path) {
                Ok(raw) => raw,
                Err(error) => {
                    if self.selectors.iter().any(|selector| {
                        selector
                            .path
                            .as_ref()
                            .is_some_and(|_| selector_path(&path, selector, &targets, sys))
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
                        && selector_path(&path, selector, &targets, sys)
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
                    if managed_kind(selector) == Some("xb360") {
                        self.recovering_xbox = false;
                    }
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

fn candidate(path: &Path, selectors: &[DeviceSelector], targets: &Targets, sys: &Path) -> bool {
    let Some(event) = path.file_name() else {
        return false;
    };
    let device = sys.join(event).join("device");
    let name = fs::read_to_string(device.join("name")).ok();
    selectors.iter().any(|s| {
        if !selector_path(path, s, targets, sys) {
            return false;
        }
        if s.name.is_empty() {
            return s.path.is_some();
        }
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

fn set_nonblocking(device: &RawDevice) -> io::Result<()> {
    let fd = device.as_raw_fd();
    // `fd` remains owned by the live RawDevice and fcntl neither closes it nor retains memory.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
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
    #[test]
    fn failed_xbox_regrab_reports_disconnect_once_and_blocks_early_reenable() {
        let mut devices = Devices::new(Vec::new());
        devices.forget_failed_xbox(PathBuf::from("/dev/input/event8"), 7);
        assert!(devices.request_passthrough().is_ok());
        assert!(!devices.has_passthrough());
        let now = Instant::now();
        assert!(matches!(
            devices.poll(now).as_slice(),
            [Ok(PhysicalEvent::Disconnect { device: 7 })]
        ));
        assert!(devices.poll(now).is_empty());
    }

    #[test]
    fn only_the_synthetic_neutral_echo_is_suppressed() {
        let mut reset = AxisReset {
            neutral: -1,
            echo_pending: true,
        };
        assert!(reset.suppress(-1));
        assert!(!reset.suppress(-1));
        assert!(!reset.suppress(4));
    }
    #[test]
    fn forced_neutralization_encodes_only_releases_and_a_report_boundary() {
        let controls = Controls {
            keys: BTreeSet::from([0x130, 0x136]),
            axes: BTreeMap::from([(0, 0), (2, 0), (HAT_X, 0)]),
        };
        assert!(Controls::default().idle());
        assert!(!controls.idle());
        let report: Vec<_> = controls
            .release_events()
            .into_iter()
            .map(|event| (event.event_type().0, event.code(), event.value()))
            .collect();
        assert_eq!(
            report,
            [
                (1, 0x130, 0),
                (1, 0x136, 0),
                (3, 0, 0),
                (3, 2, 0),
                (3, HAT_X, 0),
                (0, 0, 0)
            ]
        );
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
