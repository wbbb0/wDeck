use super::*;
use crate::db::PauseMode;
use crate::pages::game::{select, selected};
use crate::workers::{QuickReadback, QuickTarget, SystemAction};
use wdeck_layouts::BuiltinLayout;

const LAYOUTS: [BuiltinLayout; 2] = [BuiltinLayout::Xbox, BuiltinLayout::Desktop];
const TEST_NOTIFICATION: &str = "developer.test-notification";
const TEST_WARNING: &str = "developer.test-warning";
const TEST_TOAST: &str = "developer.test-toast";

fn developer_fields(
    debug_dark: &crate::workers::debug_dark::State,
    test_warning: bool,
) -> Vec<Field> {
    let mut fields = Vec::with_capacity(4);
    if debug_dark.supported() {
        fields.push(debug_dark.field(Setting::DebugDark.field()));
    }
    fields.extend([
        Field::new(TEST_NOTIFICATION, "发送测试通知")
            .action()
            .note("保留在侧边栏，免打扰时不弹出横幅"),
        Field::new(TEST_TOAST, "发送测试 Toast")
            .action()
            .note("在系统设置中短暂显示，不加入通知列表"),
    ]);
    fields.push(
        Field::new(TEST_WARNING, "显示测试警告")
            .toggle(test_warning)
            .note("仅在本次 wDeck 会话中生效"),
    );
    fields
}

fn default_pause_field(mode: PauseMode) -> Field {
    Field::new("game-pause", "自动冻结后台游戏")
        .toggle(mode == PauseMode::Auto)
        .note("支持的游戏切回前台时恢复。冻结可能导致掉线。")
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) enum Setting {
    Wifi,
    Bluetooth,
    Quiet,
    Mute,
    Light,
    Reduced,
    AutoKeyboard,
    DebugDark,
    RemoteInput,
    Hud,
}

impl Setting {
    pub(super) fn key(self) -> &'static str {
        match self {
            Self::Wifi => "wifi",
            Self::Bluetooth => "bluetooth",
            Self::Quiet => "quiet",
            Self::Mute => "device.audio.output.mute",
            Self::RemoteInput => "remote.input",
            Self::Hud => "hud",
            Self::Light => "light",
            Self::AutoKeyboard => "keyboard.auto",
            Self::DebugDark => crate::workers::debug_dark::SETTING,
            Self::Reduced => "reduced",
        }
    }

    fn presentation(self) -> (&'static str, &'static str) {
        match self {
            Self::Wifi => ("Wi-Fi", "wifi"),
            Self::Bluetooth => ("蓝牙", "bluetooth"),
            Self::Quiet => ("免打扰", "bell"),
            Self::Mute => ("静音", "volume"),
            Self::RemoteInput => ("远程输入", "keyboard"),
            Self::Hud => ("性能浮层", "gamepad"),
            Self::Light => ("浅色模式", "palette"),
            Self::AutoKeyboard => ("自动弹出键盘", "edit"),
            Self::DebugDark => ("插电调试暗屏", "hidden"),
            Self::Reduced => ("减少动态效果", "quick"),
        }
    }

    pub(super) fn label(self) -> &'static str {
        self.presentation().0
    }

    pub(super) fn field(self) -> Field {
        self.field_as(self.key())
    }

    pub(super) fn field_as(self, key: impl Into<String>) -> Field {
        let (label, glyph) = self.presentation();
        Field::new(key, label).glyph(glyph)
    }

    fn state_label(self, state: Option<bool>) -> &'static str {
        match state {
            Some(true) => "已开启",
            Some(false) => "已关闭",
            None if self.radio() => "状态未知",
            None => "设备详情",
        }
    }

    fn radio(self) -> bool {
        matches!(self, Self::Wifi | Self::Bluetooth)
    }
}

// The saved layout and the Shell protocol use these IDs. A setting keeps
// its own identity even when its card is hidden or retired.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct QuickControl {
    pub(super) key: &'static str,
    pub(super) setting: Setting,
}

impl QuickControl {
    pub(super) const ALL: [Self; 10] = [
        Self::new("quick.wifi", Setting::Wifi),
        Self::new("quick.bluetooth", Setting::Bluetooth),
        Self::new("quiet", Setting::Quiet),
        Self::new("quick.mute", Setting::Mute),
        Self::new("quick.light", Setting::Light),
        Self::new("reduced", Setting::Reduced),
        Self::new("quick.auto_keyboard", Setting::AutoKeyboard),
        Self::new("sidebar.debug-dark", Setting::DebugDark),
        Self::new("quick.hud", Setting::Hud),
        Self::new("quick.remote", Setting::RemoteInput),
    ];

    const fn new(key: &'static str, setting: Setting) -> Self {
        Self { key, setting }
    }

    pub(super) fn for_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|control| control.key == key)
    }

    pub(super) fn supported(self, debug_dark: bool) -> bool {
        self.setting != Setting::DebugDark || debug_dark
    }

    pub(super) fn device_section(self) -> Option<&'static str> {
        match self.setting {
            Setting::Wifi | Setting::Bluetooth => Some(self.setting.key()),
            Setting::Mute => Some("audio"),
            _ => None,
        }
    }

    pub(super) fn details(self) -> &'static str {
        if matches!(self.setting, Setting::Hud | Setting::RemoteInput) {
            self.setting.key()
        } else {
            self.device_section().unwrap_or_default()
        }
    }
}

impl Controls {
    pub(super) fn request_exit(
        &mut self,
        role: Role,
        action: SystemAction,
        seat: crate::scene::PowerSeat,
        submit: impl FnOnce(Work) -> bool,
    ) -> bool {
        if self.leaving.is_some() || !submit(Work::System(action, seat)) {
            return false;
        }
        self.leaving = Some(role);
        true
    }
}

fn power_keys(desktop: bool) -> impl Iterator<Item = &'static str> {
    ["sleep", "return", "desktop", "restart", "off"]
        .into_iter()
        .filter(move |key| *key != "desktop" || desktop)
}

fn power_label(key: &str) -> &'static str {
    match key {
        "return" if wdeck_launcher::gamescope_x86() => "返回登录界面",
        "return" => "返回原版 Steam",
        "desktop" => "进入桌面",
        "restart" => "重新启动",
        "off" => "关机",
        "sleep" => "睡眠",
        "exit" => "退出预览",
        _ => "取消",
    }
}

pub(super) fn theme_page(theme: &Theme) -> Page {
    let mut page = Page::new("appearance", "主题")
        .style(Style::Appearance)
        .fields([Field::new("preview", "外观预览").readonly()])
        .primary_fields(&["preview"]);
    let selected = Theme::display_accent(theme.accent);
    for (n, label) in Theme::ACCENTS.iter().enumerate() {
        let mut swatch = Field::new(format!("tint:{n}"), *label);
        swatch.control = Control::Color(n as u8);
        if selected == n as u8 {
            swatch.value = "selected".into();
        }
        page.push(swatch);
    }
    page.push(Field::new("mode", "外观").choice_with_values(
        [("dark", "深色"), ("light", "浅色")],
        usize::from(theme.light),
    ));
    page
}

impl Core {
    // Device categories are populated only from their own scoped reply.
    // Instant previews never need to enumerate hardware or mint permissions.
    fn settings_menu(&self, active: SettingsCategory) -> SettingsPage {
        // Sliders send frequent replies. Carry the rail, never a copy of
        // unrelated settings or stale hardware values, on these two pages.
        let device = matches!(active, SettingsCategory::Display | SettingsCategory::Audio);
        let categories = SettingsCategory::ALL
            .into_iter()
            .map(|id| {
                (
                    id,
                    if device {
                        Vec::new()
                    } else {
                        self.settings_fields(id)
                    },
                )
            })
            .collect();
        SettingsPage { active, categories }
    }

    fn settings_fields(&self, category: SettingsCategory) -> Vec<Field> {
        use SettingsCategory::*;
        match category {
            Network => vec![
                Setting::Wifi.field().child().value(
                    self.control
                        .snapshot
                        .wifi_name
                        .as_deref()
                        .unwrap_or(Setting::Wifi.state_label(self.status.wifi)),
                ),
                Setting::Bluetooth
                    .field()
                    .child()
                    .value(Setting::Bluetooth.state_label(self.status.bluetooth)),
                Field::new("wired", "有线连接").child().glyph("settings"),
                Field::new("proxy", "网络代理").child().glyph("settings"),
                Setting::RemoteInput.field().child(),
            ],
            Display | Audio => Vec::new(),
            Input => {
                let mut input = vec![
                    Field::new("layouts", "按键布局管理")
                        .jump()
                        .glyph("gamepad")
                        .section("手柄"),
                    Field::new("double", "双击 Home 返回上一应用").toggle(self.control.double_home),
                ];
                keyboard_fields(
                    &mut input,
                    &self.control.keyboard,
                    self.ui.window(Role::Bottom).is_some(),
                );
                input
            }
            Power => {
                let mut power = vec![
                    Field::new("battery", "电池信息")
                        .child()
                        .value(&self.status.battery)
                        .glyph("power"),
                    Field::new(
                        "idle",
                        if crate::idle::controls_display() {
                            "熄屏与睡眠"
                        } else {
                            "自动睡眠"
                        },
                    )
                    .child()
                    .glyph("power"),
                ];
                if let Some(entry) = self.control.fan.entry() {
                    power.push(entry);
                }
                if self.startup_supported() {
                    let pending = self.frontend_pending().is_some();
                    power.push(self.control.startup.field(pending));
                }
                power.push(Field::new("power", "电源菜单").menu().glyph("power"));
                power
            }
            Storage => vec![
                default_pause_field(self.pause_default()).section("后台运行"),
                Field::new("storage", "游戏库管理")
                    .jump()
                    .glyph("folder")
                    .section("游戏库")
                    .note("安装位置、Steam 扫描、存档目录"),
                Field::new("hidden", "已隐藏的游戏").jump().glyph("hidden"),
                Field::new("save-sync", "存档同步").child().glyph("folder"),
                Field::new("download-settings", "下载设置")
                    .child()
                    .glyph("download"),
            ],
            Appearance => vec![
                Field::new("theme", "主题")
                    .child()
                    .glyph("palette")
                    .section("外观")
                    .value(if self.theme.light { "浅色" } else { "深色" }),
                Setting::Reduced.field().toggle(self.theme.reduced),
                Field::new("quick_layout", "控制中心布局")
                    .child()
                    .glyph("quick"),
                Setting::Quiet
                    .field()
                    .note("不弹出横幅，通知仍保留在侧边栏")
                    .toggle(self.theme.quiet)
                    .section("通知"),
                Field::new("notify", "通知来源")
                    .value(if self.notices.owned() {
                        "wDeck 和其他应用"
                    } else {
                        "仅 wDeck"
                    })
                    .readonly(),
            ],
            Developer => developer_fields(
                &self.control.debug_dark,
                self.monitor.warnings.test_enabled(),
            ),
            Capture => self.capture_fields(),
        }
    }

    pub(super) fn system_page(&self, active: SettingsCategory) -> Result<Page> {
        let settings = self.settings_menu(active);
        let fields = settings
            .categories
            .iter()
            .find(|(id, _)| *id == active)
            .map(|(_, fields)| fields.clone())
            .filter(|fields| !fields.is_empty())
            .context("unavailable settings category")?;
        let mut page = Page::new(active.page_id(), "系统设置").fields(fields);
        page.settings = Some(settings);
        Ok(page)
    }

    pub(super) fn project_device_category(&self, view: &View, page: &mut Page) {
        let Some(active) = settings_navigation::device_category(view) else {
            return;
        };
        if page.dialog() {
            return;
        }
        if page.settings.is_none() {
            if page.id == "busy" || page.id == "device.error" {
                page.error = if page.note.is_empty() {
                    page.title.clone()
                } else {
                    std::mem::take(&mut page.note)
                };
            }
            page.id = active.page_id();
            page.title = "系统设置".into();
            page.settings = Some(self.settings_menu(active));
        }
        if active == SettingsCategory::Display {
            // A timeout edit replaces rows at the end. Keep the HUD entry last.
            page.fields
                .retain(|f| !matches!(f.key.as_str(), "hud" | "floating"));
            if let Some(field) = page.fields.first_mut() {
                field.section = "屏幕".into();
            }
            page.push(
                Field::new("floating", "悬浮窗")
                    .child()
                    .glyph("settings")
                    .section("屏幕内容"),
            );
            page.push(Setting::Hud.field().child());
        }
    }

    pub(super) fn storage_page(&self) -> Result<Page> {
        let root = db::library_root(&self.db, &self.paths)?;
        let mut page = Page::new("storage", "游戏库管理").fields([
            Field::new("root", "默认安装位置")
                .jump()
                .note(format!(
                    "{} · 只影响以后的安装，不移动已有游戏",
                    root.display()
                ))
                .section("安装")
                .glyph("folder"),
            Field::new("open_root", "打开游戏库文件夹")
                .jump()
                .glyph("folder"),
            Field::new("scan", "重新扫描 Steam 游戏")
                .glyph("steam")
                .note(self.monitor.catalog.status())
                .off(self.monitor.catalog.busy()),
            Field::new("prefixes", "打开 Proton 前缀文件夹")
                .jump()
                .note(self.paths.prefixes.to_string_lossy().as_ref())
                .glyph("folder"),
            Field::new("legacy", "未关联的本地数据")
                .child()
                .glyph("storage"),
        ]);
        for (job, app, path) in self.patch_jobs.reviews() {
            page.push(
                Field::new(format!("patch-review:{job}"), format!("Steam · {app}"))
                    .note(path.display().to_string())
                    .section("待核实的补丁安装")
                    .value("核实")
                    .child(),
            );
        }
        Ok(page)
    }

    pub(super) fn patch_review_page(&self, job: uuid::Uuid) -> Page {
        let mut page = Page::new("storage.patch-review", "核实补丁安装");
        let Some((_, app, path)) = self.patch_jobs.reviews().find(|(id, _, _)| *id == job) else {
            return page.fields([Field::new("back", "返回").cancel()]);
        };
        page.note = "上次安装未能确认全部写入或清理结果。请先核对原游戏目录，必要时在 Steam 验证游戏文件。确认后只清除记录，保留磁盘文件。".into();
        page.push(Field::new("patch.app", "Steam AppID").value(app).readonly());
        page.push(
            Field::new("patch.path", "原安装位置")
                .value(path.display().to_string())
                .readonly(),
        );
        page.push(Field::new("patch.checked", "已核实，清除记录").confirm(Emphasis::Danger));
        page
    }
    pub(super) fn hidden_page(&self) -> Page {
        let mut p = Page::new("hidden", "已隐藏的游戏");
        for g in self.games.iter().filter(|r| r.hidden) {
            p.push(
                Field::new(format!("unhide:{}", g.id()), &g.install.name)
                    .note(g.steam.as_ref().map_or_else(
                        || g.install.root.to_string_lossy().into_owned(),
                        |app| format!("Steam · {app}"),
                    ))
                    .value("恢复")
                    .action(),
            );
        }
        if p.fields.is_empty() {
            p.note = "暂无已隐藏的游戏".into();
        }
        p
    }
    pub(crate) fn ending_session(&self) -> bool {
        self.control.leaving.is_some()
            || self.control.power_exit.is_some()
            || self.switching.exclusive()
            || self.done
    }

    // Call in the same actor turn as the business service's actual submission.
    // The service itself owns the busy state until its result has been consumed.
    pub(crate) fn admit_task(&mut self) -> bool {
        !self.ending_session()
            && self.monitor.seat.accepts_input()
            && !self.updater.frontend.writing()
            && self.control.idle.admit_work()
    }

    pub(crate) fn busy(&self) -> bool {
        self.updater.frontend.writing() || self.busy_except_frontend()
    }
    pub(crate) fn busy_except_frontend(&self) -> bool {
        self.switching.exclusive()
            || self.control.power_exit.is_some()
            || !self.tasks.groups.is_empty()
            || !self.pending_player.is_empty()
            || self.update_conflict()
    }

    // Stable running applications do not contend with installing a signed tree.
    // The switch executor owns its own shutdown and save receipts.
    pub(crate) fn update_conflict(&self) -> bool {
        self.disk.busy()
            || self.share.busy()
            || self.updater.active()
            || self.updater.banana.writing()
            || self.run.steam_starting
            || self.updater.restart.is_some()
            || self.control.startup.writing()
            || self.updater.shortcut.writing()
            || self.monitor.install_pending
            || self.steam_list.blocks_power()
            || !self.pending_launch.is_empty()
            || self.workflow.busy()
            || self.network.writing()
            || self.sync.busy()
            || self.files_tasks.busy()
            || self.patch_jobs.has_work()
            || self.transfers.busy()
            || self.archives.busy()
    }
    pub(super) fn power_page(&self) -> Page {
        let mut p = Page::new("power", "电源菜单").style(Style::Dialog);
        if self.managed {
            for k in power_keys(!wdeck_launcher::gamescope_x86()) {
                p.push(Field::new(k, power_label(k)).action());
            }
        } else {
            p.push(Field::new("exit", power_label("exit")).action());
        }
        self.background_actions(&mut p);
        p
    }
    pub(super) fn quick_disconnect_page(&self, control: QuickControl) -> Page {
        let key = control.key;
        let name = control.setting.label();
        let consequence = if control.setting == Setting::Wifi {
            "使用 Wi-Fi 的下载和远程连接会中断。"
        } else {
            "连接的蓝牙手柄、耳机和其他设备会断开。"
        };
        Page::new(format!("confirm.{key}"), format!("关闭{name}？"))
            .style(Style::Confirm)
            .note(consequence)
            .fields([
                Field::new("cancel", "取消").cancel(),
                Field::new("yes", format!("关闭{name}")).confirm(Emphasis::Warning),
            ])
    }

    pub(super) fn power_blocked(&self, key: &str) -> bool {
        if matches!(key, "off" | "restart") {
            return self.power_blocker().is_some() || !self.pending_player.is_empty();
        }
        self.switching.exclusive()
            || self.updater.frontend.writing()
            || (key != "sleep" && (self.busy_except_frontend() || self.power_blocker().is_some()))
    }
    pub(super) fn confirm_page(&self, key: &str) -> Page {
        let blocked = self.power_blocked(key);
        let message = if matches!(key, "off" | "restart") {
            if blocked {
                self.power_blocker().unwrap_or("请等待存档检查完成").into()
            } else {
                "将先请求应用正常退出。若有应用无法退出或有未保存的内容，会再次询问。".into()
            }
        } else if blocked && self.power_blocker().is_some() {
            self.power_blocker().unwrap_or("请等待后台任务完成").into()
        } else if blocked {
            let items = self
                .card_list()
                .into_iter()
                .filter(|c| c.id != "home" && c.id != "files")
                .map(|c| c.title)
                .take(3)
                .collect::<Vec<_>>()
                .join("、");
            if items.is_empty() {
                "请等待存档或后台任务完成".into()
            } else {
                format!("请先关闭正在运行的任务 · {items}")
            }
        } else if key == "sleep" {
            "按电源键唤醒".into()
        } else {
            "将结束当前 wDeck 会话".into()
        };
        Page::new(format!("confirm.{key}"), format!("{}？", power_label(key)))
            .note(message)
            .confirmation(
                Field::new("cancel", if key == "sleep" { "取消" } else { "稍后" }),
                Field::new("yes", power_label(key)).off(blocked),
                if key == "sleep" {
                    Emphasis::Primary
                } else {
                    Emphasis::Warning
                },
            )
    }
    pub(super) fn quick_page(&self) -> Page {
        let mut p = Page::new("controls", "控制中心").style(Style::ControlCenter);
        let s = &self.control.snapshot;
        for control in self.control.quick_layout.visible() {
            if control.supported(self.control.debug_dark.supported()) {
                p.push(self.quick_card(control));
            }
        }
        let vol = s
            .output_volume
            .as_ref()
            .zip(self.pages.scope(Role::Shell))
            .map_or(0, |(reading, scope)| {
                self.control.audio.displayed(reading, scope)
            });
        let light = self.control.brightness.displayed(s.main_backlight.as_ref());
        p.push(
            Field::new("brightness", "主屏亮度")
                .glyph("sun")
                .span(2)
                .value(if light == 0 && s.main_backlight.is_some() {
                    "背光关闭"
                } else {
                    ""
                })
                .range(1, 100, 1, i32::from(light))
                .range_format(wdeck_protocol::RangeFormat::Percent)
                .default_value_if(s.main_backlight.as_ref().and_then(|r| r.default_percent()))
                .unavailable_if(!self.managed, "预览模式只读")
                .unavailable_if(s.main_backlight.is_none(), "未检测到主屏背光")
                .unavailable_if(
                    s.main_backlight.as_ref().is_some_and(|v| v.write_blocked),
                    "背光由系统控制",
                )
                .unavailable_if(
                    crate::idle::developer_dark(&self.paths.runtime),
                    "开发暗屏已启用",
                ),
        );
        p.push(
            Field::new("volume", "音量")
                .glyph("volume")
                .span(2)
                .range(0, 100, 5, vol as i32)
                .range_format(wdeck_protocol::RangeFormat::Percent)
                .default_value_if(s.output_volume.as_ref().and_then(|r| r.default_percent()))
                .unavailable_if(!self.managed, "预览模式只读")
                .unavailable_if(s.output_volume.is_none(), "未找到当前声音输出"),
        );
        p
    }

    pub(super) fn quick_card(&self, control: QuickControl) -> Field {
        let s = &self.control.snapshot;
        let setting = control.setting;
        let field = setting
            .field_as(control.key)
            .details(control.details())
            .span(1);
        let (actual, can_write) = match setting {
            Setting::DebugDark => return self.control.debug_dark.field(field),
            Setting::Wifi => (s.wifi, self.managed && s.wifi_switch),
            Setting::Bluetooth => (s.bluetooth, self.managed && s.bluetooth_switch.is_some()),
            Setting::Mute => (
                s.output_volume.as_ref().map(|r| r.level.muted),
                self.managed,
            ),
            Setting::Quiet => (Some(self.theme.quiet), true),
            Setting::Hud => (Some(self.hud_enabled()), true),
            Setting::RemoteInput => (Some(self.remote_panel().enabled), true),
            Setting::Light => (Some(self.theme.light), true),
            Setting::AutoKeyboard => (Some(self.control.keyboard.auto), true),
            Setting::Reduced => (Some(self.theme.reduced), true),
        };
        let pending = self.pages.quick_toggles.get(&setting);
        let confirmed = pending.map(|(_, old, _)| *old).or(actual);
        let panel = self.remote_panel();
        let state = if setting == Setting::RemoteInput && panel.enabled {
            if panel.busy {
                "正在启动…"
            } else if !panel.note.is_empty() {
                &panel.note
            } else if panel.connected {
                "已连接"
            } else {
                "等待连接"
            }
        } else {
            setting.state_label(confirmed)
        };
        if let Some(on) = confirmed.filter(|_| can_write || pending.is_some()) {
            field
                .toggle(on)
                .value(state)
                .unavailable_if(pending.is_some(), "正在应用…")
        } else {
            // Only the status is read-only. Keep the detail arrow enabled.
            let mut field = field.value(state);
            field.control = Control::Read;
            field
        }
    }

    pub(super) fn quick_action(
        &mut self,
        role: Role,
        control: QuickControl,
        value: &str,
    ) -> Result<()> {
        let Ok(on) = value.parse::<bool>() else {
            return Ok(());
        };
        match control.setting {
            Setting::RemoteInput => self.set_remote_enabled(on),
            Setting::Hud => {
                self.set_hud_enabled(on)?;
                self.update_quick()
            }
            Setting::AutoKeyboard => self.set_keyboard_preference(control.setting.key(), value),
            Setting::DebugDark => self.debug_dark_field(value),
            Setting::Light => self.set_appearance("mode", if on { "light" } else { "dark" }),
            Setting::Quiet | Setting::Reduced => self.set_appearance(control.setting.key(), value),
            Setting::Wifi | Setting::Bluetooth if !on => {
                let adapter = self.control.snapshot.bluetooth_switch.clone();
                self.push(role, View::QuickDisconnect { control, adapter })
            }
            Setting::Wifi | Setting::Bluetooth | Setting::Mute => {
                self.request_quick_toggle(role, control, on)
            }
        }
    }

    fn request_quick_toggle(&mut self, role: Role, control: QuickControl, on: bool) -> Result<()> {
        let Some(scope) = self.pages.scope(role).cloned() else {
            return Ok(());
        };
        self.queue_toggle(control.setting, on, scope)
    }

    pub(crate) fn mute_available(&self) -> bool {
        self.control.snapshot.output_volume.is_some()
            && !self.pages.quick_toggles.contains_key(&Setting::Mute)
    }

    pub(crate) fn toggle_game_mute(&mut self) -> Result<()> {
        let Some(output) = &self.control.snapshot.output_volume else {
            self.workers
                .queue(Work::Refresh(crate::workers::DeviceLane::Audio));
            self.inform("静音暂不可用");
            return Ok(());
        };
        let on = !output.level.muted;
        let scope = self.focus.mapped_audio();
        self.queue_toggle(Setting::Mute, on, scope)
    }

    fn queue_toggle(&mut self, setting: Setting, on: bool, scope: audio::Scope) -> Result<()> {
        if setting == Setting::Wifi
            && (self.share.hotspot.busy() || !self.pages.wifi_jobs.is_empty())
        {
            self.inform("请等待当前网络操作完成");
            return Ok(());
        }
        if !self.managed || self.pages.quick_toggles.contains_key(&setting) {
            return Ok(());
        }
        let s = &self.control.snapshot;
        let (target, actual) = match setting {
            Setting::Wifi if s.wifi_switch => (QuickTarget::Wifi, s.wifi),
            Setting::Bluetooth => {
                let Some(adapter) = &s.bluetooth_switch else {
                    return Ok(());
                };
                (QuickTarget::Bluetooth(adapter.clone()), s.bluetooth)
            }
            Setting::Mute => {
                let Some(output) = &s.output_volume else {
                    return Ok(());
                };
                (
                    QuickTarget::Mute(output.target.clone()),
                    Some(output.level.muted),
                )
            }
            _ => return Ok(()),
        };
        let Some(actual) = actual.filter(|actual| *actual != on) else {
            return Ok(());
        };
        let ticket = self.pages.next();
        if self.workers.queue(Work::QuickToggle {
            ticket,
            target,
            on,
            scope: scope.clone(),
        }) {
            self.pages
                .quick_toggles
                .insert(setting, (ticket, actual, scope));
            if setting == Setting::Wifi {
                self.supersede_hotspot();
            } else if setting == Setting::Mute {
                self.control.audio.stop_hold();
            }
            self.update_device_controls()?;
        } else {
            self.inform("设备正忙，请稍后重试");
        }
        Ok(())
    }

    pub(crate) fn quick_toggle_done(
        &mut self,
        ticket: u64,
        result: std::result::Result<QuickReadback, wdeck_device::DeviceError>,
    ) -> Result<()> {
        let Some((setting, live)) =
            self.pages
                .quick_toggles
                .iter()
                .find_map(|(setting, (id, _, scope))| {
                    (*id == ticket).then(|| (*setting, scope.live()))
                })
        else {
            return Ok(());
        };
        self.pages.quick_toggles.remove(&setting);
        match result {
            Ok(QuickReadback::Audio(audio)) => {
                self.control.snapshot.merge_audio(audio);
                return self.update_audio_views();
            }
            Ok(QuickReadback::Radio(radio)) => {
                self.control.snapshot.merge_radio(radio);
                self.status();
                // A completed write can update shared status, but must not
                // replace a menu or restart a newly opened card's discovery.
                if live
                    && self.pages.expanded_control().map(|c| c.setting) == Some(setting)
                    && self
                        .pages
                        .permits
                        .get(&Role::Shell)
                        .is_some_and(|permit| permit.wire.style == Style::ControlDetail)
                    && self
                        .focus
                        .displayed_page()
                        .is_some_and(|t| t.role == Some(Role::Shell))
                {
                    return self.render_page(Role::Shell);
                }
            }
            Err(error) => self.inform(format!("{}未调整，{error}", setting.label())),
        }
        self.update_device_controls()
    }
    pub(super) fn sidebar_system_page(&mut self) -> Page {
        let install = self.displayed_install();
        let owner = install.map(|(id, _)| id);
        let profile = install.and_then(|(_, game)| game.options.performance.profile);
        let registered = owner.is_some();
        let summary = self.layouts.summary(&self.db, owner);
        let name = summary.as_ref().map_or("布局不可用", |s| s.name.as_str());
        let mut layout = select(
            "layout-override",
            "输入布局",
            &format!("跟随应用设置（{name}）"),
            &LAYOUTS,
            self.control.layout_override,
            |layout| match layout {
                BuiltinLayout::Xbox => "Xbox 手柄".into(),
                BuiltinLayout::Desktop => "键鼠".into(),
            },
        );
        let effective = self
            .control
            .manual_layout(None, owner)
            .map(|builtin| (builtin.mode(), wdeck_layouts::LayoutSource::Manual(builtin)))
            .or_else(|| summary.ok().map(|s| (s.mode, s.source)));
        if let Some(note) = self.game_input_note(effective) {
            layout = layout.note(note);
        } else if !registered
            && self.control.layout_override == Some(BuiltinLayout::Xbox)
            && self
                .focus
                .displayed_base()
                .is_some_and(|base| base.role.is_none())
        {
            layout = layout.note("当前窗口没有独立手柄");
        }
        let mut page =
            Page::new("system", "系统").fields([layout, self.profile_override_field(profile)]);
        if let Some(mode) = self.control.capabilities.cpu_acceleration {
            page.push(
                Field::new("cpu-acceleration", "CPU 加速")
                    .choice(["关闭", "自动", "持续"], mode as usize)
                    .note(match mode {
                        perf::CpuAcceleration::Off => "限制大核最高频率，降低发热",
                        perf::CpuAcceleration::Auto => "低温时按需短时加速，性能档保持原上限",
                        perf::CpuAcceleration::Sustained => "持续加速，高温回落。性能档保持原上限",
                    })
                    .off(self.control.cpu_pending),
            );
        }
        page.fields.extend([
            Field::new("settings", "打开应用设置")
                .jump()
                .off(!registered),
            Field::new("audio", "声音设置").child().glyph("volume"),
        ]);
        // The overlay can stay mounted while the underlying window changes.
        page.revision = self.focus.epoch;
        page
    }
    pub(super) fn system_field(
        &mut self,
        r: Role,
        v: View,
        key: &str,
        value: String,
    ) -> Result<()> {
        match (&v, key) {
            (View::System(SettingsCategory::Network), "remote.input") if r == SETTINGS => {
                return self.push(r, View::RemoteInput)
            }
            (View::System(SettingsCategory::Capture), _) if r == SETTINGS => {
                return self.capture_field(key, &value);
            }
            (View::System(SettingsCategory::Appearance), "quick_layout") => {
                return self.push(r, View::QuickLayout)
            }
            (View::QuickLayout, _) => return self.quick_layout_field(r, key, &value),
            (View::System(SettingsCategory::Power), "fan.curve") if r == SETTINGS => {
                return self.open_fan()
            }
            (View::System(SettingsCategory::Power), "startup.default") if r == SETTINGS => {
                return self.set_startup(r, &value);
            }
            (View::System(SettingsCategory::Developer), key) if r == SETTINGS => {
                match key {
                    crate::workers::debug_dark::SETTING => return self.debug_dark_field(&value),
                    TEST_WARNING => {
                        match value.as_str() {
                            "true" => self.set_test_warning(true)?,
                            "false" => self.set_test_warning(false)?,
                            _ => return Ok(()),
                        }
                        return self.render_page(r);
                    }
                    TEST_NOTIFICATION => self.local_banner(
                        "测试通知",
                        "这条通知来自开发者设置，可以在侧边栏展开查看或清空。",
                    ),
                    TEST_TOAST => {
                        self.emit_page(r, Event::Message("这是来自开发者设置的测试 Toast".into()))
                    }
                    _ => {}
                }
                return Ok(());
            }
            (View::System(SettingsCategory::Input), "keyboard.auto" | "keyboard.bottom")
                if r == SETTINGS =>
            {
                return self.set_keyboard_preference(key, &value);
            }
            (View::Hud | View::HudEditor, _) if r == SETTINGS => {
                return self.hud_field(key, &value)
            }
            (View::System(_), "proxy") => return self.push(r, View::Proxy),
            (View::System(SettingsCategory::Network), "wired") if r == SETTINGS => {
                return self.navigate_settings(View::WiredTarget, SettingsMove::Push)
            }
            (View::System(SettingsCategory::Storage), "download-settings") if r == SETTINGS => {
                return self.push(r, View::Download(download::Screen::Settings))
            }
            (View::System(SettingsCategory::Storage), "save-sync") if r == SETTINGS => {
                return self.push(r, View::SaveSync)
            }
            (View::SaveSync, _) if r == SETTINGS => return self.save_settings_field(key, value),
            (View::System(_), "idle") => {
                return self.push(r, View::Idle);
            }
            (View::System(_), "layouts") => return self.open_layout(None),
            (View::Idle, _) => return self.idle_field(r, key, &value),
            (View::Proxy, _) => return self.proxy_field(r, key, &value),
            (_, "wifi" | "bluetooth" | "audio" | "display") => {
                return self.push(r, View::Device(key.into()))
            }
            (_, "battery") => return self.push(r, View::Device("power".into())),
            (_, "theme") => return self.push(r, View::Theme),
            (_, "storage") => return self.open(r, Route::Storage),
            (View::System(SettingsCategory::Storage), "hidden") => {
                return self.open(r, Route::Hidden)
            }
            (_, "power") => return self.push(r, View::Power),
            (_, "cancel") => return self.pop_back(r),
            (View::System(SettingsCategory::Input), "double") => {
                let on = value.parse()?;
                db::set(&self.db, "double_home", &on)?;
                self.control.double_home = on;
                self.send_input(Input::SetDoubleClick(on))?;
            }
            (View::System(SettingsCategory::Appearance), "quiet" | "reduced")
            | (View::Theme, _) => {
                return self.set_appearance(key, &value);
            }
            (View::Storage, "root") => {
                let path = db::library_root(&self.db, &self.paths)?;
                return self.request_file_pick(r, crate::file_requests::Step::Root, path);
            }
            (View::System(SettingsCategory::Storage), "game-pause") if r == SETTINGS => {
                self.set_pause_default(if value.parse()? {
                    PauseMode::Auto
                } else {
                    PauseMode::Manual
                })?;
            }
            (View::Storage, "open_root") => {
                return self.open(
                    r,
                    Route::Files(Some(db::library_root(&self.db, &self.paths)?)),
                )
            }
            (View::Storage, "prefixes") => {
                return self.open(r, Route::Files(Some(self.paths.prefixes.clone())))
            }
            (View::Storage, "scan") => {
                if !self
                    .monitor
                    .catalog
                    .start(|| self.workers.queue(Work::ManualScan))
                {
                    self.inform("检查队列繁忙，请稍后再试");
                }
            }
            (View::Storage, "legacy") => {
                self.legacy_request("refresh");
                return self.push(r, View::Legacy);
            }
            (View::Storage, k) if k.starts_with("patch-review:") && r == STORAGE => {
                let Some(id) = k
                    .strip_prefix("patch-review:")
                    .and_then(|id| uuid::Uuid::parse_str(id).ok())
                else {
                    return Ok(());
                };
                if self.patch_jobs.reviews().any(|(job, _, _)| job == id) {
                    return self.push(r, View::PatchReview(id));
                }
                return self.render_page(r);
            }
            (View::PatchReview(job), "patch.checked") if r == STORAGE => {
                if self.patch_jobs.reviews().any(|(id, _, _)| id == *job) {
                    if let Err(error) = self.acknowledge_patch_review(*job) {
                        self.inform(error.to_string());
                        return Ok(());
                    }
                }
                return self.pop_back(r);
            }
            (View::Legacy, k) => self.legacy_request(k),
            (View::Hidden, k) if k.starts_with("unhide:") => {
                return self.game_action(&k[7..], GameAction::Restore)
            }
            (View::Power, k) if k.starts_with("stop:") => {
                return self.confirm_background_exit(r, &k[5..])
            }
            (View::Power, "off" | "restart") if r == Role::Shell => {
                return self.confirm_sidebar_power(key)
            }
            (View::Power, _) => return self.push(r, View::Confirm(key.into())),
            (View::QuickDisconnect { control, adapter }, "yes") => {
                self.pop(r)?;
                if control.setting == Setting::Bluetooth
                    && (adapter.is_none() || adapter != &self.control.snapshot.bluetooth_switch)
                {
                    self.inform("蓝牙适配器已更换，请重新选择");
                } else if self.pages.view(r) == Some(View::Shelf(ShelfTab::Controls))
                    || self.pages.expanded_control() == Some(*control)
                {
                    self.request_quick_toggle(r, *control, false)?;
                }
                return Ok(());
            }
            (View::Confirm(action), "yes") => return self.execute(r, action),
            (View::Shelf(ShelfTab::Controls), "volume") => {
                return self.set_volume(r, false, value.parse()?);
            }
            (View::Shelf(ShelfTab::Controls), "brightness") => {
                return self.request_main_brightness(value.parse()?);
            }
            (View::Shelf(ShelfTab::Controls), key) if r == Role::Shell => {
                if let Some(control) = QuickControl::for_key(key) {
                    return self.quick_action(r, control, &value);
                }
            }
            (View::Shelf(ShelfTab::System), "profile") => self.set_profile_override(&value)?,
            (View::Shelf(ShelfTab::System), "cpu-acceleration")
                if r == Role::Shell && self.managed && !self.control.cpu_pending =>
            {
                if let (Some(current), Some(&mode)) = (
                    self.control.capabilities.cpu_acceleration,
                    perf::CpuAcceleration::ALL.get(value.parse::<usize>()?),
                ) {
                    if mode != current {
                        self.services
                            .power
                            .send(perf::Command::CpuAcceleration(mode))?;
                        self.control.cpu_pending = true;
                    }
                }
            }
            (View::Shelf(ShelfTab::System), "layout-override") => {
                self.control.layout_override = selected(&LAYOUTS, &value)?;
            }
            _ => return Ok(()),
        }
        self.render_page(r)
    }
    fn set_appearance(&mut self, key: &str, value: &str) -> Result<()> {
        let mut theme = self.theme.clone();
        match key {
            "quiet" => theme.quiet = value.parse()?,
            "reduced" => theme.reduced = value.parse()?,
            "mode" => {
                theme.light = match value {
                    "dark" => false,
                    "light" => true,
                    _ => anyhow::bail!("无效的外观模式"),
                };
            }
            _ if key.starts_with("tint:") => {
                let id = key[5..].parse::<u8>()?;
                anyhow::ensure!((id as usize) < Theme::ACCENTS.len(), "无效的主题色");
                theme.accent = id;
            }
            _ => return Ok(()),
        }
        self.apply_theme(theme)
    }

    fn set_keyboard_preference(&mut self, key: &str, value: &str) -> Result<()> {
        let enabled = value.parse()?;
        let keyboard = &mut self.control.keyboard;
        let (preference, target) = match key {
            "keyboard.auto" => ("auto_keyboard", &mut keyboard.auto),
            "keyboard.bottom" if !keyboard.auto && self.ui.window(Role::Bottom).is_some() => {
                ("bottom_keyboard", &mut keyboard.bottom)
            }
            _ => return Ok(()),
        };
        db::set(&self.db, preference, &enabled)?;
        *target = enabled;
        self.status();
        self.refresh_shared_settings()
    }

    pub(crate) fn refresh_shared_settings(&mut self) -> Result<()> {
        if self.pages.projects_shared_settings() {
            self.render_page(SETTINGS)?;
        }
        self.update_quick()
    }

    pub(crate) fn apply_theme(&mut self, theme: Theme) -> Result<()> {
        if self.theme == theme {
            return Ok(());
        }
        db::set(&self.db, "theme", &theme)?;
        self.theme = theme;
        self.ui.broadcast(Event::Theme(self.theme.clone()));
        if self.theme.quiet {
            self.hide_toast()?;
        }
        self.refresh_shared_settings()
    }

    pub(crate) fn step_main_brightness(&mut self, up: bool) -> Result<()> {
        let Some(light) = &self.control.snapshot.main_backlight else {
            return Ok(());
        };
        if let Some(level) = self.control.brightness.stepped(light, up) {
            self.request_main_brightness(level)?;
        }
        Ok(())
    }

    fn request_main_brightness(&mut self, level: u8) -> Result<()> {
        if !self.managed || crate::idle::developer_dark(&self.paths.runtime) {
            return Ok(());
        }
        let ticket = self.pages.next();
        if !self.control.brightness.request(ticket, level, |write| {
            self.workers.queue(Work::Brightness(write))
        }) {
            eprintln!(
                "wDeck brightness source=quick ticket={ticket} target={level} result=queue-full"
            );
            self.inform("亮度调节繁忙，请稍后重试");
        }
        self.update_device_controls()
    }

    pub(super) fn execute(&mut self, role: Role, key: &str) -> Result<()> {
        self.execute_reviewed(role, key, None)
    }

    pub(super) fn execute_reviewed(
        &mut self,
        role: Role,
        key: &str,
        confirmed: Option<&power::Review>,
    ) -> Result<()> {
        if self.control.leaving.is_some() {
            return Ok(());
        }
        if self.power_blocked(key) {
            self.inform("请先结束正在运行的任务");
            return Ok(());
        }
        let desktop = !wdeck_launcher::gamescope_x86();
        if key != "sleep" && self.control.idle.sleep_in_progress(Instant::now()) {
            self.inform("正在休眠，请稍后重试");
            return Ok(());
        }
        let preview = key == "exit" && !self.managed;
        ensure!(self.managed || preview, "no managed seat");
        if key == "sleep" {
            if let Some(dialog) = self.pages.sleep_dialog(role) {
                self.sleep_request(false, Some(dialog))?;
            }
            return Ok(());
        }
        let (Some(action), Some(seat)) = (
            if preview {
                Some(SystemAction::Logout)
            } else {
                SystemAction::parse(key, desktop)
            },
            self.monitor.seat.power_seat(),
        ) else {
            return Ok(());
        };
        self.begin_power_exit(role, action, seat, confirmed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_grants_only_the_displayed_swatches_and_stable_mode_values() {
        let mut pages = Pages::default();
        pages.stacks.insert(SETTINGS, vec![View::Theme]);
        for accent in (0..16).chain([16, u8::MAX]) {
            for light in [false, true] {
                let theme = Theme {
                    accent,
                    light,
                    ..Theme::default()
                };
                let page = pages.grant(SETTINGS, View::Theme, theme_page(&theme));
                let rev = page.revision;
                let accepts = |key, value| pages.authorize(SETTINGS, rev, key, value).is_some();
                assert_eq!(page.style, Style::Appearance);
                assert_eq!(page.primary_fields, ["preview"]);
                assert_eq!(page.fields.len(), 18);
                assert_eq!(page.fields[0].key, "preview");
                assert_eq!(page.fields[0].control, Control::Read);
                let shown = if accent < 16 { accent } else { 0 };
                for id in 0..16 {
                    let swatch = &page.fields[1 + usize::from(id)];
                    assert_eq!(swatch.key, format!("tint:{id}"));
                    assert_eq!(swatch.control, Control::Color(id));
                    assert_eq!(swatch.value == "selected", shown == id);
                    assert!(accepts(&swatch.key, ""));
                }
                let mode = page.fields.last().unwrap();
                assert_eq!(mode.key, "mode");
                assert_eq!(mode.choice_index("dark"), Some(0));
                assert_eq!(mode.choice_index("light"), Some(1));
                assert!(
                    matches!(mode.control, Control::Choice { index, .. } if index == usize::from(light))
                );
                assert!(accepts("mode", "dark") && accepts("mode", "light"));
                for (key, value) in [
                    ("preview", ""),
                    ("light", ""),
                    ("dark", ""),
                    ("quiet", "true"),
                    ("reduced", "false"),
                    ("quick.light", "true"),
                    ("tint:16", ""),
                    ("tint:255", ""),
                    ("tint:01", ""),
                    ("tint:0", "1"),
                    ("mode", "1"),
                    ("mode", ""),
                ] {
                    assert!(!accepts(key, value));
                }
                assert!(pages.authorize(SETTINGS, rev - 1, "tint:1", "").is_none());
                assert!(pages.authorize(Role::Shell, rev, "mode", "dark").is_none());
            }
        }
    }

    #[test]
    #[ignore = "requires isolated X11 and built Home"]
    fn sidebar_actor_settings_distinguish_children_shortcuts_and_quick_controls() -> Result<()> {
        ensure!(enabled("WD_ISOLATED"), "isolated checks only");
        let temp = tempfile::tempdir()?;
        let (tx, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
        use SettingsCategory::*;
        for (category, children, jumps) in [
            (
                Network,
                &["wifi", "bluetooth", "wired", "proxy", "remote.input"][..],
                &[][..],
            ),
            (Input, &[], &["layouts"]),
            (Appearance, &["theme", "quick_layout"], &[]),
            (
                Storage,
                &["save-sync", "download-settings"],
                &["storage", "hidden"],
            ),
        ] {
            let page = core.system_page(category)?;
            for &key in children {
                assert_eq!(page.field(key).unwrap().control, Control::Link, "{key}");
            }
            for &key in jumps {
                assert_eq!(page.field(key).unwrap().control, Control::Jump, "{key}");
            }
            assert_eq!(
                page.fields
                    .iter()
                    .filter(|f| f.control.navigation().is_some())
                    .count(),
                children.len() + jumps.len()
            );
        }
        let power = core.system_page(Power)?;
        assert_eq!(power.field("power").unwrap().control, Control::Menu);
        for key in ["battery", "idle"] {
            assert_eq!(power.field(key).unwrap().control, Control::Link);
        }
        if let Some(fan) = power.field("fan.curve") {
            assert_eq!(fan.control, Control::Link);
        }
        assert!(core
            .quick_page()
            .fields
            .iter()
            .all(|f| f.control.navigation().is_none()));
        let storage = core.storage_page()?;
        assert_eq!(storage.field("scan").unwrap().control, Control::Action);
        assert_eq!(storage.field("legacy").unwrap().control, Control::Link);
        for key in ["root", "open_root", "prefixes"] {
            assert_eq!(storage.field(key).unwrap().control, Control::Jump);
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires isolated X11 and built Home"]
    fn sidebar_actor_theme_writes_once_and_preserves_unrelated_preferences() -> Result<()> {
        ensure!(enabled("WD_ISOLATED"), "isolated checks only");
        let temp = tempfile::tempdir()?;
        let (tx, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
        let mut expected = Theme {
            quiet: true,
            reduced: true,
            accent: u8::MAX,
            light: false,
        };
        core.apply_theme(expected.clone())?;
        let writes = core.db.total_changes();
        core.navigate_settings(View::Theme, SettingsMove::Open)?;
        let revision = |core: &Core| core.pages.permits[&SETTINGS].wire.revision;
        let apply = |core: &mut Core, key: &str, value: &str| {
            core.field(SETTINGS, revision(core), key, value.into())
        };
        let old = revision(&core);
        apply(&mut core, "mode", "dark")?;
        assert_eq!(core.db.total_changes(), writes);
        assert_eq!(revision(&core), old);
        apply(&mut core, "mode", "light")?;
        expected.light = true;
        assert_eq!(db::theme(&core.db)?, expected);
        assert_eq!(
            core.quick_page().field("quick.light").unwrap().control,
            Control::Toggle(true)
        );
        core.field(SETTINGS, old, "tint:1", String::new())?;
        assert_eq!(core.db.total_changes(), writes + 1);
        apply(&mut core, "tint:15", "")?;
        expected.accent = 15;
        let selected = revision(&core);
        apply(&mut core, "tint:15", "")?;
        assert_eq!(revision(&core), selected);
        assert_eq!(core.db.total_changes(), writes + 2);
        assert_eq!(db::theme(&core.db)?, expected);
        let card = QuickControl::for_key("quick.light").unwrap();
        core.quick_action(Role::Shell, card, "false")?;
        expected.light = false;
        assert_eq!(db::theme(&core.db)?, expected);
        let page = &core.pages.permits[&SETTINGS].wire;
        assert!(matches!(
            page.field("mode").unwrap().control,
            Control::Choice { index: 0, .. }
        ));
        assert_eq!(page.field("tint:15").unwrap().value, "selected");
        Ok(())
    }

    #[test]
    fn developer_test_actions_need_no_hardware_or_quick_control() {
        use crate::workers::debug_dark;

        let actions = developer_fields(&debug_dark::State::default(), false);
        let supported = developer_fields(&debug_dark::State::missing_helper(), false);
        assert_eq!(supported[0].key, debug_dark::SETTING);
        assert_eq!(&supported[1..], actions);
        assert_eq!(actions.len(), 3);
        assert_eq!(actions[2].key, TEST_WARNING);
        assert_eq!(actions[2].control, Control::Toggle(false));
        for (field, key) in actions.iter().zip([TEST_NOTIFICATION, TEST_TOAST]) {
            assert_eq!(field.key, key);
            assert_eq!(field.control, Control::Action);
            assert!(field.checked("") && !field.checked("true"));
            assert!(QuickControl::for_key(key).is_none());
        }
    }

    #[test]
    #[ignore = "requires isolated X11 and built Home and Shell"]
    fn sidebar_actor_developer_tests_respect_grants_quiet_and_notice_history() -> Result<()> {
        use SettingsCategory::{Appearance, Developer};

        ensure!(enabled("WD_ISOLATED"), "isolated checks only");
        let temp = tempfile::tempdir()?;
        let (tx, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
        present_actor(&mut core, Role::Home)?;
        core.open(Role::Home, Route::System)?;
        present_actor(&mut core, SETTINGS)?;
        let revision = |core: &Core, role| core.pages.permits[&role].wire.revision;
        let preview = revision(&core, SETTINGS);
        for key in [TEST_NOTIFICATION, TEST_TOAST] {
            assert!(core.pages.authorize(SETTINGS, preview, key, "").is_none());
        }
        core.settings_category(SETTINGS, Developer)?;
        let old = revision(&core, SETTINGS);
        core.settings_category(SETTINGS, Appearance)?;
        core.settings_category(SETTINGS, Developer)?;
        let current = revision(&core, SETTINGS);
        for key in [TEST_NOTIFICATION, TEST_TOAST] {
            assert!(core.pages.authorize(SETTINGS, old, key, "").is_none());
            assert!(core
                .pages
                .authorize(Role::Shell, current, key, "")
                .is_none());
            assert!(core.pages.authorize(SETTINGS, current, key, "").is_some());
            core.field(SETTINGS, old, key, String::new())?;
        }
        for _ in 0..2 {
            core.field(SETTINGS, current, TEST_TOAST, String::new())?;
        }
        assert!(core.overlays.live().is_none());
        assert!(core.notices.page(false).fields.is_empty());

        core.field(SETTINGS, current, TEST_NOTIFICATION, String::new())?;
        let first = core.overlays.live().unwrap().clone();
        core.field(SETTINGS, current, TEST_NOTIFICATION, String::new())?;
        let second = core.overlays.live().unwrap().clone();
        assert_ne!(first.id, second.id);
        assert!(core.notices.contains(&first.id));
        core.field(SETTINGS, current, TEST_TOAST, String::new())?;
        assert_eq!(core.overlays.live(), Some(&second));
        core.settings_category(SETTINGS, Appearance)?;
        core.field(SETTINGS, revision(&core, SETTINGS), "quiet", "true".into())?;
        core.settings_category(SETTINGS, Developer)?;
        core.field(
            SETTINGS,
            revision(&core, SETTINGS),
            TEST_NOTIFICATION,
            String::new(),
        )?;
        assert!(core.overlays.live().is_none());

        let shell = Role::Shell;
        core.focus.current.as_mut().unwrap().layer = Some(focus::Layer::new(shell, 2, false));
        core.pages.shelf = ShelfTab::Notices;
        core.open_shelf(None)?;
        let page = &core.pages.permits[&shell].wire;
        assert_eq!(
            page.fields.iter().filter(|f| f.label == "测试通知").count(),
            3
        );
        let latest = page.fields[0].key.clone();
        core.field(shell, page.revision, &latest, String::new())?;
        let expanded = &core.pages.permits[&shell].wire;
        assert_eq!(expanded.notice_expanded, latest);
        assert!(expanded.body.contains("开发者设置"));
        let rev = expanded.revision;
        core.notice_presented(shell, core.focus.epoch, rev, latest);
        core.field(shell, rev, "notices.clear", String::new())?;
        assert!(core.notices.page(false).fields.is_empty());
        Ok(())
    }

    #[test]
    #[ignore = "requires an isolated Home client and X server"]
    fn storage_actor_system_guard_rechecks_business_state_and_seat() -> Result<()> {
        ensure!(enabled("WD_ISOLATED"), "isolated checks only");
        let temp = tempfile::tempdir()?;
        let (tx, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
        assert!(core.frontend_available());
        core.managed = true;
        core.monitor.home_focused = true;
        core.monitor.sequence = 1;
        core.monitor.seat = crate::scene::SeatEvidence::new(true);
        assert!(
            !core.frontend_available(),
            "the seat was lost after preflight"
        );
        core.execute(Role::Home, "return")?;
        assert!(!core.done && core.control.leaving.is_none());
        core.monitor.seat = crate::scene::SeatEvidence::new(false);
        core.control.idle.begin_explicit_sleep();
        core.execute(Role::Home, "return")?;
        assert!(!core.done && core.control.leaving.is_none());
        core.control.idle.finish_explicit_sleep(false);

        core.monitor.controller_nodes.clear();
        core.monitor.controller_missing = Some(Instant::now() - Duration::from_secs(16));
        core.monitor.controller_notified = true;
        core.monitor.home_focused = false;
        core.check_controls();
        assert!(!core.monitor.controller_notified && core.monitor.controller_missing.is_none());
        core.monitor.home_focused = true;
        core.check_controls();
        assert!(!core.done && !core.monitor.controller_notified);
        core.monitor.controller_missing = Some(Instant::now() - Duration::from_secs(16));
        core.pending_player
            .insert("fixture".into(), uuid::Uuid::new_v4());
        core.check_controls();
        assert!(!core.done && core.monitor.controller_notified && !core.frontend_available());
        core.execute(Role::Home, "return")?;
        assert!(!core.done && core.control.leaving.is_none());
        core.pending_player.clear();
        core.check_controls();
        assert!(core.done, "no controller confirmation is possible");
        Ok(())
    }

    #[test]
    #[ignore = "requires an isolated Home client and X server"]
    fn storage_actor_system_guard_serializes_network_clear_and_exit() -> Result<()> {
        ensure!(enabled("WD_ISOLATED"), "isolated checks only");
        let temp = tempfile::tempdir()?;
        let (tx, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
        core.managed = true;
        core.monitor.sequence = 1;
        let info = ConnectionInfo {
            label: "isolated".into(),
            endpoint: Endpoint {
                host: "fixture.invalid".into(),
                port: 445,
                protocol: NetworkProtocol::Smb {
                    share: "games".into(),
                    domain: String::new(),
                },
                ..Default::default()
            },
            ..Default::default()
        };
        std::os::unix::fs::symlink("/bin/cat", temp.path().join(Role::Files.program()))?;
        core.ui.start(
            temp.path(),
            Role::Files,
            &Theme::default(),
            &Status::default(),
        )?;
        let epoch = core.ui.epoch(Role::Files).unwrap();
        core.focus.current = Some(crate::focus::Scene {
            base: crate::focus::Target::ui(Role::Files, 1, "files".into()),
            layer: None,
        });
        core.focus.confirmed = true;
        core.file_action(epoch, FileActionCommand::Browser(Some(77)))?;
        core.network_request(
            Role::Files,
            epoch,
            NetworkCommand::Save {
                serial: 1,
                info,
                browser: 77,
                request: None,
                login: None,
            },
        )?;
        let connections: Vec<ConnectionInfo> =
            db::preference(&core.db, "network_connections")?.unwrap();
        let clear = |core: &mut Core| {
            core.network_request(
                Role::Files,
                epoch,
                NetworkCommand::Forget {
                    browser: 77,
                    path: connections[0].root(),
                },
            )
        };
        let seat = core.monitor.seat.power_seat().unwrap();
        let action = SystemAction::Logout;

        assert!(core.frontend_available());
        clear(&mut core)?;
        core.network.forget_ui(Role::Files);
        assert!(core.network.writing() && core.busy() && !core.frontend_available());
        assert!(core.power_blocked("off") && core.power_blocked("restart"));
        core.execute(Role::Home, "return")?;
        assert!(!core.done && core.control.leaving.is_none());
        let report = core.network.rx.recv_timeout(Duration::from_secs(3))?;
        core.network_result(report);
        assert!(core.frontend_available());

        assert!(core
            .control
            .request_exit(Role::Home, action, seat.clone(), |_| true));
        assert_eq!(
            clear(&mut core).unwrap_err().downcast_ref::<NetworkError>(),
            Some(&NetworkError::Busy)
        );
        assert!(!core.network.writing() && !core.frontend_available());
        core.work(workers::Update::System {
            result: Err("fixture"),
            action,
            seat: seat.clone(),
        })?;
        assert!(core.frontend_available() && !core.done);

        // Business state and seat can still change behind the worker verdict.
        for lose_seat in [false, true] {
            assert!(core
                .control
                .request_exit(Role::Home, action, seat.clone(), |_| true));
            if lose_seat {
                core.monitor.seat = crate::scene::SeatEvidence::new(true);
            } else {
                core.pending_player
                    .insert("fixture".into(), uuid::Uuid::new_v4());
            }
            core.work(workers::Update::System {
                result: Ok(()),
                action,
                seat: seat.clone(),
            })?;
            assert!(
                !core.done && core.control.leaving.is_none() && core.control.transition.is_none()
            );
            core.pending_player.clear();
            core.monitor.seat = crate::scene::SeatEvidence::new(false);
        }
        assert!(core.frontend_available() && core.admit_task());
        Ok(())
    }

    #[test]
    fn unavailable_radio_is_distinct_from_powered_off() {
        for control in [Setting::Wifi, Setting::Bluetooth] {
            assert_eq!(control.state_label(None), "状态未知");
            assert_eq!(control.state_label(Some(false)), "已关闭");
            assert_eq!(control.state_label(Some(true)), "已开启");
        }
        assert_eq!(Setting::Mute.state_label(None), "设备详情");
    }

    #[test]
    fn automatic_freezing_defaults_to_on() {
        assert_eq!(
            default_pause_field(PauseMode::default()).control,
            Control::Toggle(true)
        );
        assert_eq!(
            default_pause_field(PauseMode::Manual).control,
            Control::Toggle(false)
        );
    }

    #[test]
    fn login_session_offers_logout_without_an_armada_session_selector() {
        assert_eq!(
            power_keys(false).collect::<Vec<_>>(),
            ["sleep", "return", "restart", "off"]
        );
        assert!(SystemAction::parse("desktop", false).is_none());
        assert_eq!(
            SystemAction::parse("return", false),
            Some(SystemAction::Logout)
        );
        assert_eq!(
            SystemAction::parse("return", true),
            Some(SystemAction::Logout)
        );
        assert_eq!(SystemAction::Logout.exit_code(), 0);
        assert!(power_keys(true).any(|k| k == "desktop"));
    }

    #[test]
    fn accepted_exit_excludes_further_actions_until_a_reply() {
        let seat = crate::scene::SeatEvidence::new(false).power_seat().unwrap();
        let mut ctrl = Controls::default();
        assert!(SystemAction::parse("sleep", true).is_none());
        assert!(SystemAction::parse("cancel", true).is_none());
        assert!(SystemAction::parse("/usr/bin/systemctl", true).is_none());
        assert!(!ctrl.request_exit(Role::Shell, SystemAction::Desktop, seat.clone(), |_| false));
        assert!(ctrl.leaving.is_none());
        for (key, action, status) in [
            ("desktop", SystemAction::Desktop, 90),
            ("off", SystemAction::Shutdown, 91),
            ("restart", SystemAction::Restart, 92),
        ] {
            assert_eq!(SystemAction::parse(key, true), Some(action));
            assert_eq!(action.exit_code(), status);
            assert!(ctrl.request_exit(
                Role::Home,
                action,
                seat.clone(),
                |w| matches!(w, Work::System(a, _) if a == action)
            ));
            assert!(
                !ctrl.request_exit(Role::Shell, action, seat.clone(), |_| panic!(
                    "second exit was queued"
                ))
            );
            assert_eq!(ctrl.leaving.take(), Some(Role::Home));
        }
    }
}
