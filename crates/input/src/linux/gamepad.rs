use super::devices::VIRTUAL_NAME;
use crate::wake::{readable, wait, Wake};
use crate::{
    Axis, AxisCalibration, Button, OutputButton, OutputEvent, OutputLoss, StickConfig, StickMode,
    XboxTarget, XBOX_KEYS,
};
use evdev::{
    raw_stream::RawDevice, uinput::VirtualDevice, AbsInfo, AbsoluteAxisCode, AttributeSet, BusType,
    EventSummary, FFEffect, FFEffectCode, FFEffectData, FFEffectKind, FFReplay, FFTrigger,
    InputEvent, InputId, KeyCode, UInputCode, UinputAbsSetup,
};
use std::{
    fs::{self, File},
    io,
    os::{
        fd::{AsFd, AsRawFd, OwnedFd},
        unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Condvar, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

const MAX_PADS: usize = 16;
const MAX_EFFECTS: usize = 16;
const MAX_RUMBLE_MS: u16 = 500;
const MAX_MAGNITUDE: u16 = 49151;
const UI_DEV_DESTROY: libc::Ioctl = 0x5502;
const NODE_WAIT: Duration = Duration::from_millis(650);
const RETIRE_WAIT: Duration = Duration::from_millis(750);
// A pending InputPlumber upload can consume one full second before replying.
// Only a stopped motor inside that operation gets this extra cleanup budget.
const UPLOAD_WAIT: Duration = Duration::from_secs(1);
const XBOX_AXES: [u16; 8] = [0, 1, 2, 3, 4, 5, 16, 17];
const KEY: u16 = 1;
const ABS: u16 = 3;
static PAD_COUNT: AtomicUsize = AtomicUsize::new(0);

mod motor;

#[derive(Debug)]
struct PadSlot;

impl PadSlot {
    fn reserve() -> io::Result<Self> {
        PAD_COUNT
            .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < MAX_PADS).then_some(count + 1)
            })
            .map_err(|_| io::Error::other("private Xbox controller limit reached"))?;
        Ok(Self)
    }
}

impl Drop for PadSlot {
    fn drop(&mut self) {
        PAD_COUNT.fetch_sub(1, Ordering::Release);
    }
}

/// The lifetime of an Xbox-compatible uinput device exposed to one launch.
/// Construct it on a launch worker, before the game enumerates inputs.
#[derive(Debug)]
pub struct Gamepad {
    node: PathBuf,
    identity: (u64, u64, u64),
    writer: OwnedFd,
    feedback: Arc<Feedback>,
    _slot: Arc<PadSlot>,
}

impl Gamepad {
    pub fn create() -> io::Result<Arc<Self>> {
        let slot = Arc::new(PadSlot::reserve()?);
        let mut keys = AttributeSet::new();
        for (_, code) in XBOX_KEYS {
            keys.insert(KeyCode(code));
        }
        let mut feedback = AttributeSet::new();
        feedback.insert(FFEffectCode::FF_RUMBLE);
        let mut builder = VirtualDevice::builder()?
            .name(VIRTUAL_NAME)
            .input_id(InputId::new(BusType::BUS_USB, 0x045e, 0x028e, 0x0114))
            .with_keys(&keys)?
            .with_ff(&feedback)?
            .with_ff_effects_max(MAX_EFFECTS as u32);
        for (index, code) in XBOX_AXES.into_iter().enumerate() {
            let (minimum, maximum) = match index {
                2 | 5 => (0, 255),
                6 | 7 => (-1, 1),
                _ => (-32768, 32767),
            };
            builder = builder.with_absolute_axis(&UinputAbsSetup::new(
                AbsoluteAxisCode(code),
                AbsInfo::new(0, minimum, maximum, 0, 0, 0),
            ))?;
        }
        let mut device = builder.build()?;
        set_nonblocking(device.as_raw_fd())?;
        let (node, identity) = find_event_node(&mut device)?;
        let writer = device.as_fd().try_clone_to_owned()?;
        let feedback = Arc::new(Feedback::new()?);
        let motor = feedback.clone();
        let motor_slot = slot.clone();
        thread::Builder::new()
            .name("wdeck-motor".into())
            .spawn(move || {
                let _slot = motor_slot;
                motor::run(&motor);
                motor.alive.store(false, Ordering::Release);
                motor.notify_input();
            })?;
        let worker = feedback.clone();
        let worker_slot = slot.clone();
        thread::Builder::new()
            .name("wdeck-rumble".into())
            .spawn(move || {
                let _slot = worker_slot;
                service_feedback(&mut device, &worker);
                worker.shutdown();
                // The input writer may still be held by the session after a
                // failed neutralization. Disconnect it before retiring this worker.
                destroy(device.as_raw_fd());
            })
            .inspect_err(|_| feedback.shutdown())?;
        Ok(Arc::new(Self {
            node,
            identity,
            writer,
            feedback,
            _slot: slot,
        }))
    }

    pub fn node(&self) -> &Path {
        &self.node
    }

    /// Check whether the worker can still serve this device without touching the filesystem.
    pub fn is_live(&self) -> bool {
        !self.feedback.done.load(Ordering::Acquire) && self.feedback.alive.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn test_handle() -> Arc<Self> {
        Arc::new(Self {
            node: PathBuf::from("/dev/null"),
            identity: (0, 0, 0),
            writer: File::open("/dev/null").unwrap().into(),
            feedback: Arc::new(Feedback::new().unwrap()),
            _slot: Arc::new(PadSlot::reserve().unwrap()),
        })
    }

    pub(super) fn usable(&self) -> bool {
        self.is_live()
            && fs::symlink_metadata(&self.node).is_ok_and(|meta| {
                meta.file_type().is_char_device()
                    && self.identity == (meta.dev(), meta.ino(), meta.rdev())
            })
    }

    pub(super) fn emit(&self, report: &[InputEvent]) -> io::Result<()> {
        let len = std::mem::size_of_val(report);
        loop {
            // InputEvent is transparent over the Linux input_event ABI.
            let written =
                unsafe { libc::write(self.writer.as_raw_fd(), report.as_ptr().cast(), len) };
            if written == len as isize {
                return Ok(());
            }
            if written >= 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "partial Xbox report",
                ));
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    pub(super) fn play_on(&self, source: Option<Arc<OwnedFd>>, wake: Arc<Wake>) {
        if let Some(source) = source {
            self.feedback.change(Some(source), wake);
        }
    }

    pub(super) fn stop_feedback(self: &Arc<Self>, wake: Arc<Wake>) -> Option<Retiring> {
        let mut request = self.feedback.request.lock().unwrap();
        request.input_wake = Some(wake);
        if request.source.is_some() {
            self.feedback.route(&mut request, None);
        }
        let serial = request.serial;
        (serial != self.feedback.settled.load(Ordering::Acquire)).then(|| Retiring {
            pad: self.clone(),
            serial,
            deadline: Instant::now()
                + RETIRE_WAIT
                + if request.uploading {
                    UPLOAD_WAIT
                } else {
                    Duration::ZERO
                },
        })
    }

    pub(super) fn invalidate(&self) {
        // Virtual disconnect no longer waits for a physical FF ioctl.
        self.feedback.shutdown();
    }
}

impl Drop for Gamepad {
    fn drop(&mut self) {
        self.invalidate();
    }
}

fn destroy(fd: libc::c_int) {
    let _ = unsafe { libc::ioctl(fd, UI_DEV_DESTROY) };
}

pub(super) fn set_nonblocking(fd: libc::c_int) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

type NodeIdentity = (u64, u64, u64);

fn find_event_node(device: &mut VirtualDevice) -> io::Result<(PathBuf, NodeIdentity)> {
    let sys = device.get_syspath()?;
    let deadline = Instant::now() + NODE_WAIT;
    loop {
        if let Ok(entries) = fs::read_dir(&sys) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if !name
                    .to_str()
                    .and_then(|name| name.strip_prefix("event"))
                    .is_some_and(|suffix| {
                        !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit())
                    })
                {
                    continue;
                }
                let node = Path::new("/dev/input").join(name);
                if let Ok(meta) = fs::symlink_metadata(&node) {
                    let kernel_id = fs::read_to_string(entry.path().join("dev"))?;
                    let id = format!("{}:{}", libc::major(meta.rdev()), libc::minor(meta.rdev()));
                    if meta.file_type().is_char_device()
                        && kernel_id.trim() == id
                        && node_ready(&node, &meta)?
                    {
                        return Ok((node, (meta.dev(), meta.ino(), meta.rdev())));
                    }
                }
            }
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "private Xbox event node unavailable",
            ));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

// devtmpfs publishes the node before udev grants the session access. A
// game's first enumeration may be its only one. Probe as the session user
// within NODE_WAIT and verify the opened object before handing out the path.
fn node_ready(path: &Path, expected: &fs::Metadata) -> io::Result<bool> {
    let file = match File::options()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound
            ) =>
        {
            return Ok(false)
        }
        Err(e) => return Err(e),
    };
    let actual = file.metadata()?;
    Ok(actual.file_type().is_char_device()
        && actual.dev() == expected.dev()
        && actual.ino() == expected.ino()
        && actual.rdev() == expected.rdev())
}

#[derive(Default)]
pub(super) struct Controls {
    keys: [bool; XBOX_KEYS.len()],
    axes: [i32; XBOX_AXES.len()],
}

impl Controls {
    pub fn read(raw: &RawDevice) -> io::Result<Self> {
        let keys = raw.get_key_state()?;
        let axes = raw.get_abs_state()?;
        Ok(Self {
            keys: XBOX_KEYS.map(|(_, code)| keys.contains(KeyCode(code))),
            axes: XBOX_AXES.map(|code| axes[usize::from(code)].value),
        })
    }

    pub fn accepts(kind: u16, code: u16, value: i32) -> bool {
        match kind {
            KEY => matches!(value, 0 | 1) && XBOX_KEYS.iter().any(|&(_, key)| key == code),
            ABS => XBOX_AXES.contains(&code),
            _ => false,
        }
    }

    pub fn update(&mut self, kind: u16, code: u16, value: i32) -> bool {
        if kind == KEY {
            let Some(index) = XBOX_KEYS.iter().position(|&(_, key)| key == code) else {
                return false;
            };
            return std::mem::replace(&mut self.keys[index], value != 0) != (value != 0);
        }
        let Some(index) = XBOX_AXES.iter().position(|&axis| axis == code) else {
            return false;
        };
        std::mem::replace(&mut self.axes[index], value) != value
    }

    pub fn centered(&self) -> bool {
        // The verified xb360 source uses signed 16-bit sticks. Match the
        // native preset's radial release threshold only while arming. Once
        // active, forward the raw reports, including small movements.
        let [lx, ly, lt, rx, ry, rt, hat_x, hat_y] = self.axes;
        let deadzone = StickConfig::for_mode(StickMode::Gamepad).deadzone;
        let stick = AxisCalibration::default();
        self.keys.iter().all(|&held| !held)
            && [lt, rt, hat_x, hat_y] == [0; 4]
            && stick
                .normalize(Axis::LeftX, lx)
                .hypot(stick.normalize(Axis::LeftY, ly))
                <= deadzone
            && stick
                .normalize(Axis::RightX, rx)
                .hypot(stick.normalize(Axis::RightY, ry))
                <= deadzone
    }

    pub fn fence_all(&mut self) {
        self.keys.fill(true);
        self.axes.fill(1);
    }

    pub fn neutralize(&mut self, pad: &Gamepad) -> io::Result<()> {
        let sync = InputEvent::new(0, 0, 0);
        let mut report = [sync; XBOX_KEYS.len() + XBOX_AXES.len() + 1];
        let mut events = report.iter_mut();
        let mut count = 0;
        for ((_, code), &pressed) in XBOX_KEYS.iter().zip(&self.keys) {
            if pressed {
                *events.next().unwrap() = InputEvent::new(KEY, *code, 0);
                count += 1;
            }
        }
        for (code, &value) in XBOX_AXES.iter().zip(&self.axes) {
            if value != 0 {
                *events.next().unwrap() = InputEvent::new(ABS, *code, 0);
                count += 1;
            }
        }
        if count != 0 {
            pad.emit(&report[..=count])?;
            *self = Self::default();
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct MappedReport {
    axes: [i32; 6],
    hat: [bool; 4],
    digital_triggers: [bool; 2],
    edges: Vec<(Button, XboxTarget, bool)>,
    staged: Vec<InputEvent>,
}

impl MappedReport {
    pub fn accept(&mut self, event: OutputEvent) -> Result<(), OutputLoss> {
        match event {
            OutputEvent::RawAxis(axis, raw) => {
                self.axes[axis.index()] = raw.clamp(
                    if axis.trigger() { 0 } else { -32768 },
                    if axis.trigger() { 255 } else { 32767 },
                );
            }
            OutputEvent::Button(OutputButton::Gamepad(button), down) => {
                let Some(target) = button.xbox_target() else {
                    return Err("invalid digital Xbox target".into());
                };
                // Bound a faulty producer too. A hardware report has at most
                // 64 samples, each changing up to four stick directions.
                if self.edges.len() >= 512 {
                    return Err("private Xbox report too large".into());
                }
                self.edges.push((button, target, down));
            }
            _ => return Err("invalid private Xbox event".into()),
        }
        Ok(())
    }

    fn axis(&mut self, emitted: &mut Controls, axis: Axis) {
        let code = super::devices::default_axis(axis);
        let value =
            if axis.trigger() && self.digital_triggers[usize::from(axis == Axis::RightTrigger)] {
                255
            } else {
                self.axes[axis.index()]
            };
        if emitted.update(ABS, code, value) {
            self.staged.push(InputEvent::new(ABS, code, value));
        }
    }

    fn finish_segment(&mut self, emitted: &mut Controls) {
        // A HAT reversal decodes to two different buttons. Resolve them
        // together so direct left-to-right never injects a neutral sample.
        let [up, right, down, left] = self.hat;
        for (code, value) in [
            (16, i32::from(right) - i32::from(left)),
            (17, i32::from(down) - i32::from(up)),
        ] {
            if emitted.update(ABS, code, value) {
                self.staged.push(InputEvent::new(ABS, code, value));
            }
        }
        if self
            .staged
            .last()
            .is_some_and(|event| event.event_type().0 != 0)
        {
            self.staged.push(InputEvent::new(0, 0, 0));
        }
    }

    pub fn flush(&mut self, emitted: &mut Controls, pad: &Gamepad) -> io::Result<()> {
        // Only after arbitration and authorization. Stage each digital
        // reversal in a new segment, with a single write for the whole report.
        let mut seen = 0u32;
        for i in 0..self.edges.len() {
            let (button, target, down) = self.edges[i];
            let bit = 1u32 << button as u8;
            if seen & bit != 0 {
                self.finish_segment(emitted);
                seen = 0;
            }
            seen |= bit;
            match target {
                XboxTarget::Key(code) => {
                    if emitted.update(KEY, code, i32::from(down)) {
                        self.staged
                            .push(InputEvent::new(KEY, code, i32::from(down)));
                    }
                }
                XboxTarget::Hat(direction) => self.hat[direction] = down,
                XboxTarget::Trigger(axis) => {
                    self.digital_triggers[usize::from(axis == Axis::RightTrigger)] = down;
                    self.axis(emitted, axis);
                }
            }
        }
        self.edges.clear();
        // Wire order is ABS_X/Y/Z/RX/RY/RZ. The engine groups the two sticks.
        for axis in [
            Axis::LeftX,
            Axis::LeftY,
            Axis::LeftTrigger,
            Axis::RightX,
            Axis::RightY,
            Axis::RightTrigger,
        ] {
            self.axis(emitted, axis);
        }
        self.finish_segment(emitted);
        if !self.staged.is_empty() {
            let result = pad.emit(&self.staged);
            self.staged.clear();
            if let Err(error) = result {
                emitted.fence_all();
                return Err(error);
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
struct Feedback {
    wake: Wake,
    motor: Condvar,
    done: AtomicBool,
    alive: AtomicBool,
    settled: AtomicU64,
    cleanup_failed: AtomicU64,
    source_removed: AtomicU64,
    request: Mutex<FeedbackRequest>,
}

#[derive(Debug, Default)]
struct FeedbackRequest {
    serial: u64,
    source: Option<Arc<OwnedFd>>,
    input_wake: Option<Arc<Wake>>,
    revision: u64,
    play: Option<motor::Play>,
    uploading: bool,
}

#[derive(Debug)]
pub(super) struct Retiring {
    pad: Arc<Gamepad>,
    serial: u64,
    deadline: Instant,
}

impl Retiring {
    pub fn settled(&self, now: Instant, accept_removed_source: bool) -> io::Result<bool> {
        let feedback = &self.pad.feedback;
        // When the worker just exited, observe its last completion before
        // deciding that no further cleanup result can arrive.
        let alive = feedback.alive.load(Ordering::Acquire);
        if feedback.settled.load(Ordering::Acquire) >= self.serial {
            let failed = feedback.cleanup_failed.load(Ordering::Acquire) == self.serial;
            let removed = accept_removed_source
                && feedback.source_removed.load(Ordering::Acquire) == self.serial;
            return if failed && !removed {
                Err(io::Error::other(
                    "physical Xbox rumble could not be stopped",
                ))
            } else {
                Ok(true)
            };
        }
        if !alive || now >= self.deadline {
            self.pad.invalidate();
            return Err(io::Error::other(
                "physical Xbox rumble cleanup did not finish",
            ));
        }
        Ok(false)
    }
}

impl Feedback {
    fn new() -> io::Result<Self> {
        Ok(Self {
            wake: Wake::new()?,
            motor: Condvar::new(),
            done: AtomicBool::new(false),
            alive: AtomicBool::new(true),
            settled: AtomicU64::new(0),
            cleanup_failed: AtomicU64::new(0),
            source_removed: AtomicU64::new(0),
            request: Mutex::default(),
        })
    }

    fn change(&self, source: Option<Arc<OwnedFd>>, wake: Arc<Wake>) {
        let mut request = self.request.lock().unwrap();
        request.input_wake = Some(wake);
        self.route(&mut request, source);
    }

    fn route(&self, request: &mut FeedbackRequest, source: Option<Arc<OwnedFd>>) {
        request.serial += 1;
        request.source = source;
        request.play = None;
        request.revision += 1;
        self.motor.notify_one();
        self.wake.notify();
    }

    fn shutdown(&self) {
        let _guard = self.request.lock().unwrap();
        self.done.store(true, Ordering::Release);
        self.motor.notify_one();
        self.wake.notify();
    }

    fn notify_input(&self) {
        if let Some(wake) = &self.request.lock().unwrap().input_wake {
            wake.notify();
        }
    }

    fn finish_stop(&self, serial: u64, stopped: io::Result<()>) {
        if let Err(error) = stopped {
            if error.raw_os_error() == Some(libc::ENODEV) {
                self.source_removed.store(serial, Ordering::Release);
            }
            self.cleanup_failed.store(serial, Ordering::Release);
        }
    }

    fn publish(&self, serial: u64, id: usize, data: Option<FFEffectData>) {
        let mut request = self.request.lock().unwrap();
        if request.serial != serial || request.source.is_none() {
            return;
        }
        if data.is_none() && request.play.is_none_or(|play| play.id != id) {
            return;
        }
        request.play = data.map(|data| motor::Play::new(id, data));
        request.revision += 1;
        self.motor.notify_one();
    }
}

fn service_feedback(device: &mut VirtualDevice, feedback: &Feedback) {
    let mut effects = [None; MAX_EFFECTS];
    let mut serial = 0;
    let mut batch = Vec::new();
    let mut fds = [readable(feedback.wake.fd()), readable(device.as_raw_fd())];
    'service: while !feedback.done.load(Ordering::Acquire) && wait(&mut fds, None).is_ok() {
        feedback.wake.clear();
        if fds[1].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            break;
        }
        let next = feedback.request.lock().unwrap().serial;
        // On a route transition answer queued uploads/erases but drop stale play
        // requests. Arm the new source only after the queue reaches EAGAIN.
        let mut drained = false;
        for _ in 0..8 {
            match device.fetch_events() {
                Ok(events) => batch.extend(events),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    drained = true;
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break 'service,
            }
            for event in batch.drain(..) {
                match event.destructure() {
                    EventSummary::UInput(request, UInputCode::UI_FF_UPLOAD, _) => {
                        let Ok(mut upload) = device.process_ff_upload(request) else {
                            continue;
                        };
                        let data = rumble(upload.effect());
                        if let Some(slot) = usize::try_from(upload.effect_id())
                            .ok()
                            .and_then(|id| effects.get_mut(id))
                        {
                            if let Some(data) = data {
                                *slot = Some(data);
                            } else {
                                upload.set_retval(-libc::EINVAL);
                            }
                        } else {
                            upload.set_retval(-libc::EINVAL);
                        }
                    }
                    EventSummary::UInput(request, UInputCode::UI_FF_ERASE, _) => {
                        let Ok(mut erase) = device.process_ff_erase(request) else {
                            continue;
                        };
                        let id = erase.effect_id() as usize;
                        if let Some(slot) = effects.get_mut(id) {
                            *slot = None;
                            drop(erase);
                            feedback.publish(serial, id, None);
                        } else {
                            erase.set_retval(-libc::EINVAL);
                        }
                    }
                    EventSummary::ForceFeedback(_, code, value) if next == serial => {
                        let id = usize::from(code.0);
                        let Some(data) = effects.get(id).copied().flatten() else {
                            continue;
                        };
                        feedback.publish(serial, id, (value > 0).then_some(data));
                    }
                    _ => (),
                }
            }
        }
        if serial != next && drained {
            serial = next;
        }
    }
}

fn rumble(data: FFEffectData) -> Option<FFEffectData> {
    let FFEffectKind::Rumble {
        strong_magnitude,
        weak_magnitude,
    } = data.kind
    else {
        return None;
    };
    Some(FFEffectData {
        direction: 0,
        trigger: FFTrigger::default(),
        replay: FFReplay {
            length: data.replay.length.clamp(1, MAX_RUMBLE_MS),
            delay: 0,
        },
        kind: FFEffectKind::Rumble {
            strong_magnitude: strong_magnitude.min(MAX_MAGNITUDE),
            weak_magnitude: weak_magnitude.min(MAX_MAGNITUDE),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{self, Receiver};

    const SIX_AXES: [(u16, u16, i32); 7] = [
        (ABS, 0, -123),
        (ABS, 1, 456),
        (ABS, 2, 33),
        (ABS, 3, -7001),
        (ABS, 4, 445),
        (ABS, 5, 214),
        (0, 0, 0),
    ];

    fn stage_six_axes(report: &mut MappedReport) {
        for (&axis, value) in Axis::ALL.iter().zip([-123, 456, -7001, 445, 33, 214]) {
            report.accept(OutputEvent::RawAxis(axis, value)).unwrap();
        }
    }

    #[test]
    fn same_report_edges_are_ordered_and_sticks_and_hat_use_the_final_value() {
        use crate::Button::*;
        use std::os::unix::net::UnixDatagram;
        let (tx, rx) = UnixDatagram::pair().unwrap();
        rx.set_nonblocking(true).unwrap();
        let mut pad = Gamepad::test_handle();
        Arc::get_mut(&mut pad).unwrap().writer = tx.into();
        let mut emitted = Controls::default();
        let mut report = MappedReport::default();
        let key = |button, down| OutputEvent::Button(OutputButton::Gamepad(button), down);
        report.accept(key(Left, true)).unwrap();
        report.flush(&mut emitted, &pad).unwrap();
        let read = || {
            let mut raw = [0; 8192];
            let mut events = Vec::new();
            while let Ok(n) = rx.recv(&mut raw) {
                for event in raw[..n]
                    .as_chunks::<{ std::mem::size_of::<InputEvent>() }>()
                    .0
                {
                    let (code, value) = event.split_at(event.len() - 4);
                    events.push((
                        u16::from_ne_bytes(code[code.len() - 2..].try_into().unwrap()),
                        i32::from_ne_bytes(value.try_into().unwrap()),
                    ));
                }
            }
            events
        };
        assert_eq!(read(), [(16, -1), (0, 0)]);
        for event in [
            key(East, true),
            key(South, true),
            key(East, false),
            key(Left, false),
            key(Right, true),
            key(South, false),
            OutputEvent::RawAxis(Axis::RightX, 7),
            OutputEvent::RawAxis(Axis::RightX, -9),
        ] {
            report.accept(event).unwrap();
        }
        assert!(read().is_empty());
        report.flush(&mut emitted, &pad).unwrap();
        assert_eq!(
            read(),
            [
                (305, 1),
                (304, 1),
                (0, 0),
                (305, 0),
                (304, 0),
                (3, -9),
                (16, 1),
                (0, 0)
            ]
        );
        for event in [
            key(LeftTrigger, true),
            key(LeftTrigger, false),
            OutputEvent::RawAxis(Axis::LeftTrigger, 81),
        ] {
            report.accept(event).unwrap();
        }
        report.flush(&mut emitted, &pad).unwrap();
        assert_eq!(read(), [(2, 255), (0, 0), (2, 81), (0, 0)]);
        for down in [true, false] {
            report.accept(key(Up, down)).unwrap();
        }
        report.flush(&mut emitted, &pad).unwrap();
        assert_eq!(read(), [(17, -1), (0, 0), (17, 0), (0, 0)]);
        stage_six_axes(&mut report);
        report.flush(&mut emitted, &pad).unwrap();
        assert_eq!(read(), SIX_AXES.map(|(_, code, value)| (code, value)));
    }

    #[test]
    fn uncertain_xbox_write_fences_every_output() {
        // test_handle has a read-only fd, so the real write must fail.
        let pad = Gamepad::test_handle();
        let mut emitted = Controls::default();
        let mut report = MappedReport::default();
        report
            .accept(OutputEvent::RawAxis(Axis::RightTrigger, 113))
            .unwrap();
        assert!(report.flush(&mut emitted, &pad).is_err());
        assert!(emitted.keys.iter().all(|pressed| *pressed));
        assert!(emitted.axes.iter().all(|value| *value != 0));
        assert!(emitted.neutralize(&pad).is_err());
    }

    #[test]
    fn native_gate_uses_raw_center_and_excludes_guide() {
        let mut controls = Controls::default();
        assert!(controls.centered());
        assert!(Controls::accepts(ABS, 0, 13));
        assert!(controls.update(ABS, 0, 13));
        assert!(controls.centered());
        assert!(controls.update(ABS, 0, 639));
        assert!(controls.update(ABS, 1, 95));
        assert!(controls.update(ABS, 3, -511));
        assert!(controls.update(ABS, 4, -224));
        assert!(controls.centered());
        assert!(controls.update(ABS, 3, -1500));
        assert!(controls.update(ABS, 4, 1500));
        assert!(!controls.centered());
        assert!(controls.update(ABS, 4, 0));
        assert!(controls.centered());
        assert!(controls.update(ABS, 0, 2187));
        assert!(!controls.centered());
        assert!(controls.update(ABS, 0, 0));
        assert!(controls.update(KEY, 0x130, 1));
        assert!(!controls.centered());
        assert!(controls.update(KEY, 0x130, 0));
        assert!(controls.centered());
        assert!(controls.update(ABS, 16, -1));
        assert!(!controls.centered());
        assert!(controls.update(ABS, 16, 0));
        assert!(controls.update(ABS, 2, 1));
        assert!(!controls.centered());
        assert!(!Controls::accepts(KEY, 0x13c, 1));
    }

    #[test]
    fn rumble_is_bounded_and_has_no_hardware_trigger() {
        let data = FFEffectData {
            direction: 4,
            trigger: FFTrigger {
                button: 1,
                interval: 55,
            },
            replay: FFReplay {
                length: 2000,
                delay: 200,
            },
            kind: FFEffectKind::Rumble {
                strong_magnitude: u16::MAX,
                weak_magnitude: 7,
            },
        };
        let bounded = rumble(data).unwrap();
        assert_eq!(
            bounded.replay,
            FFReplay {
                length: MAX_RUMBLE_MS,
                delay: 0
            }
        );
        assert_eq!(bounded.trigger, FFTrigger::default());
        assert_eq!(
            bounded.kind,
            FFEffectKind::Rumble {
                strong_magnitude: MAX_MAGNITUDE,
                weak_magnitude: 7
            }
        );
    }

    #[derive(Debug)]
    enum Motor {
        Upload(FFEffectData),
        Play(i32),
    }

    struct FakeMotor {
        fd: Arc<OwnedFd>,
        stop: Arc<Wake>,
        events: Receiver<Motor>,
        erases: Arc<AtomicUsize>,
        worker: Option<thread::JoinHandle<()>>,
    }

    impl FakeMotor {
        fn start() -> Self {
            Self::with_gate(None)
        }

        fn with_gate(mut gate: Option<Receiver<i32>>) -> Self {
            let mut capabilities = AttributeSet::new();
            capabilities.insert(FFEffectCode::FF_RUMBLE);
            let mut device = VirtualDevice::builder()
                .unwrap()
                .name("wDeck Test Rumble Sink")
                .with_ff(&capabilities)
                .unwrap()
                .with_ff_effects_max(MAX_EFFECTS as u32)
                .build()
                .unwrap();
            set_nonblocking(device.as_raw_fd()).unwrap();
            let (path, _) = find_event_node(&mut device).unwrap();
            let fd = Arc::new(
                File::options()
                    .read(true)
                    .write(true)
                    .open(path)
                    .unwrap()
                    .into(),
            );
            let stop = Arc::new(Wake::new().unwrap());
            let stopped = stop.clone();
            let (tx, events) = mpsc::channel();
            let erases = Arc::new(AtomicUsize::new(0));
            let erased = erases.clone();
            let worker = thread::spawn(move || {
                let mut fds = [readable(stopped.fd()), readable(device.as_raw_fd())];
                let mut batch = Vec::new();
                while wait(&mut fds, None).is_ok() && fds[0].revents == 0 {
                    if let Ok(events) = device.fetch_events() {
                        batch.extend(events);
                    }
                    for event in batch.drain(..) {
                        match event.destructure() {
                            EventSummary::UInput(request, UInputCode::UI_FF_UPLOAD, _) => {
                                let mut upload = device.process_ff_upload(request).unwrap();
                                let _ = tx.send(Motor::Upload(upload.effect()));
                                if let Some(gate) = gate.take() {
                                    upload.set_retval(
                                        gate.recv_timeout(Duration::from_secs(2))
                                            .unwrap_or(-libc::ETIMEDOUT),
                                    );
                                }
                            }
                            EventSummary::UInput(request, UInputCode::UI_FF_ERASE, _) => {
                                erased.fetch_add(1, Ordering::Release);
                                drop(device.process_ff_erase(request).unwrap());
                            }
                            EventSummary::ForceFeedback(_, _, value) => {
                                let _ = tx.send(Motor::Play(value));
                            }
                            _ => (),
                        }
                    }
                }
            });
            Self {
                fd,
                stop,
                events,
                erases,
                worker: Some(worker),
            }
        }

        fn next(&self) -> Motor {
            self.events.recv_timeout(Duration::from_secs(1)).unwrap()
        }

        fn start_effect(&self, effect: &mut FFEffect) {
            // Authorization drops stale play events until the queue drains.
            let until = Instant::now() + Duration::from_secs(2);
            loop {
                effect.play(1).unwrap();
                match self.events.recv_timeout(Duration::from_millis(50)) {
                    Ok(Motor::Upload(_)) => break,
                    other => assert!(Instant::now() < until, "{other:?}"),
                }
            }
        }
    }

    impl Drop for FakeMotor {
        fn drop(&mut self) {
            self.stop.notify();
            self.worker.take().unwrap().join().unwrap();
        }
    }

    #[test]
    fn physical_stop_evidence_distinguishes_a_removed_device_from_an_io_failure() {
        let feedback = Feedback::new().unwrap();
        feedback.finish_stop(1, Err(io::Error::from_raw_os_error(libc::ENODEV)));
        assert_eq!(feedback.source_removed.load(Ordering::Acquire), 1);
        assert_eq!(feedback.cleanup_failed.load(Ordering::Acquire), 1);
        feedback.finish_stop(2, Err(io::Error::from_raw_os_error(libc::EIO)));
        assert_eq!(feedback.source_removed.load(Ordering::Acquire), 1);
        assert_eq!(feedback.cleanup_failed.load(Ordering::Acquire), 2);
    }

    fn effect_data(length: u16, magnitude: u16) -> FFEffectData {
        FFEffectData {
            direction: 0,
            trigger: FFTrigger::default(),
            replay: FFReplay { length, delay: 0 },
            kind: FFEffectKind::Rumble {
                strong_magnitude: magnitude,
                weak_magnitude: 25,
            },
        }
    }

    #[test]
    fn latest_rumble_is_bounded_and_fenced_by_owner_and_route() {
        let feedback = Feedback::new().unwrap();
        let wake = Arc::new(Wake::new().unwrap());
        feedback.change(
            Some(Arc::new(File::open("/dev/null").unwrap().into())),
            wake.clone(),
        );
        let serial = feedback.request.lock().unwrap().serial;
        for i in 0..200 {
            feedback.publish(serial, i % MAX_EFFECTS, Some(effect_data(20, 25)));
        }
        let latest = 199 % MAX_EFFECTS;
        feedback.publish(serial, latest - 1, None);
        assert_eq!(feedback.request.lock().unwrap().play.unwrap().id, latest);
        feedback.publish(serial, latest, None);
        assert!(feedback.request.lock().unwrap().play.is_none());
        feedback.publish(serial, latest, Some(effect_data(40, 45)));
        feedback.change(None, wake.clone());
        feedback.change(
            Some(Arc::new(File::open("/dev/null").unwrap().into())),
            wake,
        );
        feedback.publish(serial, latest, Some(effect_data(30, 35)));
        assert!(feedback.request.lock().unwrap().play.is_none());
    }

    #[test]
    #[ignore = "requires an isolated Linux uinput environment and WDECK_TEST_UINPUT=1"]
    fn kernel_slow_motor_does_not_block_game_upload_erase_or_cross_routes() {
        if std::env::var("WDECK_TEST_UINPUT").as_deref() != Ok("1") {
            return;
        }
        let pad = Gamepad::create().unwrap();
        let mut game = RawDevice::open(pad.node()).unwrap();
        let wake = Arc::new(Wake::new().unwrap());
        let (release, gate) = mpsc::channel();
        let motor = FakeMotor::with_gate(Some(gate));
        pad.play_on(Some(motor.fd.clone()), wake.clone());
        let mut effect = game.upload_ff_effect(effect_data(500, 100)).unwrap();
        motor.start_effect(&mut effect);
        // A blocked physical upload must not hold the private uinput server.
        let start = Instant::now();
        let mut another = game.upload_ff_effect(effect_data(300, 200)).unwrap();
        another.play(1).unwrap();
        drop(effect);
        drop(another);
        assert!(start.elapsed() < Duration::from_millis(500));
        let retiring = pad.stop_feedback(wake.clone()).unwrap();
        assert!(!retiring
            .settled(Instant::now() + RETIRE_WAIT, false)
            .unwrap());
        release.send(0).unwrap();
        let mut fds = [readable(wake.fd())];
        while !retiring.settled(Instant::now(), false).unwrap() {
            wait(&mut fds, Some(Duration::from_millis(50))).unwrap();
            wake.clear();
        }
        assert_eq!(motor.erases.load(Ordering::Acquire), 1);
        for event in motor.events.try_iter() {
            assert!(matches!(event, Motor::Play(0)), "{event:?}");
        }
        assert!(pad.is_live());
    }

    #[test]
    #[ignore = "requires an isolated Linux uinput environment and WDECK_TEST_UINPUT=1"]
    fn kernel_failed_upload_drops_requests_until_a_fresh_play_after_backoff() {
        if std::env::var("WDECK_TEST_UINPUT").as_deref() != Ok("1") {
            return;
        }
        let pad = Gamepad::create().unwrap();
        let mut game = RawDevice::open(pad.node()).unwrap();
        let (release, gate) = mpsc::channel();
        let motor = FakeMotor::with_gate(Some(gate));
        pad.play_on(Some(motor.fd.clone()), Arc::new(Wake::new().unwrap()));
        let mut effect = game.upload_ff_effect(effect_data(500, 100)).unwrap();
        motor.start_effect(&mut effect);
        release.send(-libc::ETIMEDOUT).unwrap();
        let until = Instant::now() + UPLOAD_WAIT;
        while pad.feedback.request.lock().unwrap().uploading {
            assert!(Instant::now() < until);
            thread::yield_now();
        }
        for _ in 0..32 {
            effect.play(1).unwrap();
        }
        assert!(motor
            .events
            .recv_timeout(UPLOAD_WAIT + Duration::from_millis(100))
            .is_err());
        effect.play(1).unwrap();
        assert!(matches!(motor.next(), Motor::Upload(_)));
        assert!(matches!(motor.next(), Motor::Play(1)));
        effect.stop().unwrap();
        assert!(matches!(motor.next(), Motor::Play(0)));
    }

    #[test]
    #[ignore = "requires an isolated Linux uinput environment and WDECK_TEST_UINPUT=1"]
    fn kernel_reuses_motor_slot_and_stops_on_request_deadline() {
        if std::env::var("WDECK_TEST_UINPUT").as_deref() != Ok("1") {
            return;
        }
        let pad = Gamepad::create().unwrap();
        let mut game = RawDevice::open(pad.node()).unwrap();
        let motor = FakeMotor::start();
        let wake = Arc::new(Wake::new().unwrap());
        pad.play_on(Some(motor.fd.clone()), wake);
        let mut effect = game.upload_ff_effect(effect_data(500, 100)).unwrap();
        motor.start_effect(&mut effect);
        assert!(matches!(motor.next(), Motor::Play(1)));
        effect.stop().unwrap();
        assert!(matches!(motor.next(), Motor::Play(0)));
        effect.update(effect_data(60, 100)).unwrap();
        effect.play(1).unwrap();
        assert!(matches!(motor.next(), Motor::Play(1)));
        assert!(matches!(
            motor.events.recv_timeout(Duration::from_millis(350)),
            Ok(Motor::Play(0))
        ));
        effect.play(1).unwrap();
        assert!(matches!(motor.next(), Motor::Play(1)));
        effect.update(effect_data(500, 200)).unwrap();
        effect.play(1).unwrap();
        assert!(matches!(motor.next(), Motor::Play(0)));
        assert!(matches!(motor.next(), Motor::Upload(data) if data == effect_data(500, 200)));
        assert!(matches!(motor.next(), Motor::Play(1)));
        drop(effect);
        assert!(matches!(motor.next(), Motor::Play(0)));
        assert_eq!(motor.erases.load(Ordering::Acquire), 0);
    }

    #[test]
    #[ignore = "requires an isolated Linux uinput environment and WDECK_TEST_UINPUT=1"]
    fn kernel_xbox_reports_and_foreground_rumble() {
        if std::env::var("WDECK_TEST_UINPUT").as_deref() != Ok("1") {
            return;
        }
        let pad = Gamepad::create().unwrap();
        let mut game = RawDevice::open(pad.node()).unwrap();
        assert_eq!(game.name(), Some(VIRTUAL_NAME));
        assert_eq!(
            (game.input_id().vendor(), game.input_id().product()),
            (0x045e, 0x028e)
        );
        set_nonblocking(game.as_raw_fd()).unwrap();

        let mut state = Controls::default();
        let changes = [(KEY, 0x130, 1), (ABS, 0, 77), (ABS, 16, -1), (ABS, 2, 5)];
        let report = changes.map(|(kind, code, value)| {
            assert!(state.update(kind, code, value));
            InputEvent::new(kind, code, value)
        });
        let sync = InputEvent::new(0, 0, 0);
        let mut events = report.to_vec();
        events.push(sync);
        pad.emit(&events).unwrap();
        let read_report = |game: &mut RawDevice| {
            let mut poll = [readable(game.as_raw_fd())];
            wait(&mut poll, Some(Duration::from_secs(1))).unwrap();
            game.fetch_events()
                .unwrap()
                .map(|event| (event.event_type().0, event.code(), event.value()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            read_report(&mut game),
            [changes.as_slice(), &[(0, 0, 0)]].concat()
        );
        state.neutralize(&pad).unwrap();
        assert_eq!(
            read_report(&mut game),
            [
                (KEY, 0x130, 0),
                (ABS, 0, 0),
                (ABS, 2, 0),
                (ABS, 16, 0),
                (0, 0, 0)
            ]
        );
        assert!(state.centered());

        let mut mapped = MappedReport::default();
        for down in [true, false] {
            mapped
                .accept(OutputEvent::Button(
                    OutputButton::Gamepad(crate::Button::South),
                    down,
                ))
                .unwrap();
        }
        mapped.flush(&mut state, &pad).unwrap();
        assert_eq!(
            read_report(&mut game),
            [(KEY, 0x130, 1), (0, 0, 0), (KEY, 0x130, 0), (0, 0, 0)]
        );
        assert!(state.centered());

        stage_six_axes(&mut mapped);
        mapped.flush(&mut state, &pad).unwrap();
        assert_eq!(read_report(&mut game), SIX_AXES);
        state.neutralize(&pad).unwrap();
        assert_eq!(
            read_report(&mut game),
            SIX_AXES.map(|(kind, code, _)| (kind, code, 0))
        );

        let motor = FakeMotor::start();
        let wake = Arc::new(Wake::new().unwrap());
        let original = FFEffectData {
            direction: 1,
            trigger: FFTrigger::default(),
            replay: FFReplay {
                length: 900,
                delay: 100,
            },
            kind: FFEffectKind::Rumble {
                strong_magnitude: u16::MAX,
                weak_magnitude: 234,
            },
        };
        // The consumer can allocate a rumble effect in the background.
        let mut effect = game.upload_ff_effect(original).unwrap();
        effect.play(3).unwrap();
        assert!(motor
            .events
            .recv_timeout(Duration::from_millis(50))
            .is_err());
        pad.play_on(Some(motor.fd.clone()), wake.clone());
        let until = Instant::now() + Duration::from_secs(2);
        loop {
            // A request queued during the authorization transition is discarded.
            effect.play(3).unwrap();
            match motor.events.recv_timeout(Duration::from_millis(50)) {
                Ok(Motor::Upload(data)) => {
                    assert_eq!(Some(data), rumble(original));
                    break;
                }
                unexpected => assert!(Instant::now() < until, "{unexpected:?}"),
            }
        }
        assert!(matches!(
            motor.events.recv_timeout(Duration::from_secs(1)),
            Ok(Motor::Play(1))
        ));
        let retiring = pad.stop_feedback(wake.clone()).unwrap();
        let mut fds = [readable(wake.fd())];
        while !retiring.settled(Instant::now(), false).unwrap() {
            wait(&mut fds, Some(Duration::from_millis(50))).unwrap();
            wake.clear();
        }
        assert!(matches!(
            motor.events.recv_timeout(Duration::from_secs(1)),
            Ok(Motor::Play(0))
        ));
        effect.play(1).unwrap();
        let deadline = Instant::now() + Duration::from_millis(50);
        while let Ok(event) = motor
            .events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            // EVIOCRMFF may deliver its own stop in addition to the explicit stop.
            assert!(matches!(event, Motor::Play(0)), "{event:?}");
        }
        let removed = FakeMotor::start();
        pad.play_on(Some(removed.fd.clone()), wake.clone());
        let until = Instant::now() + Duration::from_secs(2);
        loop {
            effect.play(1).unwrap();
            match removed.events.recv_timeout(Duration::from_millis(50)) {
                Ok(Motor::Play(1)) => break,
                unexpected => assert!(Instant::now() < until, "{unexpected:?}"),
            }
        }
        drop(removed);
        let retiring = pad.stop_feedback(wake.clone()).unwrap();
        while !retiring.settled(Instant::now(), true).unwrap() {
            wait(&mut fds, Some(Duration::from_millis(50))).unwrap();
            wake.clear();
        }
        drop(effect);
        pad.invalidate();
        assert!(!pad.is_live());
        let until = Instant::now() + RETIRE_WAIT;
        while pad.node().exists() {
            assert!(Instant::now() < until, "failed pad node was not removed");
            thread::sleep(Duration::from_millis(5));
        }
    }
}
