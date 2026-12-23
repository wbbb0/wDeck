use crate::*;
use evdev::{raw_stream::RawDevice, AbsoluteAxisCode, EventSummary, KeyCode, SynchronizationCode};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub(super) const VIRTUAL_NAME: &str = "wDeck Virtual Gamepad";
const SCAN_INTERVAL: Duration = Duration::from_millis(750);
const HAT_X: u16 = 0x10;
const HAT_Y: u16 = 0x11;

struct Device {
    raw: RawDevice,
    info: DeviceInfo,
    identity: (u64, u64),
    keys: BTreeMap<u16, Button>,
    axes: BTreeMap<u16, (Axis, AxisCalibration)>,
    hat: [Option<Button>; 2],
    has_hat: [bool; 2],
    selector: usize,
}

impl Device {
    fn open(
        path: &Path,
        raw: RawDevice,
        selector: &DeviceSelector,
        selector_index: usize,
        id: u64,
    ) -> io::Result<Self> {
        let metadata = fs::metadata(path)?;
        let identity = (metadata.dev(), metadata.ino());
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

    fn decode(&mut self, event: EventSummary, out: &mut Vec<Result<PhysicalEvent, String>>) {
        let device = self.info.id;
        match event {
            EventSummary::Key(_, code, value @ (0 | 1)) => {
                if let Some(&button) = self.keys.get(&code.0) {
                    out.push(Ok(PhysicalEvent::Button {
                        device,
                        button,
                        pressed: value == 1,
                    }));
                }
            }
            EventSummary::AbsoluteAxis(_, code, raw) => {
                if let Some(&(axis, calibration)) = self.axes.get(&code.0) {
                    let normalized = calibration.normalize(axis, raw);
                    out.push(Ok(PhysicalEvent::Axis {
                        device,
                        axis,
                        raw,
                        normalized,
                    }));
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
                        out.push(Ok(PhysicalEvent::Button {
                            device,
                            button,
                            pressed: false,
                        }));
                    }
                    if let Some(button) = next {
                        out.push(Ok(PhysicalEvent::Button {
                            device,
                            button,
                            pressed: true,
                        }));
                    }
                }
            }
            _ => (),
        }
    }
}

pub(super) struct Devices {
    selectors: Vec<DeviceSelector>,
    opened: BTreeMap<PathBuf, Device>,
    next_scan: Option<Instant>,
    failed: BTreeSet<PathBuf>,
    generation: u64,
}

impl Devices {
    pub fn new(selectors: Vec<DeviceSelector>) -> Self {
        Self {
            selectors,
            opened: BTreeMap::new(),
            next_scan: None,
            failed: BTreeSet::new(),
            generation: 0,
        }
    }

    pub fn any(&self) -> bool {
        !self.opened.is_empty()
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
        let mut out = Vec::new();
        if self.next_scan.is_none_or(|next| now >= next) {
            self.next_scan = Some(now + SCAN_INTERVAL);
            if !self.selectors.is_empty() {
                self.scan(&mut out);
            }
        }
        self.opened.retain(|path, device| {
            let batch = match device.raw.fetch_events() {
                Ok(events) => events.map(|event| event.destructure()).collect::<Vec<_>>(),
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
                    event,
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
            for event in batch {
                device.decode(event, &mut out);
            }
            true
        });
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
        self.failed.retain(|path| paths.contains(path));
        self.opened.retain(|path, device| {
            let same = paths.contains(path)
                && fs::metadata(path).is_ok_and(|meta| (meta.dev(), meta.ino()) == device.identity);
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
            if !candidate(&path, &self.selectors, Path::new("/sys/class/input")) {
                continue;
            }
            let raw = match RawDevice::open(&path) {
                Ok(raw) => raw,
                Err(error) => {
                    if self.selectors.iter().any(|selector| {
                        selector
                            .path
                            .as_ref()
                            .is_some_and(|p| path_matches(&path, p))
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
            let Some((index, selector)) = self
                .selectors
                .iter()
                .enumerate()
                .find(|(_, selector)| matches(&raw, &path, selector))
            else {
                continue;
            };
            self.generation += 1;
            match Device::open(&path, raw, selector, index, self.generation).and_then(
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

fn candidate(path: &Path, selectors: &[DeviceSelector], sys: &Path) -> bool {
    let Some(event) = path.file_name() else {
        return false;
    };
    let device = sys.join(event).join("device");
    let name = fs::read_to_string(device.join("name")).ok();
    selectors.iter().any(|s| {
        if let Some(expected) = &s.path {
            if !path_matches(path, expected) {
                return false;
            }
        }
        if s.name.is_empty() {
            return s.path.is_some();
        }
        name.as_deref()
            .is_some_and(|n| n.trim_end_matches(['\r', '\n']) == s.name)
    })
}

#[cfg(test)]
mod filter_tests {
    use super::*;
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
        assert!(!candidate(path, &selectors, &sys));
        fs::write(dev.join("name"), "pmic_pwrkey\n").unwrap();
        assert!(!candidate(path, &selectors, &sys));
        fs::write(dev.join("name"), "InputPlumber Keyboard\n").unwrap();
        assert!(candidate(path, &selectors, &sys));
        assert!(!candidate(path, &[DeviceSelector::default()], &sys));
        fs::remove_dir_all(sys).unwrap();
    }
}

fn matches(device: &RawDevice, path: &Path, selector: &DeviceSelector) -> bool {
    let id = device.input_id();
    // A wildcard is never a valid source. A stable path alone is explicit selection.
    (!selector.name.is_empty() || selector.path.is_some())
        && (selector.name.is_empty() || device.name() == Some(selector.name.as_str()))
        && selector.vendor.is_none_or(|vendor| id.vendor() == vendor)
        && selector
            .product
            .is_none_or(|product| id.product() == product)
        && selector
            .path
            .as_ref()
            .is_none_or(|source| path_matches(path, source))
}

fn path_matches(path: &Path, source: &str) -> bool {
    let source = Path::new(source);
    if fs::canonicalize(source).is_ok_and(|candidate| candidate == path) {
        return true;
    }
    source.starts_with("/sys/devices")
        && fs::canonicalize(
            Path::new("/sys/class/input")
                .join(path.file_name().unwrap_or_default())
                .join("device"),
        )
        .is_ok_and(|candidate| candidate.starts_with(source))
}

fn is_event(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("event"))
        .is_some_and(|suffix| {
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
        Button::BackLeft | Button::BackRight | Button::QuickAccess => return None,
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
