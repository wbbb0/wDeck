//! An instance is an entry in the task switcher, independent of both the
//! owning process and any installation the service is operating on.
use super::*;
use pages::View;
use uuid::Uuid;

struct Instance {
    role: Role,
    install: Option<Uuid>,
    origin: Option<String>,
}

struct Entry {
    task: String,
    view: Option<View>,
    origin: Option<String>,
}

#[derive(Default)]
pub(super) struct Instances {
    live: HashMap<String, Instance>,
    // Only an explicit cross-application entry carries a return path. Focus
    // acquisition can span several turns while a cold host is starting.
    entry: Option<Entry>,
    // Home is a permanent root, not a live task card. Only its Hidden
    // sheet can be called from a management application.
    hidden_origin: Option<String>,
}

impl Instances {
    fn resolve(&mut self, kind: ManagementKind, install: Option<Uuid>) -> Result<String> {
        let role = Role::App(kind);
        ensure!(
            matches!(role.instance_policy(), InstancePolicy::PerInstallation) == install.is_some(),
            "wrong instance key"
        );
        if let Some((task, _)) = self
            .live
            .iter()
            .find(|(_, item)| item.role == role && item.install == install)
        {
            return Ok(task.clone());
        }
        let task = format!("app:{}", Uuid::new_v4());
        self.live.insert(
            task.clone(),
            Instance {
                role,
                install,
                origin: None,
            },
        );
        Ok(task)
    }

    pub(super) fn role(&self, task: &str) -> Option<Role> {
        self.live.get(task).map(|item| item.role)
    }

    pub(super) fn abandon_other_entry(&mut self, task: &str) {
        if self.entry.as_ref().is_some_and(|e| e.task != task) {
            self.entry = None;
        }
    }

    fn forget(&mut self, task: &str) -> Option<Instance> {
        if self.entry.as_ref().is_some_and(|e| e.task == task) {
            self.entry = None;
        }
        self.forget_source(task);
        self.live.remove(task)
    }

    pub(super) fn entering_hidden(&self) -> bool {
        self.destination(Role::Home.task()) == Some(View::Hidden)
    }

    pub(super) fn forget_hidden_origin(&mut self) {
        self.hidden_origin = None;
    }

    pub(super) fn forget_source(&mut self, task: &str) {
        if self.hidden_origin.as_deref() == Some(task) {
            self.forget_hidden_origin();
        }
        if let Some(e) = self
            .entry
            .as_mut()
            .filter(|e| e.origin.as_deref() == Some(task))
        {
            e.origin = None;
        }
        for item in self
            .live
            .values_mut()
            .filter(|item| item.origin.as_deref() == Some(task))
        {
            item.origin = None;
        }
    }

    fn set_origin(&mut self, task: &str, mut origin: Option<String>) {
        if task == Role::Home.task() {
            // Home -> Settings -> Hidden is a valid round trip. The sheet
            // closes on return, so it is not an ancestor in the task graph.
            self.hidden_origin = origin;
            return;
        }
        if origin.as_deref() == Some(task) {
            return;
        }
        // Returning to an ancestor completes that part of the call chain.
        let mut next = origin.as_deref();
        while let Some(id) = next {
            if id == task {
                origin = None;
                break;
            }
            next = self.live.get(id).and_then(|i| i.origin.as_deref());
        }
        if let Some(item) = self.live.get_mut(task) {
            item.origin = origin;
        }
    }

    // Only an accepted frame changes the return chain. During presentation
    // Focus::base() refers to the candidate, not the last committed task.
    pub(super) fn commit(&mut self, task: &str, previous: Option<&str>) {
        let entry = self.entry.take().filter(|entry| entry.task == task);
        if let Some(entry) = entry {
            self.set_origin(task, entry.origin);
        } else if previous != Some(task) {
            self.set_origin(task, None);
        }
    }

    fn take_source(&mut self, task: &str) -> Option<String> {
        if task == Role::Home.task() {
            return self.hidden_origin.take();
        }
        self.live.get_mut(task)?.origin.take()
    }
}

impl Core {
    pub(crate) fn management_install(&self, role: Role) -> Option<Uuid> {
        let task = self.pages.management_task(role)?;
        self.management.live.get(task).filter(|item| item.role == role)?.install
    }

    fn managed_install_exists(&self, role: Role, id: Uuid) -> Result<bool> {
        Ok(self.games.iter().any(|game| game.install.id == id)
            || (role == Role::App(ManagementKind::Saves)
                && db::detached_get(&self.db, &id.to_string())?.is_some()))
    }

    pub(crate) fn abandon_management_entry(&mut self, keep: &str) {
        let view = self.management.entry.as_ref()
            .filter(|e| e.task != keep && self.management.role(&e.task) == Some(pages::STORAGE))
            .and_then(|e| e.view.clone());
        self.management.abandon_other_entry(keep);
        if let Some(view) = view {
            self.abandon_storage_entry(&view);
        }
    }

    pub(super) fn open_hidden_games(&mut self, role: Role) -> Result<()> {
        let Some(active) = self.focus.active().filter(|active| {
            self.focus.confirmed
                && active.role == Some(role)
                && self.management.role(&active.task) == Some(role)
                && self.switchable_task(&active.task)
        }) else {
            return Ok(());
        };
        let home = Role::Home.task();
        self.abandon_management_entry("")?;
        self.management.entry = Some(Entry {
            task: home.into(),
            view: Some(View::Hidden),
            origin: Some(active.task),
        });
        if let Err(error) = self.go(home) {
            self.abandon_management_entry("")?;
            return Err(error);
        }
        Ok(())
    }

    pub(super) fn leave_hidden_games(&mut self) -> Result<()> {
        let Some(origin) = self
            .management
            .hidden_origin
            .as_ref()
            .filter(|task| self.management.role(task).is_some() && self.switchable_task(task))
            .cloned()
        else {
            return self.pop(Role::Home);
        };
        // Keep the sheet until the caller actually presents. A failed return
        // still has its original grant and can be attempted again.
        self.management.returning = Some((Role::Home.task().into(), origin.clone()));
        self.resume_management_source(&origin)
    }

    pub(super) fn finish_app_return(&mut self, task: &str) -> Result<()> {
        let close_hidden = self
            .management
            .returning
            .as_ref()
            .is_some_and(|(from, target)| from == Role::Home.task() && target == task);
        self.management.finish_return(task);
        if task != Role::Home.task() {
            self.management.forget_hidden_origin();
        }
        if close_hidden && self.pages.view(Role::Home) == Some(View::Hidden) {
            self.pop(Role::Home)?;
        }
        Ok(())
    }

    pub(crate) fn resume_file_owner(&mut self, task: &str) -> Result<()> {
        if self.management.role(task).is_some() {
            self.management.entry = Some(Entry {
                task: task.to_owned(), view: None, origin: Some(task.to_owned()),
            });
        }
        self.go(task)
    }

    pub(crate) fn open_management(
        &mut self,
        kind: ManagementKind,
        install: Option<Uuid>,
        view: Option<View>,
    ) -> Result<()> {
        if let Some(id) = install {
            ensure!(
                self.managed_install_exists(Role::App(kind), id)?,
                "installation missing"
            );
        }
        let task = self.management.resolve(kind, install)?;
        if self.management.entry.as_ref().is_some_and(|e| e.task != task || e.view != view) {
            self.abandon_management_entry("");
        }
        let origin = self
            .focus
            .base()
            .filter(|_| self.focus.confirmed)
            .filter(|base| self.switchable_task(&base.task))
            .map(|base| base.task.clone());
        self.management.entry = Some(Entry {
            task: task.clone(),
            view,
            origin,
        });
        self.go(&task)
    }

    pub(super) fn present_management(&mut self, role: Role, task: &str) -> Result<()> {
        ensure!(
            self.management.role(task) == Some(role),
            "retired application"
        );
        if let Some(install) = self.management.live[task].install {
            ensure!(
                self.managed_install_exists(role, install)?,
                "retired installation"
            );
        }
        if role != pages::SETTINGS {
            let generation = self.monitor.frame.as_ref().map(|_| self.focus.epoch);
            self.pages.bind_tool(role, task, generation);
        }
        let mut view = self.management.entry.as_mut()
            .filter(|entry| entry.task == task)
            .and_then(|entry| entry.view.take());
        if view.is_none() && role == pages::SETTINGS && self.pages.view(role).is_none() {
            view = Some(View::System(SettingsCategory::Network));
        }
        if let Some(view) = view {
            self.enter_management_page(role, view)?;
        } else {
            if role == pages::SETTINGS {
                self.restore_settings_device_view()?;
                self.replay(role);
            } else {
                ensure!(self.pages.view(role).is_some(), "missing application work");
                self.render_page(role)?;
            }
        }
        Ok(())
    }

    pub(crate) fn return_from_management(&mut self, role: Role) -> Result<()> {
        let Some(active) = self
            .focus
            .active()
            .filter(|t| t.role == Some(role) && self.management.role(&t.task) == Some(role))
        else {
            return Ok(());
        };
        let origin = self
            .management
            .take_source(&active.task)
            .filter(|task| self.switchable_task(task));
        if let Some(task) = &origin {
            if self.management.role(task).is_some() {
                self.management.entry = Some(Entry {
                    task: task.clone(),
                    view: None,
                    origin: Some(task.clone()),
                });
            }
        }
        self.go(origin.as_deref().unwrap_or("home"))
    }

    pub(super) fn management_cards(&self) -> impl Iterator<Item = Card> + '_ {
        self.management.live.iter().map(|(task, item)| {
            let subtitle = item
                .install
                .and_then(|id| self.games.iter().find(|g| g.install.id == id))
                .map(|g| g.install.name.clone())
                .unwrap_or_default();
            Card {
                id: task.clone(),
                title: item.role.caption().into(),
                subtitle,
                close: Some(TaskClose::Internal {
                    label: "关闭".into(),
                }),
                ..Default::default()
            }
        })
    }

    pub(super) fn close_management(&mut self, task: &str) -> Result<()> {
        if self.management.entry.as_ref().is_some_and(|e| e.task == task) {
            self.abandon_management_entry("");
        }
        let Some(item) = self.management.forget(task) else {
            return Ok(());
        };
        self.focus.forget(task);
        let role = item.role;
        self.release_tool_task(role, task);
        let current = self.owner_task().as_deref() == Some(task);
        if !self.management.live.values().any(|i| i.role == role) {
            self.forget_page_client(role)?;
            if current {
                self.remove_after.insert(role);
            } else {
                self.retire_client(role);
            }
        }
        if current {
            self.base_closed(task)?;
        }
        Ok(())
    }

    pub(super) fn lost_management(&mut self, role: Role) -> Result<()> {
        let retired: Vec<_> = self
            .management
            .live
            .iter()
            .filter(|(_, i)| i.role == role)
            .map(|(task, _)| task.clone())
            .collect();
        for task in retired {
            if self.management.entry.as_ref().is_some_and(|e| e.task == task) {
                self.abandon_management_entry("");
            }
            self.release_tool_task(role, &task);
            self.focus.forget(&task);
            self.management.forget(&task);
        }
        self.remove_after.remove(&role);
        self.forget_page_client(role)?;
        self.cards();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_ids_are_scoped_to_live_instances_and_cannot_be_reused() -> Result<()> {
        let mut live = Instances::default();
        let install = Uuid::new_v4();
        let a = live.resolve(ManagementKind::Game, Some(install))?;
        let b = live.resolve(ManagementKind::Game, Some(Uuid::new_v4()))?;
        let saves = live.resolve(ManagementKind::Saves, Some(install))?;
        assert_ne!(a, b);
        assert_ne!(a, saves);
        assert_eq!(a, live.resolve(ManagementKind::Game, Some(install))?);
        assert!(live.resolve(ManagementKind::Game, None).is_err());
        assert!(live
            .resolve(ManagementKind::Settings, Some(install))
            .is_err());
        assert_eq!(live.role("app:settings"), None);
        live.set_origin(&saves, Some(a.clone()));
        live.forget(&a);
        assert_eq!(live.role(&a), None);
        assert!(live.take_source(&saves).is_none());
        assert_ne!(a, live.resolve(ManagementKind::Game, Some(install))?);
        assert!(live.role(&b).is_some());
        Ok(())
    }

    #[test]
    fn hidden_sheet_preserves_its_callers_origin_until_the_return_commits() -> Result<()> {
        let mut live = Instances::default();
        let home = Role::Home.task();
        let settings = live.resolve(ManagementKind::Settings, None)?;
        live.set_origin(&settings, Some(home.into()));
        live.entry = Some(Entry {
            task: home.into(),
            origin: Some(settings.clone()),
            view: Some(View::Hidden),
        });
        assert!(live.entering_hidden());
        assert!(live.hidden_origin.is_none());
        live.commit(home, Some(&settings));
        assert_eq!(live.hidden_origin.as_ref(), Some(&settings));
        live.returning = Some((home.into(), settings.clone()));
        let _ = live.abandon_other_entry(home);
        live.commit(home, Some(home));
        assert_eq!(live.hidden_origin.as_ref(), Some(&settings));
        live.returning = Some((home.into(), settings.clone()));
        live.finish_return(&settings);
        assert!(live.hidden_origin.is_none());
        assert_eq!(live.take_source(&settings).as_deref(), Some(home));
        live.set_origin(home, Some(settings.clone()));
        live.commit(home, Some("files"));
        assert!(live.hidden_origin.is_none(), "ordinary switch");
        live.set_origin(home, Some(settings.clone()));
        live.forget(&settings);
        assert!(live.hidden_origin.is_none(), "retired caller");
        Ok(())
    }

    #[test]
    fn only_a_committed_entry_changes_an_explicit_return_path() -> Result<()> {
        let mut live = Instances::default();
        let task = live.resolve(ManagementKind::Settings, None)?;
        live.set_origin(&task, Some("files".into()));
        live.entry = Some(Entry {
            task: task.clone(),
            origin: Some("new".into()),
            view: None,
        });
        live.abandon_other_entry("files");
        live.commit(&task, Some(&task));
        assert_eq!(live.live[&task].origin.as_deref(), Some("files"));
        live.commit(&task, Some("other application"));
        assert!(live.take_source(&task).is_none());
        live.entry = Some(Entry {
            task: task.clone(),
            origin: Some("game".into()),
            view: None,
        });
        live.commit(&task, Some("game"));
        assert_eq!(live.take_source(&task).as_deref(), Some("game"));
        Ok(())
    }

    #[test]
    fn returning_to_an_ancestor_cannot_loop_and_ordinary_switches_do_not_retarget() -> Result<()> {
        let mut live = Instances::default();
        let a = live.resolve(ManagementKind::Settings, None)?;
        let b = live.resolve(ManagementKind::Storage, None)?;
        let c = live.resolve(ManagementKind::Updates, None)?;
        live.set_origin(&b, Some(a.clone()));
        live.set_origin(&c, Some(b.clone()));
        live.set_origin(&a, Some(c.clone()));
        assert!(live.take_source(&a).is_none());
        live.entry = Some(Entry {
            task: b.clone(),
            origin: Some(a.clone()),
            view: Some(View::Storage),
        });
        live.abandon_other_entry(&c);
        assert!(live.entry.is_none());
        assert_eq!(live.take_source(&c), Some(b));
        assert!(live.take_source(&c).is_none());
        Ok(())
    }
}
