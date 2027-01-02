//! The browser owns the transfer. A displayed task is never a storage grant.
use super::*;
use crate::downloads::firefox::model::{Action, Intent, Task as FirefoxTask, TaskState};
use std::path::Path;

pub(super) fn finished(t: &FirefoxTask) -> bool {
    matches!(t.state, TaskState::Completed | TaskState::Cancelled)
}

pub(super) fn attention(t: &FirefoxTask) -> bool {
    !finished(t) && (t.offline || t.state == TaskState::Interrupted || t.error.is_some())
}

pub(super) fn rate(t: &FirefoxTask) -> u64 {
    if t.state == TaskState::Running && !t.offline {
        t.speed
    } else {
        0
    }
}

fn status(t: &FirefoxTask) -> String {
    if t.offline {
        return "等待 Firefox 连接".into();
    }
    if t.pending {
        return "等待 Firefox 确认".into();
    }
    match t.state {
        TaskState::Running if rate(t) > 0 => speed(rate(t)),
        TaskState::Running => "下载中".into(),
        TaskState::Paused => "已暂停".into(),
        TaskState::Interrupted => "已中断".into(),
        TaskState::Completed if !t.exists => "文件不存在".into(),
        TaskState::Completed => "已完成".into(),
        TaskState::Cancelled => "已取消".into(),
    }
}

fn progress(t: &FirefoxTask) -> String {
    let received = amount(t.received);
    if let Some(total) = t.total.filter(|_| !finished(t)) {
        format!("{received} / {}", amount(total))
    } else {
        received
    }
}

fn quick_action(t: &FirefoxTask) -> Option<(&'static str, Action)> {
    if t.offline || t.pending {
        return None;
    }
    match t.state {
        TaskState::Running if t.pause => Some(("暂停", Action::Pause(t.id))),
        TaskState::Paused | TaskState::Interrupted if t.resume => {
            Some(("继续", Action::Resume(t.id)))
        }
        TaskState::Completed if t.locate && t.exists => Some(("定位", Action::Locate(t.id))),
        _ => None,
    }
}

fn quick_presentation(t: &FirefoxTask) -> Option<(&'static str, Option<Navigation>)> {
    quick_action(t).map(|(label, action)| {
        (
            label,
            matches!(action, Action::Locate(_)).then_some(Navigation::Jump),
        )
    })
}

pub(super) fn row(t: &FirefoxTask) -> Field {
    let (label, navigation) = quick_presentation(t).unwrap_or_default();
    let mut f = Field::new(format!("firefox.{}", t.id), &t.name)
        .glyph(glyph(&t.name))
        .note(format!("Firefox · {}", progress(t)))
        .value(status(t))
        .download_with_navigation(t.received, t.total.unwrap_or(0), label, navigation);
    f.control_generation = t.revision;
    if attention(t) {
        f = f.danger();
    }
    f
}

pub(super) fn intent_row(i: &Intent) -> Field {
    Field::new(format!("intent.{}", i.id), &i.name)
        .glyph(glyph(&i.name))
        .note(format!("来自 Firefox · {}", i.origin))
        .value("待确认")
        .download_with_navigation(0, 0, "查看", Some(Navigation::Child))
}

pub(super) fn task_page(t: &FirefoxTask, page: TaskPage) -> Page {
    let active = !t.offline && !t.pending;
    match page {
        TaskPage::Pause if active && t.state == TaskState::Running && t.pause => confirm(
            "暂停 Firefox 下载？",
            "此下载可能无法续传。暂停后可能需要从头下载。",
            "暂停下载",
        ),
        TaskPage::Cancel if active && t.cancel && !finished(t) => confirm(
            "取消 Firefox 下载？",
            "Firefox 将停止此项下载，未完成的进度可能会丢失。",
            "取消下载",
        ),
        TaskPage::Forget if finished(t) && !t.pending => confirm(
            "移除记录？",
            "仅从 wDeck 移除。Firefox 的下载历史和已下载的文件会保留。",
            "移除记录",
        ),
        TaskPage::Menu | TaskPage::Detail => {
            let mut p = Page::new(format!("downloads.firefox.{}", t.id), &t.name);
            if page == TaskPage::Menu {
                p.style = Style::Menu;
                p.note = format!("Firefox · {}", status(t));
            } else {
                p.note = "由 Firefox 管理，wDeck 的限速、并发、代理、目录和分段设置不适用。".into();
                p.path("name", "文件名", Path::new(&t.name));
                p.push(
                    Field::new("status", status(t))
                        .value(progress(t))
                        .readonly(),
                );
                if let Some(error) = &t.error {
                    p.push(Field::new("error", error).danger().readonly());
                }
            }
            if let Some(quick) = quick_presentation(t) {
                p.push(quick_field(quick));
            }
            if active && t.state == TaskState::Completed && t.exists {
                let (import, patch) = files::actions(Path::new(&t.name));
                if import {
                    p.push(
                        Field::new("import", "导入游戏")
                            .jump()
                            .note("重新选择已下载的文件"),
                    );
                }
                if patch {
                    p.push(
                        Field::new("patch", "安装补丁")
                            .jump()
                            .note("重新选择已下载的文件"),
                    );
                }
            }
            if active && t.cancel && !finished(t) {
                p.push(Field::new("cancel", "取消下载").danger());
            }
            if finished(t) && !t.pending {
                p.push(Field::new("forget", "移除记录").danger());
            }
            if p.fields.iter().all(|f| f.disabled) {
                p.push(Field::new("back", "返回"));
            }
            p
        }
        _ => browser::expired(),
    }
}

impl Core {
    fn firefox_task(&self, id: Uuid) -> Option<&FirefoxTask> {
        self.browser_downloads.tasks().iter().find(|t| t.id == id)
    }

    // Follow the same stable task in the detail and menu. A confirmation
    // remains bound to the exact capabilities the user reviewed.
    pub(in crate::pages) fn refresh_firefox_detail(&mut self) {
        let Some(View::Download(Screen::Firefox(
            id,
            generation,
            revision,
            TaskPage::Detail | TaskPage::Menu,
        ))) = self.pages.view_mut(DOWNLOADS)
        else {
            return;
        };
        if let Some(t) = self.browser_downloads.tasks().iter().find(|t| t.id == *id) {
            *generation = t.generation;
            *revision = t.revision;
        }
    }

    pub(super) fn firefox_page(
        &self,
        id: Uuid,
        generation: u64,
        revision: u64,
        page: TaskPage,
    ) -> Page {
        self.firefox_task(id)
            .filter(|t| (t.generation, t.revision) == (generation, revision))
            .map_or_else(browser::expired, |t| task_page(t, page))
    }

    pub(super) fn browser_row_field(
        &mut self,
        key: &str,
        value: &str,
        revision: u64,
    ) -> Result<()> {
        let Some((kind, id)) = key.split_once('.') else {
            return Ok(());
        };
        let Ok(id) = id.parse::<Uuid>() else {
            return Ok(());
        };
        if kind == "intent"
            && !self.download_ui.completed
            && self.browser_downloads.intents().iter().any(|i| i.id == id)
        {
            return self.push(DOWNLOADS, View::Download(Screen::Intent(id)));
        }
        let Some(t) = self.firefox_task(id).filter(|t| {
            kind == "firefox" && t.revision == revision && finished(t) == self.download_ui.completed
        }) else {
            return self.render_page(DOWNLOADS);
        };
        let page = match value {
            "quick" => {
                return self.firefox_field(id, t.generation, revision, TaskPage::Detail, "quick")
            }
            "menu" => TaskPage::Menu,
            "" => TaskPage::Detail,
            _ => return Ok(()),
        };
        self.push(
            DOWNLOADS,
            View::Download(Screen::Firefox(id, t.generation, revision, page)),
        )
    }

    pub(super) fn firefox_field(
        &mut self,
        id: Uuid,
        generation: u64,
        revision: u64,
        page: TaskPage,
        key: &str,
    ) -> Result<()> {
        let Some(t) = self
            .firefox_task(id)
            .filter(|t| (t.generation, t.revision) == (generation, revision))
        else {
            return self.render_page(DOWNLOADS);
        };
        let prompt = |page| View::Download(Screen::Firefox(id, generation, revision, page));
        let action = match (page, key) {
            (TaskPage::Pause, "ok") => Action::Pause(id),
            (TaskPage::Cancel, "ok") => Action::Cancel(id),
            (TaskPage::Forget, "ok") => Action::Forget(id),
            (TaskPage::Detail | TaskPage::Menu, k) => match k {
                "quick" => match quick_action(t) {
                    Some((_, Action::Pause(_))) => {
                        return self.push(DOWNLOADS, prompt(TaskPage::Pause))
                    }
                    Some((_, action)) => action,
                    None => return self.render_page(DOWNLOADS),
                },
                "cancel" => return self.push(DOWNLOADS, prompt(TaskPage::Cancel)),
                "forget" => return self.push(DOWNLOADS, prompt(TaskPage::Forget)),
                "import" => Action::Import(id),
                "patch" => Action::Patch(id),
                _ => return Ok(()),
            },
            _ => return Ok(()),
        };
        self.browser_action(DOWNLOADS, action)?;
        if key == "ok" {
            self.show_list()
        } else {
            self.render_page(DOWNLOADS)
        }
    }

    pub(super) fn browser_intent_page(&self, id: Uuid, s: Screen) -> Page {
        let Some(i) = self.browser_downloads.intents().iter().find(|i| i.id == id) else {
            return browser::expired();
        };
        if matches!(s, Screen::Discard(_)) {
            return confirm(
                "放弃待确认下载？",
                "此请求将从 wDeck 移除，不会开始下载。",
                "放弃",
            );
        }
        let mut p = Page::new(format!("downloads.intent.{id}"), "待确认下载")
            .note("请先核对 Firefox 的下载列表，避免重复下载。");
        p.path("name", "文件名", Path::new(&i.name));
        p.path("origin", "来自 Firefox", Path::new(&i.origin));
        p.push(Field::new("recover", "确认保存位置").jump().primary());
        p.push(Field::new("discard", "放弃下载").danger());
        p
    }

    pub(super) fn browser_intent_field(
        &mut self,
        id: Uuid,
        screen: Screen,
        key: &str,
    ) -> Result<()> {
        if !self.browser_downloads.intents().iter().any(|i| i.id == id) {
            return self.render_page(DOWNLOADS);
        }
        match (screen, key) {
            (Screen::Intent(_), "recover") => self.browser_action(DOWNLOADS, Action::Recover(id)),
            (Screen::Intent(_), "discard") => {
                self.push(DOWNLOADS, View::Download(Screen::Discard(id)))
            }
            (Screen::Discard(_), "ok") => {
                self.browser_action(DOWNLOADS, Action::Discard(id))?;
                self.show_list()
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task() -> FirefoxTask {
        FirefoxTask {
            id: Uuid::new_v4(),
            name: "game.rar".into(),
            revision: 3,
            received: 8192,
            pause: true,
            cancel: true,
            ..Default::default()
        }
    }

    #[test]
    fn native_progress_keeps_the_row_identity_but_a_new_control_revision_revokes_it() {
        let mut t = task();
        let mut old = Page::download_list("", ["下载中", "已完成"], 0);
        let mut ui = Ui {
            focus: Some(t.id),
            focus_serial: 4,
            ..Default::default()
        };
        ui.add_row(&mut old, t.id, row(&t));
        let key = format!("firefox.{}", t.id);
        assert_eq!(old.cursor, key);
        assert_eq!(old.cursor_request, 4);
        assert!(old.accepts(old.revision, &key, "quick"));
        let shown = old.field(&key).unwrap();
        assert!(shown.detail.contains("Firefox") && shown.detail.contains(&amount(8192)));
        assert!(matches!(shown.control, Control::Download { total: 0, .. }));
        let mut next = old.clone();
        t.total = Some(16384);
        t.received += 1024;
        t.speed = 1000;
        *next.fields.last_mut().unwrap() = row(&t);
        assert!(same_list(&old, &next));
        t.revision += 1;
        *next.fields.last_mut().unwrap() = row(&t);
        assert!(!same_list(&old, &next));
        ui.focus = None;
        let mut list = Page::download_list("", ["下载中", "已完成"], 0);
        ui.add_row(&mut list, t.id, row(&t));
        assert!(list.cursor.is_empty());
    }

    #[test]
    fn pause_and_cancel_need_confirmation_and_lose_authority_on_disconnect() {
        let mut t = task();
        for page in [TaskPage::Pause, TaskPage::Cancel] {
            let dialog = task_page(&t, page);
            assert!(dialog.dialog());
            assert_eq!(dialog.cursor, "back");
            assert!(dialog.accepts(dialog.revision, "ok", ""));
        }
        assert!(task_page(&t, TaskPage::Pause).note.contains("无法续传"));
        t.pending = true;
        assert!(quick_action(&t).is_none());
        assert!(task_page(&t, TaskPage::Pause).field("ok").is_none());
        t.pending = false;
        t.offline = true;
        t.speed = 5000;
        assert_eq!(rate(&t), 0);
        assert_eq!(row(&t).value, "等待 Firefox 连接");
        assert!(quick_action(&t).is_none());
        assert!(task_page(&t, TaskPage::Cancel).field("ok").is_none());
        assert!(task_page(&t, TaskPage::Menu).field("cancel").is_none());
    }

    #[test]
    fn only_a_completed_present_file_offers_the_existing_import_and_patch_operations() {
        let mut t = task();
        t.exists = true;
        t.locate = true;
        for page in [TaskPage::Detail, TaskPage::Menu] {
            for (state, exists, name, allowed) in [
                (TaskState::Running, true, "game.rar", false),
                (TaskState::Cancelled, true, "game.rar", false),
                (TaskState::Completed, false, "game.rar", false),
                (TaskState::Completed, true, "game.rar.part", false),
                (TaskState::Completed, true, "game.rar", true),
            ] {
                t.state = state;
                t.exists = exists;
                t.name = name.into();
                let p = task_page(&t, page);
                let shown = row(&t);
                assert_eq!(shown.control.navigation(), Some(Navigation::Child));
                let Control::Download {
                    quick_navigation, ..
                } = shown.control
                else {
                    panic!()
                };
                let locate = state == TaskState::Completed && exists;
                assert_eq!(quick_navigation, locate.then_some(Navigation::Jump));
                if let Some(button) = p.field("quick") {
                    assert_eq!(button.control.navigation(), quick_navigation);
                }
                for key in ["import", "patch"] {
                    assert_eq!(p.accepts(p.revision, key, ""), allowed);
                    if allowed {
                        assert_eq!(p.field(key).unwrap().control, Control::Jump);
                    }
                }
            }
        }
        assert_eq!(quick_action(&t), Some(("定位", Action::Locate(t.id))));
        let forget = task_page(&t, TaskPage::Forget);
        assert!(forget.note.contains("历史") && forget.note.contains("文件"));
    }
}
