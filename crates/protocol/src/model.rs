use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// The reuse key identifies an instance inside the host, never a process.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InstancePolicy {
    Home,
    Singleton,
    PerWork,
    PerInstallation,
    System,
}

struct Host {
    program: &'static str,
    app_id: u32,
    task: &'static str,
    caption: &'static str,
    instances: InstancePolicy,
}

// Keep variant declarations, launch metadata and the enumerable list together.
// Management variants always share the original executable, never a window.
macro_rules! hosts {
    (existing { $($role:ident: $program:literal, $id:literal, $task:literal, $caption:literal, $instances:ident;)* }
     management { $($kind:ident: $app_id:literal, $name:literal, $label:literal, $policy:ident;)* }) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize, Ord, PartialOrd)]
        #[serde(rename_all = "snake_case")]
        pub enum ManagementKind { $($kind,)* }

        #[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize, Ord, PartialOrd)]
        #[serde(rename_all = "snake_case")]
        pub enum Role {
            $($role,)*
            App(ManagementKind),
        }

        impl Role {
            pub const ALL: &'static [Self] = &[$(Self::$role,)* $(Self::App(ManagementKind::$kind),)*];

            const fn host(self) -> Host {
                match self {
                    $(Self::$role => Host {
                        program: $program, app_id: $id, task: $task, caption: $caption,
                        instances: InstancePolicy::$instances,
                    },)*
                    $(Self::App(ManagementKind::$kind) => Host {
                        program: Self::Home.program(), app_id: $app_id, task: $name, caption: $label,
                        instances: InstancePolicy::$policy,
                    },)*
                }
            }
        }
    }
}
hosts! {
    existing {
        Home: "wdeck-home", 902611, "home", "主页", Home;
        Files: "wdeck-files", 902612, "files", "文件管理", Singleton;
        Import: "wdeck-import", 902613, "import:idle", "导入游戏", PerWork;
        Shell: "wdeck-shell", 902614, "shell", "全局侧边栏", System;
        Switcher: "wdeck-switcher", 902615, "switcher", "后台", System;
        Bottom: "wdeck-shell", 902616, "bottom", "副屏", System;
    }
    management {
        Settings: 902617, "settings", "系统设置", Singleton;
        Game: 902618, "game", "游戏管理", PerInstallation;
        Saves: 902619, "saves", "存档管理", PerInstallation;
        Layouts: 902620, "layouts", "按键布局", Singleton;
        Storage: 902621, "storage", "存储管理", Singleton;
        Updates: 902622, "updates", "更新中心", Singleton;
        SteamList: 902623, "steam_list", "Steam 清单", Singleton;
        Gallery: 902624, "gallery", "截图库", Singleton;
        Downloads: 902625, "downloads", "下载管理", Singleton;
    }
}

impl Role {
    pub const fn program(self) -> &'static str {
        self.host().program
    }
    pub const fn app_id(self) -> u32 {
        self.host().app_id
    }
    pub const fn caption(self) -> &'static str {
        self.host().caption
    }
    pub const fn instance_policy(self) -> InstancePolicy {
        self.host().instances
    }
    pub const fn is_layer(self) -> bool {
        matches!(self, Self::Shell | Self::Switcher)
    }
    pub const fn is_management(self) -> bool {
        matches!(self, Self::App(_))
    }
    pub const fn is_builtin_app(self) -> bool {
        !matches!(self.instance_policy(), InstancePolicy::System)
    }
    /// Host resource key and fallback display identity, not an instance ID.
    pub const fn task(self) -> &'static str {
        self.host().task
    }
    /// Exclusion only. An app ID alone cannot authenticate a window.
    pub fn reserved_app_id(id: u32) -> bool {
        Self::ALL.iter().any(|role| role.app_id() == id)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Nav {
    A,
    B,
    X,
    Y,
    Up,
    Down,
    Left,
    Right,
    Lb,
    Rb,
    Lt,
    Rt,
    Search,
    Home,
    Power,
    New,
    Close,
    Select,
}
impl Nav {
    pub fn name(self) -> &'static str {
        match self {
            Self::A => "A",
            Self::B => "B",
            Self::X => "X",
            Self::Y => "Y",
            Self::Up => "↑",
            Self::Down => "↓",
            Self::Left => "←",
            Self::Right => "→",
            Self::Lb => "LB",
            Self::Rb => "RB",
            Self::Lt => "LT",
            Self::Rt => "RT",
            Self::Search => "Ctrl F",
            Self::Home => "Home",
            Self::Power => "⏻",
            Self::New => "Ctrl T",
            Self::Close | Self::Select => "Select",
        }
    }
}
#[derive(Clone, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Theme {
    pub light: bool,
    pub accent: u8,
    pub reduced: bool,
    pub quiet: bool,
}
impl Theme {
    // Positions are persisted IDs. Append new choices without renumbering old ones.
    pub const ACCENTS: &[&str] = &[
        "青柠",
        "薄荷",
        "天蓝",
        "蓝色",
        "紫色",
        "玫红",
        "珊瑚",
        "琥珀",
        "柚橙",
        "樱桃",
        "孔雀青",
        "鸢尾",
        "鼠尾草",
        "雾蓝",
        "藕粉",
        "麦芽",
    ];

    /// Older releases display the default but keep the saved ID across rollbacks.
    pub fn display_accent(id: u8) -> u8 {
        if (id as usize) < Self::ACCENTS.len() {
            id
        } else {
            Self::default().accent
        }
    }
}
#[derive(Clone, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Status {
    pub auto_keyboard: bool,
    pub bottom_keyboard: bool,
    pub keyboard_routing: bool,
    /// The session participates in the public-frame and editor handshake.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub capture_guard: bool,
    /// Report the editor's occupied edge even when input routing is disabled.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    #[serde(rename = "hud_enabled")]
    pub observe_overlay_bounds: bool,
    pub clock: String,
    /// Local day of week, Sunday = 0.
    pub weekday: Option<u8>,
    /// Foreground minutes in the current run of the underlying game.
    pub play_minutes: Option<u64>,
    pub battery: String,
    pub plugged: bool,
    pub wifi: Option<bool>,
    pub bluetooth: Option<bool>,
    /// Connected network strength, 1..=3. None when disconnected or unknown.
    pub wifi_bars: Option<u8>,
    pub bluetooth_connected: bool,
    /// The session currently has an actionable global warning.
    pub has_warnings: bool,
}

#[derive(Clone, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Artwork {
    pub cover: String,
    pub hero: String,
    pub icon: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub logo: String,
}
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Runner {
    #[default]
    Proton,
    Native,
    Java,
    Steam,
    Emulated(PlatformId),
}

impl Runner {
    pub fn platform(self) -> Option<PlatformId> {
        match self {
            Self::Emulated(platform) => Some(platform),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlatformId {
    Switch2,
}

impl PlatformId {
    pub const ALL: &'static [Self] = &[Self::Switch2];

    pub fn label(self) -> &'static str {
        match self {
            Self::Switch2 => "Switch 2",
        }
    }

    pub fn runner_name(self) -> &'static str {
        match self {
            Self::Switch2 => "Banana Native",
        }
    }

    pub fn aliases(self) -> &'static [&'static str] {
        match self {
            Self::Switch2 => &[
                "Nintendo Switch 2",
                "Switch 2",
                "Switch2",
                "NS2",
                "sw2",
                "任天堂 Switch 2",
            ],
        }
    }
}

/// A snapshot for the primary action, never an authorization to launch.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunnerReadiness {
    Unavailable,
    Install,
    Unsupported,
    Busy,
    Prepare,
    Ready,
}

impl RunnerReadiness {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unavailable => "查看原因",
            Self::Install => "安装运行器",
            Self::Unsupported => "查看兼容性",
            Self::Busy => "查看进度",
            Self::Prepare => "准备并启动",
            Self::Ready => "启动游戏",
        }
    }
}
/// A complete presentation snapshot for one install. Permissions for a
/// confirmed action are checked separately against the live run.
#[derive(Clone, Copy, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GameState {
    pub running: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub starting: bool,
    pub paused: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub stoppable: bool,
}

/// A task is independent of the process state. Idle carries only an optional
/// description for the current selection. No task means no sync hints either.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GameTaskKind {
    Idle,
    Syncing,
    Uploading,
    Downloading,
    PendingUpload,
    Conflict,
    Failed,
    Importing,
    ImportPending,
    ImportFailed,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GameTask {
    pub kind: GameTaskKind,
    pub detail: String,
    pub percent: Option<u8>,
}

impl GameTask {
    pub fn importing(&self) -> bool {
        matches!(
            self.kind,
            GameTaskKind::Importing | GameTaskKind::ImportPending | GameTaskKind::ImportFailed
        )
    }

    pub fn label(&self) -> String {
        match self.percent {
            Some(p) => format!("{} · {}%", self.detail, p.min(100)),
            None => self.detail.clone(),
        }
    }
}

#[derive(Clone, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Game {
    pub id: String,
    pub name: String,
    pub developer: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub category: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub makers: Vec<crate::Maker>,
    pub runner: Runner,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub readiness: Option<RunnerReadiness>,
    pub art: Artwork,
    pub favorite: bool,
    pub hidden: bool,
    pub available: bool,
    pub last_played: i64,
    pub added: i64,
    #[serde(flatten)]
    pub state: GameState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<GameTask>,
    pub profile: String,
}
impl Game {
    pub fn importing(&self) -> bool {
        self.task.as_ref().is_some_and(GameTask::importing)
    }

    pub fn search_index(&self) -> crate::SearchIndex {
        crate::SearchIndex::new(self.search_names())
    }

    pub fn search_names(&self) -> impl Iterator<Item = &str> {
        [self.name.as_str(), &self.developer]
            .into_iter()
            .chain(
                self.runner
                    .platform()
                    .into_iter()
                    .flat_map(|p| p.aliases().iter().copied()),
            )
            .chain(self.aliases.iter().map(String::as_str))
            .chain(self.makers.iter().flat_map(|m| m.names()))
    }
    pub fn access_key(&self) -> std::cmp::Reverse<i64> {
        std::cmp::Reverse(self.added.max(self.last_played))
    }
    /// Keep the command paired with the label even if a background scan
    /// finishes between selecting the tile and handling its request.
    pub fn primary_action(&self) -> crate::GameAction {
        if self.state.running || self.state.starting || self.state.paused {
            return crate::GameAction::Play;
        }
        if self.importing() {
            return crate::GameAction::ImportTask;
        }
        if !self.available {
            return crate::GameAction::Details;
        }
        if self.runner.platform().is_some() {
            match self.readiness {
                Some(RunnerReadiness::Ready) => {}
                Some(state) => return crate::GameAction::Runner(state),
                None => return crate::GameAction::Details,
            }
        }
        crate::GameAction::Play
    }
    pub fn action(&self) -> &'static str {
        if self.state.paused {
            "唤醒"
        } else if self.state.starting {
            "正在启动…"
        } else if self.state.running {
            "切回"
        } else {
            match self.primary_action() {
                crate::GameAction::ImportTask => {
                    if self
                        .task
                        .as_ref()
                        .is_some_and(|t| t.kind == GameTaskKind::Importing)
                    {
                        "查看进度"
                    } else {
                        "查看详情"
                    }
                }
                crate::GameAction::Details => "安装管理",
                crate::GameAction::Play
                    if self
                        .task
                        .as_ref()
                        .is_some_and(|t| t.kind == GameTaskKind::Conflict) =>
                {
                    "选择进度"
                }
                crate::GameAction::Runner(state) => state.label(),
                _ => "启动游戏",
            }
        }
    }
    pub fn origin(&self) -> &'static str {
        match self.runner {
            Runner::Steam => "Steam",
            Runner::Java => "Java",
            Runner::Native => "Linux",
            Runner::Proton => "本地游戏",
            Runner::Emulated(platform) => platform.label(),
        }
    }
}
pub const STEAM_APP_ID: &str = ":steam";
pub const SYSTEM_MONITOR_ID: &str = "org.kde.plasma-systemmonitor.desktop";

/// Icon identities change only after a desktop rescan, never on a run or preference update.
#[derive(Clone, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DesktopIcons {
    pub revision: u64,
}
#[derive(Clone, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Application {
    pub id: String,
    pub title: String,
    pub icon: String,
    pub summary: String,
    pub frequent: bool,
    pub last_access: i64,
    pub running: bool,
}
/// The card id names the instance. Its physical drawable and process live
/// in WindowPreview. This stamp is never a reusable window read permit.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PublicFrame {
    pub client: u64,
    pub generation: u64,
    pub content: u64,
    pub privacy: u64,
}

#[derive(Clone, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WindowPreview {
    /// A remap by the same X11 client still retires the old pixels.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub life: u64,
    #[serde(default, alias = "files", skip_serializing_if = "Option::is_none")]
    pub builtin: Option<PublicFrame>,
    #[serde(default)]
    pub blurred: bool,
    pub window: u32,
    pub pid: u32,
    pub start_time: u64,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ImportClose {
    DiscardDraft,
    CancelJob,
    CloseView,
    HideCard,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum TaskClose {
    Import {
        action: ImportClose,
        version: u64,
        epoch: u64,
    },
    EndGame {
        run: String,
    },
    Window {
        #[serde(default, skip_serializing_if = "is_zero")]
        life: u64,
        window: u32,
        pid: u32,
        start_time: u64,
    },
    Steam,
    Internal {
        label: String,
    },
}
impl TaskClose {
    pub fn label(&self) -> &str {
        match self {
            Self::Import { action, .. } => match action {
                ImportClose::DiscardDraft => "丢弃草稿",
                ImportClose::CancelJob => "取消工作",
                ImportClose::CloseView => "关闭界面",
                ImportClose::HideCard => "隐藏工作卡",
            },
            Self::EndGame { .. } => "停止游戏",
            Self::Window { .. } => "关闭窗口",
            Self::Steam => "退出 Steam",
            Self::Internal { label } => label,
        }
    }

    /// Home and Switcher present the same action. The session still owns the
    /// exit target and revalidates it on delivery, including after a thaw.
    pub fn confirmation(&self, name: &str, available: bool) -> Page {
        let stop = matches!(self, Self::EndGame { .. });
        let label = self.label();
        let note = if !available {
            "任务已变化，请重新选择".into()
        } else if stop {
            format!("{name} · 未保存的进度将丢失")
        } else {
            name.to_owned()
        };
        let tone = if stop {
            Emphasis::Danger
        } else {
            Emphasis::Warning
        };
        Page::new("task-confirm", format!("{label}？"))
            .note(note)
            .style(Style::Confirm)
            .fields([
                Field::new("task.cancel", "取消").cancel(),
                Field::new("task.confirm", label)
                    .off(!available)
                    .confirm(tone),
            ])
    }
}
pub const TASK_WINDOW_PAGE: usize = 64;

#[derive(Clone, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Card {
    /// Only a task with multiple selectable windows offers a revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub windows: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<WindowPreview>,
    pub id: String,
    #[serde(default)]
    pub close: Option<TaskClose>,
    /// Presentation only. Updating the consequences of an internal close
    /// must not replace the task or its close capability.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub close_note: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_run: Option<String>,
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub ending: bool,
    pub title: String,
    pub subtitle: String,
    pub art: String,
    pub foreground: bool,
    pub attention: bool,
}
/// A passive projection of the remaining candidates, with no action identifiers.
#[derive(Clone, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DirectionHint {
    pub rows: Vec<DirectionRow>,
    pub entered: u8,
    pub mistake: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DirectionRow {
    pub title: String,
    pub steps: Vec<DirectionStep>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum DirectionStep {
    Up,
    Right,
    Down,
    Left,
}

#[derive(Clone, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Toast {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub thumbnail: String,
    pub id: String,
    pub title: String,
    pub body: String,
    pub generation: u64,
}

/// One presentation on one host, with the remainder of Session's deadline.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NoticeBanner {
    #[serde(flatten)]
    pub toast: Toast,
    pub ticket: u64,
    pub remaining_ms: u32,
    pub enter: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VolumeIndicator {
    pub percent: u8,
    pub muted: bool,
}

#[derive(Clone, Copy, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Style {
    #[default]
    List,
    Dialog,
    Menu,
    Confirm,
    Tiles,
    Appearance,
    Wizard,
    Browser,
    Quick,
    ControlCenter,
    ControlDetail,
    Preview,
    Detail,
    /// Time-stamped previews; only the entries participate in directional focus.
    Feed,
    /// A continuous text document with an optional list of actions.
    Reader,
}
/// A destination relative to the visible source. It grants no authority.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Navigation {
    Child,
    Jump,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum Control {
    Link,
    Jump,
    Menu,
    #[default]
    Action,
    Read,
    Path,
    Toggle(bool),
    Choice {
        items: Vec<String>,
        index: usize,
    },
    Text {
        secret: bool,
        limit: usize,
    },
    Range {
        min: i32,
        max: i32,
        step: i32,
        value: i32,
    },
    Progress {
        done: u64,
        /// Zero means that the work remaining cannot be measured.
        total: u64,
    },
    /// A stable task key identifies the row. Empty quick disables its trailing action.
    Download {
        done: u64,
        total: u64,
        quick: Box<str>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        quick_navigation: Option<Navigation>,
    },
    Image(String),
    Color(u8),
    Curve(Box<crate::Curve>),
}
impl Control {
    pub fn navigation(&self) -> Option<Navigation> {
        match self {
            Self::Link | Self::Download { .. } => Some(Navigation::Child),
            Self::Jump => Some(Navigation::Jump),
            _ => None,
        }
    }

    pub fn is_button(&self) -> bool {
        matches!(self, Self::Action | Self::Link | Self::Jump | Self::Menu)
    }
}
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum Emphasis {
    #[default]
    Normal,
    Primary,
    Warning,
    Danger,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FooterAction {
    pub nav: Nav,
    pub emphasis: Emphasis,
    #[serde(default = "show_hint_by_default", skip_serializing_if = "is_true")]
    pub show_hint: bool,
}
fn show_hint_by_default() -> bool {
    true
}
fn is_true(value: &bool) -> bool {
    *value
}
/// Optional behavior shared by all renderers. These annotations never grant
/// permission to invoke an action. That still requires a fresh page revision.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum EffectTime {
    #[default]
    Immediate,
    NextLaunch,
}
impl EffectTime {
    fn immediate(&self) -> bool {
        *self == Self::Immediate
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum PendingAction {
    ScanNetworks,
    ScanDevices,
    Connect,
    Pair,
    Apply,
    Disconnect,
    MuteAudio,
    SwitchAudio,
    ResetAudio,
}
impl PendingAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::ScanNetworks => "正在扫描网络…",
            Self::ScanDevices => "正在搜索蓝牙设备…",
            Self::Connect => "正在连接…",
            Self::Disconnect => "正在断开连接…",
            Self::Pair => "正在请求配对…",
            Self::Apply => "正在应用…",
            Self::MuteAudio => "正在调整静音…",
            Self::ResetAudio => "正在重新初始化音频设备…",
            Self::SwitchAudio => "正在切换音频设备…",
        }
    }
}
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Field {
    pub key: String,
    pub label: String,
    pub detail: String,
    pub value: String,
    pub icon: String,
    pub control: Control,
    /// Stable wire values parallel to Choice.items. Older controls use an
    /// index in the exact option snapshot authorized by the page revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice_values: Option<Box<[String]>>,
    pub disabled: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub unavailable: String,
    #[serde(default, skip_serializing_if = "EffectTime::immediate")]
    pub effect: EffectTime,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<PendingAction>,
    /// Identity of a live range, independent of its latest displayed value.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub control_generation: u64,
    /// Allow pointer motion to submit intermediate range values when the writer can merge them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub live_range: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range_edit: Option<crate::RangeEdit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range_format: Option<crate::RangeFormat>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_value: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub default_label: String,
    pub primary: bool,
    /// A destructive row is tinted before its separate confirmation opens.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub danger: bool,
    /// The value has a stable meaning across live refreshes of this page.
    /// Leave off for accounts, indexed resources and destructive actions.
    #[serde(default)]
    pub keep_edit: bool,
    /// Disambiguate editors that share a field key across different objects.
    /// Presentation identity only. Submission still needs a current revision.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub edit_generation: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub timestamp: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub notice_new: bool,
    /// Presentation only. A section starts a row and never becomes a focus target.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub section: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inline: bool,
    /// Additional action declared by the page for this control.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub details: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub candidate_text: bool,
    #[serde(default, skip_serializing_if = "is_zero_span")]
    pub span: u8,
    /// Bind an action to the footer without changing its server-side authorization.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub footer: Option<FooterAction>,
}
fn is_zero(value: &u64) -> bool {
    *value == 0
}
fn is_zero_count(value: &usize) -> bool {
    *value == 0
}
fn is_zero_span(value: &u8) -> bool {
    *value == 0
}
impl Field {
    pub fn new(key: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            ..Self::default()
        }
    }
    pub fn note(mut self, detail: impl Into<String>) -> Self {
        self.detail = detail.into();
        self
    }
    pub fn danger(mut self) -> Self {
        self.danger = true;
        self
    }
    pub fn section(mut self, title: impl Into<String>) -> Self {
        self.section = title.into();
        self
    }
    pub fn value(mut self, value: impl Into<String>) -> Self {
        self.value = value.into();
        self
    }
    pub fn glyph(mut self, icon: impl Into<String>) -> Self {
        self.icon = icon.into();
        self
    }
    pub fn candidate_text(mut self) -> Self {
        self.candidate_text = true;
        self
    }
    pub fn details(mut self, key: impl Into<String>) -> Self {
        self.details = key.into();
        self
    }
    pub fn span(mut self, columns: u8) -> Self {
        self.span = columns;
        self
    }
    pub fn while_running(mut self, action: PendingAction) -> Self {
        self.pending = Some(action);
        self
    }
    pub fn next_launch(mut self) -> Self {
        self.effect = EffectTime::NextLaunch;
        self
    }
    pub fn unavailable(mut self, why: impl Into<String>) -> Self {
        self.disabled = true;
        self.unavailable = why.into();
        self
    }
    pub fn unavailable_if(self, disabled: bool, why: impl Into<String>) -> Self {
        if disabled {
            self.unavailable(why)
        } else {
            self
        }
    }
    pub fn off(mut self, disabled: bool) -> Self {
        if !disabled {
            self.unavailable.clear();
        }
        self.disabled = disabled;
        self
    }
    pub fn primary(mut self) -> Self {
        self.primary = true;
        self
    }
    pub fn keep_edit(mut self) -> Self {
        self.keep_edit = true;
        self
    }
    /// One option of a single-selection list, inline or in a popup.
    pub fn choice_row(key: impl Into<String>, label: impl Into<String>, selected: bool) -> Self {
        Self::new(key, label)
            .value(if selected { "✓" } else { "" })
            .action()
    }
    pub fn child(mut self) -> Self {
        self.control = Control::Link;
        self
    }
    pub fn jump(mut self) -> Self {
        self.control = Control::Jump;
        self
    }
    pub fn menu(mut self) -> Self {
        self.control = Control::Menu;
        self
    }
    pub fn action(mut self) -> Self {
        self.control = Control::Action;
        self
    }
    pub fn download(self, done: u64, total: u64, quick: impl Into<String>) -> Self {
        self.download_with_navigation(done, total, quick, None)
    }
    pub fn download_with_navigation(
        mut self,
        done: u64,
        total: u64,
        quick: impl Into<String>,
        navigation: Option<Navigation>,
    ) -> Self {
        let quick = quick.into().into_boxed_str();
        self.control = Control::Download {
            done,
            total,
            quick_navigation: navigation.filter(|_| !quick.is_empty()),
            quick,
        };
        self
    }
    /// B returns, Select requests cancellation, Y submits. A activates focus.
    /// An explicit shortcut has one presentation: dialog buttons or page footer.
    pub fn footer(mut self, nav: Nav, emphasis: Emphasis) -> Self {
        debug_assert!(matches!(
            nav,
            Nav::B | Nav::X | Nav::Y | Nav::Lb | Nav::Rb | Nav::Lt | Nav::Select | Nav::New
        ));
        debug_assert!(self.control.is_button());
        self.footer = Some(FooterAction {
            nav,
            emphasis,
            show_hint: true,
        });
        self
    }
    pub fn show_hint(mut self, show: bool) -> Self {
        if let Some(footer) = &mut self.footer {
            footer.show_hint = show;
        }
        self
    }
    pub fn confirm(self, tone: Emphasis) -> Self {
        self.action().footer(Nav::Y, tone)
    }
    pub fn cancel(self) -> Self {
        self.action().footer(Nav::B, Emphasis::Normal)
    }
    /// Page indices start at zero. The caller chooses when to show the pair.
    pub fn page_buttons(previous: &str, next: &str, index: usize, pages: usize) -> [Self; 2] {
        [
            Self::new(previous, "上一页")
                .action()
                .footer(Nav::Lb, Emphasis::Normal)
                .off(index == 0),
            Self::new(next, "下一页")
                .action()
                .footer(Nav::Rb, Emphasis::Normal)
                .off(index >= pages.saturating_sub(1)),
        ]
    }
    /// A local, read-only connection address with a scannable code.
    pub fn access_code(&self) -> bool {
        self.icon == "access-code" && matches!(self.control, Control::Read)
    }
    pub fn readonly(mut self) -> Self {
        self.control = Control::Read;
        self.disabled = true;
        self
    }
    pub fn edit(mut self, limit: usize) -> Self {
        self.control = Control::Text {
            secret: false,
            limit,
        };
        self
    }
    pub fn password(mut self) -> Self {
        self.control = Control::Text {
            secret: true,
            limit: 1024,
        };
        self.value.clear();
        self
    }
    pub fn toggle(mut self, v: bool) -> Self {
        self.control = Control::Toggle(v);
        self
    }
    pub fn choice(
        mut self,
        items: impl IntoIterator<Item = impl Into<String>>,
        index: usize,
    ) -> Self {
        self.choice_values = None;
        self.control = Control::Choice {
            items: items.into_iter().map(Into::into).collect(),
            index,
        };
        self
    }
    /// Pair each display label with its domain value, independent of order.
    pub fn choice_with_values(
        mut self,
        options: impl IntoIterator<Item = (impl ToString, impl Into<String>)>,
        index: usize,
    ) -> Self {
        let (values, items): (Vec<_>, _) = options
            .into_iter()
            .map(|(value, label)| (value.to_string(), label.into()))
            .unzip();
        self.control = Control::Choice { items, index };
        self.choice_values = Some(values.into_boxed_slice());
        self
    }
    pub fn choice_index(&self, value: &str) -> Option<usize> {
        let Control::Choice { items, .. } = &self.control else {
            return None;
        };
        if let Some(values) = &self.choice_values {
            if values.len() != items.len() || value.is_empty() {
                return None;
            }
            let mut matches = values
                .iter()
                .enumerate()
                .filter(|(_, id)| id.as_str() == value);
            let (index, _) = matches.next()?;
            matches.next().is_none().then_some(index)
        } else {
            value.parse::<usize>().ok().filter(|&i| i < items.len())
        }
    }
    pub fn range(mut self, min: i32, max: i32, step: i32, value: i32) -> Self {
        self.control = Control::Range {
            min,
            max,
            step,
            value,
        };
        self
    }
    pub fn image(mut self, path: impl Into<String>) -> Self {
        self.control = Control::Image(path.into());
        self
    }
    pub fn default_value(self, value: impl ToString) -> Self {
        self.default_value_if(Some(value))
    }
    pub fn default_value_if(mut self, value: Option<impl ToString>) -> Self {
        self.default_value = value.map(|v| v.to_string());
        self
    }
    pub fn default_label(mut self, label: impl Into<String>) -> Self {
        self.default_label = label.into();
        self
    }
    /// Defaults are submitted by the same typed controls that own ordinary writes.
    pub fn reset_value(&self) -> Option<(&str, bool)> {
        let value = self.default_value.as_deref()?;
        if self.pending.is_some() || !self.checked(value) {
            return None;
        }
        let unchanged = match &self.control {
            Control::Range {
                min,
                max,
                value: current,
                ..
            } if min < max => value.parse::<i32>().ok()? == *current,
            Control::Toggle(current) => (value == "true") == *current,
            Control::Choice { index, .. } => self.choice_index(value)? == *index,
            Control::Text { secret: false, .. } => value == self.value,
            _ => return None,
        };
        Some((value, unchanged))
    }
    pub fn movable_row(&self) -> bool {
        !self.disabled
            && self.footer.is_none()
            && matches!(self.control, Control::Action | Control::Link)
    }
    pub fn checked(&self, value: &str) -> bool {
        if self.disabled || matches!(self.range_edit, Some(crate::RangeEdit::Preview(_))) {
            return false;
        }
        match &self.control {
            Control::Curve(curve) => curve.edit(value).is_some(),
            Control::Download { quick, .. } => {
                matches!(value, "" | "menu") || (value == "quick" && !quick.is_empty())
            }
            Control::Read | Control::Path | Control::Progress { .. } => false,
            Control::Choice { .. } => self.choice_index(value).is_some(),
            Control::Range { min, max, step, .. } => value.parse::<i32>().is_ok_and(|x| {
                *step > 0
                    && (*min..=*max).contains(&x)
                    && (x == *max || (i64::from(x) - i64::from(*min)) % i64::from(*step) == 0)
            }),
            Control::Toggle(_) => matches!(value, "true" | "false"),
            Control::Text { limit, .. } => {
                value.chars().count() <= *limit && !value.chars().any(char::is_control)
            }
            _ => value.is_empty(),
        }
    }
}
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingsCategory {
    #[default]
    Network,
    Display,
    Audio,
    Input,
    Power,
    Storage,
    Appearance,
    Capture,
    Developer,
}
impl SettingsCategory {
    pub const ALL: [Self; 9] = [
        Self::Network,
        Self::Display,
        Self::Audio,
        Self::Input,
        Self::Power,
        Self::Storage,
        Self::Appearance,
        Self::Capture,
        Self::Developer,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Network => "network",
            Self::Display => "display",
            Self::Audio => "audio",
            Self::Input => "input",
            Self::Power => "power",
            Self::Storage => "storage",
            Self::Appearance => "appearance",
            Self::Capture => "capture",
            Self::Developer => "developer",
        }
    }

    /// Previews and live device sheets share the same cursor bookmark.
    pub fn page_id(self) -> String {
        match self {
            Self::Display | Self::Audio => format!("device.{}", self.id()),
            _ => format!("settings.{}", self.id()),
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Network => "连接",
            Self::Display => "显示",
            Self::Audio => "声音",
            Self::Input => "手柄与键盘",
            Self::Power => "电源",
            Self::Storage => "游戏",
            Self::Appearance => "个性化",
            Self::Capture => "屏幕捕获",
            Self::Developer => "开发者",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Self::Network => "wifi",
            Self::Display => "sun",
            Self::Audio => "volume",
            Self::Input => "gamepad",
            Self::Power => "power",
            Self::Storage => "storage",
            Self::Appearance => "palette",
            Self::Capture => "gallery",
            Self::Developer => "settings",
        }
    }
}

/// Only public Settings destinations. No field value, device path or write
/// authority is carried in navigation history.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingsDevice {
    Wifi,
    Bluetooth,
    Display,
    Audio,
    Power,
}

impl SettingsDevice {
    pub fn section(self) -> &'static str {
        match self {
            Self::Wifi => "wifi",
            Self::Bluetooth => "bluetooth",
            Self::Display => "display",
            Self::Audio => "audio",
            Self::Power => "power",
        }
    }

    pub fn from_section(value: &str) -> Option<Self> {
        [
            Self::Wifi,
            Self::Bluetooth,
            Self::Display,
            Self::Audio,
            Self::Power,
        ]
        .into_iter()
        .find(|d| d.section() == value)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingsRoute {
    FanCurve,
    Category(SettingsCategory),
    Device(SettingsDevice),
    Theme,
    Idle,
    QuickLayout,
    Hud,
    HudEditor,
    Floating,
    RemoteInput,
    Proxy,
    SaveSync,
    Downloads,
}

impl SettingsRoute {
    pub fn parent(self) -> Option<Self> {
        use SettingsCategory::*;
        Some(Self::Category(match self {
            Self::Category(_) => return None,
            Self::Device(SettingsDevice::Wifi | SettingsDevice::Bluetooth)
            | Self::Proxy
            | Self::RemoteInput => Network,
            Self::Device(SettingsDevice::Display) | Self::Hud | Self::Floating => Display,
            Self::Device(SettingsDevice::Audio) => Audio,
            Self::Device(SettingsDevice::Power) | Self::Idle | Self::FanCurve => Power,
            Self::Theme | Self::QuickLayout => Appearance,
            Self::HudEditor => return Some(Self::Hud),
            Self::SaveSync | Self::Downloads => Storage,
        }))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingsMove {
    Open,
    Push,
    Category,
    Back,
    Replay,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SettingsNavigation {
    pub route: SettingsRoute,
    pub movement: SettingsMove,
}

/// Presentation identity within a management host. The service owns the
/// active grant and validates requests independently of this navigation hint.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ManagementNavigation {
    pub task: String,
    pub entry: u64,
    pub movement: SettingsMove,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SettingsPage {
    pub active: SettingsCategory,
    /// Presentation for instant category changes. Only Page.fields can authorize actions.
    pub categories: Vec<(SettingsCategory, Vec<Field>)>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShelfTab {
    Notices,
    #[default]
    Controls,
    System,
}
impl ShelfTab {
    pub const ALL: [Self; 3] = [Self::Notices, Self::Controls, Self::System];

    pub fn index(self) -> usize {
        self as usize
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Controls => "controls",
            Self::System => "system",
            Self::Notices => "notices",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Controls => "控制中心",
            Self::System => "系统",
            Self::Notices => "通知",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Self::Controls => "quick",
            Self::System => "settings",
            Self::Notices => "bell",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum DeviceKind {
    PocketDs,
    Odin3,
    #[default]
    Generic,
    Ally,
}

/// Presentation references only. Every action must still belong to Page.fields.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct MapItem {
    pub key: String,
    pub reset: String,
    pub other: String,
    pub inherited: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct DeviceMap {
    pub device: DeviceKind,
    pub fn_layer: bool,
    pub items: Vec<MapItem>,
}

/// Resolved base value with the distinct Fn output, if any.
/// The key identifies a physical control, never an editor action permit.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct LayoutBinding {
    pub key: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fn_value: Option<String>,
}

/// These action keys reference the authoritative fields of the current page.
/// An empty set_default marks the current default. Built-ins have no more menu.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct LayoutPreview {
    pub key: String,
    pub set_default: String,
    pub more: String,
    pub bindings: Vec<LayoutBinding>,
}

/// The defaults row and presets form the navigation rail. Other content
/// fields are the ordinary controls of the defaults pane.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct LayoutLibrary {
    pub device: DeviceKind,
    pub defaults: String,
    pub presets: Vec<LayoutPreview>,
}

/// Content rows are ordered actions or links. Footer commands never move.
/// The two-column form lists active rows first, then inactive rows in catalog order.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum EditableList {
    Ordered,
    Catalog {
        enabled: usize,
        defaults: Vec<String>,
    },
}

/// A drop is anchored to a stable row key or a specific destination, never a
/// client-supplied permutation. Empty field values retain the normal A action.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ListDrop<'a> {
    Before(&'a str),
    End,
    Disable,
}

impl<'a> ListDrop<'a> {
    pub fn parse(value: &'a str) -> Option<Self> {
        match value {
            "end" => Some(Self::End),
            "disable" => Some(Self::Disable),
            _ => value
                .strip_prefix("before:")
                .filter(|id| !id.is_empty())
                .map(Self::Before),
        }
    }
    pub fn encode(self) -> String {
        match self {
            Self::Before(key) => format!("before:{key}"),
            Self::End => "end".into(),
            Self::Disable => "disable".into(),
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct CapacityItem {
    /// References the matching field's key. Sizes are expressed in bytes.
    pub key: String,
    pub bytes: u64,
    pub children: Vec<u64>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Capacity {
    pub available: u64,
    pub total: u64,
    pub reserved: u64,
    pub items: Vec<CapacityItem>,
}

/// The task's file transfer progresses independently of the active wizard step.
/// Unknown totals and speeds stay absent, including while estimating a new phase.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ImportHeader {
    pub task: String,
    pub step: usize,
    pub phase: String,
    pub done: Option<u64>,
    pub total: Option<u64>,
    pub speed: Option<u64>,
    pub details: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download: Option<ImportDownload>,
}

/// Only a live transfer can claim verified reuse. A failed attempt may
/// advertise local checkpoints, but they still need checking on retry.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ImportDownload {
    Active {
        retained: u64,
        downloaded: u64,
        restarted: Option<ImportReread>,
    },
    PendingCheck {
        durable: u64,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ImportReread {
    NoCheckpoint,
    Source,
    Local,
    Unverified,
}

/// Presentation only. A preview has neither a game ID nor a launch action.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct GamePreview {
    pub title: String,
    pub platform: String,
    pub art: Artwork,
}

/// Importer-only presentation. Never creates a session notification or grants an action.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ExeFeedback {
    Available(u64),
    Limit {
        id: u64,
        title: String,
        message: String,
        automatic: bool,
        request: u64,
    },
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Page {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gallery: Option<Box<crate::GalleryWindow>>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub notice_thumbnail: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub primary_fields: Vec<String>,
    /// Stable across updates. Revision changes on every new authorization.
    pub id: String,
    pub revision: u64,
    pub title: String,
    pub note: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
    pub art: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub logo: String,
    pub style: Style,
    pub fields: Vec<Field>,
    /// Feed header key ("notices.open.<id>") or empty. Body/error belong
    /// to this header. Its action fields follow it in the same scroll area:
    /// notices.task, notices.action.<index>, notices.close. X dismisses the
    /// selected notice, Y clears the painted feed, LT locates the latest.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub notice_expanded: String,
    /// Exact Toast generation for an explicit banner-to-feed transfer, or 0.
    /// Match the ID in notice_expanded as well. A replay is not a new motion.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub notice_banner: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list: Option<EditableList>,
    /// A catalog preview. Importer tabs and their step permissions are unrelated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hud_editor: Option<crate::HudEditor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch: Option<Box<crate::PatchPicker>>,
    pub cursor: String,
    /// Nonzero only for explicit navigation. Replaying a page does not
    /// issue another request, even when the write revision changes.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cursor_request: u64,
    pub primary: String,
    pub secondary: String,
    pub steps: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tabs: bool,
    /// Only the import editor has a source rail, candidate actions and an artwork grid.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub metadata_editor: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe_feedback: Option<Box<ExeFeedback>>,
    pub step: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import: Option<ImportHeader>,
    /// Number of source selectors following the full-width query field.
    #[serde(default, skip_serializing_if = "is_zero_count")]
    pub sources: usize,
    #[serde(rename = "recent", default, skip_serializing_if = "Option::is_none")]
    pub game_preview: Option<GamePreview>,
    pub error: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub progress: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<SettingsPage>,
    /// Attached to the outgoing UI copy only, never used as an action permit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_navigation: Option<SettingsNavigation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub management_navigation: Option<ManagementNavigation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_map: Option<DeviceMap>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout_library: Option<Box<LayoutLibrary>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity: Option<Capacity>,
}
impl Page {
    /// On return the original operation may still complete. Keep a back
    /// action, disallow duplicate submissions, and never imply cancellation.
    pub fn waiting(mut self, message: impl Into<String>) -> Self {
        self.progress = message.into();
        self.error.clear();
        for f in &mut self.fields {
            if f.footer.is_some_and(|a| a.nav == Nav::B) {
                f.label = "返回".into();
            } else {
                f.disabled = true;
            }
        }
        self
    }
    /// Navigation identity excludes authorization revisions and opening hints.
    pub fn same_sheet(&self, next: &Page) -> bool {
        self.id == next.id
            && self.style == next.style
            && self.tabs == next.tabs
            && self.metadata_editor == next.metadata_editor
            && (!self.tabs || self.step == next.step)
            && match (&self.management_navigation, &next.management_navigation) {
                (None, None) => true,
                (Some(old), Some(new)) => old.task == new.task && old.entry == new.entry,
                _ => false,
            }
    }
    /// Both endpoints renew the very same edit contract. Presentation
    /// changes are harmless. Secrets and changed originals never carry over.
    pub fn preserves_edit(&self, next: &Page, key: &str) -> bool {
        self.same_edit(next, key, false)
    }
    /// An unchanged text contract with a different original is a conflict.
    /// Keep the user's buffer for review without renewing its write permit.
    pub fn text_conflict(&self, next: &Page, key: &str) -> bool {
        self.same_edit(next, key, true)
    }
    fn same_edit(&self, next: &Page, key: &str, conflict: bool) -> bool {
        if !self.same_sheet(next) {
            return false;
        }
        let (Some(original), Some(fresh)) = (self.field(key), next.field(key)) else {
            return false;
        };
        if original.disabled
            || !original.keep_edit
            || !matches!(
                original.control,
                Control::Text { secret: false, .. } | Control::Choice { .. }
            )
        {
            return false;
        }
        let mut display = original.clone();
        if conflict {
            if !matches!(original.control, Control::Text { .. }) || original.value == fresh.value {
                return false;
            }
            display.value.clone_from(&fresh.value);
        } else if let (Control::Choice { index, .. }, Some(values)) =
            (&original.control, &original.choice_values)
        {
            let Control::Choice {
                index: selected, ..
            } = &fresh.control
            else {
                return false;
            };
            let Some(value) = values.get(*index) else {
                return false;
            };
            if fresh.choice_values.is_none()
                || original.choice_index(value) != Some(*index)
                || fresh.choice_index(value) != Some(*selected)
            {
                return false;
            }
            display.choice_values.clone_from(&fresh.choice_values);
            display.control.clone_from(&fresh.control);
        }
        display.detail.clone_from(&fresh.detail);
        if self.metadata_tab(1) && next.metadata_tab(1) {
            // A candidate can arrive while the user is editing this value.
            display.details.clone_from(&fresh.details);
        }
        display.timestamp.clone_from(&fresh.timestamp);
        display.notice_new = fresh.notice_new;
        display.effect = fresh.effect;
        display == *fresh
    }
    pub fn field(&self, key: &str) -> Option<&Field> {
        let mut matching = self.fields.iter().filter(|f| f.key == key);
        let f = matching.next()?;
        matching.next().is_none().then_some(f)
    }
    pub fn new(id: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            ..Self::default()
        }
    }
    pub fn style(mut self, style: Style) -> Self {
        self.style = style;
        self
    }
    pub fn note(mut self, text: impl Into<String>) -> Self {
        self.note = text.into();
        self
    }
    pub fn fields(mut self, fields: impl IntoIterator<Item = Field>) -> Self {
        self.fields = fields.into_iter().collect();
        self
    }
    /// Keep the review body and start on the safe B action, even with focusable rows.
    pub fn confirmation(mut self, cancel: Field, accept: Field, tone: Emphasis) -> Self {
        self.style = Style::Confirm;
        self.cursor.clone_from(&cancel.key);
        self.push(cancel.cancel());
        self.push(accept.confirm(tone));
        self
    }
    pub fn push(&mut self, field: Field) {
        self.fields.push(field);
    }
    /// Place related controls together. Clients may wrap them at narrow widths.
    pub fn row(&mut self, fields: impl IntoIterator<Item = Field>) {
        self.fields
            .extend(fields.into_iter().enumerate().map(|(i, mut f)| {
                f.inline = i != 0 && f.section.is_empty();
                f
            }));
    }
    /// Two monospace lines per dialog row. Preserve every separator and
    /// prefer wrapping at directory boundaries to splitting a filename.
    pub fn path(&mut self, key: &str, label: &str, path: &std::path::Path) {
        let path = path.to_string_lossy();
        let mut rest = path.as_ref();
        let mut index = 0;
        while !rest.is_empty() {
            let mut field = Field::new(
                format!("{key}-{index}"),
                if index == 0 { label } else { "续" },
            )
            .readonly();
            field.control = Control::Path;
            for line in [&mut field.detail, &mut field.value] {
                let (mut end, mut boundary, mut width) = (0, 0, 0);
                for (at, ch) in rest.char_indices() {
                    width += if ch.is_ascii() { 1 } else { 2 };
                    if width > 40 {
                        break;
                    }
                    end = at + ch.len_utf8();
                    if ch == '/' {
                        boundary = end;
                    }
                }
                if end < rest.len() && boundary > 1 {
                    end = boundary;
                }
                line.push_str(&rest[..end]);
                rest = &rest[end..];
            }
            self.push(field);
            index += 1;
        }
    }
    pub fn connection_code(&self) -> Option<&Field> {
        if !matches!(self.id.as_str(), "remote.input" | "popup.remote.input") {
            return None;
        }
        self.field("remote.address")
            .filter(|field| field.access_code())
    }

    /// An independent reader over the current app, without a sidebar rail.
    pub fn floating_reader(&self) -> bool {
        self.style == Style::Reader && self.id.starts_with("popup.")
            || self.id == "popup.remote.input"
    }

    pub fn shelf_root(&self) -> bool {
        self.id.starts_with("rail.")
    }

    pub fn dialog(&self) -> bool {
        matches!(self.style, Style::Dialog | Style::Menu | Style::Confirm)
    }
    /// A non-sortable list keeps normal row behavior and has no drag affordances.
    pub fn editable_list(mut self, allow_sort: bool) -> Self {
        self.list = allow_sort.then_some(EditableList::Ordered);
        self
    }
    pub fn catalog_list(mut self, enabled: usize, defaults: Vec<String>) -> Self {
        self.list = Some(EditableList::Catalog { enabled, defaults });
        self
    }
    fn accepts_drop(&self, source: &Field, value: &str) -> bool {
        let Some(list) = &self.list else { return false };
        if !source.movable_row() {
            return false;
        }
        let enabled = match list {
            EditableList::Ordered => usize::MAX,
            EditableList::Catalog { enabled, .. } => *enabled,
        };
        let active = |key: &str| {
            self.fields
                .iter()
                .filter(|f| f.footer.is_none())
                .take(enabled)
                .any(|f| f.key == key)
        };
        match ListDrop::parse(value) {
            Some(ListDrop::Before(key)) => {
                // The last HUD reading cannot be removed, but a second
                // reading may still be inserted before that fixed anchor.
                key != source.key
                    && active(key)
                    && self.field(key).is_some_and(|target| {
                        target.movable_row()
                        || self.hud_editor.as_ref().is_some_and(|editor| {
                            matches!(editor.items.as_slice(), [only] if only.key() == key)
                        })
                    })
            }
            Some(ListDrop::End) => true,
            Some(ListDrop::Disable) => {
                matches!(list, EditableList::Catalog { .. }) && active(&source.key)
            }
            None => false,
        }
    }
    /// Append task rows with push so the tab and header permits stay on the page.
    pub fn download_list(speed: impl Into<String>, labels: [&str; 2], index: usize) -> Self {
        let host = Role::App(ManagementKind::Downloads);
        let mut page = Self::new(host.task(), host.caption()).note(speed);
        page.tab_bar(&labels, index);
        for (field, nav) in [
            (Field::new("downloads.add", "添加链接").child(), Nav::New),
            (Field::new("downloads.more", "更多").menu(), Nav::Select),
        ] {
            page.push(field.footer(nav, Emphasis::Normal).show_hint(false));
        }
        page
    }
    pub fn is_download_list(&self) -> bool {
        self.id == Role::App(ManagementKind::Downloads).task()
            && self.style == Style::List
            && self.tabs
            && self.steps.len() == 2
            && self.step < 2
    }
    /// Share the header and its hidden shoulder shortcuts without granting
    /// editor-specific input or choosing a layout for the page content.
    pub fn tab_bar(&mut self, labels: &[&str], index: usize) {
        debug_assert!(index < labels.len());
        self.tabs = true;
        self.steps = labels.iter().copied().map(String::from).collect();
        self.step = index;
        for (key, title, nav) in [
            ("tab-prev", "上一页", Nav::Lb),
            ("tab-next", "下一页", Nav::Rb),
        ] {
            self.push(
                Field::new(key, title)
                    .action()
                    .footer(nav, Emphasis::Normal)
                    .show_hint(false),
            );
        }
    }
    pub fn metadata_tab(&self, index: usize) -> bool {
        self.tabs && self.metadata_editor && self.step == index
    }
    /// An editor field may declare a candidate picker. An ambiguous key or
    /// collision with another control must never authorize a second action.
    pub fn candidate_action(&self, key: &str) -> bool {
        !self.dialog()
            && !key.is_empty()
            && !self.fields.iter().any(|f| f.key == key)
            && self
                .fields
                .iter()
                .filter(|f| {
                    !f.disabled
                        && f.candidate_text
                        && f.details == key
                        && matches!(f.control, Control::Text { secret: false, .. })
                })
                .count()
                == 1
    }
    pub fn accepts(&self, revision: u64, key: &str, value: &str) -> bool {
        if !self.primary_fields.is_empty() && !self.valid_layout() {
            return false;
        }
        if key == "notices.dismiss" {
            return self.revision == revision
                && self.style == Style::Feed
                && self.field(key).is_some_and(|f| {
                    f.footer.is_some_and(|footer| footer.nav == Nav::X) && f.checked("")
                })
                && value
                    .strip_prefix("notices.open.")
                    .is_some_and(|id| !id.is_empty())
                && self.field(value).is_some_and(|f| {
                    f.footer.is_none() && matches!(f.control, Control::Action) && f.checked("")
                });
        }
        self.revision == revision
            && (self.field(key).is_some_and(|f| {
                (!matches!(f.control, Control::Curve(_)) || self.primary_fields.contains(&f.key))
                    && (!matches!(f.control, Control::Download { .. }) || self.is_download_list())
                    && (f.checked(value) || self.accepts_drop(f, value))
            }) || value.is_empty()
                && matches!(self.list, Some(EditableList::Catalog { .. }))
                && self.hud_editor.as_ref().and_then(|e| e.tab(key)).is_some()
                && !self.fields.iter().any(|field| field.key == key)
                || value.is_empty() && self.candidate_action(key)
                || self.tabs
                    && !self.dialog()
                    && value.is_empty()
                    && (key
                        .strip_prefix("step-")
                        .and_then(|n| n.parse::<usize>().ok())
                        .is_some_and(|n| n < self.steps.len() && n != self.step)))
    }
}
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub name: String,
    pub path: PathBuf,
    pub directory: bool,
    pub size: Option<u64>,
    pub detail: String,
    pub icon: String,
}
/// Directory listings supply a presentation hint. Workers still inspect the opened source.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PickedPath {
    pub path: PathBuf,
    /// A relative file selected before widening the import to its directory.
    /// This is a hint, never authority to open a path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_hint: Option<PathBuf>,
    #[serde(default)]
    pub directory: bool,
}

impl PickedPath {
    pub const MAX_SCOPE: u8 = 4;

    /// Derive the same bounded EXE scope for display and for a checked row.
    pub fn import_scope(&self, depth: u8) -> Option<Self> {
        if depth == 0 {
            return Some(self.clone());
        }
        if depth > Self::MAX_SCOPE
            || self.directory
            || !self
                .path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        {
            return None;
        }
        let root = self.path.ancestors().nth(usize::from(depth))?;
        root.file_name()?;
        Some(Self {
            path: root.into(),
            directory: true,
            entry_hint: Some(self.path.strip_prefix(root).ok()?.to_owned()),
        })
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct BrowseRequest {
    pub serial: u64,
    #[serde(default)]
    pub browser: u64,
    pub path: PathBuf,
    pub hidden: bool,
    #[serde(default)]
    pub query: String,
    /// The first request serial identifies the snapshot for subsequent pages.
    #[serde(default)]
    pub snapshot: u64,
    #[serde(default)]
    pub start: usize,
    #[serde(default)]
    pub focus: Option<BrowseFocus>,
    #[serde(default)]
    pub file: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BrowseFocus {
    pub path: PathBuf,
    pub index: usize,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Listing {
    pub serial: u64,
    #[serde(default)]
    pub browser: u64,
    pub path: PathBuf,
    /// A resolved directory. Child paths are relative to it.
    #[serde(default)]
    pub parent: Option<PathBuf>,
    #[serde(default)]
    pub snapshot: u64,
    #[serde(default)]
    pub start: usize,
    #[serde(default)]
    pub total: usize,
    #[serde(default)]
    pub focus: Option<usize>,
    pub entries: Vec<Item>,
    /// Local page indices eligible for the patch menu. A presentation hint
    /// only, checked again against the session's current listing on activation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub patch_rows: Vec<usize>,
    pub error: String,
    pub truncated: bool,
}

impl Listing {
    pub fn failure(request: &BrowseRequest, error: impl Into<String>) -> Self {
        Self {
            serial: request.serial,
            browser: request.browser,
            error: error.into(),
            ..Self::default()
        }
    }
}
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum Pick {
    #[default]
    Source,
    Hero,
    Logo,
    Cover,
    Icon,
    Root,
    Entry,
    Save,
    Directory,
    RepairEntry(u64),
    RepairDirectory(u64),
    LocalFile(u64),
    LocalDirectory(u64),
}

impl Pick {
    pub fn is_local(self) -> bool {
        matches!(self, Self::LocalFile(_) | Self::LocalDirectory(_))
    }

    pub fn is_repair(self) -> bool {
        matches!(self, Self::RepairEntry(_) | Self::RepairDirectory(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navigation_is_explicit_and_independent_of_status_and_permissions() {
        let field = Field::new("item", "Item");
        assert_eq!(field.control, Control::Action);
        assert_eq!(field.clone().menu().control.navigation(), None);
        for (item, target) in [
            (field.clone().child(), Navigation::Child),
            (field.jump(), Navigation::Jump),
        ] {
            assert!(item.checked("") && !item.checked("1"));
            let busy = item.value("42%").off(true);
            let line: Field = serde_json::from_value(serde_json::to_value(busy).unwrap()).unwrap();
            assert_eq!(line.control.navigation(), Some(target));
            assert!(!line.checked(""));
            assert_eq!(line.confirm(Emphasis::Normal).control.navigation(), None);
        }
    }

    #[test]
    fn dismiss_needs_a_current_notification_header() {
        let key = "notices.dismiss";
        let header = "notices.open.42";
        let mut page = Page::new("rail.notices", "").style(Style::Feed).fields([
            Field::new(header, "").action(),
            Field::new("notices.close", "").action(),
            Field::new(key, "")
                .action()
                .footer(Nav::X, Emphasis::Normal),
        ]);
        assert!(page.accepts(page.revision, key, header));
        for invalid in ["", "notices.open.41", "notices.close", key] {
            assert!(!page.accepts(page.revision, key, invalid));
        }
        assert!(!page.accepts(page.revision + 1, key, header));
        page.fields[0].disabled = true;
        assert!(!page.accepts(page.revision, key, header));
    }

    #[test]
    fn edit_generation_is_optional_and_separates_identical_text_fields() {
        let mut page = Page::new("edit", "").fields([Field::new("name", "").edit(64).keep_edit()]);
        let wire = serde_json::to_value(&page.fields[0]).unwrap();
        assert!(wire.get("edit_generation").is_none());
        assert_eq!(
            serde_json::from_value::<Field>(wire)
                .unwrap()
                .edit_generation,
            0
        );
        page.fields[0].edit_generation = 42;
        let mut next: Page = serde_json::from_slice(&serde_json::to_vec(&page).unwrap()).unwrap();
        assert!(page.preserves_edit(&next, "name"));
        next.fields[0].edit_generation += 1;
        assert!(!page.preserves_edit(&next, "name"));
        next.fields[0].value = "other".into();
        assert!(!page.text_conflict(&next, "name"));
    }

    #[test]
    fn navigation_scopes_presentation_and_never_renews_a_write() {
        let mut page = Page::new("edit", "").fields([Field::new("name", "").edit(64).keep_edit()]);
        let wire = serde_json::to_value(&page).unwrap();
        assert!(wire.get("management_navigation").is_none());
        page.revision = 7;
        page.management_navigation = Some(ManagementNavigation {
            task: "app:a".into(),
            entry: 1,
            movement: SettingsMove::Open,
        });
        let mut fresh: Page = serde_json::from_slice(&serde_json::to_vec(&page).unwrap()).unwrap();
        fresh.revision = 8;
        fresh.management_navigation.as_mut().unwrap().movement = SettingsMove::Replay;
        assert!(page.preserves_edit(&fresh, "name"));
        assert!(!fresh.accepts(7, "name", "new"));
        assert!(fresh.accepts(8, "name", "new"));
        fresh.management_navigation.as_mut().unwrap().entry = 2;
        assert!(!page.preserves_edit(&fresh, "name"));
        fresh.management_navigation.as_mut().unwrap().entry = 1;
        fresh.management_navigation.as_mut().unwrap().task = "app:b".into();
        assert!(!page.same_sheet(&fresh));
        fresh.management_navigation = None;
        assert!(!page.same_sheet(&fresh));
    }

    #[test]
    fn paged_confirmation_preserves_review_rows_and_uses_one_hint_per_action() {
        let [prev, next] = Field::page_buttons("prev", "next", 0, 2);
        assert!(prev.disabled && !next.disabled);
        assert_eq!(prev.footer.unwrap().nav, Nav::Lb);
        assert_eq!(next.footer.unwrap().nav, Nav::Rb);
        let [prev, next] = Field::page_buttons("prev", "next", 1, 2);
        assert!(!prev.disabled && next.disabled);
        let page = Page::new("review", "核对")
            .fields([Field::new("details", "详情").action(), prev, next])
            .confirmation(
                Field::new("back", "返回"),
                Field::new("apply", "确认").off(true),
                Emphasis::Warning,
            );
        assert_eq!(page.style, Style::Confirm);
        assert_eq!(page.cursor, "back");
        assert_eq!(page.fields.len(), 5);
        assert_eq!(page.fields[0].key, "details");
        assert_eq!(page.field("back").unwrap().footer.unwrap().nav, Nav::B);
        let apply = page.field("apply").unwrap();
        assert!(apply.disabled);
        assert_eq!(apply.footer.unwrap().nav, Nav::Y);
        assert_eq!(apply.footer.unwrap().emphasis, Emphasis::Warning);
    }

    #[test]
    fn stable_choices_authorize_values_and_only_renew_the_same_original() {
        let field = |options, index| {
            Field::new("mode", "模式")
                .keep_edit()
                .choice_with_values(options, index)
                .default_value("wide")
        };
        let a = field([("wide", "显示"), ("small", "显示")], 0);
        let b = field([("small", "小"), ("wide", "宽")], 1);
        let page = Page::new("modes", "").fields([a]);
        let mut next = Page::new("modes", "").fields([b]);
        next.revision = 2;
        assert!(page.preserves_edit(&next, "mode"));
        assert_eq!(next.fields[0].reset_value(), Some(("wide", true)));
        assert!(next.accepts(2, "mode", "small"));
        assert!(!next.accepts(0, "mode", "small"));
        assert!(!next.accepts(2, "mode", "0"));
        next.fields[0] = field([("small", "小"), ("wide", "宽")], 0);
        assert!(!page.preserves_edit(&next, "mode"));
        next.fields[0] = field([("wide", "小"), ("wide", "宽")], 0);
        assert!(!next.accepts(2, "mode", "wide"));
        assert!(!page.preserves_edit(&next, "mode"));
        let decoded: Page = serde_json::from_slice(&serde_json::to_vec(&page).unwrap()).unwrap();
        assert_eq!(page, decoded);
    }

    #[test]
    fn existing_role_wire_names_launchers_and_window_ids_stay_stable() {
        for (role, wire, task, program, id, layer) in [
            (Role::Home, "home", "home", "wdeck-home", 902611, false),
            (Role::Files, "files", "files", "wdeck-files", 902612, false),
            (
                Role::Import,
                "import",
                "import:idle",
                "wdeck-import",
                902613,
                false,
            ),
            (Role::Shell, "shell", "shell", "wdeck-shell", 902614, true),
            (
                Role::Switcher,
                "switcher",
                "switcher",
                "wdeck-switcher",
                902615,
                true,
            ),
            (
                Role::Bottom,
                "bottom",
                "bottom",
                "wdeck-shell",
                902616,
                false,
            ),
        ] {
            assert_eq!(serde_json::to_value(role).unwrap(), wire);
            assert_eq!(
                (role.task(), role.program(), role.app_id(), role.is_layer()),
                (task, program, id, layer)
            );
        }
    }

    #[test]
    fn host_ids_and_resource_keys_are_unique_and_reuse_is_explicit() {
        use std::collections::HashSet;
        let mut ids = HashSet::new();
        let mut keys = HashSet::new();
        for &role in Role::ALL {
            assert!(ids.insert(role.app_id()));
            assert!(keys.insert(role.task()));
            assert!(Role::reserved_app_id(role.app_id()));
            assert!(!role.caption().is_empty());
            assert_eq!(role.is_management(), matches!(role, Role::App(_)));
            assert_eq!(
                role.is_builtin_app(),
                !matches!(role, Role::Shell | Role::Switcher | Role::Bottom)
            );
            let expected = match role {
                Role::Home => InstancePolicy::Home,
                Role::Import => InstancePolicy::PerWork,
                Role::App(ManagementKind::Game | ManagementKind::Saves) => {
                    InstancePolicy::PerInstallation
                }
                Role::App(_) | Role::Files => InstancePolicy::Singleton,
                _ => InstancePolicy::System,
            };
            assert_eq!(role.instance_policy(), expected);
        }
        assert_eq!(ids.len(), 15);
        assert!(!Role::reserved_app_id(0));
    }

    #[test]
    fn registered_management_roles_round_trip_through_the_shared_program() {
        for (index, kind) in [
            "settings",
            "game",
            "saves",
            "layouts",
            "storage",
            "updates",
            "steam_list",
            "gallery",
            "downloads",
        ]
        .into_iter()
        .enumerate()
        {
            let value = serde_json::json!({"app": kind});
            let role: Role = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(serde_json::to_value(role).unwrap(), value);
            assert_eq!(role.program(), Role::Home.program());
            assert_eq!(role.app_id(), 902617 + index as u32);
            assert_ne!(role.task(), Role::Home.task());
            assert!(!role.is_layer());
        }
        assert!(serde_json::from_value::<Role>(serde_json::json!({"app":"home"})).is_err());
    }

    #[test]
    fn download_settings_use_storage_and_keep_their_own_return_route() {
        assert_eq!(
            SettingsRoute::Downloads.parent(),
            Some(SettingsRoute::Category(SettingsCategory::Storage))
        );
        assert_eq!(
            serde_json::to_value(SettingsRoute::Downloads).unwrap(),
            "downloads"
        );
    }

    #[test]
    fn download_actions_only_apply_to_the_shown_task_and_current_capabilities() {
        let mut page = Page::download_list("1 MB/s", ["下载中 2", "已完成"], 0);
        page.revision = 8;
        page.push(Field::new("task.1", "a").download(4, 10, "暂停"));
        page.push(Field::new("task.2", "b").download(0, 0, ""));
        let mut page: Page = serde_json::from_value(serde_json::to_value(page).unwrap()).unwrap();
        for key in [
            "tab-prev",
            "tab-next",
            "step-1",
            "downloads.add",
            "downloads.more",
        ] {
            assert!(page.accepts(8, key, ""));
            assert!(!page.accepts(8, key, "quick"));
        }
        for value in ["", "menu", "quick"] {
            assert!(page.accepts(8, "task.1", value));
            assert!(!page.accepts(7, "task.1", value));
            assert!(!page.accepts(8, "task.3", value));
        }
        assert!(!page.accepts(8, "task.1", "cancel"));
        assert!(!page.accepts(8, "task.2", "quick"));
        assert!(page.accepts(8, "task.2", "menu"));
        page.push(Field::new("task.1", "duplicate").download(1, 2, "继续"));
        assert!(!page.accepts(8, "task.1", "quick"));
        page.fields.last_mut().unwrap().key = "task.3".into();
        page.fields.last_mut().unwrap().disabled = true;
        assert!(!page.accepts(8, "task.3", "menu"));
        page.style = Style::Dialog;
        assert!(!page.accepts(8, "task.1", "quick"));
    }

    #[test]
    fn editor_candidate_is_scoped_to_one_visible_non_secret_text_control() {
        let field = Field::new("title", "名称")
            .edit(40)
            .keep_edit()
            .details("values-title");
        let mut page = Page::new("editor/task/1", "资料").fields([field.clone()]);
        page.revision = 9;
        page.step = 1;
        assert!(!page.accepts(9, "values-title", ""));
        page.tabs = true;
        assert!(!page.accepts(9, "values-title", ""));
        page.metadata_editor = true;
        assert!(!page.accepts(9, "values-title", ""));
        let field = field.candidate_text();
        page.fields[0] = field.clone();
        assert!(page.accepts(9, "values-title", ""));
        assert!(!page.accepts(8, "values-title", ""));
        assert!(!page.accepts(9, "values-title", "manual"));
        assert!(!page.accepts(9, "values-maker", ""));
        let mut next = page.clone();
        next.fields[0].details.clear();
        assert!(page.preserves_edit(&next, "title"));
        assert!(!next.accepts(9, "values-title", ""));
        next.fields[0].value = "new title".into();
        assert!(!page.preserves_edit(&next, "title"));
        let mut duplicate = field.clone();
        duplicate.key = "other".into();
        page.fields.push(duplicate);
        assert!(!page.accepts(9, "values-title", ""));
        page.fields = vec![field.clone().off(true)];
        assert!(!page.accepts(9, "values-title", ""));
        page.fields = vec![field.password()];
        assert!(!page.accepts(9, "values-title", ""));
    }

    #[test]
    fn hidden_footer_migrates_and_keeps_its_action() {
        let legacy: FooterAction =
            serde_json::from_str(r#"{"nav":"x","emphasis":"Normal"}"#).unwrap();
        assert!(legacy.show_hint);
        let previous = Field::new("back", "上一步")
            .action()
            .footer(Nav::X, Emphasis::Normal)
            .show_hint(false);
        let wire = serde_json::to_string(&previous).unwrap();
        let decoded: Field = serde_json::from_str(&wire).unwrap();
        assert!(!decoded.footer.unwrap().show_hint);
        assert!(Page::new("import", "导入")
            .fields([decoded])
            .accepts(0, "back", ""));
    }

    #[test]
    fn defaults_obey_the_control_type_availability_and_scale() {
        let level = Field::new("level", "亮度").range(2, 10, 3, 5);
        assert_eq!(level.reset_value(), None);
        for invalid in [0, 4, 11] {
            assert_eq!(level.clone().default_value(invalid).reset_value(), None);
        }
        assert_eq!(
            level.clone().default_value(5).reset_value(),
            Some(("5", true))
        );
        assert_eq!(
            level.clone().default_value(10).reset_value(),
            Some(("10", false))
        );
        assert_eq!(level.clone().default_value(8).off(true).reset_value(), None);
        assert_eq!(
            level
                .default_value(8)
                .while_running(PendingAction::Apply)
                .reset_value(),
            None
        );
        assert_eq!(
            Field::new("secret", "密码")
                .password()
                .default_value("")
                .reset_value(),
            None
        );
    }

    #[test]
    fn busy_is_serializable_and_cannot_grant_or_replay_a_command() {
        let mut source = Page::new("wifi", "无线").fields([
            Field::new("back", "取消").cancel(),
            Field::new("do", "确认")
                .confirm(Emphasis::Danger)
                .while_running(PendingAction::Apply),
            Field::new("retry", "重试").unavailable("需要连接"),
        ]);
        source.revision = 2;
        let wire = serde_json::to_vec(&source).unwrap();
        assert!(!String::from_utf8_lossy(&wire).contains("progress"));
        let before: Page = serde_json::from_slice(&wire).unwrap();
        assert!(before.accepts(2, "do", ""));
        assert!(!before.accepts(1, "do", "") && !before.accepts(2, "retry", ""));
        let waiting = before.waiting(PendingAction::Apply.label());
        assert!(waiting.error.is_empty() && !waiting.progress.is_empty());
        assert!(!waiting.accepts(2, "do", ""));
        assert_eq!(waiting.field("back").unwrap().label, "返回");
        assert!(waiting.accepts(2, "back", ""));
        source.push(Field::new("do", "another command"));
        assert!(!source.accepts(2, "do", ""));
    }

    #[test]
    fn read_only_path_rows_keep_every_character_in_order() {
        let path = format!("/home/player/Games/制作組/{}test.exe", "名".repeat(78));
        let mut page = Page::default();
        page.path("game", "入口", path.as_ref());
        assert!(page.fields.len() > 2);
        assert_eq!(page.fields[0].detail, "/home/player/Games/制作組/");
        assert!(page.fields.iter().all(|f| f.disabled && !f.checked("")));
        let mut displayed = String::new();
        for f in &page.fields {
            for line in [&f.detail, &f.value] {
                let cells: usize = line.chars().map(|c| if c.is_ascii() { 1 } else { 2 }).sum();
                assert!(cells <= 40);
                displayed.push_str(line);
            }
        }
        assert_eq!(displayed, path);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HomeTab {
    Apps,
    Library,
    Favorites,
    System,
}

#[cfg(test)]
mod list_tests {
    use super::*;
    #[test]
    fn list_authorization_rejects_hidden_neighbors_stale_rows_and_footer_drops() {
        let mut page = Page::new("layout", "位置").fields([
            Field::new("a", "A"),
            Field::new("b", "B").action(),
            Field::new("c", "C"),
            Field::new("new", "新增")
                .action()
                .footer(Nav::Y, Emphasis::Primary),
        ]);
        page.revision = 4;
        assert!(!page.clone().editable_list(false).accepts(4, "a", "end"));
        assert!(page.clone().editable_list(true).accepts(4, "b", "before:c"));
        assert!(!page.clone().editable_list(true).accepts(4, "a", "disable"));
        let p = page.catalog_list(2, vec!["a".into(), "b".into(), "c".into()]);
        assert!(p.accepts(4, "a", "disable"));
        assert!(p.accepts(4, "c", "before:a"));
        assert!(p.accepts(4, "c", "end"));
        assert!(p.accepts(4, "new", ""));
        for (id, value) in [
            ("a", "before:a"),
            ("b", "before:c"),
            ("a", "before:new"),
            ("new", "end"),
            ("c", "disable"),
            ("a", "before:"),
            ("a", "start"),
        ] {
            assert!(!p.accepts(4, id, value));
        }
        assert!(!p.accepts(3, "a", "disable"));
    }
}

#[cfg(test)]
mod candidate_text_tests {
    use super::*;
    #[test]
    fn candidate_text_is_explicit_unique_nonsecret_and_revision_bound() {
        let field = Field::new("host", "地址").edit(253).details("pick-host");
        let mut page = Page::new("proxy", "代理").fields([field.clone()]);
        page.revision = 7;
        assert!(!page.accepts(7, "pick-host", ""));
        page.fields[0] = field.clone().candidate_text();
        assert!(page.accepts(7, "pick-host", ""));
        assert!(!page.accepts(6, "pick-host", ""));
        assert!(!page.accepts(7, "pick-host", "unexpected"));
        page.fields.push(Field::new("pick-host", "碰撞").readonly());
        assert!(!page.candidate_action("pick-host"));
        page.fields.pop();
        page.fields.push(
            Field::new("second", "第二项")
                .edit(10)
                .candidate_text()
                .details("pick-host"),
        );
        assert!(!page.candidate_action("pick-host"));
        page.fields.pop();
        page.fields[0] = field.clone().candidate_text().password();
        assert!(!page.candidate_action("pick-host"));
        page.fields[0] = field.candidate_text().off(true);
        assert!(!page.candidate_action("pick-host"));
    }
}
