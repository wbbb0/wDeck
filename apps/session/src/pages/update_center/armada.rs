//! The deployment, service health and registration are independent observations.
use super::*;
use wdeck_device::armada::{Health, Registration};

pub(super) fn service(u: &updater::Center) -> Field {
    let service = u.armada_service;
    let status = match service.health {
        Health::Ready => "可用",
        Health::Absent => "未安装",
        Health::Incomplete => "组件不完整",
        Health::Unsupported => "系统依赖不满足",
        Health::Unknown if u.system.busy() => "正在读取",
        Health::Unknown => "暂时无法确认",
    };
    let field = row("component.armada", "Armada 系统更新服务", status);
    match service.registration {
        Registration::Enabled => field.note("已登记"),
        Registration::Absent => field.note("未登记"),
        Registration::Conflict => field.note("无法核实文件与登记状态"),
        Registration::Missing => field.note("缺少已登记的文件"),
        Registration::Recovering => field.note("正在恢复登记"),
        Registration::Unknown if service.health != Health::Unknown => {
            field.note("暂时无法核实登记")
        }
        Registration::Unknown => field,
    }
}

pub(super) fn reboot_note(local: &wdeck_device::armada::Local) -> String {
    let Some(version) = local.pending.as_ref().or(local.previous.as_ref()) else {
        return REBOOT_UNVERIFIED.into();
    };
    if local.rollback {
        format!("重启后回退到 {version}")
    } else {
        format!("重启后使用 {version}")
    }
}

impl Core {
    pub(super) fn update_desktop_available(&self) -> bool {
        let u = &self.updater;
        u.armada_service.desktop_available
            && u.writable
            && !u.unverified_deployment()
            && !u.armada_locked()
            && !u.system_busy()
            && self.managed
            && !wdeck_launcher::gamescope_x86()
            && !self.power_blocked("desktop")
    }

    pub(super) fn armada_summary(&self) -> &'static str {
        let u = &self.updater;
        if u.active() {
            return "处理中";
        }
        if u.unverified_deployment() {
            return "待核实";
        }
        if let Some(l) = &u.system.local {
            if l.rollback {
                return "待重启回退";
            }
            if l.pending.is_some() {
                return "等待重启";
            }
        }
        if u.system.checking() {
            return "检查中";
        }
        if !u.job_error.is_empty() {
            return "操作未完成";
        }
        if !u.system.error.is_empty() {
            return if u.system.local.is_none() {
                "无法读取"
            } else {
                "检查失败"
            };
        }
        match u.candidate() {
            Some(c) if c.available => "有更新",
            Some(_) => "已是最新版本",
            None if u.system.busy() => "正在读取",
            _ => "未检查",
        }
    }

    pub(super) fn armada_actions(&self, page: &mut Page, details: bool) {
        let u = &self.updater;
        if let Some(p) = u.system_progress() {
            page.push(progress("armada.progress", &p));
            return;
        }
        let Some(l) = &u.system.local else {
            return;
        };
        if l.pending.is_some() || l.rollback {
            page.push(
                Field::new("armada.reboot", "重启设备")
                    .action()
                    .primary()
                    .note(reboot_note(l))
                    .unavailable_if(!u.writable || u.system_busy(), "正在核对待重启的系统版本")
                    .unavailable_if(u.unverified_deployment(), REBOOT_UNVERIFIED),
            );
            return;
        }
        let Some(candidate) = u
            .candidate()
            .filter(|c| c.available && u.system.error.is_empty() && !u.system.key.is_empty())
        else {
            return;
        };
        let space = candidate.enough_space != Some(false);
        if !l.helper.ready() || !u.writable || u.armada_locked() {
            if details {
                let mut field = with_size(
                    row("armada.available", "可用版本", &candidate.version),
                    candidate.download_bytes,
                );
                if !space {
                    field = field.note("存储空间不足");
                } else if !l.helper.ready() && self.update_desktop_available() {
                    field = field.note("在电源菜单选择「进入桌面」，再打开 Armada Tools");
                }
                page.push(field);
            }
            return;
        }
        page.push(
            with_size(
                Field::new("install", "更新 Armada 系统")
                    .action()
                    .primary()
                    .value(&candidate.version),
                candidate.download_bytes,
            )
            .unavailable_if(u.system_busy(), "系统操作进行中")
            .unavailable_if(!space, "存储空间不足"),
        );
    }

    pub(super) fn armada_page(&self) -> Page {
        let u = &self.updater;
        let mut page = Page::new("updates.armada", "Armada 系统");
        if u.system_progress().is_none() {
            page.note = self.armada_summary().into();
        }
        page.error = if u.active() {
            String::new()
        } else if !u.job_error.is_empty() {
            u.job_error.clone()
        } else {
            u.system.error.clone()
        };
        if let Some(local) = &u.system.local {
            page.push(row("current", "当前版本", &local.current));
        }
        self.armada_actions(&mut page, true);
        page.push(service(u));
        page.push(check_button(u.active() || u.system.checking()));
        page.push(Field::new("armada.advanced", "通道与恢复").child());
        page
    }

    pub(super) fn armada_advanced(&self) -> Page {
        let u = &self.updater;
        let mut page = Page::new("updates.armada.advanced", "Armada 通道与恢复");
        if let Some(local) = &u.system.local {
            let writable = u.writable
                && local.helper.ready()
                && !u.armada_locked()
                && local.pending.is_none()
                && !local.rollback;
            let selected = local.channels.iter().position(|v| v == &local.channel);
            page.push(
                if let Some(index) =
                    selected.filter(|_| writable && !u.system_busy() && local.channels.len() > 1)
                {
                    Field::new("channel", "更新通道")
                        .choice(local.channels.iter().map(|v| channel(v)), index)
                } else {
                    row("channel", "更新通道", channel(&local.channel))
                },
            );
            if let Some(previous) = &local.previous {
                page.push(row("previous", "上一版本", previous));
                if writable && local.previous_checksum.is_some() {
                    page.push(
                        Field::new("rollback", "回退到上一版本")
                            .action()
                            .danger()
                            .off(u.system_busy()),
                    );
                }
            }
        }
        if !u.armada_service.ready() {
            page.push(service(u));
        }
        page.push(row("checked", "上次成功检查", when(u.last(true))));
        page
    }
}
