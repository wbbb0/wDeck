//! An instance is an entry in the task switcher, independent of both the
//! owning process and any installation the service is operating on.
use super::*;
use pages::View;
use uuid::Uuid;

struct Instance {
    role: Role,
    install: Option<Uuid>,
    origin: Option<String>,
    committed: bool,
}

struct Entry {
    task: String,
    view: Option<View>,
    origin: Option<String>,
}

struct Return {
    from: String,
    target: String,
    close: bool,
    file_tab: Option<(u64, u64)>,
}

impl Return {
    fn resume(from: String, target: &str) -> Self {
        Self {
            from,
            target: target.into(),
            close: false,
            file_tab: None,
        }
    }
}

#[derive(Default)]
pub(super) struct Instances {
    live: HashMap<String, Instance>,
    // Only an explicit cross-application entry carries a return path. Focus
    // acquisition can span several turns while a cold host is starting.
    entry: Option<Entry>,
    // A return may end in Home, Files or an external application. Keep
    // the outgoing origin in place until that exact destination commits.
    returning: Option<Return>,
    // Home is a permanent root, not a live task card. Only its Hidden
    // sheet can be called from a management application.
    hidden_origin: Option<String>,
}

impl Instances {
    fn cards<'a>(&'a self, games: &'a [db::Record]) -> impl Iterator<Item = Card> + 'a {
        self.live.iter().map(move |(task, item)| {
            let role = item.role.caption();
            let name = item
                .install
                .and_then(|id| games.iter().find(|g| g.install.id == id))
                .map(|game| game.install.name.trim())
                .filter(|name| !name.is_empty());
            Card {
                id: task.clone(),
                title: name.map_or_else(|| role.into(), |name| format!("{role} · {name}")),
                close: Some(TaskClose::Internal {
                    label: "关闭".into(),
                }),
                ..Default::default()
            }
        })
    }

    fn existing(&self, role: Role, install: Option<Uuid>) -> Option<&str> {
        self.live.iter().find_map(|(task, item)| {
            (item.role == role && item.install == install).then_some(task.as_str())
        })
    }

    pub(super) fn by_install(&self, role: Role, install: Uuid) -> Option<&str> {
        self.existing(role, Some(install))
    }

    fn resolve(&mut self, kind: ManagementKind, install: Option<Uuid>) -> Result<String> {
        let role = Role::App(kind);
        ensure!(
            matches!(role.instance_policy(), InstancePolicy::PerInstallation) == install.is_some(),
            "wrong instance key"
        );
        if let Some(task) = self.existing(role, install) {
            return Ok(task.to_owned());
        }
        let task = format!("app:{}", Uuid::new_v4());
        self.live.insert(
            task.clone(),
            Instance {
                role,
                install,
                origin: None,
                committed: false,
            },
        );
        Ok(task)
    }

    pub(super) fn install(&self, task: &str) -> Option<Uuid> {
        self.live.get(task)?.install
    }

    pub(super) fn role(&self, task: &str) -> Option<Role> {
        self.live.get(task).map(|item| item.role)
    }

    fn abandon_other_entry(&mut self, keep: &str) -> Option<Entry> {
        if self
            .returning
            .as_ref()
            .is_some_and(|pending| pending.target != keep)
        {
            self.returning = None;
        }
        self.entry.take_if(|entry| entry.task != keep)
    }

    fn finish_return(&mut self, task: &str) -> Option<Return> {
        let pending = self.returning.take().filter(|r| r.target == task)?;
        let _ = self.take_source(&pending.from);
        Some(pending)
    }

    fn destination(&self, task: &str) -> Option<View> {
        self.entry
            .as_ref()
            .filter(|entry| entry.task == task)
            .and_then(|entry| entry.view.clone())
    }

    fn forget(&mut self, task: &str) -> Option<Instance> {
        if self.entry.as_ref().is_some_and(|e| e.task == task) {
            self.entry = None;
        }
        self.forget_source(task);
        self.live.remove(task)
    }

    pub(super) fn entering_game(&self, id: &str) -> bool {
        matches!(self.entry.as_ref().and_then(|e| e.view.as_ref()), Some(View::Game(game, _)) if game == id)
    }

    pub(super) fn entering_hidden(&self) -> bool {
        self.destination(Role::Home.task()) == Some(View::Hidden)
    }

    pub(super) fn forget_hidden_origin(&mut self) {
        self.hidden_origin = None;
    }

    pub(super) fn forget_source(&mut self, task: &str) {
        if self
            .returning
            .as_ref()
            .is_some_and(|r| r.from == task || r.target == task)
        {
            self.returning = None;
        }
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
    pub(super) fn browser_offer(&self, task: &str) -> Option<Uuid> {
        match self
            .entry
            .as_ref()
            .filter(|e| e.task == task)?
            .view
            .as_ref()?
        {
            View::Download(pages::download::Screen::Incoming(id)) => Some(*id),
            _ => None,
        }
    }
    pub(super) fn commit(&mut self, task: &str, previous: Option<&str>) {
        if let Some(instance) = self.live.get_mut(task) {
            instance.committed = true;
        }
        let entry = self.entry.take_if(|entry| entry.task == task);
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
        self.management
            .live
            .get(task)
            .filter(|item| item.role == role)?
            .install
    }

    fn managed_install_exists(&self, role: Role, id: Uuid) -> Result<bool> {
        Ok(self.games.iter().any(|game| game.install.id == id)
            || (role == Role::App(ManagementKind::Saves)
                && db::detached_get(&self.db, &id.to_string())?.is_some()))
    }

    pub(super) fn management_target_live(&self, role: Role, task: &str) -> Result<bool> {
        let Some(instance) = self.management.live.get(task).filter(|i| i.role == role) else {
            return Ok(false);
        };
        match instance.install {
            Some(id) => self.managed_install_exists(role, id),
            None => Ok(true),
        }
    }

    fn discard_entry(&mut self, entry: Entry) {
        if let Some(view) = entry.view {
            if let View::Download(pages::download::Screen::Incoming(id)) = view {
                self.cancel_browser_offer(id);
            }
            if let View::Patch(_, request) = view {
                self.discard_patch_entry(request);
            }
            if self.management.role(&entry.task) == Some(pages::STORAGE) {
                self.abandon_storage_entry(&view);
            }
        }
    }

    pub(crate) fn abandon_management_entry(&mut self, keep: &str) -> Result<()> {
        let Some(entry) = self.management.abandon_other_entry(keep) else {
            return Ok(());
        };
        let task = entry.task.clone();
        if self
            .focus
            .target
            .as_ref()
            .is_some_and(|scene| scene.base.task == task)
        {
            self.cancel_frame();
        }
        self.discard_entry(entry);
        if self
            .management
            .live
            .get(&task)
            .is_some_and(|instance| !instance.committed)
        {
            self.close_management(&task)?;
        }
        Ok(())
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
        self.management.returning = Some(Return::resume(Role::Home.task().into(), &origin));
        self.resume_management_source(&origin)
    }

    pub(super) fn finish_app_return(&mut self, task: &str) -> Result<()> {
        self.commit_patch_entry(task)?;
        let pending = self.management.finish_return(task);
        if task != Role::Home.task() {
            self.management.forget_hidden_origin();
        }
        let Some(pending) = pending else {
            return Ok(());
        };
        if self.finish_patch_return(&pending.from)? {
            if let Some((epoch, browser)) = pending.file_tab.filter(|_| task == Role::Files.task())
            {
                if self.ui.epoch(Role::Files) == Some(epoch) {
                    self.retire_patch_grid();
                    self.ui.emit(Role::Files, Event::RestoreFileTab(browser));
                }
            }
            return Ok(());
        }
        if pending.from == Role::Home.task() && self.pages.view(Role::Home) == Some(View::Hidden) {
            self.pop(Role::Home)?;
        } else if pending.close {
            // Recheck shared work at commit. Back only retires the outgoing UI,
            // never another picker, an unsaved layout or an import job.
            match self.task_role(&pending.from) {
                Some(Role::Files) if self.file_requests.has_delegation() => {}
                Some(pages::LAYOUTS) if self.layouts.has_draft() => {}
                Some(Role::Import) => self.detach_import_view(&pending.from)?,
                Some(Role::App(_) | Role::Files) => self.close_internal(&pending.from)?,
                _ => {}
            }
        }
        Ok(())
    }

    pub(super) fn return_patch_to(
        &mut self,
        task: &str,
        target: &str,
        file_tab: Option<(u64, u64)>,
    ) -> Result<()> {
        self.management.returning = Some(Return {
            file_tab,
            ..Return::resume(task.to_owned(), target)
        });
        self.resume_management_source(target)
    }

    // Restoring the owner of a temporary surface preserves its own caller.
    // The caller must verify that its specific operation is still live.
    pub(crate) fn resume_management_source(&mut self, task: &str) -> Result<()> {
        self.abandon_management_entry(task)?;
        if self.management.role(task).is_some() {
            self.management.entry = Some(Entry {
                task: task.to_owned(),
                view: None,
                origin: Some(task.to_owned()),
            });
        }
        self.go_management(task)
    }

    fn go_management(&mut self, task: &str) -> Result<()> {
        if let Err(error) = self.go(task) {
            self.abandon_management_entry("")?;
            return Err(error);
        }
        Ok(())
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
        self.abandon_management_entry(&task)?;
        if let Some(entry) = self.management.entry.take_if(|e| e.view != view) {
            // Replacing the request within one instance must not retire it.
            self.cancel_frame();
            self.discard_entry(entry);
        }
        self.management.returning = None;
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
        self.go_management(&task)
    }

    pub(super) fn present_management(&mut self, role: Role, task: &str) -> Result<()> {
        ensure!(
            self.management_target_live(role, task)?,
            "retired application or installation"
        );
        if role != pages::SETTINGS {
            let generation = self.monitor.frame.as_ref().map(|_| self.focus.epoch);
            self.pages.bind_tool(role, task, generation);
            if role == pages::DOWNLOADS {
                self.downloads.live = true;
            }
        }
        let mut view = self.management.destination(task);
        if self.management.browser_offer(task).is_some() {
            // Keep the previous form intact until the new frame commits.
            view = self
                .pages
                .view(role)
                .is_none()
                .then_some(View::Download(pages::download::Screen::List));
        }
        if view.is_none() && role == pages::SETTINGS && self.pages.view(role).is_none() {
            view = Some(View::System(SettingsCategory::Network));
        }
        if let Some(view) = view {
            self.enter_management_page(role, view)?;
        } else if role == pages::SETTINGS {
            self.resume_settings_page()?;
        } else {
            ensure!(self.pages.view(role).is_some(), "missing application work");
            self.render_page(role)?;
        }
        Ok(())
    }

    pub(crate) fn return_from_management(&mut self, role: Role) -> Result<()> {
        self.leave_app(role, false)
    }

    // Most roots retire on Back to Home. Imports and downloads can also
    // close explicitly when returning to another caller.
    pub(crate) fn back_from_app(&mut self, role: Role) -> Result<()> {
        self.leave_app(role, true)
    }

    pub(crate) fn download_leaving(&self) -> bool {
        self.management
            .returning
            .as_ref()
            .is_some_and(|r| r.close && self.management.role(&r.from) == Some(pages::DOWNLOADS))
    }
    fn leave_app(&mut self, role: Role, back: bool) -> Result<()> {
        let Some(active) = self.focus.active().filter(|t| {
            t.role == Some(role)
                && self.task_role(&t.task) == Some(role)
                && (!back || self.focus.confirmed)
        }) else {
            return Ok(());
        };
        let target = self
            .management
            .live
            .get(&active.task)
            .and_then(|item| item.origin.as_deref())
            .or_else(|| {
                self.imports
                    .origin(&active.task)
                    .filter(|task| !self.import_hidden(task))
            })
            .filter(|task| self.switchable_task(task))
            .unwrap_or(Role::Home.task())
            .to_owned();
        self.management.returning = Some(Return {
            from: active.task,
            target: target.clone(),
            close: back
                && (target == Role::Home.task() || matches!(role, Role::Import | pages::DOWNLOADS)),
            file_tab: None,
        });
        self.resume_management_source(&target)
    }

    pub(super) fn management_cards(&self) -> impl Iterator<Item = Card> + '_ {
        self.management.cards(&self.games)
    }

    fn retire_management_task(&mut self, task: &str) -> Option<Role> {
        if let Some(entry) = self.management.entry.take_if(|e| e.task == task) {
            self.discard_entry(entry);
        }
        let item = self.management.forget(task)?;
        self.forget_patch(task);
        if self.waiting.as_ref().is_some_and(|wait| wait.1 == task) {
            self.waiting = None;
        }
        self.focus.forget(task);
        let role = item.role;
        if role == pages::DOWNLOADS {
            self.download_retired();
        }
        self.release_tool_task(role, task);
        if !item.committed && role == pages::SAVES {
            if let Some(install) = item.install {
                self.archives.close_view(install);
            }
        }
        Some(role)
    }

    pub(super) fn close_management(&mut self, task: &str) -> Result<()> {
        let Some(role) = self.retire_management_task(task) else {
            return Ok(());
        };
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
            let _ = self.retire_management_task(&task);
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
    fn management_cards_use_the_current_public_name_without_changing_the_target() -> Result<()> {
        let mut live = Instances::default();
        let mut games = [tasks::tests::steam_record(), tasks::tests::steam_record()];
        games[0].install.name = "星海 Chronicles · 第一章".into();
        games[1].install.name = "星海 Chronicles · 第二章".into();
        let mut keys = Vec::new();
        for kind in [ManagementKind::Game, ManagementKind::Saves] {
            for game in &games {
                let task = live.resolve(kind, Some(game.install.id))?;
                let card = live.cards(&games).find(|c| c.id == task).unwrap();
                let role = Role::App(kind).caption();
                assert_eq!(card.title, format!("{role} · {}", game.install.name));
                assert!(card.subtitle.is_empty());
                let close = card.close.as_ref().unwrap();
                assert_eq!(close.confirmation(&card.title, true).note, card.title);
                keys.push((task, role, card.close));
            }
        }
        games[0].install.name = games[1].install.name.clone();
        games.swap(0, 1);
        for (task, role, close) in keys {
            let card = live.cards(&games).find(|c| c.id == task).unwrap();
            assert_eq!(card.title, format!("{role} · 星海 Chronicles · 第二章"));
            assert_eq!(card.close, close);
        }
        games[0].install.name = "  ".into();
        for card in live.cards(&games[..1]) {
            assert_eq!(card.title, live.role(&card.id).unwrap().caption());
            assert!(card.subtitle.is_empty());
        }
        Ok(())
    }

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
        live.returning = Some(Return::resume(home.into(), &settings));
        let _ = live.abandon_other_entry(home);
        live.commit(home, Some(home));
        assert_eq!(live.hidden_origin.as_ref(), Some(&settings));
        live.returning = Some(Return::resume(home.into(), &settings));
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
        assert!(live.abandon_other_entry("files").is_some());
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
        assert!(live.abandon_other_entry(&c).is_some());
        assert!(live.entry.is_none());
        assert_eq!(live.take_source(&c), Some(b));
        assert!(live.take_source(&c).is_none());
        Ok(())
    }

    #[test]
    fn retries_keep_the_entry_and_only_a_committed_return_consumes_the_source() -> Result<()> {
        let mut live = Instances::default();
        let parent = live.resolve(ManagementKind::Storage, None)?;
        let child = live.resolve(ManagementKind::Updates, None)?;
        live.set_origin(&parent, Some("files".into()));
        live.entry = Some(Entry {
            task: child.clone(),
            view: Some(View::Diagnostics),
            origin: Some(parent.clone()),
        });
        assert_eq!(live.destination(&child), Some(View::Diagnostics));
        assert!(live.abandon_other_entry(&child).is_none());
        assert!(!live.live[&child].committed);
        assert_eq!(live.destination(&child), Some(View::Diagnostics));
        live.commit(&child, Some(&parent));
        assert!(live.live[&child].committed);
        assert!(live.destination(&child).is_none());
        live.returning = Some(Return::resume(child.clone(), &parent));
        assert!(live.abandon_other_entry("home").is_none());
        live.finish_return(&parent);
        assert_eq!(live.live[&child].origin.as_ref(), Some(&parent));
        live.returning = Some(Return::resume(child.clone(), &parent));
        live.entry = Some(Entry {
            task: parent.clone(),
            view: None,
            origin: Some(parent.clone()),
        });
        live.commit(&parent, Some(&child));
        live.finish_return(&parent);
        assert_eq!(live.take_source(&child), None);
        assert_eq!(live.take_source(&parent).as_deref(), Some("files"));
        Ok(())
    }
}
