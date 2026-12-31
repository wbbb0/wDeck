pub mod armada;
mod command;
pub mod links;
mod pairing;
mod system;
mod wifi_job;
mod wireless;
pub use system::recovery::recover_interrupted_audio;
pub use system::thermal::{chip_temperatures, ChipTemperatures};
pub use wifi_job::{WifiJob, WifiOutcome};
pub const RESET_AUDIO: &str = "device.audio.reset.apply";

pub use command::PairingScope;
use pairing::Pairing;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::BTreeMap, fmt, thread, time::Duration};
pub use system::{
    has_bottom_panel, power as power_state, AudioCommand, AudioLevel, AudioReading, AudioStatus,
    AudioTarget, Backlight, PowerState,
};
use system::{BOTTOM, MAIN};
use wdeck_protocol::{Control, Emphasis, Field, Page, Status, Style};
use wdeck_proxy::{
    network::{Kind, Network},
    NetworkKey, Settings,
};
pub use wireless::{saved_networks, SavedNetworks};

pub type Result<T> = std::result::Result<T, DeviceError>;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceError {
    Invalid,
    Inactive,
    Denied,
    Unavailable,
    Unsupported,
    Timeout,
    Changed,
    Busy,
    ConnectFailed,
    Cancelled,
    CredentialUnverified,
    ConnectPending,
    Rejected,
    Failed,
}

impl DeviceError {
    fn from_backend(code: &str) -> Self {
        match code {
            "invalid" => Self::Invalid,
            "inactive" => Self::Inactive,
            "denied" => Self::Denied,
            "unavailable" => Self::Unavailable,
            "unsupported" => Self::Unsupported,
            "changed" => Self::Changed,
            "timeout" => Self::Timeout,
            "busy" => Self::Busy,
            "connect_failed" => Self::ConnectFailed,
            "cancelled" => Self::Cancelled,
            "credential_unverified" => Self::CredentialUnverified,
            "connect_pending" => Self::ConnectPending,
            "rejected" => Self::Rejected,
            _ => Self::Failed,
        }
    }
}

impl fmt::Display for DeviceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Invalid => "选项或数值无效",
            Self::Inactive => "请在当前本地活动的 wDeck 会话中修改设备设置",
            Self::Denied => "系统拒绝了此操作",
            Self::Unavailable => "无法读取此设备或系统服务",
            Self::Unsupported => "此设备或网络的配置需要系统工具",
            Self::Timeout => "设备在等待时间内没有响应",
            Self::Changed => "设备状态已变化，请刷新后重试",
            Self::Busy => "设备设置正由其他操作控制",
            Self::ConnectFailed => "连接失败，请检查信号和网络凭据",
            Self::Cancelled => "已取消网络操作",
            Self::CredentialUnverified => "无法确认本次输入的密码是否用于连接",
            Self::ConnectPending => "系统仍在尝试连接，请稍后刷新",
            Self::Rejected => "已取消或设备拒绝了配对",
            Self::Failed => "系统未能完成设备操作",
        })
    }
}

impl std::error::Error for DeviceError {}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct DeviceSnapshot {
    pub power: PowerState,
    pub wifi: Option<bool>,
    pub wifi_name: Option<String>,
    pub wifi_signal: Option<u8>,
    pub bluetooth: Option<bool>,
    #[serde(default)]
    pub bluetooth_connected: bool,
    #[serde(default)]
    pub wifi_switch: bool,
    #[serde(default)]
    pub bluetooth_switch: Option<String>,
    pub output_volume: Option<AudioReading>,
    pub input_volume: Option<AudioReading>,
    pub main_backlight: Option<Backlight>,
    pub bottom_backlight: Option<Backlight>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LocalStatus {
    pub power: PowerState,
    pub main_backlight: Option<Backlight>,
    pub bottom_backlight: Option<Backlight>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RadioStatus {
    pub wifi: Option<bool>,
    pub wifi_name: Option<String>,
    pub wifi_signal: Option<u8>,
    pub bluetooth: Option<bool>,
    pub bluetooth_connected: bool,
    pub wifi_switch: bool,
    pub bluetooth_switch: Option<String>,
}

impl DeviceSnapshot {
    pub fn merge_local(&mut self, status: LocalStatus) {
        self.power = status.power;
        self.main_backlight = status.main_backlight;
        self.bottom_backlight = status.bottom_backlight;
    }

    pub fn merge_radio(&mut self, status: RadioStatus) {
        self.wifi = status.wifi;
        self.wifi_name = status.wifi_name;
        self.wifi_signal = status.wifi_signal;
        self.bluetooth = status.bluetooth;
        self.bluetooth_connected = status.bluetooth_connected;
        self.wifi_switch = status.wifi_switch;
        self.bluetooth_switch = status.bluetooth_switch;
    }

    pub fn merge_audio(&mut self, status: AudioStatus) {
        self.output_volume = status.output;
        self.input_volume = status.input;
    }

    pub fn status(&self) -> Status {
        Status {
            battery: self
                .power
                .battery_percent
                .map(|charge| format!("{charge}%"))
                .unwrap_or_default(),
            plugged: self.power.plugged == Some(true),
            wifi: self.wifi,
            bluetooth: self.bluetooth,
            // Publish only the visible level so small fluctuations don't redraw every client.
            wifi_bars: self
                .wifi_signal
                .filter(|_| self.wifi == Some(true))
                .map(|signal| match signal {
                    0..=33 => 1,
                    34..=66 => 2,
                    _ => 3,
                }),
            bluetooth_connected: self.bluetooth == Some(true) && self.bluetooth_connected,
            ..Status::default()
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Section {
    Network,
    Bluetooth,
    Audio,
    Display,
    Power,
}

impl Section {
    fn parse(section: &str) -> Option<Self> {
        match section.trim_start_matches("device.") {
            "network" | "wifi" => Some(Self::Network),
            "bluetooth" => Some(Self::Bluetooth),
            "audio" => Some(Self::Audio),
            "display" => Some(Self::Display),
            "power" => Some(Self::Power),
            _ => None,
        }
    }

    fn page(self) -> Page {
        let (key, title) = match self {
            Self::Network => ("device.network", "Wi-Fi"),
            Self::Bluetooth => ("device.bluetooth", "蓝牙"),
            Self::Audio => ("device.audio", "声音"),
            Self::Display => ("device.display", "显示"),
            Self::Power => ("device.power", "电池信息"),
        };
        Page::new(key, title)
    }
}

#[derive(Clone, Deserialize)]
struct AccessPoint {
    #[serde(flatten)]
    target: WifiTarget,
    name: String,
    strength: u8,
    security: String,
    connected: bool,
    #[serde(default)]
    active_uuid: String,
    identity: Option<Network>,
    #[serde(default)]
    profiles_incomplete: bool,
    #[serde(default)]
    activating: bool,
    profiles: Vec<BoundProfile>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
struct WifiTarget {
    id: String,
    network: String,
    bssid: String,
    #[serde(default)]
    owner: String,
    #[serde(default)]
    bus: String,
    #[serde(default)]
    proof: String,
    #[serde(default)]
    active: String,
}

#[derive(Clone, Deserialize, Serialize)]
struct ProfileTarget {
    id: String,
    path: String,
    binding: String,
    #[serde(default)]
    owner: String,
    #[serde(default)]
    bus: String,
}

#[derive(Clone, Deserialize)]
struct BoundProfile {
    profile: String,
    target: WifiTarget,
    active: bool,
}

#[derive(Deserialize)]
struct WifiProfile {
    #[serde(flatten)]
    target: ProfileTarget,
    name: String,
    ssid: String,
    #[serde(default)]
    replace_secret: bool,
    #[serde(default)]
    active: bool,
}

#[derive(Deserialize)]
struct Wifi {
    enabled: bool,
    hardware: bool,
    #[serde(default)]
    activating: bool,
    #[serde(default)]
    scan_due: bool,
    profile_next: Option<String>,
    #[serde(default)]
    profile_current: Option<String>,
    #[serde(default)]
    wired_profiles: Vec<Network>,
    points: Vec<AccessPoint>,
    profiles: Vec<WifiProfile>,
}

#[derive(Deserialize)]
struct Adapter {
    id: String,
    name: String,
    powered: bool,
    discovering: bool,
}

#[derive(Deserialize)]
struct Bluetooth {
    #[serde(default)]
    connected: bool,
    adapters: Vec<Adapter>,
    devices: Vec<BluetoothDevice>,
}

#[derive(Deserialize)]
struct BluetoothDevice {
    adapter: String,
    id: String,
    address: String,
    name: String,
    kind: String,
    paired: bool,
    connected: bool,
}

#[derive(Clone)]
enum Action {
    Backend {
        operation: &'static str,
        id: String,
        toggle: bool,
        args: Value,
    },
    Open(Box<DevicePage>),
    Join {
        point: WifiTarget,
        profile: Option<ProfileTarget>,
    },
    SaveNetwork,
    WifiPage(String),
    WifiProxy(Box<Network>),
    Confirm {
        operation: &'static str,
        id: String,
        description: String,
        args: Value,
    },
    ResetAudio(system::recovery::Plan),
    AudioNode {
        current: Option<AudioTarget>,
        choices: Vec<AudioTarget>,
    },
    AudioLevel {
        target: AudioTarget,
        mute: bool,
    },
    Brightness {
        node: &'static str,
        previous: u32,
        max: u32,
        ally_proof: Option<String>,
    },
    Pair {
        id: String,
        adapter: String,
        address: String,
        name: String,
    },
    PairProgress,
    WifiRefresh,
    PairAnswer {
        action: &'static str,
    },
    Cancel,
}

struct BrightnessPercent(u8);

impl BrightnessPercent {
    fn new(percent: u8) -> Result<Self> {
        if (1..=100).contains(&percent) {
            Ok(Self(percent))
        } else {
            Err(DeviceError::Invalid)
        }
    }

    fn raw(&self, max: u32) -> u32 {
        (u64::from(self.0) * u64::from(max)).div_ceil(100) as u32
    }
}

#[derive(Clone)]
struct DevicePage {
    page: Page,
    actions: BTreeMap<String, Action>,
    audio: AudioStatus,
    wifi_scan_due: bool,
    proxy: Option<std::sync::Arc<Settings>>,
}

impl DevicePage {
    fn new(page: Page) -> Self {
        Self {
            page,
            actions: BTreeMap::new(),
            audio: AudioStatus::default(),
            wifi_scan_due: false,
            proxy: None,
        }
    }
    fn add(&mut self, field: Field, action: Action) {
        use wdeck_protocol::PendingAction as Pending;
        let field = match &action {
            Action::Join { .. }
            | Action::Backend {
                operation: "bt.connect",
                ..
            } => field.while_running(Pending::Connect),
            Action::Backend {
                operation: "wifi.scan",
                ..
            } => field.while_running(Pending::ScanNetworks),
            Action::Backend {
                operation: "bt.scan",
                ..
            } => field.while_running(Pending::ScanDevices),
            Action::Backend {
                operation: "wifi.disconnect" | "bt.disconnect",
                ..
            } => field.while_running(Pending::Disconnect),
            Action::Backend { .. } => field.while_running(Pending::Apply),
            Action::Pair { .. } => field.while_running(Pending::Pair),
            Action::ResetAudio(_) => field.while_running(Pending::ResetAudio),
            Action::AudioNode { .. } => field.while_running(Pending::SwitchAudio),
            Action::AudioLevel { mute: true, .. } => field.while_running(Pending::MuteAudio),
            _ => field,
        };
        self.actions.insert(field.key.clone(), action);
        self.page.push(field);
    }
    fn unavailable(&mut self, label: &str) {
        self.page
            .push(Field::new("device.unavailable", label).readonly());
    }
}

pub struct Device {
    session: Option<String>,
    revision: u64,
    current_section: Section,
    active: Option<DevicePage>,
    parents: Vec<DevicePage>,
    pairing: Option<Pairing>,
    pairing_scope: PairingScope,
}

impl Default for Device {
    fn default() -> Self {
        Self::new()
    }
}

impl Device {
    pub fn new() -> Self {
        Self {
            session: None,
            revision: 0,
            current_section: Section::Network,
            active: None,
            parents: Vec::new(),
            pairing: None,
            pairing_scope: PairingScope::default(),
        }
    }

    pub fn for_session(session_id: impl Into<String>) -> Result<Self> {
        let session_id = session_id.into();
        if session_id.is_empty()
            || session_id.len() > 32
            || !session_id.bytes().all(|byte| byte.is_ascii_alphanumeric())
        {
            return Err(DeviceError::Inactive);
        }
        Ok(Self {
            session: Some(session_id),
            ..Self::new()
        })
    }

    pub fn snapshot(&self) -> DeviceSnapshot {
        let mut status = DeviceSnapshot::default();
        status.merge_local(self.local_status());
        status.merge_radio(self.radio_status());
        status.merge_audio(self.audio_status());
        status
    }

    pub fn local_status(&self) -> LocalStatus {
        LocalStatus {
            power: system::power(),
            main_backlight: system::backlight(MAIN),
            bottom_backlight: system::backlight(BOTTOM),
        }
    }

    pub fn audio_status(&self) -> AudioStatus {
        system::audio_status()
    }

    pub fn audio_reading(&self, input: bool) -> Option<AudioReading> {
        system::audio_reading(input).ok()
    }

    pub fn active_audio(&self) -> AudioStatus {
        self.active
            .as_ref()
            .map(|page| page.audio.clone())
            .unwrap_or_default()
    }

    pub fn radio_status(&self) -> RadioStatus {
        let wifi =
            command::backend::<Wifi>(json!({"op":"wifi","quick":true}), Duration::from_secs(9))
                .ok();
        let bluetooth = command::backend::<Bluetooth>(
            json!({"op":"bluetooth","quick":true}),
            Duration::from_secs(4),
        )
        .ok();
        let current = wifi
            .as_ref()
            .and_then(|wifi| wifi.points.iter().find(|point| point.connected));
        RadioStatus {
            wifi: wifi.as_ref().map(|wifi| wifi.enabled && wifi.hardware),
            wifi_name: current.map(|point| clean(&point.name, 64)),
            wifi_signal: current.map(|point| point.strength),
            bluetooth: bluetooth
                .as_ref()
                .filter(|bt| !bt.adapters.is_empty())
                .map(|bt| bt.adapters.iter().any(|adapter| adapter.powered)),
            bluetooth_connected: bluetooth.as_ref().is_some_and(|bt| bt.connected),
            wifi_switch: wifi.as_ref().is_some_and(|wifi| wifi.hardware),
            bluetooth_switch: bluetooth
                .as_ref()
                .and_then(|bt| match bt.adapters.as_slice() {
                    [adapter] => Some(adapter.id.clone()),
                    _ => None,
                }),
        }
    }

    pub fn status(&self) -> Status {
        self.snapshot().status()
    }

    pub fn load(&mut self, section: &str) -> Page {
        self.load_target(section, PairingScope::default(), None)
    }

    pub fn load_target(
        &mut self,
        section: &str,
        scope: PairingScope,
        profile_uuid: Option<&str>,
    ) -> Page {
        self.parents.clear();
        self.pairing = None;
        self.pairing_scope = scope;
        let Some(section) = Section::parse(section) else {
            return self.publish(DevicePage::new(
                Page::new("device.invalid", "设备设置").note(DeviceError::Invalid.to_string()),
            ));
        };
        self.current_section = section;
        if matches!(section, Section::Network) && profile_uuid.is_some() {
            let page = self.wifi_page(profile_uuid);
            return self.publish(page);
        }
        self.reload()
    }

    fn publish(&mut self, mut page: DevicePage) -> Page {
        self.revision = self.revision.saturating_add(1);
        page.page.revision = self.revision;
        let result = page.page.clone();
        self.active = Some(page);
        result
    }

    fn enter(&mut self, page: DevicePage) -> Page {
        if let Some(parent) = self.active.take() {
            self.parents.push(parent);
        }
        self.publish(page)
    }

    fn reload(&mut self) -> Page {
        self.parents.clear();
        let page = match self.current_section {
            Section::Network => self.wifi_page(None),
            Section::Bluetooth => self.bluetooth_page(),
            Section::Audio => self.audio_page(),
            Section::Display => self.brightness_page(),
            Section::Power => power_page(),
        };
        self.publish(page)
    }

    pub fn apply(&mut self, revision: u64, key: &str, value: &str) -> Result<Page> {
        self.apply_scoped(revision, key, value, || true)
    }

    pub fn apply_scoped(
        &mut self,
        revision: u64,
        key: &str,
        value: &str,
        live: impl Fn() -> bool,
    ) -> Result<Page> {
        let current = self.active.as_ref().ok_or(DeviceError::Changed)?;
        if !live() || !current.page.accepts(revision, key, value) {
            return Err(DeviceError::Changed);
        }
        let action = current
            .actions
            .get(key)
            .cloned()
            .ok_or(DeviceError::Invalid)?;
        match action {
            Action::Open(menu) => return Ok(self.enter(*menu)),
            Action::Cancel => {
                if self.pairing.take().is_some() {
                    let mut page = self.bluetooth_page();
                    page.page.note = "已取消配对".into();
                    return Ok(self.publish(page));
                }
                if let Some(parent) = self.parents.pop() {
                    return Ok(self.publish(parent));
                }
            }
            Action::SaveNetwork => {
                let mut menu = current.clone();
                let field = menu
                    .page
                    .fields
                    .iter_mut()
                    .find(|f| f.key == key)
                    .ok_or(DeviceError::Invalid)?;
                field.control = Control::Toggle(value == "true");
                return Ok(self.publish(menu));
            }
            Action::WifiProxy(_) => return Err(DeviceError::Invalid),
            Action::Join { .. }
            | Action::Backend {
                operation: "wifi.forget",
                ..
            } => {
                // Only the session's dedicated, cancellable job may commit these.
                return Err(DeviceError::Inactive);
            }
            Action::WifiPage(cursor) => {
                let page = self.read_wifi_batch(wireless::Batch::Next(&cursor), live)?;
                return Ok(self.publish(page));
            }
            Action::WifiRefresh => {
                let page = self.read_wifi_batch(wireless::Batch::First, live)?;
                self.parents.clear();
                return Ok(self.publish(page));
            }
            Action::Confirm {
                operation,
                id,
                description,
                args,
            } => {
                return Ok(self.confirm_page(operation, id, description, args));
            }
            Action::Backend {
                operation: "wifi.scan",
                ..
            } => self.scan_wifi(false, live)?,
            Action::Backend {
                operation,
                id,
                toggle,
                mut args,
            } => {
                if toggle {
                    args["value"] = json!(value == "true");
                }
                let result = self.backend_write::<Value>(operation, &id, args, 16);
                if operation == "wifi.disconnect" {
                    return self.wifi_write_result(result);
                }
                result?;
            }
            Action::ResetAudio(plan) => {
                if command::ally_platform() {
                    return Err(DeviceError::Unavailable);
                }
                self.ensure_active()?;
                let complete = system::recovery::run(&plan)?;
                let mut page = self.reload();
                page.note = if complete {
                    "已重新初始化音频设备"
                } else {
                    "声卡配置已恢复，请检查音量、静音和默认设备"
                }
                .into();
                return Ok(page);
            }
            Action::AudioNode { current, choices } => {
                self.ensure_active()?;
                let node = value
                    .parse::<usize>()
                    .ok()
                    .and_then(|index| index.checked_sub(1))
                    .and_then(|index| choices.get(index))
                    .ok_or(DeviceError::Invalid)?;
                system::set_audio_node(current.as_ref(), node, live)?;
            }
            Action::AudioLevel { target, mute } => {
                let change = if mute {
                    AudioCommand::Mute(value.parse().map_err(|_| DeviceError::Invalid)?)
                } else {
                    AudioCommand::Absolute(value.parse().map_err(|_| DeviceError::Invalid)?)
                };
                self.change_audio(&target, change, live)?;
            }
            Action::Brightness {
                node,
                previous,
                max,
                ally_proof,
            } => {
                let percent =
                    BrightnessPercent::new(value.parse().map_err(|_| DeviceError::Invalid)?)?;
                if node == MAIN && command::ally_platform() {
                    let proof = ally_proof.as_deref().ok_or(DeviceError::Changed)?;
                    self.set_ally_brightness(previous, percent, Some((max, proof)))?;
                } else {
                    self.set_backlight(node, previous, |_| percent.raw(max))?;
                }
            }
            Action::Pair {
                id,
                adapter,
                address,
                name,
            } => {
                if self.pairing.is_some() {
                    return Err(DeviceError::Busy);
                }
                let session = self.session.as_ref().ok_or(DeviceError::Inactive)?;
                let request = self.revision;
                let pairing = Pairing::start(
                    request,
                    self.pairing_scope.clone(),
                    id,
                    name,
                    json!({
                        "op":"bt.pair", "adapter":adapter, "address":address, "session":session,
                    }),
                )?;
                let page = pairing.page();
                self.parents.clear();
                self.pairing = Some(pairing);
                return Ok(self.publish(page));
            }
            Action::PairProgress => {
                if let Some(page) = self.poll_pairing() {
                    return Ok(page);
                }
                return self
                    .active
                    .as_ref()
                    .map(|page| page.page.clone())
                    .ok_or(DeviceError::Changed);
            }
            Action::PairAnswer { action } => {
                if let Some(page) = self.poll_pairing() {
                    return Ok(page);
                }
                let pairing = self.pairing.as_mut().ok_or(DeviceError::Changed)?;
                pairing.answer(action, value)?;
                let page = pairing.page();
                return Ok(self.publish(page));
            }
        }
        Ok(self.reload())
    }

    pub fn bottom_backlight(&self) -> Option<Backlight> {
        system::backlight(BOTTOM)
    }
    pub fn main_backlight(&self) -> Option<Backlight> {
        system::backlight(MAIN)
    }

    /// Use the last raw requested reading to avoid clobbering a change made by another controller.
    pub fn set_bottom_backlight(&self, expected: u32, level: u32) -> Result<Backlight> {
        if command::ally_platform() {
            return Err(DeviceError::Unavailable);
        }
        self.set_backlight(BOTTOM, expected, |_| level)
    }

    /// Transient session override, including zero. The caller must retain a
    /// durable recovery lease; ordinary brightness controls use percentages.
    pub fn set_main_backlight(&self, expected: u32, level: u32) -> Result<Backlight> {
        if command::ally_platform() {
            return Err(DeviceError::Unavailable);
        }
        self.write_backlight(MAIN, expected, |_| level, true)
    }

    /// Set the main display to 1–100% of its current maximum, rounding up.
    /// Pass the last raw requested reading to detect another controller's change.
    pub fn set_main_brightness_percent(&self, expected: u32, percent: u8) -> Result<Backlight> {
        let percent = BrightnessPercent::new(percent)?;
        if command::ally_platform() {
            return self.set_ally_brightness(expected, percent, None);
        }
        self.set_backlight(MAIN, expected, |max| percent.raw(max))
    }

    fn set_ally_brightness(
        &self,
        expected: u32,
        percent: BrightnessPercent,
        reviewed: Option<(u32, &str)>,
    ) -> Result<Backlight> {
        if !command::managed_ally() {
            return Err(DeviceError::Inactive);
        }
        self.backend_write(
            "ally.backlight.set",
            "",
            json!({"expected":expected,"percent":percent.0,"reviewed":reviewed}),
            5,
        )
    }

    pub fn change_audio(
        &self,
        target: &AudioTarget,
        change: AudioCommand<'_>,
        live: impl Fn() -> bool,
    ) -> Result<AudioReading> {
        self.ensure_active()?;
        system::change_audio(target, change, live).map(|(reading, _)| reading)
    }

    /// Step the verified output and report whether its readback changed.
    pub fn step_output_volume(
        &self,
        target: &AudioTarget,
        steps: &[bool],
        live: impl Fn() -> bool,
    ) -> Result<(AudioReading, bool)> {
        if target.input() {
            return Err(DeviceError::Invalid);
        }
        self.ensure_active()?;
        system::change_audio(target, AudioCommand::Steps(steps), live)
    }

    pub fn active(&self) -> bool {
        self.ensure_active().is_ok()
    }

    fn set_backlight(
        &self,
        node: &'static str,
        expected: u32,
        level: impl FnOnce(u32) -> u32,
    ) -> Result<Backlight> {
        self.write_backlight(node, expected, level, false)
    }
    fn write_backlight(
        &self,
        node: &'static str,
        expected: u32,
        level: impl FnOnce(u32) -> u32,
        transient: bool,
    ) -> Result<Backlight> {
        self.ensure_active()?;
        let before = system::backlight(node).ok_or(DeviceError::Unavailable)?;
        if before.write_blocked {
            return Err(DeviceError::Busy);
        }
        if before.requested != expected {
            return Err(DeviceError::Changed);
        }
        let level = level(before.max);
        if level > before.max || level == 0 && node != BOTTOM && !transient {
            return Err(DeviceError::Invalid);
        }
        self.backend_write::<Value>("brightness", node, json!({"value":level}), 5)?;
        for _ in 0..6 {
            let after = system::backlight(node).ok_or(DeviceError::Unavailable)?;
            if after.requested == level && after.actual == level && !after.write_blocked {
                return Ok(after);
            }
            thread::sleep(Duration::from_millis(35));
        }
        Err(DeviceError::Changed)
    }

    /// Validate the active logind seat, then a caller-owned scope (e.g. an input
    /// authorization). Consume the original deadline *after* both checks.
    /// Call on a worker immediately before dispatching an external operation.
    pub fn active_for(&self, still_current: impl FnOnce() -> bool) -> bool {
        self.verify_session()
            .is_ok_and(|permit| still_current() && permit.consume().is_ok())
    }

    fn verify_session(&self) -> Result<command::WritePermit> {
        let session = self.session.as_ref().ok_or(DeviceError::Inactive)?;
        command::session_write_permit(session)
    }

    fn ensure_active(&self) -> Result<()> {
        self.verify_session()?.consume()
    }

    fn backend_write<T: DeserializeOwned>(
        &self,
        op: &str,
        id: &str,
        mut extra: Value,
        timeout: u64,
    ) -> Result<T> {
        let session = self.session.as_ref().ok_or(DeviceError::Inactive)?;
        extra["session"] = json!(session);
        extra["op"] = json!(op);
        extra["id"] = json!(id);
        command::backend(extra, Duration::from_secs(timeout))
    }

    fn confirm_page(
        &mut self,
        op: &'static str,
        id: String,
        mut description: String,
        args: Value,
    ) -> Page {
        if op == "wifi.forget" {
            match self.active.as_ref().and_then(|menu| menu.proxy.as_deref()) {
                Some(settings) if settings.saved_bindings().contains_key(&id) => {
                    description.push_str("将解除该网络的代理绑定，保留代理清单条目。");
                }
                None => description.push_str("无法核实代理绑定，请在「关联网络」中检查。"),
                _ => {}
            }
        }
        let mut page = DevicePage::new(
            Page::new(
                "device.confirm",
                match op {
                    "wifi.disconnect" => "断开 Wi-Fi",
                    "wifi.forget" => "忘记网络",
                    "bt.disconnect" => "断开蓝牙设备",
                    "bt.remove" => "取消配对",
                    _ => "确认设备操作",
                },
            )
            .style(Style::Confirm)
            .note(description),
        );
        page.add(
            Field::new(
                if op == "wifi.forget" {
                    wifi_job::FORGET
                } else {
                    "device.confirm.apply"
                },
                match op {
                    "wifi.forget" => "忘记网络",
                    "bt.remove" => "取消配对",
                    _ => "断开连接",
                },
            )
            .confirm(if matches!(op, "wifi.forget" | "bt.remove") {
                Emphasis::Danger
            } else {
                Emphasis::Warning
            }),
            Action::Backend {
                operation: op,
                id,
                toggle: false,
                args,
            },
        );
        page.add(Field::new("device.cancel", "取消").cancel(), Action::Cancel);
        self.enter(page)
    }

    fn wifi_write_result(&mut self, result: Result<Value>) -> Result<Page> {
        match result {
            Ok(_) => Ok(self.reload()),
            Err(
                error @ (DeviceError::Changed
                | DeviceError::ConnectPending
                | DeviceError::ConnectFailed),
            ) => {
                self.parents.clear();
                let mut fresh = self.wifi_page(None);
                if error != DeviceError::ConnectPending {
                    fresh.page.error = error.to_string();
                }
                Ok(self.publish(fresh))
            }
            Err(error) => Err(error),
        }
    }

    fn audio_page(&self) -> DevicePage {
        let mut page = DevicePage::new(Section::Audio.page());
        let read_only = self.session.is_none();
        for (input, kind, section) in [(false, "output", "输出"), (true, "input", "输入")] {
            let Ok(nodes) = system::audio_nodes(input) else {
                continue;
            };
            if !nodes.nodes.is_empty() {
                let mut labels = vec!["选择设备".to_owned()];
                labels.extend(nodes.nodes.iter().map(|node| node.label()));
                let current = nodes.current.map(|i| nodes.nodes[i].target.clone());
                let choices = nodes.nodes.iter().map(|node| node.target.clone()).collect();
                page.add(
                    Field::new(
                        format!("device.audio.{kind}.device"),
                        format!("{section}设备"),
                    )
                    .section(section)
                    .choice(labels, nodes.current.map_or(0, |i| i + 1))
                    .off(read_only),
                    Action::AudioNode { current, choices },
                );
            }
            if let Some(reading) = nodes.reading() {
                let volume = reading.level;
                let target = reading.target.clone();
                page.add(
                    Field::new(
                        format!("device.audio.{kind}.volume"),
                        if input { "麦克风音量" } else { "音量" },
                    )
                    .range(0, 100, 1, i32::from(volume.percent.min(100)))
                    .range_format(wdeck_protocol::RangeFormat::Percent)
                    .default_value_if(reading.default_percent())
                    .off(read_only),
                    Action::AudioLevel {
                        target: target.clone(),
                        mute: false,
                    },
                );
                page.add(
                    Field::new(
                        format!("device.audio.{kind}.mute"),
                        if input { "麦克风静音" } else { "静音" },
                    )
                    .toggle(volume.muted)
                    .off(read_only),
                    Action::AudioLevel { target, mute: true },
                );
                if input {
                    page.audio.input = Some(reading);
                } else {
                    page.audio.output = Some(reading);
                }
            }
        }
        if !read_only && !command::ally_platform() {
            if let Ok(plan) = system::recovery::plan(page.audio.output.as_ref().map(|r| &r.target))
            {
                let title = "重新初始化音频设备";
                let mut confirm = DevicePage::new(
                    Page::new("device.confirm", title)
                        .style(Style::Confirm)
                        .note("内置声卡将暂时断开约 6 秒，同一声卡上的播放和录音可能中断。"),
                );
                confirm.audio = page.audio.clone();
                confirm.add(
                    Field::new(RESET_AUDIO, "重新初始化").confirm(Emphasis::Warning),
                    Action::ResetAudio(plan),
                );
                confirm.add(Field::new("device.cancel", "取消").cancel(), Action::Cancel);
                page.add(
                    Field::new("device.audio.reset", title)
                        .section("设备维护")
                        .action(),
                    Action::Open(Box::new(confirm)),
                );
            }
        }
        if page.page.fields.is_empty() {
            page.unavailable("无法读取 PipeWire / WirePlumber");
        }
        page
    }

    fn brightness_page(&self) -> DevicePage {
        let mut page = DevicePage::new(Section::Display.page());
        for (node, key, name) in [(MAIN, "main", "主屏亮度"), (BOTTOM, "bottom", "副屏亮度")]
        {
            let sample = if node == MAIN && command::ally_platform() {
                system::ally_backlight().map(|sample| (sample.reading, Some(sample.proof)))
            } else {
                system::backlight(node).map(|reading| (reading, None))
            };
            if let Some((backlight, ally_proof)) = sample {
                let mut field = Field::new(format!("device.display.{key}"), name)
                    .range(1, 100, 1, i32::from(backlight.percent))
                    .range_format(wdeck_protocol::RangeFormat::Percent)
                    .default_value_if(backlight.default_percent())
                    .off(self.session.is_none() || backlight.write_blocked);
                if backlight.write_blocked {
                    field.detail = "由 Armada 的副屏亮度设置控制".into();
                }
                if backlight.percent == 0 {
                    field.value = "当前背光关闭".into();
                }
                page.add(
                    field,
                    Action::Brightness {
                        node,
                        previous: backlight.requested,
                        max: backlight.max,
                        ally_proof,
                    },
                );
            }
        }
        if page.page.fields.is_empty() {
            page.unavailable("未发现受支持的显示背光");
        }
        page
    }
}

fn backend_action(operation: &'static str, id: &str, toggle: bool) -> Action {
    Action::Backend {
        operation,
        id: id.to_owned(),
        toggle,
        args: json!({}),
    }
}

fn power_page() -> DevicePage {
    let power = system::power();
    let mut page = DevicePage::new(Section::Power.page());
    if let Some(percent) = power.battery_percent {
        page.page.push(
            Field::new("device.power.charge", "电量")
                .value(format!("{percent}%"))
                .readonly(),
        );
    }
    if let Some(plugged) = power.plugged {
        page.page.push(
            Field::new("device.power.supply", "外接供电")
                .value(if plugged { "已连接" } else { "未连接" })
                .readonly(),
        );
    }
    if let Some(status) = &power.status {
        let detail = match status.as_str() {
            "Charging" => "充电中",
            "Discharging" => "放电中",
            "Full" => "已充满",
            "Not charging" => "暂停充电",
            _ => "未知",
        };
        page.page.push(
            Field::new("device.power.state", "电池状态")
                .value(detail)
                .readonly(),
        );
    }
    if let Some(temperature) = power.temperature_tenths_c {
        page.page.push(
            Field::new("device.power.temperature", "电池温度")
                .value(format!("{:.1} °C", f64::from(temperature) / 10.0))
                .readonly(),
        );
    }
    if page.page.fields.is_empty() {
        page.unavailable("无法读取电池与供电状态");
    }
    page
}

fn clean(text: &str, max: usize) -> String {
    text.chars()
        .filter(|c| {
            !c.is_control() && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .take(max)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidebar_reports_connections_separately_from_radio_power() {
        let mut snapshot = DeviceSnapshot::default();
        let mut radio = RadioStatus {
            wifi: Some(true),
            bluetooth: Some(true),
            ..Default::default()
        };
        snapshot.merge_radio(radio.clone());
        let status = snapshot.status();
        assert_eq!(status.wifi_bars, None);
        assert!(!status.bluetooth_connected);
        assert_eq!(status.bluetooth, Some(true));
        radio.bluetooth_connected = true;
        for (signal, bars) in [(0, 1), (33, 1), (34, 2), (66, 2), (67, 3), (100, 3)] {
            radio.wifi_signal = Some(signal);
            snapshot.merge_radio(radio.clone());
            assert_eq!(snapshot.status().wifi_bars, Some(bars));
            assert!(snapshot.status().bluetooth_connected);
        }
        radio.wifi = Some(false);
        radio.bluetooth = None;
        snapshot.merge_radio(radio);
        assert_eq!(snapshot.status().wifi_bars, None);
        assert!(!snapshot.status().bluetooth_connected);
        snapshot.merge_radio(RadioStatus::default());
        assert_eq!(snapshot.status(), Status::default());
    }

    #[test]
    fn main_brightness_rejects_out_of_range_percent_and_requires_active_session() {
        let device = Device::new();
        for percent in [0, 101] {
            assert_eq!(
                device.set_main_brightness_percent(2048, percent),
                Err(DeviceError::Invalid)
            );
        }
        for percent in [1, 100] {
            assert_eq!(
                device.set_main_brightness_percent(2048, percent),
                Err(DeviceError::Inactive)
            );
        }
    }

    #[test]
    fn brightness_rounds_to_the_smallest_raw_level_that_displays_the_selected_percent() {
        for percent in 1..=100 {
            let level = BrightnessPercent::new(percent).unwrap().raw(4096);
            assert_eq!(level * 100 / 4096, u32::from(percent));
            assert!((level - 1) * 100 / 4096 < u32::from(percent));
        }
        for (percent, expected) in [(1, 42_949_673), (99, 4_252_017_623), (100, u32::MAX)] {
            assert_eq!(
                BrightnessPercent::new(percent).unwrap().raw(u32::MAX),
                expected
            );
        }
    }

    #[test]
    fn password_page_codes_and_session_controls_are_scoped_to_current_page() {
        let mut device = Device::new();
        let point = AccessPoint {
            target: WifiTarget {
                id: "/test/ap".into(),
                bssid: "".into(),
                network: "test".into(),
                ..Default::default()
            },
            name: "Wi-Fi".into(),
            strength: 80,
            security: "wpa-psk".into(),
            connected: false,
            active_uuid: String::new(),
            identity: None,
            profiles_incomplete: false,
            activating: false,
            profiles: Vec::new(),
        };
        let password = device.publish(wireless::wifi_menu(&point, &[], false));
        let field = password.field("device.wifi.password").unwrap();
        assert!(matches!(
            field.control,
            Control::Text {
                secret: true,
                limit: 64
            }
        ));
        assert!(field.value.is_empty());
        assert_eq!(
            device.apply(password.revision.saturating_sub(1), &field.key, "test12345"),
            Err(DeviceError::Changed)
        );
        assert_eq!(
            device.apply(password.revision, &field.key, "test12345"),
            Err(DeviceError::Inactive)
        );
        assert!(Device::for_session("../session").is_err());
    }
}
