//! Optional, read-only plan checks run outside the lane that owns file writes.
//! A blocked filesystem call can outlive its ticket. Keep its slot until it
//! actually returns and discard any late result, even after a draft is reused.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use storage::ImportPreview;

const LIMIT: usize = 2;

#[derive(Default)]
pub(super) struct Previews {
    slots: Arc<AtomicUsize>,
    active: Option<(u64, Cancellation)>,
}
struct Slot(Arc<AtomicUsize>);
impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Previews {
    pub(super) fn invalidate(&mut self) {
        if let Some((_, cancel)) = self.active.take() {
            cancel.cancel();
        }
    }
    pub(super) fn retire(&mut self, ticket: u64) {
        if self.active.as_ref().is_some_and(|(t, _)| *t == ticket) {
            self.invalidate();
        }
    }
    fn start(
        &mut self,
        send: Sender<WorkerEvent>,
        ticket: u64,
        epoch: u64,
        timeout: Duration,
        read: impl FnOnce(Cancellation) -> ImportPreview + Send + 'static,
    ) -> std::io::Result<()> {
        self.invalidate();
        // The actor is the only producer. Workers can only return slots.
        if self.slots.fetch_add(1, Ordering::AcqRel) >= LIMIT {
            self.slots.fetch_sub(1, Ordering::AcqRel);
            return Err(std::io::Error::other("preview lane full"));
        }
        let slot = Slot(self.slots.clone());
        let cancel = Cancellation::default();
        let worker = cancel.clone();
        let (tx, rx) = crossbeam_channel::bounded(1);
        std::thread::Builder::new()
            .name("import-preview".into())
            .spawn(move || {
                let result = read(worker);
                drop(slot);
                let _ = tx.send(result);
            })?;
        let deadline = cancel.clone();
        let monitor = std::thread::Builder::new()
            .name("preview-deadline".into())
            .spawn(move || {
                let preview = rx.recv_timeout(timeout).ok();
                if preview.is_none() {
                    deadline.cancel();
                }
                let _ = send.send(WorkerEvent {
                    key: DRAFT_TASK.into(),
                    completion: Completion::Preview(ticket, epoch, preview),
                });
            });
        if let Err(e) = monitor {
            cancel.cancel();
            return Err(e);
        }
        self.active = Some((ticket, cancel));
        Ok(())
    }
}
impl Drop for Previews {
    fn drop(&mut self) {
        self.invalidate();
    }
}

impl Workflow {
    pub(super) fn preview_plan(&mut self, key: &str) -> Result<Vec<Outcome>> {
        ensure!(key == DRAFT_TASK, "only a draft can preview a source");
        let task = &self.tasks[key];
        let source = task
            .source
            .clone()
            .ok_or_else(|| anyhow!("select a source"))?;
        let root = task.root.clone();
        let expected = selected_source_kind(task).ok_or_else(|| anyhow!(RESELECT_SOURCE))?;
        let move_roots = self.move_roots.clone();
        let decoder = self.rar.is_some();
        self.token += 1;
        let ticket = self.token;
        let queued = self.previews.start(
            self.send.clone(),
            ticket,
            self.protection_epoch,
            Duration::from_secs(12),
            move |cancel| {
                storage::preview_import_with_source_kind(
                    &source,
                    &root,
                    &move_roots,
                    decoder,
                    Some(expected),
                    &cancel,
                )
            },
        );
        let task = self.task(key)?;
        task.plan_check = queued.is_ok().then_some(ticket);
        task.preview_plan = None;
        task.message = if queued.is_ok() {
            String::new()
        } else {
            "来源核对繁忙，稍后可重试或继续选择文件".into()
        };
        task.bump();
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::bounded;

    #[test]
    fn source_actions_require_scope_before_dispatch() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = Connection::open_in_memory()?;
        let mut wizard = Workflow::open(&db, temp.path().join("Games"), temp.path().join("art"))?;
        wizard.add(&db)?;
        wizard.task(DRAFT_TASK)?.source = Some(temp.path().join("legacy.exe"));
        assert!(wizard.preview_plan(DRAFT_TASK).is_err());
        assert!(wizard.start(&db, DRAFT_TASK).is_err());
        assert_eq!(wizard.previews.slots.load(Ordering::Acquire), 0);
        assert!(!wizard.busy() && wizard.events().is_empty());
        assert!(storage::list(&db)?.is_empty());
        Ok(())
    }

    #[test]
    fn blocked_reads_expire_without_occupying_the_writer_or_unbounded_retries() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = Connection::open_in_memory()?;
        let mut wizard = Workflow::open(&db, temp.path().join("Games"), temp.path().join("art"))?;
        wizard.add(&db)?;
        let (release, wait) = bounded::<()>(2);
        for ticket in [1, 2] {
            wizard.tasks.get_mut(DRAFT_TASK).unwrap().plan_check = Some(ticket);
            let wait = wait.clone();
            wizard.previews.start(
                wizard.send.clone(),
                ticket,
                0,
                Duration::from_millis(35),
                move |cancel| {
                    let _ = wait.recv_timeout(Duration::from_secs(5));
                    assert!(cancel.is_cancelled());
                    ImportPreview::default()
                },
            )?;
            assert!(!wizard.busy());
            let event = wizard.events().recv_timeout(Duration::from_secs(2))?;
            wizard.handle(&db, event, |_, _, _| unreachable!())?;
            let task = &wizard.tasks[DRAFT_TASK];
            assert!(task.plan_check.is_none() && task.message.contains("超时"));
        }
        assert!(wizard
            .previews
            .start(
                wizard.send.clone(),
                3,
                0,
                Duration::from_secs(1),
                |_| unreachable!()
            )
            .is_err());
        wizard.cancel(&db, DRAFT_TASK)?;
        wizard.add(&db)?;
        let new_id = wizard.draft_id();
        release.send(())?;
        release.send(())?;
        for _ in 0..100 {
            if wizard.previews.slots.load(Ordering::Acquire) == 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(wizard.previews.slots.load(Ordering::Acquire), 0);
        assert!(wizard.events().is_empty());
        assert_eq!(wizard.draft_id(), new_id);
        assert!(wizard.tasks[DRAFT_TASK].preview_plan.is_none());
        Ok(())
    }
    #[test]
    fn rejected_root_write_preserves_draft_and_locations() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = Connection::open_in_memory()?;
        let root = tmp.path().join("old");
        let mut w = Workflow::open(&db, root.clone(), tmp.path().join("art"))?;
        w.add(&db)?;
        let next = tmp.path().join("new");
        let rev = w.tasks[DRAFT_TASK].revision;
        assert!(w
            .save_root("/".into(), |_| panic!("invalid path cannot be persisted"))
            .is_err());
        assert!(w
            .save_root(next.clone(), |_| anyhow::bail!("full"))
            .is_err());
        assert_eq!(w.root(), root);
        assert_eq!(w.tasks[DRAFT_TASK].root, root);
        assert_eq!(w.tasks[DRAFT_TASK].revision, rev);
        w.save_root(next.clone(), |path| {
            assert_eq!(path, next);
            Ok(())
        })?;
        assert_eq!(w.root(), next);
        assert_eq!(w.tasks[DRAFT_TASK].root, next);
        Ok(())
    }
}
