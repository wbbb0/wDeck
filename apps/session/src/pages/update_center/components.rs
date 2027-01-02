//! Service guidance is read-only. The desktop kit owns authorization and writes.
use super::*;
use crate::updater::frontend::{ServiceAdvice, Status};
use crate::updater::shortcut::State;

fn maintenance_label(action: ServiceAdvice) -> &'static str {
    match action {
        ServiceAdvice::Setup => "完成设置",
        ServiceAdvice::Repair => "修复系统组件",
        ServiceAdvice::Update => "更新系统组件",
        ServiceAdvice::Review => "核对系统组件",
    }
}

impl Core {
    fn maintenance(&self) -> Option<(&Status, ServiceAdvice)> {
        let u = &self.updater;
        let status = u.frontend.status.as_ref()?;
        if !u.armada_supported()
            || self.frontend_pending().is_some()
            || status.active.as_ref() != Some(&status.selected)
        {
            return None;
        }
        let groups = status
            .maintenance
            .as_ref()
            .map(|m| [m.armada_update, m.power])
            .unwrap_or_default();
        let action = [
            ServiceAdvice::Setup,
            ServiceAdvice::Repair,
            ServiceAdvice::Update,
            ServiceAdvice::Review,
        ]
        .into_iter()
        .find(|action| groups.contains(&Some(*action)))
        .or_else(|| status.needs_system().then_some(ServiceAdvice::Review))?;
        Some((status, action))
    }

    pub(super) fn maintenance_label(&self) -> Option<&'static str> {
        self.maintenance()
            .map(|(_, action)| maintenance_label(action))
    }

    pub(super) fn maintenance_page(&self) -> Page {
        let Some((status, action)) = self.maintenance() else {
            return Page::new("updates.maintenance", "系统组件")
                .note("组件状态已变化，请返回刷新。")
                .fields([Field::new("cancel", "返回").cancel()]);
        };
        let mut page = Page::new("updates.maintenance", maintenance_label(action));
        if let Some(plan) = &status.maintenance {
            for (key, name, advice) in [
                (
                    "maintenance.armada",
                    "Armada 系统更新服务",
                    plan.armada_update,
                ),
                ("maintenance.power", "电源与散热服务", plan.power),
            ] {
                let value = match advice {
                    Some(ServiceAdvice::Setup) => "待配置",
                    Some(ServiceAdvice::Update) => "有更新",
                    Some(ServiceAdvice::Repair) => "需修复",
                    Some(ServiceAdvice::Review) => "待核实",
                    None => continue,
                };
                page.push(row(key, name, value));
            }
        }
        let target = status.prepared.as_ref().unwrap_or(&status.selected);
        let found = status.maintenance.as_ref().is_some_and(|m| m.desktop_kit);
        page.push(
            row("maintenance.kit", "wDeck 安装与恢复", target)
                .section("在独立 Plasma 桌面继续")
                .note(if found {
                    "已找到对应入口，请先独立核验工具来源"
                } else {
                    "请取得并独立核验对应版本的工具，保留原发行文件"
                }),
        );
        page.push(
            row("maintenance.desktop", "打开工具，选择「完成设置」", "").note(
                if self.update_desktop_available() {
                    "先在电源菜单选择「进入桌面」"
                } else {
                    "请在退出 wDeck 后使用同一账户"
                },
            ),
        );
        page.push(if action == ServiceAdvice::Review {
            row("maintenance.review", "保留现有文件和登记", "")
                .note("如仍无法核实，请联系管理员检查服务和未完成的操作")
        } else {
            row("maintenance.approval", "核对变更，逐项授权", "")
                .note("完成后重新登录 wDeck，配置服务不会升级系统镜像")
        });
        page.push(Field::new("cancel", "稍后").cancel());
        page
    }

    pub(super) fn component_page(&self) -> Page {
        let mut page = Page::new("updates.components", "组件详情");
        let u = &self.updater;
        if u.armada_supported() {
            let mut service = armada::service(u);
            if let Some(label) = self.maintenance_label() {
                page.push(
                    Field::new("component.maintenance", label)
                        .section("系统组件")
                        .child()
                        .value("在桌面继续"),
                );
            } else {
                service = service.section("系统组件");
            }
            page.push(service);
            if let Some(status) = self.control.fan.service_status() {
                page.push(row("component.power", "电源与散热服务", status));
                if self
                    .control
                    .fan
                    .entry()
                    .is_some_and(|entry| !entry.disabled)
                {
                    page.push(Field::new("component.fan", "风扇曲线").jump());
                }
            }
        }
        if self.shortcut_supported() {
            let state = u.shortcut;
            let label = match state {
                State::Installed => "正常",
                State::Incomplete => "缺少文件",
                State::Absent => "未配置",
                State::Conflict => "保留现有文件",
                State::Unavailable => "暂时无法确认",
                State::Reading => "正在检查",
                State::Writing => "正在处理",
            };
            let mut field = Field::new("component.plasma", "Plasma 桌面入口")
                .section("应用集成")
                .value(label);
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
        }
        if self.startup_supported() {
            let mut startup = Field::new("component.startup", "开机启动")
                .jump()
                .value(self.control.startup.summary());
            if !self.shortcut_supported() {
                startup = startup.section("应用集成");
            }
            page.push(startup);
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
            "component.maintenance" if self.maintenance().is_some() => {
                return self.push(UPDATES, View::Updates(Screen::Maintenance));
            }
            "component.plasma"
                if self.shortcut_supported() && self.updater.shortcut.action().is_some() =>
            {
                return self.push(
                    UPDATES,
                    View::Updates(Screen::Shortcut(self.updater.shortcut)),
                )
            }
            "component.startup" if self.startup_supported() => {
                View::CategoryTarget(SettingsCategory::Power, "startup.default")
            }
            "component.fan"
                if self
                    .control
                    .fan
                    .entry()
                    .is_some_and(|entry| !entry.disabled) =>
            {
                View::CategoryTarget(SettingsCategory::Power, "fan.curve")
            }
            _ => return Ok(()),
        };
        self.open_management(ManagementKind::Settings, None, Some(target))
    }
}
