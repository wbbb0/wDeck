//! Read-only component summaries. Settings owns its controls and permission checks.
use super::*;
use crate::downloads::firefox::model::State as Browser;
use crate::updater::shortcut::State;

impl Core {
    pub(super) fn inspect_components(&mut self) {
        self.shortcut_task(None);
        self.read_startup();
        if self.updater.armada_supported() {
            self.updater.os_probe(Request::Local);
        }
    }

    pub(super) fn component_page(&self) -> Page {
        let mut page = Page::new("updates.components", "组件详情");
        let u = &self.updater;
        let status = u.frontend.status.as_ref();
        if u.armada_supported() {
            let problem = status
                .filter(|s| s.needs_system())
                .and_then(|s| s.preparation_note());
            page.note = problem.map_or_else(
                || "系统组件的安装与修复需要受信入口。".into(),
                |why| format!("{why}。当前没有受信安装入口，可稍后继续更新。"),
            );
            // Existing helper health and the trusted installer's inventory are distinct.
            page.push(row(
                "component.armada",
                "Armada 更新助手",
                match u.system.local.as_ref() {
                    Some(l) if l.helper => "可用",
                    Some(_) => "未检测到助手",
                    None if u.system.busy() => "正在读取",
                    None => "未能核实",
                },
            ));
            if let Some(entry) = self.control.fan.entry() {
                let value = if entry.disabled {
                    entry.unavailable.as_str()
                } else {
                    "已连接"
                };
                page.push(
                    Field::new("component.power", "电源与风扇助手")
                        .jump()
                        .value(value),
                );
            }
        }
        if self.shortcut_supported() {
            let state = u.shortcut;
            let label = match state {
                State::Installed => "已安装",
                State::Incomplete => "缺少文件",
                State::Absent => "未安装",
                State::Conflict => "保留现有文件",
                State::Unavailable => "未能核实",
                State::Reading => "正在检查",
                State::Writing => "正在处理",
            };
            let mut field = Field::new("component.plasma", "Plasma 桌面入口").value(label);
            if let Some(action) = state.action() {
                field = field
                    .action()
                    .note(action)
                    .unavailable_if(
                        !self.shortcut_current(),
                        "请先核实并进入已选择的 wDeck 版本",
                    )
                    .unavailable_if(u.frontend.busy(), "正在处理更新");
            } else {
                field = field.readonly();
                if state == State::Conflict {
                    field = field.note("路径、权限或文件内容与模板不符，请在桌面核对");
                }
            }
            page.push(field);
            page.push(
                Field::new("component.startup", "开机启动")
                    .jump()
                    .value(self.control.startup.summary()),
            );
        }
        if self.control.debug_dark.supported() {
            let dark = self.control.debug_dark.field(Field::new("", ""));
            page.push(
                Field::new("component.dark", "插电调试暗屏")
                    .jump()
                    .value(dark.value),
            );
        }
        let browser = self.browser_downloads.status();
        if browser.state != Browser::Disabled {
            let state = match browser.state {
                Browser::Connected => "已连接",
                Browser::Repair => "需要修复",
                Browser::Outdated => "扩展需要更新",
                _ if browser.busy => "正在检查",
                _ if self
                    .tasks
                    .desktop_runs
                    .contains_key("app:org.mozilla.firefox.desktop") =>
                {
                    "等待扩展连接"
                }
                _ if self.has_application("org.mozilla.firefox.desktop") => "浏览器未运行",
                _ => "未检测到浏览器",
            };
            let mut field = Field::new("component.firefox", "Firefox 下载助手")
                .jump()
                .value(state);
            if matches!(browser.state, Browser::Repair | Browser::Connected) {
                field = field.note(browser.reason);
            }
            page.push(field);
        }
        page.push(
            Field::new("component.steam", "Steam 客户端")
                .jump()
                .value(self.steam_summary()),
        );
        page.push(
            Field::new("component.proxy", "网络代理")
                .jump()
                .note("管理 Steam 客户端与更新代理"),
        );
        if self.shortcut_supported() {
            page.push(
                Field::new("component.check", "重新检查")
                    .confirm(Emphasis::Normal)
                    .off(u.shortcut.busy()),
            );
        }
        page
    }

    pub(super) fn shortcut_confirm(&self, state: State) -> Page {
        let Some(action) = state
            .action()
            .filter(|_| self.updater.shortcut == state && self.shortcut_supported())
        else {
            return Page::new("updates.shortcut", "入口状态已变化")
                .style(Style::Confirm)
                .fields([Field::new("cancel", "返回").cancel()]);
        };
        confirm(
            "添加缺少的 Plasma 桌面入口？",
            "将补齐当前用户的启动脚本和快捷方式。保留已有文件和开机设置。",
            action,
            false,
        )
    }

    pub(super) fn component_field(&mut self, key: &str) -> Result<()> {
        let target = match key {
            "component.plasma"
                if self.shortcut_supported() && self.updater.shortcut.action().is_some() =>
            {
                return self.push(
                    UPDATES,
                    View::Updates(Screen::Shortcut(self.updater.shortcut)),
                )
            }
            "component.check" if self.shortcut_supported() => {
                self.inspect_components();
                return self.render_page(UPDATES);
            }
            "component.steam" => return self.push(UPDATES, View::Updates(Screen::Steam)),
            "component.proxy" => View::Proxy,
            "component.startup" if self.startup_supported() => {
                View::CategoryTarget(SettingsCategory::Power, "startup.default")
            }
            "component.power" if self.control.fan.entry().is_some() => {
                View::CategoryTarget(SettingsCategory::Power, "fan.curve")
            }
            "component.dark" if self.control.debug_dark.supported() => View::CategoryTarget(
                SettingsCategory::Developer,
                crate::workers::debug_dark::SETTING,
            ),
            "component.firefox" if self.browser_downloads.status().state != Browser::Disabled => {
                View::Download(download::Screen::Browser)
            }
            _ => return Ok(()),
        };
        self.open_management(ManagementKind::Settings, None, Some(target))
    }
}
