//! The user unit is the source of truth. Serialize reads and writes with
//! system actions; a stale preferences row must never change the next boot.
use super::*;
use wdeck_protocol::SettingsCategory;
const POWER: pages::View = pages::View::System(SettingsCategory::Power);
use std::{path::Path, process::Command};

#[derive(Default)]
pub(super) struct Startup {
    enabled: Option<bool>,
    pending: Option<Request>,
}
#[derive(Clone, Copy)]
enum Request {
    Read,
    Set(bool),
}
pub(super) struct Readback {
    enabled: Option<bool>,
    failed: bool,
}

fn invoke(path: &Path, mode: &str) -> Option<Vec<u8>> {
    let result = Command::new("/usr/bin/timeout")
        .args(["-k", "2", "48", "/usr/bin/bash"])
        .arg(path)
        .arg(mode)
        .output()
        .ok()?;
    result.status.success().then_some(result.stdout)
}

pub(super) fn apply(path: &Path, target: Option<bool>, active: bool) -> Readback {
    let success = target.is_none_or(|enabled| {
        active && invoke(path, if enabled { "wdeck" } else { "steam" }).is_some()
    });
    let enabled = match invoke(path, "status").as_deref() {
        Some(b"steam\n") => Some(false),
        Some(b"wdeck\n") => Some(true),
        _ => None,
    };
    Readback {
        enabled,
        failed: !success || enabled.is_none(),
    }
}

impl Startup {
    pub(super) fn summary(&self) -> &'static str {
        match (self.pending, self.enabled) {
            (Some(Request::Read), _) => "正在读取",
            (Some(Request::Set(_)), _) => "正在保存",
            (None, Some(true)) => "进入 wDeck",
            (None, Some(false)) => "进入 Steam",
            (None, None) => "未能核实",
        }
    }
    pub(super) fn writing(&self) -> bool {
        matches!(self.pending, Some(Request::Set(_)))
    }
    pub(super) fn field(&self, switch_pending: bool) -> Field {
        let field =
            Field::new("startup.default", "开机进入 wDeck").toggle(self.enabled.unwrap_or(false));
        match (self.pending, self.enabled) {
            (Some(Request::Read), _) => field.unavailable_if(true, "正在读取…"),
            (Some(Request::Set(_)), _) => field.unavailable_if(true, "正在保存…"),
            (None, None) => field.unavailable_if(true, "无法确认启动配置，请重新进入此页"),
            (None, Some(false)) if switch_pending => {
                field.unavailable_if(true, "切换到已安装的 wDeck 版本后即可开启")
            }
            (None, Some(_)) => field.note("每次开机仅自动进入一次，退出或启动失败后返回 Steam。"),
        }
    }
}

impl Core {
    pub(super) fn startup_supported(&self) -> bool {
        self.managed && !enabled("WDECK_TRIAL") && self.updater.armada_supported()
    }
    pub(super) fn read_startup(&mut self) {
        if self.startup_supported() && self.control.startup.pending.is_none() {
            self.control.startup.enabled = None;
            if self.workers.queue(Work::Startup(None)) {
                self.control.startup.pending = Some(Request::Read);
            }
        }
    }
    pub(super) fn set_startup(&mut self, role: Role, value: &str) -> Result<()> {
        let enabled = value.parse::<bool>()?;
        let state = &self.control.startup;
        if !self.pages.settings_current(role, &POWER)
            || !self.startup_supported()
            || (enabled && self.frontend_pending().is_some())
            || state.pending.is_some()
            || state.enabled != Some(!enabled)
        {
            return Ok(());
        }
        if !self.admit_task() {
            self.inform("系统正忙，请稍后重试");
            return self.render_page(role);
        }
        if self.workers.queue(Work::Startup(Some(enabled))) {
            self.control.startup.pending = Some(Request::Set(enabled));
        } else {
            self.inform("系统正忙，稍后再试");
        }
        self.render_page(role)
    }
    pub(super) fn startup_done(&mut self, result: Readback) -> Result<()> {
        let state = &mut self.control.startup;
        state.enabled = result.enabled;
        if let Some(Request::Set(target)) = state.pending.take() {
            if result.failed || result.enabled != Some(target) {
                self.inform("未能确认启动设置，请检查系统更新和启动配置");
            }
        }
        self.refresh_startup_page()
    }
    pub(super) fn refresh_startup_page(&mut self) -> Result<()> {
        if self.pages.view(pages::SETTINGS) == Some(POWER) {
            self.render_page(pages::SETTINGS)?;
        }
        if self.pages.view_ref(pages::UPDATES)
            == Some(&pages::View::Updates(updater::Screen::Components))
        {
            self.render_page(pages::UPDATES)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_selected_release_can_enable_startup_but_either_can_disable_it() {
        let mut startup = Startup {
            enabled: Some(false),
            pending: None,
        };
        assert!(startup.field(true).disabled);
        assert!(!startup.field(false).disabled);
        startup.enabled = Some(true);
        assert!(!startup.field(true).disabled);
        startup.pending = Some(Request::Set(false));
        assert!(startup.field(true).disabled);
    }
}
