//! Controller, editor and bottom-panel leases have different lifetimes.
//! A client token is local to one UI process. Only session-minted leases cross
//! into the input worker, and every reply must also pass the scene epoch check.
use super::*;
use wdeck_input::Key;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Destination {
    role: Role,
    token: u64,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Grant {
    id: u64,
    destination: Destination,
    ready: bool,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Bottom {
    id: u64,
    editor: Option<Destination>,
    show: bool,
    overridden: bool,
}
impl Bottom {
    fn active(self) -> bool {
        self.show && !self.overridden
    }
}

#[derive(Default)]
pub(super) struct Routes {
    serial: u64,
    capture: Option<Grant>,
    // Bound cold client startup, acquisition and the compositor transaction together.
    opening_since: Option<Instant>,
    editor: Option<Destination>,
    bottom: Option<Bottom>,
    restore_at: Option<Instant>,
    pub(super) manual: bool,
    recent_touch: Option<Instant>,
}
impl Routes {
    fn next(&mut self) -> u64 {
        self.serial = self
            .serial
            .checked_add(1)
            .expect("keyboard lease exhausted");
        self.serial
    }
    pub(super) fn reserve(&mut self, target: Option<(Role, u64)>) -> u64 {
        self.capture = target.map(|(role, token)| Grant {
            id: self.next(),
            destination: Destination { role, token },
            ready: false,
        });
        self.opening_since = self.capture.map(|_| Instant::now());
        self.capture.map_or(0, |grant| grant.id)
    }
    pub(super) fn ready(&self) -> bool {
        self.capture.is_some_and(|g| g.ready)
    }
    fn editor_target(&self, id: u64) -> Option<Destination> {
        self.bottom
            .filter(|b| b.id == id && self.restore_at.is_none())?
            .editor
            .filter(|e| Some(*e) == self.editor)
    }
    // Even a manually selected lower surface with no automatic target
    // must retire its previous (possibly zero) token after an interruption.
    fn renew_bottom(&mut self) -> bool {
        if self.restore_at.is_some() || (self.bottom.is_none() && !self.manual) {
            return false;
        }
        let id = self.next();
        self.bottom
            .get_or_insert(Bottom {
                id,
                editor: None,
                show: false,
                overridden: false,
            })
            .id = id;
        true
    }
    fn external_key(&self, id: u64) -> bool {
        self.restore_at.is_none()
            && self.editor.is_none()
            && self
                .bottom
                .map_or(id == 0, |b| b.id == id && b.editor.is_none())
    }
    fn acknowledge(&mut self, id: u64) -> bool {
        let Some(grant) = self.capture.as_mut().filter(|g| g.id == id) else {
            return false;
        };
        grant.ready = true;
        if grant.destination.token != 0 {
            self.opening_since = None;
        }
        true
    }
    pub(in crate::osk) fn attach_overlay(&mut self) -> Option<u64> {
        let grant = self.capture.as_mut().filter(|g| {
            g.ready
                && g.destination
                    == (Destination {
                        role: Role::Shell,
                        token: 0,
                    })
        })?;
        // A second editor can be selected without a compositor transaction.
        // Use the freshly acknowledged capture, never a recycled scene ID.
        grant.destination.token = grant.id;
        self.opening_since = None;
        Some(grant.id)
    }
    fn controller_target(&self, id: u64) -> Option<Destination> {
        self.capture
            .filter(|capture| capture.id == id && capture.ready && capture.destination.token != 0)
            .map(|c| c.destination)
    }
    fn lower_visible(&self) -> bool {
        self.bottom.is_some_and(Bottom::active)
    }
    fn boost(&self, popup: bool, lower_lit: bool, now: Instant) -> Option<Role> {
        if popup {
            Some(Role::Shell)
        } else if lower_lit
            && (self.lower_visible()
                || self.manual
                    && self
                        .recent_touch
                        .is_some_and(|t| now.saturating_duration_since(t) < Duration::from_secs(5)))
        {
            Some(Role::Bottom)
        } else {
            None
        }
    }
}

impl Core {
    pub(in crate::osk) fn set_keyboard_capture(
        &mut self,
        target: Option<(Role, u64)>,
    ) -> Result<()> {
        let routes = &mut self.control.keyboard.routing;
        if routes
            .capture
            .map(|c| (c.destination.role, c.destination.token))
            == target
        {
            return Ok(());
        }
        // A visible internal editor may already have a touch in flight while
        // the worker acknowledgement for its controller is still outstanding.
        let old = routes
            .capture
            .map(|g| g.destination)
            .filter(|to| to.token != 0);
        let token = routes.reserve(target);
        if target.is_some() {
            self.stop_layout_observation()?;
        }
        if let Some(to) = old {
            self.emit_page(to.role, Event::KeyboardReset { token: to.token });
        }
        self.refresh_pad_routes((token != 0).then_some(token))
    }

    pub(in crate::osk) fn claim_overlay(&mut self) -> Result<bool> {
        // Reserve the controller before waiting for a cold Shell window. Never
        // route pad events to an as-yet uncommitted compositor surface.
        self.set_keyboard_capture(Some((Role::Shell, 0)))?;
        Ok(self.control.keyboard.routing.ready())
    }
    pub(crate) fn keyboard_ready(&mut self, generation: u64, id: u64) -> Result<()> {
        if generation == self.focus.epoch && self.control.keyboard.routing.acknowledge(id) {
            self.ready_keyboard()?;
        }
        Ok(())
    }
    fn live_editor_target(&self, generation: u64, to: Destination) -> bool {
        if to.role.is_management() {
            generation == self.focus.epoch && self.management_editor_live(to.role, to.token)
        } else {
            self.focus.valid(generation, to.role)
        }
    }

    pub(crate) fn editor_target(&mut self, role: Role, token: u64, visible: bool) -> Result<()> {
        if !matches!(role, Role::Home | Role::Import | Role::Files | Role::App(_)) {
            return Ok(());
        }
        let target = (token != 0).then_some(Destination { role, token });
        let previously = self.control.keyboard.routing.editor;
        if target.is_none() && previously.is_none_or(|previous| previous.role != role) {
            return Ok(());
        }
        // A sidebar command may return to an editor which then republishes
        // itself. It takes priority over an external X11 keyboard every time.
        let manual =
            target.is_some() && self.control.keyboard.busy() && !self.control.keyboard.automatic;
        if target.is_some() {
            self.cancel_shortcut_launch();
        }
        self.control.keyboard.routing.editor = target;
        self.set_keyboard_capture(
            target
                .filter(|_| visible || manual)
                .map(|e| (role, e.token)),
        )?;
        if target.is_some() && self.control.keyboard.holds_surface() {
            self.dismiss_keyboard_surface(false)?;
        }
        if let Some(editor) = target {
            self.route_bottom(
                Some(editor),
                !visible && !manual && self.control.keyboard.auto_bottom(),
            )?;
            if manual {
                self.emit_page(role, Event::ToggleKeyboard);
            }
        } else if previously.is_some() {
            self.defer_bottom_restore();
        }
        Ok(())
    }

    pub(crate) fn toggle_keyboard(&mut self) -> Result<()> {
        if self
            .focus
            .active()
            .is_some_and(|o| o.role.is_some_and(Role::is_layer))
        {
            // A shortcut must not reopen the keyboard over a modal, nor leave
            // the input worker waiting for a capture until its timeout.
            return self.refresh_pad_routes(None);
        }
        if self.control.keyboard.visible.is_some() {
            return self.hide_keyboard();
        }
        if let Some(editor) = self.control.keyboard.routing.editor {
            if self.editor_keyboard_visible() && self.live_editor_target(self.focus.epoch, editor) {
                // Retire the grant and reset just this keyboard. The editor
                // keeps its token, selection and draft.
                return self.set_keyboard_capture(None);
            }
        }
        if self.control.keyboard.retain_opening() {
            let id = self.control.keyboard.routing.capture.map(|g| g.id);
            return self.refresh_pad_routes(id);
        }
        if let Some(editor) = self.control.keyboard.routing.editor {
            if !self.live_editor_target(self.focus.epoch, editor) {
                return self.reject_keyboard_request();
            }
            self.emit_page(editor.role, Event::ToggleKeyboard);
            return Ok(());
        }
        let Some(owner) = self.focus.active() else {
            return self.reject_keyboard_request();
        };
        if owner.task.starts_with("window:") {
            self.inform("当前窗口不支持模拟输入");
            return self.reject_keyboard_request();
        }
        if let Err(error) = self
            .ui
            .start(&self.paths.bin, Role::Shell, &self.theme, &self.status)
        {
            // The worker fenced the pad before requesting this surface.
            // Reaffirm the current route even when no Shell could be spawned.
            eprintln!("wDeck: keyboard host unavailable: {}", crate::kind(&error));
            return self.reject_keyboard_request();
        }
        self.control.keyboard.pending = Some((self.focus.epoch, owner.window));
        self.ready_keyboard()
    }

    pub(crate) fn keyboard_pad_target(&self, generation: u64, id: u64) -> Option<(Role, u64)> {
        let to = self.control.keyboard.routing.controller_target(id)?;
        (self.live_editor_target(generation, to)
            || (to.role == Role::Shell
                && self.control.keyboard.visible == Some(to.token)
                && self.focus.passive_shell_visible()))
        .then_some((to.role, to.token))
    }

    pub(crate) fn keyboard_reset(&mut self, generation: u64, id: u64) -> Result<()> {
        if generation != self.focus.epoch {
            return Ok(());
        }
        let routes = &mut self.control.keyboard.routing;
        let Some(grant) = routes.capture.filter(|g| g.id == id) else {
            return Ok(());
        };
        let to = grant.destination;
        routes.capture = None;
        routes.opening_since = None;
        if to.token != 0 {
            self.emit_page(to.role, Event::KeyboardReset { token: to.token });
        }
        if self.control.keyboard.busy() && to.role == Role::Shell {
            self.dismiss_keyboard(false)?;
        }
        Ok(())
    }

    pub(crate) fn owns_overlay_keyboard(&self, generation: u64) -> bool {
        self.control
            .keyboard
            .visible
            .is_some_and(|id| self.keyboard_pad_target(generation, id) == Some((Role::Shell, id)))
    }

    pub(crate) fn editor_keyboard_visible(&self) -> bool {
        let routes = &self.control.keyboard.routing;
        routes
            .capture
            .is_some_and(|g| Some(g.destination) == routes.editor)
    }

    pub(crate) fn has_internal_editor(&self) -> bool {
        self.control.keyboard.routing.editor.is_some()
    }
    pub(crate) fn bottom_keyboard_active(&self) -> bool {
        self.control.keyboard.routing.lower_visible()
    }
    pub(crate) fn bottom_keyboard_override(&mut self, token: u64) {
        if let Some(bottom) = self
            .control
            .keyboard
            .routing
            .bottom
            .as_mut()
            .filter(|b| b.id == token)
        {
            bottom.overridden = true;
        }
        self.keyboard_priority();
    }
    pub(in crate::osk) fn renew_bottom_keyboard(&mut self) {
        if self.control.keyboard.routing.renew_bottom() {
            self.publish_bottom_target();
        }
    }
    pub(crate) fn bottom_keyboard_disconnected(&mut self) -> Result<()> {
        let routes = &mut self.control.keyboard.routing;
        routes.manual = false;
        routes.recent_touch = None;
        self.end_auto_bottom()
    }
    pub(crate) fn manual_bottom_keyboard(&mut self, keyboard: bool) {
        let routes = &mut self.control.keyboard.routing;
        routes.manual = keyboard;
        // A new target may already have replaced the token in BottomOverride.
        if let Some(b) = routes.bottom.as_mut() {
            b.overridden = true;
        }
        self.sync_manual_probe();
        self.bottom_input_activity();
    }
    pub(crate) fn bottom_input_activity(&mut self) {
        self.control.keyboard.routing.recent_touch = Some(Instant::now());
        self.keyboard_priority();
    }
    pub(crate) fn keyboard_priority(&mut self) {
        let kb = &self.control.keyboard;
        let role = kb.routing.boost(
            kb.visible.is_some(),
            self.control.bottom_lit,
            Instant::now(),
        );
        self.ui.resources.keyboard(role);
    }
    pub(in crate::osk) fn auto_bottom_hint(&mut self, show: bool) -> Result<()> {
        if !show {
            self.defer_bottom_restore();
        } else if self.focus.active().is_some_and(|t| t.role.is_none())
            && !self.control.idle.input_blocked()
            && self.control.leaving.is_none()
        {
            self.route_bottom(None, true)?;
        }
        Ok(())
    }

    fn route_bottom(&mut self, editor: Option<Destination>, show: bool) -> Result<()> {
        if !self.control.keyboard.dual {
            return Ok(());
        }
        let routes = &mut self.control.keyboard.routing;
        let renewing = routes.restore_at.take().is_some();
        let previous = routes.bottom;
        if !renewing && previous.is_some_and(|b| b.editor == editor && b.show == show) {
            return Ok(());
        }
        let id = routes.next();
        let overridden = previous.is_some_and(|b| b.overridden);
        let bottom = Bottom {
            id,
            editor,
            show,
            overridden,
        };
        routes.bottom = Some(bottom);
        self.publish_bottom_target();
        if bottom.active() && self.ui.window(Role::Bottom).is_some() {
            if !self.control.bottom_lit && !self.control.bottom_requested {
                self.control.bottom_requested = self.workers.queue(Work::WakeBottom { request: 0 });
            }
        } else if previous.is_some_and(Bottom::active) {
            self.send_input(Input::SetBottomTimeout(self.control.bottom_timeout))?;
        }
        self.keyboard_priority();
        Ok(())
    }
    pub(crate) fn publish_bottom_target(&self) {
        let r = &self.control.keyboard.routing;
        if self.ui.window(Role::Bottom).is_some() && r.restore_at.is_none() {
            if let Some(b) = r.bottom {
                self.ui.emit(
                    Role::Bottom,
                    Event::BottomKeyboard {
                        token: b.id,
                        editor: b.editor.is_some(),
                        show: b.active(),
                    },
                );
            }
        }
    }
    pub(in crate::osk) fn defer_bottom_restore(&mut self) {
        // Adjacent fields may open in the same UI turn. Revoke delivery at
        // once, but let the next editor reuse the already-visible surface.
        let routes = &mut self.control.keyboard.routing;
        if routes.bottom.is_some() {
            routes.restore_at = Some(Instant::now() + Duration::from_millis(175));
        }
    }
    pub(in crate::osk) fn end_auto_bottom(&mut self) -> Result<()> {
        let routes = &mut self.control.keyboard.routing;
        routes.restore_at = None;
        if let Some(previous) = routes.bottom.take() {
            self.ui.emit(
                Role::Bottom,
                Event::BottomKeyboard {
                    token: 0,
                    editor: false,
                    show: false,
                },
            );
            if previous.active() {
                self.send_input(Input::SetBottomTimeout(self.control.bottom_timeout))?;
            }
        }
        self.keyboard_priority();
        Ok(())
    }
    pub(crate) fn keyboard_tick(&mut self) -> Result<()> {
        let routes = &mut self.control.keyboard.routing;
        let now = Instant::now();
        if let Some(grant) = routes.capture.filter(|_| {
            routes
                .opening_since
                .is_some_and(|t| now.saturating_duration_since(t) >= Duration::from_secs(4))
        }) {
            self.refresh_pad_routes(None)?;
            self.keyboard_reset(self.focus.epoch, grant.id)?;
            self.inform("键盘未就绪，请重试");
            return Ok(());
        }
        if routes.restore_at.is_some_and(|t| now >= t) {
            self.end_auto_bottom()?;
        } else if routes
            .recent_touch
            .is_some_and(|t| now.saturating_duration_since(t) >= Duration::from_secs(5))
        {
            routes.recent_touch = None;
            self.keyboard_priority();
        }
        Ok(())
    }
    pub(in crate::osk) fn end_keyboard_routes(&mut self, handing_off: bool) {
        if handing_off {
            // The following BeginFocus/SuspendFocus retires the capture
            // atomically. Releasing it first would briefly ungrab a native pad.
            self.control.keyboard.routing.capture = None;
            self.control.keyboard.routing.opening_since = None;
        } else {
            let _ = self.set_keyboard_capture(None);
        }
        self.control.keyboard.routing.editor = None;
        self.retire_management_editor();
        self.control.keyboard.routing.recent_touch = None;
        let _ = self.end_auto_bottom();
        self.ui.resources.keyboard(None);
    }

    pub(crate) fn bottom_editor_grant(&self) -> Option<u64> {
        let routes = &self.control.keyboard.routing;
        let id = routes.bottom?.id;
        routes
            .editor_target(id)
            .filter(|to| !to.role.is_management() || self.management_editor_live(to.role, to.token))
            .map(|_| id)
    }

    pub(crate) fn bottom_editor_contact(&self, generation: u64, id: u64, sequence: u64) {
        if let Some(to) = self.control.keyboard.routing.editor_target(id) {
            if self.control.bottom_lit
                && !self.control.idle.input_blocked()
                && self.focus.confirmed
                && self.live_editor_target(generation, to)
            {
                self.emit_page(
                    to.role,
                    Event::EditorContact {
                        token: to.token,
                        sequence,
                    },
                );
            }
        }
    }

    pub(crate) fn bottom_typed(
        &self,
        generation: u64,
        id: u64,
        sequence: u64,
        key: Key,
        [ctrl, alt, shift]: [bool; 3],
    ) -> Result<()> {
        if !self.control.bottom_lit
            || self.control.idle.input_blocked()
            || self.focus.epoch != generation
            || !self.focus.confirmed
        {
            return Ok(());
        }
        if self
            .focus
            .active()
            .is_none_or(|target| target.role.is_some_and(Role::is_layer))
        {
            return Ok(());
        }
        if self.control.keyboard.routing.external_key(id) {
            return self.send_input(Input::RoutedKey {
                generation,
                revision: self.monitor.pad_routes.revision(),
                key,
                ctrl,
                alt,
                shift,
            });
        }
        let Some(to) = self.control.keyboard.routing.editor_target(id) else {
            return Ok(());
        };
        if self.live_editor_target(generation, to) {
            let code = serde_json::to_value(key)?
                .as_str()
                .context("key encoding")?
                .to_owned();
            self.emit_page(
                to.role,
                Event::EditorKey {
                    token: to.token,
                    sequence,
                    code,
                    ctrl,
                    alt,
                    shift,
                },
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_delayed_bottom_key_cannot_type_in_another_editor() {
        let first = Destination {
            role: Role::Files,
            token: 1,
        };
        let second = Destination {
            role: Role::Files,
            token: 2,
        };
        let mut r = Routes {
            editor: Some(first),
            bottom: Some(Bottom {
                id: 90,
                editor: Some(first),
                show: true,
                overridden: false,
            }),
            capture: Some(Grant {
                id: 91,
                destination: first,
                ready: true,
            }),
            ..Default::default()
        };
        assert_eq!(r.editor_target(90), Some(first));
        assert_eq!(r.controller_target(91), Some(first));
        assert_eq!(r.controller_target(90), None);
        r.editor = Some(second);
        assert_eq!(r.editor_target(90), None);
        r.bottom.as_mut().unwrap().editor = Some(second);
        r.bottom.as_mut().unwrap().id = 92;
        assert_eq!(r.editor_target(90), None);
        assert_eq!(r.editor_target(92), Some(second));
        r.editor = None;
        assert_eq!(r.editor_target(92), None);
    }
    #[test]
    fn interruption_retires_manual_and_editor_contacts_without_changing_the_surface() {
        let mut routes = Routes {
            manual: true,
            ..Routes::default()
        };
        assert!(routes.external_key(0));
        assert!(routes.renew_bottom());
        assert!(!routes.external_key(0));
        let grant = routes.bottom.unwrap().id;
        assert!(routes.external_key(grant));
        let editor = Destination {
            role: Role::Home,
            token: 21,
        };
        routes.editor = Some(editor);
        routes.bottom.as_mut().unwrap().editor = Some(editor);
        assert!(routes.renew_bottom());
        assert_eq!(routes.editor_target(grant), None);
        assert_eq!(
            routes.editor_target(routes.bottom.unwrap().id),
            Some(editor)
        );
        assert!(!routes.lower_visible());
        routes.restore_at = Some(Instant::now());
        assert!(!routes.renew_bottom());
    }
    #[test]
    fn a_revoked_automatic_key_cannot_land_during_visual_restore() {
        let mut r = Routes::default();
        assert!(r.external_key(0));
        r.bottom = Some(Bottom {
            id: 4,
            editor: None,
            show: true,
            overridden: false,
        });
        assert!(!r.external_key(0));
        assert!(r.external_key(4));
        r.restore_at = Some(Instant::now());
        assert!(!r.external_key(4));
        assert!(!r.external_key(0));
        r.bottom = None;
        r.restore_at = None;
        assert!(!r.external_key(4));
        assert!(r.external_key(0));
    }
    #[test]
    fn new_editor_in_the_same_scene_needs_a_new_controller_and_surface_grant() {
        let mut routes = Routes::default();
        let first = routes.reserve(Some((Role::Shell, 0)));
        assert!(routes.acknowledge(first));
        let old_token = routes.attach_overlay().unwrap();
        let next = routes.reserve(Some((Role::Shell, 0)));
        assert!(routes.controller_target(first).is_none());
        assert!(!routes.acknowledge(first));
        assert_eq!(routes.attach_overlay(), None);
        assert!(routes.acknowledge(next));
        let token = routes.attach_overlay().unwrap();
        assert_ne!(token, old_token);
        assert_eq!(routes.controller_target(next).unwrap().token, token);
        assert_eq!(routes.attach_overlay(), None);
    }
    #[test]
    fn pad_events_need_both_worker_and_overlay_acknowledgements() {
        let mut r = Routes {
            capture: Some(Grant {
                id: 9,
                destination: Destination {
                    role: Role::Shell,
                    token: 0,
                },
                ready: false,
            }),
            ..Default::default()
        };
        assert!(!r.acknowledge(7));
        assert!(r.controller_target(9).is_none());
        assert!(r.acknowledge(9));
        assert!(r.controller_target(9).is_none());
        r.capture.as_mut().unwrap().destination.token = 13;
        assert_eq!(r.controller_target(9).unwrap().token, 13);
        assert!(r.controller_target(13).is_none());
    }

    #[test]
    #[ignore = "requires isolated X11 and built Home"]
    fn frame_actor_shortcuts_close_only_after_keyboard_handoff() -> Result<()> {
        ensure!(enabled("WD_ISOLATED"));
        let temp = tempfile::tempdir()?;
        let (tx, signals) = crossbeam_channel::unbounded();
        let (updates, clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(
            crate::pages::fixture_paths(temp.path())?,
            false,
            tx,
            updates,
        )?;
        core.theme.reduced = true;
        let pump = crate::frame::frame_pump(signals, clients);
        pump(&mut core, false)?;
        core.managed = true;
        core.monitor.sequence = 1;
        let generation = core.focus.epoch;
        let press = || InputEvent::System {
            generation,
            action: wdeck_input::SystemAction::ToggleKeyboard,
        };
        core.input(press())?;
        let id = core.control.keyboard.routing.capture.unwrap().id;
        core.input(press())?;
        assert_eq!(core.control.keyboard.routing.capture.unwrap().id, id);
        core.control.keyboard.pending = None;
        core.control.keyboard.opening = Some(71);
        core.control.keyboard.routing.acknowledge(id);
        core.keyboard_ack(71)?;
        assert_eq!(core.control.keyboard.visible, Some(id));
        core.input(press())?;
        assert!(!core.control.keyboard.holds_surface());
        assert!(core.control.keyboard.routing.capture.is_none());
        core.editor_target(Role::Home, 11, true)?;
        let editor = core.control.keyboard.routing.capture.unwrap().id;
        core.control.keyboard.routing.acknowledge(editor);
        core.input(press())?;
        assert!(core.has_internal_editor());
        assert!(core.control.keyboard.routing.capture.is_none());
        Ok(())
    }

    #[test]
    #[ignore = "requires isolated X11 and built Home"]
    fn dark_screen_revokes_both_live_and_opening_keyboard_grants() -> Result<()> {
        ensure!(enabled("WD_ISOLATED"), "isolated checks only");
        let temp = tempfile::tempdir()?;
        let (tx, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(
            crate::pages::fixture_paths(temp.path())?,
            false,
            tx,
            updates,
        )?;
        core.focus.current = Some(Scene {
            base: focus::Target::ui(Role::Home, 1, "home".into()),
            layer: None,
        });
        core.focus.epoch = 7;
        core.focus.phase = focus::Phase::Idle;
        core.focus.confirmed = true;
        core.waiting = None;
        core.editor_target(Role::Home, 11, true)?;
        let old = core.control.keyboard.routing.capture.unwrap().id;
        core.keyboard_ready(7, old)?;
        let old_revision = core.monitor.pad_routes.revision();
        core.suspend_keyboard_input()?;
        assert!(core.monitor.pad_routes.revision() > old_revision);
        assert!(core
            .control
            .keyboard
            .routing
            .controller_target(old)
            .is_none());
        assert!(core.has_internal_editor());
        core.editor_target(Role::Home, 11, true)?;
        let new = core.control.keyboard.routing.capture.unwrap().id;
        assert_ne!(old, new);
        core.keyboard_ready(7, old)?;
        assert!(!core.control.keyboard.routing.ready());
        core.suspend_keyboard_input()?;
        core.keyboard_ready(7, new)?;
        assert!(core.control.keyboard.routing.capture.is_none());
        core.editor_target(Role::Home, 0, false)?;
        core.claim_overlay()?;
        let id = core.control.keyboard.routing.capture.unwrap().id;
        core.keyboard_ready(7, id)?;
        core.control.keyboard.visible = core.control.keyboard.routing.attach_overlay();
        assert_eq!(core.control.keyboard.visible, Some(id));
        core.suspend_keyboard_input()?;
        assert!(core.control.keyboard.visible.is_none());
        assert!(core.control.keyboard.routing.capture.is_none());
        Ok(())
    }

    #[test]
    fn only_the_lit_active_keyboard_gets_extra_priority() {
        let now = Instant::now();
        let mut r = Routes {
            manual: true,
            recent_touch: Some(now),
            ..Default::default()
        };
        assert_eq!(r.boost(false, true, now), Some(Role::Bottom));
        assert_eq!(r.boost(false, false, now), None);
        assert_eq!(r.boost(true, true, now), Some(Role::Shell));
        let later = now + Duration::from_secs(6);
        assert_eq!(r.boost(false, true, later), None);
        r.bottom = Some(Bottom {
            id: 3,
            editor: None,
            show: true,
            overridden: false,
        });
        assert_eq!(r.boost(false, true, later), Some(Role::Bottom));
        r.bottom.as_mut().unwrap().overridden = true;
        assert_eq!(r.boost(false, true, later), None);
    }
}
