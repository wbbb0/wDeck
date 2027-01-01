//! One controller per launch. Permission follows the verified window process,
//! never a title, a Steam AppID alone, or a previous run of the same install.
use super::*;
use std::sync::Arc;
use uuid::Uuid;
use wdeck_input::Gamepad;
use wdeck_launcher::ProcessIdentity;
use wdeck_layouts::{LayoutSource, Layouts, RuntimeLayout};
use wdeck_platform::WindowInfo;
mod diagnostics;
pub(super) use diagnostics::History;

pub(super) struct Binding {
    pub run: Uuid,
    pub pad: Arc<Gamepad>,
    pub members: Vec<ProcessIdentity>,
    pub can_freeze: bool,
}

impl Binding {
    pub fn owns(&self, window: &WindowInfo) -> bool {
        proven(&self.members, window)
    }
}

pub(super) fn proven(members: &[ProcessIdentity], w: &WindowInfo) -> bool {
    w.pid_verified
        && w.mapped
        && w.pid != 0
        && w.start_time.is_some_and(|start_ticks| {
            members.contains(&ProcessIdentity {
                pid: w.pid,
                start_ticks,
            })
        })
}

#[derive(Default)]
pub(super) struct Route {
    focus: Option<Preparation>,
    active: bool,
    request: u64,
    desired: Option<Uuid>,
    warning: Option<(Instant, bool)>,
    last: Option<wdeck_input::PadState>,
}

enum Preparation {
    Routed(u64, LayoutSource),
    LayoutUnavailable(u64),
}

impl Route {
    pub fn reset(&mut self) {
        // BeginFocus closes the last route before acknowledging Stopped.
        self.focus = None;
        self.active = false;
        self.desired = None;
        self.warning = None;
        self.last = None;
    }

    pub(super) fn prepare(
        &mut self,
        output: &focus::OutputPreparation,
        layout: &RuntimeLayout,
        installation: Option<&str>,
    ) {
        self.reset();
        if layout.preset.mode.private_gamepad()
            && output.target.role.is_none()
            && installation.is_some()
        {
            self.focus = Some(Preparation::Routed(output.input_epoch, layout.source));
        }
    }

    pub(super) fn layout_unavailable(&mut self, epoch: u64) {
        self.focus = Some(Preparation::LayoutUnavailable(epoch));
    }

    pub(super) fn epoch(&self) -> Option<u64> {
        match self.focus {
            Some(Preparation::Routed(epoch, _)) => Some(epoch),
            _ => None,
        }
    }

    pub(super) fn source(&self, epoch: u64) -> Option<LayoutSource> {
        match self.focus {
            Some(Preparation::Routed(current, source)) if current == epoch => Some(source),
            _ => None,
        }
    }

    pub(super) fn forwarding_request(&self) -> Option<u64> {
        self.forwarding().then_some(self.request)
    }

    pub(super) fn forwarding(&self) -> bool {
        self.active
    }

    fn permits_action(&self, action: wdeck_input::SystemAction, keyboard_owned: bool) -> bool {
        // A captured keyboard stops private output. Pressing Fn then reports
        // FunctionLayer, which authorizes only dismissal of that same keyboard.
        self.forwarding()
            || action == wdeck_input::SystemAction::ToggleKeyboard
                && (self.last.is_some_and(wdeck_input::PadState::forwarding)
                    || keyboard_owned && self.last == Some(wdeck_input::PadState::FunctionLayer))
    }

    fn temporary_stale(&self, layouts: &Layouts, owner: &str, live: Option<Uuid>) -> bool {
        matches!(self.focus, Some(Preparation::Routed(_, LayoutSource::XboxRun(run)))
            if live != Some(run) || layouts.xbox_temporary_run(owner) != Some(run))
    }

    pub(super) fn change(&mut self, next: Option<Uuid>) -> Option<u64> {
        if self.desired == next {
            return None;
        }
        self.active = false;
        self.desired = next;
        self.last = None;
        self.request = self.request.wrapping_add(1).max(1);
        Some(self.request)
    }

    pub fn accepts(&self, request: u64, active: bool) -> bool {
        self.request == request && (!active || self.desired.is_some())
    }

    fn notify(&mut self, blocked: bool, now: Instant) -> bool {
        if !blocked {
            self.warning = None;
            return false;
        }
        // Don't report short-lived launch, dialogue or exit transitions.
        let (since, sent) = self.warning.get_or_insert((now, false));
        if !*sent && now.duration_since(*since) >= Duration::from_secs(3) {
            *sent = true;
            return true;
        }
        false
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Blocked {
    Missing,
    Window,
    Paused,
}

impl Core {
    pub(super) fn steam_bindings(&mut self, isolated: Vec<wdeck_launcher::SteamRun>) {
        // Revoke missing evidence immediately. Keep a registered guard during
        // transient scan failures so the worker can thaw and revalidate it.
        let previous: Vec<_> = self
            .tasks
            .pads
            .keys()
            .filter(|id| self.tasks.steam_games.contains(*id))
            .cloned()
            .collect();
        self.tasks
            .pads
            .retain(|id, _| !self.tasks.steam_games.contains(id));
        for r in isolated {
            let Some(install) = db::steam_id(&r.app_id) else {
                continue;
            };
            let id = install.to_string();
            if !self.tasks.steam_games.contains(&id) {
                continue;
            }
            if self
                .pause
                .registered(&id)
                .is_some_and(|prev| prev != r.run_id)
            {
                self.pause.forget(&id);
            }
            if let Some(freezer) = r.freezer {
                self.pause.register(id.clone(), r.run_id, Box::new(freezer));
            }
            let binding = Binding {
                run: r.run_id,
                pad: r.pad,
                members: r.members,
                can_freeze: r.can_freeze,
            };
            if self.focus.confirmed
                && self.focus.base().is_some_and(|target| {
                    target.task == id
                        && self
                            .tasks
                            .windows
                            .iter()
                            .any(|w| w.window == target.window && binding.owns(w))
                })
            {
                self.pause.observe_foreground(&id);
            }
            self.layouts.set_xbox_run(&id, Some(binding.run));
            self.tasks.pads.insert(id, binding);
        }
        for id in previous {
            if !self.tasks.pads.contains_key(&id) {
                self.layouts.set_xbox_run(&id, None);
            }
        }
    }

    pub(super) fn accepts_mapped_system(
        &self,
        generation: u64,
        request: u64,
        action: wdeck_input::SystemAction,
    ) -> bool {
        if self.monitor.route.epoch() != Some(generation)
            || !self.managed
            || !self.monitor.seat.accepts_input()
            || !self.monitor.controls_ready()
            || !self.monitor.route.accepts(request, true)
            || self.control.idle.input_blocked()
            || self.monitor.motion.closing(generation)
        {
            return false;
        }
        let Some(target) = self.focus.game_target(generation).filter(|target| {
            scene::owns_target(&self.ui, &self.tasks, target, &self.tasks.windows)
        }) else {
            return false;
        };
        let current = self.tasks.isolated_pad(target, &self.pause).ok();
        let same = current.is_some_and(|binding| self.monitor.route.desired == Some(binding.run));
        same && !self.monitor.route.temporary_stale(
            &self.layouts,
            &target.task,
            current.map(|binding| binding.run),
        ) && self
            .monitor
            .route
            .permits_action(action, self.owns_overlay_keyboard(generation))
    }

    pub(super) fn sync_private_gamepad(&mut self) -> Result<()> {
        let Some(generation) = self.monitor.route.epoch() else {
            return Ok(());
        };
        if generation != self.focus.epoch {
            self.monitor.route.reset();
            return Ok(());
        }
        let target = self.focus.game_target(generation).filter(|target| {
            self.managed
                && self.monitor.seat.accepts_input()
                && self.monitor.controls_ready()
                && self.control.leaving.is_none()
                && !self.done
                && scene::owns_target(&self.ui, &self.tasks, target, &self.tasks.windows)
        });
        let binding = target.and_then(|target| self.tasks.isolated_pad(target, &self.pause).ok());
        let blocked = target.is_some() && binding.is_none();
        if target.is_some_and(|target| {
            self.monitor.route.temporary_stale(
                &self.layouts,
                &target.task,
                binding.map(|binding| binding.run),
            )
        }) {
            if let Some(request) = self.monitor.route.change(None) {
                self.focus.revoke_mapped_audio();
                self.send_input(Input::RouteGamepad {
                    generation,
                    request,
                    pad: None,
                })?;
            }
            // Even a reappearing UUID may have lost its temporary patch during
            // proof loss. Reconfirm the window before compiling and routing it.
            if let (Some(_), Some(scene)) = (binding, self.focus.current.clone()) {
                return self.request_focus(scene);
            }
        }
        if let Some(request) = self.monitor.route.change(binding.map(|b| b.run)) {
            self.focus.revoke_mapped_audio();
            self.send_input(Input::RouteGamepad {
                generation,
                request,
                pad: binding.map(|b| b.pad.clone()),
            })?;
        }
        if self.monitor.route.notify(blocked, Instant::now()) {
            self.inform("未能确认当前游戏的独立手柄，可在侧栏切换到键鼠布局");
        }
        Ok(())
    }
}

impl Tasks {
    pub(super) fn isolated_pad(
        &self,
        target: &focus::Target,
        pause: &pause::State,
    ) -> std::result::Result<&Binding, Blocked> {
        // Only the foreground window can confer or revoke this route. Global
        // warnings are observations, never a source of input authority.
        let binding = self.pads.get(&target.task).ok_or(Blocked::Missing)?;
        if !binding.pad.is_live() {
            return Err(Blocked::Missing);
        }
        if !self
            .windows
            .iter()
            .find(|w| w.window == target.window)
            .is_some_and(|w| binding.owns(w))
        {
            return Err(Blocked::Window);
        }
        if pause.paused(&target.task) {
            return Err(Blocked::Paused);
        }
        Ok(binding)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn captured_fn_can_only_dismiss_its_current_keyboard() {
        use wdeck_input::{PadState, SystemAction};
        let mut route = Route::default();
        let id = route.change(Some(Uuid::new_v4())).unwrap();
        assert!(route.receipt(id, PadState::Forwarding));
        assert!(route.receipt(id, PadState::Neutral));
        assert!(route.permits_action(SystemAction::ToggleKeyboard, false));
        assert!(route.receipt(id, PadState::FunctionLayer));
        assert!(!route.permits_action(SystemAction::ToggleKeyboard, false));
        assert!(route.permits_action(SystemAction::ToggleKeyboard, true));
        assert!(!route.permits_action(
            SystemAction::SwitchApplication {
                version: 1,
                index: 0
            },
            true
        ));
        assert!(!route.permits_action(SystemAction::Home, true));
        route.reset();
        assert!(!route.permits_action(SystemAction::ToggleKeyboard, true));
    }

    #[test]
    fn revocation_and_reentry_drop_stale_receipts() {
        let mut route = Route::default();
        let id = Uuid::new_v4();
        let first = route.change(Some(id)).unwrap();
        assert!(route.accepts(first, true));
        assert_eq!(route.change(Some(id)), None);
        let stop = route.change(None).unwrap();
        assert!(!route.accepts(first, true));
        assert!(!route.accepts(stop, true));
        assert!(route.accepts(stop, false));
        let again = route.change(Some(id)).unwrap();
        assert!(!route.accepts(stop, false));
        assert!(route.accepts(again, true));
        route.reset();
        assert!(!route.accepts(again, true));
    }
    #[test]
    fn only_following_the_run_patch_requires_its_continued_proof() -> Result<()> {
        use wdeck_layouts::BuiltinLayout;
        let db = rusqlite::Connection::open_in_memory()?;
        wdeck_layouts::install_schema(&db)?;
        let owner = Uuid::new_v4().to_string();
        db.execute(
            "INSERT INTO wdeck_layout_choices(owner,native) VALUES(?1,1)",
            [&owner],
        )?;
        let mut layouts = Layouts::new(false).with_native(true);
        let id = Uuid::new_v4();
        layouts.set_xbox_run(&owner, Some(id));
        let mut page = layouts.open(&db, Some(&owner))?.page.unwrap();
        for key in [
            "layout.temporary_edit",
            "layout.button.South",
            "layout.binding.disable",
            "layout.save",
        ] {
            page = layouts.edit(&db, page.revision, key, "")?.page.unwrap();
        }
        let output = focus::OutputPreparation {
            input_epoch: 4,
            target: focus::Target {
                window: 10,
                task: owner.clone(),
                app_id: 100,
                role: None,
            },
        };
        let mut route = Route::default();
        let manual = layouts.runtime(&db, Some(&owner), Some(BuiltinLayout::Xbox))?;
        route.prepare(&output, &manual, None);
        assert_eq!(route.epoch(), None);
        route.prepare(&output, &manual, Some(&owner));
        assert_eq!(
            route.source(4),
            Some(LayoutSource::Manual(BuiltinLayout::Xbox))
        );
        assert!(!route.temporary_stale(&layouts, &owner, None));
        let followed = layouts.runtime(&db, Some(&owner), None)?;
        route.prepare(&output, &followed, Some(&owner));
        assert_eq!(route.source(4), Some(LayoutSource::XboxRun(id)));
        let first = route.change(Some(id)).unwrap();
        assert!(!route.temporary_stale(&layouts, &owner, Some(id)));
        assert!(route.temporary_stale(&layouts, &owner, None));
        let retired = route.change(None).unwrap();
        assert!(!route.accepts(first, true));
        assert!(route.accepts(retired, false));
        layouts.set_xbox_run(&owner, None);
        layouts.set_xbox_run(&owner, Some(id));
        assert!(route.temporary_stale(&layouts, &owner, Some(id)));
        assert!(route.temporary_stale(&layouts, &owner, Some(Uuid::new_v4())));
        route.reset();
        assert!(!route.temporary_stale(&layouts, &owner, Some(id)));
        Ok(())
    }
    #[test]
    fn only_sustained_unverified_routes_notify() {
        let mut route = Route::default();
        let now = Instant::now();
        assert!(!route.notify(true, now));
        assert!(!route.notify(false, now + Duration::from_secs(1)));
        assert!(!route.notify(true, now + Duration::from_secs(3)));
        assert!(route.notify(true, now + Duration::from_secs(6)));
        assert!(!route.notify(true, now + Duration::from_secs(9)));
    }
}
