//! Shared display, input semantics and UI primitives. Application state stays in
//! the four front ends, persistent state belongs to the session.
mod binding;
pub mod browser;
mod capacity;
mod curve;
mod device_map;
mod frame;
pub mod gallery_image;
pub mod gallery_video;
pub mod game_grid;
mod hud;
mod images;
mod import_context;
mod input;
mod insertion;
pub mod keyboard;
mod launch;
mod layout;
mod notice;
mod order;
mod panel;
mod picker;
pub mod scroll;
mod settings;
pub mod share;
mod transfer;
mod transport;
pub mod uri;
mod window;
pub use images::Size;
pub use import_context::ImportContext;
pub use input::ControlActions;
pub use panel::Panel;
pub use settings::SettingsSnapshot;
pub use slint;
pub use wdeck_protocol as protocol;
pub use window::{run, run_with};
slint::include_modules!();

use images::Cache;
use keyboard::Keyboard;
use scroll::{Contact, Fling, Phase, Surface};
use slint::{ComponentHandle, Model, ModelRc, SharedString};
use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    time::{Duration, Instant},
};
use transport::Link;
use wdeck_protocol::*;

pub fn model<T: Clone + 'static>(data: Vec<T>) -> ModelRc<T> {
    ModelRc::new(slint::VecModel::from(data))
}
/// Keep repeaters alive while navigating. In particular, changing focus or
/// completing a single thumbnail should not rebuild every on-screen tile.
pub fn sync_rows<T: Clone + PartialEq + 'static>(
    current: ModelRc<T>,
    rows: Vec<T>,
    replace: impl FnOnce(ModelRc<T>),
) {
    let Some(items) = current.as_any().downcast_ref::<slint::VecModel<T>>() else {
        replace(model(rows));
        return;
    };
    while items.row_count() > rows.len() {
        items.remove(items.row_count() - 1);
    }
    let count = items.row_count();
    for (index, row) in rows.into_iter().enumerate() {
        if index >= count {
            items.push(row);
        } else if items.row_data(index).as_ref() != Some(&row) {
            items.set_row_data(index, row);
        }
    }
}
#[cfg(test)]
mod row_tests {
    use super::*;
    #[test]
    fn home_is_a_global_shortcut_without_a_footer_hint() {
        assert!(OperationHint::new(Nav::Home, "后台").render().is_none());
        assert!(OperationHint::new(Nav::Lt, "主页").render().is_some());
    }

    #[test]
    fn changed_rows_retain_the_model_identity_across_scroll_and_resize() {
        let input = model(vec![4, 5, 6]);
        for next in [
            vec![4, 5, 6],
            vec![5, 6, 7, 8],
            vec![9],
            vec![],
            vec![9, 10],
        ] {
            sync_rows(input.clone(), next.clone(), |_| {
                panic!("recreated a live list")
            });
            assert_eq!(input.iter().collect::<Vec<_>>(), next);
        }
    }
}
pub fn strings(items: impl IntoIterator<Item = impl AsRef<str>>) -> ModelRc<SharedString> {
    model(items.into_iter().map(|s| s.as_ref().into()).collect())
}
pub fn hints(w: &Deck, items: &[(Nav, &str)]) {
    render_hints(w, hint_rows(items));
}

fn hint_rows(items: &[(Nav, &str)]) -> Vec<Hint> {
    items
        .iter()
        .filter_map(|&(nav, text)| OperationHint::new(nav, text).render())
        .collect()
}

pub struct OperationHint<'a> {
    pub nav: Nav,
    pub label: &'a str,
    pub show_hint: bool,
    pub emphasis: Emphasis,
    pub disabled: bool,
}
impl<'a> OperationHint<'a> {
    pub fn new(nav: Nav, label: &'a str) -> Self {
        Self {
            nav,
            label,
            show_hint: true,
            emphasis: Emphasis::Normal,
            disabled: false,
        }
    }
    pub fn visible(mut self, show: bool) -> Self {
        self.show_hint = show;
        self
    }
    pub fn render(self) -> Option<Hint> {
        (self.show_hint && self.nav != Nav::Home && !self.label.is_empty())
            .then(|| hint(self.nav, self.label, self.emphasis, self.disabled))
    }
}

pub fn operation_hints<'a>(w: &Deck, items: impl IntoIterator<Item = OperationHint<'a>>) {
    render_hints(
        w,
        items
            .into_iter()
            .filter_map(OperationHint::render)
            .collect(),
    );
}

fn render_hints(w: &Deck, items: Vec<Hint>) {
    sync_rows(w.get_hints(), items, |rows| w.set_hints(rows));
}

fn hint(nav: Nav, label: &str, tone: Emphasis, disabled: bool) -> Hint {
    Hint {
        key: nav.name().into(),
        kind: SharedString::default(),
        label: label.into(),
        action: format!("{nav:?}").into(),
        disabled,
        priority: tone != Emphasis::Normal,
        tone: match tone {
            Emphasis::Normal => HintTone::Normal,
            Emphasis::Primary => HintTone::Primary,
            Emphasis::Warning => HintTone::Warning,
            Emphasis::Danger => HintTone::Danger,
        },
    }
}

fn field_hint(nav: Nav, field: &Field, tone: Emphasis) -> Hint {
    Hint {
        kind: panel::destination_kind(field.control.navigation()).into(),
        ..hint(nav, &field.label, tone, field.disabled)
    }
}

pub trait Application: 'static {
    fn handle(&mut self, c: &mut Context, event: Action);
    /// Release local state for setup that never reached the session.
    fn discard_setup(&mut self, _command: &Command) {}
    fn render(&mut self, c: &mut Context);
    fn finish_frame(&mut self, _c: &mut Context, _committed: bool) {}
    /// Called before the outgoing task and its form state are detached.
    fn switching_task(&mut self, _c: &mut Context, _next: &str) {}
    fn receive_page(&mut self, c: &mut Context, page: Option<Page>) {
        c.set_page(page);
    }
    fn render_underlay(&mut self, _c: &mut Context) {}
    /// Apply a drag or animation step, returning whether the viewport moved.
    fn scroll(&mut self, _surface: Surface, _delta: f32) -> bool {
        false
    }
    fn finish_scroll(&mut self, _surface: Surface) {}
    /// Only the foreground tab or the attached wizard can own a browser gesture.
    fn browser(&self) -> Option<&browser::Browser> {
        None
    }
    fn scroll_target_changed(&self, _event: &Event) -> bool {
        false
    }
}
pub enum Action {
    Receive(Event),
    Nav(Nav),
    Tab(usize),
    Click(String),
    OpenWarnings,
    Context(String),
    Change(String, String),
    Range(String, f32),
    Custom(String),
    Footer(String, i32),
    Gesture(String, f32, f32),
    Wheel(f32, f32),
    Scroll(Surface, Phase),
    ScrollTick,
    StopScroll,
    ScrollPress,
    WindowBlur,
    Touch(String, f32, f32),
    Resize,
    Render,
    Dismiss,
}
impl Action {
    fn can_change_footer_target(&self) -> bool {
        match self {
            Self::Receive(event) => matches!(
                event,
                Event::Activation { .. }
                    | Event::Transition { .. }
                    | Event::Page(_)
                    | Event::Navigate(_)
                    | Event::Tabs { .. }
                    | Event::HomeTab(_)
                    | Event::Library { .. }
                    | Event::SnapshotFailed { .. }
                    | Event::Applications { .. }
                    | Event::GameState { .. }
                    | Event::ApplicationVisited { .. }
                    | Event::GameVisited { .. }
                    | Event::Tasks(_)
            ),
            Self::Render => false,
            _ => true,
        }
    }
}
// A pending prompt has no text input target. Secret fields never retain a value.
struct PendingSecret {
    title: String,
    initial: Option<String>,
    limit: usize,
    edit: Edit,
    pointer: bool,
}

pub enum Edit {
    Field {
        revision: u64,
        key: String,
        remote: bool,
        conflicted: bool,
    },
    Custom(String),
}
/// Preserve the item across live reordering. Returning from a detail view
/// after removal prefers a neighbor in the previous reading order.
struct Bookmark {
    current: String,
    offset: Option<f32>,
    columns: Option<[f32; 2]>,
    neighbors: [Option<String>; 2],
}
impl Bookmark {
    fn capture(panel: &Panel) -> Option<Self> {
        if matches!(panel.page.style, Style::Reader | Style::Menu) {
            return None;
        }
        let current = panel.field()?.key.clone();
        let neighbors = [Some(panel.index + 1), panel.index.checked_sub(1)].map(|i| {
            i.and_then(|n| panel.page.fields.get(n))
                .map(|f| f.key.clone())
        });
        Some(Self {
            current,
            neighbors,
            offset: panel.anchor(),
            columns: panel.order.as_ref().map(order::Order::offsets),
        })
    }
    fn restore(&self, page: &Page) -> Option<String> {
        std::iter::once(&self.current)
            .chain(self.neighbors.iter().flatten())
            .find(|key| page.field(key).is_some_and(|f| f.footer.is_none()))
            .cloned()
    }
}

pub struct Context {
    pub w: Deck,
    base_hints: Option<Vec<Hint>>,
    pub role: Role,
    pub active: bool,
    adjusting: Option<input::Adjustment>,
    input_epoch: u64,
    pub task: String,
    keyboard: Keyboard,
    shell_regions: Option<window::ShellRegions>,
    editor_manual: bool,
    words: keyboard::compose::Composition,
    pub remote: Option<Panel>,
    picker: Option<Box<picker::Picker>>,
    // A shared management host can still have an older, valid projection
    // for another task. Retiring one grant must not suspend its neighbor.
    revoked_through: HashMap<String, u64>,
    transfer: transfer::State,
    underlay: Option<Panel>,
    categories: Option<settings::Categories>,
    map_focus: device_map::MapFocus,
    pub local: Option<Panel>,
    link: Link,
    frame: frame::Gate,
    hud: hud::State,
    contacts: std::rc::Rc<window::Contacts>,
    art: Cache,
    edit: Option<Edit>,
    editor_limit: usize,
    editor_token: u64,
    insertion: insertion::Request,
    private_surface: Option<u64>,
    pending_secret: Option<PendingSecret>,
    pointer_action: bool,
    last_y: Option<Instant>,
    memory: HashMap<(String, String, Option<usize>), Bookmark>,
    exit_token: Option<u64>,
    painted_travel: f32,
    launch_anchors: VecDeque<(String, HomeEntry, LaunchRect)>,
    waiting_art: String,
    game_launch: Option<launch::GameLaunch>,
    msg_timer: slint::Timer,
    notices: notice::State,
    scroll_timer: slint::Timer,
    timed: bool,
    contact: Option<Contact>,
    fling: Option<(Surface, Fling)>,
    pub theme: Theme,
    pub status: Status,
}
impl Context {
    /// Supply this render's main footer before panel actions and overlays
    /// take precedence. Picker and switcher underlays own independent models.
    pub fn set_base_hints(&mut self, items: &[(Nav, &str)]) {
        self.base_hints = Some(hint_rows(items));
    }

    pub fn library_navigation(&self, play: Option<Navigation>, add: Navigation) {
        let play = panel::destination_kind(play);
        let add = panel::destination_kind(Some(add));
        if self.w.get_play_kind().as_str() != play {
            self.w.set_play_kind(play.into());
        }
        if self.w.get_library_add_kind().as_str() != add {
            self.w.set_library_add_kind(add.into());
        }
    }

    pub fn sidebar(&self) -> bool {
        self.role == Role::Shell || self.w.get_nested_sidebar()
    }

    fn reset_nested_sidebar(&mut self, nested: bool) {
        self.clear();
        self.set_page(None);
        self.adjusting = None;
        self.w.set_sidebar_focus(SidebarFocus::Content);
        self.w.set_restart_dialog(true);
        self.show_dialog(None);
        self.w.set_dialog_data(Default::default());
        self.w.set_restart_dialog(false);
        let _ = self.w.get_sidebar_progress();
        self.w.set_nested_sidebar(nested);
    }

    fn renders_underlay(&self) -> bool {
        matches!(
            self.role,
            Role::Home | Role::Files | Role::Import | Role::App(_)
        ) && self.w.get_scene_visible()
    }
    // Hidden layers have no visible children reading these lazy bindings.
    // Resolve both endpoints, including a reset while hidden, so the next
    // frame interpolates from the previous shape even on first activation.
    fn layer_state(&self, active: bool, closing: bool, direction: i32) {
        let sample = || {
            let _ = self.w.get_layer_progress();
            let _ = self.w.get_sidebar_progress();
            let _ = self.w.get_slide_progress();
            let _ = self.w.get_enter_progress();
        };
        sample();
        self.w.set_active(active);
        self.w.set_closing(closing);
        self.w.set_direction(direction);
        sample();
    }

    // Reversals retain their serial. A request interrupting a cancellation
    // may carry the same live task into a new transition of this activation.
    fn resume_task_grid(&self, serial: i32, mode: MotionPhase) {
        if !matches!(mode, MotionPhase::Enter | MotionPhase::ExpandTask) {
            return;
        }
        let mut sample = self.w.get_painted_task();
        if sample.valid
            && sample.moving
            && sample.serial == serial
            && sample.task == self.w.get_anchor_card().id
            && (serial == self.w.get_task_serial()
                || (sample.index >= 0 && self.w.get_origin_index() >= 0))
        {
            // The animation clock can be ahead of the last actual draw.
            sample.serial = self.w.get_task_serial();
            sample.phase = if mode == MotionPhase::Enter {
                self.w.get_enter_progress()
            } else {
                1. - self.w.get_slide_progress()
            };
            self.w.set_task_start(sample);
        }
    }

    pub fn start_scroll(&mut self, surface: Surface, speed: f32) -> bool {
        if !self.active || self.theme.reduced {
            return false;
        }
        let Some(fling) = Fling::new(speed, Instant::now()) else {
            return false;
        };
        self.fling = Some((surface, fling));
        self.w.window().request_redraw();
        self.schedule_scroll(scroll::FRAME_FALLBACK);
        true
    }

    // One outstanding tick per surface. AfterRendering replaces this fallback
    // with an event-loop callback, never mutating the model inside the renderer.
    fn schedule_scroll(&self, delay: Duration) {
        self.scroll_timer
            .start(slint::TimerMode::SingleShot, delay, || {
                dispatch(Action::ScrollTick)
            });
    }

    fn scroll_target(&self, surface: Surface) -> ScrollTarget {
        if self.picker.is_some() && self.local.is_none() {
            ScrollTarget::Picker
        } else if surface == Surface::Categories {
            ScrollTarget::Categories
        } else if surface == Surface::Sheet && self.panel().is_some() {
            ScrollTarget::Panel
        } else {
            ScrollTarget::Application
        }
    }

    pub fn scrolling(&self, surface: Surface) -> bool {
        self.fling
            .as_ref()
            .is_some_and(|(active, _)| *active == surface)
    }

    pub fn cancel_scroll(&mut self, surface: Surface) {
        if self.contact.as_ref().is_some_and(|c| c.surface == surface) {
            self.contact = None;
        }
        if self.scrolling(surface) {
            self.fling = None;
            self.scroll_timer.stop();
        }
    }

    fn revocation_key(&self) -> &str {
        if self.role.is_management() {
            &self.task
        } else {
            self.role.task()
        }
    }

    fn revoke_page(&mut self, revision: u64) {
        let owner = self.revocation_key().to_owned();
        let watermark = self.revoked_through.entry(owner).or_default();
        *watermark = (*watermark).max(revision);
    }

    fn page_revoked(&self, revision: u64) -> bool {
        self.revoked_through
            .get(self.revocation_key())
            .is_some_and(|r| revision <= *r)
    }

    // Opening a menu or moving focus can be entirely local. Stop allowing
    // the first connection to dismiss this sheet before handling that input.
    fn remote_wait(&mut self, touched: bool) {
        let blocked =
            self.frame.pending() || !self.active || self.local.is_some() || self.remote_suspended();
        let Some(p) = self.remote.as_mut() else {
            return;
        };
        let Some(f) = p.page.connection_code() else {
            return;
        };
        if touched
            && p.page
                .fields
                .first()
                .is_some_and(|field| matches!(field.control, Control::Toggle(true)))
        {
            p.touched = true;
        }
        let next = (!blocked && !p.touched && !f.value.is_empty()).then_some(p.page.revision);
        if next != p.waiting {
            let previous = std::mem::replace(&mut p.waiting, next);
            if let Some(revision) = next.or(previous) {
                self.send(Command::RemoteWaiting {
                    revision,
                    waiting: next.is_some(),
                });
            }
        }
    }

    fn remote_suspended(&self) -> bool {
        self.remote
            .as_ref()
            .is_some_and(|p| self.page_revoked(p.page.revision))
    }

    pub fn send(&mut self, cmd: Command) {
        let Some(cmd) = self.frame.outgoing(cmd) else {
            return;
        };
        // Cover pointer, footer, keyboard and pad submissions during a reread.
        if let Command::Gallery(GalleryCommand { revision, .. })
        | Command::Field { revision, .. }
        | Command::Adjust { revision, .. }
        | Command::Preview { revision, .. }
        | Command::Details { revision, .. } = &cmd
        {
            if !self.active
                || self.page_revoked(*revision)
                || self
                    .remote
                    .as_ref()
                    .is_none_or(|p| p.page.revision != *revision)
            {
                return;
            }
        }
        if let Some(panel) = &mut self.remote {
            panel.tune_submitted(&cmd);
        }
        if self.role == Role::Home {
            let task = match &cmd {
                Command::Game {
                    id,
                    action: GameAction::Play,
                } => Some(id.clone()),
                Command::LaunchApplication { id } => Some(format!("app:{id}")),
                Command::Open(Route::Steam) => Some("steam".into()),
                _ => None,
            };
            if let Some(task) = task {
                let had_saved = self
                    .launch_anchors
                    .iter()
                    .position(|(id, _, _)| id == &task)
                    .and_then(|index| self.launch_anchors.remove(index))
                    .is_some();
                let w = &self.w;
                let entry = match w.get_tab() {
                    0 => Some(HomeEntry::Applications),
                    1 if !w.get_top() => Some(HomeEntry::Library),
                    // The hero's Play action and the featured tile start the
                    // same game. Only the tile matches the expanding artwork.
                    1 => Some(HomeEntry::Featured),
                    2 => Some(HomeEntry::Favorites),
                    _ => None,
                };
                if let Some((kind, rect)) = entry.and_then(|kind| {
                    Self::entry_rect(w, &task, kind, false).map(|rect| (kind, rect))
                }) {
                    if self.launch_anchors.len() == MAX_LAUNCH_ANCHORS {
                        if let Some((evicted, _, _)) = self.launch_anchors.pop_front() {
                            self.link.send(Command::LaunchAnchor {
                                task: evicted,
                                rect: None,
                            });
                        }
                    }
                    self.launch_anchors.push_back((task.clone(), kind, rect));
                    self.link.send(Command::LaunchAnchor {
                        task,
                        rect: Some(rect),
                    });
                } else if had_saved {
                    self.link.send(Command::LaunchAnchor { task, rect: None });
                }
            }
        }
        self.link.send(cmd);
    }
    fn entry_rect(w: &Deck, task: &str, kind: HomeEntry, settled: bool) -> Option<LaunchRect> {
        if w.get_catalog_failed() {
            return None;
        }
        let index = match kind {
            HomeEntry::Applications => {
                let id = Self::application_entry_id(task)?;
                let local = w
                    .get_application_items()
                    .iter()
                    .position(|item| item.id == id)?;
                w.get_application_first() + i32::try_from(local).ok()?
            }
            _ => Self::game_entry(w, task, kind)?.index,
        };
        let bounds = w.invoke_launch_entry(index, kind, settled);
        let permille = |n: f32| (n * 1000.).round() as u16;
        let rect = LaunchRect {
            x: permille(bounds.x),
            y: permille(bounds.y),
            width: permille(bounds.width),
            height: permille(bounds.height),
        };
        (bounds.visible && rect.fits()).then_some(rect)
    }

    fn application_entry_id(task: &str) -> Option<&str> {
        match task {
            "steam" => Some(wdeck_protocol::STEAM_APP_ID),
            _ => task.strip_prefix("app:"),
        }
    }

    fn game_entry(w: &Deck, task: &str, kind: HomeEntry) -> Option<Cover> {
        let model = match kind {
            HomeEntry::Favorites => w.get_favorite_grid(),
            HomeEntry::Featured => w.get_featured(),
            _ => w.get_grid(),
        };
        model.iter().find(|item| item.id == task)
    }

    fn entry_matches(
        w: &Deck,
        task: &str,
        kind: HomeEntry,
        rect: LaunchRect,
        settled: bool,
    ) -> bool {
        Self::entry_rect(w, task, kind, settled).is_some_and(|current| {
            current.x.abs_diff(rect.x) <= 8
                && current.y.abs_diff(rect.y) <= 8
                && current.width.abs_diff(rect.width) <= 8
                && current.height.abs_diff(rect.height) <= 8
        })
    }

    fn check_anchors(&mut self) {
        self.launch_anchors.retain(|(task, kind, old)| {
            let valid = Self::entry_matches(&self.w, task, *kind, *old, true);
            if !valid {
                self.link.send(Command::LaunchAnchor {
                    task: task.clone(),
                    rect: None,
                });
            }
            valid
        });
    }

    pub fn image(&mut self, path: &str, size: Size) -> slint::Image {
        self.art.get(path, size)
    }
    pub fn dimensions(&self) -> (f32, f32) {
        (self.w.get_view_w().max(600.), self.w.get_view_h().max(300.))
    }
    pub fn message(&self, s: &str) {
        self.w.invoke_show_message(s.into());
        // Identical replacement text still needs a new input grant.
        self.w.window().request_redraw();
        let weak = self.w.as_weak();
        self.msg_timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(3400),
            move || {
                if let Some(w) = weak.upgrade() {
                    w.invoke_expire_message();
                }
            },
        );
    }
    pub fn show(&mut self, mut page: Page) {
        self.prepare_sidebar_page(&mut page);
        self.local = Some(Panel::new(page));
    }

    fn prepare_sidebar_page(&self, page: &mut Page) {
        if !self.sidebar() {
            return;
        }
        let fields = page.fields.iter_mut().chain(
            page.settings
                .iter_mut()
                .flat_map(|settings| settings.categories.iter_mut())
                .flat_map(|(_, fields)| fields.iter_mut()),
        );
        for field in fields {
            if let Control::Text { secret, .. } = field.control {
                if secret {
                    field.value.clear();
                }
                field.control = Control::Read;
                field.disabled = true;
                field.footer = None;
            }
        }
    }
    pub fn clear(&mut self) {
        self.local = None;
        self.end_edit();
    }
    pub fn next_surface_token(&mut self) -> u64 {
        self.editor_token = self.editor_token.wrapping_add(1).max(1);
        self.editor_token
    }
    pub fn begin_private_surface(&mut self) -> u64 {
        self.clear();
        if let Some(token) = self.private_surface.take() {
            self.send(Command::PrivateSurface(Privacy::End(token)));
        }
        let token = self.next_surface_token();
        self.private_surface = Some(token);
        self.send(Command::PrivateSurface(Privacy::Begin(token)));
        token
    }
    pub fn end_private_surface(&mut self, token: u64) {
        if self.private_surface == Some(token) {
            self.private_surface = None;
            self.send(Command::PrivateSurface(Privacy::End(token)));
        }
    }
    pub fn busy(&self) -> bool {
        self.picker.is_some()
            || self.local.is_some()
            || self.remote.is_some()
            || self.edit.is_some()
            || self.pending_secret.is_some()
    }
    pub fn picker_active(&self) -> bool {
        self.picker.is_some()
    }
    pub fn edit(&mut self, key: &str, title: &str, initial: &str, limit: usize, secret: bool) {
        self.editor(title, initial, limit, secret, Edit::Custom(key.into()));
    }
    fn editor(&mut self, title: &str, initial: &str, limit: usize, secret: bool, edit: Edit) {
        if self.sidebar() || self.private_surface.is_some() {
            return;
        }
        if self.pending_secret.is_some() || (self.role == Role::Files && self.edit.is_some()) {
            self.end_edit();
        }
        self.editor_token = self.editor_token.wrapping_add(1).max(1);
        if self.role == Role::Files && secret
            || self.screenshot_host() && self.active && !self.frame.pending()
        {
            if !self.active {
                return;
            }
            self.pending_secret = Some(PendingSecret {
                title: title.into(),
                initial: (!secret).then(|| initial.into()),
                limit,
                edit,
                pointer: self.pointer_action,
            });
            let token = self.editor_token;
            self.send(Command::PrivateSurface(Privacy::Begin(token)));
            slint::Timer::single_shot(Duration::from_secs(3), move || {
                RT.with(|slot| {
                    let mut runtime = slot.borrow_mut();
                    let Some(rt) = runtime.as_mut() else { return };
                    let c = &mut rt.c;
                    if c.editor_token == token && c.pending_secret.is_some() {
                        c.end_edit();
                        c.message("未能保护输入，请重新打开编辑器");
                        c.report_visibility();
                    }
                });
            });
            return;
        }
        self.open_editor(title, initial, limit, secret, edit);
    }

    fn confirm_private_editor(&mut self, token: u64) {
        if !(self.role == Role::Files || self.screenshot_host())
            || !self.active
            || self.editor_token != token
        {
            return;
        }
        if let Some(pending) = self.pending_secret.take() {
            let pointer = std::mem::replace(&mut self.pointer_action, pending.pointer);
            self.open_editor(
                &pending.title,
                pending.initial.as_deref().unwrap_or_default(),
                pending.limit,
                pending.initial.is_none(),
                pending.edit,
            );
            self.pointer_action = pointer;
        }
    }

    fn open_editor(&mut self, title: &str, initial: &str, limit: usize, secret: bool, edit: Edit) {
        self.edit = Some(edit);
        self.editor_limit = limit;
        self.words.begin(&self.w, self.editor_token);
        self.w.set_reveal_password(false);
        self.w.set_secret(secret);
        if self.editor_manual {
            // A direct field replacement keeps only the visual selection.
            self.keyboard.reset();
        } else {
            self.keyboard = Keyboard::default();
        }
        self.keyboard.render(&self.w);
        if self.w.get_keyboard_progress() <= 0. {
            self.w.set_keyboard_top(false);
            let _ = self.w.get_keyboard_dock();
        }
        self.w.set_editor_title(title.into());
        self.w
            .set_value(if secret { "".into() } else { initial.into() });
        self.w.set_editor_keys(
            self.editor_manual
                || self.status.auto_keyboard
                || (!self.pointer_action && !self.status.bottom_keyboard),
        );
        self.w.set_editing(true);
        let _ = self.w.get_keyboard_progress();
        self.publish_editor();
    }
    fn publish_editor(&mut self) {
        if self.active
            && self.role.is_builtin_app()
            && (self.status.keyboard_routing || self.status.observe_overlay_bounds)
        {
            let visible = self.edit.is_some() && self.w.get_editor_keys();
            let top = visible && self.w.get_keyboard_top();
            if self.role.is_management() {
                let (revision, field) = match &self.edit {
                    Some(Edit::Field {
                        revision,
                        key,
                        remote: true,
                        conflicted: false,
                    }) if self.management_current(*revision) => (*revision, key.clone()),
                    None | Some(Edit::Field { remote: true, .. }) => (0, String::new()),
                    _ => return,
                };
                self.send(Command::ManagementEditor {
                    task: self.task.clone(),
                    revision,
                    field,
                    token: self.editor_token,
                    visible: revision != 0 && visible,
                    top: revision != 0 && top,
                });
                return;
            }
            self.send(Command::Editor {
                token: if self.edit.is_some() {
                    self.editor_token
                } else {
                    0
                },
                visible,
                top,
            });
        }
    }
    fn editor_keyboard(&mut self, show: bool) {
        self.editor_manual = show;
        if self.w.get_editor_keys() != show {
            self.keyboard.reset();
            self.keyboard.render(&self.w);
            let _ = self.w.get_keyboard_progress();
            self.w.set_editor_keys(show);
            let _ = self.w.get_keyboard_progress();
            self.publish_editor();
        }
    }
    fn end_edit(&mut self) {
        self.insertion = Default::default();
        if self.pending_secret.take().is_some() {
            self.send(Command::PrivateSurface(Privacy::End(self.editor_token)));
            return;
        }
        if !self.w.get_editing() {
            self.edit = None;
            return;
        }
        let private = self.role == Role::Files && self.w.get_secret() || self.screenshot_host();
        self.edit = None;
        self.words.begin(&self.w, 0);
        self.w.set_value("".into());
        self.w.set_reveal_password(false);
        self.w.set_secret(false);
        self.w.set_editing(false);
        self.editor_manual = false;
        self.w.set_editor_keys(false);
        let _ = self.w.get_keyboard_progress();
        self.keyboard.reset();
        self.keyboard.render(&self.w);
        self.publish_editor();
        if private {
            // This closes an editor. It grants no capture permission.
            self.send(Command::PrivateSurface(Privacy::End(self.editor_token)));
        }
    }
    fn cancel_order(&mut self) {
        if let Some(order) = self.remote.as_mut().and_then(|p| p.order.as_mut()) {
            order.cancel();
        }
    }
    fn bookmark_key(&self, page: &Page) -> (String, String, Option<usize>) {
        (
            self.task.clone(),
            page.management_navigation
                .as_ref()
                .map_or_else(|| page.id.clone(), |n| format!("{}:{}", page.id, n.entry)),
            page.tabs.then_some(page.step),
        )
    }

    fn refresh_editor(&mut self, next: Option<&Page>) {
        let Some(Edit::Field {
            remote: true,
            revision,
            key,
            conflicted,
        }) = &mut self.edit
        else {
            return;
        };
        let Some((old, next)) = self.remote.as_ref().zip(next) else {
            return self.end_edit();
        };
        if old.page.revision == next.revision && old.page.field(key) == next.field(key) {
            return;
        }
        if old.page.text_conflict(next, key) {
            *conflicted = true;
            if self.active {
                self.message(input::EDIT_CONFLICT);
            }
        } else if !old.page.preserves_edit(next, key) {
            self.end_edit();
        } else if !*conflicted && *revision == old.page.revision {
            *revision = next.revision;
        }
    }

    fn bound_to_task(&self, page: &Page) -> bool {
        match self.role {
            Role::App(ManagementKind::Settings) => page.management_navigation.is_none(),
            Role::App(_) => page
                .management_navigation
                .as_ref()
                .is_some_and(|n| n.task == self.task && n.entry != 0),
            _ => page.management_navigation.is_none(),
        }
    }

    fn accepts_page(&self, next: &Page) -> bool {
        !self.page_revoked(next.revision)
            && self.bound_to_task(next)
            && !self
                .remote
                .as_ref()
                .is_some_and(|old| old.page.same_sheet(next) && next.revision < old.page.revision)
    }

    pub fn set_page(&mut self, mut p: Option<Page>) {
        if p.as_ref().is_some_and(|next| !self.accepts_page(next)) {
            return;
        }
        self.cancel_order();
        if matches!(
            self.role,
            Role::App(ManagementKind::Game | ManagementKind::Saves)
        ) {
            self.set_picker(p.as_mut().and_then(|page| page.patch.take()));
        }
        if self.role == Role::Import {
            self.transfer
                .show(&self.w, p.as_ref().and_then(|page| page.import.as_ref()));
        }
        if let Some(page) = &mut p {
            self.prepare_sidebar_page(page);
            self.map_focus.receive_library(page);
        }
        let same = self
            .remote
            .as_ref()
            .zip(p.as_ref())
            .is_some_and(|(old, next)| old.page.same_sheet(next) && !old.has_new_cursor(next));
        let renewed = self
            .remote
            .as_ref()
            .zip(p.as_ref())
            .is_some_and(|(old, next)| old.page.revision != next.revision);
        if !same {
            window::cancel_slider(&self.w);
        }
        if !same || renewed {
            self.invalidate_dialog_press();
            if !same
                || self
                    .remote
                    .as_ref()
                    .is_some_and(|p| p.editor.as_ref().is_some_and(|e| e.adjusting()))
            {
                self.cancel_tune();
            }
        }
        if !same
            || renewed
                && self.remote.as_ref().is_some_and(|old| {
                    old.page.dialog() || old.page.list.is_some() || old.page.capacity.is_some()
                })
        {
            self.cancel_scroll(Surface::Sheet);
        }
        self.settings_received(p.as_ref());
        if self.role.is_layer() {
            self.notice_page(p.as_ref());
        }
        if self.role == Role::App(ManagementKind::Settings) && !p.as_ref().is_some_and(Page::dialog)
        {
            self.hud.editor(
                &self.w,
                p.as_ref().and_then(|page| page.hud_editor.as_ref()),
            );
        }
        let download_tab = !same
            && p.as_ref()
                .zip(self.remote.as_ref())
                .is_some_and(|(next, old)| {
                    old.page.is_download_list()
                        && next.is_download_list()
                        && old.page.step != next.step
                });
        if let Some(old) = self.remote.as_ref() {
            // Management entries have their own live snapshots. A page-name
            // bookmark would leak the cursor into a different entry. A tab
            // switch stays within one entry and consumes the other tab's bookmark.
            if !same && (old.page.management_navigation.is_none() || download_tab) {
                if let Some(bookmark) = Bookmark::capture(old) {
                    if self.memory.len() >= 128 {
                        self.memory.clear();
                    }
                    self.memory.insert(self.bookmark_key(&old.page), bookmark);
                }
            }
            if let Some(menu) = self.local.as_mut().filter(|m| m.choice.is_some()) {
                if p.as_ref()
                    .and_then(|next| menu.refresh_choice(old, next))
                    .is_none()
                {
                    self.local = None;
                    if same && self.active {
                        self.message("选项已更新，请重新选择");
                    }
                }
            }
        }
        self.refresh_editor(p.as_ref().filter(|_| same));
        // A dialog overlays the last full sheet. Replacing a dialog never
        // nests another sheet or grants the parent input authority.
        if p.as_ref().is_some_and(Page::dialog)
            && self.remote.as_ref().is_some_and(|v| !v.page.dialog())
        {
            self.underlay = self.remote.take();
        } else if p.as_ref().is_none_or(|p| !p.dialog()) {
            if let Some(parent) = self.underlay.take() {
                if p.as_ref().is_some_and(|p| p.id == parent.page.id) {
                    self.remote = Some(parent);
                }
            }
        }
        if let Some(p) = p {
            let bookmark = if (p.management_navigation.is_none() || download_tab)
                && p.cursor.is_empty()
                && self
                    .remote
                    .as_ref()
                    .is_none_or(|old| !old.page.same_sheet(&p))
            {
                self.memory.get(&self.bookmark_key(&p))
            } else {
                None
            };
            let restore = bookmark.and_then(|b| Some((b.restore(&p)?, b.offset, b.columns)));
            if download_tab {
                self.memory.remove(&self.bookmark_key(&p));
            }
            let panel = self.remote.get_or_insert_with(Panel::default);
            panel.replace(p);
            if let Some((key, offset, columns)) = restore {
                if panel.locate(&key) {
                    if let Some((order, saved)) = panel.order.as_mut().zip(columns) {
                        order.restore_offsets(saved);
                    }
                    if let Some(offset) = offset {
                        panel.restore_anchor(offset);
                    }
                }
            }
            if let Some(cancel) = panel.take_transfer_cancel() {
                self.send(cancel);
            }
        } else {
            self.remote = None;
        }
        if self.adjusted_control().is_none() {
            self.adjusting = None;
        }
    }
    fn gallery_page(&self) -> bool {
        self.role == Role::App(ManagementKind::Gallery)
            && self
                .remote
                .as_ref()
                .is_some_and(|p| p.page.gallery.is_some() && !p.page.dialog())
    }

    pub fn panel(&self) -> Option<&Panel> {
        self.local.as_ref().or(self.remote.as_ref())
    }
    pub fn panel_mut(&mut self) -> Option<&mut Panel> {
        self.local.as_mut().or(self.remote.as_mut())
    }
    fn keeps_scroll_page(&self, next: Option<&Page>) -> bool {
        match (self.remote.as_ref(), next) {
            (Some(old), Some(next))
                if old.page.settings.is_some()
                    && next.settings.is_some()
                    && (self.scrolling(Surface::Categories)
                        || self
                            .contact
                            .as_ref()
                            .is_some_and(|contact| contact.surface == Surface::Categories)) =>
            {
                true
            }
            (Some(old), Some(next)) => old.keeps_scroll_layout(next),
            (None, None) => true,
            _ => false,
        }
    }
    pub fn tabs(&self, labels: impl IntoIterator<Item = impl AsRef<str>>) {
        sync_rows(
            self.w.get_tabs(),
            labels.into_iter().map(|s| s.as_ref().into()).collect(),
            |rows| self.w.set_tabs(rows),
        );
    }
    pub fn render_panel(&mut self, p: &mut Panel, focused: bool) -> SheetData {
        let sidebar = self.sidebar();
        p.render(&mut self.art, &self.w, sidebar, focused, self.input_epoch)
    }

    /// A read-only companion to the active sheet. On narrow displays callers
    /// keep the important details on the rows themselves.
    pub fn render_detail(&mut self, panel: &mut Panel) {
        if self.w.get_detail_width() > 0. {
            self.w.set_show_detail(true);
            let data = panel.render_pane(
                &mut self.art,
                &self.w,
                false,
                false,
                self.input_epoch,
                panel::Pane::Detail,
            );
            self.w.set_detail_data(data);
        }
    }

    fn show_dialog(&mut self, identity: Option<String>) {
        // Sample both endpoints even when no dialog currently reads the binding.
        let progress = self.w.get_dialog_progress();
        let active = self.w.get_modal();
        let same = identity
            .as_ref()
            .is_some_and(|id| self.w.get_dialog_id().as_str() == id);
        if active != identity.is_some() || (active && !same) {
            self.invalidate_dialog_press();
            self.cancel_scroll(Surface::Sheet);
        }
        if let Some(id) = identity {
            if !same && progress > 0. {
                self.w.set_restart_dialog(true);
                self.w.set_modal(true);
                let _ = self.w.get_dialog_progress();
                self.w.set_modal(false);
                let _ = self.w.get_dialog_progress();
                self.w.set_restart_dialog(false);
            }
            self.w.set_dialog_id(id.into());
            self.w.set_modal(true);
        } else {
            self.w.set_modal(false);
        }
        let _ = self.w.get_dialog_progress();
    }

    fn invalidate_dialog_press(&self) {
        let context = self.w.get_dialog_context().wrapping_add(1);
        self.w.set_dialog_context(context);
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ScrollTarget {
    Picker,
    Categories,
    Panel,
    Application,
}

struct Runtime {
    app: Box<dyn Application>,
    c: Context,
}
thread_local! { static RT:RefCell<Option<Runtime>>=const { RefCell::new(None) }; }

/// Invalidate the view from a worker completion posted to the UI thread.
pub fn request_render() {
    dispatch(Action::Render)
}

fn dispatch(action: Action) {
    if let Action::Receive(Event::RemotePointer {
        generation,
        epoch,
        button,
        pressed,
        point,
    }) = action
    {
        window::remote_pointer(generation, epoch, button, pressed, point);
        return;
    }
    RT.with(|slot| {
        let Ok(mut guard) = slot.try_borrow_mut() else {
            // Slint may emit another callback during focus or layout. Queue
            // the callback instead of taking a recursive mutable borrow.
            slint::Timer::single_shot(Duration::ZERO, move || dispatch(action));
            return;
        };
        if let Some(rt) = guard.as_mut() {
            let touched = rt.c.role == Role::Shell
                && matches!(
                    action,
                    Action::Receive(Event::Navigate(_))
                        | Action::Nav(_)
                        | Action::Tab(_)
                        | Action::Click(_)
                        | Action::Context(_)
                        | Action::Change(..)
                        | Action::Range(..)
                        | Action::Custom(_)
                        | Action::Footer(..)
                        | Action::Gesture(..)
                        | Action::Wheel(..)
                        | Action::Scroll(..)
                        | Action::ScrollPress
                        | Action::Touch(..)
                        | Action::Dismiss
                        | Action::WindowBlur
                );
            if touched {
                rt.c.remote_wait(true);
            }
            rt.handle(action);
            if rt.c.role == Role::Shell {
                rt.c.remote_wait(false);
            }
            rt.c.report_visibility();
            rt.c.report_preview(&*rt.app);
        }
    });
}
fn images_ready() {
    RT.with(|slot| {
        if let Some(rt) = slot.borrow_mut().as_mut() {
            if rt.c.art.step() {
                if rt.c.active || rt.c.renders_underlay() {
                    rt.render();
                } else if rt.c.notices.ticket != 0 {
                    rt.c.refresh_banner_image();
                }
            }
        }
    });
}
impl Runtime {
    fn invalidate_footer_press(&self) {
        let w = &self.c.w;
        w.set_footer_context(w.get_footer_context().wrapping_add(1));
    }

    fn stop_scroll(&mut self) -> bool {
        self.c.contact = None;
        if let Some((surface, _)) = self.c.fling.take() {
            self.c.scroll_timer.stop();
            self.app.finish_scroll(surface);
            return true;
        }
        false
    }

    fn scroll(&mut self, surface: Surface, delta: f32) -> bool {
        let moved = match self.c.scroll_target(surface) {
            ScrollTarget::Picker => self.c.scroll_picker(surface, delta),
            ScrollTarget::Categories => self.c.pan_categories(delta, true),
            ScrollTarget::Panel => self.c.pan_sheet(delta, true),
            ScrollTarget::Application => self.app.scroll(surface, delta),
        };
        if moved {
            self.invalidate_footer_press();
        }
        moved
    }

    fn scroll_contact(&mut self, surface: Surface, phase: Phase) -> bool {
        let now = Instant::now();
        match phase {
            Phase::Down => {
                let changed = self.stop_scroll();
                self.c.contact = Some(Contact::new(surface, now));
                changed
            }
            Phase::Move(delta) => {
                if self.c.contact.as_ref().is_none_or(|p| p.surface != surface) {
                    return false;
                }
                // Virtualized rows can shift by a fraction of a pixel while
                // Slint maps release coordinates back into the viewport.
                if !scroll::significant(delta) {
                    return false;
                }
                let moved = self.scroll(surface, delta);
                if moved && self.c.timed {
                    window::timing(self.c.role, "movement");
                }
                if let Some(contact) = self.c.contact.as_mut() {
                    contact.move_by(now, delta);
                    contact.moved = moved;
                }
                true
            }
            Phase::Up => {
                if let Some(contact) = self
                    .c
                    .contact
                    .take_if(|p| p.surface == surface)
                    .filter(|p| p.moved)
                {
                    self.c.start_scroll(surface, contact.samples.velocity(now));
                }
                false
            }
            Phase::Cancel => {
                if self
                    .c
                    .contact
                    .as_ref()
                    .is_some_and(|p| p.surface == surface)
                {
                    self.c.contact = None;
                }
                false
            }
        }
    }

    fn scroll_frame(&mut self) -> bool {
        let Some((surface, fling)) = self.c.fling.as_mut() else {
            return false;
        };
        let surface = *surface;
        if let Some((delta, again)) = fling.step(Instant::now()) {
            let moved = self.scroll(surface, delta);
            if moved && self.c.timed {
                window::timing(self.c.role, "fling");
            }
            if moved && again {
                self.c.schedule_scroll(scroll::FRAME_FALLBACK);
                self.c.w.window().request_redraw();
                return true;
            }
        }
        self.stop_scroll()
    }

    fn handle(&mut self, event: Action) {
        // Only the main library owns ordinary gamepad RT. Check before stopping
        // a fling or forwarding to an editor, picker or modal navigation.
        if matches!(event, Action::Receive(Event::Navigate(Nav::Rt)))
            && self.c.role == Role::Home
            && (!self.c.w.get_library_active() || self.c.panel().is_some() || self.c.edit.is_some())
        {
            return;
        }
        // Overlay traffic must not re-enter the current application, rebuild
        // the sheet, disturb a press or participate in first-frame admission.
        if let Action::Receive(Event::Hud(view)) = event {
            if self.c.role.is_layer() {
                self.c.hud.receive(&self.c.w, view);
            }
            return;
        }
        if let Action::Receive(Event::RemoteBadge(view)) = event {
            if self.c.role.is_layer() {
                self.c.hud.badge(&self.c.w, view);
                self.c.badge_ticket(view);
            }
            return;
        }
        if let Action::Receive(Event::DirectionHint(hint)) = event {
            if self.c.role == Role::Shell && !self.c.active && self.c.w.get_scene_visible() {
                self.c.hud.directions(&self.c.w, hint);
            }
            return;
        }
        if let Action::Receive(Event::RemoteEditor { offer, text }) = event {
            self.c.remote_editor(offer, text);
            return;
        }
        if let Action::Receive(event) = &event {
            if self.c.frame_event(event, self.app.as_mut()) {
                if matches!(event, Event::CommitFrame(_))
                    && !self.c.frame.pending()
                    && self.c.notice_feed().is_some()
                {
                    self.c.w.window().request_redraw();
                }
                return;
            }
            // A late update for another task must not cancel a press or
            // fling, or re-advertise the active editor.
            if self.c.role.is_management() {
                match event {
                    Event::Page(Some(page)) if !self.c.accepts_page(page) => return,
                    Event::EditorContact { .. }
                    | Event::EditorKey { .. }
                    | Event::KeyboardPad { .. }
                    | Event::ToggleKeyboard
                        if self.c.frame.pending() || self.c.remote_suspended() =>
                    {
                        return;
                    }
                    _ => {}
                }
            }
        } else if self.c.frame.pending()
            && !matches!(event, Action::Render | Action::Resize | Action::WindowBlur)
        {
            return;
        }
        let event = if self.c.role == Role::Import {
            let Some(event) = self.transfer_event(event) else {
                return;
            };
            // An attached picker parks the import page in its wizard. A fresh
            // grant updates that page and the progress header, not the active
            // sheet, editor, or pointer. A suspended wizard must still reattach.
            if let Action::Receive(Event::Page(Some(page))) = &event {
                if self.app.browser().is_some() {
                    if self.c.accepts_page(page) {
                        self.c.transfer.show(&self.c.w, page.import.as_ref());
                        self.app.handle(&mut self.c, event);
                    }
                    return;
                }
            }
            event
        } else {
            event
        };
        if self.c.pending_secret.is_some() {
            match &event {
                Action::Nav(Nav::B)
                | Action::Receive(Event::Navigate(Nav::B))
                | Action::Dismiss => {
                    self.c.end_edit();
                    return;
                }
                Action::Receive(Event::Navigate(_)) => return,
                Action::Receive(
                    Event::Activation { .. }
                    | Event::OpenPath(_)
                    | Event::VisitFiles { .. }
                    | Event::RevealFile(_)
                    | Event::RestoreFileTab(_)
                    | Event::Pick { .. },
                )
                | Action::WindowBlur => self.c.end_edit(),
                Action::Receive(Event::Page(_) | Event::SuspendPage { .. })
                    if self.c.screenshot_host() =>
                {
                    self.c.end_edit()
                }
                Action::Receive(_) | Action::Render | Action::Resize => {}
                _ => return,
            }
        }
        let scrolled = match event {
            Action::Scroll(surface, phase)
                if self.c.active
                    && !self.c.w.get_motion_busy()
                    && !self.c.w.get_launch_visible()
                    && self.c.w.get_motion_mode() != MotionPhase::LaunchWaiting
                    && !self.c.w.get_editing()
                    && !(surface == Surface::Switcher && self.c.sidebar())
                    && (surface == Surface::Sheet
                        || !self.c.w.get_modal() && !self.c.w.get_dropdown()) =>
            {
                self.scroll_contact(surface, phase)
            }
            Action::Scroll(..) => false,
            Action::ScrollTick => self.scroll_frame(),
            Action::ScrollPress => {
                let surface = self.c.fling.as_ref().map_or("", |(s, _)| s.pointer_name());
                self.c
                    .w
                    .global::<ScrollInput>()
                    .set_stopped_surface(surface.into());
                self.stop_scroll()
            }
            Action::StopScroll => self.stop_scroll(),
            _ => {
                self.handle_action(event);
                return;
            }
        };
        if scrolled && self.c.active {
            self.render();
        }
    }

    fn browser_target(&self) -> Option<browser::Target> {
        if matches!(self.c.role, Role::Files | Role::Import)
            && self.c.scroll_target(Surface::Sheet) == ScrollTarget::Application
        {
            return self.app.browser().map(browser::Browser::target);
        }
        None
    }

    fn handle_action(&mut self, mut event: Action) {
        if matches!(&event, Action::Custom(action) if action == "LaunchRetired") {
            if !self.c.w.get_launch_visible() && !self.c.w.get_launch_handoff() {
                self.c.clear_game_launch();
            }
            return;
        }
        let mut y_press = None;
        if let Action::Footer(action, context) = event {
            if context != self.c.w.get_footer_context() {
                return;
            }
            if action == "Y" {
                y_press = Some(input::YPress::Footer);
            }
            event = Action::Custom(action);
        }
        // Navigation and focus events can retarget an unchanged footer label,
        // including a shortcut resolved by the app after leaving this function.
        if event.can_change_footer_target()
            || matches!(&event, Action::Receive(Event::RetireManagement { task }) if task == &self.c.task)
        {
            self.invalidate_footer_press();
        }
        // Observe the actual recipient on both sides of dispatch. Only the
        // existing reply handler may consume a request or change the list.
        let browser = self.browser_target();
        let scrolling = self.c.contact.is_some() || self.c.fling.is_some();
        match &event {
            Action::Receive(Event::Transition { .. }) => {
                self.stop_scroll();
            }
            Action::Receive(Event::Activation {
                generation,
                active,
                task,
                ..
            }) if !active || *generation != self.c.link.generation || task != &self.c.task => {
                self.stop_scroll();
            }
            Action::Receive(Event::Theme(theme)) if theme.reduced => {
                self.stop_scroll();
            }
            Action::Receive(Event::Page(page))
                if scrolling && !self.c.keeps_scroll_page(page.as_deref()) =>
            {
                self.stop_scroll();
            }
            Action::Receive(event @ Event::Tasks(_))
                if scrolling && !self.c.sidebar() && self.app.scroll_target_changed(event) =>
            {
                self.stop_scroll();
            }
            Action::Receive(Event::Tabs { .. } | Event::HomeTab(_))
            | Action::Nav(_)
            | Action::Receive(Event::Navigate(_))
            | Action::Tab(_)
            | Action::Wheel(..)
            | Action::Resize
            | Action::Click(_)
            | Action::OpenWarnings
            | Action::Context(_)
            | Action::Custom(_)
            | Action::Change(..)
            | Action::Dismiss
            | Action::WindowBlur => {
                self.stop_scroll();
            }
            _ => {}
        }
        let c = &mut self.c;
        if matches!(
            event,
            Action::WindowBlur | Action::Resize | Action::Receive(Event::Transition { .. })
        ) {
            window::cancel_slider(&c.w);
        }
        if matches!(event, Action::WindowBlur | Action::Resize) {
            c.interrupt_tune(matches!(event, Action::WindowBlur));
        }
        if matches!(event, Action::WindowBlur | Action::Resize | Action::Dismiss) {
            c.cancel_order();
            c.cancel_picker_press();
        }
        if matches!(event, Action::WindowBlur) && c.picker_active() {
            c.invalidate_dialog_press();
            c.clear();
        }
        if matches!(event, Action::WindowBlur) && c.game_launch.is_some() {
            c.w.set_launch_context(c.w.get_launch_context().wrapping_add(1));
        }
        if let Action::Receive(
            Event::Library { icons, apps, .. } | Event::Applications { icons, apps, .. },
        ) = &event
        {
            c.sync_desktop_icons(icons, apps);
        }
        let validate_hidden_home = c.role == Role::Home
            && !c.launch_anchors.is_empty()
            && matches!(
                event,
                Action::Receive(
                    Event::Library { .. }
                        | Event::SnapshotFailed { .. }
                        | Event::Applications { .. }
                        | Event::GameState { .. }
                        | Event::ApplicationVisited { .. }
                        | Event::GameVisited { .. }
                        | Event::HomeTab(_)
                        | Event::Page(_)
                ) | Action::Resize
            );
        match event {
            Action::Receive(Event::Exit) => {
                let _ = slint::quit_event_loop();
                return;
            }
            Action::Receive(Event::Hello { .. }) => return,
            Action::Receive(Event::PreviewShielded(token)) => {
                c.confirm_private_editor(token);
            }
            Action::Receive(Event::TaskMemory { generation, .. })
                if !c.active || generation != c.link.generation =>
            {
                return
            }
            Action::Receive(Event::ShowSwitcher) => {
                if c.role == Role::Switcher
                    && !c.w.window().is_visible()
                    && window::show(&c.w, c.role).is_err()
                {
                    let _ = slint::quit_event_loop();
                }
                return;
            }
            Action::Receive(Event::Transition {
                generation,
                token,
                direction,
                ref visual,
                ..
            }) => {
                if generation == c.link.generation
                    && c.active
                    && (c.role.is_layer() || c.role == Role::Home)
                {
                    c.cancel_order();
                    if c.role == Role::Home && c.game_transition(visual.as_ref(), token, direction)
                    {
                        return;
                    }
                    let mode = match visual.as_ref().map(|visual| visual.kind) {
                        Some(MotionKind::Enter) => MotionPhase::Enter,
                        Some(MotionKind::HoldTask) => MotionPhase::HoldTask,
                        Some(MotionKind::RevealHome) => MotionPhase::RevealHome,
                        Some(MotionKind::ShrinkHome) => MotionPhase::ShrinkHome,
                        Some(MotionKind::ExpandFromHome) => MotionPhase::ExpandFromHome,
                        Some(MotionKind::ExpandTask) => MotionPhase::ExpandTask,
                        Some(MotionKind::Slide) => MotionPhase::Slide,
                        Some(MotionKind::LaunchWaiting) => MotionPhase::LaunchWaiting,
                        None => MotionPhase::Idle,
                    };
                    // A cancelled slide or Home transition requests a hold at its
                    // original endpoint. Reverse the same geometry and frame
                    // before acknowledging the new token.
                    if c.role == Role::Switcher
                        && mode == MotionPhase::HoldTask
                        && token != 0
                        && c.w.get_closing()
                        && visual
                            .as_ref()
                            .is_some_and(|v| match c.w.get_motion_mode() {
                                MotionPhase::ShrinkHome | MotionPhase::Slide => {
                                    v.source == c.w.get_origin_card().id.as_str()
                                }
                                MotionPhase::ExpandFromHome => v.source == "home",
                                _ => false,
                            })
                    {
                        c.exit_token = Some(token);
                        // Slint can advance between the last draw and Back. Rebase
                        // its eased trip to zero on the frame we actually drew.
                        let live = c.w.get_slide_progress();
                        c.w.set_return_scale(if live > 0. {
                            c.painted_travel / live
                        } else {
                            0.
                        });
                        c.w.set_motion_reversing(true);
                        c.w.window().request_redraw();
                        return;
                    }
                    // Back can arrive before the entry reaches the grid. Reverse
                    // the same geometry instead of flashing a fully settled grid.
                    if c.role == Role::Switcher
                        && c.w.get_motion_mode() == MotionPhase::Enter
                        && (c.w.get_enter_progress() < 1. || c.w.get_closing())
                        && visual.as_ref().is_some_and(|spec| match spec.kind {
                            MotionKind::ExpandTask => {
                                spec.anchor.as_deref() == Some(spec.source.as_str())
                                    && c.w.get_anchor_card().id.as_str() == spec.source.as_str()
                            }
                            MotionKind::RevealHome => {
                                spec.source == "home" && c.w.get_anchor_card().id.is_empty()
                            }
                            _ => false,
                        })
                    {
                        c.resume_task_grid(c.w.get_task_serial(), c.w.get_motion_mode());
                        c.exit_token = (token != 0).then_some(token);
                        c.layer_state(true, token != 0, 0);
                        c.w.set_motion_entered(token == 0);
                        c.w.window().request_redraw();
                        return;
                    }
                    if token == 0
                        && c.w.get_closing()
                        && c.w.get_motion_mode() == mode
                        && matches!(
                            mode,
                            MotionPhase::ExpandFromHome
                                | MotionPhase::ExpandTask
                                | MotionPhase::RevealHome
                        )
                    {
                        c.resume_task_grid(c.w.get_task_serial(), c.w.get_motion_mode());
                        c.exit_token = None;
                        c.w.set_motion_reversing(true);
                        c.layer_state(true, false, i32::from(direction));
                        return;
                    }
                    let rect = visual
                        .as_ref()
                        .and_then(|visual| visual.rect)
                        .filter(|rect| rect.fits());
                    let bounds = rect.unwrap_or(LaunchRect {
                        x: 460,
                        y: 920,
                        width: 80,
                        height: 80,
                    });
                    c.w.set_motion_x(f32::from(bounds.x) / 1000.);
                    c.w.set_motion_y(f32::from(bounds.y) / 1000.);
                    c.w.set_motion_width(f32::from(bounds.width) / 1000.);
                    c.w.set_motion_height(f32::from(bounds.height) / 1000.);
                    c.w.set_motion_anchored(rect.is_some());
                    c.painted_travel = 0.;
                    c.w.set_motion_reversing(false);
                    c.exit_token = (token != 0).then_some(token);
                    if c.role == Role::Home
                        && matches!(
                            mode,
                            MotionPhase::ExpandFromHome | MotionPhase::LaunchWaiting
                        )
                    {
                        if let Some(v) = visual {
                            let id = v.anchor.as_deref().unwrap_or_default();
                            let pix = c.art.task_art(&v.art, id, Size::Cover);
                            c.w.set_anchor_card(Line {
                                id: id.into(),
                                pix,
                                kind: if id.starts_with("app:") || id == "steam" {
                                    "task-icon"
                                } else {
                                    ""
                                }
                                .into(),
                                icon: match id {
                                    "files" => "folder",
                                    "steam" => "steam",
                                    _ => "gamepad",
                                }
                                .into(),
                                ..Default::default()
                            });
                            c.waiting_art = if mode == MotionPhase::LaunchWaiting {
                                v.art.clone()
                            } else {
                                String::new()
                            };
                        }
                    } else {
                        c.waiting_art.clear();
                    }
                    if c.role == Role::Switcher && !c.sidebar() {
                        let serial = c.w.get_task_serial();
                        c.w.set_task_serial(serial.wrapping_add(1));
                        c.invalidate_dialog_press();
                        c.w.set_hold_home(visual.as_ref().is_some_and(|v| v.source == "home"));
                        c.w.set_switcher_ready(true);
                        self.app.handle(c, event);
                        self.render();
                        self.c.resume_task_grid(serial, mode);
                    }
                    let c = &mut self.c;
                    c.w.set_motion_mode(mode);
                    c.w.set_motion_entered(mode == MotionPhase::Enter);
                    c.layer_state(true, c.exit_token.is_some(), i32::from(direction));
                    if mode == MotionPhase::HoldTask {
                        c.w.window().request_redraw();
                    }
                }
                return;
            }
            Action::Receive(Event::Ping(challenge)) => {
                c.send(Command::Pong(challenge));
                return;
            }
            Action::Receive(Event::Theme(t)) => {
                c.theme = t;
                window::theme(&c.w, &c.theme);
                event = Action::Render;
            }
            Action::Receive(Event::Status(status)) => {
                let publish = (status.keyboard_routing && !c.status.keyboard_routing)
                    || (status.observe_overlay_bounds && !c.status.observe_overlay_bounds);
                let auto_ended = c.status.auto_keyboard && !status.auto_keyboard;
                c.status = status;
                if auto_ended && c.edit.is_some() && !c.editor_manual && c.w.get_editor_keys() {
                    c.editor_keyboard(false);
                } else if publish && c.edit.is_some() {
                    c.publish_editor();
                }
                window::status(&c.w, &c.status);
                return;
            }
            Action::Receive(Event::Message(s)) => {
                c.message(&s);
                return;
            }
            Action::Receive(Event::Toast(t)) => {
                c.set_notice_banner(t);
                return;
            }
            Action::Receive(Event::VolumeIndicator(value)) => {
                if let Some(value) = value {
                    c.w.set_volume_percent(i32::from(value.percent.min(100)));
                    c.w.set_volume_muted(value.muted);
                }
                c.w.set_volume_visible(value.is_some());
                return;
            }
            Action::Receive(Event::Preview(state)) => {
                if !c.active || c.remote_suspended() {
                    return;
                }
                let Some(panel) = c.remote.as_mut() else {
                    return;
                };
                let reset = state.reset;
                let feedback_only = !state.reset
                    && panel
                        .editor
                        .as_ref()
                        .is_some_and(|e| e.state.active == state.active);
                if !panel.tune_preview(state) {
                    return;
                }
                if feedback_only {
                    // Preserve the live repeaters, gesture and field grants on telemetry.
                    let mut data = c.w.get_data();
                    if data.tunable {
                        panel
                            .editor
                            .as_ref()
                            .unwrap()
                            .feedback(&panel.page, &mut data.curve);
                        c.w.set_data(data);
                        return;
                    }
                }
                if reset {
                    c.invalidate_dialog_press();
                }
                event = Action::Render;
            }
            Action::Receive(Event::Navigate(n)) => event = Action::Nav(n),
            Action::Receive(Event::Adjusted(sequence)) => {
                if let Some(p) = &mut c.remote {
                    p.acknowledge_range(sequence);
                }
                event = Action::Render;
            }
            Action::Receive(Event::Activation {
                generation,
                active,
                visible,
                sidebar,
                ref task,
            }) => {
                let nested = c.role == Role::Switcher && active && sidebar;
                // Activation can precede the new task list and geometry. Keep
                // the layer clear until their matching transition arrives.
                let retain_hold = c.role == Role::Switcher
                    && c.active
                    && active
                    && !sidebar
                    && (c.w.get_motion_mode() == MotionPhase::HoldTask || c.w.get_returning_task());
                if c.role == Role::Switcher && (!active || !c.active) {
                    c.w.set_switcher_ready(false);
                }
                let sidebar_changed = c.w.get_nested_sidebar() != nested;
                if sidebar_changed {
                    c.reset_nested_sidebar(nested);
                }
                let switched = c.task != *task;
                let changed = generation != c.link.generation
                    || active != c.active
                    || switched
                    || sidebar_changed;
                if c.role == Role::Shell && (changed || !visible) && c.w.get_directions().shown {
                    c.hud.directions(&c.w, None);
                }
                if changed {
                    c.insertion = Default::default();
                    c.contacts.cancel_remote(&c.w);
                    c.cancel_tune();
                    c.cancel_picker_press();
                    if active {
                        if let Some(panel) = &mut c.remote {
                            panel.rearm_install();
                        }
                    }
                    c.w.invoke_cancel_popups();
                    c.cancel_order();
                    c.cancel_category_preview();
                    c.keyboard.reset();
                    if c.edit.is_some() {
                        c.words.clear(&c.w);
                        c.keyboard.render(&c.w);
                    }
                    if c.role == Role::Switcher {
                        c.w.set_task_serial(c.w.get_task_serial().wrapping_add(1));
                        c.w.set_task_start(Default::default());
                    }
                    c.input_epoch = c.input_epoch.saturating_add(1);
                    c.invalidate_dialog_press();
                    c.adjusting = None;
                    if let Some(p) = &mut c.remote {
                        p.reset_range();
                    }
                    if let Some(p) = &mut c.local {
                        p.reset_range();
                    }
                }
                if switched {
                    // Never publish a release for the outgoing editor under
                    // the successor's pending frame or input generation.
                    c.active = false;
                    self.app.switching_task(c, task);
                }
                c.link.generation = generation;
                c.active = active;
                c.w.set_scene_visible(visible);
                if !active && !visible {
                    c.art.suspend();
                }
                if switched {
                    // The outgoing wizard parks its own panels on Activation.
                    if c.role != Role::Import && !c.role.is_management() {
                        c.clear();
                        c.set_page(None);
                    }
                    c.task.clone_from(task);
                }
                let reset_motion = !retain_hold && (changed || !active || c.game_launch.is_none());
                if changed || reset_motion {
                    c.exit_token = None;
                }
                if reset_motion {
                    c.waiting_art.clear();
                    if c.role == Role::Home {
                        c.clear_game_launch();
                        c.w.set_anchor_card(Line::default());
                    }
                    c.w.set_motion_entered(false);
                    c.w.set_motion_reversing(false);
                    c.w.set_motion_mode(MotionPhase::Idle);
                    if c.role.is_layer() || c.role == Role::Home {
                        c.layer_state(active, false, 0);
                    } else {
                        c.w.set_active(active);
                    }
                }
                if changed && active && !switched && c.edit.is_some() {
                    c.publish_editor();
                    if matches!(
                        c.edit,
                        Some(Edit::Field {
                            conflicted: true,
                            ..
                        })
                    ) {
                        c.message(input::EDIT_CONFLICT);
                    }
                }
                if !active || switched {
                    if c.picker_active() {
                        c.clear();
                    }
                    c.adjusting = None;
                    if c.w.get_secret() {
                        c.end_edit();
                    }
                    if !active && c.w.get_floating_reader() {
                        c.local = None;
                        c.set_page(None);
                    }
                    if !active
                        && !visible
                        && matches!(
                            c.role,
                            Role::Home | Role::Switcher | Role::Import | Role::Files | Role::App(_)
                        )
                    {
                        let generation = c.link.generation;
                        slint::Timer::single_shot(Duration::from_secs(8), move || {
                            RT.with(|rt| {
                                if let Some(rt) = rt.borrow_mut().as_mut() {
                                    if !rt.c.active
                                        && !rt.c.w.get_scene_visible()
                                        && rt.c.link.generation == generation
                                    {
                                        let c = &mut rt.c;
                                        c.art.clear();
                                        c.w.set_hero(Default::default());
                                        c.w.set_previous(Default::default());
                                        c.w.set_grid_hero(Default::default());
                                        c.w.set_grid_previous(Default::default());
                                        c.w.set_grid(Default::default());
                                        c.w.set_gallery_items(Default::default());
                                        c.w.set_favorite_grid(Default::default());
                                        c.w.set_application_items(Default::default());
                                        c.w.set_featured(Default::default());
                                        c.w.set_data(Default::default());
                                        c.w.set_switcher_data(Default::default());
                                        c.w.set_dialog_data(Default::default());
                                        c.w.set_dropdown_data(Default::default());
                                        c.w.set_category_data(Default::default());
                                        c.w.set_detail_data(Default::default());
                                    }
                                }
                            });
                        });
                    }
                }
            }
            Action::Receive(Event::SuspendPage { revision }) => {
                if c.remote
                    .as_ref()
                    .is_some_and(|panel| panel.page.revision == revision)
                {
                    c.cancel_order();
                    c.cancel_tune();
                    c.revoke_page(revision);
                    if c.role == Role::App(ManagementKind::Gallery) {
                        self.app
                            .handle(c, Action::Receive(Event::SuspendPage { revision }));
                    }
                    c.input_epoch = c.input_epoch.saturating_add(1);
                    c.invalidate_dialog_press();
                    c.cancel_scroll(Surface::Sheet);
                    c.end_adjustment();
                    if let Some(panel) = &mut c.remote {
                        panel.reset_range();
                    }
                    if c.w.get_secret() {
                        c.end_edit();
                    }
                }
                return;
            }
            Action::Receive(Event::Patch(ref mut picker)) if c.role == Role::Files => {
                c.set_picker(picker.take());
            }
            // Import must attach the task's panels before resolving focus and edit continuity.
            Action::Receive(Event::Page(ref mut page)) if c.role != Role::Import => {
                let token = c.editor_token;
                let renew = c.role.is_management() && c.edit.is_some();
                if c.role.is_management() && page.is_none() {
                    if let Some(old) = &c.remote {
                        c.revoke_page(old.page.revision);
                    }
                }
                self.app.receive_page(c, page.take().map(|p| *p));
                // The page may have renewed or revoked the editor's field permit.
                if renew && token == c.editor_token && c.edit.is_some() {
                    c.publish_editor();
                }
                // The application can reconcile navigation such as the shell tab.
            }
            Action::Custom(ref s) if s == "LaunchBack" => {
                if !c.w.get_launch_visible() {
                    return;
                }
                event = Action::Nav(Nav::B);
            }
            Action::Custom(ref s) if s == "Home" && c.w.get_launch_visible() => {
                event = Action::Nav(Nav::Home);
            }
            _ => {}
        }
        if c.active && c.w.get_launch_visible() {
            match event {
                Action::Nav(Nav::B) => {
                    if c.w.get_launch_can_back() {
                        c.w.set_launch_can_back(false);
                        c.send(Command::Back);
                    }
                    return;
                }
                Action::Nav(Nav::Home) => {
                    c.send(Command::Home);
                    return;
                }
                Action::Receive(_) | Action::Render | Action::Resize | Action::WindowBlur => {}
                _ => return,
            }
        }
        if c.active
            && (c.w.get_closing() || c.w.get_motion_mode() == MotionPhase::LaunchWaiting)
            && (matches!(event, Action::Nav(Nav::B))
                || matches!(&event, Action::Custom(key) if key == "B"))
        {
            c.send(Command::Back);
            return;
        }
        if c.active
            && c.w.get_motion_mode() == MotionPhase::LaunchWaiting
            && !matches!(event, Action::Receive(_) | Action::Render | Action::Resize)
        {
            return;
        }
        if c.edit.is_some() && matches!(event, Action::WindowBlur | Action::Resize) {
            if matches!(event, Action::WindowBlur) {
                c.words.clear(&c.w);
                c.w.set_reveal_password(false);
                c.keyboard.reset();
            } else {
                c.keyboard.cancel_touch();
            }
            c.keyboard.render(&c.w);
        }
        if !c.active
            && c.role == Role::Shell
            && c.w.get_main_keyboard()
            && matches!(
                event,
                Action::Touch(..) | Action::Custom(_) | Action::WindowBlur
            )
        {
            self.app.handle(c, event);
            return;
        }
        if (!c.active || c.w.get_motion_busy())
            && !matches!(event, Action::Receive(_) | Action::Render | Action::Resize)
        {
            return;
        }
        if matches!(event, Action::OpenWarnings) {
            if c.status.has_warnings && c.w.get_warning_interactive() {
                c.send(Command::Open(Route::Warnings));
            }
            return;
        }
        c.pointer_action = matches!(
            event,
            Action::Click(_) | Action::Context(_) | Action::Custom(_)
        );
        // Only a distinct physical shortcut may bypass the new-dialog guard.
        // Pointer callbacks and A on a focused button also resolve to Y later.
        match event {
            Action::Nav(Nav::Y) if panel::fresh_y(&mut c.last_y, Instant::now()) => {
                y_press = Some(input::YPress::FreshShortcut);
            }
            Action::Nav(Nav::A | Nav::B | Nav::X) => c.last_y = None,
            _ => {}
        }
        let held = c.held_tune(&event);
        if let Some(ev) = c.filter(event, y_press) {
            if c.picker.is_some()
                && !matches!(
                    ev,
                    Action::Receive(_) | Action::Render | Action::Resize | Action::WindowBlur
                )
            {
                c.picker_input(ev);
            } else {
                self.app.handle(c, ev);
            }
        } else if held.is_some_and(|value| c.repaint_held(value)) {
            return;
        }
        let redraw = c.active
            || c.renders_underlay()
            || validate_hidden_home
            || matches!(c.role, Role::Bottom | Role::Shell);
        let next = self.browser_target();
        if browser != next {
            self.c.invalidate_dialog_press();
            self.invalidate_footer_press();
            if !browser
                .zip(next)
                .is_some_and(|(old, new)| old.keeps_scroll(new))
            {
                self.c.cancel_scroll(Surface::Sheet);
            }
        }
        if redraw {
            self.render();
        }
    }
    fn render(&mut self) {
        if self.c.role == Role::Import && self.render_transfer() {
            return;
        }
        let c = &mut self.c;
        c.art.begin_frame();
        let remote_modal = c.remote.as_ref().is_some_and(|p| p.page.dialog());
        let full = c.underlay.is_some() || c.remote.as_ref().is_some_and(|p| !p.page.dialog());
        let editor = c.underlay.as_ref().or(c.remote.as_ref()).is_some_and(|p| {
            p.page.device_map.is_some()
                || p.page.layout_library.is_some()
                || p.order.is_some()
                || matches!(
                    p.page.id.as_str(),
                    "layout.binding"
                        | "layout.options"
                        | "layout.stick"
                        | "layout.directions"
                        | "layout.instruction"
                        | "layout.recording"
                        | "layout.applications"
                )
        });
        c.w.set_show_detail(false);
        let sidebar = c.sidebar();
        c.w.set_floating_reader(
            sidebar && c.remote.as_ref().is_some_and(|p| p.page.floating_reader()),
        );
        c.w.set_wide_editor(editor);
        c.w.set_subpage(full && (c.role == Role::Home || c.role.is_management() || editor));
        let settings_preview = c.render_categories();
        let map_visible = c.render_device_map();
        self.app.render_underlay(c);
        let compact = sidebar && !editor;
        let gallery = c.role == Role::App(ManagementKind::Gallery) && c.remote.is_some();
        let mut footer = if !full || compact || gallery {
            self.app.render(c);
            c.base_hints.take()
        } else {
            None
        };
        let dropdown = c.local.as_ref().is_some_and(|p| p.choice.is_some());
        if c.w.get_dropdown() != dropdown {
            c.cancel_scroll(Surface::Sheet);
            c.invalidate_dialog_press();
            c.w.set_dropdown(dropdown);
        }
        let local_parent = c
            .local
            .as_mut()
            .and_then(|menu| menu.choice.as_mut())
            .and_then(|choice| choice.local_parent.as_deref_mut());
        let local_dialog = local_parent.is_some();
        if let Some(parent) = local_parent {
            c.w.set_dialog_data(parent.render(&mut c.art, &c.w, false, true, c.input_epoch));
        }
        c.w.set_dropdown_in_dialog(dropdown && (remote_modal || local_dialog));
        // Scroll bounds and Slint must reserve the same space for touch actions.
        // A popup must not move the list behind it.
        let reset = c.reset_hint();
        if compact && !remote_modal && !dropdown && !c.w.get_floating_reader() {
            c.w.set_sidebar_actions(c.remote.as_ref().is_some_and(|p| {
                matches!(p.page.style, Style::ControlCenter | Style::ControlDetail)
                    || reset.is_some()
                    || ((!c.w.get_on_rail() || p.page.style == Style::Feed)
                        && p.has_sidebar_footer_actions())
            }));
        }
        let mut dialog = remote_modal || local_dialog;
        let tuning = c.panel().is_some_and(Panel::tune_busy);
        let adjusting = c.adjusted_control().is_some()
            || c.panel()
                .is_some_and(|p| p.editor.as_ref().is_some_and(|e| e.adjusting()));
        c.w.set_backed_dialog(c.underlay.is_some());
        if let Some(parent) = c.underlay.as_mut().filter(|_| !map_visible && !gallery) {
            c.w.set_page(true);
            c.w.set_data(parent.render(&mut c.art, &c.w, compact, false, c.input_epoch));
        }
        if let Some(p) = &mut c.remote {
            if p.page.dialog() {
                if !local_dialog {
                    c.w.set_dialog_data(p.render(&mut c.art, &c.w, false, true, c.input_epoch));
                }
            } else if !settings_preview && !map_visible && !gallery {
                c.w.set_page(true);
                let mut data = p.render(
                    &mut c.art,
                    &c.w,
                    compact,
                    !compact || !c.w.get_on_rail(),
                    c.input_epoch,
                );
                data.editing = adjusting;
                c.w.set_data(data);
            }
        }
        if let Some(p) = &mut c.local {
            let data = p.render(&mut c.art, &c.w, false, true, c.input_epoch);
            if dropdown {
                c.w.set_dropdown_data(data);
            } else {
                dialog = true;
                c.w.set_dialog_data(data);
            }
        }
        if c.edit.is_some() {
            footer = Some(Vec::new());
        } else if dropdown {
            footer = Some(if compact && !dialog {
                Vec::new()
            } else {
                hint_rows(&[(Nav::B, "取消"), (Nav::A, "选择")])
            });
        } else if c.layout_rail_focused() && !dialog {
            footer = Some(c.layout_hints());
        } else if map_visible && !dialog {
            footer = Some(c.map_hints());
        } else if let Some((p, order)) = c.panel().and_then(|p| p.order.as_ref().map(|o| (p, o))) {
            let holding = order.holding();
            let mut rows = vec![hint(
                Nav::B,
                if holding { "取消移动" } else { "返回" },
                Emphasis::Normal,
                false,
            )];
            if !holding {
                if let Some(field) = p.field() {
                    rows.push(hint(
                        Nav::A,
                        order.label(p.index),
                        Emphasis::Normal,
                        field.disabled,
                    ));
                }
                if let Some((field, emphasis)) = p.footer(Nav::Y) {
                    rows.push(field_hint(Nav::Y, field, emphasis));
                }
            }
            if holding || order.can_grab(&p.page, p.index) {
                rows.push(hint(
                    Nav::X,
                    if holding { "放下" } else { "抓起" },
                    Emphasis::Primary,
                    false,
                ));
            }
            footer = Some(rows);
        } else if tuning {
            let mut rows = Vec::new();
            if let Some([x, y]) = c.panel().and_then(|p| p.editor.as_ref()?.pad_axes(&p.page)) {
                if x {
                    rows.push(hint(Nav::Left, "减小", Emphasis::Normal, false));
                    rows.push(hint(Nav::Right, "增大", Emphasis::Normal, false));
                }
                if y {
                    rows.push(hint(Nav::Up, "提高", Emphasis::Normal, false));
                    rows.push(hint(Nav::Down, "降低", Emphasis::Normal, false));
                }
                rows.push(hint(Nav::A, "完成", Emphasis::Normal, false));
                rows.push(hint(Nav::B, "退出调整", Emphasis::Normal, false));
            }
            footer = Some(rows);
        } else if let Some(p) = c.panel().filter(|_| !gallery || dialog) {
            let menu = p
                .field()
                .is_some_and(|f| !f.disabled && matches!(f.control, Control::Menu));
            if !compact || dialog || !c.w.get_on_rail() || p.page.style == Style::Feed {
                let mut rows = if compact && !dialog {
                    footer.take().unwrap_or_default()
                } else if c.adjustable_control().is_some() {
                    vec![hint(
                        Nav::A,
                        if adjusting { "完成" } else { "调整" },
                        Emphasis::Normal,
                        false,
                    )]
                } else {
                    Vec::new()
                };
                let mut add = |mut item: Hint| {
                    if item.key == "X" && reset.is_some() {
                        if let Some((field, _)) = p.footer(Nav::X) {
                            item.action = c
                                .focus_action("PageX", &field.key)
                                .unwrap_or_default()
                                .into();
                            item.key = "".into();
                            item.priority = true;
                        }
                    }
                    rows.retain(|old| old.key != item.key);
                    rows.push(item);
                };
                if !compact && !dialog && c.adjustable_control().is_some() {
                    add(hint(
                        Nav::A,
                        if adjusting { "完成" } else { "调整" },
                        Emphasis::Normal,
                        false,
                    ));
                    if adjusting {
                        add(hint(Nav::Left, "减小", Emphasis::Normal, false));
                        add(hint(Nav::Right, "增大", Emphasis::Normal, false));
                        add(hint(Nav::B, "退出调整", Emphasis::Normal, false));
                    }
                }
                if let Some(field) = p.field().filter(|_| !c.settings_categories_focused()) {
                    let caption = match field.control {
                        Control::Link => Some("进入"),
                        Control::Jump => Some("跳转"),
                        Control::Menu => Some("打开菜单"),
                        _ => None,
                    };
                    if let Some(caption) = caption {
                        add(hint(Nav::A, caption, Emphasis::Normal, field.disabled));
                    }
                }
                if p.page.capacity.is_some() || p.page.layout_library.is_some() {
                    if let Some(field) = p.field() {
                        let caption = match field.control {
                            Control::Choice { .. } => Some("选择"),
                            Control::Toggle(_) if p.page.layout_library.is_some() => Some("切换"),
                            Control::Action => Some("执行"),
                            _ => None,
                        };
                        if let Some(caption) = caption {
                            add(hint(Nav::A, caption, Emphasis::Normal, field.disabled));
                        }
                    }
                }
                if p.page.is_download_list() {
                    if let Some(field) = p.field() {
                        if matches!(field.control, Control::Download { .. }) {
                            add(hint(Nav::A, "详情", Emphasis::Normal, field.disabled));
                            add(hint(Nav::Y, "任务菜单", Emphasis::Normal, field.disabled));
                        }
                    } else if let Some((field, tone)) = p.focused_button().and_then(|n| p.footer(n))
                    {
                        add(hint(Nav::A, "确认", tone, field.disabled));
                    }
                } else if p.page.tabs {
                    if let Some(field) = p.field() {
                        if let (Control::Curve(curve), Some(editor)) = (&field.control, &p.editor) {
                            for (nav, label) in [(Nav::Left, "上一个"), (Nav::Right, "下一个")]
                            {
                                if editor.adjacent(curve, nav).is_some() {
                                    add(hint(nav, label, Emphasis::Normal, false));
                                }
                            }
                        }
                        let metadata = p.candidate_text(field);
                        let caption = match &field.control {
                            Control::Curve(_) => Some("调整"),
                            Control::Toggle(_) if p.editor.is_some() => Some("切换"),
                            Control::Text { .. } if p.text_candidates(field) => Some("选择"),
                            Control::Text { .. } => Some("编辑"),
                            Control::Choice { .. } => Some("选择"),
                            Control::Image(_) => Some("查看图片"),
                            Control::Read | Control::Path
                                if (p.page.game_preview.is_some() || p.page.sources > 0)
                                    && (!field.value.is_empty() || !field.detail.is_empty()) =>
                            {
                                Some("查看全文")
                            }
                            _ => None,
                        };
                        if let Some(caption) = caption {
                            add(hint(
                                Nav::A,
                                caption,
                                Emphasis::Normal,
                                field.disabled
                                    && !matches!(field.control, Control::Read | Control::Path),
                            ));
                        }
                        if metadata {
                            let mut edit = hint(Nav::X, "输入", Emphasis::Normal, false);
                            edit.priority = true;
                            add(edit);
                        }
                    }
                }
                for nav in [
                    Nav::B,
                    Nav::Select,
                    Nav::Lb,
                    Nav::Rb,
                    Nav::X,
                    Nav::Y,
                    Nav::Lt,
                ] {
                    if p.has_buttons() && matches!(nav, Nav::B | Nav::Y)
                        || compact && !p.sidebar_hint(nav)
                        || nav == Nav::Lt && p.page.style != Style::Feed
                        || nav == Nav::X && p.page.style == Style::Feed && !c.can_dismiss_notice()
                    {
                        continue;
                    }
                    let item = if let Some((field, emphasis)) = p.footer(nav) {
                        let visible = field.footer.is_some_and(|action| action.show_hint)
                            || (nav == Nav::X && reset.is_some());
                        (visible && !field.label.is_empty())
                            .then(|| field_hint(nav, field, emphasis))
                    } else if nav == Nav::B && (dialog || c.role == Role::Import) {
                        Some(hint(
                            nav,
                            if p.page.style == Style::Menu {
                                "关闭"
                            } else {
                                "返回"
                            },
                            Emphasis::Normal,
                            false,
                        ))
                    } else if nav == Nav::Y && menu && (!compact || dialog) {
                        Some(hint(nav, "菜单", Emphasis::Normal, false))
                    } else {
                        None
                    };
                    if let Some(item) = item {
                        add(item);
                    }
                }
                if let Some(mut reset) = reset {
                    reset.priority = true;
                    rows.retain(|old| old.key != reset.key);
                    rows.push(reset);
                }
                footer = Some(rows);
            }
        }
        if let Some(rows) = footer {
            if dialog && !dropdown {
                c.w.set_dialog_footer(!rows.is_empty());
            }
            render_hints(&c.w, rows);
        }
        let dialog_id = if dialog {
            let local = c.local.as_ref().and_then(|panel| match &panel.choice {
                Some(choice) => choice.local_parent.as_deref(),
                None => Some(panel),
            });
            local
                .or(c.remote.as_ref())
                .map(|p| format!("{}:{:?}:{}", local.is_some(), p.page.style, p.page.id))
        } else {
            None
        };
        c.show_dialog(dialog_id);
        c.render_picker();
        if c.role.is_layer() {
            c.notice_selection();
            c.refresh_banner_image();
        }
        if c.role == Role::Home && !c.w.get_closing() {
            if c.game_launch.is_some() {
                c.refresh_game_launch_art();
            }
            if c.w.get_motion_mode() == MotionPhase::LaunchWaiting {
                let mut card = c.w.get_anchor_card();
                if card.pix.size().width == 0 && !c.waiting_art.is_empty() {
                    card.pix = c
                        .art
                        .task_art(&c.waiting_art, card.id.as_str(), Size::Cover);
                    c.w.set_anchor_card(card);
                }
            } else {
                c.check_anchors();
            }
        }
        c.art.end_frame(c.active || c.w.get_scene_visible());
    }
}
