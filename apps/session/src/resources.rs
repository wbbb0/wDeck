//! Scope policy is separate from task registration, focus and input routing.
//! Never infer ownership from a Steam app id, a window or a shared launcher.
use crate::{focus::Scene, workers::Work, Core};
use std::{
    collections::HashMap,
    process::Command,
    time::{Duration, Instant},
};
use wdeck_launcher::{ProcessIdentity, ResourceGroup, SessionGroups};
use wdeck_protocol::{Event, Role, TaskMemory};

#[derive(Default)]
pub struct Policy {
    pub groups: Option<SessionGroups>,
    bindings: HashMap<String, ResourceGroup>,
    selected: String,
    sampled: Option<Instant>,
    pending: Option<u64>,
}

fn owner(scene: &Scene) -> &str {
    if let Some(layer) = scene.layer.as_ref().filter(|l| !l.passive) {
        layer.role.task()
    } else {
        match scene.base.role {
            Some(role) => role.task(),
            None => &scene.base.task,
        }
    }
}

impl Policy {
    pub fn enable(&mut self) {
        self.groups = SessionGroups::enter();
        if self.groups.is_none() {
            eprintln!("wDeck: CPU delegation unavailable; keeping normal scheduling");
        }
    }
    pub fn prepare(&self, cmd: &mut Command, role: Role) -> Option<ResourceGroup> {
        if role == Role::Bottom {
            return None;
        }
        let group = self.groups.as_ref()?.child()?;
        group.attach(cmd);
        Some(group)
    }
    pub fn bind(&mut self, id: &str, group: ResourceGroup) {
        if self.groups.is_none() {
            return;
        }
        self.forget(id);
        if self.selected == id {
            group.foreground(true);
        }
        self.bindings.insert(id.to_owned(), group);
    }
    pub fn forget(&mut self, id: &str) -> Option<ResourceGroup> {
        let group = self.bindings.remove(id)?;
        if self.selected == id {
            group.foreground(false);
        }
        Some(group)
    }
    pub fn focus(&mut self, scene: &Scene) {
        self.select(owner(scene));
    }
    pub fn select(&mut self, id: &str) {
        if self.selected == id {
            return;
        }
        if let Some(group) = self.bindings.get(&self.selected) {
            group.foreground(false);
        }
        self.selected = id.into();
        if let Some(group) = self.bindings.get(id) {
            group.foreground(true);
        }
    }
}

struct Source {
    task: String,
    group: Option<ResourceGroup>,
    processes: Vec<ProcessIdentity>,
}
pub(super) struct Sample {
    pub generation: u64,
    sources: Vec<Source>,
}
impl Sample {
    pub fn read(self) -> Vec<TaskMemory> {
        self.sources
            .into_iter()
            .filter_map(|source| {
                let task = source.task;
                if let Some((anonymous, swapped)) = source
                    .group
                    .and_then(|g| g.memory())
                    .filter(|(anon, swap)| *anon > 0 || swap.unwrap_or(0) > 0)
                {
                    return Some(TaskMemory {
                        task,
                        anonymous,
                        swapped,
                        estimated: false,
                    });
                }
                // This fallback is read-only. Shared Steam sessions must never
                // inherit another game's CPU boost or its memory bill.
                if source.processes.is_empty() {
                    return None;
                }
                let (anonymous, swapped) =
                    source
                        .processes
                        .into_iter()
                        .try_fold((0u64, 0u64), |(a, s), id| {
                            let (resident, paged) = wdeck_launcher::process_memory(id)?;
                            Some((a.checked_add(resident)?, s.checked_add(paged)?))
                        })?;
                Some(TaskMemory {
                    task,
                    anonymous,
                    swapped: Some(swapped),
                    estimated: true,
                })
            })
            .collect()
    }
}

impl Core {
    pub(super) fn sample_memory(&mut self, opening: bool) {
        let generation = self.focus.epoch;
        let policy = &mut self.ui.resources;
        if !self.focus.confirmed
            || self
                .focus
                .current
                .as_ref()
                .is_none_or(|scene| owner(scene) != Role::Switcher.task())
            || (!opening
                && (policy.pending.is_some()
                    || policy
                        .sampled
                        .is_some_and(|t| t.elapsed() < Duration::from_secs(2))))
        {
            return;
        }
        policy.sampled = Some(Instant::now());
        // Limit work even if a launcher has hundreds of processes. Never
        // display a partial sum. Importers share one process across drafts.
        let mut budget = 64;
        let mut sources = vec![];
        if let Some(group) = policy.bindings.get(Role::Files.task()) {
            sources.push(Source {
                task: "files".into(),
                group: Some(group.clone()),
                processes: vec![],
            });
        }
        let mut seen = std::collections::HashMap::new();
        for id in self.tasks.groups.values().flatten() {
            *seen.entry(*id).or_insert(0usize) += 1;
        }
        for task in self.tasks.visible_tasks().keys().take(31) {
            let group = policy.bindings.get(*task).cloned();
            let processes = self
                .tasks
                .groups
                .get(*task)
                .filter(|ids| ids.len() <= budget && ids.iter().all(|id| seen.get(id) == Some(&1)))
                .cloned()
                .unwrap_or_default();
            budget -= processes.len();
            sources.push(Source {
                task: (*task).into(),
                group,
                processes,
            });
        }
        let queued = self.workers.queue(Work::Memory(Sample {
            generation,
            sources,
        }));
        policy.pending = queued.then_some(generation);
        if !queued && opening {
            self.ui.emit(Role::Switcher, Event::TaskMemory(vec![]));
        }
    }

    pub(super) fn memory_ready(&mut self, generation: u64, entries: Vec<TaskMemory>) {
        if self.ui.resources.pending != Some(generation) {
            return;
        }
        self.ui.resources.pending = None;
        if self.focus.valid(generation, Role::Switcher) {
            self.ui.emit(Role::Switcher, Event::TaskMemory(entries));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::focus::{Layer, Target};
    #[test]
    fn keyboard_or_toast_does_not_steal_budget_from_an_interactive_app() {
        let mut scene = Scene {
            base: Target::ui(Role::Import, 42, "import:123".into()),
            layer: None,
        };
        assert_eq!(owner(&scene), Role::Import.task());
        scene.layer = Some(Layer {
            role: Role::Shell,
            window: 44,
            passive: true,
        });
        assert_eq!(owner(&scene), Role::Import.task());
        scene.layer.as_mut().unwrap().passive = false;
        assert_eq!(owner(&scene), "shell");
        scene.layer = None;
        scene.base.role = None;
        scene.base.task = "123".into();
        assert_eq!(owner(&scene), "123");
    }
}
