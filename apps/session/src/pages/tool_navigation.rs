//! The client owns presentation history. These opaque ids bind its return
//! hints to server-created business steps in one live task. Parked work
//! carries no page permit, editor capability or active input.
use super::*;
use wdeck_protocol::ManagementNavigation;

#[derive(Default, Clone)]
struct Binding {
    task: String,
    steps: Vec<u64>,
    movement: Option<SettingsMove>,
    back: Option<u64>,
}

struct Parked {
    role: Role,
    steps: Vec<u64>,
    views: Vec<View>,
}

struct Candidate {
    generation: u64,
    role: Role,
    prior: Option<Binding>,
    views: Vec<View>,
}

#[derive(Default)]
pub(super) struct Projections {
    active: HashMap<Role, Binding>,
    parked: HashMap<String, Parked>,
    candidate: Option<Candidate>,
}

impl Pages {
    pub(crate) fn management_task(&self, role: Role) -> Option<&str> {
        self.tools.active.get(&role).map(|binding| binding.task.as_str())
    }

    pub(crate) fn bind_tool(&mut self, role: Role, task: &str, generation: Option<u64>) {
        if let Some(generation) = generation {
            self.tools.candidate = Some(Candidate {
                generation,
                role,
                prior: self.tools.active.get(&role).cloned(),
                views: self.stacks.get(&role).cloned().unwrap_or_default(),
            });
        }
        self.permits.remove(&role);
        if let Some(old) = self.tools.active.get_mut(&role) {
            old.back = None;
            if old.task == task {
                return;
            }
            self.tools.parked.insert(old.task.clone(), Parked {
                role,
                steps: std::mem::take(&mut old.steps),
                views: self.stacks.remove(&role).unwrap_or_default(),
            });
        }
        let (views, steps) = self.tools.parked.remove(task)
            .filter(|parked| parked.role == role)
            .map(|parked| (parked.views, parked.steps)).unwrap_or_default();
        self.stacks.insert(role, views);
        self.tools.active.insert(role, Binding {task: task.to_owned(), steps, ..Default::default()});
    }

    pub(crate) fn finish_tool_frame(&mut self, generation: u64, committed: bool) {
        if self.tools.candidate.as_ref().is_none_or(|p| p.generation != generation) {
            return;
        }
        let candidate = self.tools.candidate.take().unwrap();
        if committed {
            return;
        }
        let role = candidate.role;
        self.permits.remove(&role);
        if let Some(old) = candidate.prior {
            if self.management_task(role) != Some(old.task.as_str()) {
                self.bind_tool(role, &old.task, None);
            }
            self.tools.active.insert(role, old);
            self.stacks.insert(role, candidate.views);
        } else {
            self.tools.active.remove(&role);
            self.stacks.remove(&role);
        }
    }

    pub(super) fn step_push(&mut self, role: Role, reuse: Option<usize>) {
        if !self.tools.active.contains_key(&role) {
            return;
        }
        let id = self.next();
        let binding = self.tools.active.get_mut(&role).unwrap();
        let step = reuse.map_or(id, |index| binding.steps.remove(index));
        binding.steps.push(step);
        binding.movement.get_or_insert(SettingsMove::Push);
        binding.back = None;
        self.permits.remove(&role);
    }

    pub(super) fn undo_step_push(&mut self, role: Role, reuse: Option<usize>) {
        if let Some(binding) = self.tools.active.get_mut(&role) {
            let id = binding.steps.pop();
            if let (Some(index), Some(id)) = (reuse, id) {
                binding.steps.insert(index, id);
            }
            binding.movement = None;
        }
    }

    pub(super) fn step_pop(&mut self, role: Role) {
        if let Some(binding) = self.tools.active.get_mut(&role) {
            binding.steps.pop();
            binding.movement = Some(SettingsMove::Back);
            binding.back = None;
            self.permits.remove(&role);
        }
    }

    pub(super) fn tool_wire(&self, role: Role, p: &mut Page, movement: SettingsMove) {
        if let Some(binding) = self.tools.active.get(&role) {
            if let Some(&entry) = binding.steps.last() {
                p.management_navigation = Some(ManagementNavigation {
                    task: binding.task.clone(), entry, movement,
                });
            }
        }
    }

    pub(super) fn take_movement(&mut self, role: Role) -> SettingsMove {
        self.tools.active.get_mut(&role).and_then(|b| b.movement.take()).unwrap_or(SettingsMove::Replay)
    }

    pub(crate) fn tool_contains(&self, role: Role, task: &str, view: &View) -> bool {
        if self.management_task(role) == Some(task) {
            self.contains_view(role, view)
        } else {
            self.tools.parked.get(task).is_some_and(|p| p.role == role && p.views.contains(view))
        }
    }

    fn retire_tool(&mut self, role: Role, task: &str) -> Vec<View> {
        if let Some(plan) = self.tools.candidate.as_mut().filter(|p| p.role == role) {
            if plan.prior.as_ref().is_some_and(|b| b.task == task) {
                plan.prior = None;
                plan.views.clear();
            }
        }
        if self.management_task(role) == Some(task) {
            self.tools.active.remove(&role);
            self.permits.remove(&role);
            self.stacks.remove(&role).unwrap_or_default()
        } else {
            self.tools.parked.remove(task).map(|p| p.views).unwrap_or_default()
        }
    }
}

impl Core {
    pub(crate) fn open_tool_step(&mut self, role: Role, view: View) -> Result<()> {
        if self.pages.view(role).as_ref() != Some(&view) {
            if let Some(binding) = self.pages.tools.active.get_mut(&role) {
                binding.movement = Some(SettingsMove::Open);
            }
        }
        self.push(role, view)
    }

    pub(super) fn request_tool_back(&mut self, role: Role) -> Result<()> {
        let Some(permit) = self.pages.permits.get(&role) else { return Ok(()); };
        let revision = permit.wire.revision;
        if let Some(binding) = self.pages.tools.active.get_mut(&role) {
            binding.back = Some(revision);
            self.emit_page(role, Event::ManagementBack { revision });
        }
        Ok(())
    }

    pub(crate) fn tool_return(&mut self, role: Role, revision: u64, target: Option<u64>) -> Result<()> {
        let Some(binding) = self.pages.tools.active.get_mut(&role) else { return Ok(()) };
        if self.focus.active().is_none_or(|active| active.role != Some(role) || active.task != binding.task)
            || self.pages.permits.get(&role).is_none_or(|p| p.wire.revision != revision)
            || binding.back != Some(revision) {
            return Ok(());
        }
        binding.back = None;
        let Some(id) = target else { return self.return_from_management(role) };
        let Some(index) = binding.steps.iter().position(|&step| step == id) else { return Ok(()) };
        if index + 1 == binding.steps.len() { return Ok(()) }
        // A repeated external jump may have replaced clean temporary pages.
        // Never enter a new destination supplied by a client.
        binding.steps.truncate(index + 2);
        let abandoned = self.pages.stacks.get_mut(&role).unwrap().split_off(index + 2);
        for view in abandoned {
            self.withdraw_file_view(role, &view);
            self.release_tool_view(view);
        }
        self.pop(role)
    }

    pub(crate) fn release_tool_task(&mut self, role: Role, task: &str) {
        self.withdraw_file_task(task);
        for view in self.pages.retire_tool(role, task) {
            self.release_tool_view(view);
        }
        self.ui.emit(role, Event::RetireManagement {task: task.to_owned()});
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_installations_do_not_share_steps_or_grants() {
        let mut pages = Pages::default();
        let role = Role::App(ManagementKind::Game);
        pages.bind_tool(role, "app:a", Some(5));
        pages.stacks.get_mut(&role).unwrap().push(View::Game("A".into()));
        pages.step_push(role, None);
        pages.finish_tool_frame(5, true);
        let a = pages.tools.active[&role].steps[0];
        pages.bind_tool(role, "app:b", Some(6));
        assert!(pages.view(role).is_none());
        pages.stacks.get_mut(&role).unwrap().push(View::Game("B".into()));
        pages.step_push(role, None);
        assert_ne!(a, pages.tools.active[&role].steps[0]);
        pages.finish_tool_frame(5, false);
        assert_eq!(pages.management_task(role), Some("app:b"));
        pages.finish_tool_frame(6, false);
        assert_eq!(pages.management_task(role), Some("app:a"));
        assert_eq!(pages.view(role), Some(View::Game("A".into())));
        assert_eq!(pages.retire_tool(role, "app:b"), vec![View::Game("B".into())]);
        assert_eq!(pages.tools.active[&role].steps, vec![a]);
        assert!(pages.retire_tool(role, "app:b").is_empty());
    }
}
