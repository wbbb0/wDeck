use super::*;
use crate::pages::game::selected;
use crate::workers::{QuickReadback, QuickTarget, SystemAction};
use wdeck_proxy::{
    Endpoint, Selection, Settings as ProxySettings, SteamMode, SystemProxy, WdeckMode,
};

const WDECK_PROXY_MODES: [WdeckMode; 2] = [WdeckMode::System, WdeckMode::Custom];
const STEAM_PROXY_MODES: [SteamMode; 3] = [SteamMode::Direct, SteamMode::Wdeck, SteamMode::Custom];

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
}

impl QuickControl {
    pub(super) const ALL: [Self; 8] = [
        Self::Wifi,
        Self::Bluetooth,
        Self::Quiet,
        Self::Mute,
        Self::Light,
        Self::Reduced,
        Self::Keyboard,
        Self::AutoKeyboard,
    ];

    pub(super) fn definition(self) -> (&'static str, &'static str, &'static str, &'static str) {
        match self {
            Self::Wifi => ("quick.wifi", "Wi-Fi", "wifi", "wifi"),
            Self::Bluetooth => ("quick.bluetooth", "蓝牙", "bluetooth", "bluetooth"),
            Self::Quiet => ("quiet", "免打扰", "bell", ""),
            Self::Mute => ("quick.mute", "静音", "volume", "audio"),
            Self::Light => ("quick.light", "浅色模式", "palette", ""),
            Self::Keyboard => ("quick.keyboard", "触摸键盘", "keyboard", ""),
            Self::AutoKeyboard => ("quick.auto_keyboard", "自动弹出键盘", "edit", ""),
            Self::Reduced => ("reduced", "减少动态效果", "quick", ""),
        }
    }

    pub(super) fn for_key(key: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|control| control.definition().0 == key)
    }

    fn radio(self) -> bool {
        matches!(self, Self::Wifi | Self::Bluetooth)
    }
}

fn proxy_address_field(key: &str, section: &str, endpoint: Option<&Endpoint>) -> Field {
    Field::new(key, "自定义地址")
        .section(section)
        .note("填写 http://主机:端口，保存后启用自定义代理。")
        .value(endpoint.map_or("", Endpoint::url))
        .edit(Endpoint::MAX_LENGTH)
}

impl Controls {
    fn request_exit(
        &mut self,
        role: Role,
        action: SystemAction,
        submit: impl FnOnce(Work) -> bool,
    ) -> bool {
        if self.leaving.is_some() || !submit(Work::System(action)) {
            return false;
        }
        self.leaving = Some(role);
        true
    }
}

fn power_label(key: &str) -> &'static str {
    match key {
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
        let b = |v: Option<bool>| match v {
            Some(true) => "已开启",
            Some(false) => "已关闭",
            None => "未连接",
        };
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
                            .unwrap_or(b(self.status.wifi)),
                    ),
                    Field::new("bluetooth", "蓝牙")
                        .glyph("bluetooth")
                        .value(b(self.status.bluetooth)),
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
                        if self.startup_supported() {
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
    pub(super) fn proxy_page(&self) -> Page {
        let page = Page::new("proxy", "网络代理");
        let Ok(settings) = ProxySettings::load() else {
            return page.note("无法读取代理配置").fields([Field::new(
                "proxy_reset",
                "恢复默认代理设置",
            )
            .action()]);
        };
        let system = SystemProxy::current();
        let system_address = match system.endpoint() {
            Ok(Some(endpoint)) => endpoint.url(),
            Ok(None) => "未设置",
            Err(_) => "格式不受支持",
        };
        let mut page = page.note("VNDB 的新请求立即应用设置。Steam 需完全退出后重新打开。");
        let mut environment = Field::new("proxy_env", "当前会话的 HTTPS 代理")
            .value(system_address)
            .readonly();
        if system.bypasses_all() {
            environment = environment.note("会话环境配置了 NO_PROXY=*，跟随系统时绕过所有地址。");
        }
        page.push(environment);
        if let Ok(wdeck) = settings.wdeck() {
            let index = match wdeck.mode {
                WdeckMode::Direct => 0,
                WdeckMode::System => 1,
                WdeckMode::Custom => 2,
            };
            page.push(
                Field::new("wdeck_proxy_mode", "wDeck 代理")
                    .section("wDeck")
                    .note("用于 VNDB 查询和图片。跟随系统时，没有环境代理就直连。")
                    .choice(["直连", "跟随系统", "自定义"], index),
            );
            page.push(proxy_address_field(
                "wdeck_proxy_address",
                "wDeck",
                wdeck.endpoint.as_ref(),
            ));
        } else {
            page.push(
                Field::new("wdeck_proxy_reset", "恢复 wDeck 代理默认设置")
                    .section("wDeck")
                    .note("wDeck 的代理配置无效")
                    .action(),
            );
        }
        if let Ok(steam) = settings.steam() {
            let index = match steam.mode {
                SteamMode::Inherit => 0,
                SteamMode::Direct => 1,
                SteamMode::Wdeck => 2,
                SteamMode::Custom => 3,
            };
            page.push(
                Field::new("steam_proxy_mode", "Steam 代理")
                    .section("Steam")
                    .note("适用于由 wDeck 启动的 Steam。Steam 更新仍依赖系统 DNS。")
                    .choice(["继承会话环境", "直连", "跟随 wDeck", "自定义"], index),
            );
            page.push(proxy_address_field(
                "steam_proxy_address",
                "Steam",
                steam.endpoint.as_ref(),
            ));
        } else {
            page.push(
                Field::new("steam_proxy_reset", "恢复 Steam 代理默认设置")
                    .section("Steam")
                    .note("Steam 的代理配置无效")
                    .action(),
            );
        }
        page
    }

    fn proxy_field(&mut self, role: Role, key: &str, value: &str) -> Result<()> {
        let mut settings = if key == "proxy_reset" {
            ProxySettings::default()
        } else {
            let Ok(settings) = ProxySettings::load() else {
                return self.render_page(role);
            };
            settings
        };
        let update = match key {
            "proxy_reset" => Ok(()),
            "wdeck_proxy_reset" => settings.set_wdeck(Selection::default()),
            "steam_proxy_reset" => settings.set_steam(Selection::default()),
            "wdeck_proxy_mode" => {
                let Ok(mut wdeck) = settings.wdeck() else {
                    return self.render_page(role);
                };
                wdeck.mode = selected(&WDECK_PROXY_MODES, value)?.unwrap_or_default();
                if wdeck.mode == WdeckMode::Custom && wdeck.endpoint.is_none() {
                    self.inform("请先填写 wDeck 的自定义地址");
                    return self.render_page(role);
                }
                settings.set_wdeck(wdeck)
            }
            "steam_proxy_mode" => {
                let Ok(mut steam) = settings.steam() else {
                    return self.render_page(role);
                };
                steam.mode = selected(&STEAM_PROXY_MODES, value)?.unwrap_or_default();
                if steam.mode == SteamMode::Custom && steam.endpoint.is_none() {
                    self.inform("请先填写 Steam 的自定义地址");
                    return self.render_page(role);
                }
                settings.set_steam(steam)
            }
            "wdeck_proxy_address" | "steam_proxy_address" => {
                let Ok(endpoint) = value.parse() else {
                    self.inform("请输入无需认证的 HTTP 代理地址，例如 http://127.0.0.1:7890");
                    return self.render_page(role);
                };
                if key == "wdeck_proxy_address" {
                    settings.set_wdeck(Selection {
                        mode: WdeckMode::Custom,
                        endpoint: Some(endpoint),
                    })
                } else {
                    settings.set_steam(Selection {
                        mode: SteamMode::Custom,
                        endpoint: Some(endpoint),
                    })
                }
            }
            _ => return Ok(()),
        };
        if update.and_then(|_| settings.save()).is_err() {
            self.inform("无法保存代理配置");
        }
        self.render_page(role)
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
    pub(crate) fn busy(&self) -> bool {
        self.control.startup.writing()
            || !self.tasks.groups.is_empty()
            || !self.pending_backups.is_empty()
            || self.monitor.install_pending
            || !self.pending_launch.is_empty()
            || self.workflow.busy()
            || self.archives.busy()
    }
    pub(super) fn power_page(&self) -> Page {
        let mut p = Page::new("power", "电源选项").style(Style::Dialog);
        if self.managed {
            for k in ["sleep", "return", "desktop", "restart", "off"] {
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

    pub(super) fn confirm_page(&self, key: &str) -> Page {
        let blocked = self.busy() && key != "sleep";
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
            p.push(self.quick_card(control));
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

    fn quick_card(&self, control: QuickControl) -> Field {
        let s = &self.control.snapshot;
        let (key, label, glyph, details) = control.definition();
        let (actual, can_write) = match control {
            QuickControl::Wifi => (s.wifi, self.managed && s.wifi_switch),
            QuickControl::Bluetooth => (s.bluetooth, self.managed && s.bluetooth_switch.is_some()),
            QuickControl::Mute => (
                s.output_volume.as_ref().map(|r| r.level.muted),
                self.managed,
            ),
            QuickControl::Quiet => (Some(self.theme.quiet), true),
            QuickControl::Light => (Some(self.theme.light), true),
            QuickControl::Keyboard => {
                return Field::new(key, label)
                    .glyph(glyph)
                    .span(1)
                    .value("打开")
                    .unavailable_if(self.focus.nested_sidebar(), "请先切换到应用")
            }
            QuickControl::AutoKeyboard => (Some(self.control.keyboard.auto), true),
            QuickControl::Reduced => (Some(self.theme.reduced), true),
        };
        let pending = self.pages.quick_toggles.get(&control);
        let confirmed = pending.map(|(_, old)| *old).or(actual);
        let state = confirmed.map_or("设备详情", |on| if on { "已开启" } else { "已关闭" });
        let field = Field::new(key, label).glyph(glyph).details(details).span(1);
        if let Some(on) = confirmed.filter(|_| can_write || pending.is_some()) {
            field
                .toggle(on)
                .value(state)
                .unavailable_if(pending.is_some(), "正在应用…")
        } else {
            field.value(state)
        }
    }

    pub(super) fn quick_device_page(&self) -> Page {
        let mut p = Page::new("adjustments", "设备调整");
        p.push(Field::new("audio", "声音与输出设备").glyph("volume"));
        p.push(Field::new("display", "屏幕设置").glyph("sun"));
        if !self.control.capabilities.profiles.is_empty() {
            p.push(self.profile_field(self.control.default_profile));
        }
        p
    }

    fn quick_action(&mut self, role: Role, control: QuickControl, value: &str) -> Result<()> {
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
            let details = control.definition().3;
            if !details.is_empty() {
                return self.push(role, View::Device(details.into()));
            }
        } else if control.radio() && value == "false" {
            let adapter = self.control.snapshot.bluetooth_switch.clone();
            return self.push(role, View::QuickDisconnect { control, adapter });
        } else {
            return self.request_quick_toggle(role, control, value == "true");
        }
        Ok(())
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
            scope,
        }) {
            self.pages.quick_toggles.insert(control, (ticket, actual));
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
        let Some(control) = self
            .pages
            .quick_toggles
            .iter()
            .find_map(|(control, (id, _))| (*id == ticket).then_some(*control))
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
            }
            Err(error) => self.inform(format!("{}未调整，{error}", control.definition().1)),
        }
        self.update_quick()
    }
    pub(super) fn playing_page(&self) -> Page {
        let task = self.owner_task();
        let owner = task.as_deref().and_then(|id| self.tasks.install(id));
        let g = owner.and_then(|id| self.game(id).ok());
        let mut p = Page::new("game", "当前游戏");
        if let Some(record) = &g {
            p.note = record.install.name.clone();
        }
        let label = if self.focus.base().is_some_and(|base| base.role.is_none()) {
            "返回窗口后的按键布局"
        } else {
            "外部窗口默认布局"
        };
        let mut layout = Field::new("layout", label).glyph("gamepad");
        if let Ok(summary) = self.layouts.summary(&self.db, owner) {
            layout = layout.value(summary.name).note(summary.detail);
        }
        p.push(layout);
        if let Some(r) = g {
            if !self.control.capabilities.profiles.is_empty() {
                p.push(self.profile_field(r.options.performance.profile));
            }
            if !self.control.capabilities.frame_limits.is_empty() {
                p.push(self.fps_field(r.options.performance.frame_limit));
            }
            p.push(Field::new("settings", "游戏设置"));
        } else {
            p.push(Field::new("tips", "游戏启动后可单独调整性能").readonly());
        }
        p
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
            (View::QuickLayout, _) => return self.quick_layout_field(r, None, key, &value),
            (View::QuickLayoutCard(control), _) => {
                return self.quick_layout_field(r, Some(*control), key, &value)
            }
            (View::System(_), "proxy") => return self.push(r, View::Proxy),
            (View::System(_), "idle") => {
                self.read_startup();
                return self.push(r, View::Idle);
            }
            (View::System(_), "sensitivity") => return self.push(r, View::Sensitivity),
            (View::System(_), "layouts") => return self.push(r, View::Layout(None)),
            (View::Idle, _) => return self.idle_field(r, key, &value),
            (View::Proxy, _) => return self.proxy_field(r, key, &value),
            (_, "wifi" | "bluetooth" | "audio" | "display") => {
                return self.push(r, View::Device(key.into()))
            }
            (_, "battery") => return self.push(r, View::Device("power".into())),
            (_, "theme") => return self.push(r, View::Theme),
            (_, "storage") => return self.push(r, View::Storage),
            (_, "hidden") => return self.push(r, View::Hidden),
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
                self.apply_theme(theme)?;
            }
            (View::Storage, "root") => {
                self.pages.root_picker = true;
                self.pending_files =
                    Some((Some(Pick::Root), db::library_root(&self.db, &self.paths)?));
                return self.go("files");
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
                self.game_action(&k[7..], GameAction::Restore)?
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
                } else if self.pages.view(r) == Some(View::Shelf(ShelfTab::Controls)) {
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
            (View::Shelf(ShelfTab::Controls), key) => {
                if let Some(control) = QuickControl::for_key(key) {
                    return self.quick_action(r, control, &value);
                }
            }
            (View::Shelf(ShelfTab::Device), "profile") => {
                self.control.default_profile =
                    selected(&self.control.capabilities.profiles, &value)?;
                self.update_performance()?;
            }
            (View::Shelf(ShelfTab::Game), "layout") => {
                let owner = self
                    .owner_task()
                    .filter(|id| self.tasks.install(id).is_some());
                return self.push(r, View::Layout(owner));
            }
            (View::Shelf(ShelfTab::Game), "settings" | "fps" | "profile") => {
                if let Some(id) = self.owner_task() {
                    return self.game_field(r, &id, key, value);
                }
            }
            _ => return Ok(()),
        }
        self.render_page(r)
    }
    pub(crate) fn apply_theme(&mut self, theme: Theme) -> Result<()> {
        db::set(&self.db, "theme", &theme)?;
        self.theme = theme;
        self.ui.broadcast(Event::Theme(self.theme.clone()));
        self.send_input(Input::SetQuiet(self.theme.quiet))?;
        if self.theme.quiet {
            self.hide_toast()?;
        }
        Ok(())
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

    fn execute(&mut self, role: Role, key: &str) -> Result<()> {
        if self.control.leaving.is_some() {
            return Ok(());
        }
        if self.busy() && key != "sleep" {
            self.inform("请先结束正在运行的任务");
            return Ok(());
        }
        if (key == "exit" && !self.managed) || (key == "return" && self.managed) {
            self.done = true;
            return Ok(());
        }
        ensure!(self.managed, "no managed seat");
        if key == "sleep" {
            return self.sleep_request(false, true);
        }
        let Some(action) = SystemAction::parse(key) else {
            return Ok(());
        };
        if !self
            .control
            .request_exit(role, action, |work| self.workers.queue(work))
        {
            self.inform("系统正忙，请稍后重试");
            return Ok(());
        }
        self.present(
            role,
            View::Confirm(key.to_owned()),
            Page::new("leaving", power_label(key))
                .style(Style::Dialog)
                .fields([Field::new("waiting", "正在等待系统响应…").readonly()]),
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accepted_exit_excludes_further_actions_until_a_reply() {
        let mut ctrl = Controls::default();
        assert!(SystemAction::parse("sleep").is_none());
        assert!(SystemAction::parse("cancel").is_none());
        assert!(SystemAction::parse("/usr/bin/systemctl").is_none());
        assert!(!ctrl.request_exit(Role::Shell, SystemAction::Desktop, |_| false));
        assert!(ctrl.leaving.is_none());
        for (key, action, status) in [
            ("desktop", SystemAction::Desktop, 90),
            ("off", SystemAction::Shutdown, 91),
            ("restart", SystemAction::Restart, 92),
        ] {
            assert_eq!(SystemAction::parse(key), Some(action));
            assert_eq!(action.exit_code(), status);
            assert!(ctrl.request_exit(
                Role::Home,
                action,
                |w| matches!(w, Work::System(a) if a == action)
            ));
            assert!(!ctrl.request_exit(Role::Shell, action, |_| panic!("second exit was queued")));
            assert_eq!(ctrl.leaving.take(), Some(Role::Home));
        }
    }
}
