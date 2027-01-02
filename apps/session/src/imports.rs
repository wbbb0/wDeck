//! The workflow owns work and storage. Session owns attached importer views,
//! switcher visibility and the version of each offered close action.
use super::*;
use wdeck_workflow::{ClosePolicy, Workflow};

struct View {
    policy: ClosePolicy,
    version: u64,
    open: bool,
    hidden: bool,
    picking: bool,
    origin: Option<String>,
    // The request belongs to this attachment only. A fresh attachment
    // (including a client reconnect) cannot inherit a pending close.
    submitting: bool,
}

#[derive(Default)]
pub(super) struct Views {
    tasks: HashMap<String, View>,
    serial: u64,
}

impl Views {
    pub(super) fn new(workflow: &Workflow) -> Self {
        let mut views = Self::default();
        let _ = views.sync(workflow);
        views
    }

    fn sync(&mut self, workflow: &Workflow) -> Vec<Event> {
        let mut retired = Vec::new();
        self.tasks.retain(|task, view| {
            if !workflow.has_card(task) {
                retired.push(Event::ImportClosed { task: task.clone() });
                return false;
            }
            if view.picking && !workflow.picking(task) {
                retired.push(Event::ImportPickerClosed { task: task.clone() });
            }
            true
        });
        for key in workflow.card_keys() {
            let Some(policy) = workflow.close_policy(key) else {
                continue;
            };
            let picking = workflow.picking(key);
            if let Some(view) = self.tasks.get_mut(key) {
                if view.policy != policy || view.picking != picking {
                    self.serial += 1;
                    view.version = self.serial;
                    view.policy = policy;
                    view.picking = picking;
                    view.hidden &= policy.can_hide;
                }
            } else {
                self.serial += 1;
                self.tasks.insert(
                    key.into(),
                    View {
                        policy,
                        version: self.serial,
                        open: false,
                        hidden: false,
                        picking,
                        origin: None,
                        submitting: false,
                    },
                );
            }
        }
        retired
    }

    pub(super) fn attach(&mut self, key: &str) {
        if let Some(view) = self.tasks.get_mut(key) {
            if !view.open || view.hidden {
                self.serial += 1;
                view.version = self.serial;
            }
            view.open = true;
            view.hidden = false;
        }
    }

    pub(super) fn any_open(&self) -> bool {
        self.tasks.values().any(|view| view.open)
    }

    pub(super) fn disconnected(&mut self) {
        for view in self.tasks.values_mut() {
            view.open = false;
            view.picking = false;
            view.submitting = false;
            view.origin = None;
        }
    }

    fn hidden(&self, key: &str, in_library: bool) -> bool {
        self.tasks
            .get(key)
            .is_some_and(|view| view.hidden || (in_library && !view.open))
    }

    pub(super) fn entered_from_switcher(&mut self, key: &str) {
        if let Some(view) = self.tasks.get_mut(key) {
            view.origin = None;
        }
    }

    pub(super) fn forget_source(&mut self, task: &str) {
        for view in self.tasks.values_mut() {
            if view.origin.as_deref() == Some(task) {
                view.origin = None;
            }
        }
    }

    pub(super) fn origin(&self, key: &str) -> Option<&str> {
        self.tasks.get(key)?.origin.as_deref()
    }

    pub(super) fn mark_submission(&mut self, key: &str) {
        if let Some(view) = self.tasks.get_mut(key) {
            view.submitting = view.open;
        }
    }

    fn take_submission(&mut self, key: &str, synchronous: bool) -> bool {
        self.tasks.get_mut(key).is_some_and(|view| {
            let owns = std::mem::take(&mut view.submitting);
            view.open && (synchronous || owns)
        })
    }

    pub(super) fn restore_unlinked(&mut self, notices: &notices::Notices) -> bool {
        let mut changed = false;
        for (key, view) in &mut self.tasks {
            if view.hidden && !notices.links_to_task(key) {
                self.serial += 1;
                view.version = self.serial;
                view.hidden = false;
                changed = true;
            }
        }
        changed
    }

    fn action(
        &self,
        key: &str,
        policy: ClosePolicy,
        epoch: u64,
        linked: bool,
    ) -> Option<TaskClose> {
        let view = self.tasks.get(key)?;
        if view.hidden || view.policy != policy {
            return None;
        }
        let action = if policy.can_hide && linked {
            ImportClose::HideCard
        } else if policy.action == ImportClose::CloseView && !view.open {
            return None;
        } else {
            policy.action
        };
        Some(TaskClose::Import {
            action,
            version: view.version,
            epoch,
        })
    }
}

impl Core {
    // Startup admission follows core activation, network setup and any
    // outstanding uninstalls, whose directories are not yet stable.
    pub(crate) fn resume_imports(&mut self) -> Result<()> {
        let outcomes = self.workflow.resume_submissions(&self.db)?;
        if !outcomes.is_empty() || self.workflow.busy() {
            self.import_result(outcomes, false)?;
        }
        Ok(())
    }

    pub(super) fn import_hidden(&self, task: &str) -> bool {
        self.imports
            .hidden(task, self.monitor.home_imports.contains_key(task))
    }

    pub(super) fn open_import_view(&mut self, task: &str, details: bool) -> Result<()> {
        if !self.workflow.has_card(task) {
            return Ok(());
        }
        let origin = self
            .focus
            .base()
            .filter(|base| {
                self.focus.confirmed
                    && base.task != task
                    && !self.import_hidden(&base.task)
                    && self.switchable_task(&base.task)
            })
            .map(|base| base.task.clone());
        if let Some(view) = self.imports.tasks.get_mut(task) {
            view.origin = origin;
        }
        if details {
            self.workflow.open_details(task);
        }
        self.go(task)
    }

    pub(super) fn finish_import_request(&mut self, key: &str, synchronous: bool) -> Result<()> {
        if !self.imports.take_submission(key, synchronous) {
            return Ok(());
        }
        if self.focus.confirmed && self.focus.active().is_some_and(|a| a.task == key) {
            self.back_from_app(Role::Import)
        } else {
            // The user may already be editing a different import.
            self.detach_import_view(key)
        }
    }

    // A retry is quiet. It does not recreate a notification the user cleared.
    pub(super) fn refresh_import_notice(&mut self, key: &str) -> Result<bool> {
        if !self.notices.links_to_task(key) {
            return Ok(false);
        }
        let Some(task) = self
            .workflow
            .import_tile_task(key)
            .filter(|t| t.kind == GameTaskKind::Importing)
        else {
            return Ok(false);
        };
        let Some(toast) = self.notices.push_workflow(Toast {
            id: key.into(),
            title: "正在导入".into(),
            body: task.detail,
            ..Default::default()
        }) else {
            return Ok(false);
        };
        if self.overlays.live().is_some_and(|n| n.id == toast.id) {
            self.hide_toast()?;
        }
        Ok(true)
    }

    pub(super) fn restore_unlinked_imports(&mut self) {
        if self.imports.restore_unlinked(&self.notices) {
            self.cards();
        }
    }

    pub(super) fn import_close_action(&self, task: &str) -> Option<TaskClose> {
        let policy = self.workflow.close_policy(task)?;
        // A submitted task has a persistent library entrance. Closing
        // its detail window is never confirmation to cancel the job.
        if self.monitor.home_imports.contains_key(task) {
            let view = self.imports.tasks.get(task)?;
            return (view.open && view.policy == policy).then(|| TaskClose::Import {
                action: ImportClose::CloseView,
                version: view.version,
                epoch: self.ui.epoch(Role::Import).unwrap_or_default(),
            });
        }
        self.imports.action(
            task,
            policy,
            self.ui.epoch(Role::Import).unwrap_or_default(),
            policy.can_hide && self.notices.links_to_task(task),
        )
    }

    pub(super) fn sync_import_views(&mut self) -> bool {
        let mut changed = false;
        for event in self.imports.sync(&self.workflow) {
            let key = match &event {
                Event::ImportClosed { task } => {
                    // A published job can be hidden while its private
                    // staging is reclaimed. Keep its one history row for
                    // the success and any subsequent cleanup issue.
                    if !self.workflow.submitted(task) {
                        changed |= self.notices.retire_task(task);
                    }
                    self.focus.forget(task);
                    self.management.forget_source(task);
                    task
                }
                Event::ImportPickerClosed { task } => task,
                _ => unreachable!(),
            };
            self.local_sources.forget_import(key);
            self.network.forget_import(key);
            self.ui.emit(Role::Import, event);
        }
        changed
    }

    // A window-manager close carries no destructive confirmation. Keep an
    // editable draft intact. Discard/cancel is explicit in the switcher.
    pub(super) fn close_import_window(&mut self, task: &str) -> Result<()> {
        if self.monitor.home_imports.contains_key(task)
            || self
                .workflow
                .close_policy(task)
                .is_some_and(|p| p.action == ImportClose::CloseView)
        {
            self.close_import(task, ImportClose::CloseView)
        } else {
            self.base_closed(task)
        }
    }

    // A committed return or background submission detaches only this
    // projection. Keep a fallback for work without another entrance.
    pub(super) fn detach_import_view(&mut self, task: &str) -> Result<()> {
        let hide = matches!(
            self.import_close_action(task),
            Some(TaskClose::Import {
                action: ImportClose::HideCard,
                ..
            })
        );
        let Some(view) = self.imports.tasks.get_mut(task).filter(|view| view.open) else {
            return Ok(());
        };
        view.hidden = hide;
        self.focus.forget(task);
        self.management.forget_source(task);
        self.close_import(task, ImportClose::CloseView)
    }

    // Switcher confirmations have just been matched against the current
    // complete TaskClose (including connection epoch and version) by close().
    pub(super) fn close_import(&mut self, task: &str, action: ImportClose) -> Result<()> {
        let Some(view) = self.imports.tasks.get_mut(task) else {
            return Ok(());
        };
        match action {
            ImportClose::CancelJob | ImportClose::DiscardDraft => {
                let outcomes = self.workflow.confirm_close(&self.db, task, view.policy)?;
                return self.import_result(outcomes, true);
            }
            ImportClose::HideCard => {
                view.hidden = true;
            }
            ImportClose::CloseView => {
                view.open = false;
                view.submitting = false;
                view.origin = None;
                view.picking = false;
                self.workflow.dismiss_picker(task);
                self.local_sources.forget_import(task);
                self.network.forget_import(task);
                self.ui
                    .emit(Role::Import, Event::ImportClosed { task: task.into() });
                // The next import may already own the grant while the
                // outgoing task is still in last_scene until frame commit.
                if matches!(self.pages.view(Role::Import), Some(pages::View::Import(old)) if old == task)
                {
                    self.pages.forget_client(Role::Import);
                }
            }
        }
        self.base_closed(task)?;
        self.cards();
        self.release_unused_importer();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use wdeck_workflow::Outcome;

    fn add(w: &mut Workflow, db: &Connection) -> Result<String> {
        let out = w.add(db)?;
        let [Outcome::Show(key)] = out.as_slice() else {
            anyhow::bail!("missing draft");
        };
        Ok(key.clone())
    }

    #[test]
    fn close_versions_are_per_task_and_expire_after_disconnect() -> Result<()> {
        let db = Connection::open_in_memory()?;
        let mut w = Workflow::open(&db, "/library".into(), "/art".into())?;
        let a = add(&mut w, &db)?;
        let b = add(&mut w, &db)?;
        let mut views = Views::new(&w);
        views.attach(&a);
        views.attach(&b);
        let policy = w.close_policy(&a).unwrap();
        let old = views.action(&a, policy, 7, false).unwrap();
        let other = views.action(&b, w.close_policy(&b).unwrap(), 7, false);
        assert_ne!(Some(old.clone()), other);
        views.disconnected();
        assert!(!views.any_open());
        views.attach(&a);
        assert_ne!(Some(old), views.action(&a, policy, 8, false));
        w.confirm_close(&db, &a, policy)?;
        assert!(matches!(
            views.sync(&w).as_slice(),
            [Event::ImportClosed { task }] if task == &a
        ));
        assert!(!views.tasks.contains_key(&a));
        assert!(views.tasks.contains_key(&b) && w.has_card(&b));
        assert!(views.sync(&w).is_empty());
        Ok(())
    }

    #[test]
    fn reopened_files_cannot_inherit_older_draft_returns() -> Result<()> {
        let db = Connection::open_in_memory()?;
        let mut w = Workflow::open(&db, "/library".into(), "/art".into())?;
        let key = add(&mut w, &db)?;
        let other = add(&mut w, &db)?;
        let mut views = Views::new(&w);
        views.tasks.get_mut(&key).unwrap().origin = Some(Role::Files.task().into());
        views.tasks.get_mut(&other).unwrap().origin = Some(Role::Home.task().into());
        views.forget_source(Role::Files.task());
        assert_eq!(views.origin(&key), None);
        assert_eq!(views.origin(&other), Some(Role::Home.task()));
        assert!(w.has_card(&key));
        Ok(())
    }

    #[test]
    fn only_the_submitting_attachment_can_close_and_the_last_entrance_survives() -> Result<()> {
        let db = Connection::open_in_memory()?;
        let mut w = Workflow::open(&db, "/library".into(), "/art".into())?;
        let key = add(&mut w, &db)?;
        let other = add(&mut w, &db)?;
        let mut views = Views::new(&w);
        assert!(!views.hidden(&key, false));
        assert!(views.hidden(&key, true));
        views.attach(&key);
        views.attach(&other);
        assert!(!views.hidden(&key, true));
        views.mark_submission(&key);
        assert!(!views.take_submission(&other, false));
        assert!(views.take_submission(&key, false));
        assert!(!views.take_submission(&key, false));
        views.mark_submission(&key);
        views.disconnected();
        assert!(views.hidden(&key, true));
        assert!(!views.hidden(&key, false));
        views.attach(&key);
        assert!(!views.take_submission(&key, false));
        assert!(views.take_submission(&key, true));
        Ok(())
    }

    #[test]
    fn hiding_requires_a_live_backlink_and_never_parks_work() -> Result<()> {
        let db = Connection::open_in_memory()?;
        let open = || Workflow::open(&db, "/library".into(), "/art".into());
        let key = add(&mut open()?, &db)?;
        let phase = |step: &str| -> Result<Workflow> {
            db.execute(
                "UPDATE workflow_tasks SET data=json_set(data, '$.step', ?1) WHERE task_key=?2",
                rusqlite::params![step, &key],
            )?;
            open()
        };
        let done = phase("Done")?;
        let mut views = Views::new(&done);
        let policy = done.close_policy(&key).unwrap();
        let mut notices = notices::Notices::open(PathBuf::new(), false);
        assert!(views.action(&key, policy, 1, false).is_none());
        views.attach(&key);
        assert!(matches!(
            views.action(&key, policy, 1, false),
            Some(TaskClose::Import {
                action: ImportClose::CloseView,
                ..
            })
        ));
        let notice = notices.push(Toast {
            id: key.clone(),
            title: "完成".into(),
            ..Default::default()
        });
        assert!(matches!(
            views.action(&key, policy, 1, notices.links_to_task(&key)),
            Some(TaskClose::Import {
                action: ImportClose::HideCard,
                ..
            })
        ));
        views.tasks.get_mut(&key).unwrap().hidden = true;
        assert!(views.hidden(&key, false) && done.has_card(&key));
        assert!(!views.restore_unlinked(&notices));
        assert_eq!(notices.task(&notice.id), Some(key.clone()));
        views.attach(&key);
        assert!(!views.hidden(&key, false));
        views.tasks.get_mut(&key).unwrap().hidden = true;
        notices.retire_task(&key);
        assert!(views.restore_unlinked(&notices));
        assert!(!views.hidden(&key, false));
        views.tasks.get_mut(&key).unwrap().hidden = true;
        let review = phase("Review")?;
        assert!(views.sync(&review).is_empty());
        assert!(!views.hidden(&key, false));
        assert!(views.action(&key, policy, 1, true).is_none());
        assert!(review.has_card(&key));
        Ok(())
    }
}
