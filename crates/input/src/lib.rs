//! The wDeck seat input thread. Session state enters by command, and UI actions are events.

mod bottom;
mod directions;
mod engine;
#[cfg(target_os = "linux")]
mod linux;
mod preset;
pub mod remote;
mod routing;
mod sidebar;
mod system_keys;
#[cfg(test)]
mod tests;
#[cfg(target_os = "linux")]
mod wake;
mod worker;

pub use directions::*;
#[cfg(target_os = "linux")]
pub use linux::Gamepad;
pub use preset::*;
pub use routing::*;
use serde::{Deserialize, Serialize};
pub use sidebar::*;
pub use system_keys::*;
pub use worker::{spawn, spawn_simulated, spawn_simulated_with_keys, InputCommands, InputWorker};

#[cfg(not(target_os = "linux"))]
#[derive(Debug)]
pub struct Gamepad(());

#[cfg(not(target_os = "linux"))]
impl Gamepad {
    pub fn create() -> std::io::Result<std::sync::Arc<Self>> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "gamepads require Linux",
        ))
    }

    pub fn node(&self) -> &std::path::Path {
        unreachable!("private gamepads cannot be created on this platform")
    }

    pub fn is_live(&self) -> bool {
        false
    }

    #[cfg(test)]
    pub(crate) fn test_handle() -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self(()))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Target {
    Disabled,
    Ui { window: u32 },
    Game { window: u32 },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Notice {
    pub id: String,
    pub generation: u64,
    pub visible_until: std::time::Instant,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct AxisCalibration {
    pub minimum: i32,
    pub center: i32,
    pub maximum: i32,
    pub invert: bool,
}

impl Default for AxisCalibration {
    fn default() -> Self {
        Self {
            minimum: -32768,
            center: 0,
            maximum: 32767,
            invert: false,
        }
    }
}

impl AxisCalibration {
    pub fn valid(self, axis: Axis) -> bool {
        self.minimum < self.maximum
            && (axis.trigger() || self.minimum < self.center && self.center < self.maximum)
    }

    pub fn normalize(self, axis: Axis, value: i32) -> f32 {
        if !self.valid(axis) {
            return 0.0;
        }
        let value = i64::from(value.clamp(self.minimum, self.maximum));
        let minimum = i64::from(self.minimum);
        let maximum = i64::from(self.maximum);
        let center = i64::from(self.center);
        if axis.trigger() {
            let normalized = (value - minimum) as f32 / (maximum - minimum) as f32;
            if self.invert {
                1.0 - normalized
            } else {
                normalized
            }
        } else {
            let scale = if value < center {
                center - minimum
            } else {
                maximum - center
            };
            let normalized = (value - center) as f32 / scale as f32;
            if self.invert {
                -normalized
            } else {
                normalized
            }
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct DeviceSelector {
    /// Exact name. Configure only devices belonging to this session's input path.
    pub name: String,
    pub vendor: Option<u16>,
    pub product: Option<u16>,
    /// Stable symlink or sysfs prefix. Useful when two real devices share a name.
    pub path: Option<String>,
    /// Override Linux EV_KEY codes by normalized button. `None` disables a code.
    pub buttons: std::collections::BTreeMap<Button, Option<u16>>,
    /// Override Linux EV_ABS codes by normalized axis. `None` disables a code.
    pub axes: std::collections::BTreeMap<Axis, Option<u16>>,
    /// Per-axis raw ranges reused when this selected device reconnects.
    pub calibration: std::collections::BTreeMap<Axis, AxisCalibration>,
}

#[derive(Clone, Debug, Default)]
pub struct InputOptions {
    pub system_keys: SystemKeys,
    pub devices: Vec<DeviceSelector>,
    /// Supply the main session Xwayland display explicitly. Retains its original value.
    pub display: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeviceInfo {
    pub id: u64,
    pub name: String,
    pub path: String,
    pub buttons: Vec<Button>,
    pub axes: Vec<Axis>,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Navigation {
    Confirm,
    Back,
    Menu,
    Options,
    Up,
    Down,
    Left,
    Right,
    PreviousTab,
    NextTab,
    Top,
    Select,
    Start,
    RightTrigger,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HomeAction {
    ToggleSwitcher,
    PreviousTask,
    ShowHome,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BottomState {
    On,
    Off,
    Suspended,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BottomAction {
    Key { key: Key, pressed: bool },
    MouseButton { button: MouseButton, pressed: bool },
    Move { dx: i16, dy: i16 },
    Scroll { horizontal: i8, vertical: i8 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Observation {
    pub device: u64,
    pub generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DeviceSample {
    Button {
        button: Button,
        pressed: bool,
    },
    Axis {
        axis: Axis,
        raw: i32,
        normalized: f32,
    },
}

#[derive(Clone, Debug)]
pub enum InputCommand {
    SetDirections {
        generation: u64,
        version: u64,
        table: Option<Box<DirectionTable>>,
    },
    CancelDirectionKeyboard {
        token: DirectionToken,
    },
    /// Atomic snapshot for a confirmed target, or staged between BeginFocus and ConfirmFocus.
    SetRoutes {
        generation: u64,
        routes: Box<InputRoutes>,
    },
    Contact {
        generation: u64,
        /// Required on press. Continuations follow their captured press identity.
        revision: u64,
        contact: Contact,
        phase: InputPhase,
    },
    StartObservation {
        generation: u64,
        observation: Observation,
    },
    /// Observe only de-ambiguated direction/A/B press edges on the verified
    /// paired Xbox node, without routing that controller to the background.
    StartDirectionRecording {
        generation: u64,
        observation: Observation,
    },
    StopObservation(Observation),
    /// Session already validated the keyboard/editor token under this snapshot.
    RoutedKey {
        generation: u64,
        revision: u64,
        key: Key,
        ctrl: bool,
        alt: bool,
        shift: bool,
    },
    TouchKey {
        generation: u64,
        key: Key,
        ctrl: bool,
        alt: bool,
        shift: bool,
    },
    /// Physical activity reporting is opt-in, independently of output focus.
    SetIdleTracking(bool),
    /// Close intercepted input before dimming; reopen on positive readback.
    SetMainAwake(bool),
    BeginFocus {
        generation: u64,
        /// Active seat observation used by the session when requesting focus.
        seat_sequence: Option<u64>,
    },
    /// Stop all output for a native menu or an unmanaged switch-only window.
    /// Only global Home/QuickAccess gestures remain available. A ready event
    /// acknowledges neutralization without preparing a target output lease.
    SuspendFocus {
        generation: u64,
    },
    ConfirmFocus {
        generation: u64,
        seat_sequence: Option<u64>,
        target: Target,
        preset: Preset,
        /// Reserve the new target for keyboard navigation before opening its input route.
        /// The token must be nonzero and valid within this generation.
        keyboard_capture: Option<u64>,
    },
    SetPreset(Preset),
    /// Route the verified native source to this isolated device. `None` revokes it.
    RouteGamepad {
        generation: u64,
        request: u64,
        pad: Option<std::sync::Arc<Gamepad>>,
    },
    /// Intercept controller navigation while keeping the confirmed text target.
    /// A zero token releases the current capture.
    KeyboardCapture {
        generation: u64,
        token: u64,
    },
    /// Opt into SidebarGesture for QuickAccess and Sidebar mappings. Does not alter Home.
    RecordSidebarBanner {
        changed_at: std::time::Instant,
        banner: SidebarBanner,
    },
    SetDoubleClick(bool),
    ConfigureDevices(Vec<DeviceSelector>),
    SetCalibration {
        device: u64,
        axis: Axis,
        calibration: AxisCalibration,
    },
    ObserveDevice(Option<u64>),
    SetBottomState(BottomState),
    /// Backlight idle interval in seconds. Zero keeps the panel lit.
    SetBottomTimeout(u32),
    BottomContacts {
        generation: u64,
        sequence: u64,
        count: usize,
        editor: Option<u64>,
    },
    BottomBrightness {
        request: u64,
        restored: bool,
    },
    BottomAction {
        generation: u64,
        sequence: u64,
        action: BottomAction,
    },
    /// Forward an atomic lower-screen chord after accepting its touch sequence.
    /// A zero token lets the session resolve the manual keyboard target.
    BottomEditorKey {
        generation: u64,
        sequence: u64,
        token: u64,
        key: Key,
        ctrl: bool,
        alt: bool,
        shift: bool,
    },
    Shutdown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutputLoss {
    TargetGone,
    FocusChanged,
    SeatUnavailable,
    Device(String),
    Backend(String),
}

impl OutputLoss {
    fn target_invalid(&self) -> bool {
        matches!(self, Self::TargetGone | Self::FocusChanged)
    }
}

impl From<String> for OutputLoss {
    fn from(message: String) -> Self {
        Self::Backend(message)
    }
}

impl From<&str> for OutputLoss {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputErrorKind {
    Device,
    Preset,
    Calibration,
}

/// Forwarding is confirmed by the backend, never inferred from a request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PadState {
    Neutral,
    Forwarding,
    WaitingRelease,
    FunctionLayer,
    MappedFunctionLayer,
}

impl PadState {
    pub const fn forwarding(self) -> bool {
        matches!(self, Self::Forwarding | Self::MappedFunctionLayer)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SeatActivityState {
    Active,
    Inactive,
    Unknown,
}

/// Proof of the currently observed Ally authorization. A device pair has a
/// separate lease. Sleeping must recheck this proof immediately before dispatch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SeatTicket {
    pid: i32,
    start: u64,
    root: (u64, u64),
    revision: u64,
}

impl SeatTicket {
    pub fn still_active(self) -> bool {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        return linux::ticket_active(self);
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        false
    }
}

#[derive(Clone, Debug)]
pub struct SeatActivity {
    pub sequence: u64,
    pub state: SeatActivityState,
    pub observed_at: std::time::Instant,
    ticket: Option<SeatTicket>,
    published: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl SeatActivity {
    pub fn ticket(&self) -> Option<SeatTicket> {
        self.ticket
    }

    /// A check against the input publisher, including edges still queued
    /// behind another worker's reply. Consume historical events in order
    /// for timing and cleanup even if they are no longer current.
    pub fn current(&self) -> bool {
        self.published.load(std::sync::atomic::Ordering::Acquire) == self.sequence
    }
}

impl PartialEq for SeatActivity {
    fn eq(&self, other: &Self) -> bool {
        self.sequence == other.sequence && std::sync::Arc::ptr_eq(&self.published, &other.published)
    }
}
impl Eq for SeatActivity {}

/// Coverage of physical activity and evidence of possible wake sources are
/// independent. An empty scan can be complete. The power key has its own bridge.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ActivityCoverage {
    pub observed_at: std::time::Instant,
    pub reliable: bool,
    pub direct: bool,
    pub proxy: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum InputEvent {
    RemotePointer {
        generation: u64,
        window: u32,
        epoch: u64,
        button: remote::Button,
        pressed: bool,
        point: Option<(i16, i16)>,
    },
    DirectionProgress {
        token: DirectionToken,
        entered: u8,
        candidates: u8,
        visible: bool,
        error: bool,
    },
    DirectionComplete {
        token: DirectionToken,
        entry: u8,
        keyboard: bool,
    },
    RoutesReady {
        generation: u64,
        revision: u64,
    },
    Routed {
        generation: u64,
        owner: InputOwner,
        action: RoutedAction,
        phase: InputPhase,
        /// Verified device time of a navigation press, never its dequeue time.
        pressed_at: Option<std::time::Instant>,
    },
    /// The requested sampling channel is unavailable or has been resynchronized.
    ObservationLost(Observation),
    Observed {
        observation: Observation,
        sample: DeviceSample,
    },
    SeatActivity(SeatActivity),
    MainGate {
        awake: bool,
    },
    Activity,
    ActivityCoverage(ActivityCoverage),
    Stopped {
        generation: u64,
    },
    /// The acknowledged request has reached a neutral or forwarding state.
    GamepadState {
        generation: u64,
        request: u64,
        state: PadState,
    },
    FocusReady {
        generation: u64,
    },
    OutputLost {
        generation: u64,
        reason: OutputLoss,
    },
    Navigate {
        generation: u64,
        action: Navigation,
        pressed: bool,
    },
    KeyboardPad {
        generation: u64,
        token: u64,
        action: Navigation,
        pressed: bool,
    },
    KeyboardPadReset {
        generation: u64,
        token: u64,
    },
    KeyboardCaptureReady {
        generation: u64,
        token: u64,
    },
    BottomEditorContact {
        generation: u64,
        sequence: u64,
        token: u64,
    },
    BottomEditorKey {
        generation: u64,
        sequence: u64,
        token: u64,
        key: Key,
        ctrl: bool,
        alt: bool,
        shift: bool,
    },
    System {
        generation: u64,
        action: SystemAction,
    },
    MappedSystem {
        generation: u64,
        request: u64,
        action: SystemAction,
    },
    Home {
        generation: u64,
        action: HomeAction,
    },
    Screenshot(ScreenshotPress),
    SidebarGesture {
        press: SidebarPress,
        fn_held: bool,
    },
    QuickAccess {
        generation: u64,
        /// Sampled on the release edge, even if the previous rumble route
        /// is still retiring and cannot acknowledge a neutral report yet.
        fn_held: bool,
    },
    DeviceAdded(DeviceInfo),
    DeviceRemoved {
        device: u64,
    },
    PhysicalButton {
        device: u64,
        button: Button,
        pressed: bool,
    },
    PhysicalAxis {
        device: u64,
        axis: Axis,
        raw: i32,
        normalized: f32,
    },
    BottomWake {
        request: u64,
    },
    BottomIdle,
    Error {
        kind: InputErrorKind,
        message: String,
    },
}

/// Synthetic events are available through `spawn_simulated`, without Linux devices.
#[derive(Clone, Debug)]
pub enum PhysicalEvent {
    #[doc(hidden)]
    ReportGroup(Option<DirectionReport>),
    /// Only for sources whose event clock is verified. Untimed controls cannot
    /// prove which banner was visible when the user pressed the button.
    Timed {
        device: u64,
        at: std::time::Instant,
        sample: DeviceSample,
    },
    /// First read of an untimed managed report. Can disqualify a delayed
    /// edge after a handoff, but never be used as the physical press time.
    #[doc(hidden)]
    Buffered {
        device: u64,
        at: std::time::Instant,
        sample: DeviceSample,
    },
    /// The calibrated Instant is for focus/banner evidence. Only subtract
    /// raw monotonic evdev stamps to classify a chassis hold.
    #[doc(hidden)]
    QuickEdge {
        device: u64,
        at: std::time::Instant,
        stamp: std::time::Duration,
        pressed: bool,
    },
    /// Synthetic reports can supply the same exclusive keyboard read bound
    /// as the Linux backend. This is not the time at the end of a backend wait.
    #[doc(hidden)]
    ReadBefore {
        device: u64,
        stamp: std::time::Duration,
    },
    #[doc(hidden)]
    MappedFrameStart {
        device: u64,
    },
    #[doc(hidden)]
    MappedFrameEnd {
        device: u64,
    },
    #[doc(hidden)]
    Resynchronized {
        device: u64,
        held: Vec<Button>,
        axes: [f32; 6],
    },
    /// Raw Xbox report, ordered after its decoded controls on the input thread.
    #[doc(hidden)]
    NativeControl {
        device: u64,
        kind: u16,
        code: u16,
        value: i32,
    },
    /// Physical evdev only; virtual/program-injected nodes excluded.
    LocalActivity {
        active: bool,
        coverage: ActivityCoverage,
    },
    Connect {
        info: DeviceInfo,
        held: Vec<Button>,
        axes: [f32; 6],
    },
    Disconnect {
        device: u64,
    },
    Button {
        device: u64,
        button: Button,
        pressed: bool,
    },
    Axis {
        device: u64,
        axis: Axis,
        raw: i32,
        normalized: f32,
    },
}

impl PhysicalEvent {
    fn sample(&self) -> Option<(u64, DeviceSample)> {
        Some(match *self {
            Self::Timed { device, sample, .. } | Self::Buffered { device, sample, .. } => {
                (device, sample)
            }
            Self::Button {
                device,
                button,
                pressed,
            } => (device, DeviceSample::Button { button, pressed }),
            Self::Axis {
                device,
                axis,
                raw,
                normalized,
            } => (
                device,
                DeviceSample::Axis {
                    axis,
                    raw,
                    normalized,
                },
            ),
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum OutputButton {
    Key(Key),
    Mouse(MouseButton),
    Gamepad(Button),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum OutputEvent {
    Button(OutputButton, bool),
    Move(i16, i16),
    Scroll(i8, i8),
    Axis(Axis, f32),
    RawAxis(Axis, i32),
}
