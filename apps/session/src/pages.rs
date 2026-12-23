//! Each UI gets a stack of typed views. A page revision is a short-lived
//! capability scoped to its UI, route, owner and the module's own revision.
mod game;
mod system;
use super::*;
use wdeck_layouts::LayoutEffect;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum View {
    System,
    Theme,
    Device(String),
    Storage,
    Hidden,
    Power,
    Confirm(String),
    Game(String),
    Details(String),
    Remove(String),
    Saves(String),
    Layout(Option<String>),
    Import(String),
    Shelf(u8),
    Notice(String),
}
#[derive(Clone)]
struct Permit {
    view: View,
    wire: Page,
    original: u64,
}
#[derive(Default)]
pub(super) struct Pages {
    stacks: HashMap<Role, Vec<View>>,
    permits: HashMap<Role, Permit>,
    serial: u64,
    device: HashMap<Role, u64>,
    layout: Option<Role>,
    pub(super) shelf: u8,
    pub(super) detail: Option<String>,
    pub(super) root_picker: bool,
    pub(super) changed_launch: HashSet<String>,
}
impl Pages {
    pub(super) fn view(&self, r: Role) -> Option<View> {
        self.stacks.get(&r)?.last().cloned()
    }
    fn next(&mut self) -> u64 {
        self.serial += 1;
        self.serial
    }
    fn grant(&mut self, r: Role, view: View, mut p: Page) -> Page {
        let original = p.revision;
        p.revision = self.next();
        self.permits.insert(
            r,
            Permit {
                view,
                original,
                wire: p.clone(),
            },
        );
        p
    }
    fn authorize(&self, r: Role, revision: u64, key: &str, value: &str) -> Option<(View, u64)> {
        let p = self.permits.get(&r)?;
        if !p.wire.accepts(revision, key, value) || self.view(r).as_ref() != Some(&p.view) {
            return None;
        }
        Some((p.view.clone(), p.original))
    }
}
impl Core {
    pub(super) fn present(&mut self, r: Role, view: View, mut page: Page) {
        if r == Role::Import {
            self.pages.stacks.insert(r, vec![view.clone()]);
        }
        if self.pages.view(r).as_ref() != Some(&view) {
            return;
        }
        if r == Role::Shell && matches!(view, View::Shelf(_)) {
            page.id = format!("rail.{}", page.id);
        }
        if let Some(old) = self.pages.permits.get(&r) {
            let original = page.revision;
            page.revision = old.wire.revision;
            let same = old.view == view && old.original == original && old.wire == page;
            page.revision = original;
            if same {
                return;
            }
        }
        let p = self.pages.grant(r, view, page);
        self.ui.emit(r, Event::Page(Some(p)));
    }
    pub(super) fn replay(&self, r: Role) {
        let p = self.pages.permits.get(&r).map(|p| p.wire.clone());
        self.ui.emit(r, Event::Page(p));
    }
    fn clear(&mut self, r: Role) {
        self.pages.device.remove(&r);
        self.pages.permits.remove(&r);
        self.pages.stacks.remove(&r);
        self.ui.emit(r, Event::Page(None));
    }
    pub(super) fn push(&mut self, role: Role, view: View) -> Result<()> {
        let stack = self.pages.stacks.entry(role).or_default();
        if stack.last() != Some(&view) {
            ensure!(stack.len() < 12, "too many views");
            stack.push(view);
        }
        self.render_page(role)
    }
    pub(super) fn pop(&mut self, role: Role) -> Result<()> {
        self.pages.device.remove(&role);
        let stack = self.pages.stacks.entry(role).or_default();
        stack.pop();
        if stack.is_empty() {
            self.clear(role);
            if role == Role::Shell {
                self.resume()?;
            }
        } else {
            self.render_page(role)?;
        }
        Ok(())
    }
    pub(super) fn back(&mut self, role: Role) -> Result<()> {
        match self.pages.view(role) {
            Some(View::Layout(_)) => {
                let effect = self.layouts.back(&self.db)?;
                self.layout_result(effect)
            }
            Some(View::Saves(_)) => {
                let out = self.archives.back();
                self.save_result(out)
            }
            Some(View::Import(ref id)) => {
                let out = self.workflow.back(&self.db, id)?;
                self.import_result(out, true)
            }
            Some(View::Notice(_)) => {
                self.pages.detail = None;
                self.pop(role)
            }
            Some(_) => self.pop(role),
            None => match role {
                Role::Shell | Role::Switcher => self.resume(),
                Role::Files | Role::Import => {
                    self.pages.root_picker = false;
                    self.go("home")
                }
                _ => Ok(()),
            },
        }
    }
    pub(super) fn open(&mut self, r: Role, route: Route) -> Result<()> {
        match route {
            Route::Power => self.push(r, View::Power),
            Route::Add => {
                let out = self.workflow.add(&self.db)?;
                self.import_result(out, true)
            }
            Route::Layouts => self.push(r, View::Layout(None)),
            Route::Files(path) => {
                self.pending_files = path.map(|p| (None, p));
                self.go("files")
            }
            Route::Updates => self.push(r, View::Device("updates".into())),
            Route::System => self.push(r, View::System),
            Route::Storage => self.push(r, View::Storage),
            Route::Hidden => self.push(r, View::Hidden),
            Route::Library => self.go("home"),
            Route::Appearance => self.push(r, View::Theme),
            Route::Steam => self.steam(),
        }
    }
    pub(super) fn open_shelf(&mut self) -> Result<()> {
        let role = Role::Shell;
        if self.pages.layout == Some(role) {
            self.leave_layouts()?;
        }
        self.clear(role);
        let tab = self.pages.shelf.min(3);
        self.push(role, View::Shelf(tab))?;
        if let Some(id) = self.pages.detail.clone() {
            self.ui.emit(role, Event::Tabs { tab: 2 });
            self.push(role, View::Notice(id))?;
        }
        Ok(())
    }
    fn render_page(&mut self, r: Role) -> Result<()> {
        let Some(view) = self.pages.view(r) else {
            self.clear(r);
            return Ok(());
        };
        let p = match &view {
            View::System => self.system_page()?,
            View::Theme => self.theme_page(),
            View::Storage => self.storage_page()?,
            View::Hidden => self.hidden_page(),
            View::Power => self.power_page(),
            View::Confirm(key) => self.confirm_page(key),
            View::Game(id) => self.game_page(&self.game(id)?)?,
            View::Details(id) => self.details(&self.game(id)?),
            View::Remove(id) => self.remove_page(&self.game(id)?),
            View::Device(section) => {
                let ticket = self.pages.next();
                if self.workers.queue(Work::Devices {
                    role: r,
                    ticket,
                    section: section.clone(),
                }) {
                    self.pages.device.insert(r, ticket);
                    Page::new("loading", "正在读取设备…")
                } else {
                    Page::new("busy", "系统忙，请稍后重试")
                }
            }
            View::Saves(id) => {
                let g = self.game(id)?;
                self.archives
                    .view(&self.db, g.install.id, g.roots(&self.paths))?
            }
            View::Layout(owner) => {
                self.pages.layout = Some(r);
                let effect = self.layouts.open(&self.db, owner.as_deref())?;
                return self.layout_result(effect);
            }
            View::Import(id) => self.workflow.page(id).context("missing import")?,
            View::Shelf(tab) => match tab {
                0 => self.quick_page(),
                1 => self.playing_page(),
                2 => self.notices.page(None),
                _ => Page::new("power", "电源")
                    .fields([Field::new("power", "电源选项").glyph("power")]),
            },
            View::Notice(id) => self.notices.page(Some(id)),
        };
        self.present(r, view, p);
        self.status();
        Ok(())
    }
    pub(super) fn update_notices(&mut self) -> Result<()> {
        self.status();
        if self
            .focus
            .active()
            .is_some_and(|t| t.role == Some(Role::Shell))
            && matches!(
                self.pages.view(Role::Shell),
                Some(View::Shelf(2) | View::Notice(_))
            )
        {
            self.render_page(Role::Shell)?;
        }
        Ok(())
    }
    pub(super) fn update_quick(&mut self) -> Result<()> {
        if matches!(self.pages.view(Role::Shell), Some(View::Shelf(0 | 1)))
            && self
                .focus
                .active()
                .is_some_and(|t| t.role == Some(Role::Shell))
        {
            self.render_page(Role::Shell)?;
        }
        Ok(())
    }
    pub(super) fn device_page(&mut self, r: Role, ticket: u64, result: Result<Page, String>) {
        if self.pages.device.get(&r) != Some(&ticket) {
            return;
        }
        self.pages.device.remove(&r);
        if let Some(view @ View::Device(_)) = self.pages.view(r) {
            match result {
                Ok(page) => self.present(r, view, page),
                Err(message) => {
                    if let Some(mut prior) = self.pages.permits.get(&r).cloned() {
                        prior.wire.revision = prior.original;
                        prior.wire.error = message;
                        self.present(r, view, prior.wire);
                    }
                }
            }
            self.workers.queue(Work::Status);
        }
    }
    pub(super) fn field(&mut self, r: Role, revision: u64, key: &str, value: String) -> Result<()> {
        let Some((view, inner)) = self.pages.authorize(r, revision, key, &value) else {
            return Ok(());
        };
        match &view {
            View::Import(id) => {
                if self.owner_task().as_ref() != Some(id) {
                    return Ok(());
                }
                let out = self
                    .workflow
                    .field(&self.db, id, inner, key, value, db::register)?;
                self.import_result(out, true)
            }
            View::Layout(_) => {
                let effect = self.layouts.edit(&self.db, inner, key, &value)?;
                self.layout_result(effect)
            }
            View::Saves(_) => {
                let outcome = self.archives.edit(&self.db, inner, key, value)?;
                self.save_result(outcome)
            }
            View::Device(_) => {
                if self.pages.device.contains_key(&r) {
                    return Ok(());
                }
                let ticket = self.pages.next();
                ensure!(
                    self.workers.queue(Work::Apply {
                        role: r,
                        ticket,
                        revision: inner,
                        key: key.into(),
                        value
                    }),
                    "device queue full"
                );
                self.pages.device.insert(r, ticket);
                Ok(())
            }
            View::Shelf(2) | View::Notice(_) => {
                let detail = if let View::Notice(ref id) = view {
                    Some(id.as_str())
                } else {
                    None
                };
                match self.notices.action(detail, key)? {
                    notices::Effect::List => {
                        self.pages.detail = None;
                        if detail.is_some() {
                            self.pop(r)?;
                        } else {
                            self.render_page(r)?;
                        }
                    }
                    notices::Effect::Detail(id) => {
                        self.pages.detail = Some(id.clone());
                        self.push(r, View::Notice(id))?;
                    }
                    notices::Effect::Task(id) => {
                        if self.known_task(&id) {
                            self.go(&id)?;
                        } else {
                            self.inform("该任务已经结束");
                        }
                    }
                }
                Ok(())
            }
            View::Game(id) | View::Details(id) | View::Remove(id) => {
                self.game_field(r, id, key, value)
            }
            _ => self.system_field(r, view, key, value),
        }
    }
    pub(super) fn layout_result(&mut self, effect: LayoutEffect) -> Result<()> {
        for cmd in effect.commands {
            self.send_input(cmd)?;
        }
        if effect.changed {
            self.library();
            if let Some(t) = self.focus.active() {
                let owner = self.tasks.install(&t.task);
                self.send_input(Input::SetPreset(self.layouts.preset(&self.db, owner)?))?;
            }
        }
        if let Some(role) = self.pages.layout {
            if effect.back {
                self.pages.layout = None;
                self.pop(role)?;
            } else if let Some(p) = effect.page {
                if let Some(view @ View::Layout(_)) = self.pages.view(role) {
                    self.present(role, view, p);
                }
            }
        }
        Ok(())
    }
    pub(super) fn leave_layouts(&mut self) -> Result<()> {
        if let Some(role) = self.pages.layout.take() {
            let state = self.layouts.close();
            for command in state.commands {
                self.send_input(command)?;
            }
            if role == Role::Home {
                self.pop(role)?;
            }
        }
        Ok(())
    }
    pub(super) fn choose_root(&mut self, path: PathBuf) -> Result<()> {
        ensure!(
            path.is_absolute() && path.parent().is_some() && !path.starts_with(&self.paths.data),
            "invalid root"
        );
        ensure!(
            path.components().all(|p| matches!(
                p,
                std::path::Component::RootDir | std::path::Component::Normal(_)
            )),
            "nonlocal root"
        );
        self.workflow.set_root(path.clone())?;
        db::set(&self.db, "games", &path)?;
        self.pages.root_picker = false;
        self.render_page(Role::Home)?;
        self.go("home")
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cannot_replay_other_views_or_stale_revisions() {
        let mut p = Pages::default();
        let v = View::System;
        p.stacks.insert(Role::Home, vec![v.clone()]);
        let first = p.grant(
            Role::Home,
            v.clone(),
            Page::new("sys", "System").fields([Field::new("open", "Open")]),
        );
        assert!(p
            .authorize(Role::Home, first.revision, "open", "")
            .is_some());
        assert!(p
            .authorize(Role::Shell, first.revision, "open", "")
            .is_none());
        let second = p.grant(Role::Home, v.clone(), first.clone());
        assert!(p
            .authorize(Role::Home, first.revision, "open", "")
            .is_none());
        p.stacks.get_mut(&Role::Home).unwrap().push(View::Storage);
        assert!(p
            .authorize(Role::Home, second.revision, "open", "")
            .is_none());
    }
}
