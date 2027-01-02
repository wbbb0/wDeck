//! Update center. Rows carry view-scoped requests, never executable paths.
use super::*;
use crate::updater::frontend::{Action as FrontendAction, SourceKind};
use crate::updater::{Destination, Progress, Proposal, Reboot, Schedule, Screen};
use wdeck_device::armada::Action;
use wdeck_launcher::steam_update::Phase;
mod components;

const UPDATE_BUSY: &str = "请退出游戏和 Steam，并等待其他任务完成";
const REBOOT_UNVERIFIED: &str = "待重启的系统版本尚未核实";

// The warning is the only external component destination. Ordinary visits
// and refreshes retain the cursor managed by the client.
pub(super) fn landing_cursor(screen: &Screen, movement: SettingsMove) -> Option<&'static str> {
    (*screen == Screen::Components && movement == SettingsMove::Open).then_some("component.plasma")
}

fn channel(value: &str) -> &str {
    match value {
        "beta" => "Beta",
        "stable" => "Stable",
        "preview" => "Preview",
        _ => value,
    }
}
fn amount(bytes: u64) -> String {
    if bytes >= 1 << 30 {
        format!("{:.2} GiB", bytes as f64 / 1073741824.)
    } else {
        format!("{} MiB", bytes.div_ceil(1 << 20))
    }
}
fn bytes(n: u64) -> String {
    match n {
        0..1024 => format!("{n} B"),
        1024..1048576 => format!("{:.1} KiB", n as f64 / 1024.),
        _ => format!("{:.1} MiB", n as f64 / 1048576.),
    }
}

fn version(key: &str, label: &str, tag: &str) -> Field {
    let field = row(key, label, tag);
    if let Some((serial, commit)) = tag.strip_prefix("wd-").and_then(|s| s.split_once('-')) {
        if !serial.is_empty()
            && serial.bytes().all(|c| c.is_ascii_digit())
            && commit.len() == 12
            && commit.bytes().all(|c| c.is_ascii_hexdigit())
        {
            return field.note(format!("提交 {commit}"));
        }
    }
    field
}
fn progress(key: &str, p: &Progress) -> Field {
    let (done, total) = p.units.unwrap_or_default();
    let mut field = Field::new(key, &p.label);
    field.control = Control::Progress { done, total };
    if total > 0 {
        field.value = format!("{}%", u128::from(done) * 100 / u128::from(total));
    }
    field
}

fn with_size(field: Field, size: Option<u64>) -> Field {
    match size {
        Some(0) => field.note("已缓存"),
        Some(bytes) => field.note(format!("下载 {}", amount(bytes))),
        None => field,
    }
}

pub(crate) fn when(time: Option<i64>) -> String {
    let Some(at) = time else {
        return "未检查".into();
    };
    let stamp = at / 1000;
    // SAFETY: localtime_r writes to a separate tm, never a shared buffer.
    unsafe {
        let mut t = std::mem::zeroed();
        if libc::localtime_r(&stamp, &mut t).is_null() {
            return "未检查".into();
        }
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}",
            t.tm_year + 1900,
            t.tm_mon + 1,
            t.tm_mday,
            t.tm_hour,
            t.tm_min
        )
    }
}
fn check_button(disabled: bool) -> Field {
    Field::new("online", "检查更新")
        .confirm(Emphasis::Primary)
        .off(disabled)
}
fn row(key: &str, label: &str, value: impl Into<String>) -> Field {
    Field::new(key, label).value(value).readonly()
}
fn confirm(title: &str, note: impl Into<String>, label: &str, danger: bool) -> Page {
    Page::new("updates.confirm", title).note(note).confirmation(
        Field::new("cancel", "取消"),
        Field::new("yes", label),
        if danger {
            Emphasis::Danger
        } else {
            Emphasis::Primary
        },
    )
}
fn prompt(p: &Proposal) -> Page {
    match &p.action {
        Action::Install(c) => confirm(
            "下载并安装系统更新？",
            format!(
                "{} → {}。请保持接电，可稍后重启。若与 wDeck 不兼容，将返回原版 Steam。",
                p.local.current, c.version
            ),
            "下载并安装",
            false,
        ),
        Action::Rollback => confirm(
            "回退 Armada 系统？",
            format!(
                "重启后使用 {}。系统设置可能改变，引导固件可能保留当前版本。",
                p.local.previous.as_deref().unwrap_or("上一版本")
            ),
            "回退",
            true,
        ),
        Action::Channel(c) => confirm(
            "切换系统更新通道？",
            format!("切换至 {} 后将重新检查更新。", channel(c)),
            "切换",
            false,
        ),
    }
}
impl Core {
    /// Resolve the request only once the singleton owns its new focus epoch.
    /// A link may replace a previous link, never the user's ordinary path or
    /// a pending confirmation. No navigation action owns the underlying job.
    pub(super) fn enter_updates(&mut self, target: Destination) -> Result<()> {
        let current = self.pages.view(UPDATES);
        let target = match target {
            Destination::Runner {
                install, position, ..
            } if !self.games.iter().any(|game| {
                game.install.id == install
                    && !game.hidden
                    && game.install.position_version == position
                    && self.runner_readiness(game).is_some()
            }) =>
            {
                self.inform("游戏资料已变化，请重新选择");
                self.management.decline_destination(UPDATES);
                Destination::Resume
            }
            Destination::Components if !self.shortcut_supported() => {
                self.management.decline_destination(UPDATES);
                self.inform("桌面入口已不可用");
                Destination::Resume
            }
            _ if !self.updater.current_target(target) => {
                self.inform("该更新任务已结束");
                self.management.decline_destination(UPDATES);
                Destination::Resume
            }
            _ => target,
        };
        if let (Some(View::Updates(screen)), Destination::Resume) = (&current, target) {
            self.probe_updates(screen);
        }
        if current.is_some() && target == Destination::Resume {
            return self.render_page(UPDATES);
        }
        if matches!(
            current,
            Some(View::Updates(
                Screen::Confirm(_)
                    | Screen::RestartSteam
                    | Screen::Reboot(_)
                    | Screen::SwitchCore
                    | Screen::PrepareFrontend(_)
                    | Screen::Shortcut(_)
                    | Screen::BananaInstall(_)
                    | Screen::BananaPrepare(_)
            ))
        ) {
            self.inform("请先完成当前更新确认");
            self.management.decline_destination(UPDATES);
            return self.render_page(UPDATES);
        }
        let screen = match target {
            Destination::Resume => Screen::Hub,
            Destination::Armada | Destination::Work(_) => Screen::Armada,
            Destination::Steam => Screen::Steam,
            Destination::Frontend => Screen::Frontend,
            Destination::Components => Screen::Components,
            Destination::Banana => {
                if matches!(current, Some(View::Updates(Screen::Banana(..)))) {
                    return self.render_page(UPDATES);
                }
                Screen::Banana(None, uuid::Uuid::new_v4())
            }
            Destination::Runner { install, .. } => {
                Screen::Banana(Some(install), uuid::Uuid::new_v4())
            }
        };
        if screen == Screen::Frontend
            && self.frontend_pending().is_some()
            && !self.frontend_relogin_required()
        {
            self.schedule_switch_link();
        }
        if target != Destination::Components && current == Some(View::Updates(screen.clone())) {
            self.probe_updates(&screen);
            return self.render_page(UPDATES);
        }
        if screen != Screen::Hub && current.is_none() {
            self.probe_updates(&Screen::Hub);
        }
        self.open_tool_step(UPDATES, View::Updates(screen.clone()))?;
        if let (
            Destination::Runner {
                install,
                readiness: RunnerReadiness::Prepare,
                play,
                ..
            },
            Screen::Banana(_, view),
        ) = (target, screen)
        {
            if let Ok(game) = self.game(&install.to_string()) {
                if game.available {
                    self.confirm_banana(&game, view, play)?;
                }
            }
        }
        Ok(())
    }

    fn armada_summary(&self) -> String {
        let u = &self.updater;
        if u.active() {
            return "处理中".into();
        }
        if let Some(l) = &u.system.local {
            if l.rollback {
                return "待重启回退".into();
            }
            if l.pending.is_some() {
                return "等待重启".into();
            }
        }
        if u.system.checking() {
            return "检查中".into();
        }
        if u.system.local.is_none() && !u.system.error.is_empty() {
            return "无法读取".into();
        }
        if !u.system.error.is_empty() {
            return "检查失败".into();
        }
        if !u.job_error.is_empty() {
            return "操作未完成".into();
        }
        match u.candidate() {
            Some(c) if c.available => "有更新",
            Some(_) => "已是最新版本",
            None if u.system.busy() => "读取中",
            _ => "未检查",
        }
        .into()
    }
    fn steam_summary(&self) -> String {
        let u = &self.updater;
        if u.steam_progress().is_some() {
            return "处理中".into();
        }
        match u.phase {
            Some(Phase::Pending) => return "等待重启 Steam".into(),
            Some(Phase::Failed) => return "客户端更新失败".into(),
            _ => {}
        }
        if u.client.checking() {
            return "检查中".into();
        }
        if u.client.local.is_none() && !u.client.error.is_empty() {
            return "无法读取".into();
        }
        if !u.client.error.is_empty() {
            return "检查失败".into();
        }
        match (&u.client.local, u.latest()) {
            (Some(l), Some(v)) if v > l.version => "有更新",
            (Some(l), Some(v)) if v == l.version => "已是最新版本",
            (Some(_), Some(_)) => "版本不同",
            _ if u.client.busy() => "读取中",
            _ if u.phase == Some(Phase::Ready) => "客户端已就绪",
            _ => "未检查",
        }
        .into()
    }
    fn hub(&self) -> Page {
        let u = &self.updater;
        let checking = self.update_checking();
        let mut page = Page::new("updates", "更新中心");
        page.push(
            Field::new("online", "检查更新")
                .action()
                .primary()
                .off(checking)
                .value(if checking { "正在检查…" } else { "" }),
        );
        let f = &u.frontend;
        let status = if f.checking() {
            "检查中"
        } else if f.busy() {
            "处理中"
        } else if self.frontend_pending().is_some() {
            "待生效"
        } else if f.status.as_ref().is_some_and(|s| s.prepared.is_some()) {
            if f.offer(false).is_some() {
                "可继续"
            } else {
                "待处理"
            }
        } else if f.offer(false).is_some() {
            "有更新"
        } else if f.running().is_none() {
            "当前会话不可更新"
        } else if f.message.is_empty() {
            "未检查"
        } else {
            &f.message
        };
        let mut frontend = Field::new("version.wdeck", "wDeck")
            .child()
            .section("系统与应用")
            .value(status);
        if let Some(reason) = f
            .status
            .as_ref()
            .filter(|s| s.needs_system() && !f.busy())
            .and_then(|s| s.preparation_note())
        {
            frontend = frontend.note(reason);
        }
        page.push(frontend);
        self.frontend_actions(&mut page, Screen::Hub);
        if u.armada_supported() {
            page.push(
                Field::new("armada", "Armada 系统")
                    .child()
                    .value(self.armada_summary())
                    .note(u.system.local.as_ref().map_or("", |l| l.current.as_str())),
            );
            self.armada_actions(&mut page);
        }
        page.push(
            Field::new("client", "Steam 客户端")
                .child()
                .glyph("steam")
                .value(self.steam_summary()),
        );
        self.steam_actions(&mut page, false);
        let b = &u.banana;
        if b.supported() {
            let status = if b.checking() {
                "检查中"
            } else if b.busy() {
                "处理中"
            } else if b.damaged {
                "需要重新安装"
            } else if b.offer(false).is_some() {
                if b.current().is_some() {
                    "有更新"
                } else {
                    "可安装"
                }
            } else if b.message.is_empty() {
                "未检查"
            } else {
                &b.message
            };
            page.push(
                Field::new("updates.banana", "Banana Native")
                    .child()
                    .section("运行器")
                    .value(status)
                    .note(b.current().map_or("", |v| v.tag.as_str())),
            );
            self.banana_actions(&mut page);
        }
        if u.armada_supported() {
            let mut field = Field::new("updates.components", "组件详情")
                .child()
                .section("管理");
            if self.shortcut_supported()
                && u.shortcut == crate::updater::shortcut::State::Incomplete
            {
                field = field.value("桌面入口不完整");
            }
            page.push(field);
        }
        page.push(Field::new("advanced", "高级选项").child());
        // Quick actions stay by their source. Only Check is primary on the hub.
        for field in page.fields.iter_mut().skip(1) {
            field.primary = false;
        }
        page
    }

    fn armada_actions(&self, page: &mut Page) {
        let u = &self.updater;
        if let Some(p) = u.system_progress() {
            page.push(progress("armada.progress", &p));
            return;
        }
        let Some(l) = &u.system.local else {
            return;
        };
        if l.pending.is_some() || l.rollback {
            let pending = l.pending.as_ref().or(l.previous.as_ref());
            page.push(
                Field::new("armada.reboot", "重启设备")
                    .action()
                    .primary()
                    .note(
                        pending
                            .map_or_else(|| "重启后生效".to_owned(), |v| format!("重启后使用 {v}")),
                    )
                    .unavailable_if(!u.writable || u.system_busy(), "正在核对待重启的系统版本")
                    .unavailable_if(u.unverified_deployment(), REBOOT_UNVERIFIED),
            );
        } else if let Some(candidate) = u.candidate().filter(|c| c.available) {
            page.push(
                with_size(
                    Field::new("install", "更新 Armada 系统")
                        .action()
                        .primary()
                        .value(&candidate.version),
                    candidate.download_bytes,
                )
                .unavailable_if(!u.writable || !l.helper, "请使用 Armada 原厂工具安装")
                .unavailable_if(u.system_busy() || u.system.key.is_empty(), "系统操作进行中")
                .unavailable_if(!u.system.error.is_empty(), "请重新检查有效的更新")
                .unavailable_if(candidate.enough_space == Some(false), "存储空间不足"),
            );
        }
    }

    fn armada_page(&self) -> Page {
        let u = &self.updater;
        let mut page = Page::new("updates.armada", "Armada 系统");
        if u.system_progress().is_none() {
            page.note = self.armada_summary();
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
        self.armada_actions(&mut page);
        page.push(check_button(u.active() || u.system.checking()));
        page.push(Field::new("armada.advanced", "通道与恢复").child());
        page
    }

    fn armada_advanced(&self) -> Page {
        let u = &self.updater;
        let mut page = Page::new("updates.armada.advanced", "Armada 通道与恢复");
        if let Some(local) = &u.system.local {
            let pending = local.pending.is_some() || local.rollback;
            let locked = !u.writable || !local.helper || u.system_busy() || pending;
            let selected = local.channels.iter().position(|v| v == &local.channel);
            page.push(if let Some(index) = selected.filter(|_| !locked) {
                Field::new("channel", "更新通道")
                    .choice(local.channels.iter().map(|v| channel(v)), index)
            } else {
                row("channel", "更新通道", channel(&local.channel))
            });
            if let Some(previous) = &local.previous {
                page.push(row("previous", "上一版本", previous));
                if !pending && local.previous_checksum.is_some() {
                    page.push(
                        Field::new("rollback", "回退到上一版本")
                            .action()
                            .danger()
                            .off(locked),
                    );
                }
            }
            if !local.helper {
                page.note =
                    "未检测到 Armada 系统更新服务，可使用 Armada 原厂工具安装或回退。".into();
            }
        }
        page.push(row("checked", "上次成功检查", when(u.last(true))));
        page
    }

    fn steam_actions(&self, page: &mut Page, details: bool) {
        let u = &self.updater;
        if let Some(p) = u.steam_progress() {
            page.push(progress("steam.progress", &p));
            return;
        }
        if self.run.steam_starting || self.pending_launch.contains_key("steam") {
            page.push(progress("steam.progress", &"正在启动 Steam".into()));
            return;
        }
        let running = self.tasks.present("steam");
        let latest = u.latest().filter(|v| {
            u.client.error.is_empty() && u.client.local.as_ref().is_some_and(|l| *v > l.version)
        });
        let field = if running && u.phase == Some(Phase::Pending) {
            Field::new("steam.restart", "重启 Steam").primary()
        } else if let Some(version) = latest {
            if running {
                Field::new("steam.open", "转到 Steam 更新")
                    .primary()
                    .value(version.to_string())
            } else {
                Field::new("steam.update", "启动 Steam 更新")
                    .primary()
                    .value(version.to_string())
            }
        } else if details {
            Field::new("steam.open", "打开 Steam")
        } else {
            return;
        };
        page.push(field.action().glyph("steam").unavailable_if(
            u.active() || u.frontend.writing() || u.restart.is_some(),
            "更新任务进行中",
        ));
    }

    fn steam_page(&self) -> Page {
        let u = &self.updater;
        let mut page = Page::new("updates.steam", "Steam 客户端");
        if u.steam_progress().is_none() {
            page.note = self.steam_summary();
            page.error = u.client.error.clone();
        }
        if let Some(local) = &u.client.local {
            page.push(row("current", "当前版本", local.version.to_string()));
        }
        self.steam_actions(&mut page, true);
        page.push(check_button(u.client.checking()));
        page
    }

    pub(crate) fn frontend_pending(&self) -> Option<&str> {
        let f = &self.updater.frontend;
        let running = f.running()?;
        let selected = f.status.as_ref()?.selected.as_str();
        (running != selected).then_some(selected)
    }

    pub(crate) fn frontend_relogin_required(&self) -> bool {
        self.updater
            .frontend
            .status
            .as_ref()
            .is_some_and(|s| s.relogin_required == Some(true))
    }

    fn frontend_actions(&self, page: &mut Page, source: Screen) {
        let f = &self.updater.frontend;
        if f.busy() {
            let mut field = progress("frontend.progress", &f.progress);
            if let Some((done, total)) = f.progress.units {
                field.detail = format!("{} / {}", bytes(done), bytes(total));
            }
            page.push(field);
        } else if self.frontend_pending().is_some() {
            if source != Screen::Hub {
                page.push(row("frontend.selected", "下次进入 wDeck 生效", ""));
            }
            if !self.frontend_relogin_required() {
                page.push(
                    Field::new("frontend.switch", "现在切换")
                        .action()
                        .primary()
                        .unavailable_if(!self.switching.supported(), "当前会话不支持即时切换"),
                );
            }
        } else if let Some(offer) = f.offer(false) {
            // A different target can have identical rows on the main page.
            page.revision = f.generation;
            let status = f.status.as_ref().unwrap();
            let action = match offer.action {
                FrontendAction::Continue => {
                    let mut field = Field::new("frontend.continue", "继续更新 wDeck")
                        .note(status.preparation_note().unwrap_or_default());
                    if let Some(n) = offer.bytes {
                        field.value = format!("已下载 {}", bytes(n));
                    }
                    field
                }
                FrontendAction::Install => {
                    let mut field =
                        Field::new("frontend.install", "更新 wDeck").note("下次进入 wDeck 生效");
                    if let Some(n) = offer.bytes {
                        field.value = format!("下载 {}", bytes(n));
                    }
                    field
                }
                _ => return,
            };
            page.push(action.action().primary());
            if let Some(notes) = status.notes.as_ref().filter(|_| source != Screen::Hub) {
                page.push(
                    Field::new("frontend.notes", "更新说明")
                        .note(notes.lines().next().unwrap_or_default())
                        .child(),
                );
            }
        }
    }

    fn frontend_page(&self) -> Page {
        let f = &self.updater.frontend;
        let mut page = Page::new("updates.frontend", "wDeck 更新");
        if f.running().is_none() {
            page.push(row(
                "frontend.current",
                "当前版本",
                env!("CARGO_PKG_VERSION"),
            ));
            return page.note("开发和诊断会话不切换安装版本");
        }
        self.frontend_actions(&mut page, Screen::Frontend);
        if f.busy() {
            page.revision = f.generation;
            if f.cancellable() {
                page.push(Field::new("frontend.cancel", "取消任务").action());
            }
        } else {
            let status = f.status.as_ref();
            if self.frontend_pending().is_none() {
                let note = status.and_then(|s| s.preparation_note());
                if let Some(why) = note.filter(|_| f.offer(false).is_none()) {
                    let field = if self.updater.armada_supported()
                        && status.is_some_and(|s| s.needs_system())
                    {
                        Field::new("frontend.blocked", "查看系统组件").jump()
                    } else {
                        row("frontend.blocked", "已下载更新", "待处理")
                    };
                    page.push(field.note(why));
                }
                if note != Some(f.message.as_str()) {
                    page.note = f.message.clone();
                }
                if status.is_none_or(|s| s.prepared.is_none()) {
                    page.push(check_button(false));
                }
            }
        }
        page.push(
            Field::new("frontend.advanced", "版本与恢复")
                .child()
                .off(f.writing()),
        );
        page
    }

    fn frontend_advanced(&self) -> Page {
        let f = &self.updater.frontend;
        let mut page = Page::new("updates.frontend.advanced", "wDeck 版本与恢复");
        if let Some(running) = f.running() {
            page.push(version("frontend.current", "当前版本", running));
        }
        if let Some(status) = &f.status {
            if self.frontend_pending().is_some() {
                page.push(version("frontend.next", "下次进入", &status.selected));
            }
            if let Some(n) = status.selected_serial {
                page.push(row(
                    "frontend.selected.serial",
                    if self.frontend_pending().is_some() {
                        "下次启动版本序号"
                    } else {
                        "当前版本序号"
                    },
                    n.to_string(),
                ));
            }
            if let Some(tag) = status.candidate.as_deref().or(status.prepared.as_deref()) {
                page.push(version(
                    "frontend.target",
                    if status.prepared.is_some() {
                        "已下载版本"
                    } else {
                        "新版本"
                    },
                    tag,
                ));
                if let Some(n) = status
                    .candidate_serial
                    .filter(|_| status.candidate.is_some())
                {
                    page.push(row("frontend.target.serial", "目标版本序号", n.to_string()));
                }
            }
            if let Some(source) = status.source_kind {
                page.push(row(
                    "frontend.source",
                    "发布来源",
                    match source {
                        SourceKind::Github => "GitHub Releases",
                        SourceKind::Local => "本地发行目录",
                        SourceKind::Https => "HTTPS 发布源",
                    },
                ));
            }
            page.push(row(
                "frontend.channel",
                "发布频道",
                channel(&status.channel),
            ));
            if let Some(offer) = f.offer(true).filter(|_| !f.busy()) {
                let (key, label) = match offer.action {
                    FrontendAction::Discard => ("frontend.discard", "放弃已下载的更新"),
                    FrontendAction::Rollback if offer.withdraw => ("frontend.rollback", "撤回切换"),
                    _ => ("frontend.rollback", "回退到上一版"),
                };
                page.push(Field::new(key, label).action().value(offer.target));
            }
        }
        page.push(row(
            "frontend.checked",
            "上次检查",
            when((f.last > 0).then_some(f.last)),
        ));
        page
    }

    fn banana_actions(&self, page: &mut Page) {
        let b = &self.updater.banana;
        if b.busy() {
            page.push(progress("banana.progress", &b.progress));
        } else if let Some(offer) = b.offer(false) {
            let label = if offer.repair {
                "重新安装 Banana Native"
            } else if b.current().is_some() {
                "更新 Banana Native"
            } else {
                "安装 Banana Native"
            };
            page.push(with_size(
                Field::new("banana.install", label)
                    .action()
                    .primary()
                    .value(offer.target.tag),
                Some(offer.target.bytes),
            ));
        }
    }

    fn banana_page(&self, target: Option<uuid::Uuid>) -> Page {
        let b = &self.updater.banana;
        let mut page = Page::new("updates.banana", "Banana Native").note(&b.message);
        if !b.supported() {
            return page.note("需要 Linux ARM64 掌机和正式会话。游戏可以先离线入库。");
        }
        page.push(row(
            "banana.current",
            "当前版本",
            b.current().map_or("未安装", |r| r.tag.as_str()),
        ));
        if let Some(g) = target.and_then(|id| self.games.iter().find(|g| g.install.id == id)) {
            let state = self.runner_readiness(g);
            let note = match state {
                Some(RunnerReadiness::Unsupported) => "当前构建未提供对应宿主，可检查更新",
                Some(RunnerReadiness::Prepare) => "已找到游戏宿主，尚需准备",
                Some(RunnerReadiness::Ready) => "游戏已准备好",
                Some(RunnerReadiness::Busy) => "请查看任务进度",
                _ => "安装后将核对游戏宿主",
            };
            page.push(row("banana.game", "游戏", &g.install.name).note(note));
            if state == Some(RunnerReadiness::Prepare) && g.available && !g.hidden {
                page.push(Field::new("banana.prepare", "提前准备"));
            }
        }
        self.banana_actions(&mut page);
        if b.busy() {
            page.revision = b.generation;
            if b.cancellable() {
                page.push(Field::new("banana.cancel", "取消任务").action());
            }
        } else {
            page.push(check_button(false));
        }
        page.push(
            Field::new("banana.advanced", "版本与恢复")
                .child()
                .off(b.writing()),
        );
        page
    }

    fn banana_advanced(&self) -> Page {
        let b = &self.updater.banana;
        let mut page = Page::new("updates.banana.advanced", "Banana Native 版本与恢复").fields([
            row("banana.source", "发布来源", "Eden · endSly 社区构建"),
            row(
                "banana.checked",
                "上次成功检查",
                when((b.last > 0).then_some(b.last)),
            ),
            Field::new("banana.proxy", "网络代理")
                .jump()
                .note("运行器和准备工具使用 wDeck 代理"),
        ]);
        if b.current().is_some() {
            page.push(row(
                "banana.hosts",
                "Switch 2 宿主",
                format!("{} 个", b.hosts()),
            ));
        }
        if let Some(offer) = b.offer(true) {
            page.push(
                Field::new("banana.rollback", "回退上一版")
                    .action()
                    .value(offer.target.tag),
            );
        }
        page
    }

    fn reboot_offer(&self, key: &str) -> Option<Reboot> {
        let u = &self.updater;
        if u.unverified_deployment() {
            return None;
        }
        match key {
            "armada.reboot" if u.armada_supported() && u.writable && !u.system_busy() => {
                let local = u
                    .system
                    .local
                    .as_ref()
                    .filter(|l| l.pending.is_some() || l.rollback)?;
                Some(Reboot::Armada(Box::new(local.clone())))
            }
            _ => None,
        }
    }

    pub(super) fn reboot_current(&self, reboot: &Reboot) -> bool {
        self.reboot_offer(Self::reboot_key(reboot)).as_ref() == Some(reboot)
    }

    fn reboot_key(reboot: &Reboot) -> &'static str {
        match reboot {
            Reboot::Armada(_) => "armada.reboot",
        }
    }

    pub(super) fn update_page(&self, screen: &Screen) -> Page {
        let u = &self.updater;
        let mut page = match screen {
            Screen::Armada | Screen::ArmadaAdvanced | Screen::Confirm(_) if !u.armada_supported() => {
                Page::new("updates.system", "系统更新").note("系统更新由当前发行版管理")
            }
            Screen::Hub => self.hub(),
            Screen::Advanced => {
                let mut page = Page::new("updates.advanced", "高级选项").fields([
                    Field::new("preferences", "更新设置").child(),
                    Field::new("updates.diagnostics", "本机诊断").child(),
                ]);
                self.runtime_fields(&mut page);
                page
            }
            Screen::Armada => self.armada_page(),
            Screen::ArmadaAdvanced => self.armada_advanced(),
            Screen::Steam => self.steam_page(),
            Screen::Frontend => self.frontend_page(),
            Screen::Components => self.component_page(),
            Screen::Shortcut(state) => self.shortcut_confirm(*state),
            Screen::FrontendNotes => {
                let mut page = Page::new("updates.frontend.notes", "wDeck 更新说明").style(Style::Reader);
                let status = u.frontend.status.as_ref();
                page.body = status.and_then(|s| s.notes.clone()).unwrap_or_else(|| "当前版本说明已变化，请返回重新检查".into());
                page
            }
            Screen::SwitchCore => self.core_switch_page(),
            Screen::FrontendAdvanced => self.frontend_advanced(),
            Screen::Banana(game, _) => self.banana_page(*game),
            Screen::BananaAdvanced => self.banana_advanced(),
            Screen::BananaInstall(p) if p.rollback => confirm(
                "回退 Banana Native？",
                format!("所有游戏切回 {}。退出游戏后生效，保留存档。", p.target.tag),
                "回退", true,
            ),
            Screen::BananaInstall(p) => confirm(
                "安装 Banana Native 社区构建？",
                format!("Eden · {} · {}。退出游戏后全局生效，准备工具另行下载。同源校验只能检查文件完整性，无法验证发布者。", p.target.tag, amount(p.target.bytes)),
                "下载并安装", false,
            ),
            Screen::BananaPrepare(p) => confirm(
                if p.play { "准备并启动游戏？" } else { "提前准备游戏？" },
                "准备时内存占用较高，磁盘至少预留 2 GiB。可能经 wDeck 代理从 GitHub、PyPI、微软等下载工具，安装包校验不包含这些下载。可取消，离开后不会自动启动。",
                if p.play { "准备并启动" } else { "开始准备" }, false,
            ),
            Screen::PrepareFrontend(proposal) => {
                let current = u.frontend.running().unwrap_or_default();
                if proposal.action == FrontendAction::Discard {
                    confirm("放弃已下载的更新？", format!("将移除 {} 的暂存材料。下次更新需重新下载，正在使用的版本保持不变。",proposal.target), "放弃更新", true)
                } else if proposal.withdraw {
                    confirm(
                        "撤回版本切换？",
                        format!("下次仍启动 {current}，两个版本的文件都会保留。"),
                        "撤回",
                        false,
                    )
                } else {
                    confirm(
                        "回退 wDeck？",
                        format!(
                            "{current} → {}。下次启动生效，游戏库和存档保持不变。",
                            proposal.target
                        ),
                        "回退",
                        true,
                    )
                }
            }
            Screen::Preferences => Page::new("updates.preferences", "更新设置").fields([
                Field::new("frequency", "自动检查更新").choice(
                    ["关闭", "每次启动", "每天一次", "每周一次"],
                    Schedule::ALL
                        .iter()
                        .position(|s| *s == u.schedule())
                        .unwrap_or(2),
                ),
                Field::new("notify", "发现更新时通知").toggle(u.notify()),
                Field::new("proxy", "网络代理").jump(),
            ]),
            Screen::Confirm(c) => prompt(c),
            Screen::RestartSteam => confirm(
                "重启 Steam？",
                "Steam 将在客户端重启时应用待安装更新。",
                "重启 Steam",
                false,
            ),
            Screen::Reboot(reboot) if self.reboot_current(reboot) => {
                self.confirm_page("restart")
            }
            Screen::Reboot(_) => Page::new("confirm.restart", "重启设备")
                .style(Style::Confirm)
                .note("待生效的版本已变化或尚未核实。")
                .fields([Field::new("cancel", "返回").cancel()]),
        };
        if self.can_refresh_updates(screen) {
            let blocked = *screen == Screen::Frontend
                && u.frontend.status.as_ref().is_some_and(|s| s.needs_system());
            let field = Field::new(
                "updates.refresh",
                if blocked {
                    "重新核验"
                } else {
                    "刷新状态"
                },
            );
            let busy = match screen {
                Screen::Frontend | Screen::FrontendAdvanced => u.frontend.busy(),
                Screen::Banana(..) | Screen::BananaAdvanced => u.banana.busy(),
                Screen::Armada | Screen::ArmadaAdvanced => u.active() || u.system.busy(),
                Screen::Steam => u.client.busy(),
                _ => false,
            };
            page.push(
                if page.field("online").is_some_and(|f| f.footer.is_some()) {
                    field.action()
                } else {
                    field.confirm(Emphasis::Normal)
                }
                .off(busy),
            );
        }
        page
    }
    fn submit_frontend(&mut self, proposal: &crate::updater::frontend::Proposal) -> bool {
        let recovery = matches!(
            proposal.action,
            FrontendAction::Rollback | FrontendAction::Discard
        );
        if self.updater.frontend.offer(recovery).as_ref() != Some(proposal) {
            self.inform("更新内容已变化，请返回后重新确认");
            return false;
        }
        let Some(seat) = self.monitor.seat.power_seat().filter(|_| {
            self.frontend_available()
                && (!recovery || self.tasks.groups.is_empty())
                && !self.updater.frontend.busy()
        }) else {
            self.inform(
                if matches!(
                    proposal.action,
                    FrontendAction::Install | FrontendAction::Continue
                ) {
                    "请等待启动、存档检查或系统任务完成"
                } else {
                    UPDATE_BUSY
                },
            );
            return false;
        };
        self.updater.frontend.submit(proposal, seat);
        if self.updater.frontend.installing() {
            self.remember_install_page();
        }
        self.updater.frontend.writing()
    }

    pub(super) fn update_field(
        &mut self,
        r: Role,
        screen: &Screen,
        key: &str,
        value: &str,
    ) -> Result<()> {
        if r != UPDATES {
            return Ok(());
        }
        if !self.updater.armada_supported()
            && (matches!(
                screen,
                Screen::Armada | Screen::ArmadaAdvanced | Screen::Confirm(_)
            ) || (screen == &Screen::Hub
                && matches!(key, "armada" | "armada.reboot" | "install")))
        {
            return if key == "cancel" {
                self.pop_back(r)
            } else {
                Ok(())
            };
        }
        match (screen, key) {
            (Screen::SwitchCore, "cancel") => return self.dismiss_core_switch(),
            (Screen::SwitchCore, "yes") => return self.confirm_core_switch(),
            (Screen::Hub | Screen::Frontend, "frontend.switch")
                if !self.frontend_relogin_required() =>
            {
                return self.open_core_switch()
            }
            (Screen::Frontend, "frontend.notes") => {
                return self.push(r, View::Updates(Screen::FrontendNotes));
            }
            (_, "cancel") => return self.pop_back(r),
            (Screen::Hub, "updates.banana") => {
                return self.push(r, View::Updates(Screen::Banana(None, uuid::Uuid::new_v4())));
            }
            (Screen::Banana(..), "banana.advanced") => {
                return self.push(r, View::Updates(Screen::BananaAdvanced))
            }
            (Screen::BananaAdvanced, "banana.proxy") | (Screen::Preferences, "proxy") => {
                return self.open_management(ManagementKind::Settings, None, Some(View::Proxy))
            }
            (Screen::Banana(..), "banana.cancel") => self.updater.banana.cancel(),
            (Screen::Hub | Screen::Banana(..), "banana.install")
            | (Screen::BananaAdvanced, "banana.rollback") => {
                let Some(proposal) = self.updater.banana.offer(key == "banana.rollback") else {
                    return Ok(());
                };
                return self.push(r, View::Updates(Screen::BananaInstall(Box::new(proposal))));
            }
            (Screen::Banana(Some(id), view), "banana.prepare") => {
                if let Ok(g) = self.game(&id.to_string()) {
                    if g.available && !g.hidden {
                        return self.confirm_banana(&g, *view, false);
                    }
                }
                return self.render_page(r);
            }
            (Screen::BananaInstall(_) | Screen::BananaPrepare(_), "yes") => {
                if self.updater.frontend.writing()
                    || self.updater.active()
                    || self.control.leaving.is_some()
                    || self.control.idle.sleep_in_progress(Instant::now())
                {
                    self.inform("请先完成系统任务");
                    return Ok(());
                }
                match screen {
                    Screen::BananaInstall(p) => {
                        self.updater.banana.submit(p);
                        self.library();
                        self.pop(r)?;
                        if p.rollback
                            && self.pages.view(r) == Some(View::Updates(Screen::BananaAdvanced))
                        {
                            return self.pop(r);
                        }
                        return Ok(());
                    }
                    Screen::BananaPrepare(p) => self.submit_banana(p),
                    _ => unreachable!(),
                }
                return self.pop(r);
            }
            (Screen::Hub, "version.wdeck") => return self.push(r, View::Updates(Screen::Frontend)),
            (Screen::Hub, "updates.components") if self.updater.armada_supported() => {
                return self.push(r, View::Updates(Screen::Components))
            }
            (Screen::Frontend, "frontend.blocked")
                if self.updater.armada_supported()
                    && self
                        .updater
                        .frontend
                        .status
                        .as_ref()
                        .is_some_and(|s| s.needs_system()) =>
            {
                return self.push(r, View::Updates(Screen::Components))
            }
            (_, "updates.refresh") if self.can_refresh_updates(screen) => {
                self.refresh_update_screen(screen)
            }
            (Screen::Components, _) => return self.component_field(key),
            (Screen::Shortcut(expected), "yes") => {
                self.shortcut_task(Some(*expected));
                return self.pop(r);
            }
            (Screen::Frontend, "frontend.cancel") => self.updater.frontend.cancel(),
            (Screen::Frontend, "frontend.advanced") => {
                return self.push(r, View::Updates(Screen::FrontendAdvanced))
            }
            (Screen::Hub | Screen::Frontend, "frontend.install" | "frontend.continue") => {
                if let Some(proposal) = self.updater.frontend.offer(false) {
                    if (proposal.action == FrontendAction::Continue) == (key == "frontend.continue")
                    {
                        self.submit_frontend(&proposal);
                    }
                }
            }
            (Screen::FrontendAdvanced, "frontend.rollback" | "frontend.discard") => {
                let Some(proposal) = self.updater.frontend.offer(true) else {
                    return Ok(());
                };
                if (proposal.action == FrontendAction::Discard) != (key == "frontend.discard") {
                    return Ok(());
                }
                return self.push(r, View::Updates(Screen::PrepareFrontend(proposal)));
            }
            (Screen::PrepareFrontend(proposal), "yes") => {
                if !self.submit_frontend(proposal) {
                    return Ok(());
                }
                self.pop(r)?;
                return self.pop(r);
            }
            (Screen::Hub, "armada") => return self.push(r, View::Updates(Screen::Armada)),
            (Screen::Armada, "armada.advanced") => {
                return self.push(r, View::Updates(Screen::ArmadaAdvanced))
            }
            (Screen::Hub, "client") => return self.push(r, View::Updates(Screen::Steam)),
            (Screen::Hub, "advanced") => return self.push(r, View::Updates(Screen::Advanced)),
            (Screen::Advanced, "preferences") => {
                return self.push(r, View::Updates(Screen::Preferences))
            }
            (Screen::Advanced, "updates.games") => return self.push(r, View::Runtimes(0)),
            (Screen::Advanced, "updates.diagnostics") => return self.push(r, View::Diagnostics),
            (Screen::Advanced, "updates.check") => self.scan_runtimes(),
            (Screen::Preferences, _) => self.updater.option(&self.db, key, value)?,
            (_, "online") => self.check_updates(screen),
            (Screen::Hub | Screen::Armada, "armada.reboot") => {
                if let Some(reboot) = self.reboot_offer(key) {
                    return self.push(r, View::Updates(Screen::Reboot(reboot)));
                }
            }
            (Screen::Reboot(reboot), "yes") => {
                if self.reboot_current(reboot) {
                    return self.execute(r, "restart");
                }
            }
            (Screen::Hub | Screen::Armada, "install")
            | (Screen::ArmadaAdvanced, "rollback" | "channel") => {
                let u = &self.updater;
                let Some(l) = &u.system.local else {
                    return Ok(());
                };
                let action = match key {
                    "install" => match u
                        .candidate()
                        .filter(|c| c.available && c.enough_space != Some(false))
                    {
                        Some(c) => Action::Install(c.clone()),
                        None => return Ok(()),
                    },
                    "rollback" => Action::Rollback,
                    _ => match value
                        .parse::<usize>()
                        .ok()
                        .and_then(|i| l.channels.get(i))
                        .filter(|s| *s != &l.channel)
                    {
                        Some(s) => Action::Channel(s.clone()),
                        None => return Ok(()),
                    },
                };
                return self.push(
                    r,
                    View::Updates(Screen::Confirm(Box::new(Proposal {
                        local: l.clone(),
                        action,
                        key: u.system.key.clone(),
                    }))),
                );
            }
            (Screen::Confirm(c), "yes") => {
                if self.busy()
                    || self.control.leaving.is_some()
                    || self.control.idle.sleep_in_progress(Instant::now())
                {
                    self.inform(UPDATE_BUSY);
                    return Ok(());
                }
                self.updater.submit((**c).clone());
                self.cards();
                if !matches!(c.action, Action::Install(_)) {
                    self.pop(r)?;
                }
                return self.pop(r);
            }
            (Screen::Hub | Screen::Steam, "steam.open" | "steam.update") => {
                self.updater.watch_steam(&self.paths.home);
                return self.steam();
            }
            (Screen::Hub | Screen::Steam, "steam.restart") => {
                return self.push(r, View::Updates(Screen::RestartSteam))
            }
            (Screen::RestartSteam, "yes") => {
                self.pop(r)?;
                if self.updater.active() || !self.admit_task() {
                    self.inform("系统正忙，请稍后重试");
                    return Ok(());
                }
                if !self.tasks.present("steam") || self.updater.phase != Some(Phase::Pending) {
                    self.inform("客户端状态已变，请重新检查");
                    return Ok(());
                }
                self.restart_steam()?;
            }
            _ => return Ok(()),
        }
        self.render_page(r)
    }
}
