//! A sidebar can borrow the visible *picture* of a keyboard. Input authority
//! never crosses that boundary: both the worker and the UI get new leases.
use super::*;
use crate::{focus::Target, tasks::WindowIdentity};
use platform::WindowInfo;

#[derive(Debug)]
pub(super) struct Backdrop {
    base: Target,
    identity: WindowIdentity,
    shell: u32,
    client: u64,
    sidebar_epoch: u64,
    editor_verified: bool,
}

fn identity(window: u32, windows: &[WindowInfo]) -> Option<WindowIdentity> {
    windows
        .iter()
        .find(|w| {
            w.window == window && w.mapped && w.pid_verified && w.pid != 0 && w.start_time.is_some()
        })
        .map(WindowIdentity::from)
}

impl Backdrop {
    fn matches(&self, scene: &Scene, windows: &[WindowInfo], client: Option<u64>) -> bool {
        self.base == scene.base
            && scene.keyboard_host().or_else(|| scene.sidebar_host()) == Some(self.shell)
            && client == Some(self.client)
            && identity(self.base.window, windows) == Some(self.identity)
    }

    fn can_return(&self, epoch: u64, current: &Scene, next: &Scene) -> bool {
        self.sidebar_epoch == epoch
            && current.sidebar_host() == Some(self.shell)
            && current.base == self.base
            && next.keyboard_host() == Some(self.shell)
            && next.base == self.base
    }
}

impl Core {
    fn make_backdrop(&self, next: &Scene) -> Option<Backdrop> {
        let kb = &self.control.keyboard;
        let shell = next.sidebar_host()?;
        let current = self.focus.current.as_ref()?;
        if kb.visible.is_none()
            || !self.focus.passive_shell_visible()
            || current.base != next.base
            || current.keyboard_host() != Some(shell)
            || self.control.idle.input_blocked()
            || self.control.leaving.is_some()
        {
            return None;
        }
        Some(Backdrop {
            base: next.base.clone(),
            identity: identity(next.base.window, &self.tasks.windows)?,
            shell,
            client: self.ui.epoch(Role::Shell)?,
            sidebar_epoch: self.focus.epoch + 1,
            editor_verified: !kb.automatic,
        })
    }

    /// Only a regular animated dismissal can request this scene. Explicit
    /// navigation (including a link to settings in the same Home) discards it.
    pub(crate) fn keyboard_return_scene(&self, destination: &str) -> Option<Scene> {
        let kb = &self.control.keyboard;
        let saved = kb.backdrop.as_ref()?;
        let current = self.focus.current.as_ref()?;
        if !self.focus.confirmed
            || saved.base.task != destination
            || self.control.idle.input_blocked()
            || self.control.leaving.is_some()
            || (kb.automatic && !kb.auto)
            || self.window_for(Role::Shell) != Some(saved.shell)
            || !saved.matches(current, &self.tasks.windows, self.ui.epoch(Role::Shell))
        {
            return None;
        }
        // A launcher may have replaced its active window while the sidebar was open.
        let base = match saved.base.role {
            Some(role) => Target::ui(role, self.window_for(role)?, destination.into()),
            None => self.tasks.target(destination, |w| self.ui.owns(w))?,
        };
        if base != saved.base {
            return None;
        }
        let next = current.return_to_keyboard()?;
        saved
            .can_return(self.focus.epoch, current, &next)
            .then_some(next)
    }

    pub(crate) fn keyboard_handoff(&mut self, next: &mut Scene) {
        if next.keyboard_host().is_some() {
            if self.keyboard_return_scene(&next.base.task).as_ref() == Some(next) {
                // No intervening capture is live; the new one is reserved at
                // ConfirmFocus, before any game mappings can become active.
                self.end_keyboard_routes(true);
                return;
            }
            // Recovery/retry must never resurrect a prior interactive overlay.
            next.layer = None;
        } else if let Some(saved) = self.make_backdrop(next) {
            let kb = &mut self.control.keyboard;
            if let Some(probe) = kb.probe.as_mut() {
                let result = if kb.automatic {
                    probe.park()
                } else {
                    probe.target(0, 0, 0)
                };
                if result.is_err() {
                    kb.probe = None;
                }
            }
            kb.visible = None;
            kb.backdrop = Some(saved);
            self.ui.emit(Role::Shell, Event::KeyboardBackdrop);
            self.end_keyboard_routes(true);
            return;
        }
        self.reset_keyboard(true);
    }

    pub(crate) fn reserve_keyboard_return(&mut self) -> Option<u64> {
        self.focus.target.as_ref()?.keyboard_host()?;
        Some(
            self.control
                .keyboard
                .routing
                .reserve(Some((Role::Shell, 0))),
        )
    }

    pub(crate) fn valid_keyboard_return(&self, scene: &Scene, windows: &[WindowInfo]) -> bool {
        if scene.keyboard_host().is_none() {
            return true;
        }
        self.control
            .keyboard
            .backdrop
            .as_ref()
            .is_some_and(|saved| {
                saved.sidebar_epoch + 1 == self.focus.epoch
                    && saved.matches(scene, windows, self.ui.epoch(Role::Shell))
                    && windows.iter().any(|w| {
                        w.mapped && w.window == saved.shell && self.ui.verified(Role::Shell, w)
                    })
            })
    }

    pub(super) fn recheck_keyboard_editor(&mut self, scene: &Scene) -> Result<()> {
        let kb = &mut self.control.keyboard;
        if let (Some(saved), Some(probe)) = (&kb.backdrop, &mut kb.probe) {
            if kb.auto
                && probe
                    .resume(self.focus.epoch, scene.base.window, saved.identity.pid)
                    .is_ok()
            {
                return Ok(());
            }
        }
        self.hide_keyboard()
    }

    pub(super) fn awaiting_keyboard_editor(&self) -> bool {
        self.control
            .keyboard
            .backdrop
            .as_ref()
            .is_some_and(|saved| {
                !saved.editor_verified && saved.sidebar_epoch + 1 == self.focus.epoch
            })
            && self.focus.passive_shell_visible()
    }

    pub(super) fn keyboard_editor_confirmed(&mut self) {
        if let Some(saved) = &mut self.control.keyboard.backdrop {
            saved.editor_verified = true;
        }
    }

    pub(super) fn finish_keyboard_return(&mut self) -> Result<()> {
        let kb = &self.control.keyboard;
        let Some(saved) = kb.backdrop.as_ref() else {
            return Ok(());
        };
        if !self.focus.passive_shell_visible() || !saved.editor_verified || !kb.routing.ready() {
            return Ok(());
        }
        if self.control.idle.input_blocked()
            || self.control.leaving.is_some()
            || !self
                .focus
                .current
                .as_ref()
                .is_some_and(|scene| self.valid_keyboard_return(scene, &self.tasks.windows))
        {
            return self.hide_keyboard();
        }
        let token = self.focus.compositor;
        self.control.keyboard.opening = Some(token);
        self.keyboard_ack(token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::focus::Layer;

    #[test]
    fn picture_is_bound_to_the_window_process_shell_and_sidebar_visit() {
        let mut w = WindowInfo {
            window: 41,
            pid: 55,
            pid_verified: true,
            start_time: Some(112),
            transient_for: None,
            kind: platform::WindowKind::Normal,
            override_redirect: false,
            modal: false,
            app_id: 555,
            class: "client".into(),
            title: "a".into(),
            mapped: true,
            overlay: false,
            supports_delete: true,
        };
        let mut side = Scene {
            base: Target {
                task: "example".into(),
                role: None,
                window: w.window,
                app_id: w.app_id,
            },
            layer: Some(Layer::new(Role::Shell, 88, false)),
        };
        let saved = Backdrop {
            base: side.base.clone(),
            identity: WindowIdentity::from(&w),
            shell: 88,
            client: 13,
            sidebar_epoch: 9,
            editor_verified: true,
        };
        let next = side.return_to_keyboard().unwrap();
        let same =
            |scene: &Scene, w: &WindowInfo| saved.matches(scene, std::slice::from_ref(w), Some(13));
        assert!(same(&side, &w) && same(&next, &w));
        assert!(saved.can_return(9, &side, &next));
        assert!(!saved.can_return(10, &side, &next));
        assert!(!saved.matches(&next, std::slice::from_ref(&w), Some(14)));
        w.title = "title can change".into();
        assert!(same(&next, &w));
        for i in 0..6 {
            let mut invalid = w.clone();
            match i {
                0 => invalid.start_time = Some(113),
                1 => invalid.pid = 56,
                2 => invalid.mapped = false,
                3 => invalid.window = 42,
                4 => invalid.start_time = None,
                _ => invalid.pid_verified = false,
            }
            assert!(!same(&next, &invalid));
        }
        side.layer = Some(Layer::new(Role::Shell, 89, false));
        assert!(!saved.can_return(9, &side, &next));
        assert!(!same(&side, &w));
        side.layer = Some(Layer::new(Role::Shell, 88, false));
        side.base.task = "another".into();
        assert!(!same(&side, &w));
        assert!(!saved.can_return(9, &side, &next));
    }
}
