//! Scope policy is separate from task registration, focus and input routing.
//! Never infer ownership from a Steam app id, a window or a shared launcher.
mod memory;
use crate::focus::Scene;
pub(super) use memory::{Reading, Sample};
use std::{collections::HashMap, process::Command};
use wdeck_launcher::{ResourceGroup, SessionGroups};
use wdeck_protocol::Role;

#[derive(Default)]
pub struct Policy {
    pub groups: Option<SessionGroups>,
    bindings: HashMap<String, (u64, ResourceGroup)>,
    serial: u64,
    selected: String,
    keyboard: Option<Role>,
    memory: memory::Monitor,
}

fn owner(scene: &Scene) -> &str {
    if let Some(layer) = scene.layer.as_ref().filter(|l| !l.passive()) {
        layer.host().task()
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
    pub fn prepare(&self, cmd: &mut Command) -> Option<ResourceGroup> {
        let group = self.groups.as_ref()?.child()?;
        group.attach(cmd);
        Some(group)
    }
    pub fn bind(&mut self, id: &str, group: ResourceGroup) {
        if self.groups.is_none() {
            return;
        }
        self.forget(id);
        if self.boosted(id) {
            group.foreground(true);
        }
        self.serial += 1;
        self.bindings.insert(id.to_owned(), (self.serial, group));
    }
    pub fn forget(&mut self, id: &str) -> Option<ResourceGroup> {
        let (_, group) = self.bindings.remove(id)?;
        if self.boosted(id) {
            group.foreground(false);
        }
        Some(group)
    }
    pub fn focus(&mut self, scene: &Scene) {
        // A nested sidebar reuses the switcher process but changes the page.
        self.memory = Default::default();
        self.select(owner(scene));
    }
    fn boosted(&self, id: &str) -> bool {
        self.selected == id || self.keyboard.is_some_and(|r| r.task() == id)
    }
    fn update(&self, id: &str) {
        if let Some((_, group)) = self.bindings.get(id) {
            group.foreground(self.boosted(id));
        }
    }
    // A passive keyboard is concurrent with its text target. An ordinary
    // notification, volume HUD or idle touchpad never receives this boost.
    pub fn keyboard(&mut self, role: Option<Role>) {
        if self.keyboard != role {
            if let Some(old) = std::mem::replace(&mut self.keyboard, role) {
                self.update(old.task());
            }
            if let Some(new) = role {
                self.update(new.task());
            }
        }
    }
    pub fn select(&mut self, id: &str) {
        if self.selected != id {
            let old = std::mem::replace(&mut self.selected, id.to_owned());
            self.update(&old);
            self.update(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::focus::{Layer, Target};
    #[test]
    fn passive_keyboard_boost_is_additive_and_can_move_displays() {
        let mut policy = Policy::default();
        policy.select("game");
        policy.keyboard(Some(Role::Shell));
        assert!(policy.boosted("game") && policy.boosted("shell"));
        policy.keyboard(Some(Role::Bottom));
        assert!(!policy.boosted("shell") && policy.boosted("bottom"));
        policy.select("home");
        assert!(policy.boosted("home") && !policy.boosted("game"));
        policy.keyboard(None);
        assert!(policy.boosted("home") && !policy.boosted("bottom"));
    }

    #[test]
    fn keyboard_or_toast_does_not_steal_budget_from_an_interactive_app() {
        let mut scene = Scene {
            base: Target::ui(Role::Import, 42, "import:123".into()),
            layer: None,
        };
        assert_eq!(owner(&scene), Role::Import.task());
        scene.layer = Some(Layer::new(Role::Shell, 44, true));
        assert_eq!(owner(&scene), Role::Import.task());
        scene.layer = Some(Layer::new(Role::Shell, 44, false));
        assert_eq!(owner(&scene), "shell");
        scene.layer = None;
        scene.base.role = None;
        scene.base.task = "123".into();
        assert_eq!(owner(&scene), "123");
    }
}
