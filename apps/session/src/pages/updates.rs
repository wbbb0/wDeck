//! Local capabilities and explicit per-installation runtime adoption.
use super::*;
use wdeck_launcher::RuntimeFingerprint;

const PER_PAGE: usize = 20;
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Review {
    id: String,
    before: Option<RuntimeFingerprint>,
    candidate: RuntimeFingerprint,
    checking: Option<u64>,
}
impl Review {
    pub(super) fn covered(&mut self) {
        self.checking = None;
    }
    fn matches(&self, game: &db::Record, live: Option<&RuntimeFingerprint>) -> bool {
        game.id() == self.id
            && !game.hidden
            && game.steam.is_none()
            && game.install.runner == Runner::Proton
            && game.options.runtime == self.before
            && live == Some(&self.candidate)
            && self.before.as_ref() != live
    }
}
fn affected<'a>(
    games: &'a [db::Record],
    current: Option<&'a RuntimeFingerprint>,
) -> impl Iterator<Item = &'a db::Record> {
    games.iter().filter(move |g| {
        g.install.runner == Runner::Proton
            && g.steam.is_none()
            && g.options
                .runtime
                .as_ref()
                .is_some_and(|old| Some(old) != current)
    })
}
fn version(value: &RuntimeFingerprint) -> String {
    format!(
        "Proton {} · Runtime {}",
        value.proton_build, value.runtime_build
    )
}

/// A later task can cover a review on the same stack. Retire only its
/// original ticket. A covered page must require a fresh confirmation.
fn finish_check(stack: &mut [View], ticket: u64) -> Option<Box<Review>> {
    let top = stack.len().checked_sub(1)?;
    for (index, view) in stack.iter_mut().enumerate() {
        if let View::Runtime(review) = view {
            if review.checking == Some(ticket) {
                review.checking = None;
                return (index == top).then(|| review.clone());
            }
        }
    }
    None
}

impl Core {
    pub(super) fn updates_fields(&self, page: &mut Page) {
        let version = self
            .paths
            .bin
            .parent()
            .filter(|p| p.parent().is_some_and(|d| d.ends_with("releases")))
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or(env!("CARGO_PKG_VERSION"));
        let count = affected(&self.games, self.control.fingerprint.as_ref()).count();
        let note = if self.control.fingerprint.is_none() {
            "未检测到完整运行器，请在 Steam 中检查下载"
        } else if count > 0 {
            "运行器已变动，按游戏确认新版本"
        } else {
            "已绑定的游戏均使用当前版本"
        };
        let actions = [
            Field::new("version.wdeck", "wDeck")
                .value(version)
                .readonly(),
            Field::new("updates.games", "Proton 兼容性")
                .value(format!("{count} 项"))
                .note(note),
            Field::new("updates.check", "重新检查运行器")
                .note("只检查本机安装")
                .unavailable_if(self.monitor.catalog.busy(), "正在检查"),
            Field::new("updates.steam", "打开 Steam")
                .note("管理 Steam、Proton 和 Linux Runtime")
                .glyph("steam"),
            Field::new("updates.diagnostics", "本机诊断摘要").note("设备能力与本次会话异常"),
        ];
        page.fields.splice(0..0, actions);
        page.push(
            Field::new("updates.system", "系统与驱动")
                .note("返回 Armada 的原版 Steam 或桌面管理系统更新")
                .readonly(),
        );
    }
    pub(super) fn update_action(&mut self, r: Role, key: &str) -> Result<()> {
        match key {
            "updates.games" => self.push(r, View::Runtimes(0)),
            "updates.diagnostics" => self.push(r, View::Diagnostics),
            "updates.steam" => self.steam(),
            "updates.check" => {
                if self
                    .monitor
                    .catalog
                    .start(|| self.workers.queue(Work::ManualScan))
                {
                    self.render_page(r)
                } else {
                    self.inform("请等待当前检查完成");
                    Ok(())
                }
            }
            _ => Ok(()),
        }
    }
    pub(super) fn diagnostics(&self) -> Page {
        let available = |yes: bool| if yes { "可用" } else { "未检测到" };
        let limits = self
            .control
            .capabilities
            .frame_limits
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(" / ");
        let failures = self.activity.len();
        let mut p = Page::new("diagnostics", "本机诊断摘要").note("本次会话 · 仅在本机显示");
        for (k, label, value) in [
            (
                "mode",
                "运行模式",
                if self.managed {
                    "掌机会话"
                } else {
                    "预览"
                }
                .to_owned(),
            ),
            (
                "notices",
                "系统通知",
                available(self.notices.owned()).to_owned(),
            ),
            (
                "touch",
                "副屏",
                available(self.ui.alive(Role::Bottom)).to_owned(),
            ),
            (
                "profiles",
                "性能预设",
                available(!self.control.capabilities.profiles.is_empty()).to_owned(),
            ),
            (
                "scale",
                "渲染比例",
                available(self.control.nested.render_size).to_owned(),
            ),
            (
                "limits",
                "帧率上限",
                if limits.is_empty() {
                    "未检测到".into()
                } else {
                    limits
                },
            ),
            ("virtual", "额外虚拟手柄", "未启用".to_owned()),
            (
                "runtime",
                "Proton 与运行环境",
                available(self.control.fingerprint.is_some()).to_owned(),
            ),
            ("failures", "启动与自动备份异常", format!("{failures} 次")),
            (
                "home",
                "近期主页重启",
                self.monitor.home_failures.len().to_string(),
            ),
            (
                "input",
                "近期输入服务重启",
                self.monitor.input_failures.len().to_string(),
            ),
        ] {
            if k != "touch" || wdeck_device::has_bottom_panel() {
                p.push(Field::new(k, label).value(value).readonly());
            }
        }
        p.push(Field::new("storage", "存储与游戏库").glyph("storage"));
        p.push(Field::new("display", "显示与亮度").glyph("sun"));
        p
    }
    pub(super) fn runtime_list(&self, n: usize) -> Page {
        let target = self.control.fingerprint.as_ref();
        let matches = affected(&self.games, target).collect::<Vec<_>>();
        let total = matches.len();
        let n = n.min(total.saturating_sub(1) / PER_PAGE);
        let mut page = Page::new("updates.runtimes", "Proton 兼容性")
            .note(target.map_or_else(|| "未检测到完整运行器，请先检查 Steam 下载".into(), version));
        if total == 0 {
            page.push(Field::new("ready", "暂无需要确认的游戏").readonly());
        }
        for g in matches.iter().skip(n * PER_PAGE).take(PER_PAGE) {
            let label = g.options.runtime.as_ref().map(version).unwrap_or_default();
            page.push(
                Field::new(format!("runtime:{}", g.id()), &g.install.name)
                    .note(label)
                    .unavailable_if(target.is_none(), "未找到新运行器")
                    .unavailable_if(g.hidden, "已隐藏，请在游戏库中恢复后查看"),
            );
        }
        if total > PER_PAGE {
            page.push(
                Field::new("position", "页码")
                    .value(format!("{} / {}", n + 1, total.div_ceil(PER_PAGE)))
                    .readonly(),
            );
            page.push(Field::new("prev", "上一页").off(n == 0));
            page.push(Field::new("next", "下一页").off((n + 1) * PER_PAGE >= total));
        }
        page
    }
    pub(super) fn runtime_list_action(&mut self, role: Role, n: usize, key: &str) -> Result<()> {
        if let Some(id) = key.strip_prefix("runtime:") {
            let game = self.game(id)?;
            return self.start_review(role, &game);
        }
        let total = affected(&self.games, self.control.fingerprint.as_ref()).count();
        let actual = n.min(total.saturating_sub(1) / PER_PAGE);
        let next = match key {
            "prev" => actual.saturating_sub(1),
            "next" => (actual + 1).min(total.saturating_sub(1) / PER_PAGE),
            _ => return Ok(()),
        };
        if let Some(View::Runtimes(page)) =
            self.pages.stacks.get_mut(&role).and_then(|s| s.last_mut())
        {
            *page = next;
        }
        self.render_page(role)
    }
    pub(super) fn start_review(&mut self, r: Role, game: &db::Record) -> Result<()> {
        let Some(candidate) = self.control.fingerprint.clone() else {
            self.inform("请先在 Steam 中检查运行器");
            return Ok(());
        };
        let review = Review {
            id: game.id(),
            before: game.options.runtime.clone(),
            candidate,
            checking: None,
        };
        if !review.matches(game, self.control.fingerprint.as_ref()) {
            return self.render_page(r);
        }
        self.push(r, View::Runtime(Box::new(review)))
    }
    fn review_permitted(&self, review: &Review) -> bool {
        let Ok(game) = self.game(&review.id) else {
            return false;
        };
        review.matches(&game, self.control.fingerprint.as_ref())
            && !self.workflow.reserves_install(&game.install)
            && !self.repairing(game.install.id)
            && !self.pending_backups.contains(&review.id)
            && !self.archives.busy_for_repair(game.install.id)
            && !self.tasks.present(&review.id)
            && !self.pending_launch.contains_key(&review.id)
    }
    pub(super) fn review_page(&self, review: &Review) -> Page {
        let name = self
            .game(&review.id)
            .map(|g| g.install.name)
            .unwrap_or_default();
        let before = review
            .before
            .as_ref()
            .map_or("未指定", |f| f.proton_build.as_str());
        let mut page = Page::new("runtime.confirm", "为这款游戏使用新运行器？")
            .style(Style::Confirm)
            .note(format!(
                "{name} · Proton {before} → {} · 仅此游戏",
                version(&review.candidate)
            ));
        if review.checking.is_some() {
            page.progress = "正在复核运行器".into();
        } else if !self.review_permitted(review) {
            page.error = "游戏正在使用或版本已变化，请返回重新检查".into();
        }
        page.push(Field::new("back", "取消").cancel());
        page.push(
            Field::new("adopt", "确认使用")
                .confirm(Emphasis::Primary)
                .off(review.checking.is_some() || !self.review_permitted(review)),
        );
        page
    }
    pub(super) fn review_action(&mut self, role: Role, review: &Review, key: &str) -> Result<()> {
        if key == "back" {
            return self.pop(role);
        }
        if key != "adopt" || review.checking.is_some() || !self.review_permitted(review) {
            return self.render_page(role);
        }
        let ticket = self.pages.next();
        if !self.workers.queue(Work::RuntimeCheck(role, ticket)) {
            self.inform("检查队列繁忙，请稍后再试");
            return Ok(());
        }
        if let Some(View::Runtime(current)) =
            self.pages.stacks.get_mut(&role).and_then(|s| s.last_mut())
        {
            current.checking = Some(ticket);
        }
        self.render_page(role)
    }
    pub(crate) fn adoption_checked(
        &mut self,
        role: Role,
        ticket: u64,
        read: Option<RuntimeFingerprint>,
    ) -> Result<()> {
        let Some(review) = self
            .pages
            .stacks
            .get_mut(&role)
            .and_then(|stack| finish_check(stack, ticket))
        else {
            return Ok(());
        };
        if self.focus.active().is_some_and(|t| t.role == Some(role))
            && read.as_ref() == Some(&review.candidate)
            && self.review_permitted(&review)
        {
            let mut game = self.game(&review.id)?;
            game.options.runtime = Some(review.candidate);
            self.save_game(&game)?;
            self.pop(role)?;
            self.inform("已为这款游戏确认运行器");
        } else {
            self.pop(role)?;
            self.inform("未更改运行器，请重新检查");
        }
        Ok(())
    }
    pub(crate) fn refresh_updates(&mut self) -> Result<()> {
        for r in [Role::Home, Role::Shell] {
            if matches!(
                self.pages.view(r),
                Some(View::Runtime(_) | View::Runtimes(_) | View::Diagnostics | View::Game(_))
            ) {
                self.render_page(r)?;
                continue;
            }
            if matches!(self.pages.view(r),Some(View::Device(ref section)) if section=="updates")
                && !self.pages.device.contains_key(&r)
                && self.focus.active().is_some_and(|v| v.role == Some(r))
            {
                self.render_page(r)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn runtime(build: &str) -> RuntimeFingerprint {
        RuntimeFingerprint {
            proton_build: build.into(),
            runtime_build: "4".into(),
            digest: format!("identity-{build}"),
        }
    }
    fn game(build: Option<&str>) -> db::Record {
        db::Record {
            install: wdeck_workflow::Installation {
                id: uuid::Uuid::new_v4(),
                name: "local".into(),
                developer: String::new(),
                root: "/test".into(),
                entry: "/test/file.exe".into(),
                origin: None,
                runner: Runner::Proton,
                art: Default::default(),
                vndb_work: None,
                vndb_release: None,
                category: "OTHER".into(),
                details: Default::default(),
                managed: None,
                position_version: 0,
            },
            options: db::Options {
                runtime: build.map(runtime),
                ..Default::default()
            },
            steam: None,
            title_override: false,
            art_overrides: 0,
            hidden: false,
            favorite: false,
            last_played: 0,
            added: 0,
            available: true,
        }
    }
    #[test]
    fn a_covered_check_never_applies_or_leaves_a_dead_ticket() {
        let review = Review {
            id: "g".into(),
            before: Some(runtime("A")),
            candidate: runtime("B"),
            checking: Some(9),
        };
        let mut stack = vec![
            View::Runtime(Box::new(review.clone())),
            View::Activity("g".into()),
        ];
        assert!(finish_check(&mut stack, 8).is_none());
        assert_eq!(stack[0], View::Runtime(Box::new(review.clone())));
        assert!(finish_check(&mut stack, 9).is_none());
        stack.pop();
        assert!(finish_check(&mut stack, 9).is_none());
        assert!(matches!(&stack[0],View::Runtime(r) if r.checking.is_none()));
        stack[0] = View::Runtime(Box::new(review.clone()));
        stack.push(View::Activity("g".into()));
        if let View::Runtime(r) = &mut stack[0] {
            r.covered();
        }
        stack.pop();
        assert!(finish_check(&mut stack, 9).is_none());
        stack[0] = View::Runtime(Box::new(review));
        assert!(finish_check(&mut stack, 9).is_some());
        assert!(finish_check(&mut stack, 9).is_none());
    }

    #[test]
    fn launching_before_scan_cannot_silently_accept_a_future_upgrade() {
        use crate::library::pin_for_launch;
        let mut g = game(None);
        assert_eq!(pin_for_launch(&mut g, None), None);
        assert!(g.options.runtime.is_none());
        assert_eq!(pin_for_launch(&mut g, Some(&runtime("A"))), Some(true));
        assert_eq!(pin_for_launch(&mut g, Some(&runtime("B"))), Some(false));
        assert_eq!(pin_for_launch(&mut g, None), Some(false));
        assert_eq!(g.options.runtime, Some(runtime("A")));
        assert_eq!(affected(&[g], Some(&runtime("B"))).count(), 1);
    }

    #[test]
    fn only_existing_proton_pins_appear_and_the_exact_digest_must_still_match() {
        let mut native = game(Some("A"));
        native.install.runner = Runner::Native;
        let mut steam = game(Some("A"));
        steam.steam = Some("1".into());
        let list = [native, steam, game(None), game(Some("A")), game(Some("B"))];
        let now = runtime("B");
        assert_eq!(affected(&list, Some(&now)).count(), 1);
        assert_eq!(affected(&list, None).count(), 2);
        let g = &list[3];
        let review = Review {
            id: g.id(),
            before: g.options.runtime.clone(),
            candidate: now.clone(),
            checking: None,
        };
        assert!(review.matches(g, Some(&now)));
        let mut changed = now.clone();
        changed.digest.push('X');
        assert!(!review.matches(g, Some(&changed)));
        let mut altered = g.clone();
        altered.options.runtime = Some(now.clone());
        assert!(!review.matches(&altered, Some(&now)));
        assert!(!review.matches(&list[4], Some(&now)));
    }
}
