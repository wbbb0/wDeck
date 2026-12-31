use super::*;
use crate::pages::{View, SAVES};

use wdeck_saves::sync::Version;

pub(super) enum Decision {
    Resolve(Operation, String),
    Join(Uuid, String),
    Separate,
}

fn when(time: u64) -> String {
    crate::pages::local_time(i64::try_from(time).ok())
}

fn summary(v: &Version) -> String {
    let size = if v.deleted {
        "已删除".to_string()
    } else if v.bytes < 1024 {
        format!("{} B", v.bytes)
    } else {
        format!("{:.1} KiB", v.bytes as f64 / 1024.)
    };
    format!("{} · {} · {size}", v.device.name, when(v.time_ms))
}

fn choice(key: &str, text: &str) -> Field {
    Field::new(format!("sync.{key}"), text).action()
}

fn local_action(local: Option<bool>) -> Field {
    choice(
        "local",
        match local {
            Some(false) => "从头开始",
            Some(true) => "使用本机存档启动",
            None => "仅在本机启动（无存档将从头开始）",
        },
    )
    .footer(Nav::X, Emphasis::Normal)
}

fn add_versions(page: &mut Page, detail: &Detail, home: bool) {
    let Some(outcome) = detail.result.as_ref() else {
        return;
    };
    if matches!(outcome.status, SyncStatus::Conflict | SyncStatus::Stale) {
        if outcome.heads.is_empty() {
            // No remote parent exists for a whole-tree choice.
            page.push(choice("separate", "作为独立游戏同步"));
        } else if detail.local == Some(true) {
            page.push(choice("choose", "保留本机进度").note(detail.local_description.clone()));
        }
        for v in outcome.heads.iter().take(64) {
            page.push(
                choice(
                    &format!("choose.{}", v.id),
                    if v.deleted {
                        "接受删除"
                    } else {
                        "使用这份进度"
                    },
                )
                .note(summary(v)),
            );
        }
    }
    if !home {
        for v in outcome.undo.iter().take(8) {
            page.push(choice(&format!("undo.{}", v.id), "撤销最近的选择").note(summary(v)));
        }
        if !outcome.heads.is_empty() {
            page.push(choice("delete", "从所有设备删除存档").danger());
        }
    }
}

fn add_groups(p: &mut Page, d: &Detail) {
    for (n, g) in d.groups.iter().enumerate() {
        p.push(
            choice(&format!("group.{}", g.id), &format!("关联「{}」", g.name)).note(format!(
                "{} · {}",
                if n == 0 { "推荐" } else { "独立存档" },
                &g.id.simple().to_string()[..8]
            )),
        );
    }
    p.push(choice("separate", "作为独立游戏同步"));
}

fn confirm(id: Uuid, decision: &Decision) -> Page {
    let (title, note, label) = match decision {
        Decision::Resolve(Operation::Delete { .. }, _) => (
            "删除所有设备的存档？",
            "本机和其他设备将在同步时删除此游戏的存档。",
            "确认全局删除",
        ),
        Decision::Resolve(_, text) => ("使用整套存档？", text.as_str(), "使用这份进度"),
        Decision::Separate => (
            "作为独立游戏同步？",
            "保留原有远端存档，新进度在单独的存档组中同步。",
            "分开同步",
        ),
        Decision::Join(_, text) => ("关联游戏存档？", text.as_str(), "确认关联"),
    };
    Page::new(format!("sync.confirm.{id}"), title)
        .note(note)
        .confirmation(
            Field::new("sync.cancel", "取消"),
            Field::new("sync.accept", label),
            Emphasis::Warning,
        )
}

impl Core {
    pub(crate) fn sync_dismiss_confirmation(&mut self, id: &str) -> bool {
        Uuid::parse_str(id)
            .ok()
            .and_then(|i| self.sync.details.get_mut(&i))
            .and_then(|d| d.decision.take())
            .is_some()
    }
    pub(crate) fn sync_description(&self, id: Uuid) -> String {
        if !self.sync_enabled(id) {
            return "存档同步已关闭".into();
        }
        let task = self.sync_status(id);
        if task.detail.is_empty() {
            return "跟随全局设置".into();
        }
        if let Some(percent) = task.percent {
            format!("{} · {percent}%", task.detail)
        } else {
            task.detail
        }
    }
    pub(super) fn sync_refresh(&mut self, id: Uuid) -> Result<()> {
        if id.is_nil() {
            return Ok(());
        }
        let badge = self.sync_enabled(id).then(|| self.sync_status(id));
        self.set_home_task(&id.to_string(), badge);
        if self.pages.view(Role::Home) == Some(View::LaunchSync(id)) {
            self.render_page(Role::Home)?;
        }
        if self.management_install(SAVES) == Some(id)
            && self.pages.view(SAVES) == Some(View::Saves(id.to_string()))
        {
            self.render_page(SAVES)?;
        }
        if self.management_install(crate::pages::GAME) == Some(id)
            && matches!(
                self.pages.view(crate::pages::GAME),
                Some(View::Game(_, crate::pages::GameTab::Info))
            )
        {
            self.render_page(crate::pages::GAME)?;
        }
        Ok(())
    }
    pub(crate) fn sync_dialog(&self, id: Uuid) -> Page {
        let current = self.sync.details.get(&id);
        if let Some(confirming) = current.and_then(|d| d.decision.as_ref()) {
            return confirm(id, confirming);
        }
        let text = self.sync_description(id);
        let mut p = Page::new(format!("sync.launch.{id}"), "存档同步")
            .style(Style::Dialog)
            .note(text);
        if self.sync.active.contains_key(&id) || self.sync.queue.iter().any(|v| v.0 == id) {
            p.push(Field::new("sync.back", "取消启动").cancel());
            return p;
        }
        if let Some(d) = current {
            if !d.groups.is_empty() {
                p.title = "选择要关联的游戏".into();
                add_groups(&mut p, d);
            } else if d
                .task
                .as_ref()
                .is_some_and(|task| task.kind == GameTaskKind::Conflict)
            {
                p.title = "选择要保留的存档".into();
                add_versions(&mut p, d, true);
            } else {
                p.title = "存档同步未完成".into();
                p.cursor = "sync.retry".into();
                p.push(choice("retry", "重试").primary());
            }
            p.push(local_action(d.local));
        }
        p.push(Field::new("sync.back", "取消启动").cancel());
        p
    }

    pub(crate) fn sync_fields(&self, id: Uuid, page: &mut Page) {
        if page.patch.is_some()
            || page.field("usage").is_none()
            || !self
                .games
                .iter()
                .any(|g| g.install.id == id && g.steam.is_none())
        {
            return;
        }
        let detail = self.sync.details.get(&id);
        if let Some(confirming) = detail
            .filter(|_| self.sync.launch.is_none())
            .and_then(|d| d.decision.as_ref())
        {
            let mut p = confirm(id, confirming);
            p.revision = page.revision;
            *page = p;
            return;
        }
        let t = self.track(id);
        let enabled = self.sync_enabled(id);
        let mut block = Page::default();
        block.push(
            Field::new("sync.mode", "存档同步")
                .choice(["跟随全局设置", "关闭"], usize::from(t.disabled))
                .section("存档同步")
                .note(self.sync_description(id)),
        );
        if enabled {
            let busy = self.sync.locks_player(id) || self.sync.launch.is_some();
            block.push(
                choice("now", "立即同步")
                    .note(if t.pair.last == 0 {
                        "尚未同步".into()
                    } else {
                        format!("上次同步 {}", when(t.pair.last))
                    })
                    .off(busy || self.tasks.present(&id.to_string())),
            );
            if !busy {
                if let Some(d) = detail {
                    if !d.groups.is_empty() {
                        add_groups(&mut block, d)
                    } else {
                        add_versions(&mut block, d, false)
                    }
                }
                if let Some(group) = t
                    .pair
                    .group
                    .filter(|_| block.field("sync.separate").is_none())
                {
                    block.push(
                        choice("separate", "分开同步")
                            .note(format!("当前存档组 {}", &group.simple().to_string()[..8])),
                    );
                }
            }
        }
        page.fields.splice(1..1, block.fields);
    }

    pub(crate) fn sync_back(&mut self, role: Role, id: Uuid) -> Result<()> {
        if self
            .sync
            .details
            .get_mut(&id)
            .and_then(|d| d.decision.take())
            .is_some()
        {
            return self.render_page(role);
        }
        if role == Role::Home {
            self.cancel_launch_intent();
            self.cancel_sync_launch();
            return self.pop(role);
        }
        self.back(role)
    }

    pub(crate) fn sync_field(
        &mut self,
        role: Role,
        id: Uuid,
        key: &str,
        value: &str,
    ) -> Result<()> {
        let home = role == Role::Home;
        if !self.accepts_page_reply(role, self.focus.epoch)
            || !self.focus.confirmed
            || !self.admit_task()
        {
            return Ok(());
        }
        if home {
            if !self
                .sync
                .launch
                .is_some_and(|(game, token)| game == id && self.launch_active(id, token))
            {
                return Ok(());
            }
        } else if role != SAVES
            || self.management_install(role) != Some(id)
            || self.sync.launch.is_some()
        {
            return Ok(());
        }
        let Some(action) = key.strip_prefix("sync.") else {
            return Ok(());
        };
        if matches!(action, "back" | "cancel") {
            return self.sync_back(role, id);
        }
        let mut track = self.track(id);
        if !home && action == "mode" {
            ensure!(matches!(value, "0" | "1"));
            if track.disabled == (value == "1") {
                return Ok(());
            }
            track.disabled = value == "1";
            if !self.save_track(id, track)? {
                self.inform("无法保存存档同步设置，请重试");
                return self.render_page(role);
            }
            self.sync.cancel(id);
            if let Some(detail) = self.sync.details.get_mut(&id) {
                detail.decision = None;
                if !detail.awaiting_user() {
                    self.sync.details.remove(&id);
                }
            }
            if self
                .games
                .iter()
                .any(|g| g.install.id == id && self.eligible(g))
            {
                self.resume_sync(id, true);
            }
            return self.sync_refresh(id);
        }
        if !self.sync_enabled(id) || self.sync.active.contains_key(&id) {
            return Ok(());
        }
        let d = self.sync.details.entry(id).or_default();
        let op = match action {
            "accept" => match d.decision.as_ref() {
                Some(Decision::Resolve(op, _)) => {
                    let op = op.clone();
                    d.decision = None;
                    Kind::Resolve(op)
                }
                Some(decision) => {
                    let group = match decision {
                        Decision::Join(group, _) => *group,
                        Decision::Separate => Uuid::new_v4(),
                        _ => unreachable!(),
                    };
                    track.pair = Pair {
                        group: Some(group),
                        ..Pair::default()
                    };
                    if !self.save_track(id, track)? {
                        self.inform("无法保存存档关联，请重试");
                        return self.render_page(role);
                    }
                    self.sync.details.remove(&id);
                    if home {
                        Kind::Play
                    } else {
                        Kind::Manual
                    }
                }
                None => return Ok(()),
            },
            "retry" if home => Kind::Play,
            "local" if home => Kind::Local,
            "now" if !home => Kind::Manual,
            _ => {
                d.decision = decision(action, d);
                return self.render_page(role);
            }
        };
        if home {
            if matches!(
                op,
                Kind::Resolve(Operation::Delete { .. } | Operation::Undo { .. })
            ) {
                return Ok(());
            }
            self.queue_sync(id, op, self.sync.launch.map(|(_, token)| token));
        } else {
            self.request_sync(id, op);
        }
        self.pump_sync()
    }
}

fn decision(action: &str, detail: &Detail) -> Option<Decision> {
    if action == "separate" {
        return Some(Decision::Separate);
    }
    if let Some(id) = action.strip_prefix("group.") {
        let group = detail.groups.iter().find(|g| g.id.to_string() == id)?;
        return Some(Decision::Join(
            group.id,
            format!("关联「{}」后将核对两边的进度。", group.name),
        ));
    }
    let result = detail.result.as_ref()?;
    let ticket = result.ticket.clone();
    let (op, source) = if action == "delete" {
        (Operation::Delete { ticket }, String::new())
    } else if action == "choose" && detail.local == Some(true) {
        (
            Operation::Choose {
                ticket,
                version: None,
            },
            "本机进度".into(),
        )
    } else if let Some(id) = action.strip_prefix("choose.") {
        let v = result.heads.iter().find(|v| v.id == id)?;
        (
            Operation::Choose {
                ticket,
                version: Some(v.id.clone()),
            },
            summary(v),
        )
    } else {
        let id = action.strip_prefix("undo.")?;
        let v = result.undo.iter().find(|v| v.id == id)?;
        (
            Operation::Undo {
                ticket,
                version: v.id.clone(),
            },
            summary(v),
        )
    };
    Some(Decision::Resolve(
        op,
        format!("{source}。同步后其他设备也将使用此进度。"),
    ))
}
