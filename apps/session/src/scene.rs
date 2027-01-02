use super::*;
use crate::focus::{Layer, Phase, Scene, Target};
use platform::{Command as Display, Event as X, Shortcut, WindowInfo};
use wdeck_input::{
    HomeAction, InputErrorKind, Navigation, OutputLoss, Preset, Target as ReceiverTarget,
};
use wdeck_layouts::{LayoutSource, RuntimeLayout};

pub(crate) mod directions;
mod routes;
pub(crate) mod screenshot;
pub(crate) mod shortcuts;
mod windows;
pub(crate) use routes::Routes;

fn navigation(action: Navigation) -> Nav {
    use Navigation::*;
    match action {
        Confirm => Nav::A,
        Back => Nav::B,
        Menu => Nav::Y,
        Options => Nav::X,
        Up => Nav::Up,
        Down => Nav::Down,
        Left => Nav::Left,
        Right => Nav::Right,
        PreviousTab => Nav::Lb,
        NextTab => Nav::Rb,
        Top => Nav::Lt,
        Select => Nav::Select,
        Start => Nav::New,
        RightTrigger => Nav::Rt,
    }
}

#[derive(Default)]
pub(super) struct FocusGuard {
    windows: windows::Visits,
    menu: Option<NativeMenu>,
    recovery: Option<Recovery>,
    scan_at: Option<Instant>,
}
#[derive(Clone)]
struct NativeMenu {
    epoch: u64,
    source: u64,
    scene: Scene,
    identity: tasks::WindowIdentity,
}
struct Recovery {
    epoch: u64,
    // Suspending input retires acknowledgements without sending a new X
    // command. Keep the actual source, including a suspended menu's source.
    source: u64,
    scene: Scene,
    // The X actor can report a sibling activation after the output worker
    // has already retired focus. Only the first recovery scan may use it.
    activation: Option<tasks::WindowIdentity>,
    attempts: u8,
    scans: u8,
    menu: Option<tasks::WindowIdentity>,
    started: Instant,
}
#[derive(Default)]
pub(super) struct SeatEvidence {
    required: bool,
    ever_active: bool,
    latest: Option<wdeck_input::SeatActivity>,
}

impl SeatEvidence {
    pub(super) fn new(required: bool) -> Self {
        Self {
            required,
            ..Self::default()
        }
    }

    pub(super) fn active(&self) -> bool {
        !self.required || self.ticket().is_some()
    }

    pub(super) fn ticket(&self) -> Option<wdeck_input::SeatTicket> {
        self.latest
            .as_ref()
            .and_then(wdeck_input::SeatActivity::ticket)
    }

    // Timing consumes all edges in order, whereas an action must still be
    // current at the publisher even if the next edge is queued.
    pub(super) fn accepts_input(&self) -> bool {
        self.active()
            && self
                .latest
                .as_ref()
                .is_none_or(wdeck_input::SeatActivity::current)
    }

    pub(super) fn power_seat(&self) -> Option<PowerSeat> {
        self.accepts_input().then(|| PowerSeat(self.latest.clone()))
    }

    fn active_sequence(&self) -> Option<u64> {
        self.latest
            .as_ref()
            .filter(|activity| activity.ticket().is_some() && activity.current())
            .map(|activity| activity.sequence)
    }

    pub(super) fn checks_focus_timeout(&self) -> bool {
        !self.ever_active || self.active()
    }

    pub(super) fn checks_control_timeout(&self) -> bool {
        // Preserve the startup timeout. After the first authorization a
        // queued seat change must not allow an old timeout to end the session.
        !self.ever_active || self.accepts_input()
    }

    fn accept(&mut self, activity: wdeck_input::SeatActivity) -> bool {
        if !self.required
            || self
                .latest
                .as_ref()
                .is_some_and(|known| known.sequence >= activity.sequence)
        {
            return false;
        }
        self.latest = Some(activity);
        self.ever_active |= self.active();
        true
    }
}

/// Worker-side proof plus the lifetime of the exact input observation.
/// A plain ARM seat has no monitor ticket and still requires Device::active_for.
#[derive(Clone)]
pub(super) struct PowerSeat(Option<wdeck_input::SeatActivity>);
impl PowerSeat {
    /// Cheap reply guard. Does not touch the filesystem.
    pub(super) fn current(&self) -> bool {
        self.0
            .as_ref()
            .is_none_or(wdeck_input::SeatActivity::current)
    }
    /// Only for workers and the final supervisor handoff, outside the event loop.
    pub(super) fn still_active(&self) -> bool {
        self.0.as_ref().is_none_or(|edge| {
            edge.current()
                && edge
                    .ticket()
                    .is_some_and(wdeck_input::SeatTicket::still_active)
                && edge.current()
        })
    }
}

impl FocusGuard {
    fn suspend(
        &mut self,
        focus: &mut Focus,
        scene: Scene,
        identity: tasks::WindowIdentity,
    ) -> Option<Input> {
        if self
            .menu
            .as_ref()
            .is_some_and(|m| m.epoch == focus.epoch && m.identity == identity)
        {
            return None;
        }
        // Suspending input advances the session's counters but does not ask
        // the compositor to focus the menu. Preserve the actual source.
        let source = self
            .menu
            .as_ref()
            .filter(|m| m.epoch == focus.epoch && m.scene == scene)
            .map_or(focus.compositor, |m| m.source);
        self.cancel();
        focus.suspend_for_menu();
        focus.target = None;
        focus.phase = Phase::Idle;
        focus.since = None;
        self.menu = Some(NativeMenu {
            epoch: focus.epoch,
            source,
            scene,
            identity,
        });
        Some(Input::SuspendFocus {
            generation: focus.epoch,
        })
    }
    pub(super) fn menu_active(&self, epoch: u64) -> bool {
        self.menu.as_ref().is_some_and(|m| m.epoch == epoch)
    }
    fn suspended_source(&self, epoch: u64) -> Option<u64> {
        self.menu
            .as_ref()
            .filter(|m| m.epoch == epoch)
            .map(|m| m.source)
            .or_else(|| {
                self.recovery
                    .as_ref()
                    .filter(|r| r.epoch == epoch && r.scans == 0)
                    .map(|r| r.source)
            })
    }
    pub(super) fn cancel(&mut self) {
        self.menu = None;
        self.recovery = None;
        self.scan_at = None;
    }
}

/// A fresh scan may resolve an entirely new XID for the base task. Never
/// authorize that window as the input owner when we were showing task cards.
fn recovered_scene(scene: &Scene, base: Target, switcher: Option<u32>) -> Option<Scene> {
    let layer = if let Some(host) = scene.switcher() {
        if Some(host) != switcher {
            return None;
        }
        scene.layer.clone()
    } else {
        None
    };
    Some(Scene { base, layer })
}

fn same_task_menu(tasks: &Tasks, scene: &Scene, w: &WindowInfo) -> bool {
    // Unmanaged tasks remain switch-only. A native auxiliary window may keep
    // focus only when both clients attest to the same live process identity.
    let foreign = scene.base.task.starts_with("window:");
    let same_owner = if foreign {
        w.pid_verified
            && w.start_time.is_some()
            && tasks.windows.iter().any(|base| {
                base.window == scene.base.window
                    && Tasks::foreign_id(base) == scene.base.task
                    && base.pid_verified
                    && base.pid == w.pid
                    && base.start_time == w.start_time
            })
    } else {
        tasks.owner(w) == Some(&scene.base.task)
    };
    scene.layer.is_none()
        && scene.base.role.is_none()
        && w.mapped
        && !w.overlay
        && w.window != scene.base.window
        && same_owner
        && (scene.base.app_id == 0 || w.app_id == 0 || scene.base.app_id == w.app_id)
        && (tasks.ephemeral(w) || (foreign && w.dialog()) || tasks::untyped_popup(w))
}

fn role_of(task: &str) -> Option<Role> {
    match task {
        "home" => Some(Role::Home),
        "files" => Some(Role::Files),
        "shell" => Some(Role::Shell),
        "switcher" => Some(Role::Switcher),
        s if s.starts_with("import:") => Some(Role::Import),
        _ => None,
    }
}

// An activation hint can only refer to the current pinned scene. A suspended
// native menu must additionally prove the source of its own focus handoff.
fn activation_scene(focus: &Focus, request: platform::Activation) -> Option<&Scene> {
    let scene = focus.current.as_ref()?;
    let base = &scene.base;
    if focus.phase != Phase::Idle
        || (focus.confirmed && request.generation != focus.compositor)
        || base.window != request.base
        || base.app_id != request.app_id
        || base.window == request.window
        || base.app_id == 0
        || !scene.base_exposed()
    {
        return None;
    }
    Some(scene)
}

fn requested_sibling(
    focus: &focus::Focus,
    guard: &FocusGuard,
    tasks: &Tasks,
    request: platform::Activation,
) -> Option<Target> {
    let base = &activation_scene(focus, request)?.base;
    if base.role.is_some() || base.task.starts_with("window:") {
        return None;
    }
    let owned = |xid| {
        tasks.windows.iter().find(|w| {
            w.window == xid
                && w.mapped
                && !w.overlay
                && !tasks.ephemeral(w)
                && tasks.owner(w) == Some(&base.task)
        })
    };
    let window = request.window;
    let parent = owned(base.window)?;
    let child = owned(window)?;
    if parent.app_id != base.app_id || parent.dialog() {
        return None;
    }
    if !focus.confirmed && guard.menu.is_none() {
        let recovery = guard.recovery.as_ref()?;
        if recovery.epoch != focus.epoch
            || focus.current.as_ref() != Some(&recovery.scene)
            || recovery.source != request.generation
            || recovery.activation != Some(tasks::WindowIdentity::from(parent))
            || child.dialog()
        {
            return None;
        }
    } else if !focus.confirmed {
        // Only the menu which suspended this exact foreground scene can
        // replace its recovery target. Do not re-enable the old input lease.
        let menu = guard.menu.as_ref()?;
        if menu.epoch != focus.epoch
            || menu.source != request.generation
            || menu.scene.base != *base
            || menu.identity.pid != parent.pid
            || menu.identity.start_time != parent.start_time
            || tasks.windows.iter().any(|w| {
                w.window == menu.identity.window
                    && w.mapped
                    && (tasks::WindowIdentity::from(w) != menu.identity
                        || !same_task_menu(tasks, &menu.scene, w))
            })
        {
            return None;
        }
    }
    // A direct transient can belong to another verified process in the same
    // task. It can inherit the base AppID, never replace a conflicting one.
    let eligible = if child.dialog() {
        child.transient_for == Some(parent.window)
            && [0, base.app_id].contains(&child.app_id)
            && tasks
                .sole_dialog(&base.task)
                .is_some_and(|w| w.window == window)
    } else {
        tasks.install(&base.task).is_none()
            && parent.kind == platform::WindowKind::Normal
            && parent.supports_delete
            && child.kind == platform::WindowKind::Normal
            && child.supports_delete
            && child.app_id == base.app_id
            && child.pid == parent.pid
            && child.start_time == parent.start_time
            && tasks.dialogs(&base.task).next().is_none()
    };
    eligible.then(|| Target {
        window,
        ..base.clone()
    })
}

pub(super) fn owns_target(
    ui: &clients::Clients,
    tasks: &Tasks,
    target: &Target,
    windows: &[WindowInfo],
) -> bool {
    let Some(window) = windows
        .iter()
        .find(|w| w.window == target.window && w.mapped)
    else {
        return false;
    };
    if let Some(role) = target.role {
        return ui.verified(role, window);
    }
    if window.overlay
        || tasks.ephemeral(window)
        || (target.app_id != 0 && window.app_id != 0 && target.app_id != window.app_id)
    {
        return false;
    }
    if target.task.starts_with("window:") {
        tasks.owner(window).is_none()
            && !Role::reserved_app_id(window.app_id)
            && !ui.owns(window)
            && Tasks::foreign_id(window) == target.task
    } else {
        tasks.owner(window) == Some(&target.task)
    }
}

pub(super) fn owns_scene(
    ui: &clients::Clients,
    tasks: &Tasks,
    scene: &Scene,
    windows: &[WindowInfo],
) -> bool {
    owns_target(ui, tasks, &scene.base, windows)
        && scene
            .layer
            .as_ref()
            .filter(|layer| !layer.passive())
            .is_none_or(|layer| {
                let target = Target::ui(layer.host(), layer.window, layer.host().task().into());
                owns_target(ui, tasks, &target, windows)
            })
}

// The verification reply can precede the next Windows snapshot. A game
// launcher and its child may both belong to one task, but only the child
// may own the private controller. Never authorize an old process by XID.
fn same_output_owner(tasks: &Tasks, window: u32, verified: &[WindowInfo]) -> bool {
    let identity = |snapshot: &[WindowInfo]| {
        snapshot
            .iter()
            .find(|w| w.window == window && w.mapped && w.pid_verified && w.start_time.is_some())
            .map(tasks::WindowIdentity::from)
    };
    identity(&tasks.windows).is_some_and(|owner| identity(verified) == Some(owner))
}

impl focus::OutputPreparation {
    fn suspend(self, monitor: &mut Monitoring) -> Input {
        monitor.shortcuts = Default::default();
        monitor.route.reset();
        monitor.input_history.invalidate();
        Input::SuspendFocus {
            generation: self.input_epoch,
        }
    }

    fn confirm(
        &self,
        monitor: &mut Monitoring,
        installation: Option<&str>,
        layout: RuntimeLayout,
    ) -> Input {
        monitor.route.prepare(self, &layout, installation);
        let window = self.target.window;
        Input::ConfirmFocus {
            generation: self.input_epoch,
            seat_sequence: monitor.seat.active_sequence(),
            keyboard_capture: None,
            target: if self.target.role.is_some() {
                ReceiverTarget::Ui { window }
            } else {
                ReceiverTarget::Game { window }
            },
            preset: layout.preset,
        }
    }
}

impl Core {
    pub(crate) fn ui_layout(&self) -> wdeck_layouts::Result<RuntimeLayout> {
        let mut layout = self.layouts.home_runtime(&self.db)?;
        // Check the physical key before discarding non-UI assignments.
        if layout.preset.direction_conflict() {
            layout.directions.clear();
        }
        layout.preset = layout.preset.into_ui_shortcuts();
        Ok(layout)
    }
}

impl Controls {
    /// Xbox output requires an installation with its own virtual gamepad.
    /// The session override never changes the input of a built-in client.
    pub(crate) fn manual_layout(
        &self,
        role: Option<Role>,
        install: Option<&str>,
    ) -> Option<wdeck_layouts::BuiltinLayout> {
        self.layout_override.filter(|layout| {
            role.is_none() && (install.is_some() || !layout.mode().private_gamepad())
        })
    }
}

impl Core {
    pub(super) fn refresh_focus_guard(&mut self) -> Result<()> {
        if !self.monitor.seat.checks_focus_timeout() {
            return Ok(());
        }
        if self.focus_guard.recovery.as_ref().is_some_and(|r| {
            r.epoch == self.focus.epoch && r.started.elapsed() >= Duration::from_secs(5)
        }) {
            return self.go("home");
        }
        if (self.focus_guard.menu_active(self.focus.epoch)
            || self
                .focus_guard
                .recovery
                .as_ref()
                .is_some_and(|r| r.epoch == self.focus.epoch))
            && self
                .focus_guard
                .scan_at
                .is_none_or(|at| at.elapsed() >= Duration::from_secs(1))
        {
            self.focus_guard.scan_at = Some(Instant::now());
            self.send_x(Display::Scan)?;
        }
        Ok(())
    }

    fn pause_menu(&mut self, scene: Scene, window: WindowInfo) -> Result<()> {
        self.remember_game_input();
        let identity = tasks::WindowIdentity::from(&window);
        self.tasks.remember_menu(&window);
        let Some(command) = self.focus_guard.suspend(&mut self.focus, scene, identity) else {
            return Ok(());
        };
        self.cancel_launch_intent();
        self.stop_layout_observation()?;
        self.send_input(command)?;
        self.refresh_focus_guard()
    }

    fn refresh_recovery(&mut self) -> Result<()> {
        if !self.monitor.seat.checks_focus_timeout() {
            return Ok(());
        }
        let Some(mut recovery) = self.focus_guard.recovery.take() else {
            return Ok(());
        };
        if recovery.epoch != self.focus.epoch {
            return Ok(());
        }
        recovery.activation = None;
        if let Some(menu) = recovery
            .menu
            .and_then(|identity| {
                self.tasks
                    .windows
                    .iter()
                    .find(|w| w.mapped && tasks::WindowIdentity::from(*w) == identity)
            })
            .cloned()
        {
            if same_task_menu(&self.tasks, &recovery.scene, &menu) {
                return self.pause_menu(recovery.scene, menu);
            }
        }
        let task = &recovery.scene.base.task;
        let candidate = match recovery.scene.base.role {
            Some(role) if self.known_task(task) => self
                .window_for(role)
                .map(|w| Target::ui(role, w, task.clone())),
            Some(_) => None,
            None => self.resume_window(&recovery.scene),
        };
        recovery.scans += 1;
        if candidate.is_none() && recovery.scans < 2 {
            self.focus_guard.recovery = Some(recovery);
            return self.send_x(Display::Scan);
        }
        let Some(base) = candidate.or_else(|| self.home_target()) else {
            return self.go("home");
        };
        let Some(next) = recovered_scene(&recovery.scene, base, self.window_for(Role::Switcher))
        else {
            return self.go("home");
        };
        self.request_focus(next.clone())?;
        recovery.scene = next;
        recovery.epoch = self.focus.epoch;
        self.focus_guard.recovery = Some(recovery);
        Ok(())
    }

    pub(super) fn send_x(&self, x: Display) -> Result<()> {
        self.services
            .display
            .send(x)
            .map_err(|_| anyhow::anyhow!("display closed"))
    }
    pub(super) fn release_switch_input(&mut self) -> Result<()> {
        self.reset_keyboard(true);
        self.focus.retire_input();
        self.send_input(Input::BeginFocus {
            generation: self.focus.epoch,
            seat_sequence: self.monitor.seat.active_sequence(),
        })
    }

    pub(super) fn send_input(&self, cmd: Input) -> Result<()> {
        self.services
            .input
            .send(cmd)
            .map_err(|_| anyhow::anyhow!("input closed"))
    }
    // Page messages are logical. Transport setup, lifecycle, broadcasts and
    // passive overlays always use the actual client, including its own epoch.
    pub(super) fn emit_page(&self, role: Role, event: Event) {
        self.ui.emit(self.focus.page_host(role), event);
    }
    pub(super) fn owner_task(&self) -> Option<String> {
        self.focus.base().map(|b| b.task.clone())
    }
    /// Resolve the application under overlays, never the selected task card.
    pub(crate) fn focused_install(&self) -> Option<(&str, &db::Record)> {
        if !self.focus.confirmed {
            return None;
        }
        self.displayed_install()
    }
    /// Read-only identity for sidebar presentation while the seat is gated.
    pub(crate) fn displayed_install(&self) -> Option<(&str, &db::Record)> {
        let base = self.focus.displayed_base()?;
        if base.role.is_some() || !owns_target(&self.ui, &self.tasks, base, &self.tasks.windows) {
            return None;
        }
        let id = self.tasks.install(&base.task)?;
        let uuid = uuid::Uuid::try_parse(id).ok()?;
        self.games
            .iter()
            .find(|g| g.install.id == uuid)
            .map(|game| (id, game))
    }
    pub(super) fn window_for(&self, role: Role) -> Option<u32> {
        // Main-display scenes cannot address an XID on the secondary server.
        self.ui.window(role).filter(|_| role != Role::Bottom)
    }
    pub(super) fn ending_task(&self, id: &str) -> bool {
        self.activity.ending(id) || self.pause.awaiting_close(id)
    }
    pub(super) fn switchable_task(&self, id: &str) -> bool {
        !self.ending_task(id) && self.known_task(id)
    }
    pub(super) fn task_role(&self, id: &str) -> Option<Role> {
        role_of(id).or_else(|| self.management.role(id))
    }
    pub(super) fn known_task(&self, id: &str) -> bool {
        match self.task_role(id) {
            Some(Role::App(_)) => true,
            Some(Role::Home) => true,
            Some(Role::Files) => {
                self.ui.alive(Role::Files) && !self.remove_after.contains(&Role::Files)
            }
            Some(Role::Import) => self.workflow.has_card(id),
            Some(_) => false,
            None => self.tasks.target(id, |w| self.ui.owns(w)).is_some(),
        }
    }
    fn home_target(&self) -> Option<Target> {
        self.window_for(Role::Home)
            .map(|w| Target::ui(Role::Home, w, "home".into()))
    }
    /// Between a failed handoff and the next scan, the recovery owns the
    /// intended scene. The last committed one may still show a different UI.
    fn intended_scene(&self) -> Option<&Scene> {
        self.focus
            .target
            .as_ref()
            .or_else(|| {
                self.focus_guard
                    .recovery
                    .as_ref()
                    .filter(|r| r.epoch == self.focus.epoch)
                    .map(|r| &r.scene)
            })
            .or(self.focus.current.as_ref())
    }
    pub(super) fn base_closed(&mut self, task: &str) -> Result<()> {
        let Some(scene) = self.intended_scene().filter(|s| s.base.task == task) else {
            return Ok(());
        };
        if let Some(next) = self.previous_window(scene) {
            return self.request_window(next);
        }
        if scene.switcher().is_some() {
            if let Some(next) = self
                .home_target()
                .and_then(|base| recovered_scene(scene, base, self.window_for(Role::Switcher)))
            {
                return self.request_focus(next);
            }
        }
        self.go("home")
    }
    fn recover_scene(&mut self, scene: Scene) -> Result<()> {
        self.recover_from(scene, None)
    }

    fn recover_from(
        &mut self,
        scene: Scene,
        activation: Option<tasks::WindowIdentity>,
    ) -> Result<()> {
        self.cancel_launch_intent();
        self.cancel_frame();
        if !self.monitor.seat.checks_focus_timeout() {
            return Ok(());
        }
        self.reset_keyboard(true);
        // A failed compositor reply can precede the Windows event. Revalidate
        // the host and base together on a fresh scan, even for a UI base.
        if let Some(role) = scene.base.role.filter(|_| scene.switcher().is_none()) {
            if (role == Role::Import || role.is_management()) && !self.known_task(&scene.base.task)
            {
                return self.go("home");
            }
            if let Some(epoch) = self
                .ui
                .epoch(role)
                .filter(|_| self.window_for(role).is_none())
            {
                return self.lost(role, epoch);
            }
            return self.go(&scene.base.task);
        }
        let attempts = self
            .focus_guard
            .recovery
            .as_ref()
            .filter(|r| r.epoch == self.focus.epoch && r.scene.base.task == scene.base.task)
            .map_or(1, |r| r.attempts + 1);
        if attempts > 2 {
            return self.go("home");
        }
        let menu = self
            .focus_guard
            .menu
            .as_ref()
            .map(|m| m.identity)
            .or_else(|| self.focus_guard.recovery.as_ref().and_then(|r| r.menu));
        let source = self
            .focus_guard
            .suspended_source(self.focus.epoch)
            .unwrap_or(self.focus.compositor);
        self.focus_guard.cancel();
        self.exchange_focus_to(None)?;
        self.stop_layout_observation()?;
        self.focus.retire_input();
        self.focus.compositor += 2;
        self.focus.target = None;
        self.focus.phase = Phase::Idle;
        self.focus.since = None;
        self.focus_guard.recovery = Some(Recovery {
            epoch: self.focus.epoch,
            source,
            scene,
            activation,
            attempts,
            scans: 0,
            menu,
            started: Instant::now(),
        });
        self.send_input(Input::BeginFocus {
            generation: self.focus.epoch,
            seat_sequence: self.monitor.seat.active_sequence(),
        })?;
        self.send_x(Display::Scan)
    }

    fn external_focus(&mut self, window: Option<u32>) -> Result<()> {
        self.reset_keyboard(true);
        let Some(mut scene) = self
            .focus_guard
            .menu
            .as_ref()
            .filter(|m| m.epoch == self.focus.epoch)
            .map(|m| m.scene.clone())
            .or_else(|| {
                self.focus_guard
                    .recovery
                    .as_ref()
                    .filter(|r| r.epoch == self.focus.epoch)
                    .map(|r| r.scene.clone())
            })
            .or_else(|| self.focus.scene_to_validate().cloned())
        else {
            return Ok(());
        };
        self.cancel_launch_intent();
        if self.activity.closing_parent(&scene.base) {
            if let Some(prompt) = self.external_confirmation(&scene.base, window) {
                self.take_window(prompt)?;
                self.cards();
                return self.refresh_activity();
            }
            // X focus drift revoked the old output. Reconfirm the original
            // parent or its protected layer, never an unrelated sibling.
            return if owns_scene(&self.ui, &self.tasks, &scene, &self.tasks.windows) {
                self.request_window(scene)
            } else {
                self.recover_scene(scene)
            };
        }
        // Detach the old parent without cancelling the banner or restarting its clock.
        if scene.layer.as_ref().is_some_and(|l| l.passive()) {
            scene.layer = None;
        }
        if let Some(w) = self
            .tasks
            .windows
            .iter()
            .find(|w| Some(w.window) == window)
            .cloned()
        {
            if same_task_menu(&self.tasks, &scene, &w) {
                return self.pause_menu(scene, w);
            }
            // A game launch can require a decision in the managed launcher
            // before any game process exists. Give only its verified window
            // the normal focus handoff, without completing the game's launch.
            if scene.layer.is_none() && scene.base.role == Some(Role::Home) {
                if let Some(base) = self.launch_steam_prompt(w.window) {
                    return self.request_focus(Scene { base, layer: None });
                }
            }
        }
        if self
            .focus_guard
            .recovery
            .as_ref()
            .is_some_and(|r| r.epoch == self.focus.epoch)
        {
            return Ok(());
        }
        // A same-task dialog gets a full handoff with its own verified XID.
        if scene.layer.is_none() && scene.base.role.is_none() {
            if let Some(w) = self.tasks.windows.iter().find(|w| {
                Some(w.window) == window
                    && tasks::application(w)
                    && !self.tasks.ephemeral(w)
                    && self.tasks.owner(w) == Some(&scene.base.task)
            }) {
                let mut base = scene.base;
                base.window = w.window;
                if w.app_id != 0 {
                    base.app_id = w.app_id;
                }
                return self.request_focus(Scene { base, layer: None });
            }
        }
        if owns_scene(&self.ui, &self.tasks, &scene, &self.tasks.windows) {
            // A new game window may take X focus before passing the launch
            // gate. Reconfirm the same Home and reissue its wait to the new
            // input generation. Explicit navigation uses request_focus alone.
            let launch = (scene.layer.is_none()
                && scene.base.role == Some(Role::Home)
                && self.focus.base() == Some(&scene.base))
            .then(|| self.monitor.motion.launch_to_refocus(self.focus.epoch))
            .flatten()
            .map(str::to_owned);
            self.request_focus(scene)?;
            if let Some(id) = launch {
                self.monitor
                    .motion
                    .restore_launch_after_refocus(self.focus.epoch, id);
            }
            return Ok(());
        }
        self.recover_scene(scene)
    }
    pub(super) fn go(&mut self, id: &str) -> Result<()> {
        if self.ending_task(id) {
            return Ok(());
        }
        let role = self.task_role(id);
        if let Some(role) = role {
            self.launch_window_requested(role, id);
        } else {
            self.cancel_launch_intent();
        }
        self.go_registered(id, role)
    }

    fn go_registered(&mut self, id: &str, role: Option<Role>) -> Result<()> {
        self.abandon_management_entry(id)?;
        if let Some(role) = role {
            if role == Role::Import && !self.known_task(id) {
                return Ok(());
            }
            if role.is_layer() {
                return self.layer(role, false);
            }
            if let Some(window) = self.window_for(role) {
                return self.request_focus(Scene {
                    base: Target::ui(role, window, id.into()),
                    layer: None,
                });
            }
            return self.wait_for(role, id, false);
        }
        if let Some(target) = self.tasks.target(id, |w| self.ui.owns(w)) {
            self.request_focus(Scene {
                base: target,
                layer: None,
            })
        } else {
            self.inform("尚未找到可切换的窗口");
            Ok(())
        }
    }
    fn wait_for(&mut self, role: Role, task: &str, passive: bool) -> Result<()> {
        self.cancel_shortcut_launch();
        self.monitor.shortcuts = Default::default();
        self.stop_layout_observation()?;
        self.cancel_frame();
        self.remember_game_input();
        let owner = if passive {
            self.focus.base().and_then(|target| target.role)
        } else {
            Some(role)
        };
        if !passive {
            self.launch_focus_to(owner, task);
        }
        self.exchange_focus_to(owner)?;
        self.files_tasks.retire_focus();
        self.plan_departure_preview(role == Role::Switcher || !role.is_layer());
        self.keyboard_waiting_for(role);
        self.monitor.motion.cancel();
        self.focus_guard.cancel();
        self.device_surface(None)?;
        if !passive {
            self.ui.resources.select(role.task());
        }
        self.waiting = Some((role, task.into(), passive, Instant::now()));
        self.focus.retire_input();
        self.focus.target = None;
        self.focus.phase = Phase::Release;
        self.patch_focus_changed()?;
        self.focus.since = Some(Instant::now());
        self.send_input(Input::BeginFocus {
            generation: self.focus.epoch,
            seat_sequence: self.monitor.seat.active_sequence(),
        })
    }
    pub(super) fn layer(&mut self, role: Role, passive: bool) -> Result<()> {
        let Some(base) = self.focus.base().cloned() else {
            return Ok(());
        };
        if role == Role::Switcher && self.focus.confirmed {
            self.pin_switcher_origin(&base);
        }
        if let Some(window) = self.window_for(role) {
            self.request_focus(Scene {
                base,
                layer: Some(Layer::new(role, window, passive)),
            })
        } else {
            self.wait_for(role, role.task(), passive)
        }
    }
    pub(super) fn switcher_target(&self, id: &str) -> Option<Target> {
        if self.ending_task(id) {
            return None;
        }
        match self.task_role(id) {
            Some(role) if self.known_task(id) => self
                .window_for(role)
                .map(|window| Target::ui(role, window, id.into())),
            Some(_) => None,
            None => self.tasks.target(id, |w| self.ui.owns(w)),
        }
    }
    // A game or desktop window must not be the surface holding up the
    // shutdown dialog. Move the sidebar over Home before granting the first
    // confirmation. Preserve its host, including a nested switcher.
    pub(super) fn confirm_sidebar_power(&mut self, key: &str) -> Result<()> {
        if let Some(mut scene) = self
            .focus
            .current
            .clone()
            .filter(|s| s.base.role.is_none() && s.owner().role == Some(Role::Shell))
        {
            let Some(home) = self.home_target() else {
                self.inform("主页尚未就绪，请稍后重试");
                return Ok(());
            };
            scene.base = home;
            self.request_focus(scene)?;
            self.control.power_confirm = Some((self.focus.epoch, key.into()));
            return Ok(());
        }
        self.push(Role::Shell, pages::View::Confirm(key.into()))
    }

    pub(super) fn home_under_switcher(&mut self) -> Result<()> {
        if self.window_for(Role::Home).is_none() {
            return self.wait_for(Role::Home, "home", false);
        }
        self.switcher_over("home")
    }
    pub(super) fn switcher_over(&mut self, id: &str) -> Result<()> {
        let base = self.switcher_target(id);
        let Some(base) = base else {
            return self.go("home");
        };
        let role = Role::Switcher;
        self.focus_guard.windows.clear_switcher();
        if let Some(window) = self.window_for(role) {
            self.request_focus(Scene {
                base,
                layer: Some(Layer::new(role, window, false)),
            })
        } else {
            self.wait_for(role, id, false)
        }
    }
    pub(super) fn resume(&mut self) -> Result<()> {
        if let Some(base) = self.focus.base().cloned() {
            if self.switchable_task(&base.task) {
                return self.go(&base.task);
            }
        }
        self.go("home")
    }
    pub(super) fn switcher_sidebar(&mut self, show: bool) -> Result<()> {
        if let Some(next) = self
            .focus
            .current
            .as_ref()
            .and_then(|s| s.with_sidebar(show))
        {
            self.request_focus(next)?;
        }
        Ok(())
    }
    pub(super) fn toggle(&mut self, role: Role) -> Result<()> {
        if self.focus.nested_sidebar() {
            // Closing the nested sidebar reveals the existing switcher.
            // Quick Access can reverse an in-progress sidebar close.
            if role == Role::Shell && self.reverse_exit(Role::Shell)? {
                return Ok(());
            }
            if !self.monitor.motion.closing(self.focus.epoch) {
                self.return_from_layer()?;
            }
            return Ok(());
        }
        if role == Role::Shell
            && self
                .focus
                .active()
                .is_some_and(|t| t.role == Some(Role::Switcher))
        {
            return self.switcher_sidebar(true);
        }
        if self.focus.active().is_some_and(|t| t.role == Some(role)) {
            if self.reverse_exit(role)? {
                return Ok(());
            }
            return self.return_from_layer();
        }
        self.layer(role, false)
    }
    pub(super) fn request_focus(&mut self, mut scene: Scene) -> Result<()> {
        // BeginFocus closes the input gate. A passive banner uses Focus::banner
        // without changing the input generation and never comes through here.
        if let Some(blocker) = self.blocking_window(&scene, &self.tasks.windows) {
            scene.base = blocker;
        }
        self.stop_layout_observation()?;
        self.cancel_frame();
        self.abandon_management_entry(&scene.base.task)?;
        self.remember_game_input();
        self.retain_sidebar_hud(&mut scene);
        self.keyboard_handoff(&mut scene);
        let owner = scene.owner();
        self.launch_focus_to(owner.role, &owner.task);
        self.plan_departure_preview(
            self.focus.base() != Some(&scene.base)
                || (scene.active_host() == Some(Role::Switcher)
                    && self.focus.current.as_ref().and_then(Scene::active_host)
                        != Some(Role::Switcher)),
        );
        // Retire pending idle work before focus verification. A recovery or
        // host change alone does not mean the user asked to light the panel.
        self.control.idle.reset();
        let cold_switcher = self.waiting.as_ref().is_some_and(|w| w.0 == Role::Switcher)
            && scene.owner().role == Some(Role::Switcher);
        let previous = self.focus.epoch;
        self.focus_guard.cancel();
        self.device_surface(scene.owner().role)?;
        self.trace("request");
        self.exchange_focus_to(scene.owner().role)?;
        self.files_tasks.retire_focus();
        self.waiting = None;
        self.ui.resources.focus(&scene);
        if let Some(old) = self.focus.base().filter(|old| **old != scene.base) {
            self.activity.leave_window(old);
        }
        self.cancel_shortcut_launch();
        self.monitor.shortcuts = Default::default();
        let generation = self.focus.request(scene);
        self.guard_window_handoff(generation);
        self.suspend_fan();
        self.patch_focus_changed()?;
        self.pause_target();
        self.monitor
            .motion
            .refresh_focus(previous, generation, cold_switcher);
        self.send_input(Input::BeginFocus {
            generation,
            seat_sequence: self.monitor.seat.active_sequence(),
        })
    }
    pub(super) fn ready_window(&mut self) -> Result<()> {
        self.ready_keyboard()?;
        if self.waiting.is_none()
            && (self.overlays.wants_shell(self.focus.epoch) || self.volume_needs_passive_shell())
            && self.focus.confirmed
            && self.focus.overlay.is_none()
        {
            if let Some(w) = self.window_for(Role::Shell) {
                self.ui.emit(
                    Role::Shell,
                    Event::Activation {
                        sidebar: false,
                        generation: self.focus.epoch,
                        active: false,
                        visible: true,
                        task: "shell".into(),
                    },
                );
                if let Some(cmd) = self.focus.banner(w, true) {
                    self.send_x(cmd)?;
                }
            }
        }
        let Some((role, id, passive, _)) = self.waiting.clone() else {
            return Ok(());
        };
        if self.window_for(role).is_none() {
            return Ok(());
        }
        if role == Role::Switcher && id != role.task() {
            self.switcher_over(&id)
        } else if role == Role::Shell && !passive {
            // The cold host acquires a fresh epoch once its window exists.
            // Only that exact acquisition can carry the original press.
            if let Some(notice) = self.take_promotion(self.focus.epoch) {
                if !self.promotion_valid(&notice) {
                    return self.resume_committed_source();
                }
                self.promote_banner(notice)
            } else if let Some(reader) = self.pages.take_reader(self.focus.epoch) {
                self.open_reader(reader)
            } else {
                self.layer(role, false)
            }
        } else if role.is_layer() {
            self.layer(role, passive)
        } else if role == Role::Home
            && self
                .pause
                .waiting_for_home(self.focus.epoch, self.window_for(Role::Switcher))
        {
            self.home_under_switcher()?;
            self.pause.continue_home(self.focus.epoch);
            Ok(())
        } else {
            if self.ending_task(&id) || self.task_role(&id) != Some(role) {
                self.cancel_launch_task(&id);
                return self.go("home");
            }
            self.go_registered(&id, Some(role))
        }
    }
    pub(super) fn client_reaped(&mut self, exit: clients::Reaped) -> Result<()> {
        let role = exit.role;
        let reopen = self.ui.reaped(role, exit.epoch, exit.success);
        // Ask for a fresh inventory before dropping the retired identity.
        if reopen && self.waiting.as_ref().is_some_and(|w| w.0 == role) {
            self.start_waiting(role)
        } else {
            self.send_x(Display::Scan)
        }
    }
    fn resume_committed_source(&mut self) -> Result<()> {
        if let Some(scene) = self.focus.current.clone().filter(|scene| {
            self.switcher_target(&scene.base.task).as_ref() == Some(&scene.base)
                && scene
                    .layer
                    .as_ref()
                    .is_none_or(|layer| self.window_for(layer.host()) == Some(layer.window))
        }) {
            return self.request_focus(scene);
        }
        self.go("home")
    }
    fn start_waiting(&mut self, role: Role) -> Result<()> {
        if let Err(error) = self
            .ui
            .start(&self.paths.bin, role, &self.theme, &self.status)
        {
            self.cancel_launch_host(role);
            if role.is_builtin_app() && role != Role::Home {
                self.waiting = None;
                if role == Role::Files {
                    self.close_file_provider()?;
                } else if role.is_management() {
                    self.lost_management(role)?;
                }
                self.inform("应用未能启动，请稍后重试");
                return self.resume_committed_source();
            }
            return Err(error);
        }
        if role == Role::Home {
            self.library();
        }
        self.send_x(Display::Scan)?;
        self.ready_window()
    }
    fn released(&mut self) -> Result<()> {
        self.trace("output-stopped");
        self.capture_departure_preview();
        if let Some((role, _, _, _)) = self.waiting.clone() {
            return self.start_waiting(role);
        }
        let Some(scene) = &self.focus.target else {
            return self.go("home");
        };
        if self.control.restore_pending
            || self
                .control
                .frame_target
                .as_ref()
                .is_some_and(|(task, id)| *task != scene.base.task || *id != scene.base.app_id)
        {
            self.focus.phase = Phase::Restore;
            self.restore_frame_limit()?;
            return Ok(());
        }
        self.map()
    }
    pub(super) fn map(&mut self) -> Result<()> {
        if !self.window_handoff_valid(&self.tasks.windows) {
            return self.interrupted_window_handoff();
        }
        if self.wait_for_thaw()? {
            return Ok(());
        }
        if self
            .focus
            .current
            .as_ref()
            .zip(self.focus.target.as_ref())
            .is_some_and(|(old, next)| {
                old.base.role == Some(pages::STORAGE) && old.base.task != next.base.task
            })
        {
            self.cover_storage()?;
        }
        for cmd in self.focus.commands() {
            self.send_x(cmd)?;
        }
        Ok(())
    }
    fn activation_target(&mut self, request: platform::Activation) -> Option<Target> {
        if self
            .focus
            .base()
            .is_some_and(|base| base.role == Some(Role::Home))
        {
            let scene = activation_scene(&self.focus, request)?;
            if !self.focus.confirmed
                || !owns_scene(&self.ui, &self.tasks, scene, &self.tasks.windows)
                || self.tasks.sole_dialog("steam")?.window != request.window
            {
                return None;
            }
            return self.launch_steam_prompt(request.window);
        }
        requested_sibling(&self.focus, &self.focus_guard, &self.tasks, request)
    }

    pub(super) fn display(&mut self, msg: X) -> Result<()> {
        let (msg, changes, activation) = match msg {
            X::WindowChanges {
                changes,
                windows,
                request,
            } => (X::Windows(windows), Some(changes), request),
            X::ActivationRequested { request, windows } => {
                (X::Windows(windows), None, Some(request))
            }
            msg => (msg, None, None),
        };
        match msg {
            X::Windows(windows) => {
                let changes = changes.as_ref();
                let procs = windows
                    .iter()
                    .filter(|w| w.mapped && w.pid_verified)
                    .filter_map(|w| {
                        Some(wdeck_launcher::ProcessIdentity {
                            pid: w.pid,
                            start_ticks: w.start_time?,
                        })
                    })
                    .collect();
                self.ui.observe_windows(&windows);
                let lost = self.track_windows(&windows, changes);
                self.tasks.windows = windows;
                self.retire_preview_windows(changes);
                self.monitor.playtime.recheck();
                self.prune_windows();
                self.pause.verify_windows(&self.tasks);
                self.run.observe_windows(procs);
                self.ready_window()?;
                if self.window_handoff_valid(&self.tasks.windows) {
                    self.route_windows(changes, activation, lost)?;
                } else {
                    self.interrupted_window_handoff()?;
                }
                self.find_launch()?;
                if self
                    .focus_guard
                    .recovery
                    .as_ref()
                    .is_some_and(|r| r.epoch == self.focus.epoch)
                    && self.focus.phase == Phase::Idle
                {
                    self.refresh_recovery()?;
                } else if let Some(menu) = self.focus_guard.menu.as_ref() {
                    if menu.epoch == self.focus.epoch
                        && !self
                            .tasks
                            .windows
                            .iter()
                            .any(|w| w.mapped && tasks::WindowIdentity::from(w) == menu.identity)
                    {
                        self.recover_scene(menu.scene.clone())?;
                    }
                }
                if let Some(scene) = self.focus.scene_to_validate().cloned() {
                    if !owns_scene(&self.ui, &self.tasks, &scene, &self.tasks.windows) {
                        self.recover_scene(scene)?;
                    }
                }
                self.cards();
                self.refresh_activity()?;
            }
            X::Focused {
                generation: compositor_generation,
                window,
            } => {
                if self
                    .focus
                    .ack_banner(compositor_generation, window)
                    .is_some()
                {
                    self.keyboard_ack(compositor_generation)?;
                    self.render_volume_indicator();
                    self.sync_overlays()?;
                    return Ok(());
                }
                if let Some(output) = self.focus.ack_window(compositor_generation, window) {
                    let w = &output.target;
                    self.trace("compositor");
                    if w.role.is_none() && w.task.starts_with("window:") {
                        // Unmanaged windows keep their switch-only contract.
                        // Never prepare an injected output lease for them.
                        let command = output.suspend(&mut self.monitor);
                        return self.send_input(command);
                    }
                    if w.role.is_none()
                        && !owns_target(&self.ui, &self.tasks, w, &self.tasks.windows)
                    {
                        if let Some(scene) = self.focus.target.clone() {
                            self.recover_scene(scene)?;
                        }
                        return Ok(());
                    }
                    let id = self.tasks.install(&w.task);
                    let manual = self.control.manual_layout(w.role, id);
                    let resolved = if w.role.is_some() {
                        self.ui_layout()
                    } else {
                        self.layouts.runtime(&self.db, id, manual)
                    };
                    let mut layout = match resolved {
                        Ok(layout) => layout,
                        Err(_) => {
                            let xbox = match (w.role, manual, id) {
                                (None, Some(builtin), _) => Some(builtin.mode().private_gamepad()),
                                (None, None, Some(owner)) => {
                                    self.layouts.selected_xbox(&self.db, owner).ok()
                                }
                                _ => Some(false),
                            };
                            // An unknown selection also fails closed, but is not proof of an Xbox layout.
                            if xbox != Some(false) {
                                let epoch = output.input_epoch;
                                let command = output.suspend(&mut self.monitor);
                                if xbox == Some(true) && manual.is_none() {
                                    self.monitor.route.layout_unavailable(epoch);
                                }
                                self.inform("布局不可用，输入已暂停，请切换到内置 Xbox 手柄或键鼠");
                                return self.send_input(command);
                            }
                            self.inform("布局读取失败，已暂停快捷键");
                            RuntimeLayout {
                                source: LayoutSource::Fallback,
                                preset: Preset::desktop(),
                                directions: Vec::new(),
                            }
                        }
                    };
                    if self.managed
                        && w.role.is_none()
                        && layout.preset.mode == wdeck_input::OutputMode::KeyboardMouse
                    {
                        self.send_x(Display::FollowMenus {
                            generation: compositor_generation,
                        })?;
                    }
                    if self
                        .compile_shortcuts(&mut layout, output.input_epoch)
                        .is_err()
                    {
                        let command = output.suspend(&mut self.monitor);
                        self.inform("布局不可用，输入已暂停");
                        return self.send_input(command);
                    }
                    let keyboard_capture = self.reserve_keyboard_return();
                    let command = output.confirm(&mut self.monitor, id, layout);
                    let routes = self.monitor.pad_routes.publish(
                        output.input_epoch,
                        output.target.role,
                        keyboard_capture,
                    );
                    self.send_input(routes)?;
                    if w.role.is_some() {
                        self.prepare_frame(command)?;
                    } else {
                        self.send_input(command)?;
                    }
                }
            }
            X::FocusVerified {
                generation,
                windows,
            } if self.focus.verifying(generation) => {
                let Some(scene) = self.focus.target.as_ref() else {
                    return Ok(());
                };
                if !self.window_handoff_valid(&windows) {
                    // Only SessionOwner includes a full inventory in the reply.
                    if self.managed {
                        return self.display(X::Windows(windows));
                    }
                    return self.interrupted_window_handoff();
                }
                if self.monitor.route.epoch() == Some(self.focus.epoch)
                    && !same_output_owner(&self.tasks, scene.base.window, &windows)
                {
                    return self.recover_scene(scene.clone());
                }
                if self.blocking_window(scene, &windows).is_some()
                    || (self.unique_confirmation(&windows).is_some() && self.accepts_new_window())
                {
                    return self.recover_scene(scene.clone());
                }
                if !owns_scene(&self.ui, &self.tasks, scene, &windows)
                    || !self.valid_keyboard_return(scene, &windows)
                {
                    let scene = scene.clone();
                    if self.monitor.seat.accepts_input() {
                        self.launch_focus_failed(&scene.base);
                    }
                    return self.recover_scene(scene);
                }
                self.commit_scene(generation)?;
            }
            X::Failed {
                generation,
                message,
            } if generation == self.focus.compositor
                && matches!(
                    self.focus.phase,
                    Phase::Compositor | Phase::Verify | Phase::Idle
                ) =>
            {
                if let Some(cleanup) = self.focus.reject_banner(generation) {
                    self.reset_keyboard(false);
                    self.cancel_passive_volume_indicator();
                    self.overlay_rejected()?;
                    if let Some(layer) = cleanup {
                        if let Some(command) = self.focus.banner(layer.window, false) {
                            self.send_x(command)?;
                        }
                    }
                    return Ok(());
                }
                if !self.monitor.seat.checks_focus_timeout() {
                    return Ok(());
                }
                eprintln!("wDeck focus failed: {message}");
                // A disappearing splash or a game that rejects focus must
                // never exhaust the recovery budget for the shell itself.
                if let Some(s) = self.focus.target.as_ref().or(self.focus.current.as_ref()) {
                    if s.layer.is_none() && s.base.role == Some(Role::Home) {
                        let failures = &mut self.monitor.home_failures;
                        failures.retain(|t| t.elapsed() < Duration::from_secs(15));
                        failures.push_back(Instant::now());
                        ensure!(failures.len() < 6, "compositor failed to acknowledge Home");
                    } else {
                        let target = s.base.clone();
                        self.launch_focus_failed(&target);
                    }
                }
                if let Some(scene) = self
                    .focus
                    .target
                    .clone()
                    .or_else(|| self.focus.current.clone())
                {
                    self.recover_scene(scene)?;
                } else {
                    self.go("home")?;
                }
            }
            X::CloseRejected(ticket) => {
                if self.activity.reject_window_exit(&ticket) {
                    self.cards();
                    self.refresh_activity()?;
                }
            }
            X::ExternalFocus { window } if self.monitor.seat.accepts_input() => {
                self.external_focus(window)?
            }
            X::Sidebar(_) | X::Shortcut(_) if self.switching.blocks_commands() => (),
            X::Sidebar(edge) => self.x_sidebar(edge)?,
            X::Shortcut(_)
                if !self.monitor.seat.accepts_input()
                    || !self.monitor.interactive(self.managed) => {}
            X::Shortcut(action)
                if self.focus.confirmed || self.focus_guard.menu_active(self.focus.epoch) =>
            {
                self.shortcut(action)?
            }
            X::Shortcut(action) => {
                // X11 can report the new focus just before the output thread
                // acknowledges it. Carry one global gesture over this gap.
                self.monitor.pending_shortcut = Some((
                    self.focus.epoch,
                    overlay::Pending::Shortcut(action),
                    Instant::now(),
                ));
            }
            X::Error(message) if self.monitor.errors.insert("x11") => {
                eprintln!("X11: {message}");
            }
            _ => {}
        }
        Ok(())
    }
    fn previous(&mut self) -> Result<()> {
        let key = self
            .focus
            .last(|k| self.switchable_task(k) && !self.import_hidden(k));
        self.slide_task(&key)
    }
    fn home_tap(&mut self) -> Result<()> {
        // Only the physical tap can resume from Home. Explicit Home requests
        // and the no-history fallback in previous() must stay idempotent.
        let epoch = self.focus.epoch;
        if self.focus.confirmed
            && self.focus.valid(epoch, Role::Home)
            && self.pages.view(Role::Home).is_none()
            && !self.monitor.motion.closing(epoch)
            && self.waiting_launch().is_none()
            && !self.has_internal_editor()
            && !self.control.keyboard.holds_surface()
        {
            self.previous()
        } else {
            self.show_home()
        }
    }
    fn shortcut(&mut self, action: Shortcut) -> Result<()> {
        if !self.monitor.seat.accepts_input() || self.control.leaving.is_some() {
            return Ok(());
        }
        match action {
            Shortcut::Quick => Ok(()), // only a timestamped X::Sidebar can act
            Shortcut::Switcher => self.home_shortcut(),
            Shortcut::Home => self.show_home(),
            Shortcut::Previous => self.previous(),
        }
    }
    pub(super) fn home_shortcut(&mut self) -> Result<()> {
        self.toggle(Role::Switcher)
    }
    pub(super) fn accepts_layout_system(&self, generation: u64) -> bool {
        self.managed
            && self.monitor.route.epoch() != Some(generation)
            && self
                .focus
                .game_target(generation)
                .is_some_and(|owner| owns_target(&self.ui, &self.tasks, owner, &self.tasks.windows))
    }

    fn mapped_action(&mut self, action: wdeck_input::SystemAction) -> Result<()> {
        use wdeck_input::SystemAction as Action;
        match action {
            Action::SwitchApplication { .. } => Ok(()), // Requires the originating route.
            Action::ToggleKeyboard => self.toggle_keyboard(),
            Action::RemoteInput => self.open_remote_input(),
            Action::Home => self.show_home(),
            Action::Previous => self.previous(),
            Action::Switcher => self.toggle(Role::Switcher),
            Action::Sidebar | Action::Screenshot => Ok(()), // Require typed press evidence.
            // Only open the menu. Selection and confirmation still belong to the shell.
            Action::PowerMenu => self.chassis(hardware::Button::Power),
            Action::VolumeUp | Action::VolumeDown => {
                self.volume_step(action == Action::VolumeUp, None);
                Ok(())
            }
            Action::Mute => self.toggle_game_mute(),
            Action::BrightnessUp | Action::BrightnessDown => {
                self.step_main_brightness(action == Action::BrightnessUp)
            }
            Action::DoNotDisturb => self.apply_theme(Theme {
                quiet: !self.theme.quiet,
                ..self.theme.clone()
            }),
        }
    }

    fn seat_activity(&mut self, activity: wdeck_input::SeatActivity) -> Result<()> {
        let observed_at = activity.observed_at;
        if !self.monitor.seat.accept(activity) {
            return Ok(());
        }
        let active = self.monitor.seat.active();
        self.control.audio.retire_steps();
        self.control.idle.seat_changed(active, observed_at);
        if !active {
            self.cancel_shortcut_launch();
            self.cancel_launch_intent();
            self.stop_layout_observation()?;
            if !self.monitor.seat.checks_control_timeout() || self.monitor.sequence == 0 {
                self.monitor.clear_control_loss();
            }
            self.cancel_frame_on_seat_loss();
            if self.monitor.sequence == 0 {
                self.monitor.home_focused = false;
            }
            self.monitor.playtime.pause_for_seat(&self.db, observed_at);
            self.monitor.input_history.invalidate();
            self.monitor.route.reset();
            self.focus.revoke_mapped_audio();
            self.monitor.pending_shortcut = None;
            return Ok(());
        }
        if let Some((role, task, passive, _)) = self.waiting.clone() {
            return self.wait_for(role, &task, passive);
        }
        let scene = self.intended_scene().cloned();
        self.focus_guard.recovery = None;
        match scene {
            Some(scene) => self.recover_scene(scene),
            None => self.go("home"),
        }
    }

    pub(super) fn input(&mut self, ev: InputEvent) -> Result<()> {
        if let InputEvent::MainGate { awake } = ev {
            return self.idle_gate(awake);
        }
        if let InputEvent::SeatActivity(activity) = ev {
            return self.seat_activity(activity);
        }
        let seat_active = self.monitor.seat.accepts_input();
        if seat_active {
            self.idle_input(&ev);
        }
        if let InputEvent::SidebarGesture { press, fn_held } = ev {
            return self.sidebar_gesture(press, fn_held);
        }
        let interactive = seat_active
            && !self.switching.blocks_commands()
            && self.control.leaving.is_none()
            && self.monitor.interactive(self.managed);
        if let InputEvent::RemotePointer {
            generation,
            window,
            epoch,
            button,
            pressed,
            point,
        } = ev
        {
            use wdeck_input::remote::Button;
            let Some(role) = Role::ALL.iter().copied().find(|r| {
                !r.is_layer() && *r != Role::Bottom && self.ui.window(*r) == Some(window)
            }) else {
                return Ok(());
            };
            let live = interactive
                && self.focus.page_receiver(generation, role) == Some(role)
                && self.services.input.remote().status().epoch == epoch
                && epoch != 0;
            let button = match button {
                Button::Left => RemoteButton::Left,
                Button::Middle => RemoteButton::Middle,
                Button::Right => RemoteButton::Right,
            };
            self.ui.emit(
                role,
                Event::RemotePointer {
                    generation,
                    epoch,
                    button,
                    pressed: live && pressed,
                    point: point.filter(|_| live),
                },
            );
            return Ok(());
        }
        if let InputEvent::Screenshot(press) = ev {
            self.receive_screenshot(press, interactive);
            return Ok(());
        }
        match ev {
            InputEvent::DirectionProgress {
                token,
                entered,
                candidates,
                visible,
                error,
            } => {
                return self.direction_progress(token, entered, candidates, visible, error);
            }
            InputEvent::DirectionComplete {
                token,
                entry,
                keyboard,
            } => {
                return self.direction_complete(token, entry, keyboard);
            }
            _ => {}
        }
        // The worker has already fenced ordinary controls for this shortcut.
        // Resolve a denied request even in the frame/verification gap.
        match &ev {
            InputEvent::System {
                generation,
                action: wdeck_input::SystemAction::SwitchApplication { version, index },
            } => return self.switch_application(*generation, None, *version, *index),
            InputEvent::MappedSystem {
                generation,
                request,
                action: wdeck_input::SystemAction::SwitchApplication { version, index },
            } => return self.switch_application(*generation, Some(*request), *version, *index),
            InputEvent::System {
                generation,
                action: wdeck_input::SystemAction::ToggleKeyboard,
            } => {
                return self.keyboard_request(
                    *generation,
                    interactive && self.monitor.route.epoch() != Some(*generation),
                )
            }
            InputEvent::MappedSystem {
                generation,
                request,
                action: wdeck_input::SystemAction::ToggleKeyboard,
            } => {
                if !self.monitor.route.accepts(*request, true) {
                    return Ok(());
                }
                let allowed = interactive
                    && self.accepts_mapped_system(
                        *generation,
                        *request,
                        wdeck_input::SystemAction::ToggleKeyboard,
                    );
                return self.keyboard_request(*generation, allowed);
            }
            _ => {}
        }
        if !interactive
            && matches!(
                &ev,
                InputEvent::Home { .. }
                    | InputEvent::System { .. }
                    | InputEvent::MappedSystem { .. }
                    | InputEvent::QuickAccess { .. }
                    | InputEvent::BottomEditorContact { .. }
                    | InputEvent::BottomEditorKey { .. }
            )
        {
            return Ok(());
        }
        match ev {
            InputEvent::GamepadState {
                generation,
                request,
                state,
            } => {
                if self.focus.epoch == generation && self.monitor.route.epoch() == Some(generation)
                {
                    self.monitor.route.receipt(request, state);
                }
            }
            InputEvent::Stopped { generation }
                if generation == self.focus.epoch && self.focus.phase == Phase::Release =>
            {
                self.released()?
            }
            InputEvent::FocusReady {
                generation: input_epoch,
            } => {
                if let Some(compositor_generation) = self.focus.output_ready(input_epoch) {
                    self.send_x(Display::VerifyFocus {
                        generation: compositor_generation,
                    })?;
                }
            }
            InputEvent::MappedSystem {
                generation,
                request,
                action,
            } if self.accepts_mapped_system(generation, request, action) => {
                self.mapped_action(action)?;
            }
            InputEvent::System {
                generation,
                action: wdeck_input::SystemAction::RemoteInput,
            } if self.monitor.route.epoch() != Some(generation)
                && self.shortcut_page(generation, false).is_some() =>
            {
                self.open_remote_input()?;
            }
            InputEvent::System { generation, action } if self.accepts_layout_system(generation) => {
                self.mapped_action(action)?;
            }
            InputEvent::QuickAccess {
                generation,
                fn_held,
            } if generation == self.focus.epoch
                && (self.focus.confirmed || self.focus_guard.menu_active(generation)) =>
            {
                // Legacy workers provide no press time. Retain only diagnostics.
                self.monitor.route.quick_edge(fn_held);
            }
            InputEvent::Home { generation, action }
                if generation == self.focus.epoch
                    && (self.focus.confirmed || self.focus_guard.menu_active(generation)) =>
            {
                match action {
                    HomeAction::ToggleSwitcher => self.toggle(Role::Switcher)?,
                    HomeAction::ShowHome => self.home_tap()?,
                    HomeAction::PreviousTask => self.previous()?,
                }
            }
            InputEvent::Routed {
                generation,
                owner,
                action,
                phase,
                pressed_at,
            } => {
                // Even an inactive frame must retire the old press on release or cancel.
                self.route_navigation(generation, owner, action, phase, pressed_at, interactive)?;
            }
            InputEvent::RoutesReady {
                generation,
                revision,
            } if seat_active => {
                self.apply_route_receipt(generation, revision)?;
            }
            InputEvent::BottomEditorContact {
                generation,
                sequence,
                token,
            } => {
                self.bottom_editor_contact(generation, token, sequence);
            }
            InputEvent::BottomEditorKey {
                generation,
                sequence,
                token,
                key,
                ctrl,
                alt,
                shift,
            } => {
                self.bottom_typed(generation, token, sequence, key, [ctrl, alt, shift])?;
            }
            InputEvent::BottomIdle => {
                // The input thread suspends the touch gate before this event.
                // Resume if the timeout changed or the worker rejected the job.
                if self.ui.alive(Role::Bottom)
                    && self.control.bottom_lit
                    && !self.control.bottom_requested
                {
                    self.control.bottom_requested = self.control.bottom_timeout != 0
                        && !self.bottom_keyboard_active()
                        && self.workers.queue(Work::SleepBottom);
                    if !self.control.bottom_requested {
                        self.send_input(Input::SetBottomState(wdeck_input::BottomState::On))?;
                    }
                }
            }
            InputEvent::BottomWake { request } => {
                if !self.control.bottom_requested
                    && self.workers.queue(Work::WakeBottom { request })
                {
                    self.control.bottom_requested = true;
                } else {
                    self.send_input(Input::BottomBrightness {
                        request,
                        restored: false,
                    })?;
                }
            }
            InputEvent::Error { kind, message } => match kind {
                InputErrorKind::Device => {
                    if self.monitor.errors.insert("input devices") {
                        eprintln!("wDeck input devices: {message}");
                    }
                    if seat_active {
                        self.check_controls();
                    }
                }
                InputErrorKind::Preset => {
                    eprintln!("wDeck input preset: {message}");
                    self.inform("手柄布局无效，未应用更改");
                }
                InputErrorKind::Calibration => {
                    eprintln!("wDeck input calibration: {message}");
                    self.inform("未能更新手柄校准，请检查设备连接");
                }
            },
            InputEvent::OutputLost { generation, reason } if generation == self.focus.epoch => {
                if let Some(recovery) = self.focus_guard.recovery.as_mut() {
                    recovery.activation = None;
                }
                self.cancel_shortcut_launch();
                self.cancel_launch_intent();
                self.stop_layout_observation()?;
                self.monitor.input_history.invalidate();
                self.monitor.route.reset();
                if !seat_active {
                    if let OutputLoss::Backend(message) = &reason {
                        eprintln!("wDeck seat input release: {message}");
                    }
                    return Ok(());
                }
                let return_home = match reason {
                    OutputLoss::SeatUnavailable => return Ok(()),
                    OutputLoss::TargetGone | OutputLoss::FocusChanged => {
                        let Some(scene) = self.intended_scene().cloned() else {
                            return self.go("home");
                        };
                        let activation = if matches!(reason, OutputLoss::FocusChanged)
                            && self.focus.phase == Phase::Idle
                            && self.focus.confirmed
                            && self.focus.current.as_ref() == Some(&scene)
                            && scene.base.role.is_none()
                            && scene.layer.as_ref().is_none_or(Layer::passthrough)
                            && !self.activity.closing_parent(&scene.base)
                            && owns_scene(&self.ui, &self.tasks, &scene, &self.tasks.windows)
                        {
                            self.tasks
                                .windows
                                .iter()
                                .find(|w| w.window == scene.base.window)
                                .map(tasks::WindowIdentity::from)
                        } else {
                            None
                        };
                        return self.recover_from(scene, activation);
                    }
                    OutputLoss::Device(message) => {
                        if self.monitor.errors.insert("input devices") {
                            eprintln!("wDeck input devices: {message}");
                        }
                        self.check_controls();
                        false
                    }
                    OutputLoss::Backend(message) => {
                        if self.monitor.errors.insert("input output") {
                            eprintln!("wDeck input output: {message}");
                            self.inform("输入控制暂不可用，正在恢复");
                        }
                        self.monitor
                            .input_failures
                            .retain(|at| at.elapsed() < Duration::from_secs(10));
                        self.monitor.input_failures.push_back(Instant::now());
                        ensure!(
                            self.monitor.input_failures.len() <= 6,
                            "input repeatedly unavailable"
                        );
                        self.monitor.input_failures.len() >= 3
                    }
                };
                if return_home {
                    self.go("home")?;
                } else if let Some((role, id, passive, _)) = self.waiting.clone() {
                    self.wait_for(role, &id, passive)?;
                } else if let Some(s) = self
                    .focus
                    .target
                    .clone()
                    .or_else(|| self.focus.current.clone())
                {
                    if self.activity.closing_parent(&s.base) {
                        self.recover_scene(s)?;
                    } else {
                        self.request_focus(s)?;
                    }
                } else {
                    self.go("home")?;
                }
            }
            InputEvent::Observed { .. } if !self.layout_observation_allowed() => {
                self.stop_layout_observation()?;
            }
            InputEvent::DeviceAdded(_)
            | InputEvent::DeviceRemoved { .. }
            | InputEvent::ObservationLost(_)
            | InputEvent::Observed { .. } => {
                if let InputEvent::DeviceAdded(d) = &ev {
                    eprintln!(
                        "wDeck input attached ({} buttons, {} axes)",
                        d.buttons.len(),
                        d.axes.len()
                    );
                }
                let effect = self.layouts.event(&self.db, &ev)?;
                self.layout_result(effect)?;
            }
            _ => {}
        }
        Ok(())
    }
    pub(super) fn retire_client(&mut self, role: Role) {
        debug_assert!(role.is_builtin_app() && role != Role::Home);
        if role == Role::Files {
            self.forget_file_patch();
        }
        if role == Role::Import {
            self.withdraw_file_client(role);
        }
        self.cancel_launch_host(role);
        if matches!(role, Role::Import | Role::Files) {
            self.local_sources.retire(role);
            if let Some(epoch) = self.ui.epoch(role) {
                self.workers.retire_browser(role, epoch);
            }
        }
        self.network.forget_ui(role);
        self.last_scene.remove(&role);
        self.remove_after.remove(&role);
        if role == pages::SETTINGS {
            self.cancel_fan_preview();
        }
        self.pages.forget_client(role);
        self.ui.retire(role);
    }
    pub(super) fn release_unused_importer(&mut self) {
        // A dismissal may leave a copy in progress or the importer underneath
        // the switcher. Only a committed handoff can release its window.
        if self.ui.alive(Role::Import)
            && self.focus.confirmed
            && self
                .focus
                .base()
                .is_some_and(|base| base.role != Some(Role::Import))
            && !self.monitor.motion.closing(self.focus.epoch)
            && !self.imports.any_open()
        {
            self.retire_client(Role::Import);
        }
    }
    pub(super) fn activated(&mut self, s: Scene) -> Result<()> {
        self.file_base_changed(&s.base.task);
        self.patch_focus_changed()?;
        self.focus_guard.windows.committed(&s.base);
        self.remember_window(&s.base);
        if s.active_host().is_none() || s.base.role.is_some() {
            self.monitor.input_history.invalidate();
        }
        self.focus_guard.cancel();
        self.pause_committed(&s);
        self.ui.resources.focus(&s);
        let owner = s.owner();
        if owner.role == Some(Role::Shell) {
            self.commit_notice_paint();
        } else {
            self.notice_shelf_closed();
        }
        let generation = self.focus.epoch;
        if s.switcher().is_none() {
            self.focus_guard.windows.clear_switcher();
        }
        if s.base_exposed() && owner.role.is_none() {
            // A newly confirmed dialog can replace a previewable document
            // without another window event. Retire that image even in standby.
            let changed = self.ui.alive(Role::Switcher)
                && self
                    .tasks
                    .owned_window(&s.base.task)
                    .is_some_and(|w| w.window != s.base.window);
            self.tasks.select(&s.base.task, s.base.window);
            if changed {
                self.ui.emit(
                    Role::Switcher,
                    Event::ForgetPreview {
                        id: s.base.task.clone(),
                    },
                );
            }
        }
        self.schedule_preview(&s);
        if self.launch_focused(&s.base.task) {
            self.sync_home_runs();
        }
        if owner.role == Some(Role::Home)
            && self.managed
            && !self.ui.alive(Role::Bottom)
            && !wdeck_launcher::gamescope_x86()
            && std::path::Path::new("/usr/bin/armada-run-bottom").is_file()
        {
            self.start_bottom();
        }
        if owner.role.is_none() {
            self.present_scene(&s)?;
        }
        if !self.remove_after.is_empty() {
            for &role in Role::ALL {
                if self.remove_after.contains(&role) && s.base.role != Some(role) {
                    self.retire_client(role);
                }
            }
        }
        // Switching a shared host changes the binding, not the old draft.
        if let Some(role) = s.base.role {
            self.last_scene
                .insert(role, (s.active_host() == Some(role), s.base.task.clone()));
        }
        self.keyboard_focus(&s)?;
        self.update_performance()?;
        self.sync_hud_host()?;
        if let Some((epoch, close)) = self.control.close_after_focus.take() {
            if epoch == generation && self.focus.epoch == generation {
                self.send_close(close, true)?;
            }
        }
        if let Some((epoch, action, at)) = self.monitor.pending_shortcut.take() {
            if epoch == generation
                && !self.switching.blocks_commands()
                && self.focus.epoch == generation
                && at.elapsed() <= Duration::from_millis(700)
            {
                match action {
                    overlay::Pending::Shortcut(action) => self.shortcut(action)?,
                    overlay::Pending::Sidebar(press) => self.execute_sidebar(press)?,
                }
            }
        }
        self.refresh_volume_surface()?;
        if self.focus.valid(generation, Role::Home) {
            if let Some(id) = self.monitor.motion.take_restored_launch(generation) {
                if self.game_launch_active(&id, Instant::now()) {
                    self.wait_for_game(&id)?;
                } else if self.application_launch_active(&id) {
                    self.show_launch_card(&id, None);
                    self.find_launch()?;
                }
            }
        }
        // present_scene() is provisional. Only a committed input generation
        // may arm a chooser or dispatch the final return to Home.
        if self.focus.epoch == generation && self.focus.current.as_ref() == Some(&s) {
            self.launch_window_focused()?;
        }
        Ok(())
    }
    pub(super) fn present_scene(&mut self, s: &Scene) -> Result<()> {
        let owner = s.owner();
        let generation = self.focus.epoch;
        let retained = s.switcher().is_some()
            && self.focus.current.as_ref().and_then(Scene::switcher) == s.switcher();
        let same_sidebar = owner.role == Some(Role::Shell)
            && self
                .focus
                .current
                .as_ref()
                .is_some_and(|old| old.owner().role == Some(Role::Shell) && old.base == s.base);
        let promotion = self.take_promotion(generation);
        if promotion
            .as_ref()
            .is_some_and(|n| owner.role != Some(Role::Shell) || !self.promotion_valid(n))
        {
            return self.abort_frame();
        }
        // The warning reader is independent from banner promotion.
        let popup = self
            .pages
            .take_reader(generation)
            .filter(|_| owner.role == Some(Role::Shell) && !self.control.power_menu);
        // Both hosts receive the status before the first active sidebar frame.
        if owner.role == Some(Role::Shell) || self.status.play_minutes.is_some() {
            self.status();
        }
        for &role in Role::ALL {
            if self.ui.window(role).is_none() {
                continue;
            }
            let active = Some(role) == s.active_host() || role == Role::Bottom;
            let task = if Some(role) == s.base.role {
                s.base.task.clone()
            } else {
                self.last_scene
                    .get(&role)
                    .map(|p| p.1.clone())
                    .unwrap_or_else(|| role.task().into())
            };
            // A task switch revokes the old page, not the workflow selection step.
            if role == Role::Import
                && self
                    .last_scene
                    .get(&role)
                    .is_some_and(|(_, old)| *old != task)
            {
                self.pages.forget_client(role);
            }
            self.ui.emit(
                role,
                Event::Activation {
                    sidebar: role == Role::Switcher && s.sidebar_over_switcher(),
                    generation,
                    active,
                    visible: active
                        || Some(role) == s.base.role
                        || s.layer.as_ref().is_some_and(|layer| layer.host() == role),
                    task,
                },
            );
        }
        self.send_input(Input::BottomContacts {
            generation,
            sequence: generation.saturating_mul(1 << 24),
            count: 0,
            editor: None,
        })?;
        self.sync_hud_host()?;
        match owner.role {
            Some(Role::Home) => {
                self.present_home_page()?;
            }
            Some(role @ Role::App(_)) => self.present_management(role, &owner.task)?,
            Some(Role::Import) => {
                self.workflow.resume_gallery(&owner.task)?;
                self.refresh_import()?;
                self.replay(Role::Import);
            }
            Some(Role::Files) => {
                self.ui
                    .emit(Role::Files, Event::FileAction(FileActionEvent::Available));
                self.show_file_requests();
            }
            Some(Role::Shell) => {
                if let Some(n) = promotion {
                    self.open_shelf(Some(pages::Reader::Banner {
                        id: n.id.clone(),
                        generation: n.generation,
                    }))?;
                } else if popup.is_some() {
                    self.open_shelf(popup)?;
                } else {
                    self.emit_page(
                        Role::Shell,
                        Event::Tabs {
                            tab: self.pages.shelf,
                        },
                    );
                    if same_sidebar && self.pages.view(Role::Shell).is_some() {
                        self.render_page(Role::Shell)?;
                        // An unchanged document can be coalesced even though
                        // the new host has not seen this sidebar yet.
                        if self.ui.content(self.focus.page_host(Role::Shell)) == Some(0) {
                            self.replay(Role::Shell);
                        }
                    } else {
                        self.open_shelf(None)?;
                    }
                }
                // Deliver the destination while the banner is still painted.
                self.stage_sidebar_banner()?;
                if s.sidebar_over_switcher() {
                    self.cards();
                }
                if let Some((_, key)) =
                    self.control.power_confirm.take().filter(|(epoch, _)| {
                        *epoch == generation && s.base.role == Some(Role::Home)
                    })
                {
                    self.open(Role::Shell, Route::Power)?;
                    self.push(Role::Shell, pages::View::Confirm(key))?;
                } else if std::mem::take(&mut self.control.power_menu) {
                    self.open(Role::Shell, Route::Power)?;
                }
            }
            Some(Role::Switcher) => {
                self.cards();
                self.animate_switcher(s, retained)?;
            }
            _ => {}
        }
        Ok(())
    }
    fn start_bottom(&mut self) {
        if self.control.bottom_disabled || !wdeck_device::has_bottom_panel() {
            return;
        }
        if self
            .ui
            .start(&self.paths.bin, Role::Bottom, &self.theme, &self.status)
            .is_err()
        {
            self.control.bottom_disabled = true;
            eprintln!("wDeck: secondary screen unavailable");
        }
    }
    pub(super) fn lost(&mut self, role: Role, epoch: u64) -> Result<()> {
        if !self.ui.lost(role, epoch) {
            return Ok(());
        }
        if role == Role::Files {
            self.forget_file_patch();
        }
        self.cancel_launch_host(role);
        if matches!(role, Role::Import | Role::Files) {
            self.local_sources.retire(role);
            self.workers.retire_browser(role, epoch);
        }
        if role == Role::Import {
            self.withdraw_file_client(role);
        }
        if role == Role::Home {
            self.forget_page_client(role)?;
            self.exchange_focus_to(None)?;
        } else if role == Role::Files {
            self.close_file_provider()?;
        }
        let failed_frame = self
            .monitor
            .frame
            .as_ref()
            .is_some_and(|plan| plan.host == role);
        let intended = self.intended_scene().cloned();
        let owns_input = intended.as_ref().and_then(Scene::active_host) == Some(role);
        if (role == Role::Shell && self.control.keyboard.holds_surface()) || owns_input {
            self.reset_keyboard(false);
        }
        self.network.forget_ui(role);
        // A nested sidebar belongs to the switcher process, even though its
        // page and pairing credentials are keyed by the logical Shell role.
        let page = if intended.as_ref().is_some_and(Scene::sidebar_over_switcher) {
            match role {
                Role::Switcher => Some(Role::Shell),
                Role::Shell => None,
                _ => Some(role),
            }
        } else {
            Some(role)
        };
        if let Some(page) = page {
            if page == pages::LAYOUTS {
                self.stop_layout_observation()?;
            }
            self.revoke_device_view(page);
        }
        eprintln!("wDeck: lost {role:?} UI");
        self.last_scene.remove(&role);
        if role == Role::Import {
            self.imports.disconnected();
            self.workflow.dismiss_all_pickers();
            self.pages.forget_client(role);
        }
        if role == Role::Home {
            self.monitor.motion.clear_anchors();
        } else if role == Role::Files {
            self.retire_files_preview();
            self.monitor.motion.forget_anchor("files");
        }
        if role == Role::Bottom {
            self.control.bottom_lit = false;
            self.bottom_keyboard_disconnected()?;
            self.send_input(Input::SetBottomState(wdeck_input::BottomState::Suspended))?;
            self.start_bottom();
            if self.focus.confirmed {
                if let Some(scene) = self.focus.current.clone() {
                    self.request_focus(scene)?;
                }
            }
            return Ok(());
        }
        let waiting = self
            .waiting
            .as_ref()
            .filter(|p| p.0 == role)
            .map(|x| x.1.clone());
        let replace = intended
            .as_ref()
            .filter(|s| s.base.role == Some(role))
            .map(|s| s.base.task.clone());
        if self
            .focus
            .overlay
            .as_ref()
            .is_some_and(|l| l.host() == role)
        {
            self.focus.overlay = None;
        }
        // A disconnected base can own a keyboard rectangle on a different host.
        self.overlay_disconnected(role, epoch)?;
        if role.is_management() {
            self.lost_management(role)?;
            if failed_frame {
                return self.abort_frame();
            }
            if waiting.is_some() || replace.is_some() {
                self.inform("应用已退出");
                return self.resume_committed_source();
            }
            return Ok(());
        }
        if role.is_layer() {
            if role == Role::Shell {
                self.focus.forget_passive_shell();
                self.cancel_passive_volume_indicator();
            }
            if failed_frame {
                return self.abort_frame();
            }
            if waiting.is_some() || owns_input {
                self.resume()?;
            } else if role == Role::Shell {
                self.sync_overlays()?;
            }
        } else if failed_frame {
            self.abort_frame()?;
            if role == Role::Home && self.waiting.is_none() {
                self.ui
                    .start(&self.paths.bin, role, &self.theme, &self.status)?;
                self.library();
            }
        } else if let Some(task) = waiting.or(replace) {
            if role != Role::Home
                && intended
                    .as_ref()
                    .is_some_and(|s| s.switcher().is_some() && s.base.task == task)
            {
                self.base_closed(&task)?;
            } else {
                self.go(&task)?;
            }
        } else if role == Role::Home {
            self.ui
                .start(&self.paths.bin, role, &self.theme, &self.status)?;
            self.library();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wdeck_launcher::ProcessIdentity;

    #[test]
    #[ignore = "requires isolated X11 and built Home"]
    fn frame_actor_home_tap_resumes_only_from_the_home_root() -> Result<()> {
        ensure!(enabled("WD_ISOLATED"), "isolated checks only");
        let temp = tempfile::tempdir()?;
        let (tx, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(pages::fixture_paths(temp.path())?, false, tx, updates)?;
        core.theme.reduced = true;
        let tap = |generation| InputEvent::Home {
            generation,
            action: HomeAction::ShowHome,
        };
        pages::present_actor(&mut core, Role::Home)?;
        let initial = core.focus.epoch;
        core.input(tap(initial))?;
        assert!(core.focus.valid(initial, Role::Home));

        core.open(Role::Home, Route::Layouts)?;
        let task = pages::present_actor(&mut core, pages::LAYOUTS)?;
        core.input(tap(core.focus.epoch))?;
        pages::present_actor(&mut core, Role::Home)?;
        let home = core.focus.epoch;
        core.input(tap(initial))?;
        core.shortcut(Shortcut::Home)?;
        core.mapped_action(wdeck_input::SystemAction::Home)?;
        assert!(core.focus.valid(home, Role::Home));

        core.open(Role::Home, Route::Power)?;
        core.input(tap(home))?;
        assert_eq!(core.pages.view(Role::Home), Some(pages::View::Power));
        core.back(Role::Home)?;
        assert!(core.show_launch_card(&task, None));
        core.input(tap(home))?;
        assert!(core.waiting_launch().is_none());
        assert!(core.focus.valid(home, Role::Home));

        // A passive banner does not own the press. Skip expired history
        // entries and resume the original application, even with taps only.
        core.focus.history.push_front("gone".into());
        core.focus.banner(17, true).unwrap();
        core.focus
            .ack_banner(core.focus.compositor, Role::Home.app_id())
            .unwrap();
        core.control.double_home = false;
        core.input(tap(home))?;
        let resumed = pages::present_actor(&mut core, pages::LAYOUTS).context("resume Layouts")?;
        assert_eq!(resumed, task);
        core.input(tap(home))?;
        assert!(core.focus.valid(core.focus.epoch, pages::LAYOUTS));
        Ok(())
    }

    #[test]
    fn output_authority_uses_the_input_epoch_even_after_passive_compositor_work() {
        use wdeck_layouts::BuiltinLayout;
        let mut focus = Focus::default();
        let mut monitor = Monitoring::default();
        let layouts = wdeck_layouts::Layouts::new(false).with_native(true);
        let task = uuid::Uuid::new_v4().to_string();
        let db = rusqlite::Connection::open_in_memory().unwrap();
        wdeck_layouts::install_schema(&db).unwrap();
        db.execute(
            "INSERT INTO wdeck_layout_choices(owner,native) VALUES(?1,1)",
            [&task],
        )
        .unwrap();
        let scene = Scene {
            base: Target {
                task: task.clone(),
                role: None,
                window: 42,
                app_id: 123,
            },
            layer: None,
        };
        // An unreadable preset suspends output. The next request must not
        // be rejected because the input worker advanced to a display sequence.
        let mut previous_dispatch = None;
        for layout in [
            Some(layouts.runtime(&db, Some(&task), None).unwrap()),
            None,
            Some(
                layouts
                    .runtime(&db, Some(&task), Some(BuiltinLayout::Xbox))
                    .unwrap(),
            ),
            Some(
                layouts
                    .runtime(&db, Some(&task), Some(BuiltinLayout::Desktop))
                    .unwrap(),
            ),
        ] {
            let epoch = focus.request(scene.clone());
            focus.commands();
            let compositor = focus.compositor;
            assert_ne!(epoch, compositor);
            assert!(focus.ack_window(compositor - 1, 42).is_none());
            let output = focus.ack_window(compositor, 42).unwrap();
            if let Some(layout) = layout {
                let expected = layout
                    .preset
                    .mode
                    .private_gamepad()
                    .then_some(layout.source);
                let command = output.confirm(&mut monitor, Some(&task), layout);
                assert!(matches!(command, Input::ConfirmFocus {
                    generation, target: ReceiverTarget::Game { window: 42 }, ..
                } if generation == epoch));
                assert_eq!(monitor.route.source(epoch), expected);
                assert_eq!(monitor.route.source(compositor), None);
            } else {
                assert!(matches!(
                    output.suspend(&mut monitor),
                    Input::SuspendFocus {generation} if generation == epoch
                ));
                assert_eq!(monitor.route.epoch(), None);
            }
            if let Some(stale) = previous_dispatch.take() {
                assert!(!monitor
                    .route
                    .receipt(stale, wdeck_input::PadState::Forwarding));
            }
            assert!(!monitor.route.forwarding());
            assert!(focus.game_target(epoch).is_none());
            assert!(focus.output_ready(compositor).is_none());
            assert_eq!(focus.output_ready(epoch), Some(compositor));
            assert!(focus.game_target(epoch).is_none());
            focus.commit(compositor).unwrap();
            assert_eq!(focus.game_target(epoch), Some(&scene.base));
            if monitor.route.source(epoch).is_some() {
                let request = monitor.route.change(Some(uuid::Uuid::new_v4())).unwrap();
                assert!(monitor
                    .route
                    .receipt(request, wdeck_input::PadState::Forwarding));
                previous_dispatch = Some(request);
            }
            focus.banner(78, true).unwrap();
            assert_eq!(focus.ack_banner(focus.compositor, 42), Some(true));
            assert_eq!(focus.epoch, epoch);
            assert_eq!(monitor.route.forwarding(), previous_dispatch.is_some());
            assert_eq!(focus.game_target(epoch), Some(&scene.base));
        }
    }

    #[test]
    fn seat_timeout_is_kept_for_startup_but_paused_after_authorization_was_lost() {
        let mut seat = SeatEvidence::new(true);
        assert!(!seat.active());
        assert!(seat.power_seat().is_none());
        assert!(SeatEvidence::new(false)
            .power_seat()
            .unwrap()
            .still_active());
        assert!(seat.checks_focus_timeout() && seat.checks_control_timeout());
        let mut monitor = Monitoring {
            seat,
            controller_notified: true,
            controller_missing: Some(Instant::now() - Duration::from_secs(16)),
            home_focused: true,
            ..Default::default()
        };
        monitor.seat.ever_active = true;
        assert_eq!(
            monitor.control_timeout(true, false, Instant::now()),
            (None, false)
        );
        assert!(monitor.controller_missing.is_none() && !monitor.controller_notified);
        seat = monitor.seat;
        assert!(!seat.active());
        assert!(!seat.checks_focus_timeout());
        assert!(SeatEvidence::new(false).checks_focus_timeout());
    }

    #[test]
    fn recovering_application_and_ui_bases_never_grants_focus_through_the_cards() {
        let mut scene = Scene {
            base: Target {
                task: "game".into(),
                role: None,
                window: 21,
                app_id: 45,
            },
            layer: Some(Layer::new(Role::Switcher, 77, false)),
        };
        for sidebar in [false, true] {
            scene = scene.with_sidebar(sidebar).unwrap();
            for base in [
                scene.base.clone(),
                Target {
                    window: 34,
                    ..scene.base.clone()
                },
                Target::ui(Role::Home, 55, "home".into()),
            ] {
                let recovered = recovered_scene(&scene, base.clone(), Some(77)).unwrap();
                assert_eq!(recovered.owner(), scene.owner());
                assert_eq!(recovered.active_host(), Some(Role::Switcher));
                assert_eq!(recovered.base, base);
                assert!(recovered_scene(&scene, base.clone(), Some(78)).is_none());
                assert!(recovered_scene(&scene, base, None).is_none());
            }
            scene.base = Target::ui(Role::Files, 22, "files".into());
        }
    }

    #[test]
    fn repeated_menu_focus_suspends_once_and_cannot_commit_a_stale_handoff() {
        let scene = Scene {
            base: Target {
                task: "game".into(),
                role: None,
                window: 50,
                app_id: 100,
            },
            layer: None,
        };
        let mut focus = Focus::default();
        focus.current = Some(scene.clone());
        focus.confirmed = true;
        focus.history.push_back("game".into());
        let old_epoch = focus.request(scene.clone());
        focus.commands();
        let old_compositor = focus.compositor;
        focus.ack_window(old_compositor, scene.base.window).unwrap();
        focus.output_ready(old_epoch).unwrap();
        let mut guard = FocusGuard::default();
        let menu = tasks::WindowIdentity {
            window: 51,
            pid: 10,
            start_time: Some(20),
        };
        assert!(matches!(
            guard.suspend(&mut focus, scene.clone(), menu),
            Some(Input::SuspendFocus { .. })
        ));
        let epoch = focus.epoch;
        for _ in 0..100 {
            assert!(guard.suspend(&mut focus, scene.clone(), menu).is_none());
        }
        assert_eq!(focus.epoch, epoch);
        assert_ne!(focus.compositor, old_compositor);
        assert!(guard.menu_active(epoch));
        assert!(focus.active().is_none());
        assert!(focus.commit(old_compositor).is_none());
        assert_eq!(focus.current, Some(scene));
        assert_eq!(focus.history.iter().collect::<Vec<_>>(), vec!["game"]);
        guard.cancel();
        assert!(!guard.menu_active(epoch));
    }

    #[test]
    fn explicit_activation_only_targets_an_ordinary_sibling_of_the_current_desktop_client() {
        let mut tasks = Tasks::default();
        let mut main = tasks::tests::window();
        main.app_id = 42;
        let task = "app:fixture";
        let owner = ProcessIdentity {
            pid: main.pid,
            start_ticks: main.start_time.unwrap(),
        };
        tasks.groups.insert(task.into(), vec![owner]);
        let mut sibling = main.clone();
        sibling.window += 1;
        let mut focus = focus::Focus::default();
        focus.compositor = 8;
        focus.epoch = 3;
        focus.confirmed = true;
        focus.current = Some(Scene {
            base: Target {
                task: task.into(),
                role: None,
                window: main.window,
                app_id: main.app_id,
            },
            layer: None,
        });
        let activation = platform::Activation {
            generation: 8,
            base: main.window,
            app_id: main.app_id,
            window: sibling.window,
        };
        let guard = FocusGuard::default();
        let request = |f: &focus::Focus, t: &Tasks| {
            requested_sibling(f, &guard, t, activation).map(|w| w.window)
        };
        tasks.windows = vec![main.clone(), sibling.clone()];
        tasks.select(task, main.window);
        assert_eq!(tasks.owned_window(task).unwrap().window, main.window);
        assert_eq!(request(&focus, &tasks), Some(sibling.window));
        for invalid in [
            platform::Activation {
                window: main.window,
                ..activation
            },
            platform::Activation {
                generation: 7,
                ..activation
            },
            platform::Activation {
                base: sibling.window,
                ..activation
            },
            platform::Activation {
                app_id: 77,
                ..activation
            },
        ] {
            assert!(requested_sibling(&focus, &guard, &tasks, invalid).is_none());
        }
        tasks.windows[1].mapped = false;
        assert!(request(&focus, &tasks).is_none());
        tasks.windows.pop();
        assert!(request(&focus, &tasks).is_none());
        tasks.windows.push(sibling.clone());
        assert_eq!(request(&focus, &tasks), Some(sibling.window));
        for change in 0..10 {
            let mut invalid = sibling.clone();
            match change {
                0 => invalid.pid_verified = false,
                1 => invalid.start_time = Some(50),
                2 => invalid.app_id += 1,
                3 => invalid.override_redirect = true,
                4 => invalid.kind = platform::WindowKind::Menu,
                5 => invalid.kind = platform::WindowKind::Tooltip,
                6 => invalid.modal = true,
                7 => invalid.transient_for = Some(main.window + 99),
                8 => invalid.overlay = true,
                _ => invalid.supports_delete = false,
            }
            tasks.windows[1] = invalid;
            assert!(request(&focus, &tasks).is_none(), "change {change}");
        }
        tasks.windows[1] = sibling.clone();
        let other = ProcessIdentity {
            pid: owner.pid + 1,
            ..owner
        };
        tasks.windows[1].pid = other.pid;
        tasks.groups.insert("background".into(), vec![other]);
        tasks.windows[1].transient_for = Some(main.window);
        assert!(request(&focus, &tasks).is_none());
        tasks.groups.remove("background");
        tasks.groups.get_mut(task).unwrap().push(other);
        assert_eq!(request(&focus, &tasks), Some(sibling.window));
        tasks.windows[1].app_id = 0;
        assert_eq!(request(&focus, &tasks), Some(sibling.window));
        tasks.windows[1].app_id = main.app_id + 1;
        assert!(request(&focus, &tasks).is_none());
        tasks.windows[1].app_id = main.app_id;
        tasks.windows[1].kind = platform::WindowKind::Menu;
        assert!(request(&focus, &tasks).is_none());
        tasks.windows[1].kind = platform::WindowKind::Dialog;
        tasks.windows.push(WindowInfo {
            window: sibling.window + 1,
            ..tasks.windows[1].clone()
        });
        assert!(request(&focus, &tasks).is_none());
        tasks.windows.pop();
        tasks.windows[1].transient_for = None;
        assert!(request(&focus, &tasks).is_none());
        tasks.windows[1].kind = platform::WindowKind::Normal;
        assert!(request(&focus, &tasks).is_none());
        tasks.windows[1].pid = owner.pid;
        tasks.groups.insert("other".into(), vec![owner]);
        assert!(request(&focus, &tasks).is_none());
        tasks.groups.remove("other");
        for role in [Role::Shell, Role::Switcher] {
            focus.current.as_mut().unwrap().layer = Some(Layer::new(role, 19, false));
            assert!(request(&focus, &tasks).is_none());
        }
        focus.current.as_mut().unwrap().layer = None;
        focus.confirmed = false;
        assert!(request(&focus, &tasks).is_none());
    }

    #[test]
    fn a_suspended_menu_may_retarget_only_its_own_recovery_before_input_is_released_again() {
        let mut tasks = Tasks::default();
        let mut parent = tasks::tests::window();
        parent.app_id = 42;
        let mut sibling = parent.clone();
        sibling.window += 1;
        let mut menu = parent.clone();
        menu.window += 2;
        menu.kind = platform::WindowKind::Menu;
        menu.override_redirect = true;
        let owner = ProcessIdentity {
            pid: parent.pid,
            start_ticks: parent.start_time.unwrap(),
        };
        tasks.groups.insert("app:fixture".into(), vec![owner]);
        tasks.windows = vec![parent.clone(), sibling.clone(), menu.clone()];
        tasks.select("app:fixture", parent.window);
        let scene = Scene {
            base: tasks.target("app:fixture", |_| false).unwrap(),
            layer: None,
        };
        let mut focus = Focus::default();
        focus.compositor = 8;
        focus.current = Some(scene.clone());
        focus.confirmed = true;
        let request = platform::Activation {
            generation: focus.compositor,
            base: scene.base.window,
            app_id: parent.app_id,
            window: sibling.window,
        };
        let mut guard = FocusGuard::default();
        assert!(same_task_menu(&tasks, &scene, &menu));
        guard
            .suspend(&mut focus, scene, tasks::WindowIdentity::from(&menu))
            .unwrap();
        assert_ne!(focus.compositor, request.generation);
        let recover = |focus: &Focus, guard: &FocusGuard, tasks: &Tasks| {
            requested_sibling(focus, guard, tasks, request)
        };
        assert!(focus.active().is_none());
        assert_eq!(
            recover(&focus, &guard, &tasks).unwrap().window,
            request.window
        );
        tasks.windows[2].pid_verified = false;
        assert!(recover(&focus, &guard, &tasks).is_none());
        tasks.windows.pop();
        assert!(requested_sibling(
            &focus,
            &guard,
            &tasks,
            platform::Activation {
                generation: focus.compositor,
                ..request
            }
        )
        .is_none());
        let next = recover(&focus, &guard, &tasks).unwrap();
        assert_eq!(next.window, request.window);
        guard.cancel();
        assert!(recover(&focus, &guard, &tasks).is_none());
        focus.request(Scene {
            base: next,
            layer: None,
        });
        assert_eq!(focus.phase, Phase::Release);
        assert!(focus.active().is_none());
        assert!(focus.ack_window(request.generation, request.base).is_none());
    }

    #[test]
    #[ignore = "requires isolated X11 and built Home"]
    fn frame_actor_focus_changed_accepts_only_the_original_activation_before_recovery() -> Result<()>
    {
        ensure!(enabled("WD_ISOLATED"));
        let temp = tempfile::tempdir()?;
        let (tx, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(pages::fixture_paths(temp.path())?, false, tx, updates)?;
        pages::present_actor(&mut core, Role::Home)?;
        core.managed = true;
        let home = core.focus.base().unwrap().clone();
        let process = core.ui.fixture_window(Role::Home, home.window);
        let home_window = WindowInfo {
            window: home.window,
            app_id: home.app_id,
            pid: process.pid,
            start_time: Some(process.start_ticks),
            ..tasks::tests::window()
        };
        let task = "app:fixture";
        let mut parent = tasks::tests::window();
        parent.app_id = 42;
        let child = WindowInfo {
            window: parent.window - 1,
            ..parent.clone()
        };
        let owner = ProcessIdentity {
            pid: parent.pid,
            start_ticks: parent.start_time.unwrap(),
        };
        for case in ["current", "gone", "old", "reused", "late", "seat"] {
            core.tasks.groups.insert(task.into(), vec![owner]);
            core.tasks.windows = vec![parent.clone(), child.clone(), home_window.clone()];
            core.tasks.select(task, parent.window);
            core.focus_guard.cancel();
            core.focus.epoch += 1;
            core.focus.compositor += 2;
            core.focus.phase = Phase::Idle;
            core.focus.confirmed = true;
            core.focus.target = None;
            let base = core.tasks.target(task, |_| false).unwrap();
            core.remember_window(&home);
            core.remember_window(&base);
            core.focus.current = Some(Scene { base, layer: None });
            let mut request = platform::Activation {
                generation: core.focus.compositor,
                base: parent.window,
                app_id: parent.app_id,
                window: child.window,
            };
            let loss = if case == "gone" {
                OutputLoss::TargetGone
            } else {
                OutputLoss::FocusChanged
            };
            core.input(InputEvent::OutputLost {
                generation: core.focus.epoch,
                reason: loss,
            })?;
            assert!(!core.focus.confirmed && core.focus.target.is_none());
            assert_ne!(core.focus.compositor, request.generation);
            match case {
                "old" => request.generation -= 1,
                "reused" => {
                    core.tasks.groups.get_mut(task).unwrap()[0].start_ticks += 1;
                    for w in &mut core.tasks.windows[..2] {
                        w.start_time = Some(owner.start_ticks + 1);
                    }
                }
                "late" => core.display(X::Windows(core.tasks.windows.clone()))?,
                "seat" => core.input(InputEvent::OutputLost {
                    generation: core.focus.epoch,
                    reason: OutputLoss::SeatUnavailable,
                })?,
                _ => {}
            }
            core.display(X::ActivationRequested {
                request,
                windows: core.tasks.windows.clone(),
            })?;
            let expected = match case {
                "current" => child.window,
                // Neither of the original identities survived the census.
                "reused" => home.window,
                _ => parent.window,
            };
            assert_eq!(
                core.focus.target.as_ref().unwrap().base.window,
                expected,
                "{case}"
            );
            assert!(core.focus.active().is_none());
            assert_eq!(core.focus.phase, Phase::Release);
        }
        Ok(())
    }

    #[test]
    fn native_menu_policy_requires_verified_same_task_and_never_authorizes_injection() {
        let (sender, _) = crossbeam_channel::unbounded();
        let ui = clients::Clients::new(sender);
        let mut tasks = Tasks::default();
        tasks.groups.insert(
            "game".into(),
            vec![ProcessIdentity {
                pid: 10,
                start_ticks: 20,
            }],
        );
        let scene = Scene {
            base: Target {
                task: "game".into(),
                role: None,
                window: 50,
                app_id: 100,
            },
            layer: None,
        };
        let mut menu = WindowInfo {
            window: 51,
            pid: 10,
            app_id: 100,
            class: String::new(),
            title: String::new(),
            transient_for: None,
            kind: platform::WindowKind::Menu,
            override_redirect: true,
            modal: false,
            mapped: true,
            supports_delete: false,
            start_time: Some(20),
            lifetime: 0,
            pid_verified: true,
            overlay: false,
        };
        assert!(same_task_menu(&tasks, &scene, &menu));
        let target = Target {
            window: menu.window,
            ..scene.base.clone()
        };
        assert!(!owns_target(&ui, &tasks, &target, &[menu.clone()]));
        menu.kind = platform::WindowKind::Unknown;
        menu.override_redirect = false;
        assert!(same_task_menu(&tasks, &scene, &menu));
        menu.kind = platform::WindowKind::Dialog;
        menu.modal = true;
        assert!(!same_task_menu(&tasks, &scene, &menu));
        assert!(owns_target(&ui, &tasks, &target, &[menu.clone()]));
        menu.kind = platform::WindowKind::Menu;
        menu.modal = false;
        for change in 0..4 {
            let mut unknown = menu.clone();
            match change {
                0 => unknown.pid_verified = false,
                1 => unknown.start_time = Some(21),
                2 => unknown.app_id = 200,
                _ => unknown.mapped = false,
            }
            assert!(!same_task_menu(&tasks, &scene, &unknown));
        }
        let mut layered = scene.clone();
        layered.layer = Some(Layer::new(Role::Shell, 60, false));
        assert!(!same_task_menu(&tasks, &layered, &menu));
        // Native menus/dialogs on a switch-only task need no injected input,
        // but still require the selected parent and child to share an attested
        // process. Merely announcing the parent's PID is insufficient.
        let mut parent = menu.clone();
        parent.window = scene.base.window;
        parent.kind = platform::WindowKind::Normal;
        tasks.windows = vec![parent.clone()];
        tasks.groups.clear();
        let foreign = Scene {
            base: Target {
                task: Tasks::foreign_id(&parent),
                ..scene.base.clone()
            },
            layer: None,
        };
        assert!(same_task_menu(&tasks, &foreign, &menu));
        menu.kind = platform::WindowKind::Dialog;
        menu.modal = true;
        assert!(same_task_menu(&tasks, &foreign, &menu));
        menu.pid_verified = false;
        assert!(!same_task_menu(&tasks, &foreign, &menu));
    }

    #[test]
    fn output_scene_rejects_a_missing_window_and_a_new_owner_of_the_same_xid() {
        let (sender, _receiver) = crossbeam_channel::unbounded();
        let ui = clients::Clients::new(sender);
        let mut tasks = Tasks::default();
        tasks.groups.insert(
            "game".into(),
            vec![ProcessIdentity {
                pid: 10,
                start_ticks: 20,
            }],
        );
        let scene = Scene {
            base: Target {
                task: "game".into(),
                role: None,
                window: 50,
                app_id: 100,
            },
            layer: None,
        };
        let original = WindowInfo {
            window: 50,
            pid: 10,
            app_id: 100,
            class: String::new(),
            title: "game".into(),
            transient_for: None,
            kind: platform::WindowKind::Normal,
            override_redirect: false,
            modal: false,
            mapped: true,
            supports_delete: true,
            start_time: Some(20),
            lifetime: 0,
            pid_verified: true,
            overlay: false,
        };
        assert!(owns_scene(
            &ui,
            &tasks,
            &scene,
            std::slice::from_ref(&original)
        ));
        assert!(!owns_scene(&ui, &tasks, &scene, &[]));
        let reused_xid = WindowInfo {
            start_time: Some(21),
            ..original.clone()
        };
        tasks.windows.push(original.clone());
        let verified = std::slice::from_ref(&reused_xid);
        assert!(!owns_scene(&ui, &tasks, &scene, verified));
        tasks.groups.get_mut("game").unwrap().push(ProcessIdentity {
            pid: 10,
            start_ticks: 21,
        });
        assert!(owns_scene(&ui, &tasks, &scene, verified));
        assert!(!same_output_owner(&tasks, 50, verified));
        assert!(same_output_owner(
            &tasks,
            50,
            std::slice::from_ref(&original)
        ));
        tasks.groups.insert(
            "other".into(),
            vec![ProcessIdentity {
                pid: 10,
                start_ticks: 20,
            }],
        );
        assert!(!owns_scene(&ui, &tasks, &scene, &[original]));
    }
}
