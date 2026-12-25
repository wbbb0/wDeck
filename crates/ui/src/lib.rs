//! Shared display, input semantics and UI primitives. Application state stays in
//! the four front ends, persistent state belongs to the session.
pub mod browser;
mod images;
mod input;
pub mod keyboard;
mod layout;
mod panel;
pub mod scroll;
mod transport;
pub mod uri;
mod window;
pub use images::Size;
pub use panel::Panel;
pub use slint;
pub use wdeck_protocol as protocol;
pub use window::run;
slint::include_modules!();

use images::Cache;
use keyboard::Keyboard;
use scroll::{Contact, Fling, Phase, Surface};
use slint::{ComponentHandle, Model, ModelRc, SharedString};
use std::{
    cell::RefCell,
    collections::HashMap,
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
    styled_hints(
        w,
        items
            .iter()
            .map(|&(nav, text)| (nav, text, Emphasis::Normal, false)),
    );
}

/// Disabled shortcuts stay discoverable, but cannot be clicked. Pass the
/// same availability condition to the corresponding input handler.
pub fn styled_hints<'a>(w: &Deck, items: impl IntoIterator<Item = (Nav, &'a str, Emphasis, bool)>) {
    sync_rows(
        w.get_hints(),
        items
            .into_iter()
            .filter(|(_, s, _, _)| !s.is_empty())
            .map(|(n, s, tone, disabled)| hint(n, s, tone, disabled))
            .collect(),
        |rows| w.set_hints(rows),
    );
}

fn hint(nav: Nav, label: &str, tone: Emphasis, disabled: bool) -> Hint {
    Hint {
        key: nav.name().into(),
        label: label.into(),
        action: format!("{nav:?}").into(),
        disabled,
        tone: match tone {
            Emphasis::Normal => HintTone::Normal,
            Emphasis::Primary => HintTone::Primary,
            Emphasis::Warning => HintTone::Warning,
            Emphasis::Danger => HintTone::Danger,
        },
    }
}

pub trait Application: 'static {
    fn handle(&mut self, c: &mut Context, event: Action);
    fn render(&mut self, c: &mut Context);
    /// Apply a drag or animation step, returning whether the viewport moved.
    fn scroll(&mut self, _surface: Surface, _delta: f32) -> bool {
        false
    }
    fn finish_scroll(&mut self, _surface: Surface) {}
    fn scroll_target_changed(&self, _event: &Event) -> bool {
        false
    }
}
pub enum Action {
    Receive(Event),
    Nav(Nav),
    Tab(usize),
    Click(String),
    Context(String),
    Change(String, String),
    Range(String, f32),
    Custom(String),
    Gesture(String, f32, f32),
    Wheel(f32, f32),
    Scroll(Surface, Phase),
    ScrollTick,
    StopScroll,
    ScrollPress,
    WindowBlur,
    Key(usize, bool),
    Touch(String, f32, f32),
    Resize,
    Render,
    Dismiss,
}
pub enum Edit {
    Field {
        revision: u64,
        key: String,
        remote: bool,
    },
    Custom(String),
}
/// Preserve the item across live reordering. Returning from a detail view
/// after removal prefers a neighbor in the previous reading order.
struct Bookmark {
    current: String,
    neighbors: [Option<String>; 2],
}
impl Bookmark {
    fn capture(panel: &Panel) -> Option<Self> {
        if matches!(panel.page.style, Style::Reader | Style::Menu) {
            return None;
        }
        let current = panel.field()?.key.clone();
        let neighbors = if panel.page.style == Style::Feed {
            [Some(panel.index + 1), panel.index.checked_sub(1)].map(|i| {
                i.and_then(|n| panel.page.fields.get(n))
                    .map(|f| f.key.clone())
            })
        } else {
            [None, None]
        };
        Some(Self { current, neighbors })
    }
    fn restore(&self, page: &Page) -> Option<String> {
        std::iter::once(&self.current)
            .chain(self.neighbors.iter().flatten())
            .find(|key| {
                page.fields
                    .iter()
                    .any(|f| f.key == **key && f.footer.is_none())
            })
            .cloned()
    }
}
pub struct Context {
    pub w: Deck,
    pub role: Role,
    pub active: bool,
    adjusting: Option<input::Adjustment>,
    input_epoch: u64,
    pub task: String,
    pub keyboard: Keyboard,
    pub remote: Option<Panel>,
    underlay: Option<Panel>,
    pub local: Option<Panel>,
    link: Link,
    art: Cache,
    edit: Option<Edit>,
    editor_limit: usize,
    memory: HashMap<String, Bookmark>,
    exit_token: Option<u64>,
    msg_timer: slint::Timer,
    pub current_toast: Option<Toast>,
    scroll_timer: slint::Timer,
    contact: Option<Contact>,
    fling: Option<(Surface, Fling)>,
    pub theme: Theme,
    pub status: Status,
}
impl Context {
    // Hidden layers have no visible children reading these lazy bindings.
    // Resolve both endpoints, including a reset while hidden, so the next
    // frame interpolates from the previous shape even on first activation.
    fn layer_state(&self, active: bool, closing: bool, direction: i32) {
        let sample = || {
            let _ = self.w.get_layer_progress();
            let _ = self.w.get_slide_progress();
        };
        sample();
        self.w.set_active(active);
        self.w.set_closing(closing);
        self.w.set_direction(direction);
        sample();
    }

    pub fn start_scroll(&mut self, surface: Surface, speed: f32) -> bool {
        if !self.active || self.theme.reduced {
            return false;
        }
        let Some(fling) = Fling::new(speed, Instant::now()) else {
            return false;
        };
        self.fling = Some((surface, fling));
        self.scroll_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(16),
            || dispatch(Action::ScrollTick),
        );
        true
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

    pub fn send(&mut self, cmd: Command) {
        self.link.send(cmd);
    }
    pub fn image(&mut self, path: &str, size: Size) -> slint::Image {
        self.art.get(path, size)
    }
    pub fn dimensions(&self) -> (f32, f32) {
        (self.w.get_view_w().max(600.), self.w.get_view_h().max(300.))
    }
    pub fn message(&self, s: &str) {
        self.w.set_message(s.into());
        let weak = self.w.as_weak();
        self.msg_timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(3400),
            move || {
                if let Some(w) = weak.upgrade() {
                    w.set_message("".into());
                }
            },
        );
    }
    pub fn show(&mut self, page: Page) {
        self.local = Some(Panel::new(page));
    }
    pub fn clear(&mut self) {
        self.local = None;
        self.end_edit();
    }
    pub fn busy(&self) -> bool {
        self.local.is_some() || self.remote.is_some() || self.edit.is_some()
    }
    pub fn edit(&mut self, key: &str, title: &str, initial: &str, limit: usize, secret: bool) {
        self.editor(title, initial, limit, secret, Edit::Custom(key.into()));
    }
    fn editor(&mut self, title: &str, initial: &str, limit: usize, secret: bool, edit: Edit) {
        self.edit = Some(edit);
        self.editor_limit = limit;
        self.w.set_secret(secret);
        self.keyboard = Keyboard::default();
        self.keyboard.show(&self.w);
        self.w.set_editor_title(title.into());
        self.w
            .set_value(if secret { "".into() } else { initial.into() });
        self.w.set_editing(true);
    }
    fn end_edit(&mut self) {
        self.edit = None;
        self.w.set_value("".into());
        self.w.set_secret(false);
        self.w.set_editing(false);
    }
    pub fn set_page(&mut self, p: Option<Page>) {
        if let Some(old) = self.remote.as_ref() {
            if let Some(bookmark) = Bookmark::capture(old) {
                if self.memory.len() > 128 {
                    self.memory.clear();
                }
                self.memory.insert(old.page.id.clone(), bookmark);
            }
            if p.as_ref()
                .is_none_or(|new| new.id != old.page.id || new.revision != old.page.revision)
            {
                if let Some(choice) = self.local.as_mut().and_then(|p| p.choice.as_mut()) {
                    if let Some(revision) = old
                        .renewed_edit(p.as_ref(), &choice.field, choice.revision)
                        .filter(|_| choice.remote)
                    {
                        choice.revision = revision;
                    } else {
                        self.local = None;
                    }
                }
                if let Some(Edit::Field {
                    remote: true,
                    revision,
                    key,
                }) = self.edit.as_mut()
                {
                    if let Some(current) = old.renewed_edit(p.as_ref(), key, *revision) {
                        *revision = current;
                    } else {
                        self.end_edit();
                    }
                }
            }
        }
        // Item menus and nested confirmations keep the parent sheet visible,
        // but only the top page owns a live input capability.
        if p.as_ref().is_some_and(|p| p.style == Style::Menu)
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
        if let Some(mut p) = p {
            if p.cursor.is_empty() && self.remote.as_ref().is_none_or(|v| v.page.id != p.id) {
                if let Some(key) = self.memory.get(&p.id).and_then(|b| b.restore(&p)) {
                    p.cursor = key;
                }
            }
            let keep_focus = self.scrolling(Surface::Sheet)
                || self
                    .contact
                    .as_ref()
                    .is_some_and(|c| c.surface == Surface::Sheet);
            let panel = self.remote.get_or_insert_with(Panel::default);
            let cursor = (keep_focus && p.id == panel.page.id && p.cursor == panel.page.cursor)
                .then(|| std::mem::take(&mut p.cursor));
            panel.replace(p);
            if let Some(cursor) = cursor {
                panel.page.cursor = cursor;
            }
        } else {
            self.remote = None;
        }
        if self.adjusted_control().is_none() {
            self.adjusting = None;
        }
    }
    pub fn panel(&self) -> Option<&Panel> {
        self.local.as_ref().or(self.remote.as_ref())
    }
    pub fn panel_mut(&mut self) -> Option<&mut Panel> {
        self.local.as_mut().or(self.remote.as_mut())
    }
    fn keeps_scroll_page(&self, next: Option<&Page>) -> bool {
        match (self.remote.as_ref(), next) {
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
        p.render(
            &mut self.art,
            &self.w,
            self.role == Role::Shell,
            focused,
            self.input_epoch,
        )
    }
}

struct Runtime {
    app: Box<dyn Application>,
    c: Context,
}
thread_local! { static RT:RefCell<Option<Runtime>>=const { RefCell::new(None) }; }

fn dispatch(action: Action) {
    RT.with(|slot| {
        let Ok(mut guard) = slot.try_borrow_mut() else {
            // Slint may emit another callback during focus or layout. Queue
            // the callback instead of taking a recursive mutable borrow.
            slint::Timer::single_shot(Duration::ZERO, move || dispatch(action));
            return;
        };
        if let Some(rt) = guard.as_mut() {
            rt.handle(action);
        }
    });
}
fn images_ready() {
    RT.with(|slot| {
        if let Some(rt) = slot.borrow_mut().as_mut() {
            if rt.c.art.step() && rt.c.active {
                rt.render();
            }
        }
    });
}
impl Runtime {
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
        if surface == Surface::Sheet && self.c.panel().is_some() {
            self.c.pan_sheet(delta, true)
        } else {
            self.app.scroll(surface, delta)
        }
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
                let moved = self.scroll(surface, delta);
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
                    .take()
                    .filter(|p| p.surface == surface && p.moved)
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
            if moved && again {
                return true;
            }
        }
        self.stop_scroll()
    }

    fn handle(&mut self, event: Action) {
        let scrolled = match event {
            Action::Scroll(surface, phase) if self.c.active => self.scroll_contact(surface, phase),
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

    fn handle_action(&mut self, mut event: Action) {
        let scrolling = self.c.contact.is_some() || self.c.fling.is_some();
        match &event {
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
                if scrolling && self.app.scroll_target_changed(event) =>
            {
                self.stop_scroll();
            }
            Action::Receive(
                Event::Tabs { .. }
                | Event::OpenPath(_)
                | Event::Pick { .. }
                | Event::Browse(_)
                | Event::LocationsChanged,
            )
            | Action::Nav(_)
            | Action::Receive(Event::Navigate(_))
            | Action::Tab(_)
            | Action::Key(..)
            | Action::Wheel(..)
            | Action::Resize
            | Action::Click(_)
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
        match event {
            Action::Receive(Event::Exit) => {
                let _ = slint::quit_event_loop();
                return;
            }
            Action::Receive(Event::Hello { .. }) => return,
            Action::Receive(Event::Transition {
                generation,
                token,
                ref destination,
                direction,
            }) => {
                if generation == c.link.generation && c.active && c.role.is_layer() {
                    c.exit_token = (!destination.is_empty()).then_some(token);
                    c.layer_state(true, c.exit_token.is_some(), i32::from(direction));
                    if c.role == Role::Switcher {
                        self.app.handle(c, event);
                        self.render();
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
                c.status = status;
                window::status(&c.w, &c.status);
                return;
            }
            Action::Receive(Event::Message(s)) => {
                c.message(&s);
                return;
            }
            Action::Receive(Event::Toast(t)) => {
                c.w.set_toast(t.as_ref().map_or("", |x| &x.title).into());
                c.w.set_toast_body(t.as_ref().map_or("", |x| &x.body).into());
                c.current_toast = t;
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
                ref task,
            }) => {
                let switched = c.task != *task;
                if generation != c.link.generation || active != c.active || switched {
                    c.input_epoch = c.input_epoch.saturating_add(1);
                    c.adjusting = None;
                    if let Some(p) = &mut c.remote {
                        p.reset_range();
                    }
                    if let Some(p) = &mut c.local {
                        p.reset_range();
                    }
                }
                c.link.generation = generation;
                c.active = active;
                c.task = task.clone();
                c.exit_token = None;
                if c.role.is_layer() {
                    c.layer_state(active, false, 0);
                } else {
                    c.w.set_active(active);
                }
                if !active || switched {
                    c.adjusting = None;
                    if c.w.get_secret() || switched {
                        c.end_edit();
                    }
                    if switched {
                        c.local = None;
                        c.set_page(None);
                    }
                    if !active
                        && !visible
                        && matches!(
                            c.role,
                            Role::Home | Role::Switcher | Role::Import | Role::Files
                        )
                    {
                        let generation = c.link.generation;
                        slint::Timer::single_shot(Duration::from_secs(8), move || {
                            RT.with(|rt| {
                                if let Some(rt) = rt.borrow_mut().as_mut() {
                                    if !rt.c.active && rt.c.link.generation == generation {
                                        let c = &mut rt.c;
                                        c.art.clear();
                                        c.w.set_hero(Default::default());
                                        c.w.set_previous(Default::default());
                                        c.w.set_grid_hero(Default::default());
                                        c.w.set_grid_previous(Default::default());
                                        c.w.set_grid(Default::default());
                                        c.w.set_favorite_grid(Default::default());
                                        c.w.set_application_items(Default::default());
                                        c.w.set_recent(Default::default());
                                        c.w.set_data(Default::default());
                                        c.w.set_dialog_data(Default::default());
                                    }
                                }
                            });
                        });
                    }
                }
            }
            Action::Receive(Event::Page(ref mut page)) => {
                c.set_page(page.take().map(|p| *p));
                // The application can reconcile navigation such as the shell tab.
            }
            Action::Custom(ref s) if s == "ClearMessage" => {
                c.w.set_message("".into());
                return;
            }
            Action::Custom(ref s) if s == "Toast" => {
                if let Some(t) = &c.current_toast {
                    c.send(Command::Notice {
                        id: t.id.clone(),
                        revision: t.generation,
                    })
                }
                return;
            }
            _ => {}
        }
        if (!c.active || c.w.get_closing())
            && !matches!(event, Action::Receive(_) | Action::Render | Action::Resize)
        {
            return;
        }
        if let Some(ev) = c.filter(event) {
            self.app.handle(c, ev);
        }
        if c.active || c.role == Role::Bottom || c.role == Role::Shell {
            self.render();
        }
    }
    fn render(&mut self) {
        let c = &mut self.c;
        let remote_modal = c.remote.as_ref().is_some_and(|p| p.page.dialog());
        let full = c.underlay.is_some() || c.remote.as_ref().is_some_and(|p| !p.page.dialog());
        c.w.set_subpage(full && c.role == Role::Home);
        if !full || c.role == Role::Shell {
            self.app.render(c);
        }
        let compact = c.role == Role::Shell;
        let mut dialog = remote_modal;
        let adjusting = c.adjusted_control().is_some();
        c.w.set_backed_dialog(c.underlay.is_some());
        if let Some(parent) = &mut c.underlay {
            c.w.set_page(true);
            c.w.set_data(parent.render(&mut c.art, &c.w, compact, false, c.input_epoch));
        }
        if let Some(p) = &mut c.remote {
            if p.page.dialog() {
                c.w.set_dialog_data(p.render(&mut c.art, &c.w, false, true, c.input_epoch));
            } else {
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
            dialog = true;
            c.w.set_dialog_data(p.render(&mut c.art, &c.w, false, true, c.input_epoch));
        }
        c.w.set_modal(dialog);
        if c.edit.is_some() {
            let mut actions = vec![
                (Nav::B, "取消"),
                (Nav::A, "按键"),
                (Nav::X, "退格"),
                (Nav::Rb, "切换大小写"),
                (Nav::Y, "确定"),
            ];
            if !c.w.get_secret() {
                actions.insert(3, (Nav::Lt, "粘贴"));
            }
            hints(&c.w, &actions);
        } else if let Some(p) = c.panel() {
            let primary = if p.field().is_none_or(|f| f.disabled) {
                ""
            } else if p
                .field()
                .is_some_and(|f| matches!(f.control, Control::Menu))
            {
                "操作"
            } else if p.page.style == Style::Feed {
                "查看"
            } else {
                "选择"
            };
            if p.has_buttons() {
                hints(&c.w, &[]);
            } else if !compact
                || dialog
                || (!adjusting
                    && !c.w.get_on_rail()
                    && (p
                        .field()
                        .is_some_and(|f| matches!(f.control, Control::Menu))
                        || matches!(p.page.style, Style::Feed | Style::Reader)
                        || [Nav::B, Nav::X, Nav::Y]
                            .into_iter()
                            .any(|nav| p.footer(nav).is_some())))
            {
                let command = |nav, fallback| {
                    p.footer(nav)
                        .map_or((nav, fallback, Emphasis::Normal, false), |(f, tone)| {
                            (nav, f.label.as_str(), tone, f.disabled)
                        })
                };
                styled_hints(
                    &c.w,
                    [
                        command(Nav::B, "返回"),
                        (Nav::A, primary, Emphasis::Normal, false),
                        command(Nav::Lb, ""),
                        command(Nav::X, ""),
                        command(Nav::Y, ""),
                    ],
                );
            }
        }
    }
}
