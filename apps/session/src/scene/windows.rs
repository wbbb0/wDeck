//! Map order ranks foreground candidates across tasks, including independent
//! foreign windows. Only Tasks knows the confirmed order within one task.
use super::*;
use platform::WindowChanges;
use std::collections::VecDeque;
use tasks::{application, WindowIdentity};

#[cfg(test)]
mod tests;

#[derive(Default)]
pub(super) struct Visits {
    origin: Option<WindowPin>,
    handoff: Option<Handoff>,
    recent: VecDeque<(WindowIdentity, Target)>,
    // Another map can supersede an automatic handoff before its compositor
    // acknowledgement. Any explicit navigation advances the epoch.
    pub(super) automatic: Option<(u64, u64)>,
    // XRes can precede the launcher's process census. Retain only the latest
    // unresolved map, never a launch request or a right to focus a later XID.
    unresolved: Option<PendingMap>,
    // Only for visit attribution after the same foreign window gains an owner.
    steam_foreign: Option<(WindowIdentity, u64)>,
}

struct PendingMap {
    epoch: u64,
    start: Instant,
    identity: WindowIdentity,
    steam_lifetime: Option<u64>,
}

impl Visits {
    pub(super) fn committed(&mut self, base: &Target) {
        self.automatic = None;
        if self
            .steam_foreign
            .is_some_and(|(id, _)| id.window != base.window || !base.task.starts_with("window:"))
        {
            self.steam_foreign = None;
        }
    }

    pub(super) fn clear_switcher(&mut self) {
        self.origin = None;
        self.handoff = None;
    }
}

struct Handoff {
    epoch: u64,
    pin: WindowPin,
    returning: bool,
}

struct WindowPin {
    target: Target,
    identity: WindowIdentity,
    life: u64,
    incarnation: u64,
}

impl Core {
    fn pin_window(&self, target: &Target) -> Option<WindowPin> {
        let w = self
            .tasks
            .windows
            .iter()
            .find(|w| w.window == target.window && w.mapped)?;
        Some(WindowPin {
            target: target.clone(),
            identity: w.into(),
            life: self.tasks.life(w),
            incarnation: self.tasks.incarnation(&target.task)?,
        })
    }

    pub(super) fn pin_switcher_origin(&mut self, base: &Target) {
        self.focus_guard.windows.origin =
            if base.role.is_none() && !base.task.starts_with("window:") {
                self.pin_window(base)
            } else {
                None
            };
    }

    // Never follow a candidate in the global visit list into another task.
    pub(crate) fn switcher_return(&self) -> Option<Option<Target>> {
        let pin = self.focus_guard.windows.origin.as_ref()?;
        if self.tasks.incarnation(&pin.target.task) != Some(pin.incarnation) {
            return Some(None);
        }
        let preferred = self
            .live_visit(pin.identity, &pin.target)
            .filter(|t| {
                t.task == pin.target.task && self.pin_window(t).is_some_and(|p| p.life == pin.life)
            })
            .map(|_| pin.identity);
        let base = self
            .tasks
            .restored(&pin.target, &self.tasks.windows, preferred)
            .filter(|t| self.can_switch_window(t));
        Some(base)
    }

    fn can_switch_window(&self, base: &Target) -> bool {
        !self.ending_task(&base.task)
            && !self.activity.closing_task(&base.task)
            && self
                .tasks
                .windows
                .iter()
                .any(|w| w.window == base.window && !self.ui.owns(w))
    }

    // A map or X focus edge supplies an explicit preference, not permission
    // to bypass a blocking modal. Closing parents admit only direct prompts.
    pub(super) fn blocking_window(
        &self,
        scene: &Scene,
        inventory: &[WindowInfo],
    ) -> Option<Target> {
        let base = &scene.base;
        if base.role.is_some()
            || !scene.base_exposed()
            || base.task.starts_with("window:")
            || !inventory.iter().any(|w| w.modal)
            || self
                .focus
                .current
                .as_ref()
                .and_then(Scene::switcher)
                .is_some()
            || self.closing_parent().is_some_and(|p| p.task == base.task)
        {
            return None;
        }
        let requested = inventory.iter().find(|w| {
            w.window == base.window
                && application(w)
                && !self.tasks.ephemeral(w)
                && self.tasks.owner(w) == Some(&base.task)
        })?;
        self.tasks
            .restored(base, inventory, Some(requested.into()))
            .filter(|t| {
                t.window != base.window
                    && inventory
                        .iter()
                        .any(|w| w.window == t.window && !self.ui.owns(w))
            })
    }

    pub(super) fn guard_window_handoff(&mut self, epoch: u64) {
        let next = self
            .focus
            .target
            .as_ref()
            .filter(|s| s.owner().role.is_none() && !s.base.task.starts_with("window:"));
        self.focus_guard.windows.handoff = next
            .filter(|_| {
                self.focus
                    .current
                    .as_ref()
                    .and_then(Scene::switcher)
                    .is_some()
            })
            .and_then(|s| self.pin_window(&s.base))
            .map(|pin| Handoff {
                epoch,
                pin,
                returning: false,
            });
    }

    pub(super) fn window_handoff_valid(&self, inventory: &[WindowInfo]) -> bool {
        let Some(handoff) = self
            .focus_guard
            .windows
            .handoff
            .as_ref()
            .filter(|h| h.epoch == self.focus.epoch)
        else {
            return true;
        };
        let pin = &handoff.pin;
        self.can_switch_window(&pin.target)
            && inventory
                .iter()
                .any(|w| WindowIdentity::from(w) == pin.identity && self.tasks.life(w) == pin.life)
            && self
                .tasks
                .restored(&pin.target, inventory, Some(pin.identity))
                .as_ref()
                == Some(&pin.target)
    }

    pub(super) fn interrupted_window_handoff(&mut self) -> Result<()> {
        // Only B follows a replacement in the original task. A stale user
        // selection returns control to the picker without changing its origin.
        if self
            .focus_guard
            .windows
            .handoff
            .as_ref()
            .is_some_and(|h| h.returning)
        {
            return self.finish_window_return();
        }
        let Some(mut scene) = self
            .focus
            .current
            .clone()
            .filter(|s| s.switcher().is_some())
        else {
            return self.home_under_switcher();
        };
        let base = match self.switcher_return() {
            Some(Some(base)) => base,
            None if owns_target(&self.ui, &self.tasks, &scene.base, &self.tasks.windows) => {
                return self.request_focus(scene);
            }
            _ => return self.home_under_switcher(),
        };
        scene.base = base;
        self.request_focus(scene)
    }

    fn window_options(&self, id: &str, revision: u64) -> Vec<&WindowInfo> {
        if self.tasks.revision(id) != Some(revision)
            || self.ending_task(id)
            || self.activity.closing(id)
            || self.monitor.motion.closing(self.focus.epoch)
            || !self.focus.valid(self.focus.epoch, Role::Switcher)
        {
            return vec![];
        }
        let windows = self.tasks.ordered(id, &self.tasks.windows, None);
        if windows.len() < 2 || windows.iter().any(|w| self.ui.owns(w)) {
            return vec![];
        }
        windows
    }

    pub(crate) fn offer_windows(&self, id: &str, offset: usize, revision: u64, request: u64) {
        let windows = self.window_options(id, revision);
        // Public labels must not leak document titles or prompt contents.
        let mut keys: Vec<_> = windows.iter().map(|w| self.tasks.life(w)).collect();
        keys.sort_unstable();
        let more = windows.len().saturating_sub(offset) > TASK_WINDOW_PAGE;
        let choices = windows
            .into_iter()
            .skip(offset)
            .take(TASK_WINDOW_PAGE)
            .map(|w| {
                let key = self.tasks.life(w);
                let number = keys.partition_point(|k| *k < key) + 1;
                let kind = if w.modal {
                    "模态对话框"
                } else if w.dialog() {
                    "对话框"
                } else {
                    "窗口"
                };
                (key, format!("{kind} {number}"))
            })
            .collect();
        self.ui.emit(
            Role::Switcher,
            Event::TaskWindows {
                request,
                revision,
                more,
                choices,
            },
        );
    }

    pub(crate) fn choose_window(&mut self, id: &str, revision: u64, key: u64) -> Result<()> {
        let base = self
            .window_options(id, revision)
            .into_iter()
            .find(|w| key != 0 && self.tasks.life(w) == key)
            .and_then(|w| self.tasks.mapped_target(w, |w| self.ui.owns(w)))
            .filter(|base| base.task == id);
        let Some(base) = base else {
            self.cards();
            return Ok(());
        };
        // The task card may depict a different window. Do not expand its
        // pixels or rewrite selection until the new input owner is verified.
        self.request_focus(self.window_scene(base))
    }

    fn window_scene(&self, base: Target) -> Scene {
        self.keyboard_return_scene(&base.task)
            .filter(|s| s.base == base)
            .unwrap_or(Scene { base, layer: None })
    }

    pub(crate) fn reveal_window(&mut self, base: Target) -> Result<()> {
        self.request_focus(self.window_scene(base))?;
        if let Some(handoff) = self.focus_guard.windows.handoff.as_mut() {
            handoff.returning = true;
        }
        Ok(())
    }

    pub(super) fn remember_window(&mut self, target: &Target) {
        let Some(w) = self
            .tasks
            .windows
            .iter()
            .find(|w| w.mapped && w.window == target.window)
        else {
            return;
        };
        let visits = &mut self.focus_guard.windows.recent;
        visits.retain(|(old, _)| old.window != w.window);
        visits.push_front((w.into(), target.clone()));
        visits.truncate(64);
    }

    pub(super) fn track_windows(
        &mut self,
        windows: &[WindowInfo],
        changes: Option<&WindowChanges>,
    ) -> Option<Target> {
        let retired = changes.map_or(&[][..], |c| c.retired.as_slice());
        let lifetime = |id: WindowIdentity| {
            if retired.contains(&id.window) {
                return None;
            }
            windows
                .iter()
                .find(|w| w.mapped && WindowIdentity::from(*w) == id)
                .map(|w| w.lifetime)
        };
        let live = |id| lifetime(id).is_some();
        let visits = &mut self.focus_guard.windows;
        visits.recent.retain(|(id, _)| live(*id));
        if visits
            .unresolved
            .as_ref()
            .is_some_and(|m| !live(m.identity))
        {
            visits.unresolved = None;
        }
        if visits
            .steam_foreign
            .is_some_and(|(id, life)| lifetime(id) != Some(life))
        {
            visits.steam_foreign = None;
        }
        if !retired.is_empty() {
            self.tasks.retire_windows(retired);
        }
        let base = &self.intended_scene()?.base;
        let old = self
            .tasks
            .windows
            .iter()
            .find(|w| w.window == base.window && w.mapped)?;
        (base.role.is_none() && !live(old.into())).then(|| base.clone())
    }

    // Both ownership updates and X11 inventories can retire a close target.
    pub(crate) fn prune_windows(&mut self) {
        self.tasks.prune_windows();
        self.activity.retain_window_exits(|task, id, life| {
            self.tasks.windows.iter().any(|w| {
                WindowIdentity::from(w) == id
                    && application(w)
                    && !self.ui.owns(w)
                    && self.tasks.owner(w) == Some(task)
                    && self.tasks.life(w) == life
            })
        });
    }

    // A new window may precede the launcher's first process inventory. Keep
    // its map unresolved until we can distinguish it from a shortcut target.
    fn new_map_target(&self, w: &WindowInfo) -> Option<Target> {
        let base = self.window_target(w)?;
        if self.monitor.shortcut_starts.contains(&base.task)
            || base.task.starts_with("window:") && !self.monitor.shortcut_starts.is_empty()
        {
            return None;
        }
        Some(base)
    }

    fn window_target(&self, w: &WindowInfo) -> Option<Target> {
        let base = self.tasks.mapped_target(w, |w| self.ui.owns(w))?;
        (!self.ending_task(&base.task) && !self.activity.closing_task(&base.task)).then_some(base)
    }

    fn live_visit(&self, id: WindowIdentity, old: &Target) -> Option<Target> {
        let w = self
            .tasks
            .windows
            .iter()
            .find(|w| w.mapped && WindowIdentity::from(*w) == id)?;
        if let Some(role) = old.role {
            return (self.known_task(&old.task) && self.ui.verified(role, w)).then(|| old.clone());
        }
        if !application(w)
            || self.ui.owns(w)
            || (old.app_id != 0 && w.app_id != 0 && w.app_id != old.app_id)
        {
            return None;
        }
        let base = self.window_target(w)?;
        (base.task == old.task || old.task.starts_with("window:")).then_some(base)
    }

    /// Removing a menu or sidebar restores the exact underlying window.
    /// Choosing the task's default window here can jump to an older dialog.
    pub(crate) fn resume_window(&self, scene: &Scene) -> Option<Target> {
        self.focus_guard
            .windows
            .recent
            .iter()
            .find(|(_, old)| old == &scene.base)
            .and_then(|(id, old)| self.live_visit(*id, old))
            .or_else(|| self.previous_window(scene).map(|s| s.base))
    }

    pub(super) fn previous_window(&self, scene: &Scene) -> Option<Scene> {
        if !self.managed
            || scene.base.role.is_some()
            || !self.monitor.seat.accepts_input()
            || self.control.leaving.is_some()
            || self.switching.blocks_commands()
            || self.waiting.is_some()
        {
            return None;
        }
        let base = self
            .focus_guard
            .windows
            .recent
            .iter()
            .filter(|(_, old)| old.window != scene.base.window)
            .find_map(|(id, old)| {
                let candidate = self.live_visit(*id, old)?;
                if candidate.role.is_some() || candidate.task.starts_with("window:") {
                    return Some(candidate);
                }
                self.tasks
                    .restored(&candidate, &self.tasks.windows, None)
                    .filter(|base| self.can_switch_window(base))
            })?;
        // The palette remains the owner when only its background disappeared.
        let layer = scene.layer.clone().filter(|l| !l.passive());
        Some(Scene { base, layer })
    }

    pub(super) fn accepts_new_window(&self) -> bool {
        self.managed
            && self.monitor.seat.accepts_input()
            && self.launch_handoff_allowed()
            && !self.switching.blocks_commands()
            && self.waiting.is_none()
            && (!self.monitor.motion.closing(self.focus.epoch)
                || self
                    .monitor
                    .motion
                    .launch_to_refocus(self.focus.epoch)
                    .is_some())
            && self.intended_scene().is_some_and(|s| {
                s.layer.as_ref().is_none_or(Layer::passthrough)
                    && !self.ending_task(&s.base.task)
                    && !self.activity.closing_task(&s.base.task)
            })
    }

    fn closing_parent(&self) -> Option<&Target> {
        self.intended_scene()
            .map(|s| &s.base)
            .filter(|base| self.activity.closing_parent(base))
    }

    fn confirmation(&self, parent: &Target, w: &WindowInfo) -> bool {
        !self.ui.owns(w)
            && (w.app_id == 0 || parent.app_id == 0 || w.app_id == parent.app_id)
            && self
                .tasks
                .direct_confirmation(&parent.task, parent.window, w)
    }

    pub(super) fn unique_confirmation(&self, inventory: &[WindowInfo]) -> Option<Target> {
        let parent = self.closing_parent()?;
        let mut dialogs = inventory.iter().filter(|w| self.confirmation(parent, w));
        let first = dialogs.next()?;
        if dialogs.next().is_some() {
            return None;
        }
        self.window_target(first)
    }

    fn map_candidate(&self, w: &WindowInfo) -> bool {
        match self.closing_parent() {
            Some(parent) => self.confirmation(parent, w),
            None => !self.ui.owns(w) && application(w),
        }
    }

    // Only a qualified direct prompt can resolve a foreground close. Keep the
    // wait until a handoff has actually been requested, including on scan-only
    // inventories and when the X focus edge arrives first.
    pub(super) fn take_window(&mut self, base: Target) -> Result<()> {
        let resolve = self.closing_parent().map(|parent| parent.task.clone());
        self.request_window(Scene { base, layer: None })?;
        if let Some(task) = resolve {
            self.activity.clear_exit(&task);
        }
        Ok(())
    }

    pub(super) fn external_confirmation(
        &self,
        parent: &Target,
        window: Option<u32>,
    ) -> Option<Target> {
        if !self.accepts_new_window() || self.closing_parent() != Some(parent) {
            return None;
        }
        let w = self
            .tasks
            .windows
            .iter()
            .find(|w| Some(w.window) == window && self.confirmation(parent, w))?;
        self.window_target(w)
    }

    fn map_generations(&self) -> Option<std::ops::RangeInclusive<u64>> {
        let epoch = self.focus.epoch;
        if let Some((_, generation)) = self
            .focus_guard
            .windows
            .automatic
            .filter(|(e, _)| *e == epoch)
        {
            return Some(generation..=self.focus.compositor);
        }
        if self.focus.phase != Phase::Idle {
            return None;
        }
        if let Some(source) = self.focus_guard.suspended_source(epoch) {
            return Some(source..=source);
        }
        self.focus
            .compositor_generations()
            .filter(|_| self.focus.confirmed)
    }

    fn steam_game_starting(&self) -> bool {
        self.monitor
            .game_launches
            .values()
            .any(library::GameLaunch::is_steam)
    }

    pub(crate) fn request_window(&mut self, scene: Scene) -> Result<()> {
        self.request_mapped_window(scene, self.steam_game_starting())
    }

    fn request_mapped_window(&mut self, scene: Scene, steam_game: bool) -> Result<()> {
        let generation = self
            .map_generations()
            .map_or(self.focus.compositor, |generations| *generations.start());
        // A map or a late owner promotion can expose Steam before its game
        // prompt is recognized. The Home waiting card may already be gone.
        let steam_prompt = steam_game && scene.base.task == "steam" && scene.base_exposed();
        let foreign = if steam_game && scene.base.task.starts_with("window:") {
            self.tasks
                .windows
                .iter()
                .find(|w| w.mapped && w.window == scene.base.window)
                .map(|w| (WindowIdentity::from(w), w.lifetime))
        } else {
            None
        };
        self.request_focus(scene)?;
        if steam_prompt {
            self.monitor.playtime.steam_launch_prompt();
        }
        self.focus_guard.windows.steam_foreign = foreign;
        self.focus_guard.windows.automatic = Some((self.focus.epoch, generation));
        Ok(())
    }

    pub(super) fn route_windows(
        &mut self,
        changes: Option<&WindowChanges>,
        activation: Option<platform::Activation>,
        lost: Option<Target>,
    ) -> Result<()> {
        let mut next = None;
        let mut unresolved = None;
        // Resolve against the old scene. Starting even one handoff here
        // would invalidate another, later intent from this same batch.
        let accepts = self.accepts_new_window();
        let generations = self.map_generations();
        let valid = |generation| {
            generations
                .as_ref()
                .is_some_and(|g| g.contains(&generation))
        };
        let mut explicit = activation
            .filter(|_| accepts)
            .and_then(|request| self.activation_target(request))
            .filter(|base| {
                !self.ending_task(&base.task)
                    && !self.activity.closing_task(&base.task)
                    && self.closing_parent().is_none_or(|parent| {
                        self.tasks
                            .windows
                            .iter()
                            .any(|w| w.window == base.window && self.confirmation(parent, w))
                    })
            });
        let (mapped, before_request) = changes
            .filter(|c| !c.mapped.is_empty() && accepts && valid(c.generation))
            .map_or((&[][..], 0), |c| (c.mapped.as_slice(), c.before_request));
        for index in 0..=mapped.len() {
            if index == before_request {
                if let Some(base) = explicit.take() {
                    self.remember_window(&base);
                    next = Some(base);
                    unresolved = None;
                }
            }
            let Some(xid) = mapped.get(index) else { break };
            let Some(w) = self
                .tasks
                .windows
                .iter()
                .find(|w| w.window == *xid && self.map_candidate(w))
            else {
                continue;
            };
            if let Some(base) = self.new_map_target(w) {
                self.remember_window(&base);
                next = Some(base);
                unresolved = None;
            } else if self.tasks.owner(w).is_none() {
                unresolved = Some((WindowIdentity::from(w), w.lifetime));
            }
        }
        // A pre-existing confirmation may have no map edge. With no order
        // evidence only a unique direct dialog can take the closing parent's
        // place. Never choose a modal by XID or reselect it by task name.
        if next.is_none()
            && accepts
            && generations.is_some()
            && changes.is_none_or(|c| valid(c.generation))
            && activation.is_none_or(|r| valid(r.generation))
        {
            next = self.unique_confirmation(&self.tasks.windows);
            // WM_TRANSIENT_FOR and the modal state can change without a map.
            if next.is_none()
                && lost.is_none()
                && (self.focus.unobstructed() || self.focus.passive_shell_visible())
            {
                next = self
                    .focus
                    .current
                    .as_ref()
                    .and_then(|s| self.blocking_window(s, &self.tasks.windows));
            }
        }
        if let Some(base) = next {
            self.take_window(base)?;
        } else if let Some(scene) = self
            .intended_scene()
            .filter(|s| Some(&s.base) == lost.as_ref())
        {
            if let Some(previous) = self.previous_window(scene) {
                self.request_window(previous)?;
            }
        }
        if let Some((identity, lifetime)) = unresolved {
            self.focus_guard.windows.unresolved = Some(PendingMap {
                epoch: self.focus.epoch,
                start: Instant::now(),
                identity,
                steam_lifetime: self.steam_game_starting().then_some(lifetime),
            });
        }
        Ok(())
    }

    pub(crate) fn recheck_window_owner(&mut self) -> Result<()> {
        let pending = self.focus_guard.windows.unresolved.take();
        let current = self
            .intended_scene()
            .map(|s| &s.base)
            .filter(|base| base.task.starts_with("window:"));
        if (pending.is_none() && current.is_none())
            || self.closing_parent().is_some()
            || !self.accepts_new_window()
            || self.map_generations().is_none()
        {
            return Ok(());
        }
        if let Some(map) = pending.filter(|map| {
            map.epoch == self.focus.epoch && map.start.elapsed() < Duration::from_secs(2)
        }) {
            if let Some(w) = self.tasks.windows.iter().find(|w| {
                WindowIdentity::from(*w) == map.identity && application(w) && !self.ui.owns(w)
            }) {
                if let Some(base) = self.new_map_target(w) {
                    return self.request_mapped_window(
                        Scene { base, layer: None },
                        map.steam_lifetime == Some(w.lifetime),
                    );
                }
                if self.tasks.owner(w).is_none() {
                    self.focus_guard.windows.unresolved = Some(map);
                }
                return Ok(());
            }
        }
        // A foreign window has no input lease. Promote only that same live
        // identity through the normal release/verify/commit sequence.
        if let Some((base, steam_game)) = current
            .and_then(|current| {
                self.tasks.windows.iter().find(|w| {
                    w.window == current.window
                        && application(w)
                        && Tasks::foreign_id(w) == current.task
                        && !self.ui.owns(w)
                        && self.tasks.owner(w).is_some()
                })
            })
            .and_then(|w| {
                let from_game =
                    self.focus_guard.windows.steam_foreign == Some((w.into(), w.lifetime));
                Some((self.window_target(w)?, from_game))
            })
        {
            return self.request_mapped_window(Scene { base, layer: None }, steam_game);
        }
        Ok(())
    }
}
