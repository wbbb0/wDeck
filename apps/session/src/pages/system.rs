use super::*;
use crate::db::PauseMode;
use crate::pages::game::{select, selected};
use crate::workers::{QuickReadback, QuickTarget, SystemAction};
use wdeck_layouts::BuiltinLayout;

const LAYOUTS: [BuiltinLayout; 2] = [BuiltinLayout::Xbox, BuiltinLayout::Desktop];

fn default_pause_field(mode: PauseMode) -> Field {
    Field::new("game-pause", "自动冻结后台游戏")
        .toggle(mode == PauseMode::Auto)
        .note("支持的游戏切回前台时恢复。冻结可能导致掉线。")
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum QuickControl {
    Wifi,
    Bluetooth,
    Quiet,
    Mute,
    Light,
    Reduced,
    Keyboard,
    AutoKeyboard,
    DebugDark,
    Hud,
}

impl QuickControl {
    pub(super) const ALL: [Self; 10] = [
        Self::Wifi,
        Self::Bluetooth,
        Self::Quiet,
        Self::Mute,
        Self::Light,
        Self::Reduced,
        Self::Keyboard,
        Self::AutoKeyboard,
        Self::DebugDark,
        Self::Hud,
    ];

    pub(super) fn definition(self) -> (&'static str, &'static str, &'static str, &'static str) {
        match self {
            Self::Wifi => ("quick.wifi", "Wi-Fi", "wifi", "wifi"),
            Self::Bluetooth => ("quick.bluetooth", "蓝牙", "bluetooth", "bluetooth"),
            Self::Quiet => ("quiet", "免打扰", "bell", ""),
            Self::Mute => ("quick.mute", "静音", "volume", "audio"),
            Self::Hud => ("quick.hud", "性能显示", "gamepad", "hud"),
            Self::Light => ("quick.light", "浅色模式", "palette", ""),
            Self::Keyboard => ("quick.keyboard", "触摸键盘", "keyboard", ""),
            Self::AutoKeyboard => ("quick.auto_keyboard", "自动弹出键盘", "edit", ""),
            Self::DebugDark => (
                crate::workers::debug_dark::KEY,
                "插电调试暗屏",
                "hidden",
                "",
            ),
            Self::Reduced => ("reduced", "减少动态效果", "quick", ""),
        }
    }

    pub(super) fn for_key(key: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|control| control.definition().0 == key)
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

impl Controls {
    fn request_exit(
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
impl Core {
    pub(super) fn system_page(&self, active: SettingsCategory) -> Result<Page> {
        use SettingsCategory::*;
        let categories = vec![
            (
                Network,
                vec![
                    Field::new("wifi", "Wi-Fi").glyph("wifi").value(
                        self.control
                            .snapshot
                            .wifi_name
                            .as_deref()
                            .unwrap_or(QuickControl::Wifi.state_label(self.status.wifi)),
                    ),
                    Field::new("bluetooth", "蓝牙")
                        .glyph("bluetooth")
                        .value(QuickControl::Bluetooth.state_label(self.status.bluetooth)),
                    Field::new("proxy", "网络代理").glyph("settings"),
                ],
            ),
            (
                Display,
                vec![
                    Field::new("display", "显示与亮度").glyph("sun"),
                    Field::new("audio", "声音与输出设备").glyph("volume"),
                ],
            ),
            (
                Input,
                vec![
                    Field::new("sensitivity", "摇杆鼠标灵敏度").glyph("gamepad"),
                    Field::new("double", "双击 Home 切换应用")
                        .toggle(db::preference(&self.db, "double_home")?.unwrap_or(true)),
                    Field::new("layouts", "按键布局与操作预设").glyph("gamepad"),
                ],
            ),
            (
                Power,
                vec![
                    Field::new("battery", "电池与供电")
                        .value(&self.status.battery)
                        .glyph("power"),
                    Field::new(
                        "idle",
                        if !crate::idle::controls_display() {
                            "电源与睡眠"
                        } else if self.startup_supported() {
                            "启动、熄屏与睡眠"
                        } else {
                            "熄屏与睡眠"
                        },
                    )
                    .glyph("power"),
                    Field::new("power", "电源选项").glyph("power"),
                ],
            ),
            (
                Storage,
                vec![
                    Field::new("storage", "游戏库与存档").glyph("folder"),
                    Field::new("hidden", "隐藏的游戏").glyph("hidden"),
                ],
            ),
            (
                Appearance,
                vec![
                    Field::new("quiet", "免打扰")
                        .glyph("bell")
                        .note("不弹出横幅，通知仍保留在侧边栏")
                        .toggle(self.theme.quiet),
                    Field::new("notify", "系统通知")
                        .value(if self.notices.owned() {
                            "已接管"
                        } else {
                            "仅 wDeck 通知"
                        })
                        .readonly(),
                    Field::new("theme", "主题与高亮色")
                        .glyph("palette")
                        .value(if self.theme.light { "浅色" } else { "深色" }),
                    Field::new("reduced", "减少动态效果").toggle(self.theme.reduced),
                    Field::new("quick_layout", "控制中心布局").glyph("quick"),
                    Field::new("hud", "性能显示").glyph("gamepad"),
                ],
            ),
        ];
        let fields = categories
            .iter()
            .find(|(id, _)| *id == active)
            .map(|(_, fields)| fields.clone())
            .unwrap_or_default();
        let mut page = Page::new(format!("settings.{}", active.id()), "系统设置").fields(fields);
        page.settings = Some(SettingsPage { active, categories });
        Ok(page)
    }
    pub(super) fn theme_page(&self) -> Page {
        let mut p = Page::new("appearance", "外观").style(Style::Appearance);
        for (n, label) in [
            "青柠", "薄荷", "天蓝", "蓝色", "紫色", "玫红", "珊瑚", "琥珀",
        ]
        .iter()
        .enumerate()
        {
            let mut f = Field::new(format!("tint:{n}"), *label);
            f.control = Control::Color(n as u8);
            if self.theme.accent == n as u8 {
                f.value = "selected".into();
            }
            p.push(f);
        }
        for (light, label) in [(false, "深色"), (true, "浅色")] {
            p.push(
                Field::new(if light { "light" } else { "dark" }, label)
                    .value(if self.theme.light == light { "✓" } else { "" })
                    .action(),
            );
        }
        p.push(Field::new("reduced", "减少动画").toggle(self.theme.reduced));
        p
    }
    pub(super) fn storage_page(&self) -> Result<Page> {
        let root = db::library_root(&self.db, &self.paths)?;
        Ok(Page::new("storage", "游戏与存储").fields([
            default_pause_field(self.pause_default()),
            Field::new("root", "游戏根目录")
                .note(root.to_string_lossy().as_ref())
                .glyph("folder"),
            Field::new("open_root", "浏览游戏目录").glyph("folder"),
            Field::new("backup", "本地存档备份")
                .note(self.paths.saves.to_string_lossy().as_ref())
                .glyph("folder"),
            Field::new("prefixes", "独立前缀")
                .note(self.paths.prefixes.to_string_lossy().as_ref())
                .glyph("folder"),
            Field::new("scan", "重新检查 Steam 安装")
                .glyph("steam")
                .note(self.monitor.catalog.status())
                .off(self.monitor.catalog.busy()),
            Field::new("hidden", "已隐藏的游戏")
                .value(self.games.iter().filter(|g| g.hidden).count().to_string()),
            Field::new("legacy", "未关联的本地数据").glyph("storage"),
        ]))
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
    // Call in the same actor turn as the business service's actual submission.
    // The service itself owns the busy state until its result has been consumed.
    pub(crate) fn admit_task(&mut self) -> bool {
        self.control.leaving.is_none()
            && !self.done
            && self.monitor.seat.accepts_input()
            && !self.updater.frontend.writing()
            && self.control.idle.admit_work()
    }

    pub(crate) fn busy(&self) -> bool {
        self.updater.frontend.writing() || self.busy_except_frontend()
    }
    pub(crate) fn busy_except_frontend(&self) -> bool {
        self.disk.busy()
            || self.updater.active()
            || self.updater.banana.writing()
            || self.run.steam_starting
            || self.updater.restart.is_some()
            || self.control.startup.writing()
            || !self.tasks.groups.is_empty()
            || !self.pending_backups.is_empty()
            || self.monitor.install_pending
            || self.steam_list.blocks_power()
            || !self.pending_launch.is_empty()
            || self.workflow.busy()
            || self.network.writing()
            || self.files_tasks.busy()
            || self.transfers.busy()
            || self.archives.busy()
    }
    pub(super) fn power_page(&self) -> Page {
        let mut p = Page::new("power", "电源选项").style(Style::Dialog);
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
        let (key, name, _, _) = control.definition();
        let consequence = if control == QuickControl::Wifi {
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

    fn power_blocked(&self, key: &str) -> bool {
        self.updater.frontend.writing() || (key != "sleep" && self.busy_except_frontend())
    }
    pub(super) fn confirm_page(&self, key: &str) -> Page {
        let blocked = self.power_blocked(key);
        let message = if blocked {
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
            .style(Style::Confirm)
            .note(message)
            .fields([
                Field::new("cancel", "取消").cancel(),
                Field::new("yes", power_label(key))
                    .off(blocked)
                    .confirm(if key == "sleep" {
                        Emphasis::Primary
                    } else {
                        Emphasis::Warning
                    }),
            ])
    }
    pub(super) fn quick_page(&self) -> Page {
        let mut p = Page::new("controls", "控制中心").style(Style::ControlCenter);
        let s = &self.control.snapshot;
        for control in self.control.quick_layout.visible() {
            if control != QuickControl::DebugDark || self.control.debug_dark.supported() {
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
                .range(1, 100, 1, light.max(1) as i32)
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
                .default_value_if(s.output_volume.as_ref().and_then(|r| r.default_percent()))
                .unavailable_if(!self.managed, "预览模式只读")
                .unavailable_if(s.output_volume.is_none(), "未找到当前声音输出"),
        );
        p
    }

    pub(super) fn quick_card(&self, control: QuickControl) -> Field {
        let s = &self.control.snapshot;
        let (key, label, glyph, details) = control.definition();
        let field = Field::new(key, label).glyph(glyph).details(details).span(1);
        let (actual, can_write) = match control {
            QuickControl::DebugDark => return self.control.debug_dark.card(field),
            QuickControl::Wifi => (s.wifi, self.managed && s.wifi_switch),
            QuickControl::Bluetooth => (s.bluetooth, self.managed && s.bluetooth_switch.is_some()),
            QuickControl::Mute => (
                s.output_volume.as_ref().map(|r| r.level.muted),
                self.managed,
            ),
            QuickControl::Quiet => (Some(self.theme.quiet), true),
            QuickControl::Hud => (Some(self.hud_enabled()), true),
            QuickControl::Light => (Some(self.theme.light), true),
            QuickControl::Keyboard => {
                return field.value("打开").unavailable_if(
                    self.focus.page_host(Role::Shell) == Role::Switcher,
                    "请先切换到应用",
                )
            }
            QuickControl::AutoKeyboard => (Some(self.control.keyboard.auto), true),
            QuickControl::Reduced => (Some(self.theme.reduced), true),
        };
        let pending = self.pages.quick_toggles.get(&control);
        let confirmed = pending.map(|(_, old, _)| *old).or(actual);
        let state = control.state_label(confirmed);
        if let Some(on) = confirmed.filter(|_| can_write || pending.is_some()) {
            field
                .toggle(on)
                .value(state)
                .unavailable_if(pending.is_some(), "正在应用…")
        } else {
            field.value(state)
        }
    }

    pub(super) fn quick_action(
        &mut self,
        role: Role,
        control: QuickControl,
        value: &str,
    ) -> Result<()> {
        if control == QuickControl::Hud {
            if let Ok(enabled) = value.parse::<bool>() {
                self.set_hud_enabled(enabled)?;
                self.update_quick()?;
            }
            return Ok(());
        }
        if control == QuickControl::Keyboard {
            return self.open_keyboard();
        }
        if control == QuickControl::AutoKeyboard {
            if let Ok(enabled) = value.parse::<bool>() {
                db::set(&self.db, "auto_keyboard", &enabled)?;
                self.control.keyboard.auto = enabled;
                self.status();
                self.update_quick()?;
            }
            return Ok(());
        }
        if value.is_empty() {
            return Ok(());
        }
        if control.radio() && value == "false" {
            let adapter = self.control.snapshot.bluetooth_switch.clone();
            return self.push(role, View::QuickDisconnect { control, adapter });
        }
        self.request_quick_toggle(role, control, value == "true")
    }

    fn request_quick_toggle(&mut self, role: Role, control: QuickControl, on: bool) -> Result<()> {
        let Some(scope) = self.pages.scope(role).cloned() else {
            return Ok(());
        };
        self.queue_toggle(control, on, scope)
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
        self.queue_toggle(QuickControl::Mute, on, scope)
    }

    fn queue_toggle(&mut self, control: QuickControl, on: bool, scope: audio::Scope) -> Result<()> {
        if !self.managed || self.pages.quick_toggles.contains_key(&control) {
            return Ok(());
        }
        let s = &self.control.snapshot;
        let (target, actual) = match control {
            QuickControl::Wifi if s.wifi_switch => (QuickTarget::Wifi, s.wifi),
            QuickControl::Bluetooth => {
                let Some(adapter) = &s.bluetooth_switch else {
                    return Ok(());
                };
                (QuickTarget::Bluetooth(adapter.clone()), s.bluetooth)
            }
            QuickControl::Mute => {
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
                .insert(control, (ticket, actual, scope));
            self.update_quick()?;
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
        let Some((control, live)) =
            self.pages
                .quick_toggles
                .iter()
                .find_map(|(control, (id, _, scope))| {
                    (*id == ticket).then(|| (*control, scope.live()))
                })
        else {
            return Ok(());
        };
        self.pages.quick_toggles.remove(&control);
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
                    && self.pages.expanded_control() == Some(control)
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
            Err(error) => self.inform(format!("{}未调整，{error}", control.definition().1)),
        }
        self.update_quick()
    }
    pub(super) fn sidebar_system_page(&mut self) -> Page {
        let install = self.displayed_install();
        let owner = install.map(|(id, _)| id);
        let profile = install.and_then(|(_, game)| game.options.performance.profile);
        let registered = owner.is_some();
        let summary = self.layouts.summary(&self.db, owner).ok();
        let name = summary.as_ref().map_or("默认", |s| s.name.as_str());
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
        let mode = self
            .control
            .manual_layout(None, owner)
            .map(BuiltinLayout::mode)
            .or_else(|| summary.map(|s| s.mode));
        if let Some(note) = self.game_input_note(mode) {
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
            Field::new("settings", "打开应用设置").off(!registered),
            Field::new("audio", "声音设置").glyph("volume"),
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
            (View::System(SettingsCategory::Appearance), "quick_layout") => {
                return self.push(r, View::QuickLayout)
            }
            (View::QuickLayout, _) => return self.quick_layout_field(r, key, &value),
            (View::System(SettingsCategory::Appearance), "hud") => return self.push(r, View::Hud),
            (View::Hud | View::HudEditor, _) if r == SETTINGS => {
                return self.hud_field(key, &value)
            }
            (View::System(_), "proxy") => return self.push(r, View::Proxy),
            (View::System(_), "idle") => {
                return self.push(r, View::Idle);
            }
            (View::System(_), "sensitivity") => {
                return self.open_management(ManagementKind::Layouts, None, Some(View::Sensitivity))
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
            (View::Storage | View::System(SettingsCategory::Storage), "hidden") => {
                return self.open(r, Route::Hidden)
            }
            (_, "power") => return self.push(r, View::Power),
            (_, "cancel") => return self.pop(r),
            (_, "double") => {
                let on = value == "true";
                db::set(&self.db, "double_home", &on)?;
                self.send_input(Input::SetDoubleClick(on))?;
            }
            _ if key.starts_with("tint:")
                || matches!(key, "quiet" | "light" | "dark" | "reduced" | "quick.light") =>
            {
                let mut theme = self.theme.clone();
                match key {
                    "quiet" => theme.quiet = value == "true",
                    "reduced" => theme.reduced = value == "true",
                    "quick.light" => theme.light = value == "true",
                    "light" | "dark" => theme.light = key == "light",
                    _ => theme.accent = key[5..].parse::<u8>()?.min(7),
                }
                return self.apply_theme(theme);
            }
            (View::Storage, "root") => {
                let path = db::library_root(&self.db, &self.paths)?;
                return self.request_file_pick(r, crate::file_requests::Step::Root, path);
            }
            (View::Storage, "game-pause") => {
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
            (View::Storage, "backup") => {
                return self.open(r, Route::Files(Some(self.paths.saves.clone())))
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
            (View::Legacy, k) => self.legacy_request(k),
            (View::Hidden, k) if k.starts_with("unhide:") => {
                return self.game_action(&k[7..], GameAction::Restore)
            }
            (View::Power, k) if k.starts_with("stop:") => {
                return self.confirm_background_exit(r, &k[5..])
            }
            (View::Power, _) => return self.push(r, View::Confirm(key.into())),
            (View::QuickDisconnect { control, adapter }, "yes") => {
                self.pop(r)?;
                if *control == QuickControl::Bluetooth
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
            (View::Shelf(ShelfTab::Controls), crate::workers::debug_dark::KEY)
                if r == Role::Shell =>
            {
                return self.debug_dark_field(&value);
            }
            (View::Shelf(ShelfTab::Controls), key) => {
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
    pub(crate) fn apply_theme(&mut self, theme: Theme) -> Result<()> {
        db::set(&self.db, "theme", &theme)?;
        self.theme = theme;
        self.ui.broadcast(Event::Theme(self.theme.clone()));
        if self.theme.quiet {
            self.hide_toast()?;
        }
        // The broadcast updates the palette, not the values or revisions
        // of toggle fields. Keep both page grants in sync even for shortcuts.
        if self.pages.projects_shared_settings() {
            self.render_page(SETTINGS)?;
        }
        self.update_quick()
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
        self.update_quick()
    }

    pub(super) fn execute(&mut self, role: Role, key: &str) -> Result<()> {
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
        if key == "exit" && !self.managed {
            self.done = true;
            return Ok(());
        }
        ensure!(self.managed, "no managed seat");
        if key == "sleep" {
            if let Some(dialog) = self.pages.sleep_dialog(role) {
                self.sleep_request(false, Some(dialog))?;
            }
            return Ok(());
        }
        let (Some(action), Some(seat)) = (
            SystemAction::parse(key, desktop),
            self.monitor.seat.power_seat(),
        ) else {
            return Ok(());
        };
        if !self
            .control
            .request_exit(role, action, seat, |work| self.workers.queue(work))
        {
            self.inform("系统正忙，请稍后重试");
            return Ok(());
        }
        self.show_exit_wait(role, key);
        Ok(())
    }

    pub(super) fn show_exit_wait(&mut self, role: Role, key: &str) {
        let view = View::Confirm(key.to_owned());
        if let Some(current) = self.pages.view_mut(role) {
            *current = view.clone();
        }
        self.present(
            role,
            view,
            Page::new("leaving", power_label(key))
                .style(Style::Dialog)
                .fields([Field::new("waiting", "正在等待系统响应…").readonly()]),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
        core.pending_backups.insert("fixture".into());
        core.check_controls();
        assert!(!core.done && core.monitor.controller_notified && !core.frontend_available());
        core.execute(Role::Home, "return")?;
        assert!(!core.done && core.control.leaving.is_none());
        core.pending_backups.clear();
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
                core.pending_backups.insert("fixture".into());
            }
            core.work(workers::Update::System {
                result: Ok(()),
                action,
                seat: seat.clone(),
            })?;
            assert!(
                !core.done && core.control.leaving.is_none() && core.control.transition.is_none()
            );
            core.pending_backups.clear();
            core.monitor.seat = crate::scene::SeatEvidence::new(false);
        }
        assert!(core.frontend_available() && core.admit_task());
        Ok(())
    }

    #[test]
    fn unavailable_radio_is_distinct_from_powered_off() {
        for control in [QuickControl::Wifi, QuickControl::Bluetooth] {
            assert_eq!(control.state_label(None), "状态未知");
            assert_eq!(control.state_label(Some(false)), "已关闭");
            assert_eq!(control.state_label(Some(true)), "已开启");
        }
        assert_eq!(QuickControl::Mute.state_label(None), "设备详情");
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
