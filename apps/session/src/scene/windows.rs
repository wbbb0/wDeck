//! A visit is a live window, not the task's highest-ranked current window.
//! Only actual root-child map edges can add a new foreground candidate.
use super::*;
use platform::WindowChanges;
use std::collections::VecDeque;
use tasks::{application, WindowIdentity};

#[cfg(test)]
mod tests;

#[derive(Default)]
pub(super) struct Visits {
    recent: VecDeque<(WindowIdentity, Target)>,
    // Another map can supersede an automatic handoff before its compositor
    // acknowledgement. Any explicit navigation advances the epoch.
    pub(super) automatic: Option<(u64, u64)>,
    // XRes can precede the launcher's process census. Retain only the latest
    // unresolved map, never a launch request or a right to focus a later XID.
    unresolved: Option<(u64, Instant, WindowIdentity)>,
}

impl Core {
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
        let live = |id: WindowIdentity| {
            !retired.contains(&id.window)
                && windows
                    .iter()
                    .any(|w| w.mapped && WindowIdentity::from(w) == id)
        };
        let visits = &mut self.focus_guard.windows;
        visits.recent.retain(|(id, _)| live(*id));
        if visits.unresolved.is_some_and(|(_, _, id)| !live(id)) {
            visits.unresolved = None;
        }
        if !retired.is_empty() {
            self.tasks.retire_windows(retired);
        }
        self.activity.retain_window_exits(|task, id| {
            live(id)
                && !windows
                    .iter()
                    .any(|w| self.tasks.direct_confirmation(task, id.window, w) && !self.ui.owns(w))
        });
        let base = &self.intended_scene()?.base;
        let old = self
            .tasks
            .windows
            .iter()
            .find(|w| w.window == base.window && w.mapped)?;
        (base.role.is_none() && !live(old.into())).then(|| base.clone())
    }

    fn window_target(&self, w: &WindowInfo) -> Option<Target> {
        let base = self.tasks.mapped_target(w, |w| self.ui.owns(w))?;
        (!self.ending_task(&base.task)
            && !self.activity.closing(&base.task)
            && self.focus.closing != Some(w.window))
        .then_some(base)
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
            .find_map(|(id, old)| self.live_visit(*id, old))?;
        // The palette remains the owner when only its background disappeared.
        let layer = scene.layer.clone().filter(|l| !l.passive());
        Some(Scene { base, layer })
    }

    fn accepts_new_window(&self) -> bool {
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
                    && !self.activity.closing(&s.base.task)
                    && self.focus.closing.is_none_or(|parent| {
                        s.base.window == parent
                            && s.base.role.is_none()
                            && owns_target(&self.ui, &self.tasks, &s.base, &self.tasks.windows)
                    })
            })
    }

    fn map_candidate(&self, w: &WindowInfo) -> bool {
        if self.ui.owns(w) {
            return false;
        }
        if let Some(parent) = self.focus.closing {
            return self
                .intended_scene()
                .is_some_and(|s| self.tasks.direct_confirmation(&s.base.task, parent, w));
        }
        application(w)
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

    pub(crate) fn request_window(&mut self, scene: Scene) -> Result<()> {
        let generation = self
            .map_generations()
            .map_or(self.focus.compositor, |generations| *generations.start());
        self.request_focus(scene)?;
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
        let mut explicit = activation
            .filter(|_| self.accepts_new_window())
            .and_then(|request| self.activation_target(request))
            .filter(|base| !self.ending_task(&base.task) && !self.activity.closing(&base.task));
        let (mapped, before_request) = changes
            .filter(|c| {
                !c.mapped.is_empty()
                    && self.accepts_new_window()
                    && self
                        .map_generations()
                        .is_some_and(|generations| generations.contains(&c.generation))
            })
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
            if let Some(base) = self.window_target(w) {
                self.remember_window(&base);
                next = Some(base);
                unresolved = None;
            } else if self.tasks.owner(w).is_none() {
                unresolved = Some(WindowIdentity::from(w));
            }
        }
        // A pre-existing confirmation may have no map edge. With no order
        // evidence only a unique direct dialog can take the closing parent's
        // place. Never choose a modal by XID or reselect it by task name.
        if self.focus.closing.is_some()
            && changes.is_none()
            && activation.is_none()
            && self.accepts_new_window()
            && self.map_generations().is_some()
        {
            let mut dialogs = self.tasks.windows.iter().filter(|w| self.map_candidate(w));
            if let (Some(w), None) = (dialogs.next(), dialogs.next()) {
                next = self.window_target(w);
            }
        }
        if let Some(base) = next {
            self.focus.closing = None;
            self.request_window(Scene { base, layer: None })?;
        } else if let Some(scene) = self
            .intended_scene()
            .filter(|s| Some(&s.base) == lost.as_ref())
        {
            if let Some(previous) = self.previous_window(scene) {
                self.request_window(previous)?;
            }
        }
        if let Some(id) = unresolved {
            self.focus_guard.windows.unresolved = Some((self.focus.epoch, Instant::now(), id));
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
            || self.focus.closing.is_some()
            || !self.accepts_new_window()
            || self.map_generations().is_none()
        {
            return Ok(());
        }
        if let Some((epoch, start, id)) = pending.filter(|(epoch, start, _)| {
            *epoch == self.focus.epoch && start.elapsed() < Duration::from_secs(2)
        }) {
            if let Some(w) = self
                .tasks
                .windows
                .iter()
                .find(|w| WindowIdentity::from(*w) == id && application(w) && !self.ui.owns(w))
            {
                if let Some(base) = self.window_target(w) {
                    return self.request_window(Scene { base, layer: None });
                }
                self.focus_guard.windows.unresolved = Some((epoch, start, id));
                return Ok(());
            }
        }
        // A foreign window has no input lease. Promote only that same live
        // identity through the normal release/verify/commit sequence.
        if let Some(base) = current
            .and_then(|current| {
                self.tasks.windows.iter().find(|w| {
                    w.window == current.window
                        && application(w)
                        && Tasks::foreign_id(w) == current.task
                        && !self.ui.owns(w)
                        && self.tasks.owner(w).is_some()
                })
            })
            .and_then(|w| self.window_target(w))
        {
            return self.request_window(Scene { base, layer: None });
        }
        Ok(())
    }
}
