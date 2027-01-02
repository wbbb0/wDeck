//! Session owns banner deadlines, press evidence and the one display host.
//! An overlay update never requests a new foreground or grants input.
use super::*;
use focus::{Phase, Scene};
use std::sync::Arc;
use wdeck_input::{
    Notice, SidebarBanner, SidebarPress, SidebarSource, SidebarTarget, SidebarTimeline,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Host {
    role: Role,
    epoch: u64,
}

fn overlay_role(scene: &Scene) -> Option<Role> {
    scene.layer.as_ref().map(focus::Layer::host)
}

// An inert rectangle can survive a sidebar covering exactly the same base.
// It never keeps an input grant alive or supplies an editor to a new task.
#[derive(Clone, Debug, Eq, PartialEq)]
struct EditorBounds {
    base: focus::Target,
    client: u64,
    generation: u64,
    token: u64,
    edge: KeyboardEdge,
}

impl EditorBounds {
    fn matches(
        &self,
        scene: &Scene,
        generation: u64,
        client: Option<u64>,
        window: Option<u32>,
    ) -> bool {
        self.generation == generation
            && self.base == scene.base
            && Some(self.client) == client
            && Some(self.base.window) == window
    }

    fn cover(&mut self, old: &focus::Target, next: &Scene, generation: u64) -> bool {
        if self.generation.checked_add(1) != Some(generation)
            || old != &self.base
            || next.base != self.base
            || !next.active_host().is_some_and(Role::is_layer)
        {
            return false;
        }
        self.generation = generation;
        true
    }
}

struct BadgeSurface {
    host: Host,
    generation: u64,
    view: BadgeView,
    ready: bool,
}

struct Banner {
    toast: Toast,
    notice: Arc<Notice>,
    presented: bool,
}

impl Banner {
    fn new(toast: Toast, now: Instant) -> Self {
        let notice = Arc::new(Notice {
            id: toast.id.clone(),
            generation: toast.generation,
            visible_until: now + Duration::from_secs(5),
        });
        Self {
            toast,
            notice,
            presented: false,
        }
    }

    fn present(&mut self, ticket: u64, now: Instant) -> NoticeBanner {
        NoticeBanner {
            toast: self.toast.clone(),
            ticket,
            enter: !std::mem::replace(&mut self.presented, true),
            remaining_ms: self
                .notice
                .visible_until
                .saturating_duration_since(now)
                .as_millis() as u32,
        }
    }
}

pub(super) enum Pending {
    Shortcut(platform::Shortcut),
    Sidebar(SidebarPress),
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Refresh {
    Hosts,
    Banner,
    Hud,
    Directions,
}

pub(super) struct Overlays {
    banner: Option<Banner>,
    history: SidebarTimeline,
    recorded: SidebarBanner,
    toast_host: Option<Host>,
    banner_ticket: u64,
    hud_host: Option<Host>,
    hud: Option<HudView>,
    badge: Option<RemoteBadge>,
    badge_surface: Option<BadgeSurface>,
    badge_ticket: u64,
    direction_host: Option<Host>,
    directions: Option<(u64, DirectionHint)>,
    editor: Option<EditorBounds>,
    rejected: Option<u64>,
    last_gesture: [u64; 2],
    pub(super) capture: scene::screenshot::Capture,
    #[cfg(test)]
    pub(super) received_screenshots: Vec<wdeck_input::ScreenshotPress>,
    promotion: Option<(u64, Arc<Notice>)>,
}

impl Overlays {
    pub(super) fn new(now: Instant) -> Self {
        let mut history = SidebarTimeline::default();
        history.record(now, SidebarBanner::None);
        Self {
            banner: None,
            history,
            recorded: SidebarBanner::None,
            toast_host: None,
            banner_ticket: 0,
            hud_host: None,
            hud: None,
            badge: None,
            badge_surface: None,
            badge_ticket: 0,
            direction_host: None,
            directions: None,
            editor: None,
            rejected: None,
            last_gesture: [0; 2],
            capture: scene::screenshot::Capture::default(),
            #[cfg(test)]
            received_screenshots: Vec::new(),
            promotion: None,
        }
    }

    pub(super) fn wants_shell(&self, epoch: u64) -> bool {
        self.needed() && self.rejected != Some(epoch)
    }

    pub(super) fn needed(&self) -> bool {
        self.banner.is_some()
            || self.hud.is_some()
            || self.badge.is_some()
            || self.directions.is_some()
    }

    pub(super) fn live(&self) -> Option<&Notice> {
        self.banner.as_ref().map(|b| b.notice.as_ref())
    }

    /// Picture delivery does not replace a message or rearm its hit target.
    /// Always update the retained copy, including while a host is detaching.
    fn refresh_picture(
        &mut self,
        toast: &Toast,
        now: Instant,
    ) -> Option<Option<(Host, NoticeBanner)>> {
        let banner = self.banner.as_mut()?;
        if banner.toast.id != toast.id
            || banner.toast.generation != toast.generation
            || banner.toast.title != toast.title
            || banner.toast.body != toast.body
        {
            return None;
        }
        if banner.toast.thumbnail == toast.thumbnail {
            return Some(None);
        }
        banner.toast.thumbnail.clone_from(&toast.thumbnail);
        Some(
            self.toast_host
                .map(|host| (host, banner.present(self.banner_ticket, now))),
        )
    }

    fn evidence(&self, visible: bool) -> SidebarBanner {
        match &self.banner {
            Some(b) if visible => SidebarBanner::Visible(b.notice.clone()),
            Some(_) => SidebarBanner::Unknown,
            None => SidebarBanner::None,
        }
    }

    fn claim(&mut self, press: &SidebarPress) -> bool {
        // The device worker numbers QuickAccess and mappings together. X
        // request serials form their own monotonically increasing sequence.
        self.claim_terminal(
            press.gesture,
            matches!(press.source, SidebarSource::XShortcut { .. }),
        )
    }

    pub(super) fn claim_terminal(&mut self, gesture: u64, shortcut: bool) -> bool {
        let slot = usize::from(shortcut);
        if gesture <= self.last_gesture[slot] {
            return false;
        }
        self.last_gesture[slot] = gesture;
        true
    }
}

impl Core {
    fn overlay_host(&self) -> Option<Host> {
        let scene = self.focus.displayed_scene().or_else(|| {
            self.focus
                .current
                .as_ref()
                .filter(|_| self.focus_guard.menu_active(self.focus.epoch))
        })?;
        let role = overlay_role(scene)?;
        let layer = scene.layer.as_ref()?;
        if self.ui.window(role) != Some(layer.window)
            || self.focus.confirmed && layer.passive() && !self.focus.passive_shell_visible()
        {
            return None;
        }
        Some(Host {
            role,
            epoch: self.ui.epoch(role)?,
        })
    }

    pub(super) fn overlay_role(&self) -> Option<Role> {
        self.overlay_host().map(|host| host.role)
    }

    // A completed sidebar slide leaves the HUD docked. Reuse its surface
    // only when returning to the same base through the same bound client.
    pub(super) fn retain_sidebar_hud(&self, next: &mut Scene) {
        let Some(old) = self.focus.current.as_ref() else {
            return;
        };
        if self.focus.confirmed
            && next.layer.is_none()
            && next.base == old.base
            && self.control.leaving.is_none()
            && self.overlay_host().is_some_and(|host| {
                self.overlays.hud_host == Some(host)
                    || self
                        .overlays
                        .badge_surface
                        .as_ref()
                        .is_some_and(|b| b.host == host)
            })
        {
            next.layer = old
                .sidebar_host()
                .map(|w| focus::Layer::new(Role::Shell, w, true));
        }
    }

    fn emit_host(&self, host: Host, event: Event) {
        if self.ui.epoch(host.role) == Some(host.epoch) {
            self.ui.emit(host.role, event);
        }
    }

    fn emit_banner(&self, host: Host, banner: Option<NoticeBanner>) -> Result<()> {
        if self.ui.epoch(host.role) != Some(host.epoch) {
            return Ok(());
        }
        // The switcher already owns input. Shell keeps the base keyboard
        // focus and receives only the pixels painted for this exact ticket.
        if host.role == Role::Shell {
            if let Some(window) = self.ui.window(host.role) {
                self.send_x(platform::Command::BannerInput {
                    window,
                    ticket: banner.as_ref().map_or(0, |b| b.ticket),
                })?;
            }
        }
        self.ui.emit(host.role, Event::Toast(banner));
        Ok(())
    }

    fn record_banner(&mut self) -> Result<()> {
        let banner = self.overlays.evidence(self.overlays.toast_host.is_some());
        if self.overlays.recorded != banner {
            let changed_at = Instant::now();
            self.overlays.history.record(changed_at, banner.clone());
            self.overlays.recorded = banner.clone();
            self.send_input(Input::RecordSidebarBanner { changed_at, banner })?;
        }
        Ok(())
    }

    pub(super) fn toast(&mut self, mut t: Toast) {
        let now = Instant::now();
        if !t.thumbnail.is_empty()
            && (!self.allows_notice_thumbnail()
                || self.theme.quiet
                || self.control.leaving.is_some()
                || !self.notices.active(&t.id, t.generation)
                || self.overlays.live().is_none_or(|n| n.visible_until <= now))
        {
            t.thumbnail.clear();
        }
        // In particular, a privacy revocation must get through even after a
        // new banner could no longer be opened on this surface.
        if let Some(update) = self.overlays.refresh_picture(&t, now) {
            if let Some((host, banner)) = update {
                self.emit_host(host, Event::Toast(Some(banner)));
            }
            return;
        }
        if self.control.leaving.is_some()
            || self.theme.quiet
            || self
                .focus
                .displayed_page()
                .is_some_and(|p| p.role == Some(Role::Shell))
            || !self.notices.active(&t.id, t.generation)
        {
            return;
        }
        // Keep the original deadline even if the same banner is republished.
        if let Some(old) = self
            .overlays
            .banner
            .as_mut()
            .filter(|b| b.notice.id == t.id && b.notice.generation == t.generation)
        {
            if old.toast == t {
                return;
            }
            old.toast = t;
        } else {
            self.overlays.rejected = None;
            self.overlays.banner = Some(Banner::new(t, Instant::now()));
        }
        if let Err(error) = self.sync_overlay_content(Refresh::Banner) {
            eprintln!("notification display: {error}");
        }
    }

    pub(super) fn hide_toast(&mut self) -> Result<()> {
        self.overlays.banner = None;
        self.sync_overlays()
    }

    pub(super) fn stage_sidebar_banner(&mut self) -> Result<()> {
        // Hide only the source drawing. If the candidate fails, the committed
        // surface can paint this same banner again, with its original deadline.
        if let Some(host) = self.overlays.toast_host.take() {
            self.emit_banner(host, None)?;
        }
        self.record_banner()
    }

    pub(super) fn observe_overlay_bounds(&self) -> bool {
        self.hud_enabled() || self.overlays.badge.is_some()
    }

    // The service owner supplies the lifetime. A visible connection panel
    // takes its place and must never borrow the badge's presentation proof.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn set_remote_badge(&mut self, badge: Option<RemoteBadge>) -> Result<()> {
        let old = self.overlays.badge;
        if old == badge {
            return Ok(());
        }
        self.overlays.badge = badge;
        if old.map(|b| b.service) != badge.map(|b| b.service) {
            if badge.is_some() {
                self.overlays.rejected = None;
            }
            if old.is_none() || badge.is_none() {
                self.status();
            }
        }
        if badge.is_none() && !self.hud_enabled() {
            self.overlays.editor = None;
        }
        self.sync_overlays()
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn remote_badge_ready(&self, service: u64) -> bool {
        self.control.leaving.is_none()
            && self.focus.confirmed
            && self.focus.phase == Phase::Idle
            && self.overlays.badge_surface.as_ref().is_some_and(|b| {
                b.ready
                    && b.view.badge.service == service
                    && b.generation == self.focus.epoch
                    && self.overlay_host() == Some(b.host)
            })
    }

    pub(super) fn badge_presented(
        &mut self,
        role: Role,
        epoch: u64,
        service: u64,
        ticket: u64,
        visible: bool,
    ) {
        let host = Host { role, epoch };
        if self.overlay_host() != Some(host) {
            return;
        }
        let Some(b) = &mut self.overlays.badge_surface else {
            return;
        };
        if b.host != host
            || b.generation != self.focus.epoch
            || b.view.badge.service != service
            || b.view.ticket != ticket
        {
            return;
        }
        // A withdrawn presentation cannot later be restored by a delayed
        // duplicate proof. Reissue once, without retrying a failed fence.
        let withdrawn = b.ready && !visible;
        b.ready = visible;
        if withdrawn {
            self.overlays.badge_ticket = self.overlays.badge_ticket.wrapping_add(1).max(1);
            b.view.ticket = self.overlays.badge_ticket;
            let view = b.view;
            self.emit_host(host, Event::RemoteBadge(Some(view)));
        }
    }

    fn sync_badge(&mut self, host: Option<Host>, switching: bool) {
        let old = self.overlays.badge_surface.take();
        let next = if switching {
            old.as_ref()
                .map(|b| (b.host, b.generation, b.view.keyboard))
        } else {
            host.map(|h| (h, self.focus.epoch, self.hud_keyboard()))
        }
        .zip(self.overlays.badge);
        if let Some(b) = &old {
            if next.is_none_or(|((h, _, _), _)| h != b.host) {
                self.emit_host(b.host, Event::RemoteBadge(None));
            }
        }
        let Some(((host, generation, keyboard), badge)) = next else {
            return;
        };
        let prior = old.filter(|b| {
            b.host == host && b.generation == generation && b.view.badge.service == badge.service
        });
        if prior.is_none() {
            self.overlays.badge_ticket = self.overlays.badge_ticket.wrapping_add(1).max(1);
        }
        let view = BadgeView {
            badge,
            keyboard,
            ticket: self.overlays.badge_ticket,
        };
        if prior.as_ref().is_none_or(|b| b.view != view) {
            self.emit_host(host, Event::RemoteBadge(Some(view)));
        }
        self.overlays.badge_surface = Some(BadgeSurface {
            host,
            generation,
            view,
            ready: prior.is_some_and(|b| b.ready),
        });
    }

    // Called only after the authenticated Editor / ManagementEditor checks.
    // A change of edge must move an otherwise static HUD without a sample tick.
    pub(super) fn editor_bounds(
        &mut self,
        role: Role,
        token: u64,
        edge: Option<KeyboardEdge>,
    ) -> Result<()> {
        if !self.observe_overlay_bounds() || !role.is_builtin_app() {
            return Ok(());
        }
        let Some(base) = self
            .focus
            .displayed_base()
            .filter(|base| base.role == Some(role) && self.ui.window(role) == Some(base.window))
        else {
            return Ok(());
        };
        let Some(client) = self.ui.epoch(role) else {
            return Ok(());
        };
        let next = edge.filter(|_| token != 0).map(|edge| EditorBounds {
            base: base.clone(),
            client,
            generation: self.focus.epoch,
            token,
            edge,
        });
        if self.overlays.editor != next {
            self.overlays.editor = next;
            self.sync_hud_host()?;
        }
        Ok(())
    }

    pub(super) fn release_editor_bounds(&mut self, role: Role, token: u64) -> Result<()> {
        if self
            .overlays
            .editor
            .as_ref()
            .is_some_and(|e| e.token == token && e.base.role == Some(role))
            && self.hud_keyboard().is_some()
        {
            self.editor_bounds(role, token, None)?;
        }
        Ok(())
    }

    pub(super) fn hud_keyboard(&self) -> Option<KeyboardEdge> {
        let editor = self.overlays.editor.as_ref()?;
        let role = editor.base.role?;
        editor
            .matches(
                self.focus.displayed_scene()?,
                self.focus.epoch,
                self.ui.epoch(role),
                self.ui.window(role),
            )
            .then_some(editor.edge)
    }

    fn holding_overlay_source(&self) -> bool {
        !self.focus.confirmed && self.focus.displayed_scene().is_none()
    }

    pub(super) fn sync_hud_host(&mut self) -> Result<()> {
        if let (Some(editor), Some(current), Some(scene)) = (
            &mut self.overlays.editor,
            self.focus.current.as_ref(),
            self.focus.displayed_scene(),
        ) {
            editor.cover(&current.base, scene, self.focus.epoch);
        }
        let mut next = self.hud_view();
        match &mut next {
            // A sample can arrive between input retirement and presentation.
            // Keep the old host's painted bounds only until its handoff.
            Some(view) if self.holding_overlay_source() && self.overlays.editor.is_some() => {
                view.keyboard = self.overlays.hud.as_ref().and_then(|old| old.keyboard);
            }
            _ if self.observe_overlay_bounds()
                && (self.holding_overlay_source() || self.hud_keyboard().is_some()) => {}
            _ => self.overlays.editor = None,
        }
        let changed = self.overlays.hud != next;
        self.overlays.hud = next;
        self.sync_overlay_content(if changed {
            Refresh::Hud
        } else {
            Refresh::Hosts
        })
    }

    pub(super) fn set_direction_hint(&mut self, hint: Option<DirectionHint>) -> Result<()> {
        if self.overlays.directions.is_none() {
            if hint.is_none() {
                return Ok(());
            }
            // A new press can try a previously unavailable host once.
            self.overlays.rejected = None;
        }
        self.overlays.directions = hint.map(|hint| (self.focus.epoch, hint));
        self.sync_overlay_content(Refresh::Directions)
    }

    pub(super) fn sync_overlays(&mut self) -> Result<()> {
        self.sync_overlay_content(Refresh::Hosts)
    }

    fn sync_overlay_content(&mut self, refresh: Refresh) -> Result<()> {
        if self.overlays.live().is_some_and(|n| {
            self.theme.quiet
                || n.visible_until <= Instant::now()
                || !self.notices.active(&n.id, n.generation)
        }) {
            self.overlays.banner = None;
        }
        // Before the candidate is presented the committed source still owns
        // its surface. Do not route an asynchronous sample to an unbound host.
        let switching = self.holding_overlay_source();
        let host = self.overlay_host();
        // Unlike a banner or HUD, a gesture never transfers to another
        // foreground, even if the same Shell window survives the handoff.
        if self.overlays.directions.as_ref().is_some_and(|(epoch, _)| {
            *epoch != self.focus.epoch
                || !self.focus.confirmed
                || !self
                    .focus
                    .current
                    .as_ref()
                    .is_some_and(|scene| scene.layer.as_ref().is_none_or(focus::Layer::passthrough))
        }) {
            self.overlays.directions = None;
        }
        let sidebar = self
            .focus
            .displayed_scene()
            .is_some_and(|s| s.sidebar_host().is_some() || s.sidebar_over_switcher());
        if sidebar && self.focus.confirmed {
            self.overlays.banner = None;
        }
        let next_toast = if switching {
            self.overlays.toast_host
        } else {
            host
        }
        .filter(|_| {
            self.overlays.banner.is_some() && (!sidebar || self.overlays.toast_host.is_some())
        });
        let next_hud = if switching {
            self.overlays.hud_host
        } else {
            host
        }
        .filter(|_| self.overlays.hud.is_some());
        let prior_toast = self.overlays.toast_host;
        let prior_hud = self.overlays.hud_host;
        if let Some(old) = prior_toast.filter(|old| Some(*old) != next_toast) {
            self.emit_banner(old, None)?;
        }
        if let Some(old) = prior_hud.filter(|old| Some(*old) != next_hud) {
            self.emit_host(old, Event::Hud(None));
        }
        self.overlays.toast_host = next_toast;
        self.overlays.hud_host = next_hud;
        if let Some(new) = next_hud.filter(|_| refresh == Refresh::Hud || prior_hud != next_hud) {
            self.emit_host(new, Event::Hud(self.overlays.hud.clone().map(Box::new)));
        }
        self.sync_badge(host, switching);
        let next = host.filter(|_| self.overlays.directions.is_some());
        let prior = std::mem::replace(&mut self.overlays.direction_host, next);
        if let Some(old) = prior.filter(|old| Some(*old) != next) {
            self.emit_host(old, Event::DirectionHint(None));
        }
        if let Some(new) = next.filter(|_| refresh == Refresh::Directions || prior != next) {
            let hint = self
                .overlays
                .directions
                .as_ref()
                .map(|(_, hint)| hint.clone());
            self.emit_host(new, Event::DirectionHint(hint));
        }
        if let Some(new) =
            next_toast.filter(|_| refresh == Refresh::Banner || prior_toast != next_toast)
        {
            let ticket = self.overlays.banner_ticket.wrapping_add(1).max(1);
            self.overlays.banner_ticket = ticket;
            let banner = self
                .overlays
                .banner
                .as_mut()
                .map(|b| b.present(ticket, Instant::now()));
            self.emit_banner(new, banner)?;
        }
        self.record_banner()?;
        if self.focus.confirmed && self.focus.phase == Phase::Idle {
            if self.overlays.wants_shell(self.focus.epoch)
                && host.is_none()
                && self.focus.overlay.is_none()
                && self.waiting.is_none()
                && self.control.leaving.is_none()
            {
                if self
                    .ui
                    .start(&self.paths.bin, Role::Shell, &self.theme, &self.status)
                    .is_ok()
                {
                    self.ready_window()?;
                } else {
                    self.overlays.rejected = Some(self.focus.epoch);
                }
            } else if !self.overlays.needed() {
                self.hide_unused_passive_shell()?;
            }
        }
        Ok(())
    }

    pub(super) fn overlay_rejected(&mut self) -> Result<()> {
        // A cleanup acknowledgement must not immediately retry a failed show.
        // A fresh focus plan can reacquire it with the original deadline.
        self.overlays.rejected = Some(self.focus.epoch);
        self.sync_badge(None, false);
        if let Some(host) = self.overlays.toast_host.take() {
            self.emit_banner(host, None)?;
        }
        if let Some(host) = self.overlays.hud_host.take() {
            self.emit_host(host, Event::Hud(None));
        }
        if let Some(host) = self.overlays.direction_host.take() {
            self.emit_host(host, Event::DirectionHint(None));
        }
        self.record_banner()
    }

    pub(super) fn overlay_disconnected(&mut self, role: Role, epoch: u64) -> Result<()> {
        if self
            .overlays
            .editor
            .as_ref()
            .is_some_and(|e| e.base.role == Some(role) && e.client == epoch)
        {
            self.overlays.editor = None;
            self.sync_hud_host()?;
        }
        let old = Some(Host { role, epoch });
        if self
            .overlays
            .badge_surface
            .as_ref()
            .is_some_and(|b| Some(b.host) == old)
        {
            self.overlays.badge_surface = None;
        }
        if self.overlays.direction_host == old {
            self.overlays.direction_host = None;
        }
        if self.overlays.hud_host == old {
            self.overlays.hud_host = None;
        }
        if self.overlays.toast_host == old {
            self.overlays.toast_host = None;
            self.record_banner()?;
        }
        Ok(())
    }

    pub(super) fn hide_unused_passive_shell(&mut self) -> Result<()> {
        if self.control.keyboard.holds_surface()
            || self.overlays.needed()
            || self.volume_needs_passive_shell()
        {
            return Ok(());
        }
        if let Some(layer) = self.focus.overlay.as_ref().filter(|l| l.passive()) {
            if let Some(cmd) = self.focus.banner(layer.window, false) {
                self.send_x(cmd)?;
            }
        }
        Ok(())
    }

    pub(super) fn x_sidebar(&mut self, edge: platform::SidebarShortcut) -> Result<()> {
        if !self.focus.accepts_shortcut(edge.generation, edge.earliest) {
            return Ok(());
        }
        let source = SidebarSource::XShortcut {
            source_generation: edge.generation,
            event_ms: edge.event_ms,
        };
        let press = self.overlays.history.capture_window(
            self.focus.epoch,
            edge.gesture,
            source,
            edge.earliest,
            edge.latest,
        );
        self.sidebar_gesture(press, false)
    }

    pub(super) fn sidebar_gesture(&mut self, press: SidebarPress, fn_held: bool) -> Result<()> {
        if !self.overlays.claim(&press)
            || !press.current()
            || self.switching.blocks_commands()
            || press.generation != self.focus.epoch
            || !self.monitor.seat.accepts_input()
            || self.control.leaving.is_some()
            || self.control.idle.input_blocked()
        {
            return Ok(());
        }
        if matches!(press.source, SidebarSource::QuickAccess { .. }) {
            self.monitor.route.quick_edge(fn_held);
        }
        let Some(at) = press.pressed_at.filter(|at| self.focus.accepts_press(*at)) else {
            return Ok(());
        };
        if !matches!(press.source, SidebarSource::XShortcut { .. }) {
            // A poll can race a RecordSidebarBanner command. Never replace
            // missing/stale evidence with the banner at dequeue time.
            let check = self.overlays.history.capture_window(
                press.generation,
                press.gesture,
                press.source,
                at,
                at + wdeck_input::DEVICE_PRESS_WINDOW,
            );
            if check.banner != press.banner {
                return Ok(());
            }
        }
        if press
            .resolve(self.overlays.live(), Instant::now())
            .is_none()
        {
            return Ok(());
        }
        if self.focus.confirmed || self.focus_guard.menu_active(self.focus.epoch) {
            return self.execute_sidebar(press);
        }
        if self.focus.target.is_some()
            && matches!(
                self.focus.phase,
                Phase::Compositor
                    | Phase::Preparing
                    | Phase::Present
                    | Phase::Frame
                    | Phase::Output
                    | Phase::Verify
            )
            && !matches!(press.source, SidebarSource::Mapping { .. })
        {
            self.monitor.pending_shortcut = Some((press.generation, Pending::Sidebar(press), at));
        }
        Ok(())
    }

    pub(super) fn execute_sidebar(&mut self, press: SidebarPress) -> Result<()> {
        if press.generation != self.focus.epoch
            || !press.current()
            || !self.monitor.seat.accepts_input()
            || !self.monitor.interactive(self.managed)
            || self.control.idle.input_blocked()
            || self.control.leaving.is_some()
        {
            return Ok(());
        }
        let authorized = match press.source {
            SidebarSource::Mapping {
                request: Some(request),
                ..
            } => self.accepts_mapped_system(
                press.generation,
                request,
                wdeck_input::SystemAction::Sidebar,
            ),
            SidebarSource::Mapping { request: None, .. } => {
                self.accepts_layout_system(press.generation)
            }
            SidebarSource::XShortcut {
                source_generation, ..
            } => press
                .pressed_at
                .is_some_and(|at| self.focus.accepts_shortcut(source_generation, at)),
            SidebarSource::QuickAccess { .. } => true,
        };
        if !authorized {
            return Ok(());
        }
        match press.resolve(self.overlays.live(), Instant::now()) {
            Some(SidebarTarget::Sidebar) => self.toggle(Role::Shell),
            Some(SidebarTarget::Notice(n)) => self.open_live_banner(Arc::new(n.clone())),
            _ => Ok(()),
        }
    }

    pub(super) fn tap_banner(
        &mut self,
        role: Role,
        epoch: u64,
        generation: u64,
        ticket: u64,
    ) -> Result<()> {
        let host = Some(Host { role, epoch });
        if ticket == 0
            || ticket != self.overlays.banner_ticket
            || self.overlays.toast_host != host
            || self.overlay_host() != host
            || generation != self.focus.epoch
            || !self.focus.confirmed
            || self.monitor.motion.closing(generation)
            || !self.monitor.interactive(self.managed)
            || self.control.idle.input_blocked()
        {
            return Ok(());
        }
        if let Some(banner) = &self.overlays.banner {
            self.open_live_banner(banner.notice.clone())?;
        }
        Ok(())
    }

    fn open_live_banner(&mut self, notice: Arc<Notice>) -> Result<()> {
        if self.promotion_valid(&notice)
            && self.overlays.rejected != Some(self.focus.epoch)
            && self
                .focus
                .active()
                .is_none_or(|t| t.role != Some(Role::Shell))
        {
            self.promote_banner(notice)?;
        }
        Ok(())
    }

    pub(super) fn promote_banner(&mut self, notice: Arc<Notice>) -> Result<()> {
        self.toggle(Role::Shell)?;
        self.overlays.promotion = Some((self.focus.epoch, notice));
        Ok(())
    }

    pub(super) fn promotion_valid(&self, n: &Notice) -> bool {
        !self.control.power_menu
            && self.overlays.live() == Some(n)
            && n.visible_until > Instant::now()
            && self.notices.active(&n.id, n.generation)
    }

    pub(super) fn take_promotion(&mut self, generation: u64) -> Option<Arc<Notice>> {
        self.overlays
            .promotion
            .take()
            .filter(|(epoch, _)| *epoch == generation)
            .map(|(_, notice)| notice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::focus::{Layer, Scene, Target};

    fn scene(layer: Option<Layer>) -> Scene {
        Scene {
            base: Target::ui(Role::Home, 1, "home".into()),
            layer,
        }
    }

    #[test]
    fn switcher_and_nested_sidebar_are_one_host_and_never_share_the_shell() {
        let switcher = scene(Some(Layer::new(Role::Switcher, 3, false)));
        let nested = switcher.with_sidebar(true).unwrap();
        let keyboard = scene(Some(Layer::keyboard(2)));
        assert_eq!(overlay_role(&switcher), Some(Role::Switcher));
        assert_eq!(overlay_role(&nested), Some(Role::Switcher));
        assert_eq!(overlay_role(&keyboard), Some(Role::Shell));
        assert_eq!(overlay_role(&scene(None)), None);
        assert_eq!(
            overlay_role(&scene(Some(Layer::new(Role::Shell, 2, true)))),
            Some(Role::Shell)
        );
    }

    #[test]
    fn editor_occupancy_follows_only_the_same_covered_base_and_expires_on_reuse() {
        let base = Target::ui(Role::App(ManagementKind::Game), 17, "game:one".into());
        let editor = EditorBounds {
            base: base.clone(),
            client: 9,
            generation: 40,
            token: 7,
            edge: KeyboardEdge::Top,
        };
        let shell = Scene {
            base: base.clone(),
            layer: Some(Layer::new(Role::Shell, 4, true)),
        };
        let covered = Scene {
            base: base.clone(),
            layer: Some(Layer::new(Role::Switcher, 8, false)),
        };
        assert!(editor.matches(&shell, 40, Some(9), Some(17)));
        assert!(!editor.matches(&shell, 41, Some(9), Some(17)));
        assert!(!editor.matches(&shell, 40, Some(10), Some(17)));
        assert!(!editor.matches(&shell, 40, Some(9), Some(18)));
        assert!(!editor.matches(&shell, 40, None, None));
        let mut carried = editor.clone();
        assert!(carried.cover(&base, &covered, 41));
        assert!(carried.matches(&covered, 41, Some(9), Some(17)));
        assert!(!carried.matches(&covered, 40, Some(9), Some(17)));
        let nested = covered.with_sidebar(true).unwrap();
        assert!(carried.cover(&base, &nested, 42));
        assert!(!carried.cover(&base, &shell, 43));
        assert!(!editor.clone().cover(&base, &covered, 42));
        for different in [
            Target::ui(Role::App(ManagementKind::Game), 17, "game:two".into()),
            Target::ui(Role::Home, 17, base.task.clone()),
            Target::ui(Role::App(ManagementKind::Game), 18, base.task.clone()),
        ] {
            let other = Scene {
                base: different.clone(),
                layer: covered.layer.clone(),
            };
            assert!(!editor.matches(&other, 40, Some(9), Some(17)));
            assert!(!editor.clone().cover(&base, &other, 41));
            assert!(!editor.clone().cover(&different, &covered, 41));
        }
    }

    #[test]
    fn thumbnail_replacement_keeps_host_ticket_and_deadline_and_can_clear_between_hosts() {
        let now = Instant::now();
        let mut overlay = Overlays::new(now);
        let mut toast = Toast {
            id: "image".into(),
            generation: 3,
            ..Default::default()
        };
        let mut banner = Banner::new(toast.clone(), now);
        banner.present(11, now);
        overlay.banner = Some(banner);
        let host = Host {
            role: Role::Shell,
            epoch: 5,
        };
        overlay.toast_host = Some(host);
        overlay.banner_ticket = 11;
        let original = overlay.evidence(true);
        toast.thumbnail = "thumbnail".into();
        let (to, updated) = overlay
            .refresh_picture(&toast, now + Duration::from_secs(2))
            .unwrap()
            .unwrap();
        assert_eq!(to, host);
        assert_eq!(updated.ticket, 11);
        assert!(!updated.enter);
        assert_eq!(updated.remaining_ms, 3000);
        assert_eq!(overlay.evidence(true), original);
        overlay.toast_host = None;
        toast.thumbnail.clear();
        assert!(matches!(overlay.refresh_picture(&toast, now), Some(None)));
        assert!(overlay.banner.as_ref().unwrap().toast.thumbnail.is_empty());
        toast.generation += 1;
        assert!(overlay.refresh_picture(&toast, now).is_none());
    }

    #[test]
    fn a_handoff_never_extends_the_banner_or_retargets_a_press() {
        let now = Instant::now();
        let n = |generation| Toast {
            id: "task".into(),
            generation,
            ..Toast::default()
        };
        let mut banner = Banner::new(n(7), now);
        let until = banner.notice.visible_until;
        let first = banner.present(1, now);
        assert!(first.enter);
        assert_eq!(first.remaining_ms, 5000);
        let second = banner.present(2, now + Duration::from_millis(4250));
        assert!(!second.enter);
        assert_eq!(second.remaining_ms, 750);
        assert_eq!(banner.present(3, until).remaining_ms, 0);
        let mut overlay = Overlays::new(now);
        overlay.banner = Some(banner);
        let source = SidebarSource::QuickAccess { device: 1 };
        let press = overlay.history.capture(4, 1, source, Some(now));
        let visible = overlay.evidence(true);
        overlay
            .history
            .record(now + Duration::from_millis(1), visible.clone());
        let bound = overlay
            .history
            .capture(4, 2, source, Some(now + Duration::from_millis(2)));
        assert_eq!(
            press.resolve(overlay.live(), now),
            Some(SidebarTarget::Sidebar)
        );
        assert!(matches!(
            bound.resolve(overlay.live(), now + Duration::from_secs(1)),
            Some(SidebarTarget::Notice(_))
        ));
        assert_eq!(overlay.evidence(false), SidebarBanner::Unknown);
        assert_eq!(overlay.evidence(true), visible);
        assert_eq!(overlay.live().unwrap().visible_until, until);
        assert!(bound.resolve(overlay.live(), until).is_none());
        overlay.banner = Some(Banner::new(n(8), now));
        assert!(bound
            .resolve(overlay.live(), now + Duration::from_secs(1))
            .is_none());
    }

    type Wait<'a> = &'a dyn Fn(&mut Core, fn(&Core) -> bool) -> Result<()>;

    fn overlay_actor(check: impl FnOnce(Core, Wait<'_>) -> Result<()>) -> Result<()> {
        ensure!(enabled("WD_ISOLATED"), "isolated checks only");
        let dir = tempfile::tempdir()?;
        let (tx, signals) = crossbeam_channel::unbounded();
        let (updates, requests) = crossbeam_channel::unbounded();
        let mut core = Core::create(pages::fixture_paths(dir.path())?, false, tx, updates)?;
        core.theme.reduced = true;
        core.theme.quiet = false;
        let wait = |core: &mut Core, ready: fn(&Core) -> bool| -> Result<()> {
            let timeout = crossbeam_channel::after(Duration::from_secs(12));
            while !ready(core) {
                crossbeam_channel::select! {
                    recv(timeout) -> _ => anyhow::bail!("missing overlay at {:?}", core.focus.phase),
                    recv(requests) -> event => match event? {
                        clients::Update::Request(r, epoch, request) => core.request(r, epoch, request)?,
                        clients::Update::Lost(r, _) => anyhow::bail!("lost client {r:?}"),
                    },
                    recv(signals) -> event => match event? {
                        Signal::Controller(x) => core.input(x)?,
                        Signal::Display(x) => core.display(x)?,
                        Signal::Power(x) => core.power(x)?,
                        Signal::Ended(name) => anyhow::bail!("lost {name} service"),
                        Signal::Chassis(_) | Signal::Network => unreachable!(),
                    },
                }
            }
            Ok(())
        };
        wait(&mut core, |c| c.focus.valid(c.focus.epoch, Role::Home))?;
        check(core, &wait)
    }

    #[test]
    #[ignore = "requires isolated X11 and built Home, Shell and Switcher"]
    fn sidebar_actor_remote_badge_needs_both_shell_and_frame_evidence() -> Result<()> {
        overlay_actor(|mut core, wait| {
            let badge = RemoteBadge {
                service: 1,
                state: RemoteBadgeState::Waiting,
                dock: HudDock::TopRight,
            };
            let home = core.focus.epoch;
            core.theme.quiet = true;
            core.ui.emit(Role::Home, Event::HomeTab(HomeTab::Library));
            core.ui.emit(Role::Home, Event::Navigate(Nav::Search));
            // Enable while an unmanaged editor already owns its local keyboard.
            core.set_remote_badge(Some(badge))?;
            assert!(!core.remote_badge_ready(1));
            wait(&mut core, |c| {
                c.remote_badge_ready(1) && c.hud_keyboard() == Some(KeyboardEdge::Bottom)
            })?;
            assert!(!core.hud_enabled() && !core.has_internal_editor());
            assert!(core.focus.valid(home, Role::Home) && core.focus.passive_shell_visible());
            let surface = core.overlays.badge_surface.as_ref().unwrap();
            let shell = surface.host;
            let ticket = surface.view.ticket;
            assert_eq!(shell.role, Role::Shell);
            for key in [Nav::Down, Nav::Down, Nav::Right, Nav::Right, Nav::A] {
                core.ui.emit(Role::Home, Event::Navigate(key));
            }
            wait(&mut core, |c| {
                c.overlays.badge_surface.as_ref().unwrap().view.keyboard == Some(KeyboardEdge::Top)
            })?;
            core.set_hud_enabled(true)?;
            core.set_hud_enabled(false)?;
            assert!(core.remote_badge_ready(1));
            core.ui.emit(Role::Home, Event::Navigate(Nav::B));
            wait(&mut core, |c| c.hud_keyboard().is_none())?;
            core.ui.emit(Role::Home, Event::Navigate(Nav::B));
            core.set_remote_badge(Some(RemoteBadge {
                state: RemoteBadgeState::Active,
                dock: HudDock::BottomLeft,
                ..badge
            }))?;
            assert!(core.remote_badge_ready(1));
            assert_eq!(core.overlays.badge_ticket, ticket);
            core.set_remote_badge(Some(RemoteBadge {
                service: 2,
                ..badge
            }))?;
            core.badge_presented(shell.role, shell.epoch, 1, ticket, true);
            core.badge_presented(
                shell.role,
                shell.epoch + 1,
                2,
                core.overlays.badge_ticket,
                true,
            );
            assert!(!core.remote_badge_ready(1) && !core.remote_badge_ready(2));
            wait(&mut core, |c| c.remote_badge_ready(2))?;
            core.layer(Role::Shell, false)?;
            assert!(!core.remote_badge_ready(2));
            wait(&mut core, |c| {
                c.focus.valid(c.focus.epoch, Role::Shell) && c.remote_badge_ready(2)
            })?;
            core.return_from_layer()?;
            wait(&mut core, |c| {
                c.focus.valid(c.focus.epoch, Role::Home) && c.remote_badge_ready(2)
            })?;
            assert_eq!(core.overlay_host(), Some(shell));
            assert!(core.focus.passive_shell_visible());
            core.home_shortcut()?;
            wait(&mut core, |c| {
                c.focus.valid(c.focus.epoch, Role::Switcher) && c.remote_badge_ready(2)
            })?;
            let surface = core.overlays.badge_surface.as_ref().unwrap();
            let host = surface.host;
            assert_eq!(host.role, Role::Switcher);
            let id = surface.view.ticket;
            core.badge_presented(host.role, host.epoch, 2, id, false);
            core.badge_presented(host.role, host.epoch, 2, id, true);
            assert!(!core.remote_badge_ready(2));
            core.overlay_disconnected(host.role, host.epoch)?;
            core.badge_presented(host.role, host.epoch, 2, id, true);
            assert!(!core.remote_badge_ready(2));
            core.sync_overlays()?;
            wait(&mut core, |c| c.remote_badge_ready(2))?;
            core.overlay_rejected()?;
            assert!(!core.remote_badge_ready(2));
            core.set_remote_badge(None)?;
            assert!(!core.overlays.needed());
            Ok(())
        })
    }

    #[test]
    #[ignore = "requires isolated X11 and built Home, Shell and Switcher"]
    fn sidebar_actor_keeps_one_banner_across_hosts_and_rejects_replaced_presses() -> Result<()> {
        overlay_actor(banner_actor)
    }

    fn banner_actor(mut core: Core, wait: Wait<'_>) -> Result<()> {
        let home = core.focus.epoch;
        // A fast sequence may end before the cold host even registers.
        // Its late Online and map replies must not restore stale progress.
        core.theme.quiet = true;
        let hint = DirectionHint {
            rows: vec![DirectionRow {
                title: "多任务".into(),
                steps: vec![DirectionStep::Up, DirectionStep::Right, DirectionStep::Down],
            }],
            ..Default::default()
        };
        core.set_direction_hint(Some(hint.clone()))?;
        core.set_direction_hint(None)?;
        wait(&mut core, |c| {
            c.window_for(Role::Shell).is_some() && c.focus.unobstructed()
        })?;
        assert!(!core.overlays.needed());
        assert!(core.overlays.direction_host.is_none());
        core.set_direction_hint(Some(hint.clone()))?;
        wait(&mut core, |c| c.overlays.direction_host.is_some())?;
        let host = core.overlays.direction_host;
        assert!(!core.hud_enabled() && core.overlays.hud.is_none());
        let compositor = core.focus.compositor;
        core.set_direction_hint(Some(DirectionHint {
            entered: 2,
            ..hint.clone()
        }))?;
        assert_eq!(core.overlays.direction_host, host);
        assert_eq!(core.focus.compositor, compositor);
        assert!(core.focus.valid(home, Role::Home));
        core.set_direction_hint(None)?;
        wait(&mut core, |c| c.focus.unobstructed())?;
        core.theme.quiet = false;
        core.local_banner("first", "one");
        wait(&mut core, |c| {
            c.focus.passive_shell_visible() && c.overlays.toast_host.is_some()
        })?;
        let shell = core.overlays.toast_host.unwrap();
        core.set_direction_hint(Some(DirectionHint::default()))?;
        assert_eq!(core.overlays.direction_host, Some(shell));
        core.set_direction_hint(None)?;
        assert_eq!(core.overlays.toast_host, Some(shell));
        assert_eq!(shell.role, Role::Shell);
        assert_eq!(core.focus.epoch, home);
        core.show_volume_indicator(VolumeIndicator {
            percent: 40,
            muted: false,
        })?;
        core.hide_toast()?;
        assert!(core.focus.passive_shell_visible());

        // Exercise the real Home -> Editor -> Session -> Shell projection.
        // This fixture is unmanaged: geometry must never reserve input.
        core.set_hud_enabled(true)?;
        core.ui.emit(Role::Home, Event::HomeTab(HomeTab::Library));
        core.ui.emit(Role::Home, Event::Navigate(Nav::Search));
        wait(&mut core, |c| {
            c.hud_keyboard() == Some(KeyboardEdge::Bottom)
        })?;
        assert!(!core.has_internal_editor());
        assert_eq!(core.overlays.hud_host, Some(shell));
        let editor = core.overlays.editor.as_ref().unwrap().token;
        // F -> space -> Fn -> Move on the existing primary keyboard.
        for key in [Nav::Down, Nav::Down, Nav::Right, Nav::Right, Nav::A] {
            core.ui.emit(Role::Home, Event::Navigate(key));
        }
        wait(&mut core, |c| c.hud_keyboard() == Some(KeyboardEdge::Top))?;
        assert_eq!(core.overlays.editor.as_ref().unwrap().token, editor);
        assert_eq!(
            core.overlays.hud.as_ref().unwrap().keyboard,
            Some(KeyboardEdge::Top)
        );
        core.ui.emit(Role::Home, Event::Navigate(Nav::B));
        wait(&mut core, |c| c.hud_keyboard().is_none())?;
        assert_eq!(core.overlays.hud.as_ref().unwrap().keyboard, None);
        assert!(!core.has_internal_editor());
        assert_eq!(core.focus.epoch, home);
        core.ui.emit(Role::Home, Event::Navigate(Nav::B));
        core.set_hud_enabled(false)?;
        core.local_banner("first", "one");
        let first = core.overlays.history.capture(
            home,
            1,
            SidebarSource::QuickAccess { device: 3 },
            Some(Instant::now()),
        );
        assert!(matches!(first.banner, SidebarBanner::Visible(_)));
        let stale_ticket = core.overlays.banner_ticket;
        core.local_banner("second", "two");
        let second = core.overlays.live().unwrap().clone();
        core.tap_banner(shell.role, shell.epoch, home, stale_ticket)?;
        core.tap_banner(Role::Home, shell.epoch, home, core.overlays.banner_ticket)?;
        core.tap_banner(
            shell.role,
            shell.epoch,
            home - 1,
            core.overlays.banner_ticket,
        )?;
        assert!(core.focus.valid(home, Role::Home));
        core.input(InputEvent::SidebarGesture {
            press: first,
            fn_held: false,
        })?;
        assert!(core.focus.valid(home, Role::Home));
        assert_eq!(core.overlays.live(), Some(&second));

        // The F8/Alt+Tab destination stays the switcher, even with a banner.
        core.set_direction_hint(Some(hint))?;
        core.home_shortcut()?;
        wait(&mut core, |c| c.focus.valid(c.focus.epoch, Role::Switcher))?;
        assert!(core.overlays.directions.is_none() && core.overlays.direction_host.is_none());
        let switcher = core.overlays.toast_host.unwrap();
        assert_eq!(switcher.role, Role::Switcher);
        core.tap_banner(
            shell.role,
            shell.epoch,
            core.focus.epoch,
            core.overlays.banner_ticket,
        )?;
        assert!(core.focus.valid(core.focus.epoch, Role::Switcher));
        core.overlay_disconnected(shell.role, shell.epoch)?;
        assert_eq!(core.overlays.toast_host, Some(switcher));
        assert_eq!(core.overlays.live(), Some(&second));

        // Cancel the candidate before its frame proof. The previous host
        // gets the same banner back, with no second five-second timer.
        let first_ticket = core.overlays.banner_ticket;
        let press = core.overlays.history.capture(
            core.focus.epoch,
            2,
            SidebarSource::QuickAccess { device: 3 },
            Some(Instant::now()),
        );
        core.input(InputEvent::SidebarGesture {
            press,
            fn_held: false,
        })?;
        wait(&mut core, |c| c.focus.phase == Phase::Frame)?;
        assert!(core.overlays.toast_host.is_none());
        core.abort_frame()?;
        wait(&mut core, |c| c.focus.valid(c.focus.epoch, Role::Switcher))?;
        assert_eq!(core.overlays.toast_host, Some(switcher));
        assert_eq!(core.overlays.live(), Some(&second));
        core.tap_banner(
            switcher.role,
            switcher.epoch,
            core.focus.epoch,
            first_ticket,
        )?;
        assert!(core.focus.valid(core.focus.epoch, Role::Switcher));

        let edge = platform::SidebarShortcut {
            generation: core.focus.compositor,
            gesture: 10,
            event_ms: 13,
            earliest: Instant::now(),
            latest: Instant::now(),
        };
        core.display(platform::Event::Sidebar(edge))?;
        wait(&mut core, |c| c.focus.confirmed && c.focus.nested_sidebar())?;
        assert_eq!(core.pages.shelf, ShelfTab::Notices);
        assert!(core.overlays.live().is_none());
        assert_eq!(core.overlay_host(), Some(switcher));
        let generation = core.focus.epoch;
        core.display(platform::Event::Sidebar(edge))?;
        assert_eq!(core.focus.epoch, generation);
        assert!(core.focus.nested_sidebar());

        // On the independent Shell, follow a real XTest click through the
        // installed input shape, the UI ticket and Session's promotion path.
        core.go("home")?;
        wait(&mut core, |c| c.focus.valid(c.focus.epoch, Role::Home))?;
        core.local_banner("tap", "open this notice");
        wait(&mut core, |c| {
            c.focus.passive_shell_visible() && c.overlays.toast_host.is_some()
        })?;
        let expected = format!("WINDOW={}", core.ui.window(Role::Shell).unwrap());
        let end = Instant::now() + Duration::from_secs(3);
        loop {
            let pointer = std::process::Command::new("xdotool")
                .args(["mousemove", "1100", "80", "getmouselocation", "--shell"])
                .output()?;
            if String::from_utf8_lossy(&pointer.stdout)
                .lines()
                .any(|line| line == expected)
            {
                break;
            }
            ensure!(Instant::now() < end, "banner did not receive the pointer");
            std::thread::sleep(Duration::from_millis(20));
        }
        ensure!(std::process::Command::new("xdotool")
            .args(["click", "1"])
            .status()?
            .success());
        wait(&mut core, |c| c.focus.valid(c.focus.epoch, Role::Shell))?;
        assert_eq!(core.pages.shelf, ShelfTab::Notices);
        assert!(core.overlays.live().is_none());

        // A full close hands the same mapped surface to Home. In particular,
        // don't wait for a second, passive map after committing the base.
        core.set_hud_enabled(true)?;
        assert_eq!(core.overlays.hud_host, Some(shell));
        let current = core.focus.current.as_ref().unwrap();
        let mut keyboard = current.return_to_keyboard().unwrap();
        core.retain_sidebar_hud(&mut keyboard);
        assert_eq!(keyboard.keyboard_host(), current.sidebar_host());
        let mut other = Scene {
            base: current.base.clone(),
            layer: None,
        };
        other.base.window += 1;
        core.retain_sidebar_hud(&mut other);
        assert!(other.layer.is_none());
        let from = core.focus.epoch;
        core.return_from_layer()?;
        assert!(!core.focus.valid(from, Role::Shell));
        wait(&mut core, |c| c.focus.phase == Phase::Frame)?;
        assert_eq!(core.overlays.hud_host, Some(shell));
        assert_eq!(core.focus.page_receiver(from, Role::Shell), None);
        assert!(core.focus.active().is_none());
        wait(&mut core, |c| c.focus.valid(c.focus.epoch, Role::Home))?;
        assert!(core.focus.passive_shell_visible());
        assert_eq!(core.overlays.hud_host, Some(shell));
        assert_eq!(
            core.focus.page_receiver(core.focus.epoch, Role::Shell),
            None
        );
        // Reject the direct handoff before the real X11 reply arrives.
        // Recovery must first revalidate Home without the rejected layer.
        core.layer(Role::Shell, false)?;
        wait(&mut core, |c| c.focus.valid(c.focus.epoch, Role::Shell))?;
        core.return_from_layer()?;
        wait(&mut core, |c| c.focus.phase == Phase::Compositor)?;
        assert!(core.focus.overlay.as_ref().is_some_and(Layer::passthrough));
        let rejected = core.focus.epoch;
        core.display(platform::Event::Failed {
            generation: core.focus.compositor,
            message: "rejected sidebar return".into(),
        })?;
        assert_ne!(core.focus.epoch, rejected);
        assert!(core.focus.target.as_ref().unwrap().layer.is_none());
        assert!(core.focus.active().is_none());
        wait(&mut core, |c| c.focus.passive_shell_visible())?;
        assert!(core.focus.valid(core.focus.epoch, Role::Home));
        assert_eq!(core.overlays.hud_host, Some(shell));
        core.cancel_passive_volume_indicator();
        core.set_hud_enabled(false)?;
        assert!(core.overlays.hud_host.is_none());
        wait(&mut core, |c| c.focus.unobstructed())?;
        Ok(())
    }

    #[test]
    fn each_source_consumes_its_own_gesture_once_including_unknown() {
        let now = Instant::now();
        let mut overlay = Overlays::new(now);
        let quick = SidebarSource::QuickAccess { device: 2 };
        let mapped = SidebarSource::Mapping {
            device: 3,
            request: Some(6),
        };
        let x = SidebarSource::XShortcut {
            source_generation: 5,
            event_ms: 0,
        };
        for (id, source) in [(1, quick), (2, mapped), (1, x)] {
            let press = overlay.history.capture(3, id, source, None);
            assert!(overlay.claim(&press));
            assert!(!overlay.claim(&press));
            assert!(press.resolve(None, now).is_none());
        }
    }
}
