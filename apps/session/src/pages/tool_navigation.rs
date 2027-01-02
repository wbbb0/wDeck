//! Session owns the business steps and their lifetimes. The UI can hint at
//! a parent, but cannot choose which service steps or drafts to release.
use super::*;
use wdeck_protocol::ManagementNavigation;

#[derive(Clone, Copy, Eq, PartialEq)]
enum Kind {
    Ordinary,
    // Direct component entry has a real parent even before the Hub was drawn.
    UnseenHub,
    UpdateLink,
    // Runner launch can stage the component and its confirmation in one
    // frame. Only the confirmation was committed to the client history.
    UnseenLink,
}

#[derive(Clone)]
struct Step {
    id: u64,
    view: View,
    kind: Kind,
}

#[derive(Clone)]
pub(super) struct Binding {
    role: Role,
    steps: Vec<Step>,
    movement: Option<SettingsMove>,
    back: Option<u64>,
}

pub(super) enum Change {
    Enter(View, SettingsMove),
    Root(View),
    Pop,
}

impl Binding {
    fn new(role: Role) -> Self {
        Self {
            role,
            steps: Vec::new(),
            movement: None,
            back: None,
        }
    }

    fn top(&self) -> Option<&View> {
        self.steps.last().map(|step| &step.view)
    }

    fn accept_return(&mut self, revision: u64, target: Option<u64>) -> bool {
        if self.back != Some(revision) || self.steps.is_empty() {
            return false;
        }
        self.back = None;
        let parent = self
            .steps
            .iter()
            .rev()
            .skip(1)
            .find(|step| !matches!(step.kind, Kind::UnseenHub | Kind::UnseenLink))
            .map(|step| step.id);
        target == parent
    }

    fn enter(
        &mut self,
        view: View,
        mut movement: SettingsMove,
        id: u64,
        staging: bool,
    ) -> Result<()> {
        // These prompts have no children or independent drafts. A new
        // destination replaces them. Plain task resume only replays the
        // existing step and never enters this path.
        let prompt = match (self.role, self.top()) {
            (GAME, Some(View::Remove(_) | View::MoveGame(_) | View::SteamInstall { .. })) => true,
            (DOWNLOADS, Some(View::Download(download::Screen::More))) => {
                matches!(
                    view,
                    View::Download(download::Screen::Settings | download::Screen::Browser)
                )
            }
            (DOWNLOADS, Some(View::Download(download::Screen::Duplicate(id)))) => {
                matches!(&view, View::Download(download::Screen::Detail(task)) if task == id)
            }
            _ => false,
        };
        let link = self.role == UPDATES && movement == SettingsMove::Open;
        let replacing = self
            .steps
            .last()
            .is_some_and(|s| s.kind == Kind::UpdateLink);
        // A temporary link must not consume an older occurrence of the same
        // screen buried below the user's current work.
        // Tabs project one business step. Their revisions still revoke
        // controls from the old tab without giving it a Back entry.
        let retained = self.steps.len() - usize::from(prompt);
        let reuse = self.steps[..retained].iter().position(|step| {
            let same_game = matches!((&step.view, &view),
                (View::Game(old, _), View::Game(new, _)) if self.role == GAME && old == new);
            !link && (step.view == view || same_game)
        });
        ensure!(
            retained < 32 || reuse.is_some() || (link && replacing),
            "too many views"
        );
        if replacing {
            if link {
                // Only the unmodified direct landing is replaceable. A user
                // drill-down or a draft below it belongs to the ordinary path.
                self.steps.pop();
                if self.top() == Some(&view) {
                    self.movement = Some(SettingsMove::Back);
                    return Ok(());
                }
                if self.steps.last().is_some_and(|s| s.kind == Kind::UnseenHub) {
                    // The first deep link has no client-side parent to save.
                    movement = SettingsMove::Category;
                }
            } else if staging && matches!(view, View::Updates(updater::Screen::BananaPrepare(_))) {
                self.steps.last_mut().unwrap().kind = Kind::UnseenLink;
                movement = if self
                    .steps
                    .iter()
                    .rev()
                    .nth(1)
                    .is_some_and(|s| s.kind == Kind::UnseenHub)
                {
                    SettingsMove::Category
                } else {
                    SettingsMove::Open
                };
            } else {
                self.steps.last_mut().unwrap().kind = Kind::Ordinary;
            }
        }
        // Re-entering a list finishes its transient menus and confirmations.
        // Preserve the original list or Add step and its client-side state.
        if self.role == DOWNLOADS
            && matches!(
                view,
                View::Download(download::Screen::List | download::Screen::Add)
            )
        {
            if let Some(index) = reuse {
                self.steps.truncate(index + 1);
                self.movement = Some(SettingsMove::Back);
                return Ok(());
            }
        }
        let parent = self.steps.iter().rev().nth(1).map(|step| step.id);
        self.steps.truncate(retained);
        let id = reuse.map_or(id, |index| self.steps.remove(index).id);
        if prompt {
            // Mirror the discarded step in the client. Back restores the
            // parent snapshot, Category replaces only the current route.
            movement = if parent == Some(id) {
                SettingsMove::Back
            } else {
                SettingsMove::Category
            };
        }
        if self.role == STORAGE {
            let before = self.steps.len();
            if reuse.is_some() {
                match view {
                    View::Storage => self.steps.retain(|s| s.view != View::Legacy),
                    View::Disk(disk::Screen::Overview) => {
                        self.steps.retain(|s| !matches!(s.view, View::Disk(_)));
                    }
                    _ => {}
                }
            }
            if matches!(self.top(), Some(View::Disk(disk::Screen::Confirm(_)))) {
                self.steps.pop();
            }
            if self.steps.len() != before {
                if parent == Some(id) {
                    movement = SettingsMove::Back;
                } else if reuse.is_none() {
                    movement = SettingsMove::Category;
                }
            }
        }
        self.steps.push(Step {
            id,
            view,
            kind: if link {
                Kind::UpdateLink
            } else {
                Kind::Ordinary
            },
        });
        self.movement = Some(movement);
        Ok(())
    }
}

struct Candidate {
    generation: u64,
    role: Role,
    task: String,
    previous: Option<String>,
    original: Option<Binding>,
    archive: Option<wdeck_archive_ui::ViewRef>,
}

#[derive(Default)]
pub(super) struct Projections {
    active: HashMap<Role, String>,
    tasks: HashMap<String, Binding>,
    candidate: Option<Candidate>,
}

impl Pages {
    pub(crate) fn management_task(&self, role: Role) -> Option<&str> {
        self.tools.active.get(&role).map(String::as_str)
    }

    pub(crate) fn tool_entry(&self, role: Role) -> Option<u64> {
        self.tool(role)?.steps.last().map(|step| step.id)
    }

    pub(crate) fn update_landing(&self) -> Option<u64> {
        // Runner preparation can paint its confirmation in the same frame.
        // Cancelling that prompt must reveal the component before leaving it.
        let steps = &self.tool(UPDATES)?.steps;
        steps
            .iter()
            .rev()
            .nth(1)
            .filter(|s| s.kind == Kind::UnseenLink)
            .or_else(|| steps.last())
            .map(|s| s.id)
    }

    pub(super) fn tool(&self, role: Role) -> Option<&Binding> {
        self.tools.tasks.get(self.management_task(role)?)
    }

    fn tool_mut(&mut self, role: Role) -> Option<&mut Binding> {
        self.tools.tasks.get_mut(self.tools.active.get(&role)?)
    }

    pub(crate) fn bind_tool(&mut self, role: Role, task: &str, generation: Option<u64>) {
        if let Some(old) = self.tool_mut(role) {
            old.back = None;
            if let Some(Step {
                view: View::Runtime(review),
                ..
            }) = old.steps.last_mut()
            {
                // A check issued under the previous focus epoch cannot be
                // confirmed from a parked installation or a rolled-back frame.
                review.covered();
            }
        }
        if let Some(generation) = generation {
            self.tools.candidate = Some(Candidate {
                generation,
                role,
                task: task.to_owned(),
                previous: self.tools.active.get(&role).cloned(),
                original: self.tools.tasks.get(task).cloned(),
                archive: self.archive,
            });
        }
        self.permits.remove(&role);
        self.tools.active.insert(role, task.to_owned());
        let binding = self
            .tools
            .tasks
            .entry(task.to_owned())
            .or_insert_with(|| Binding::new(role));
        binding.back = None;
        binding.movement = None;
    }

    pub(crate) fn finish_tool_frame(&mut self, generation: u64, committed: bool) {
        let Some(candidate) = self.tools.candidate.take_if(|c| c.generation == generation) else {
            return;
        };
        if committed {
            return;
        }
        let role = candidate.role;
        self.permits.remove(&role);
        if let Some(mut original) = candidate.original {
            original.back = None;
            self.tools.tasks.insert(candidate.task, original);
        } else {
            self.tools.tasks.remove(&candidate.task);
        }
        self.tools.active.remove(&role);
        if let Some(previous) = candidate
            .previous
            .filter(|id| self.tools.tasks.contains_key(id))
        {
            self.tools.active.insert(role, previous);
            if role == SAVES {
                self.archive = candidate.archive;
            }
        } else if role == SAVES {
            self.archive = None;
        }
    }

    /// A service with one root (e.g. Layouts) owns its domain cleanup.
    /// Change the projected identity and revoke the old grant together.
    pub(crate) fn replace_tool_root(&mut self, role: Role, view: View) -> Result<()> {
        self.change_tool(role, Change::Root(view))?;
        Ok(())
    }

    pub(super) fn change_tool(&mut self, role: Role, change: Change) -> Result<Option<View>> {
        if role == UPDATES
            && self.view_ref(role).is_none()
            && matches!(&change, Change::Enter(_, SettingsMove::Open))
        {
            self.replace_tool_root(role, View::Updates(updater::Screen::Hub))?;
        }
        let staging = self
            .tools
            .candidate
            .as_ref()
            .is_some_and(|p| p.role == role);
        let id = self.next();
        let tool = self.tool_mut(role).context("unbound management task")?;
        let removed = match change {
            Change::Enter(view, movement) => {
                tool.enter(view, movement, id, staging)?;
                None
            }
            Change::Root(view) => {
                let same = tool.steps.len() == 1 && tool.top() == Some(&view);
                if !same {
                    tool.steps.clear();
                    let kind = if role == UPDATES {
                        Kind::UnseenHub
                    } else {
                        Kind::Ordinary
                    };
                    tool.steps.push(Step { id, view, kind });
                }
                tool.movement = Some(SettingsMove::Replay);
                None
            }
            Change::Pop => {
                ensure!(tool.steps.len() > 1, "cannot pop management root");
                let removed = tool.steps.pop().map(|step| step.view);
                let implicit_hub = tool
                    .steps
                    .iter()
                    .rev()
                    .nth(1)
                    .is_some_and(|step| step.kind == Kind::UnseenHub);
                let parent = tool.steps.last_mut().expect("management parent");
                tool.movement = Some(match parent.kind {
                    Kind::UnseenLink => {
                        parent.kind = Kind::UpdateLink;
                        if implicit_hub {
                            SettingsMove::Category
                        } else {
                            SettingsMove::Open
                        }
                    }
                    Kind::UnseenHub => {
                        parent.kind = Kind::Ordinary;
                        SettingsMove::Back
                    }
                    _ => SettingsMove::Back,
                });
                removed
            }
        };
        tool.back = None;
        self.permits.remove(&role);
        Ok(removed)
    }

    pub(super) fn undo_tool_push(&mut self, role: Role, mut original: Binding) {
        original.back = None;
        if let Some(tool) = self.tool_mut(role) {
            *tool = original;
        }
        self.permits.remove(&role);
    }

    pub(super) fn tool_wire(&self, role: Role, p: &mut Page, movement: SettingsMove) {
        if let Some(step) = self.tool(role).and_then(|tool| tool.steps.last()) {
            p.management_navigation = Some(ManagementNavigation {
                task: self.management_task(role).expect("bound step").to_owned(),
                entry: step.id,
                movement,
            });
        }
    }

    pub(super) fn take_movement(&mut self, role: Role) -> SettingsMove {
        self.tool_mut(role)
            .and_then(|b| b.movement.take())
            .unwrap_or(SettingsMove::Replay)
    }

    pub(crate) fn tool_contains(&self, role: Role, task: &str, view: &View) -> bool {
        self.tools
            .tasks
            .get(task)
            .is_some_and(|b| b.role == role && b.steps.iter().any(|s| &s.view == view))
    }

    pub(crate) fn tool_top(&self, role: Role, task: &str, view: &View) -> bool {
        self.tools
            .tasks
            .get(task)
            .is_some_and(|b| b.role == role && b.top() == Some(view))
    }

    /// A temporary patch step must never displace an unrelated transaction,
    /// confirmation or editor. Ordinary detail and settings stacks survive.
    pub(crate) fn accepts_patch(&self, task: &str) -> bool {
        self.tools.tasks.get(task).is_none_or(|b| {
            b.role == GAME && b.steps.iter().all(|s| matches!(s.view, View::Game(..)))
        })
    }

    /// Called only after the exact caller has presented. Return whether the
    /// instance had no other work and can be retired instead of popping root.
    pub(crate) fn finish_patch_step(&mut self, task: &str, view: &View) -> Option<bool> {
        if !self.tool_top(GAME, task, view) {
            return None;
        }
        if self.management_task(GAME) == Some(task) {
            self.permits.remove(&GAME);
        }
        let tool = self.tools.tasks.get_mut(task)?;
        tool.back = None;
        if tool.steps.len() == 1 {
            return Some(true);
        }
        tool.steps.pop();
        tool.movement = Some(SettingsMove::Back);
        Some(false)
    }

    pub(crate) fn view_ref(&self, role: Role) -> Option<&View> {
        match self.tool(role) {
            Some(tool) => tool.top(),
            None => self.stacks.get(&role)?.last(),
        }
    }

    pub(super) fn view_mut(&mut self, role: Role) -> Option<&mut View> {
        if self.tools.active.contains_key(&role) {
            return self
                .tool_mut(role)?
                .steps
                .last_mut()
                .map(|step| &mut step.view);
        }
        self.stacks.get_mut(&role)?.last_mut()
    }

    pub(super) fn views_mut(&mut self, role: Role) -> impl Iterator<Item = &mut View> {
        let active = self.tools.active.get(&role);
        let tool = active.and_then(|id| self.tools.tasks.get_mut(id));
        let stack = self.stacks.get_mut(&role).filter(|_| active.is_none());
        tool.into_iter()
            .flat_map(|b| b.steps.iter_mut().map(|step| &mut step.view))
            .chain(stack.into_iter().flatten())
    }

    pub(super) fn covered_view(&mut self, role: Role) -> Option<&mut View> {
        if self.tools.active.contains_key(&role) {
            return self
                .tool_mut(role)?
                .steps
                .iter_mut()
                .rev()
                .nth(1)
                .map(|step| &mut step.view);
        }
        self.stacks.get_mut(&role)?.iter_mut().rev().nth(1)
    }

    pub(super) fn at_tool_root(&self, role: Role) -> bool {
        self.tool(role).is_some_and(|b| b.steps.len() <= 1)
    }

    #[cfg(test)]
    pub(super) fn has_update_link(&self) -> bool {
        self.tool(UPDATES)
            .is_some_and(|b| b.steps.iter().any(|s| s.kind == Kind::UpdateLink))
    }

    fn retire_tool(&mut self, role: Role, task: &str) -> Vec<View> {
        if let Some(plan) = self.tools.candidate.as_mut().filter(|c| c.role == role) {
            if plan.previous.as_deref() == Some(task) {
                plan.previous = None;
                plan.archive = None;
            }
            if plan.task == task {
                plan.original = None;
            }
        }
        if self.management_task(role) == Some(task) {
            self.tools.active.remove(&role);
            self.permits.remove(&role);
        }
        self.tools
            .tasks
            .remove(task)
            .map(|b| b.steps.into_iter().map(|s| s.view).collect())
            .unwrap_or_default()
    }
}

impl Core {
    pub(crate) fn open_tool_step(
        &mut self,
        role: Role,
        view: View,
        cursor: Option<&str>,
    ) -> Result<()> {
        // Domain drafts are real frames in the presentation history. Only the
        // Update Center owns a replaceable external component path.
        let movement = if role == UPDATES && view != View::Updates(updater::Screen::Hub) {
            SettingsMove::Open
        } else {
            SettingsMove::Push
        };
        self.push_with_movement(role, view, movement, cursor)
    }

    pub(super) fn request_tool_back(&mut self, role: Role) -> Result<()> {
        let Some(permit) = self.pages.permits.get(&role) else {
            return Ok(());
        };
        let revision = permit.wire.revision;
        if let Some(binding) = self.pages.tool_mut(role) {
            binding.back = Some(revision);
            self.emit_page(role, Event::ManagementBack { revision });
        }
        Ok(())
    }

    pub(crate) fn tool_return(
        &mut self,
        role: Role,
        revision: u64,
        target: Option<u64>,
    ) -> Result<()> {
        if !self.focus.confirmed
            || self.focus.active().is_none_or(|active| {
                active.role != Some(role)
                    || self.pages.management_task(role) != Some(active.task.as_str())
            })
            || self
                .pages
                .permits
                .get(&role)
                .is_none_or(|p| p.wire.revision != revision)
            || !self
                .pages
                .tool_mut(role)
                .is_some_and(|b| b.accept_return(revision, target))
        {
            return Ok(());
        }
        self.pop_back(role)
    }

    pub(crate) fn release_tool_task(&mut self, role: Role, task: &str) {
        self.withdraw_file_task(task);
        for view in self.pages.retire_tool(role, task) {
            self.release_tool_view(view);
        }
        self.ui.emit(
            role,
            Event::RetireManagement {
                task: task.to_owned(),
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push(pages: &mut Pages, role: Role, view: View, movement: SettingsMove) -> u64 {
        pages
            .change_tool(role, Change::Enter(view, movement))
            .unwrap();
        pages.tool(role).unwrap().steps.last().unwrap().id
    }

    #[test]
    fn returning_to_download_list_discards_all_intermediate_steps() {
        use download::Screen;
        let mut pages = Pages::default();
        pages.bind_tool(DOWNLOADS, "app:downloads", None);
        let list = View::Download(Screen::List);
        let root = push(&mut pages, DOWNLOADS, list.clone(), SettingsMove::Open);
        for nested in [
            vec![Screen::More],
            vec![Screen::Close],
            vec![Screen::More, Screen::Clear],
            vec![Screen::Add, Screen::Duplicate(uuid::Uuid::new_v4())],
        ] {
            for step in nested {
                push(
                    &mut pages,
                    DOWNLOADS,
                    View::Download(step),
                    SettingsMove::Push,
                );
            }
            assert_eq!(
                root,
                push(&mut pages, DOWNLOADS, list.clone(), SettingsMove::Push)
            );
            assert!(pages.at_tool_root(DOWNLOADS));
            assert_eq!(pages.take_movement(DOWNLOADS), SettingsMove::Back);
        }
    }

    #[test]
    fn rollback_preserves_each_installation_even_after_closing_the_previous_one() {
        let mut pages = Pages::default();
        let a = View::Saves("A".into());
        let b = View::Saves("B".into());
        pages.bind_tool(SAVES, "app:a", None);
        let first = push(&mut pages, SAVES, a.clone(), SettingsMove::Push);
        pages.bind_tool(SAVES, "app:b", None);
        let second = push(&mut pages, SAVES, b.clone(), SettingsMove::Push);
        pages.grant(SAVES, b.clone(), Page::new("b", "B"));
        assert_ne!(first, second);
        assert!(pages.tool_top(SAVES, "app:a", &a));
        assert!(!pages.tool_top(SAVES, "app:b", &a));
        pages.bind_tool(SAVES, "app:a", Some(6));
        assert!(!pages.permits.contains_key(&SAVES));
        pages.grant(SAVES, a.clone(), Page::new("a", "A"));
        pages.finish_tool_frame(5, false);
        assert_eq!(pages.management_task(SAVES), Some("app:a"));
        pages.finish_tool_frame(6, false);
        assert!(!pages.permits.contains_key(&SAVES));
        assert_eq!(pages.view(SAVES), Some(b.clone()));
        assert_eq!(pages.retire_tool(SAVES, "app:b"), vec![b]);
        pages.bind_tool(SAVES, "app:a", Some(7));
        pages.finish_tool_frame(7, false);
        assert_eq!(pages.management_task(SAVES), None);
        assert!(pages.tool_top(SAVES, "app:a", &a));
        pages.bind_tool(SAVES, "app:a", Some(8));
        pages.finish_tool_frame(8, true);
        assert_eq!(pages.tool(SAVES).unwrap().steps[0].id, first);
        assert!(pages.retire_tool(SAVES, "app:b").is_empty());
    }

    #[test]
    fn retiring_one_live_task_during_another_frame_never_resurrects_it() {
        let mut pages = Pages::default();
        let role = Role::App(ManagementKind::Game);
        let a = View::Game("a".into(), GameTab::Run);
        let b = View::Game("b".into(), GameTab::Run);
        pages.bind_tool(role, "app:a", None);
        push(&mut pages, role, a.clone(), SettingsMove::Push);
        pages.bind_tool(role, "app:b", None);
        let saved = push(&mut pages, role, b.clone(), SettingsMove::Push);
        pages.bind_tool(role, "app:a", None);
        pages.bind_tool(role, "app:b", Some(9));
        push(
            &mut pages,
            role,
            View::Activity("b".into()),
            SettingsMove::Push,
        );
        assert_eq!(pages.retire_tool(role, "app:a"), vec![a]);
        pages.finish_tool_frame(9, false);
        assert!(pages.management_task(role).is_none());
        assert!(pages.tool_top(role, "app:b", &b));
        assert!(!pages.tool_contains(role, "app:b", &View::Activity("b".into())));
        pages.bind_tool(role, "app:b", Some(10));
        assert_eq!(pages.tool(role).unwrap().steps[0].id, saved);
        assert_eq!(pages.retire_tool(role, "app:b"), vec![b]);
        pages.finish_tool_frame(10, false);
        assert!(pages.tools.tasks.is_empty());
        assert!(pages.management_task(role).is_none());
    }

    #[test]
    fn replacing_a_layout_root_revokes_its_grant_and_rollback_only_restores_the_step() {
        let mut pages = Pages::default();
        let role = Role::App(ManagementKind::Layouts);
        let old = View::Layout(None);
        pages.bind_tool(role, "app:layout", None);
        pages.replace_tool_root(role, old.clone()).unwrap();
        let id = pages.tool(role).unwrap().steps[0].id;
        pages.grant(role, old.clone(), Page::new("layout", "全局布局"));
        pages.replace_tool_root(role, old.clone()).unwrap();
        assert!(!pages.permits.contains_key(&role));
        assert_eq!(pages.tool(role).unwrap().steps[0].id, id);
        pages.bind_tool(role, "app:layout", Some(21));
        pages
            .replace_tool_root(role, View::Layout(Some("other".into())))
            .unwrap();
        assert_ne!(pages.tool(role).unwrap().steps[0].id, id);
        pages.finish_tool_frame(21, false);
        assert_eq!(pages.view(role), Some(old));
        assert_eq!(pages.tool(role).unwrap().steps[0].id, id);
        assert!(!pages.permits.contains_key(&role));
    }

    #[test]
    fn a_return_cannot_skip_a_draft_or_reuse_a_challenge() {
        let mut pages = Pages::default();
        pages.bind_tool(STORAGE, "app:storage", None);
        let root = push(&mut pages, STORAGE, View::Storage, SettingsMove::Push);
        let draft = View::LibraryTransfer(uuid::Uuid::new_v4());
        let parent = push(&mut pages, STORAGE, draft.clone(), SettingsMove::Push);
        push(&mut pages, STORAGE, View::Legacy, SettingsMove::Push);
        let tool = pages.tool_mut(STORAGE).unwrap();
        for invalid in [Some(root), None, Some(u64::MAX)] {
            tool.back = Some(9);
            assert!(!tool.accept_return(9, invalid));
            assert_eq!(tool.steps.len(), 3);
        }
        tool.back = Some(10);
        assert!(!tool.accept_return(9, Some(parent)));
        assert!(tool.accept_return(10, Some(parent)));
        assert!(!tool.accept_return(10, Some(parent)));
        pages.change_tool(STORAGE, Change::Pop).unwrap();
        assert_eq!(pages.view(STORAGE), Some(draft));
    }

    #[test]
    fn first_update_link_has_a_real_hub_and_replacement_preserves_the_users_path() {
        use updater::Screen::*;
        let mut pages = Pages::default();
        pages.bind_tool(UPDATES, "app:updates", None);
        push(
            &mut pages,
            UPDATES,
            View::Updates(Steam),
            SettingsMove::Open,
        );
        push(
            &mut pages,
            UPDATES,
            View::Updates(Frontend),
            SettingsMove::Open,
        );
        assert_eq!(pages.take_movement(UPDATES), SettingsMove::Category);
        let tool = pages.tool_mut(UPDATES).unwrap();
        assert_eq!(tool.steps.len(), 2);
        tool.back = Some(1);
        assert!(tool.accept_return(1, None)); // The synthetic Hub has never been drawn.
        pages.change_tool(UPDATES, Change::Pop).unwrap();
        assert_eq!(pages.view(UPDATES), Some(View::Updates(Hub)));
        let original = push(&mut pages, UPDATES, View::Runtimes(3), SettingsMove::Push);
        push(
            &mut pages,
            UPDATES,
            View::Updates(Steam),
            SettingsMove::Open,
        );
        pages.bind_tool(UPDATES, "app:updates", Some(4));
        push(
            &mut pages,
            UPDATES,
            View::Updates(Frontend),
            SettingsMove::Open,
        );
        assert!(!pages.contains_view(UPDATES, &View::Updates(Steam)));
        pages.finish_tool_frame(4, false);
        assert_eq!(pages.view(UPDATES), Some(View::Updates(Steam)));
        push(
            &mut pages,
            UPDATES,
            View::Updates(Frontend),
            SettingsMove::Open,
        );
        let tool = pages.tool_mut(UPDATES).unwrap();
        assert_eq!(tool.steps.len(), 3);
        tool.back = Some(2);
        assert!(tool.accept_return(2, Some(original)));
    }

    #[test]
    fn explicit_game_entry_replaces_the_prompt_without_losing_older_drafts() {
        for dialog in [
            View::Remove("g".into()),
            View::MoveGame("g".into()),
            View::SteamInstall {
                id: "g".into(),
                app: "1".into(),
                position: 3,
                root: None,
            },
        ] {
            let mut pages = Pages::default();
            let draft = View::Repair(uuid::Uuid::new_v4());
            pages.bind_tool(GAME, "app:g", None);
            let parent = push(&mut pages, GAME, draft.clone(), SettingsMove::Push);
            let install = View::Game("g".into(), GameTab::Install);
            let run = View::Game("g".into(), GameTab::Run);
            let root = push(&mut pages, GAME, install, SettingsMove::Push);
            let prompt = push(&mut pages, GAME, dialog.clone(), SettingsMove::Push);
            pages.grant(GAME, dialog.clone(), Page::new("prompt", "确认"));

            // A task switch only binds and replays the existing step.
            pages.bind_tool(GAME, "app:g", None);
            assert_eq!(pages.view(GAME), Some(dialog.clone()));
            assert_eq!(pages.take_movement(GAME), SettingsMove::Replay);

            for commit in [false, true] {
                pages.bind_tool(GAME, "app:g", Some(7));
                assert_eq!(
                    push(&mut pages, GAME, run.clone(), SettingsMove::Push),
                    root
                );
                assert_eq!(pages.take_movement(GAME), SettingsMove::Back);
                assert!(!pages.contains_view(GAME, &dialog));
                assert!(pages.contains_view(GAME, &draft));
                pages.finish_tool_frame(7, commit);
                assert!(!pages.permits.contains_key(&GAME));
                assert_eq!(pages.contains_view(GAME, &dialog), !commit);
            }
            let tool = pages.tool_mut(GAME).unwrap();
            tool.back = Some(9);
            assert!(!tool.accept_return(9, Some(prompt)));
            tool.back = Some(10);
            assert!(tool.accept_return(10, Some(parent)));
        }
    }

    #[test]
    fn removing_a_storage_confirmation_or_legacy_page_never_shifts_another_id() {
        let mut pages = Pages::default();
        pages.bind_tool(STORAGE, "app:storage", None);
        let root = push(&mut pages, STORAGE, View::Storage, SettingsMove::Push);
        push(&mut pages, STORAGE, View::Legacy, SettingsMove::Push);
        assert_eq!(
            push(&mut pages, STORAGE, View::Storage, SettingsMove::Push),
            root
        );
        let disk = View::Disk(disk::Screen::Overview);
        let id = push(&mut pages, STORAGE, disk.clone(), SettingsMove::Push);
        push(
            &mut pages,
            STORAGE,
            View::Disk(disk::Screen::Other),
            SettingsMove::Push,
        );
        let confirm = View::Disk(disk::Screen::Confirm(Box::new(disk::Intent::Retry)));
        push(&mut pages, STORAGE, confirm.clone(), SettingsMove::Push);
        let draft = View::LibraryTransfer(uuid::Uuid::new_v4());
        let retained = push(&mut pages, STORAGE, draft.clone(), SettingsMove::Push);
        assert!(!pages.contains_view(STORAGE, &confirm));
        assert_eq!(push(&mut pages, STORAGE, disk, SettingsMove::Push), id);
        let tool = pages.tool(STORAGE).unwrap();
        assert_eq!(
            tool.steps.iter().map(|entry| entry.id).collect::<Vec<_>>(),
            [root, retained, id]
        );
        assert!(pages.tool_contains(STORAGE, "app:storage", &draft));
    }
}
