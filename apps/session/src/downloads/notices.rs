//! Derive download notices from session-owned task transitions. The shelf
//! retains presentation history, never execution permission or file paths.
use super::{Op, Problem, Task};
use crate::{
    notices::{DownloadAction as Action, Notices},
    pages::{
        self,
        download::{amount, files, speed},
    },
    Core,
};
use anyhow::{ensure, Result};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use uuid::Uuid;
use wdeck_protocol::Toast;

type Key = (Uuid, u64);
fn key(t: &Task) -> Key {
    (t.id(), t.record.attempt)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Pending,
    Paused(u64),
    Complete,
    Failed(Problem, u64),
}

struct Seen {
    attempt: u64,
    phase: Phase,
    present: bool,
}

struct Summary {
    id: String,
    next: Instant,
}

#[derive(Default)]
pub(crate) struct State {
    known: HashMap<Uuid, Seen>,
    observing: bool,
    summary: Option<Summary>,
    batch: Vec<(Key, bool)>,
    due: Option<Instant>,
}

#[derive(Default)]
struct Changes {
    changed: bool,
    banner: Option<Toast>,
}

impl Changes {
    fn posted(&mut self, toast: Toast, banner: bool) {
        self.changed = true;
        if banner {
            self.banner = Some(toast);
        }
    }
}

impl State {
    pub(crate) fn pending(&self, live: bool) -> bool {
        self.due.is_some() || self.summary.is_some() || self.observing != live
    }
    fn observe(
        &mut self,
        notices: &mut Notices,
        task: &Task,
        background: bool,
        now: Instant,
        changes: &mut Changes,
    ) {
        let (id, attempt) = key(task);
        let phase = if task.done() {
            Phase::Complete
        } else if let Some(problem) = task
            .record
            .problem
            .filter(|_| !task.live() && !task.record.remove)
        {
            Phase::Failed(problem, task.token)
        } else if !task.live() {
            Phase::Paused(task.token)
        } else {
            Phase::Pending
        };
        let next = Seen {
            attempt,
            phase,
            present: true,
        };
        if let Some(old) = self.known.insert(id, next) {
            if old.attempt == attempt && old.phase == phase {
                return;
            }
            if matches!(old.phase, Phase::Complete | Phase::Failed(..)) {
                changes.changed |= notices.retire_download((id, old.attempt));
            }
            if old.phase == Phase::Paused(task.token)
                && matches!(
                    phase,
                    Phase::Failed(Problem::RequestUsed | Problem::Restart, _)
                )
            {
                return;
            }
        } else if task.token == 0 && !task.live() {
            // Loaded history must not play back at startup or on reopen.
            return;
        }
        match phase {
            Phase::Complete => {
                self.due.get_or_insert(now + Duration::from_secs(3));
                self.batch.push(((id, attempt), background));
            }
            Phase::Failed(reason, _) => {
                let body = format!("{} · {}", task.record.name, reason.label());
                let toast =
                    notices.download("下载需要处理", &body, vec![Action::Details((id, attempt))]);
                changes.posted(toast, background);
            }
            Phase::Pending | Phase::Paused(_) => (),
        }
    }

    fn completions(
        &mut self,
        notices: &mut Notices,
        downloads: &super::State,
        now: Instant,
        background: bool,
        changes: &mut Changes,
    ) {
        if self.due.is_none_or(|when| now < when) {
            return;
        }
        self.due = None;
        self.batch.retain(|&(target, _)| {
            downloads
                .get(target.0)
                .is_some_and(|task| key(task) == target && task.done())
        });
        let banner = background && self.batch.iter().any(|&(_, was_background)| was_background);
        let toast = match self.batch.as_slice() {
            [] => return,
            &[(target, _)] => {
                let task = downloads.get(target.0).unwrap();
                let body = format!("{} · {}", task.record.name, amount(task.record.bytes));
                let actions = vec![Action::Details(target), Action::Locate(target)];
                notices.download("下载完成", &body, actions)
            }
            batch => notices.download(
                &format!("{} 项下载完成", batch.len()),
                "",
                vec![Action::Completed(batch.iter().map(|&(id, _)| id).collect())],
            ),
        };
        self.batch.clear();
        changes.posted(toast, banner);
    }

    fn summary(
        &mut self,
        notices: &mut Notices,
        downloads: &super::State,
        background: bool,
        now: Instant,
    ) -> bool {
        if !downloads.live || downloads.count() == 0 {
            return self
                .summary
                .take()
                .is_some_and(|old| notices.end_download_summary(&old.id));
        }
        if self
            .summary
            .as_ref()
            .map_or(!background, |old| now < old.next)
        {
            return false;
        }
        let targets: Vec<_> = downloads.tasks.iter().filter(|t| t.live()).collect();
        let running = targets
            .iter()
            .filter(|t| matches!(t.op, Op::Opening | Op::Fetch))
            .count();
        let mut body = if running == 0 {
            format!("{} 项等待或保存中", targets.len())
        } else {
            format!("{running} 项下载中 · {}", speed(downloads.speed()))
        };
        if let &[only] = targets.as_slice() {
            if let Some(total) = only.record.total.filter(|n| *n > 0) {
                let percent = u128::from(only.bytes().min(total)) * 100 / u128::from(total);
                body.push_str(&format!(" · {percent}%"));
            }
        }
        let buttons = vec![
            Action::Open,
            Action::Pause(targets.into_iter().map(key).collect()),
        ];
        let next = now + Duration::from_secs(1);
        if let Some(old) = &mut self.summary {
            old.next = next;
            notices.update_download_summary(&old.id, body, buttons)
        } else {
            let toast = notices.download("下载管理", &body, buttons);
            self.summary = Some(Summary { id: toast.id, next });
            true
        }
    }

    fn refresh(
        &mut self,
        notices: &mut Notices,
        downloads: &super::State,
        front: bool,
        now: Instant,
    ) -> Changes {
        let mut changes = Changes::default();
        if !downloads.live && !self.observing && self.due.is_none() && self.summary.is_none() {
            return changes;
        }
        let background = !front && downloads.accepting();
        if downloads.live || self.observing {
            // A publish already handed to storage can complete after the
            // instance is closed. Observe it through its terminal callback.
            self.observing = downloads.live || downloads.busy();
            for task in &downloads.tasks {
                self.observe(notices, task, background, now, &mut changes);
            }
            self.known.retain(|id, seen| {
                if std::mem::take(&mut seen.present) {
                    return true;
                }
                changes.changed |= notices.retire_download((*id, seen.attempt));
                false
            });
        }
        changes.changed |= self.summary(notices, downloads, background, now);
        self.completions(notices, downloads, now, !front, &mut changes);
        changes
    }
}

impl Core {
    pub(crate) fn refresh_download_notices(&mut self) -> Result<()> {
        let front = self.focus.valid(self.focus.epoch, pages::DOWNLOADS);
        let changes = self.download_notices.refresh(
            &mut self.notices,
            &self.downloads,
            front,
            Instant::now(),
        );
        if let Some(banner) = changes.banner {
            self.toast(banner);
        }
        if changes.changed {
            self.update_notices()?;
        }
        Ok(())
    }

    pub(crate) fn download_notice_action(&mut self, action: Action) -> Result<()> {
        use files::DownloadAction as FileAction;
        let target = match action {
            Action::Open => return self.show_download(None),
            Action::Firefox(id) => {
                // Leave an in-progress edit, confirmation or file delegation intact.
                let list = matches!(
                    self.pages.view_ref(pages::DOWNLOADS),
                    None | Some(pages::View::Download(pages::download::Screen::List))
                );
                return self.show_download(list.then_some(id));
            }
            Action::Browser(id, _) => return self.open_browser_offer(id),
            Action::Completed(batch) => {
                let Some((id, _)) = batch.into_iter().rev().find(|k| {
                    self.downloads
                        .get(k.0)
                        .is_some_and(|t| key(t) == *k && t.done())
                }) else {
                    return self.update_notices();
                };
                return self.show_download(Some(id));
            }
            Action::Pause(ref targets) => {
                ensure!(
                    self.downloads.accepting()
                        && !targets.is_empty()
                        && self
                            .downloads
                            .tasks
                            .iter()
                            .filter(|t| t.live())
                            .map(key)
                            .eq(targets.iter().copied()),
                    "下载队列已变化"
                );
                self.downloads.pause(None);
                return self.refresh_download_notices();
            }
            Action::Details(k) | Action::Locate(k) => k,
        };
        let Some(task) = self
            .downloads
            .get(target.0)
            .filter(|t| key(t) == target && !t.record.remove)
        else {
            return self.update_notices();
        };
        if matches!(action, Action::Details(_)) {
            return self.show_download(Some(target.0));
        }
        ensure!(!task.active(), "正在核实下载文件");
        ensure!(task.done(), "下载文件未就绪");
        // The file route independently verifies the published identity on a
        // worker. Do not infer file ownership from the path or the suffix.
        self.download_file(target.0, FileAction::Locate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db, downloads::State as Queue, notices::Effect};
    use rusqlite::Connection;
    use std::path::PathBuf;
    use wdeck_storage::downloads::Destination;

    fn fixture(count: usize) -> (Queue, tempfile::TempDir) {
        let db = Connection::open_in_memory().unwrap();
        db::configure(&db).unwrap();
        let mut queue = Queue::load(&db).unwrap();
        queue.live = true;
        let root = tempfile::tempdir().unwrap();
        for index in 0..count {
            queue
                .add(
                    &db,
                    "https://example.invalid/a?private=excluded",
                    &format!("游戏{index}.zip"),
                    Destination::select(root.path()).unwrap(),
                    true,
                )
                .unwrap();
        }
        (queue, root)
    }

    fn complete(task: &mut Task) {
        let (stage, file) = task
            .record
            .dest
            .create(task.id(), task.record.attempt)
            .unwrap();
        drop(file);
        let plan = stage.plan(&task.record.name, 0).unwrap();
        task.record.published = Some(plan.publish().unwrap());
        task.op = Op::Idle;
    }

    #[test]
    fn background_summary_keeps_arrival_selection_and_dismissal() {
        let (mut queue, _root) = fixture(1);
        let task = &mut queue.tasks[0];
        task.record.total = Some(100);
        task.progress = 10;
        task.op = Op::Fetch;
        let mut notices = Notices::open(PathBuf::new(), false);
        let mut state = State::default();
        let now = Instant::now();
        assert!(!state.refresh(&mut notices, &queue, true, now).changed);
        let changes = state.refresh(&mut notices, &queue, false, now);
        assert!(changes.changed && changes.banner.is_none());
        let page = notices.page(false);
        let field = &page.fields[0];
        assert!(field.detail.contains("10%") && field.notice_new);
        let header = field.key.clone();
        notices.issued(1, 1);
        assert!(notices.presented(1, 1, &header));
        notices.action(page.revision, &header).unwrap();
        queue.tasks[0].progress = 55;
        assert!(
            !state
                .refresh(
                    &mut notices,
                    &queue,
                    false,
                    now + Duration::from_millis(999)
                )
                .changed
        );
        assert!(
            state
                .refresh(&mut notices, &queue, false, now + Duration::from_secs(1))
                .changed
        );
        let latest = notices.page(false);
        assert_eq!(latest.notice_expanded, header);
        assert!(latest.body.contains("55%"));
        assert_eq!(
            latest.field("notices.action.0").unwrap().control,
            wdeck_protocol::Control::Jump
        );
        assert_eq!(
            latest.field("notices.action.1").unwrap().control,
            wdeck_protocol::Control::Action
        );
        assert!(!latest.fields[0].notice_new);
        assert!(notices.action(page.revision, "notices.action.1").is_err());
        assert_eq!(
            notices.action(latest.revision, "notices.action.1").unwrap(),
            Effect::Download(Action::Pause(vec![key(&queue.tasks[0])]))
        );
        notices.action(latest.revision, "notices.close").unwrap();
        queue.tasks[0].progress = 70;
        assert!(
            !state
                .refresh(&mut notices, &queue, false, now + Duration::from_secs(2))
                .changed
        );
        assert!(notices.page(false).fields.is_empty());
        queue.tasks[0].op = Op::Idle;
        queue.close();
        state.refresh(&mut notices, &queue, false, now + Duration::from_secs(3));
        assert!(state.summary.is_none());
    }

    #[test]
    fn group_completed_in_three_seconds_and_keep_history_after_close() {
        if !crate::test_process::isolated().unwrap() {
            return;
        }
        let (mut queue, _root) = fixture(2);
        let mut notices = Notices::open(PathBuf::new(), false);
        let mut state = State::default();
        let now = Instant::now();
        state.refresh(&mut notices, &queue, false, now);
        complete(&mut queue.tasks[0]);
        assert!(state
            .refresh(&mut notices, &queue, false, now)
            .banner
            .is_none());
        complete(&mut queue.tasks[1]);
        state.refresh(&mut notices, &queue, false, now + Duration::from_secs(1));
        queue.close();
        let changes = state.refresh(&mut notices, &queue, false, now + Duration::from_secs(3));
        let banner = changes.banner.unwrap();
        assert_eq!(banner.title, "2 项下载完成");
        assert!(notices.promote(&banner.id, banner.generation));
        let page = notices.page(false);
        assert_eq!(
            notices.action(page.revision, "notices.action.0").unwrap(),
            Effect::Download(Action::Completed(queue.tasks.iter().map(key).collect()))
        );
        assert!(page.field("notices.action.1").is_none());
        assert!(
            !state
                .refresh(&mut notices, &queue, false, now + Duration::from_secs(5))
                .changed
        );
        queue.live = true;
        queue.tasks.remove(0);
        state.refresh(&mut notices, &queue, true, now + Duration::from_secs(6));
        assert!(notices.action(page.revision, "notices.action.0").is_err());
        let fresh = notices.page(false);
        assert_eq!(
            notices.action(fresh.revision, "notices.action.0").unwrap(),
            Effect::Download(Action::Completed(vec![key(&queue.tasks[0])]))
        );
    }

    #[test]
    fn close_observes_pending_publish_without_alerting_paused_single_use() {
        if !crate::test_process::isolated().unwrap() {
            return;
        }
        let (mut queue, _root) = fixture(2);
        let mut notices = Notices::open(PathBuf::new(), false);
        let mut state = State::default();
        let now = Instant::now();
        queue.tasks[0].op = Op::Publish;
        state.refresh(&mut notices, &queue, true, now);
        queue.close();
        state.refresh(&mut notices, &queue, false, now);
        complete(&mut queue.tasks[0]);
        queue.tasks[1].fail(Problem::RequestUsed);
        state.refresh(&mut notices, &queue, false, now);
        assert!(notices.page(false).fields.is_empty());
        queue.live = true;
        let changed = state.refresh(&mut notices, &queue, false, now + Duration::from_secs(3));
        assert!(changed.changed && changed.banner.is_none());
        assert_eq!(notices.page(false).fields[0].label, "下载完成");
    }

    #[test]
    fn foreground_completion_is_quiet_and_removed_file_loses_actions() {
        if !crate::test_process::isolated().unwrap() {
            return;
        }
        let (mut queue, _root) = fixture(1);
        let mut notices = Notices::open(PathBuf::new(), false);
        let mut state = State::default();
        let now = Instant::now();
        state.refresh(&mut notices, &queue, true, now);
        complete(&mut queue.tasks[0]);
        state.refresh(&mut notices, &queue, true, now);
        let changes = state.refresh(&mut notices, &queue, false, now + Duration::from_secs(3));
        assert!(changes.changed && changes.banner.is_none());
        let page = notices.page(false);
        notices.action(page.revision, &page.fields[0].key).unwrap();
        assert_eq!(
            notices
                .page(false)
                .field("notices.action.1")
                .unwrap()
                .control,
            wdeck_protocol::Control::Jump
        );
        assert_eq!(
            notices.action(page.revision, "notices.action.1").unwrap(),
            Effect::Download(Action::Locate(key(&queue.tasks[0])))
        );
        queue.tasks.clear();
        assert!(
            state
                .refresh(&mut notices, &queue, false, now + Duration::from_secs(4))
                .changed
        );
        assert!(notices.action(page.revision, "notices.action.1").is_err());
        assert!(notices.page(false).field("notices.action.1").is_none());
    }

    #[test]
    fn failures_are_edge_triggered_and_older_attempts_cannot_act() {
        let (mut queue, _root) = fixture(1);
        let mut notices = Notices::open(PathBuf::new(), false);
        let mut state = State::default();
        let now = Instant::now();
        state.refresh(&mut notices, &queue, true, now);
        queue.tasks[0].fail(Problem::Network);
        let first = state
            .refresh(&mut notices, &queue, false, now)
            .banner
            .unwrap();
        assert!(first.body.contains("网络连接失败") && !first.body.contains("private"));
        assert!(notices.promote(&first.id, first.generation));
        let old = notices.page(false);
        assert!(
            !state
                .refresh(&mut notices, &queue, false, now + Duration::from_secs(1))
                .changed
        );
        queue.tasks[0].record.attempt += 1;
        let retry = state.refresh(&mut notices, &queue, false, now + Duration::from_secs(2));
        assert!(retry.banner.is_some());
        assert_eq!(retry.banner.unwrap().id, first.id);
        assert!(!notices.active(&first.id, first.generation));
        assert!(notices.action(old.revision, "notices.action.0").is_err());
        let mut restored = State::default();
        assert!(!restored.refresh(&mut notices, &queue, false, now).changed);
    }
}
