//! Transitions are acknowledged by the input thread, then the compositor,
//! then the output backend. Stale acks cannot complete a newer transition.
use std::{collections::VecDeque, time::Instant};
use wdeck_platform::{Command, LayerMode};
use wdeck_protocol::Role;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub task: String,
    pub role: Option<Role>,
    pub window: u32,
    pub app_id: u32,
}
impl Target {
    pub fn ui(role: Role, window: u32, task: String) -> Self {
        Self {
            task,
            role: Some(role),
            window,
            app_id: role.app_id(),
        }
    }
}
/// Only a verified compositor acknowledgement may prepare an input target.
/// The input worker has its own counter. Passive layers advance only the compositor.
#[derive(Debug)]
pub(super) struct OutputPreparation {
    pub target: Target,
    pub input_epoch: u64,
}
/// A scene has exactly one physical overlay host. The logical page receiver
/// may differ from that client only while its task cards remain underneath.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Surface {
    Passive,
    Keyboard,
    Sidebar,
    Switcher,
    SidebarOverSwitcher,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layer {
    pub window: u32,
    surface: Surface,
}
impl Layer {
    pub fn new(role: Role, window: u32, passive: bool) -> Self {
        let surface = match (role, passive) {
            (Role::Shell, true) => Surface::Passive,
            (Role::Shell, false) => Surface::Sidebar,
            (Role::Switcher, false) => Surface::Switcher,
            _ => unreachable!("invalid overlay host"),
        };
        Self { window, surface }
    }
    pub fn host(&self) -> Role {
        match self.surface {
            Surface::Passive | Surface::Keyboard | Surface::Sidebar => Role::Shell,
            Surface::Switcher | Surface::SidebarOverSwitcher => Role::Switcher,
        }
    }
    fn receiver(&self) -> Role {
        if self.nested() {
            Role::Shell
        } else {
            self.host()
        }
    }
    pub(super) fn passthrough(&self) -> bool {
        self.surface == Surface::Passive
    }
    pub fn passive(&self) -> bool {
        matches!(self.surface, Surface::Passive | Surface::Keyboard)
    }
    pub(super) fn keyboard(window: u32) -> Self {
        Self {
            window,
            surface: Surface::Keyboard,
        }
    }
    fn nested(&self) -> bool {
        self.surface == Surface::SidebarOverSwitcher
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scene {
    pub base: Target,
    pub layer: Option<Layer>,
}
impl Scene {
    /// A display-only layer does not cover the base for task activation.
    pub(super) fn base_exposed(&self) -> bool {
        self.layer.as_ref().is_none_or(Layer::passthrough)
    }
    fn interactive_layer(&self) -> Option<&Layer> {
        self.layer.as_ref().filter(|l| !l.passive())
    }
    pub fn owner(&self) -> Target {
        match self.interactive_layer() {
            Some(l) => Target::ui(l.receiver(), l.window, l.receiver().task().into()),
            None => self.base.clone(),
        }
    }
    pub fn sidebar_over_switcher(&self) -> bool {
        self.layer.as_ref().is_some_and(Layer::nested)
    }
    pub fn switcher(&self) -> Option<u32> {
        self.layer
            .as_ref()
            .filter(|l| l.host() == Role::Switcher)
            .map(|l| l.window)
    }
    pub fn keyboard_host(&self) -> Option<u32> {
        self.layer
            .as_ref()
            .filter(|l| l.surface == Surface::Keyboard)
            .map(|l| l.window)
    }
    pub fn sidebar_host(&self) -> Option<u32> {
        self.layer
            .as_ref()
            .filter(|l| l.surface == Surface::Sidebar)
            .map(|l| l.window)
    }
    #[cfg(test)]
    pub fn covers_same_home(&self, other: &Self) -> bool {
        self.base == other.base
            && self.base.role == Some(Role::Home)
            && ((self.sidebar_host().is_some() && other.active_host() == Some(Role::Home))
                || (other.sidebar_host().is_some() && self.active_host() == Some(Role::Home)))
    }
    pub fn return_to_keyboard(&self) -> Option<Self> {
        Some(Self {
            base: self.base.clone(),
            layer: Some(Layer::keyboard(self.sidebar_host()?)),
        })
    }
    pub fn with_sidebar(&self, show: bool) -> Option<Self> {
        let window = self.switcher()?;
        let surface = if show {
            Surface::SidebarOverSwitcher
        } else {
            Surface::Switcher
        };
        Some(Self {
            base: self.base.clone(),
            layer: Some(Layer { window, surface }),
        })
    }
    pub fn active_host(&self) -> Option<Role> {
        self.interactive_layer().map(Layer::host).or(self.base.role)
    }
    pub fn command(&self, generation: u64) -> Command {
        if let Some(layer) = &self.layer {
            Command::Layer {
                generation,
                window: layer.window,
                base: self.base.window,
                app_id: self.base.app_id,
                mode: match layer.surface {
                    Surface::Passive => LayerMode::Passthrough,
                    Surface::Keyboard => LayerMode::Keyboard,
                    _ => LayerMode::Active,
                },
            }
        } else {
            Command::Focus {
                generation,
                window: self.base.window,
                app_id: self.base.app_id,
            }
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Idle,
    Release,
    Restore,
    Thaw,
    Compositor,
    Output,
    Preparing,
    /// Render the candidate with its own page context, without granting input.
    Present,
    Frame,
    Verify,
}
#[derive(Default)]
pub struct Focus {
    pub epoch: u64,
    // A queued mute request has no page while the game owns the seat.
    // Its authority expires with the input generation instead.
    mapped_audio: Option<crate::audio::Scope>,
    pub current: Option<Scene>,
    pub target: Option<Scene>,
    pub phase: Phase,
    pub compositor: u64,
    input_started: Option<Instant>,
    confirmed_at: Option<Instant>,
    first_compositor: Option<u64>,
    passive_request: Option<(u64, Option<Layer>)>,
    pub overlay: Option<Layer>,
    pub history: VecDeque<String>,
    pub since: Option<Instant>,
    pub confirmed: bool,
}
impl Focus {
    pub fn active(&self) -> Option<Target> {
        if self.phase == Phase::Present {
            self.target.as_ref().map(Scene::owner)
        } else if self.confirmed {
            self.current.as_ref().map(Scene::owner)
        } else {
            None
        }
    }
    pub fn base(&self) -> Option<&Target> {
        if self.phase == Phase::Present {
            self.target.as_ref().map(|s| &s.base)
        } else {
            self.current.as_ref().map(|s| &s.base)
        }
    }
    pub fn nested_sidebar(&self) -> bool {
        if self.phase == Phase::Present {
            self.target
                .as_ref()
                .is_some_and(Scene::sidebar_over_switcher)
        } else {
            self.confirmed
                && self
                    .current
                    .as_ref()
                    .is_some_and(Scene::sidebar_over_switcher)
        }
    }
    /// Translate only after checking the authenticated transport identity and
    /// current generation. The standalone Shell cannot control a nested page.
    pub fn page_receiver(&self, generation: u64, client: Role) -> Option<Role> {
        if !self.confirmed || self.epoch != generation {
            return None;
        }
        let scene = self.current.as_ref()?;
        if scene.active_host() != Some(client) {
            return None;
        }
        // This also runs after each event. A receiver needs no owned task id.
        scene
            .interactive_layer()
            .map(Layer::receiver)
            .or(scene.base.role)
    }
    // Page updates follow the candidate after its Activation, including while
    // the compositor rechecks the output. They never grant action authority.
    pub(super) fn displayed_scene(&self) -> Option<&Scene> {
        match self.phase {
            Phase::Present | Phase::Frame | Phase::Output | Phase::Verify => self.target.as_ref(),
            _ if self.confirmed => self.current.as_ref(),
            _ => None,
        }
    }
    pub fn displayed_base(&self) -> Option<&Target> {
        self.displayed_scene().map(|scene| &scene.base)
    }
    pub fn displayed_page(&self) -> Option<Target> {
        self.displayed_scene().map(Scene::owner)
    }
    pub fn page_host(&self, role: Role) -> Role {
        if role == Role::Shell
            && self
                .displayed_scene()
                .is_some_and(Scene::sidebar_over_switcher)
        {
            Role::Switcher
        } else {
            role
        }
    }
    pub fn valid(&self, epoch: u64, role: Role) -> bool {
        self.epoch == epoch && self.active().is_some_and(|t| t.role == Some(role))
    }
    pub(super) fn unobstructed(&self) -> bool {
        self.confirmed
            && self.phase == Phase::Idle
            && self.passive_request.is_none()
            && self.overlay.is_none()
            && self.current.as_ref().is_some_and(|s| s.layer.is_none())
    }

    pub fn passive_shell_visible(&self) -> bool {
        self.confirmed
            && self.passive_request.is_none()
            && self.overlay.as_ref().is_some_and(|layer| {
                layer.host() == Role::Shell
                    && layer.passive()
                    && self.current.as_ref().and_then(|scene| scene.layer.as_ref()) == Some(layer)
            })
    }
    pub fn forget_passive_shell(&mut self) {
        self.passive_request = None;
        if self
            .overlay
            .as_ref()
            .is_some_and(|layer| layer.passive() && layer.host() == Role::Shell)
        {
            self.overlay = None;
        }
        if let Some(scene) = &mut self.current {
            if scene
                .layer
                .as_ref()
                .is_some_and(|layer| layer.passive() && layer.host() == Role::Shell)
            {
                scene.layer = None;
            }
        }
        // A lost display surface cannot be committed again. Keyboard returns
        // retain their own stricter validation in valid_keyboard_return.
        if let Some(next) = &mut self.target {
            if next.layer.as_ref().is_some_and(Layer::passthrough) {
                next.layer = None;
            }
        }
    }
    pub fn game_target(&self, generation: u64) -> Option<&Target> {
        let scene = self.current.as_ref()?;
        (self.confirmed
            && self.epoch == generation
            && scene.base.role.is_none()
            && !scene.base.task.starts_with("window:")
            && scene.layer.as_ref().is_none_or(|layer| layer.passive()))
        .then_some(&scene.base)
    }

    pub fn mapped_audio(&mut self) -> crate::audio::Scope {
        self.mapped_audio.get_or_insert_default().clone()
    }

    pub fn revoke_mapped_audio(&mut self) {
        if let Some(scope) = self.mapped_audio.take() {
            scope.revoke();
        }
    }

    pub fn retire_input(&mut self) {
        self.revoke_mapped_audio();
        self.epoch += 1;
        self.input_started = Some(Instant::now());
        self.confirmed_at = None;
        self.first_compositor = None;
        self.confirmed = false;
    }

    pub(super) fn suspend_for_menu(&mut self) {
        // A native menu suspends the game but keeps the current X shortcut
        // grab. A valid press must be newer than this suspension. No compositor
        // command is sent, so retire old acknowledgements independently.
        let source = self.first_compositor;
        self.retire_input();
        self.first_compositor = source;
        self.compositor += 2;
    }

    pub fn accepts_press(&self, at: Instant) -> bool {
        self.input_started.is_some_and(|start| at >= start)
    }
    /// Unlike a sidebar request, a screenshot cannot be queued while the
    /// first frame or compositor owner is still being verified.
    pub fn accepts_confirmed_press(&self, at: Instant) -> bool {
        self.confirmed && self.confirmed_at.is_some_and(|start| at >= start)
    }
    /// Passive layers advance the compositor without changing the input owner.
    pub(super) fn compositor_generations(&self) -> Option<std::ops::RangeInclusive<u64>> {
        self.first_compositor.map(|first| first..=self.compositor)
    }
    pub fn accepts_shortcut(&self, source: u64, at: Instant) -> bool {
        self.accepts_press(at)
            && self
                .compositor_generations()
                .is_some_and(|generations| generations.contains(&source))
    }

    pub fn request(&mut self, target: Scene) -> u64 {
        self.passive_request = None;
        self.retire_input();
        self.target = Some(target);
        self.since = Some(Instant::now());
        self.phase = Phase::Release;
        self.epoch
    }
    pub fn commands(&mut self) -> Vec<Command> {
        let Some(target) = &self.target else {
            return vec![];
        };
        let mut out = vec![];
        self.compositor += 2;
        self.first_compositor = Some(self.compositor);
        if let Some(old) = &self.overlay {
            if target
                .layer
                .as_ref()
                .is_none_or(|new| old.window != new.window)
            {
                out.push(Command::Layer {
                    generation: self.compositor - 1,
                    window: old.window,
                    base: target.base.window,
                    app_id: target.base.app_id,
                    mode: LayerMode::Hidden,
                });
            }
        }
        self.overlay = target.layer.clone();
        out.push(target.command(self.compositor));
        self.phase = Phase::Compositor;
        out
    }
    /// A banner must never release a held button or cancel a Home gesture.
    pub fn banner(&mut self, window: u32, show: bool) -> Option<Command> {
        self.passive_layer(
            window,
            if show {
                LayerMode::Passthrough
            } else {
                LayerMode::Hidden
            },
        )
    }
    pub fn passive_layer(&mut self, window: u32, mode: LayerMode) -> Option<Command> {
        debug_assert_ne!(mode, LayerMode::Active);
        let show = mode != LayerMode::Hidden;
        let scene = self.current.as_ref()?;
        if !self.confirmed
            || self.phase != Phase::Idle
            || scene.layer.as_ref().is_some_and(|l| !l.passive())
        {
            return None;
        }
        self.compositor += 1;
        let layer = show.then(|| match mode {
            LayerMode::Keyboard => Layer::keyboard(window),
            _ => Layer::new(Role::Shell, window, true),
        });
        self.passive_request = Some((self.compositor, layer.clone()));
        self.overlay = layer;
        Some(Command::Layer {
            generation: self.compositor,
            window,
            base: scene.base.window,
            app_id: scene.base.app_id,
            mode,
        })
    }
    pub fn ack_banner(&mut self, generation: u64, window: u32) -> Option<bool> {
        let s = self.current.as_mut()?;
        if !self.confirmed
            || !self
                .passive_request
                .as_ref()
                .is_some_and(|a| a.0 == generation)
            || s.base.window != window
        {
            return None;
        }
        s.layer = self.passive_request.take()?.1;
        Some(s.layer.is_some())
    }
    pub fn reject_banner(&mut self, generation: u64) -> Option<Option<Layer>> {
        if self.passive_request.as_ref().map(|(id, _)| *id) != Some(generation) {
            return None;
        }
        let (_, requested) = self.passive_request.take()?;
        let old = self.current.as_mut()?.layer.take();
        self.overlay = None;
        // A failed show may already have mapped the window. A failed hide may
        // have left the old passive layer behind. Try one cleanup at most.
        Some(requested.or(old))
    }
    pub fn ack_window(&mut self, generation: u64, window: u32) -> Option<OutputPreparation> {
        if generation != self.compositor || self.phase != Phase::Compositor {
            return None;
        }
        let owner = self.target.as_ref()?.owner();
        if window != owner.window {
            return None;
        }
        self.phase = Phase::Output;
        Some(OutputPreparation {
            target: owner,
            input_epoch: self.epoch,
        })
    }
    pub fn output_ready(&mut self, epoch: u64) -> Option<u64> {
        if epoch != self.epoch || self.phase != Phase::Output {
            return None;
        }
        self.phase = Phase::Verify;
        Some(self.compositor)
    }
    pub fn verifying(&self, generation: u64) -> bool {
        generation == self.compositor && self.phase == Phase::Verify
    }
    pub fn scene_to_validate(&self) -> Option<&Scene> {
        match self.phase {
            Phase::Preparing | Phase::Output | Phase::Present | Phase::Frame | Phase::Verify => {
                self.target.as_ref()
            }
            Phase::Idle if self.confirmed => self.current.as_ref(),
            _ => None,
        }
    }
    pub fn commit(&mut self, generation: u64) -> Option<Scene> {
        if !self.verifying(generation) {
            return None;
        }
        let scene = self.target.take()?;
        if scene.base.task != "home" && scene.base_exposed() {
            self.history.retain(|k| *k != scene.base.task);
            self.history.push_front(scene.base.task.clone());
            self.history.truncate(64);
        }
        self.current = Some(scene.clone());
        self.confirmed = true;
        self.confirmed_at = Some(Instant::now());
        self.phase = Phase::Idle;
        self.since = None;
        Some(scene)
    }
    pub fn last(&self, exists: impl Fn(&str) -> bool) -> String {
        let now = self.base().map(|t| t.task.as_str()).unwrap_or("home");
        self.history
            .iter()
            .find(|k| k.as_str() != now && exists(k))
            .cloned()
            .unwrap_or_else(|| "home".into())
    }
    pub fn forget(&mut self, task: &str) {
        self.history.retain(|s| s != task);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn scene(name: &str, w: u32) -> Scene {
        Scene {
            base: Target::ui(Role::Home, w, name.into()),
            layer: None,
        }
    }
    fn focus(f: &mut Focus, s: Scene) {
        let w = s.owner().window;
        let id = f.request(s);
        f.commands();
        assert!(f.ack_window(f.compositor, w).is_some());
        let compositor = f.output_ready(id).unwrap();
        assert!(f.commit(compositor).is_some());
    }
    #[test]
    fn system_bindings_require_the_current_game_and_retire_queued_mute_with_focus() {
        let mut f = Focus::default();
        let mut game = scene("game", 45);
        game.base.role = None;
        focus(&mut f, game.clone());
        let epoch = f.epoch;
        assert_eq!(f.game_target(epoch), Some(&game.base));
        assert_eq!(f.game_target(epoch - 1), None);
        let lease = f.mapped_audio();
        f.banner(50, true);
        f.ack_banner(f.compositor, 45);
        assert!(lease.live());
        assert_eq!(f.game_target(epoch), Some(&game.base));
        let mut shell = game.clone();
        shell.layer = Some(Layer::new(Role::Shell, 50, false));
        focus(&mut f, shell);
        assert!(!lease.live());
        assert_eq!(f.game_target(f.epoch), None);
        focus(&mut f, game.clone());
        assert!(f.mapped_audio().live());
        assert_eq!(f.game_target(epoch), None);
        game.base.task = "window:45".into();
        focus(&mut f, game);
        assert_eq!(f.game_target(f.epoch), None);
        focus(&mut f, scene("home", 1));
        assert_eq!(f.game_target(f.epoch), None);
        f.request(scene("next", 46));
        assert_eq!(f.game_target(f.epoch), None);
    }

    #[test]
    fn sidebar_returns_to_the_same_keyboard_in_one_compositor_transaction() {
        let mut f = Focus::default();
        let base = scene("home", 42);
        focus(&mut f, base.clone());
        f.passive_layer(50, LayerMode::Keyboard).unwrap();
        let original = f.compositor;
        assert_eq!(f.ack_banner(original, 42), Some(true));
        let first = f.current.clone().unwrap();
        assert_eq!(first.keyboard_host(), Some(50));
        let mut side = base.clone();
        side.layer = Some(Layer::new(Role::Shell, 50, false));
        assert!(first.covers_same_home(&side));
        assert!(side.covers_same_home(&base));
        assert!(!side.covers_same_home(&scene("home", 43)));
        focus(&mut f, side.clone());
        assert_eq!(f.active().unwrap().role, Some(Role::Shell));
        assert!(!f.passive_shell_visible());
        let next = side.return_to_keyboard().unwrap();
        assert_eq!(next, first);
        assert!(side.covers_same_home(&next));
        let generation = f.request(next);
        assert!(matches!(
            f.commands().as_slice(),
            [Command::Layer {
                window: 50,
                base: 42,
                mode: LayerMode::Keyboard,
                ..
            }]
        ));
        assert!(f.ack_window(original, 42).is_none());
        assert!(f.ack_window(f.compositor, 50).is_none());
        assert!(f.ack_window(f.compositor, 42).is_some());
        let token = f.output_ready(generation).unwrap();
        assert!(!f.passive_shell_visible());
        assert!(f.commit(token).is_some());
        assert!(f.passive_shell_visible());
        assert!(f.valid(generation, Role::Home));
        assert!(!f.valid(generation, Role::Shell));
        let mut switcher = base;
        switcher.layer = Some(Layer::new(Role::Switcher, 51, false));
        assert!(switcher
            .with_sidebar(true)
            .unwrap()
            .return_to_keyboard()
            .is_none());
    }
    #[test]
    fn screenshots_require_a_completed_hide_even_without_an_input_handoff() {
        let mut f = Focus::default();
        focus(&mut f, scene("home", 42));
        assert!(f.unobstructed());
        let epoch = f.epoch;
        for mode in [LayerMode::Passthrough, LayerMode::Keyboard] {
            f.passive_layer(50, mode).unwrap();
            assert!(!f.unobstructed());
            assert_eq!(f.ack_banner(f.compositor, 42), Some(true));
            assert!(!f.unobstructed());
            f.banner(50, false).unwrap();
            assert!(!f.unobstructed());
            assert_eq!(f.ack_banner(f.compositor, 42), Some(false));
            assert!(f.unobstructed());
            assert_eq!(f.epoch, epoch);
        }
    }

    #[test]
    fn keyboard_is_pointer_only_and_cannot_survive_a_task_switch() {
        let mut f = Focus::default();
        focus(&mut f, scene("home", 42));
        let epoch = f.epoch;
        assert!(matches!(
            f.passive_layer(50, LayerMode::Keyboard),
            Some(Command::Layer {
                mode: LayerMode::Keyboard,
                base: 42,
                ..
            })
        ));
        let token = f.compositor;
        assert_eq!(f.ack_banner(token, 50), None);
        assert_eq!(f.ack_banner(token, 42), Some(true));
        assert!(f.valid(epoch, Role::Home));
        assert!(!f.valid(epoch, Role::Shell));
        f.request(scene("files", 43));
        assert!(!f.passive_shell_visible());
        assert_eq!(f.ack_banner(token, 42), None);
    }

    #[test]
    fn shortcut_generation_includes_passive_updates_but_excludes_old_focus_plans() {
        let mut f = Focus::default();
        let target = Scene {
            base: Target::ui(Role::Home, 1, "home".into()),
            layer: None,
        };
        f.request(target.clone());
        f.commands();
        let original = f.compositor;
        let at = Instant::now();
        assert!(f.accepts_shortcut(original, at));
        f.compositor += 1;
        assert!(f.accepts_shortcut(original, at));
        f.suspend_for_menu();
        assert!(f.accepts_shortcut(original, Instant::now()));
        assert!(!f.accepts_shortcut(original, at - std::time::Duration::from_secs(1)));
        f.request(target);
        assert!(!f.accepts_shortcut(original, at));
        f.commands();
        assert!(!f.accepts_shortcut(original, Instant::now()));
        assert!(f.accepts_shortcut(f.compositor, Instant::now()));
    }

    #[test]
    fn toast_does_not_own_input_or_advance_epoch() {
        let mut f = Focus::default();
        focus(&mut f, scene("home", 42));
        let epoch = f.epoch;
        assert!(matches!(
            f.banner(50, true),
            Some(Command::Layer {
                mode: LayerMode::Passthrough,
                ..
            })
        ));
        let show = f.compositor;
        assert!(!f.passive_shell_visible());
        assert_eq!(f.ack_banner(show, 42), Some(true));
        assert!(f.passive_shell_visible());
        assert!(f.valid(epoch, Role::Home));
        f.banner(50, false);
        assert!(!f.passive_shell_visible());
        assert_eq!(f.ack_banner(show, 42), None);
        assert_eq!(f.ack_banner(f.compositor, 42), Some(false));
        assert!(f.valid(epoch, Role::Home));
        f.banner(50, true);
        let stale = f.compositor;
        f.request(scene("files", 43));
        assert!(f.ack_banner(stale, 42).is_none());
        assert_eq!(f.commands().len(), 2);
    }

    #[test]
    fn delayed_hide_cannot_remove_the_new_passive_owner() {
        let mut f = Focus::default();
        focus(&mut f, scene("home", 42));
        let epoch = f.epoch;
        f.banner(50, true).unwrap();
        assert_eq!(f.ack_banner(f.compositor, 42), Some(true));
        f.banner(50, false).unwrap();
        let late_hide = f.compositor;
        f.passive_layer(51, LayerMode::Keyboard).unwrap();
        assert_eq!(f.ack_banner(f.compositor, 42), Some(true));
        assert_eq!(f.ack_banner(late_hide, 42), None);
        assert_eq!(f.reject_banner(late_hide), None);
        assert_eq!(f.current.as_ref().unwrap().keyboard_host(), Some(51));
        assert!(f.valid(epoch, Role::Home));
    }

    #[test]
    fn sidebar_to_hud_verifies_the_game_without_hiding_the_shell() {
        for disconnected in [false, true] {
            let mut f = Focus::default();
            let mut game = scene("game", 45);
            game.base.role = None;
            game.layer = Some(Layer::new(Role::Shell, 50, false));
            focus(&mut f, game.clone());
            let sidebar = f.epoch;
            game.layer = Some(Layer::new(Role::Shell, 50, true));
            let epoch = f.request(game.clone());
            assert!(!f.valid(sidebar, Role::Shell));
            assert!(matches!(
                f.commands().as_slice(),
                [Command::Layer {
                    window: 50,
                    base: 45,
                    mode: LayerMode::Passthrough,
                    ..
                }]
            ));
            assert!(f.ack_window(f.compositor, 50).is_none());
            assert!(f.ack_window(f.compositor, 45).is_some());
            assert!(f.game_target(epoch).is_none());
            if disconnected {
                f.forget_passive_shell();
            }
            let generation = f.output_ready(epoch).unwrap();
            assert!(f.commit(generation - 1).is_none());
            assert!(f.commit(generation).is_some());
            assert_eq!(f.game_target(epoch), Some(&game.base));
            assert_eq!(f.passive_shell_visible(), !disconnected);
            assert_eq!(f.current.as_ref().unwrap().layer.is_none(), disconnected);
            focus(&mut f, scene("home", 42));
            assert_eq!(f.last(|_| true), "game");
        }
    }

    #[test]
    fn losing_a_passive_shell_keeps_the_input_owner_and_generation() {
        let mut f = Focus::default();
        focus(&mut f, scene("home", 42));
        let epoch = f.epoch;
        f.banner(50, true).unwrap();
        f.ack_banner(f.compositor, 42).unwrap();
        f.forget_passive_shell();
        assert!(!f.passive_shell_visible());
        assert!(f.current.as_ref().unwrap().layer.is_none());
        assert!(f.valid(epoch, Role::Home));
    }

    #[test]
    fn rejected_toast_releases_only_the_passive_layer() {
        let mut f = Focus::default();
        focus(&mut f, scene("home", 42));
        let epoch = f.epoch;
        f.banner(50, true).unwrap();
        assert_eq!(f.reject_banner(f.compositor - 1), None);
        let layer = f.reject_banner(f.compositor).unwrap().unwrap();
        assert_eq!(layer.window, 50);
        assert!(f.overlay.is_none());
        assert!(matches!(
            f.banner(layer.window, false),
            Some(Command::Layer {
                mode: LayerMode::Hidden,
                ..
            })
        ));
        assert_eq!(f.reject_banner(f.compositor), Some(None));
        assert!(f.valid(epoch, Role::Home));
    }
    #[test]
    fn replacing_a_game_under_the_switcher_keeps_the_same_host_and_history() {
        let mut f = Focus::default();
        let mut game = scene("game", 45);
        game.base.role = None;
        focus(&mut f, game.clone());
        game.layer = Some(Layer::new(Role::Switcher, 77, false));
        focus(&mut f, game.clone());
        let old = f.epoch;
        let home = Scene {
            base: scene("home", 21).base,
            layer: game.layer,
        };
        let epoch = f.request(home);
        assert!(matches!(
            f.commands().as_slice(),
            [Command::Layer {
                window: 77,
                base: 21,
                mode: LayerMode::Active,
                ..
            }]
        ));
        assert!(f.ack_window(f.compositor, 77).is_some());
        let compositor = f.output_ready(epoch).unwrap();
        f.commit(compositor).unwrap();
        assert!(!f.valid(old, Role::Switcher));
        assert!(f.valid(epoch, Role::Switcher));
        assert_eq!(f.base().unwrap().task, "home");
        assert_eq!(f.last(|_| true), "game");
    }

    #[test]
    fn sidebar_reuses_the_switcher_and_excludes_stale_or_foreign_commands() {
        let mut focus_state = Focus::default();
        let mut grid = scene("demo", 45);
        grid.base.role = None;
        grid.layer = Some(Layer::new(Role::Switcher, 77, false));
        focus(&mut focus_state, grid.clone());
        let before = focus_state.epoch;
        let history = focus_state.history.clone();
        let over = grid.with_sidebar(true).unwrap();
        assert_eq!(over.base, grid.base);
        assert_eq!(over.command(12), grid.command(12));
        assert_eq!(over.with_sidebar(false).as_ref(), Some(&grid));
        focus(&mut focus_state, over);
        let open = focus_state.epoch;
        assert_eq!(
            focus_state.page_receiver(open, Role::Switcher),
            Some(Role::Shell)
        );
        assert_eq!(focus_state.page_receiver(before, Role::Switcher), None);
        assert_eq!(focus_state.page_receiver(open, Role::Shell), None);
        assert_eq!(focus_state.page_host(Role::Shell), Role::Switcher);
        assert!(focus_state.game_target(open).is_none());
        focus(&mut focus_state, grid);
        assert_eq!(focus_state.page_receiver(open, Role::Switcher), None);
        assert_eq!(focus_state.page_host(Role::Shell), Role::Shell);
        assert_eq!(focus_state.history, history);
    }
    #[test]
    fn pending_page_refresh_does_not_authorize_a_candidate() {
        let mut f = Focus::default();
        focus(&mut f, scene("home", 1));
        let mut next = scene("import:next", 2);
        next.base.role = Some(Role::Import);
        f.request(next.clone());
        assert!(f.displayed_page().is_none());
        f.phase = Phase::Preparing;
        assert!(f.displayed_page().is_none());
        for phase in [Phase::Frame, Phase::Output, Phase::Verify] {
            f.phase = phase;
            assert_eq!(f.displayed_page(), Some(next.owner()));
            assert!(f.active().is_none());
            assert!(!f.valid(f.epoch, Role::Import));
            assert!(f.page_receiver(f.epoch, Role::Import).is_none());
            assert_eq!(f.base().unwrap().task, "home");
        }
        next.layer = Some(Layer::new(Role::Switcher, 77, false));
        f.request(next.with_sidebar(true).unwrap());
        for phase in [Phase::Frame, Phase::Output, Phase::Verify] {
            f.phase = phase;
            assert_eq!(f.page_host(Role::Shell), Role::Switcher);
            assert_eq!(f.displayed_page().unwrap().role, Some(Role::Shell));
            assert!(f.page_receiver(f.epoch, Role::Switcher).is_none());
            assert!(!f.valid(f.epoch, Role::Shell));
        }
    }

    #[test]
    fn stale_generation_and_history() {
        let mut f = Focus::default();
        focus(&mut f, scene("a", 20));
        let a = f.epoch;
        focus(&mut f, scene("b", 21));
        assert_eq!(f.last(|_| true), "a");
        focus(&mut f, scene("home", 1));
        assert_eq!(f.last(|_| true), "b");
        let mut s = scene("home", 1);
        s.layer = Some(Layer::new(Role::Shell, 91, false));
        focus(&mut f, s);
        assert!(!f.valid(a, Role::Home));
        assert!(f.valid(f.epoch, Role::Shell));
        assert_eq!(f.last(|_| true), "b");
        f.request(scene("a", 20));
        assert_eq!(f.commands().len(), 2);
        assert!(f.ack_window(a * 2, 20).is_none());
        assert!(f.commit(a).is_none());
    }

    #[test]
    fn invalidation_between_compositor_output_and_final_verification_retires_epoch() {
        let mut f = Focus::default();
        focus(&mut f, scene("home", 42));
        let old_epoch = f.request(scene("game", 43));
        f.commands();
        let old_generation = f.compositor;
        f.ack_window(old_generation, 43).unwrap();
        assert_eq!(f.scene_to_validate(), Some(&scene("game", 43)));
        let replacement_epoch = f.request(scene("game", 44));
        assert!(f.output_ready(old_epoch).is_none());
        assert!(f.commit(old_generation).is_none());
        f.commands();
        f.ack_window(f.compositor, 44).unwrap();
        assert!(f.commit(f.compositor).is_none());
        let verification = f.output_ready(replacement_epoch).unwrap();
        assert_eq!(f.scene_to_validate(), Some(&scene("game", 44)));
        f.request(scene("home", 42));
        assert!(f.commit(verification).is_none());
        assert!(!f.confirmed);
        assert_eq!(f.current, Some(scene("home", 42)));
    }
}
