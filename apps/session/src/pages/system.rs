use super::*;
use crate::pages::game::selected;
use crate::workers::SystemAction;
use wdeck_proxy::{
    Endpoint, Selection, Settings as ProxySettings, SteamMode, SystemProxy, WdeckMode,
};

const WDECK_PROXY_MODES: [WdeckMode; 2] = [WdeckMode::System, WdeckMode::Custom];
const STEAM_PROXY_MODES: [SteamMode; 3] = [SteamMode::Direct, SteamMode::Wdeck, SteamMode::Custom];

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
    pub(super) fn system_page(&self) -> Result<Page> {
        let b = |v: Option<bool>| match v {
            Some(true) => "已开启",
            Some(false) => "已关闭",
            None => "未连接",
        };
        Ok(Page::new("system", "系统设置").fields([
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
            Field::new("proxy", "网络代理"),
            Field::new("audio", "声音").glyph("volume"),
            Field::new("display", "显示与亮度").glyph("sun"),
            Field::new("theme", "外观")
                .value(if self.theme.light { "浅色" } else { "深色" })
                .glyph("palette"),
            Field::new("storage", "游戏与存储").glyph("folder"),
            Field::new("battery", "电池与供电")
                .value(&self.status.battery)
                .glyph("power"),
            Field::new("idle", "电源与睡眠").glyph("power"),
            Field::new("quiet", "免打扰")
                .note("不弹出横幅，通知仍保留在侧边栏")
                .toggle(self.theme.quiet),
            Field::new("double", "双击 Home 切换应用")
                .toggle(db::preference(&self.db, "double_home")?.unwrap_or(true)),
            Field::new("notify", "系统通知")
                .value(if self.notices.owned() {
                    "已接管"
                } else {
                    "仅 wDeck 通知"
                })
                .readonly(),
            Field::new("power", "电源选项").glyph("power"),
        ]))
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
        !self.tasks.groups.is_empty()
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

        p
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
        let mut p = Page::new("quick", "快速控制").style(Style::Quick);
        let s = &self.control.snapshot;
        let state = |v: Option<bool>| match v {
            Some(true) => "开",
            Some(false) => "关",
            None => "—",
        };
        let vol = s
            .output_volume
            .as_ref()
            .zip(self.pages.scope(Role::Shell))
            .map_or(0, |(reading, scope)| {
                self.control.audio.displayed(reading, scope)
            });
        let light = self.control.brightness.displayed(s.main_backlight.as_ref());
        p.push(
            Field::new("volume", "音量")
                .glyph("volume")
                .range(0, 100, 5, vol as i32)
                .unavailable_if(!self.managed, "预览模式只读")
                .unavailable_if(s.output_volume.is_none(), "未找到当前声音输出"),
        );
        p.push(
            Field::new("brightness", "主屏亮度")
                .glyph("sun")
                .value(if light == 0 && s.main_backlight.is_some() {
                    "背光关闭"
                } else {
                    ""
                })
                .range(1, 100, 1, light.max(1) as i32)
                .unavailable_if(!self.managed, "预览模式只读")
                .unavailable_if(s.main_backlight.is_none(), "未检测到主屏背光")
                .unavailable_if(
                    s.main_backlight.as_ref().is_some_and(|v| v.write_blocked),
                    "背光由系统控制",
                ),
        );
        p.push(
            Field::new("wifi", "Wi-Fi")
                .glyph("wifi")
                .value(s.wifi_name.as_deref().unwrap_or(state(s.wifi))),
        );
        p.push(
            Field::new("bluetooth", "蓝牙")
                .glyph("bluetooth")
                .value(state(s.bluetooth)),
        );
        if !self.control.capabilities.profiles.is_empty() {
            p.push(self.profile_field(self.control.default_profile));
        }
        p.push(Field::new("quiet", "免打扰").toggle(self.theme.quiet));
        p.push(Field::new("display", "显示与亮度").glyph("sun"));
        p.push(Field::new("audio", "音频设备").glyph("volume"));
        p
    }
    pub(super) fn playing_page(&self) -> Page {
        let task = self.owner_task();
        let owner = task.as_deref().and_then(|id| self.tasks.install(id));
        let g = owner.and_then(|id| self.game(id).ok());
        let mut p = Page::new("game", g.as_ref().map_or("输入与性能", |r| &r.install.name))
            .style(Style::Quick);
        p.note = "侧栏使用系统导航。".into();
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
            (View::System, "proxy") => return self.push(r, View::Proxy),
            (View::System, "idle") => return self.push(r, View::Idle),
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
                || matches!(key, "quiet" | "light" | "dark" | "reduced") =>
            {
                match key {
                    "quiet" => self.theme.quiet = value == "true",
                    "reduced" => self.theme.reduced = value == "true",
                    "light" | "dark" => self.theme.light = key == "light",
                    _ => self.theme.accent = key[5..].parse::<u8>()?.min(7),
                }
                db::set(&self.db, "theme", &self.theme)?;
                self.ui.broadcast(Event::Theme(self.theme.clone()));
                self.send_input(Input::SetQuiet(self.theme.quiet))?;
                if self.theme.quiet {
                    self.hide_toast()?;
                }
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
            (View::Power, _) => return self.push(r, View::Confirm(key.into())),
            (View::Confirm(action), "yes") => return self.execute(r, action),
            (View::Shelf(0), "volume") => {
                return self.set_volume(r, false, value.parse()?);
            }
            (View::Shelf(0), "brightness") => {
                let level = value.parse::<u8>()?;
                let ticket = self.pages.next();
                if !self.control.brightness.request(ticket, level, |write| {
                    self.workers.queue(Work::Brightness(write))
                }) {
                    eprintln!("wDeck brightness source=quick ticket={ticket} target={level} result=queue-full");
                    self.inform("亮度调节繁忙，请稍后重试");
                }
                return self.update_quick();
            }
            (View::Shelf(0), "profile") => {
                self.control.default_profile =
                    selected(&self.control.capabilities.profiles, &value)?;
                self.update_performance()?;
            }
            (View::Shelf(1), "layout") => {
                let owner = self
                    .owner_task()
                    .filter(|id| self.tasks.install(id).is_some());
                return self.push(r, View::Layout(owner));
            }
            (View::Shelf(1), "settings" | "fps" | "profile") => {
                if let Some(id) = self.owner_task() {
                    return self.game_field(r, &id, key, value);
                }
            }
            _ => return Ok(()),
        }
        self.render_page(r)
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
