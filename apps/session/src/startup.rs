//! The user unit is the source of truth. Serialize reads and writes with
//! system actions; a stale preferences row must never change the next boot.
use super::*;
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
    pub(super) fn writing(&self) -> bool {
        matches!(self.pending, Some(Request::Set(_)))
    }
    pub(super) fn field(&self) -> Field {
        let field = Field::new("startup.default", "开机进入 wDeck")
            .section("启动")
            .toggle(self.enabled.unwrap_or(false));
        match (self.pending, self.enabled) {
            (Some(Request::Read), _) => field.unavailable_if(true, "正在读取…"),
            (Some(Request::Set(_)), _) => field.unavailable_if(true, "正在保存…"),
            (None, None) => field.unavailable_if(true, "无法确认启动配置，请重新进入此页"),
            (None, Some(_)) => field.note("每次开机仅自动进入一次，退出或启动失败后返回 Steam。"),
        }
    }
}

impl Core {
    pub(super) fn startup_supported(&self) -> bool {
        self.managed && !enabled("WDECK_TRIAL") && wdeck_device::has_bottom_panel()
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
        if !self.pages.settings_current(role, &pages::View::Idle)
            || !self.startup_supported()
            || state.pending.is_some()
            || state.enabled != Some(!enabled)
            || self.control.leaving.is_some()
        {
            return Ok(());
        }
        if self.updater.frontend.writing() {
            self.inform("请等待 wDeck 更新准备完成");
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
        if self.pages.view(pages::SETTINGS) == Some(pages::View::Idle) {
            self.render_page(pages::SETTINGS)?;
        }
        Ok(())
    }
}
