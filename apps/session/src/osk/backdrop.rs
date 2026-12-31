//! A sidebar or task switcher can park a keyboard. Input authority
//! never crosses that boundary: both the worker and the UI get new leases.
use super::*;
use crate::{focus::Target, tasks::WindowIdentity};
use platform::WindowInfo;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Cover {
    Editor,
    Sidebar,
    WaitingForSwitcher,
    Switcher(u32),
}

#[derive(Clone, Debug)]
pub(super) struct Backdrop {
    base: Target,
    identity: WindowIdentity,
    shell: u32,
    client: u64,
    cover: Cover,
    cover_epoch: u64,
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
    fn covered_by(&self, scene: &Scene) -> bool {
        match self.cover {
            Cover::Sidebar => scene.sidebar_host() == Some(self.shell),
            Cover::Editor | Cover::WaitingForSwitcher => scene.keyboard_host() == Some(self.shell),
            Cover::Switcher(host) => scene.switcher() == Some(host),
        }
    }

    fn return_epoch(&self) -> u64 {
        self.cover_epoch + u64::from(self.cover != Cover::Editor)
    }

    fn matches(&self, scene: &Scene, windows: &[WindowInfo], client: Option<u64>) -> bool {
        self.base == scene.base
            && (scene.keyboard_host() == Some(self.shell) || self.covered_by(scene))
            && client == Some(self.client)
            && identity(self.base.window, windows) == Some(self.identity)
    }

    fn continue_cover(&mut self, epoch: u64, current: &Scene, next: &Scene) -> bool {
        let Some(host) = next.switcher() else {
            return false;
        };
        if self.cover_epoch != epoch
            || !self.covered_by(current)
            || self.base != current.base
            || self.base != next.base
        {
            return false;
        }
        match self.cover {
            Cover::WaitingForSwitcher if !next.sidebar_over_switcher() => {}
            Cover::Switcher(old)
                if host == old
                    && current.sidebar_over_switcher() != next.sidebar_over_switcher() => {}
            _ => return false,
        }
        self.cover = Cover::Switcher(host);
        self.cover_epoch += 1;
        true
    }

    fn can_return(&self, epoch: u64, current: &Scene, next: &Scene) -> bool {
        self.cover_epoch == epoch
            && !matches!(self.cover, Cover::WaitingForSwitcher | Cover::Editor)
            && self.covered_by(current)
            && !current.sidebar_over_switcher()
            && current.base == self.base
            && next.keyboard_host() == Some(self.shell)
            && next.base == self.base
    }
}

impl Core {
    fn make_backdrop(&self, cover: Cover) -> Option<Backdrop> {
        let kb = &self.control.keyboard;
        let current = self.focus.current.as_ref()?;
        let shell = current.keyboard_host()?;
        if kb.visible.is_none()
            || !self.focus.passive_shell_visible()
            || self.control.idle.input_blocked()
            || self.control.leaving.is_some()
        {
            return None;
        }
        Some(Backdrop {
            base: current.base.clone(),
            identity: identity(current.base.window, &self.tasks.windows)?,
            shell,
            client: self.ui.epoch(Role::Shell)?,
            cover,
            cover_epoch: self.focus.epoch + u64::from(cover != Cover::Editor),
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
        let next = if let Cover::Switcher(host) = saved.cover {
            if self.window_for(Role::Switcher) != Some(host) {
                return None;
            }
            Scene {
                base,
                layer: Some(focus::Layer::keyboard(saved.shell)),
            }
        } else {
            current.return_to_keyboard()?
        };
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
        } else if let Some(current) = self.focus.current.as_ref() {
            if self
                .control
                .keyboard
                .backdrop
                .as_mut()
                .is_some_and(|saved| saved.continue_cover(self.focus.epoch, current, next))
            {
                self.end_keyboard_routes(true);
                return;
            }
            if current.base == next.base {
                let cover = if next.sidebar_host().is_some()
                    && next.sidebar_host() == current.keyboard_host()
                {
                    Some(Cover::Sidebar)
                } else {
                    next.switcher()
                        .filter(|_| !next.sidebar_over_switcher())
                        .map(Cover::Switcher)
                };
                if let Some(saved) = cover.and_then(|cover| self.make_backdrop(cover)) {
                    return self.park_keyboard(saved);
                }
            }
        }
        self.reset_keyboard(true);
    }

    pub(crate) fn keyboard_waiting_for(&mut self, role: Role) {
        if role == Role::Switcher {
            if let Some(saved) = self.make_backdrop(Cover::WaitingForSwitcher) {
                return self.park_keyboard(saved);
            }
        }
        self.reset_keyboard(true);
    }

    fn park_keyboard(&mut self, saved: Backdrop) {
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
    }

    // XI2 observes the real lower-window press without replaying it. Do not
    // carry held keys or the previous AT-SPI field across the selection.
    pub(super) fn rechecking_external_press(&self) -> bool {
        self.control
            .keyboard
            .backdrop
            .as_ref()
            .is_some_and(|b| b.cover == Cover::Editor)
    }

    pub(super) fn external_keyboard_press(&mut self) -> Result<()> {
        if self
            .focus
            .active()
            .is_none_or(|target| target.role.is_some())
        {
            return Ok(());
        }
        if self.bottom_keyboard_active() {
            self.defer_bottom_restore();
        } else {
            self.renew_bottom_keyboard();
        }
        if self.rechecking_external_press() {
            // Another press may precede the worker's acknowledgement.
            let kb = &mut self.control.keyboard;
            if let Some(saved) = &mut kb.backdrop {
                saved.editor_verified = !kb.automatic;
            }
        } else if let Some(saved) = self.make_backdrop(Cover::Editor) {
            self.control.keyboard.visible = None;
            self.control.keyboard.backdrop = Some(saved);
            self.ui.emit(Role::Shell, Event::KeyboardBackdrop);
            self.claim_overlay()?;
        } else if self.control.keyboard.automatic && self.control.keyboard.backdrop.is_none() {
            // A click may also invalidate an uncommitted cold opening.
            self.hide_keyboard()?;
        }
        Ok(())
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
                saved.return_epoch() == self.focus.epoch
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
            .is_some_and(|saved| !saved.editor_verified && saved.return_epoch() == self.focus.epoch)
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
            lifetime: 0,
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
            cover: Cover::Sidebar,
            cover_epoch: 9,
            editor_verified: true,
        };
        let next = side.return_to_keyboard().unwrap();
        let same =
            |scene: &Scene, w: &WindowInfo| saved.matches(scene, std::slice::from_ref(w), Some(13));
        assert!(same(&side, &w) && same(&next, &w));
        assert!(saved.can_return(9, &side, &next));
        assert!(!saved.can_return(10, &side, &next));
        assert!(!saved.matches(&next, std::slice::from_ref(&w), Some(14)));
        let mut cards = side.clone();
        cards.layer = Some(Layer::new(Role::Switcher, 130, false));
        let nested = cards.with_sidebar(true).unwrap();
        let mut parked = Backdrop {
            cover: Cover::WaitingForSwitcher,
            cover_epoch: 8,
            ..saved.clone()
        };
        assert!(!parked.can_return(8, &next, &next));
        assert!(!parked.continue_cover(8, &next, &nested));
        assert!(parked.continue_cover(8, &next, &cards));
        assert!(parked.can_return(9, &cards, &next));
        assert!(!parked.can_return(9, &nested, &next));
        assert!(parked.continue_cover(9, &cards, &nested));
        assert!(parked.continue_cover(10, &nested, &cards));
        assert!(parked.can_return(11, &cards, &next));
        assert!(!parked.can_return(9, &cards, &next));
        assert!(!parked.can_return(11, &side, &next));
        let mut foreign = nested.clone();
        foreign.base.task = "another".into();
        assert!(!parked.continue_cover(11, &cards, &foreign));
        foreign = nested.clone();
        foreign.layer.as_mut().unwrap().window += 1;
        assert!(!parked.continue_cover(11, &cards, &foreign));
        assert!(!parked.continue_cover(11, &cards, &cards));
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
