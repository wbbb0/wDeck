//! Read-only component summaries. Settings owns its controls and permission checks.
use super::*;
use crate::updater::shortcut::State;

impl Core {
    pub(super) fn component_page(&self) -> Page {
        let mut page = Page::new("updates.components", "组件详情");
        let u = &self.updater;
        if u.armada_supported() {
            page.push(
                row(
                    "component.armada",
                    "Armada 系统更新服务",
                    match u.system.local.as_ref() {
                        Some(l) if l.helper.ready() => "可用",
                        Some(_) => "未检测到可用服务",
                        None if u.system.busy() => "正在读取",
                        None => "暂时无法确认",
                    },
                )
                .section("系统组件"),
            );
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
