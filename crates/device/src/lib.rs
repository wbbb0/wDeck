mod command;
mod system;

use command::PairProcess;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::BTreeMap, fmt, thread, time::Duration};
pub use system::{AudioLevel, Backlight, PowerState, UpdateState};
use system::{BOTTOM, MAIN};
use wdeck_protocol::{Control, Emphasis, Field, Page, Status, Style};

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
            "connect_failed" => Self::ConnectFailed,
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
    pub output_volume: Option<AudioLevel>,
    pub input_volume: Option<AudioLevel>,
    pub main_backlight: Option<Backlight>,
    pub bottom_backlight: Option<Backlight>,
}

impl DeviceSnapshot {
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
    Update,
    Power,
}

impl Section {
    fn parse(section: &str) -> Option<Self> {
        match section.trim_start_matches("device.") {
            "network" | "wifi" => Some(Self::Network),
            "bluetooth" => Some(Self::Bluetooth),
            "audio" => Some(Self::Audio),
            "display" => Some(Self::Display),
            "update" | "updates" => Some(Self::Update),
            "power" => Some(Self::Power),
            _ => None,
        }
    }

    fn page(self) -> Page {
        let (key, title) = match self {
            Self::Network => ("device.network", "Wi-Fi"),
            Self::Bluetooth => ("device.bluetooth", "蓝牙"),
            Self::Audio => ("device.audio", "音频"),
            Self::Display => ("device.display", "显示"),
            Self::Update => ("device.update", "系统与运行器版本"),
            Self::Power => ("device.power", "电池与供电"),
        };
        Page::new(key, title)
    }
}

#[derive(Clone, Deserialize)]
struct AccessPoint {
    id: String,
    name: String,
    bssid: String,
    strength: u8,
    security: String,
    connected: bool,
    saved: bool,
}

#[derive(Deserialize)]
struct WifiProfile {
    id: String,
    name: String,
    ssid: String,
}

#[derive(Deserialize)]
struct Wifi {
    enabled: bool,
    hardware: bool,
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
    adapters: Vec<Adapter>,
    devices: Vec<BluetoothDevice>,
}

#[derive(Deserialize)]
struct BluetoothDevice {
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
    },
    Join(AccessPoint, bool),
    Confirm {
        operation: &'static str,
        id: String,
        description: String,
    },
    AudioNode {
        input: bool,
        choices: Vec<String>,
    },
    AudioLevel {
        input: bool,
        mute: bool,
    },
    Brightness {
        node: &'static str,
        previous: u32,
        max: u32,
    },
    Pair {
        id: String,
        name: String,
    },
    PairProgress,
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

struct Pairing {
    process: PairProcess,
    name: String,
    event: String,
    code: String,
}

struct DevicePage {
    page: Page,
    actions: BTreeMap<String, Action>,
}

impl DevicePage {
    fn new(page: Page) -> Self {
        Self {
            page,
            actions: BTreeMap::new(),
        }
    }
    fn add(&mut self, field: Field, action: Action) {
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
    pairing: Option<Pairing>,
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
            pairing: None,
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
        let wifi =
            command::backend::<Wifi>(json!({"op":"wifi","quick":true}), Duration::from_secs(4))
                .ok();
        let bluetooth = command::backend::<Bluetooth>(
            json!({"op":"bluetooth","quick":true}),
            Duration::from_secs(4),
        )
        .ok();
        let current = wifi
            .as_ref()
            .and_then(|wifi| wifi.points.iter().find(|point| point.connected));
        DeviceSnapshot {
            power: system::power(),
            wifi: wifi.as_ref().map(|wifi| wifi.enabled && wifi.hardware),
            wifi_name: current.map(|point| clean(&point.name, 64)),
            wifi_signal: current.map(|point| point.strength),
            bluetooth: bluetooth
                .filter(|bt| !bt.adapters.is_empty())
                .map(|bt| bt.adapters.iter().any(|adapter| adapter.powered)),
            output_volume: system::volume(false),
            input_volume: system::volume(true),
            main_backlight: system::backlight(MAIN),
            bottom_backlight: system::backlight(BOTTOM),
        }
    }

    pub fn status(&self) -> Status {
        self.snapshot().status()
    }

    pub fn load(&mut self, section: &str) -> Page {
        let Some(section) = Section::parse(section) else {
            return self.publish(DevicePage::new(
                Page::new("device.invalid", "设备设置").note(DeviceError::Invalid.to_string()),
            ));
        };
        self.current_section = section;
        if section == Section::Bluetooth && self.pairing.is_some() {
            return self.pairing_page();
        }
        self.pairing = None;
        self.reload()
    }

    fn publish(&mut self, mut page: DevicePage) -> Page {
        self.revision = self.revision.saturating_add(1);
        page.page.revision = self.revision;
        let result = page.page.clone();
        self.active = Some(page);
        result
    }

    fn reload(&mut self) -> Page {
        let page = match self.current_section {
            Section::Network => self.wifi_page(),
            Section::Bluetooth => self.bluetooth_page(),
            Section::Audio => self.audio_page(),
            Section::Display => self.brightness_page(),
            Section::Update => update_page(),
            Section::Power => power_page(),
        };
        self.publish(page)
    }

    pub fn apply(&mut self, revision: u64, key: &str, value: &str) -> Result<Page> {
        let current = self.active.as_ref().ok_or(DeviceError::Changed)?;
        if !current.page.accepts(revision, key, value) {
            return Err(DeviceError::Changed);
        }
        let action = current
            .actions
            .get(key)
            .cloned()
            .ok_or(DeviceError::Invalid)?;
        match action {
            Action::Cancel => {
                if let Some(mut pairing) = self.pairing.take() {
                    let _ = pairing.process.send(json!({"action":"cancel"}));
                }
            }
            Action::Join(point, true) => {
                self.ensure_active()?;
                return Ok(self.wifi_prompt(point));
            }
            Action::Join(point, false) => {
                self.backend_write::<Value>(
                    "wifi.connect",
                    &point.id,
                    json!({"secret":value}),
                    26,
                )?;
            }
            Action::Confirm {
                operation,
                id,
                description,
            } => {
                self.ensure_active()?;
                return Ok(self.confirm_page(operation, id, description));
            }
            Action::Backend {
                operation,
                id,
                toggle,
            } => {
                let args = if toggle {
                    json!({"value": value == "true"})
                } else {
                    json!({})
                };
                self.backend_write::<Value>(operation, &id, args, 16)?;
            }
            Action::AudioNode { input, choices } => {
                self.ensure_active()?;
                let node = value
                    .parse::<usize>()
                    .ok()
                    .and_then(|index| choices.get(index))
                    .ok_or(DeviceError::Invalid)?;
                system::set_audio_node(input, node)?;
            }
            Action::AudioLevel { input, mute } => {
                self.ensure_active()?;
                system::set_volume(input, value, mute)?;
            }
            Action::Brightness {
                node,
                previous,
                max,
            } => {
                let percent =
                    BrightnessPercent::new(value.parse().map_err(|_| DeviceError::Invalid)?)?;
                self.set_backlight(node, previous, |_| percent.raw(max))?;
            }
            Action::Pair { id, name } => {
                if self.pairing.is_some() {
                    return Err(DeviceError::Busy);
                }
                self.ensure_active()?;
                let process =
                    PairProcess::start(json!({"op":"bt.pair","id":id,"session":self.session}))?;
                self.pairing = Some(Pairing {
                    process,
                    name,
                    event: "working".into(),
                    code: String::new(),
                });
                return Ok(self.pairing_page());
            }
            Action::PairProgress => return Ok(self.pairing_page()),
            Action::PairAnswer { action } => {
                self.ensure_active()?;
                let pairing = self.pairing.as_mut().ok_or(DeviceError::Changed)?;
                pairing
                    .process
                    .send(json!({"action":action,"value":value}))?;
                pairing.event = "working".into();
                pairing.code.clear();
                return Ok(self.pairing_page());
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
        self.set_backlight(BOTTOM, expected, |_| level)
    }

    /// Set the main display to 1–100% of its current maximum, rounding up.
    /// Pass the last raw requested reading to detect another controller's change.
    pub fn set_main_brightness_percent(&self, expected: u32, percent: u8) -> Result<Backlight> {
        let percent = BrightnessPercent::new(percent)?;
        self.set_backlight(MAIN, expected, |max| percent.raw(max))
    }

    pub fn set_output_volume(&self, percent: u8) -> Result<()> {
        self.ensure_active()?;
        system::set_volume(false, &percent.to_string(), false)
    }

    pub fn adjust_output(&self, increase: bool) -> Result<AudioLevel> {
        self.ensure_active()?;
        let current = system::volume(false).ok_or(DeviceError::Unavailable)?;
        let next = if increase {
            current.percent.saturating_add(5)
        } else {
            current.percent.saturating_sub(5)
        }
        .min(100);
        system::set_volume(false, &next.to_string(), false)?;
        if current.muted && increase {
            system::set_volume(false, "false", true)?;
        }
        system::volume(false).ok_or(DeviceError::Unavailable)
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
        self.ensure_active()?;
        let before = system::backlight(node).ok_or(DeviceError::Unavailable)?;
        if before.write_blocked {
            return Err(DeviceError::Busy);
        }
        if before.requested != expected {
            return Err(DeviceError::Changed);
        }
        let level = level(before.max);
        if level > before.max || level == 0 && node != BOTTOM {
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

    fn ensure_active(&self) -> Result<()> {
        let session = self.session.as_ref().ok_or(DeviceError::Inactive)?;
        command::backend::<Value>(
            json!({"op":"session","session":session}),
            Duration::from_secs(5),
        )
        .map(|_| ())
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

    fn wifi_page(&self) -> DevicePage {
        let mut page = DevicePage::new(Section::Network.page());
        let Ok(wifi) = command::backend::<Wifi>(json!({"op":"wifi"}), Duration::from_secs(8))
        else {
            page.unavailable("无法读取 NetworkManager");
            return page;
        };
        let read_only = self.session.is_none();
        page.add(
            Field::new("device.wifi.power", "Wi-Fi")
                .toggle(wifi.enabled)
                .off(read_only || !wifi.hardware),
            backend_action("wifi.power", "", true),
        );
        if wifi.enabled && wifi.hardware {
            page.add(
                Field::new("device.wifi.scan", "扫描网络")
                    .action()
                    .off(read_only),
                backend_action("wifi.scan", "", false),
            );
            for (index, point) in wifi.points.into_iter().take(28).enumerate() {
                let name = clean(&point.name, 64);
                let security = match point.security.as_str() {
                    "open" => "开放网络",
                    "owe" => "增强开放",
                    "wpa-psk" => "WPA",
                    "sae" => "WPA3",
                    _ => "其他验证",
                };
                let detail = format!(
                    "{} · {}% · {}",
                    security,
                    point.strength,
                    clean(&point.bssid, 32)
                );
                let field = Field::new(format!("device.wifi.join.{index}"), &name).note(detail);
                if point.connected {
                    page.add(
                        field.value("断开").action().off(read_only),
                        Action::Confirm {
                            operation: "wifi.disconnect",
                            id: point.id,
                            description: format!("断开 {name}？"),
                        },
                    );
                } else {
                    let prompt = matches!(point.security.as_str(), "wpa-psk" | "sae");
                    let unsupported = !point.saved && point.security == "other";
                    page.add(
                        field.value("连接").action().off(read_only || unsupported),
                        Action::Join(point, prompt),
                    );
                }
            }
        }
        for (index, profile) in wifi.profiles.into_iter().take(32).enumerate() {
            let name = clean(&profile.name, 64);
            page.add(
                Field::new(
                    format!("device.wifi.forget.{index}"),
                    format!("忘记 {name}"),
                )
                .note(clean(&profile.ssid, 64))
                .action()
                .off(read_only),
                Action::Confirm {
                    operation: "wifi.forget",
                    id: profile.id,
                    description: format!("忘记 {name}？"),
                },
            );
        }
        page
    }

    fn wifi_prompt(&mut self, point: AccessPoint) -> Page {
        let mut page = DevicePage::new(
            Page::new(
                "device.wifi.password",
                format!("连接 {}", clean(&point.name, 64)),
            )
            .style(Style::Dialog),
        );
        let mut password = Field::new("device.wifi.password", "Wi-Fi 密码")
            .password()
            .primary();
        password.control = Control::Text {
            secret: true,
            limit: 63 + usize::from(point.security == "wpa-psk"),
        };
        page.add(password, Action::Join(point.clone(), false));
        if point.saved {
            page.add(
                Field::new("device.wifi.saved", "使用已保存连接").action(),
                Action::Join(point, false),
            );
        }
        page.add(Field::new("device.cancel", "取消").cancel(), Action::Cancel);
        self.publish(page)
    }

    fn bluetooth_page(&self) -> DevicePage {
        let mut page = DevicePage::new(Section::Bluetooth.page());
        let Ok(bluetooth) =
            command::backend::<Bluetooth>(json!({"op":"bluetooth"}), Duration::from_secs(5))
        else {
            page.unavailable("无法读取 BlueZ");
            return page;
        };
        if bluetooth.adapters.is_empty() {
            page.unavailable("找不到蓝牙适配器");
            return page;
        }
        let read_only = self.session.is_none();
        for (index, adapter) in bluetooth.adapters.into_iter().enumerate() {
            page.add(
                Field::new(format!("device.bt.power.{index}"), "蓝牙")
                    .note(clean(&adapter.name, 64))
                    .toggle(adapter.powered)
                    .off(read_only),
                backend_action("bt.power", &adapter.id, true),
            );
            if adapter.powered {
                page.add(
                    Field::new(format!("device.bt.scan.{index}"), "搜索设备")
                        .action()
                        .off(read_only || adapter.discovering),
                    backend_action("bt.scan", &adapter.id, false),
                );
            }
        }
        for (index, device) in bluetooth.devices.into_iter().take(32).enumerate() {
            let name = clean(&device.name, 64);
            let kind = match device.kind.as_str() {
                "controller" => "手柄",
                "audio" => "音频设备",
                _ => "蓝牙设备",
            };
            let detail = format!("{kind} · {}", clean(&device.address, 32));
            let field = Field::new(format!("device.bt.device.{index}"), &name)
                .note(detail)
                .action()
                .off(read_only);
            if device.connected {
                page.add(
                    field.value("断开"),
                    Action::Confirm {
                        operation: "bt.disconnect",
                        id: device.id.clone(),
                        description: format!("断开 {name}？如果这是唯一的手柄，可用触摸屏返回。"),
                    },
                );
            } else if device.paired {
                page.add(
                    field.value("连接"),
                    backend_action("bt.connect", &device.id, false),
                );
            } else {
                page.add(
                    field.value("配对"),
                    Action::Pair {
                        id: device.id.clone(),
                        name: name.clone(),
                    },
                );
            }
            if device.paired {
                page.add(
                    Field::new(format!("device.bt.remove.{index}"), format!("移除 {name}"))
                        .action()
                        .off(read_only),
                    Action::Confirm {
                        operation: "bt.remove",
                        id: device.id,
                        description: format!("移除 {name} 的配对？"),
                    },
                );
            }
        }
        page
    }

    fn confirm_page(&mut self, op: &'static str, id: String, description: String) -> Page {
        let mut page = DevicePage::new(
            Page::new("device.confirm", "确认设备操作")
                .style(Style::Confirm)
                .note(description),
        );
        page.add(
            Field::new("device.confirm.apply", "确认").confirm(Emphasis::Warning),
            Action::Backend {
                operation: op,
                id,
                toggle: false,
            },
        );
        page.add(Field::new("device.cancel", "取消").cancel(), Action::Cancel);
        self.publish(page)
    }

    fn pairing_page(&mut self) -> Page {
        let Some(pairing) = self.pairing.as_mut() else {
            return self.reload();
        };
        let mut finished = None;
        for _ in 0..64 {
            match pairing.process.event() {
                Ok(Some(value)) => {
                    let error = value["error"].as_str().map(DeviceError::from_backend);
                    if let Some(error) = error {
                        finished = Some(Err(error));
                        break;
                    }
                    let event = value["event"].as_str().unwrap_or_default();
                    match event {
                        "ok" => {
                            finished = Some(Ok(()));
                            break;
                        }
                        "rejected" | "timeout" => {
                            finished = Some(Err(DeviceError::from_backend(event)));
                            break;
                        }
                        "working" | "confirm" | "display" | "pin" | "passkey" => {
                            pairing.event = event.into();
                            pairing.code = clean(value["code"].as_str().unwrap_or_default(), 16);
                        }
                        _ => {
                            finished = Some(Err(DeviceError::Unavailable));
                            break;
                        }
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    finished = Some(Err(error));
                    break;
                }
            }
        }
        if let Some(result) = finished {
            self.pairing = None;
            let mut page = self.bluetooth_page();
            match result {
                Ok(()) => page.page.note = "配对完成".into(),
                Err(error) => page.page.error = error.to_string(),
            }
            return self.publish(page);
        }
        let mut page = DevicePage::new(
            Page::new("device.bt.pairing", format!("配对 {}", pairing.name)).style(Style::Dialog),
        );
        match pairing.event.as_str() {
            "confirm" => {
                page.page.note = if pairing.code.is_empty() {
                    "确认这是你正在配对的设备。".into()
                } else {
                    format!("检查两台设备显示的配对码是否一致。{}", pairing.code)
                };
                page.add(
                    Field::new("device.bt.confirm", "确认配对").confirm(Emphasis::Primary),
                    Action::PairAnswer { action: "confirm" },
                );
            }
            "pin" | "passkey" => {
                let mut field = Field::new("device.bt.pin", "输入配对码").password();
                field.control = Control::Text {
                    secret: true,
                    limit: if pairing.event == "pin" { 16 } else { 6 },
                };
                page.add(field, Action::PairAnswer { action: "pin" });
            }
            "display" => page.page.note = format!("在蓝牙设备上输入 {}。", pairing.code),
            _ => page.page.note = "等待设备响应。".into(),
        }
        page.add(
            Field::new("device.bt.progress", "检查配对进度").action(),
            Action::PairProgress,
        );
        page.add(Field::new("device.cancel", "取消").cancel(), Action::Cancel);
        self.publish(page)
    }

    fn audio_page(&self) -> DevicePage {
        let mut page = DevicePage::new(Section::Audio.page());
        let read_only = self.session.is_none();
        for (input, kind, label) in [(false, "output", "声音输出"), (true, "input", "声音输入")]
        {
            if let Ok((nodes, current)) = system::audio_nodes(input) {
                if !nodes.is_empty() {
                    let mut labels = vec!["选择设备".to_owned()];
                    labels.extend(nodes.iter().map(|node| {
                        if node.description.is_empty() {
                            node.name.clone()
                        } else {
                            node.description.clone()
                        }
                    }));
                    let index = nodes
                        .iter()
                        .position(|node| Some(&node.name) == current.as_ref())
                        .map_or(0, |index| index + 1);
                    let mut choices = vec![String::new()];
                    choices.extend(nodes.into_iter().map(|node| node.name));
                    page.add(
                        Field::new(format!("device.audio.{kind}.device"), label)
                            .choice(labels, index)
                            .off(read_only),
                        Action::AudioNode { input, choices },
                    );
                }
            }
            if let Some(volume) = system::volume(input) {
                page.add(
                    Field::new(
                        format!("device.audio.{kind}.volume"),
                        format!("{label}音量"),
                    )
                    .range(0, 100, 1, i32::from(volume.percent.min(100)))
                    .off(read_only),
                    Action::AudioLevel { input, mute: false },
                );
                page.add(
                    Field::new(format!("device.audio.{kind}.mute"), format!("{label}静音"))
                        .toggle(volume.muted)
                        .off(read_only),
                    Action::AudioLevel { input, mute: true },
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
            if let Some(backlight) = system::backlight(node) {
                let mut field = Field::new(format!("device.display.{key}"), name)
                    .range(1, 100, 1, i32::from(backlight.percent.max(1)))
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
    }
}

fn update_page() -> DevicePage {
    let update = system::update();
    let mut page = DevicePage::new(Section::Update.page().note("在线更新未检查"));
    let show = |key, label, value: Option<String>| {
        Field::new(key, label)
            .value(value.unwrap_or_else(|| "未知".into()))
            .readonly()
    };
    page.page
        .push(show("device.update.current", "已安装版本", update.current));
    page.page
        .push(show("device.update.channel", "更新通道", update.channel));
    page.page
        .push(show("device.update.previous", "上一版本", update.previous));
    page.page.push(show(
        "device.update.pending",
        "待重启",
        update
            .pending
            .or_else(|| update.pending_known.then(|| "无待重启部署".into())),
    ));
    page.page.push(show(
        "device.update.proton",
        "Proton 11 ARM64",
        update.proton,
    ));
    page.page.push(show(
        "device.update.slr4",
        "Steam Linux Runtime 4",
        update.runtime,
    ));
    page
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
            id: "/test/ap".into(),
            name: "Wi-Fi".into(),
            bssid: "".into(),
            strength: 80,
            security: "wpa-psk".into(),
            connected: false,
            saved: true,
        };
        let password = device.wifi_prompt(point);
        let field = &password.fields[0];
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
