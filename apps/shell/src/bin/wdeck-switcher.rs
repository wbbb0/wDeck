#[path = "wdeck-switcher/memory.rs"]
mod memory;
#[path = "wdeck-switcher/preview.rs"]
mod preview;
#[path = "../sidebar.rs"]
mod sidebar;
use wdeck_protocol::*;
use wdeck_ui::{
    scroll::{Axis, Surface},
    slint::{ComponentHandle, Image},
    sync_rows, Action, Context, Line, OperationHint, SheetData,
};

fn main() -> anyhow::Result<()> {
    wdeck_ui::run(Role::Switcher, Switcher::default())
}
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Presentation {
    #[default]
    Hidden,
    Tasks,
    Sidebar,
}

#[derive(Default)]
struct Switcher {
    sidebar: sidebar::Sidebar,
    presented: Presentation,
    sidebar_synced: bool,
    previews: preview::Previews,
    shield: Option<PreviewShield>,
    memory: memory::Memory,
    cards: Vec<Card>,
    index: usize,
    scroll: f32,
    pitch: f32,
    dialog: TaskDialog,
    dragging: bool,
    transition: Option<MotionCards>,
}
struct MotionCards {
    kind: MotionKind,
    source: MotionCard,
    anchor: MotionCard,
    index: i32,
}

impl MotionCards {
    fn find(&self, id: &str) -> Option<&MotionCard> {
        [&self.source, &self.anchor]
            .into_iter()
            .find(|card| !id.is_empty() && card.line.id.as_str() == id)
    }

    fn reconcile(&mut self, cards: &[Card]) {
        // Once retired, the old motion cannot claim a newly added card.
        if self.index >= 0 {
            self.index = cards
                .iter()
                .position(|card| self.anchor.same_task(card))
                .map_or(-1, |i| i as i32);
        }
        for pin in [&mut self.source, &mut self.anchor] {
            if pin.preview.is_some() && !cards.iter().any(|card| pin.matches(card)) {
                pin.preview = None;
                pin.line.snapshot = Image::default();
            }
        }
    }

    fn forget(&mut self, id: &str) {
        for pin in [&mut self.source, &mut self.anchor] {
            if id.is_empty() || pin.line.id.as_str() == id {
                pin.preview = None;
                pin.line.snapshot = Image::default();
            }
        }
    }
}

#[derive(Default)]
struct MotionCard {
    line: Line,
    preview: Option<WindowPreview>,
    run: Option<String>,
}

fn run_id(card: &Card) -> Option<&str> {
    match &card.close {
        Some(TaskClose::EndGame { run }) => Some(run),
        _ => card.pause_run.as_deref(),
    }
}

impl MotionCard {
    fn frozen(card: &Card, previous: Option<&MotionCards>, previews: &preview::Previews) -> Self {
        let previous = previous.and_then(|motion| motion.find(&card.id));
        let snapshot = previous
            .filter(|pin| pin.matches(card))
            .map(|pin| pin.line.snapshot.clone())
            .or_else(|| previews.image(card))
            .unwrap_or_default();
        Self {
            line: Line {
                snapshot,
                ..task_line(card)
            },
            preview: card.preview.clone(),
            run: run_id(card).map(str::to_owned),
        }
    }

    fn same_task(&self, card: &Card) -> bool {
        self.line.id.as_str() == card.id.as_str() && self.run.as_deref() == run_id(card)
    }

    fn matches(&self, card: &Card) -> bool {
        self.same_task(card) && self.preview == card.preview
    }
}

struct TaskConfirmation {
    id: String,
    action: TaskClose,
}

impl TaskConfirmation {
    fn note<'a>(&self, card: &'a Card) -> &'a str {
        if matches!(self.action, TaskClose::Internal { .. }) && !card.close_note.is_empty() {
            &card.close_note
        } else {
            &card.title
        }
    }

    fn page(&self, card: &Card) -> Page {
        self.action.confirmation(self.note(card), true)
    }

    fn matches(&self, card: &Card) -> bool {
        self.id == card.id && card.close.as_ref() == Some(&self.action)
    }

    fn refresh(&self, c: &mut Context, previous: &[Card], card: &Card) {
        if !matches!(self.action, TaskClose::Internal { .. }) {
            return;
        }
        let note = self.note(card);
        let Some(panel) = c.local.as_mut().filter(|p| p.page.note != note) else {
            return;
        };
        if previous
            .iter()
            .any(|old| old.id == card.id && old.title == card.title)
        {
            // Keep focus and the original guard across a count change.
            note.clone_into(&mut panel.page.note);
        } else {
            c.show(self.page(card));
        }
    }

    fn submit(self, cards: &[Card], key: &str) -> Option<Command> {
        if key != "task.confirm" || !cards.iter().any(|card| self.matches(card)) {
            return None;
        }
        Some(Command::Close {
            id: self.id,
            action: self.action,
        })
    }
}

#[derive(Default)]
enum TaskDialog {
    #[default]
    None,
    Confirm(TaskConfirmation),
    Windows {
        offset: usize,
        id: String,
        revision: u64,
        request: u64,
    },
    Stale {
        painted: i32,
    },
}

fn pause_hint(card: &Card) -> Option<&'static str> {
    card.pause_run.as_ref()?;
    Some(if card.paused {
        "恢复后台运行"
    } else {
        "暂停运行"
    })
}

// Preserve the end of the installation name when a shared prefix fills
// the card. The renderer decides whether the unabridged title already fits.
fn task_title_tail(card: &Card) -> &str {
    if !matches!(card.close, Some(TaskClose::Internal { .. })) {
        return "";
    }
    let Some((_, name)) = card.title.split_once(" · ") else {
        return "";
    };
    let start = name.char_indices().rev().nth(2).map_or(0, |(i, _)| i);
    &name[start..]
}

fn task_line(card: &Card) -> Line {
    Line {
        id: card.id.as_str().into(),
        title: card.title.as_str().into(),
        title_tail: task_title_tail(card).into(),
        note: card.subtitle.as_str().into(),
        details: card.close.is_some(),
        kind: if card.ending {
            "task-ending"
        } else if card.paused {
            "task-paused"
        } else {
            ""
        }
        .into(),
        icon: match card.id.as_str() {
            "files" => "folder",
            "steam" => "steam",
            _ if card.icon_revision.is_some() => "file",
            s if s.starts_with("import:") => "add",
            _ => "gamepad",
        }
        .into(),
        on: card.attention,
        ..Default::default()
    }
}
impl Switcher {
    fn footer_hints(&self) -> [(Nav, &str); 6] {
        let selected = self.cards.get(self.index);
        [
            (Nav::Lt, "主页"),
            (
                Nav::Select,
                if selected.is_some_and(|card| card.windows.is_some()) {
                    "选择窗口"
                } else {
                    ""
                },
            ),
            (
                Nav::X,
                selected
                    .and_then(|card| card.close.as_ref())
                    .map_or("", TaskClose::label),
            ),
            (Nav::B, if self.cards.is_empty() { "返回" } else { "" }),
            (Nav::Y, selected.and_then(pause_hint).unwrap_or("")),
            (
                Nav::A,
                if selected.is_some_and(|card| card.paused) {
                    "恢复并切回"
                } else {
                    ""
                },
            ),
        ]
    }

    fn forget_preview(&mut self, id: &str) {
        self.sidebar_synced = false;
        self.previews.forget(id);
        for card in &mut self.cards {
            if id.is_empty() || id == card.id {
                card.preview = None;
            }
        }
        if let Some(motion) = &mut self.transition {
            motion.forget(id);
        }
    }

    fn update_previews(&mut self) {
        // Consume completions even while hidden, including revocations for
        // which the capture slot must drain before the shield is acknowledged.
        if self.previews.update(&self.cards) {
            self.sidebar_synced = false;
        }
    }

    fn finish_shield(&mut self, c: &mut Context) {
        if !self.previews.capturing_files() {
            if let Some(request) = self.shield.take() {
                c.send(Command::PrivateSurface(Privacy::Cleared(request)));
            }
        }
    }

    fn with_preview(&self, card: &Card) -> Line {
        // The moving card and its grid counterpart share one frame across
        // their visibility handoff, including when both show the placeholder.
        let pin = self
            .transition
            .as_ref()
            .and_then(|motion| motion.find(&card.id))
            .filter(|pin| pin.matches(card));
        let snapshot = pin
            .map(|pin| pin.line.snapshot.clone())
            .or_else(|| self.previews.image(card))
            .unwrap_or_default();
        let (value, compact) = self.memory.label(&card.id);
        Line {
            value: value.into(),
            compact_value: compact.into(),
            snapshot,
            ..task_line(card)
        }
    }

    fn set_transition(&mut self, visual: Option<TransitionSpec>) {
        self.transition = visual.map(|spec| {
            let find = |id: &str| self.cards.iter().position(|card| card.id == id);
            let source = find(&spec.source);
            let anchor = spec.anchor.as_deref().and_then(find);
            if spec.kind == MotionKind::Enter {
                self.index = anchor.unwrap_or(0);
                self.scroll = self.rows().reveal(self.scroll, self.index / 3);
                self.dragging = true;
            }
            let freeze = |index: Option<usize>| {
                index
                    .map(|i| {
                        MotionCard::frozen(&self.cards[i], self.transition.as_ref(), &self.previews)
                    })
                    .unwrap_or_default()
            };
            MotionCards {
                kind: spec.kind,
                source: freeze(source),
                anchor: freeze(anchor),
                index: anchor.map_or(-1, |i| i as i32),
            }
        });
    }

    fn rows(&self) -> Axis {
        Axis::new(self.cards.len().div_ceil(3), 2.)
    }

    fn scroll_by(&mut self, pixels: f32) -> bool {
        self.dragging = true;
        let old = self.scroll;
        let rows = self.rows();
        self.scroll = rows.clamp(old + pixels / self.pitch.max(1.));
        self.index = (rows.follow(self.scroll, self.index / 3) * 3 + self.index % 3)
            .min(self.cards.len().saturating_sub(1));
        self.scroll != old
    }

    fn choose(&self, c: &mut Context) {
        if let Some(card) = self.cards.get(self.index) {
            c.send(Command::Switch {
                id: card.id.clone(),
            });
        }
    }
    fn request_windows(&mut self, c: &mut Context, offset: usize) {
        if self.presented != Presentation::Tasks
            || !matches!(self.dialog, TaskDialog::None)
            || c.w.get_closing()
            || self.transition.is_some()
        {
            return;
        }
        let Some(card) = self.cards.get(self.index) else {
            return;
        };
        let Some(revision) = card.windows else { return };
        let id = card.id.clone();
        let request = c.next_surface_token();
        self.dialog = TaskDialog::Windows {
            id: id.clone(),
            offset,
            revision,
            request,
        };
        c.show(
            Page::new("task-windows", "选择窗口")
                .style(Style::Dialog)
                .fields([Field::new("loading", "正在读取…").off(true)]),
        );
        c.send(Command::TaskWindows {
            id,
            offset,
            revision,
            request,
        });
    }

    fn invalidate_dialog(&mut self, c: &mut Context) {
        self.dialog = TaskDialog::Stale {
            painted: c.w.get_painted_dialog_context(),
        };
        c.clear();
    }

    fn confirm_close(&mut self, c: &mut Context) {
        if matches!(self.dialog, TaskDialog::Confirm(_)) {
            return;
        }
        let Some(card) = self.cards.get(self.index) else {
            return;
        };
        let Some(action) = card.close.clone() else {
            return;
        };
        let dialog = TaskConfirmation {
            id: card.id.clone(),
            action,
        };
        c.show(dialog.page(card));
        self.dialog = TaskDialog::Confirm(dialog);
    }
    fn toggle_pause(&self, c: &mut Context) {
        let Some(card) = self.cards.get(self.index) else {
            return;
        };
        let Some(run) = card.pause_run.clone() else {
            return;
        };
        c.send(Command::Pause {
            id: card.id.clone(),
            run,
            paused: !card.paused,
        });
    }

    fn targets_changed(&self, cards: &[Card]) -> bool {
        !self
            .cards
            .iter()
            .map(|card| (&card.id, &card.close, card.windows, run_id(card)))
            .eq(cards
                .iter()
                .map(|card| (&card.id, &card.close, card.windows, run_id(card))))
    }
}
impl wdeck_ui::Application for Switcher {
    fn scroll(&mut self, surface: Surface, pixels: f32) -> bool {
        surface == Surface::Switcher && self.scroll_by(pixels)
    }

    fn scroll_target_changed(&self, event: &Event) -> bool {
        let Event::Tasks(cards) = event else {
            return false;
        };
        self.targets_changed(cards)
    }

    fn handle(&mut self, c: &mut Context, event: Action) {
        match event {
            Action::Receive(Event::ReadPreview(proof)) => {
                self.previews.authorize(proof);
                return;
            }
            Action::Receive(Event::CapturePreview {
                id,
                source,
                allow_implicit_normal,
            }) => {
                self.previews
                    .capture(id, source, allow_implicit_normal, &self.cards);
                return;
            }
            Action::Receive(Event::ForgetPreview { id }) => {
                self.forget_preview(&id);
                self.render_underlay(c);
                return;
            }
            Action::Receive(Event::ShieldPreview(request)) => {
                self.forget_preview("files");
                // Hidden/standby clients skip normal painting. Retire the
                // model's copies too, including any reversing transition.
                self.render_underlay(c);
                self.shield = Some(request);
                self.finish_shield(c);
                return;
            }
            Action::Render => {
                if let Some(proof) = self.previews.frozen() {
                    c.send(Command::PrivateSurface(Privacy::Frozen(proof)));
                }
                self.update_previews();
                self.finish_shield(c);
                return;
            }
            Action::Custom(ref action) if action == "MotionSettled" => {
                if !c.w.get_closing()
                    && self
                        .transition
                        .as_ref()
                        .is_some_and(|motion| match motion.kind {
                            MotionKind::Enter => {
                                c.w.get_motion_entered() && c.w.get_enter_progress() >= 1.
                            }
                            MotionKind::ExpandTask | MotionKind::RevealHome => {
                                c.w.get_motion_reversing() && c.w.get_slide_progress() <= 0.
                            }
                            _ => false,
                        })
                {
                    self.transition = None;
                }
                return;
            }
            _ => {}
        }
        if let Action::Receive(Event::Activation {
            active, generation, ..
        }) = &event
        {
            self.sidebar_synced = false;
            let next = match (*active, c.sidebar()) {
                (false, _) => Presentation::Hidden,
                (true, true) => Presentation::Sidebar,
                (true, false) => Presentation::Tasks,
            };
            let previous = std::mem::replace(&mut self.presented, next);
            // Keep the last painted grid under the sidebar. Every other
            // handoff retires both the meter and labels as one snapshot.
            if next == Presentation::Hidden
                || (previous == Presentation::Sidebar && next == Presentation::Tasks)
                || (previous == next && self.memory.stale(*generation))
            {
                self.memory = Default::default();
                c.w.set_memory(Default::default());
            }
            if previous == Presentation::Sidebar && next != Presentation::Sidebar {
                self.sidebar.close(c);
            }
            if *active && (previous == Presentation::Sidebar || next == Presentation::Sidebar) {
                if previous == Presentation::Hidden {
                    self.dragging = true;
                }
                if matches!(
                    std::mem::take(&mut self.dialog),
                    TaskDialog::Confirm(_) | TaskDialog::Windows { .. }
                ) {
                    c.clear();
                }
                self.transition = None;
                if next == Presentation::Sidebar {
                    self.sidebar.handle(c, event);
                }
                return;
            }
        }
        if self.presented != Presentation::Tasks
            && matches!(event, Action::Receive(Event::TaskMemory { .. }))
        {
            return;
        }
        if self.presented == Presentation::Sidebar
            && !matches!(event, Action::Receive(Event::Tasks(_)))
        {
            self.sidebar.handle(c, event);
            return;
        }
        if let TaskDialog::Stale { painted } = self.dialog {
            // A queued dialog action must not switch to or pause the replacement.
            // End this guard when the uncovered grid has actually been drawn.
            if c.w.get_painted_dialog_context() != painted {
                self.dialog = TaskDialog::None;
            } else if matches!(event, Action::Nav(Nav::A | Nav::Y)) {
                return;
            }
        }
        match event {
            Action::Receive(Event::Transition { visual, .. }) => {
                if matches!(self.dialog, TaskDialog::Windows { .. }) {
                    self.dialog = TaskDialog::None;
                    c.clear();
                }
                self.set_transition(visual);
            }
            Action::Receive(Event::TaskMemory {
                generation,
                entries,
                system,
            }) => {
                self.sidebar_synced = false;
                c.w.set_memory(self.memory.update(generation, entries, system));
            }
            Action::Receive(Event::TaskWindows {
                request,
                revision,
                more,
                choices,
            }) => {
                let TaskDialog::Windows {
                    request: token,
                    revision: rev,
                    offset,
                    ..
                } = self.dialog
                else {
                    return;
                };
                if token != request || rev != revision {
                    return;
                }
                if choices.is_empty() {
                    self.invalidate_dialog(c);
                } else {
                    let mut page = Page::new("task-windows", "选择窗口")
                        .style(Style::Dialog)
                        .fields(
                            choices
                                .into_iter()
                                .map(|(key, label)| Field::new(key.to_string(), label).action()),
                        );
                    if offset > 0 {
                        page.push(Field::new("previous", "上一页").action());
                    }
                    if more {
                        page.push(Field::new("next", "下一页").action());
                    }
                    c.show(page);
                }
            }
            Action::Receive(Event::Tasks(list)) => {
                self.sidebar_synced = false;
                if self.targets_changed(&list) {
                    self.memory.reconcile(&self.cards, &list);
                    if self.presented == Presentation::Tasks {
                        let context = c.w.get_dialog_context();
                        c.w.set_dialog_context(context.wrapping_add(1));
                    }
                }
                let old = self.cards.get(self.index).map(|g| &g.id);
                self.index = list
                    .iter()
                    .position(|e| Some(&e.id) == old)
                    .unwrap_or_else(|| self.index.min(list.len().saturating_sub(1)));
                self.previews.reconcile(&list);
                if let Some(motion) = &mut self.transition {
                    motion.reconcile(&list);
                }
                if let TaskDialog::Confirm(dialog) = &self.dialog {
                    if let Some(card) = list.iter().find(|card| dialog.matches(card)) {
                        dialog.refresh(c, &self.cards, card);
                    } else {
                        self.invalidate_dialog(c);
                    }
                } else if matches!(&self.dialog, TaskDialog::Windows {id, revision, ..}
                    if !list.get(self.index).is_some_and(|c| c.id == *id && c.windows == Some(*revision)))
                {
                    self.invalidate_dialog(c);
                }
                self.cards = list;
            }
            Action::Receive(Event::Activation { active: false, .. }) => {
                if matches!(
                    std::mem::take(&mut self.dialog),
                    TaskDialog::Confirm(_) | TaskDialog::Windows { .. }
                ) {
                    c.clear();
                }
                self.transition = None;
                c.w.set_origin_card(Line::default());
                c.w.set_anchor_card(Line::default());
                c.w.set_switcher_data(SheetData::default());
            }
            Action::Receive(Event::Activation { active: true, .. }) => {
                self.dragging = true;
                self.dialog = TaskDialog::None;
                c.clear();
            }
            Action::Nav(Nav::A) => self.choose(c),
            Action::Nav(Nav::Select) => self.request_windows(c, 0),
            Action::Nav(Nav::B | Nav::Home) => c.send(Command::Back),
            Action::Nav(Nav::X) => self.confirm_close(c),
            Action::Nav(Nav::Y) => self.toggle_pause(c),
            Action::Nav(Nav::Down) if self.index / 3 + 1 < self.cards.len().div_ceil(3) => {
                self.index += 3
            }
            Action::Nav(Nav::Up) => self.index = self.index.saturating_sub(3),
            Action::Nav(Nav::Right) if self.index % 3 != 2 => self.index += 1,
            Action::Nav(Nav::Left) if !self.index.is_multiple_of(3) => self.index -= 1,
            Action::Nav(Nav::Lt) => c.send(Command::ShowHome),
            Action::Wheel(_, dy) => {
                self.index = if dy < 0. {
                    self.index + 3
                } else {
                    self.index.saturating_sub(3)
                }
            }
            Action::Click(id) => {
                if let Some(i) = self.cards.iter().position(|x| x.id == id) {
                    self.index = i;
                    self.choose(c);
                }
            }
            Action::Context(id) => {
                if let Some(i) = self.cards.iter().position(|x| x.id == id) {
                    self.index = i;
                    self.confirm_close(c);
                }
            }
            Action::Dismiss => self.dialog = TaskDialog::None,
            Action::Change(key, _) => match std::mem::take(&mut self.dialog) {
                TaskDialog::Confirm(dialog) => {
                    if let Some(command) = dialog.submit(&self.cards, &key) {
                        c.send(command);
                    }
                }
                TaskDialog::Windows {
                    id,
                    offset,
                    revision,
                    ..
                } => match key.as_str() {
                    "previous" => self.request_windows(c, offset.saturating_sub(TASK_WINDOW_PAGE)),
                    "next" => self.request_windows(c, offset.saturating_add(TASK_WINDOW_PAGE)),
                    _ => {
                        if let Ok(key) = key.parse() {
                            c.send(Command::ChooseWindow { id, revision, key });
                        }
                    }
                },
                _ => {}
            },
            Action::Custom(id) if id == "Exit" => c.send(Command::Back),
            _ => {}
        }
        self.index = self.index.min(self.cards.len().saturating_sub(1));
        self.scroll = self.rows().reveal(self.scroll, self.index / 3);
    }
    fn render_underlay(&mut self, c: &mut Context) {
        self.sync_underlay(&c.w.clone_strong(), |card| c.task_icon(card));
    }

    fn render(&mut self, c: &mut Context) {
        if self.presented == Presentation::Sidebar {
            self.sidebar.render(c);
        } else {
            c.set_base_hints(&self.footer_hints());
        }
    }
}

impl Switcher {
    fn sync_underlay(&mut self, w: &wdeck_ui::Deck, mut icon: impl FnMut(&Card) -> Option<Image>) {
        // Nested sidebar navigation changes only the foreground panel.
        // Reuse the live model, never a second copy of its sensitive images.
        let pitch = w.get_switcher_row_height().max(1.);
        let stable =
            self.presented == Presentation::Sidebar && self.transition.is_none() && !self.dragging;
        if stable && self.sidebar_synced && self.pitch == pitch {
            return;
        }
        let mut pending = false;
        let mut decorate = |mut line: Line, card: &Card| {
            if line.snapshot.size().width == 0 && card.icon_revision.is_some() {
                if let Some(image) = icon(card) {
                    line.pix = image;
                } else {
                    pending = true;
                }
            }
            line
        };
        self.pitch = pitch;
        let rows = self.rows().window(self.scroll, 1);
        let first = rows.start * 3;
        let lines = w.get_switcher_data().lines;
        let mut data = SheetData {
            lines: lines.clone(),
            focus: self.index as i32,
            offset: first as i32,
            total: self.cards.len() as i32,
            scroll: self.scroll,
            ease: !std::mem::take(&mut self.dragging),
            ..Default::default()
        };
        sync_rows(
            lines,
            self.cards[first..(rows.end * 3).min(self.cards.len())]
                .iter()
                .map(|card| decorate(self.with_preview(card), card))
                .collect(),
            |lines| data.lines = lines,
        );
        if let Some(card) = &self.transition {
            let mut motion =
                |pin: &MotionCard| match self.cards.iter().find(|card| pin.matches(card)) {
                    Some(card) => decorate(pin.line.clone(), card),
                    None => pin.line.clone(),
                };
            if w.get_origin_index() != card.index || w.get_switcher_data().scroll != self.scroll {
                w.set_task_start(w.get_painted_task());
            }
            w.set_origin_card(motion(&card.source));
            w.set_anchor_card(motion(&card.anchor));
            w.set_origin_index(card.index);
        } else {
            w.set_origin_card(Line::default());
            w.set_anchor_card(Line::default());
            w.set_origin_index(-1);
        }
        self.sidebar_synced = stable && !pending;
        w.set_switcher_data(data);
        if self.presented == Presentation::Sidebar {
            sync_rows(
                w.get_switcher_hints(),
                self.footer_hints()
                    .into_iter()
                    .filter_map(|(nav, label)| OperationHint::new(nav, label).render())
                    .collect(),
                |rows| w.set_switcher_hints(rows),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scroll_follows_visible_cards_and_clamps_at_both_ends() {
        let mut switcher = Switcher {
            cards: vec![Card::default(); 19],
            index: 2,
            pitch: 180.,
            ..Default::default()
        };
        assert!(switcher.scroll_by(270.));
        assert_eq!(switcher.scroll, 1.5);
        assert_eq!(switcher.index, 8);
        assert!(switcher.scroll_by(20_000.));
        assert_eq!(switcher.scroll, 5.);
        assert_eq!(switcher.index, 17);
        assert!(!switcher.scroll_by(240.));
        assert!(switcher.scroll_by(-20_000.));
        assert_eq!(switcher.scroll, 0.);
        assert_eq!(switcher.index, 5);
        assert!(!switcher.scroll_by(-240.));
    }

    #[test]
    fn retarget_only_the_original_uninterrupted_task() {
        let game = Card {
            id: "game".into(),
            pause_run: Some("first".into()),
            ..Default::default()
        };
        let other = Card {
            id: "app".into(),
            ..Default::default()
        };
        let motion = || MotionCards {
            kind: MotionKind::Enter,
            source: MotionCard::default(),
            anchor: MotionCard {
                line: task_line(&game),
                run: game.pause_run.clone(),
                ..Default::default()
            },
            index: 0,
        };
        let mut entry = motion();
        entry.reconcile(&[other.clone(), game.clone()]);
        assert_eq!(entry.index, 1);
        entry.reconcile(&[other]);
        entry.reconcile(std::slice::from_ref(&game));
        assert_eq!(entry.index, -1);
        let mut entry = motion();
        entry.reconcile(&[Card {
            pause_run: Some("second".into()),
            ..game
        }]);
        assert_eq!(entry.index, -1);
    }

    #[test]
    fn pause_hint_depends_on_permission_and_state_not_focus() {
        let mut card = Card {
            pause_run: Some("game-run".into()),
            ..Default::default()
        };
        assert_eq!(pause_hint(&card), Some("暂停运行"));
        card.foreground = true;
        assert_eq!(pause_hint(&card), Some("暂停运行"));
        card.paused = true;
        assert_eq!(pause_hint(&card), Some("恢复后台运行"));
        card.pause_run = None;
        assert_eq!(pause_hint(&card), None);
    }

    #[test]
    fn task_title_keeps_the_public_name_and_never_promotes_a_draft_path() {
        let mut card = Card {
            id: "app:one".into(),
            title: "存档管理 · 星海 Chronicle · 第二章".into(),
            close: Some(TaskClose::Internal {
                label: "关闭".into(),
            }),
            ..Default::default()
        };
        let line = task_line(&card);
        assert_eq!(line.title.as_str(), card.title);
        assert_eq!(line.title_tail.as_str(), "第二章");
        card.title = "游戏管理 · 海".into();
        assert_eq!(task_title_tail(&card), "海");
        card.id = "import:draft".into();
        card.close = None;
        card.title = "导入 · 草稿".into();
        card.subtitle = "/private/draft".into();
        let line = task_line(&card);
        assert_eq!(line.title.as_str(), card.title);
        assert!(line.title_tail.is_empty());
    }

    #[test]
    fn a_live_close_note_does_not_replace_the_internal_action_or_card_title() {
        let action = TaskClose::Internal {
            label: "关闭".into(),
        };
        let mut card = Card {
            id: "app:downloads".into(),
            title: "下载管理".into(),
            close: Some(action.clone()),
            ..Default::default()
        };
        let dialog = TaskConfirmation {
            id: card.id.clone(),
            action: action.clone(),
        };
        assert_eq!(dialog.page(&card).note, card.title);
        let switcher = Switcher {
            cards: vec![card.clone()],
            ..Default::default()
        };
        for n in [3, 1, 0] {
            card.close_note = format!("下载管理 · {n} 项下载将暂停");
            assert_eq!(task_line(&card).title.as_str(), card.title);
            assert_eq!(dialog.page(&card).note, card.close_note);
            assert!(!switcher.targets_changed(std::slice::from_ref(&card)));
        }
        assert!(matches!(
            dialog.submit(&[card], "task.confirm"),
            Some(Command::Close { action: sent, .. }) if sent == action
        ));
    }

    #[test]
    fn close_confirmation_requires_the_same_card_and_action() {
        let run = |run: &str| TaskClose::EndGame { run: run.into() };
        let mut card = Card {
            id: "game".into(),
            title: "游戏".into(),
            close_note: "unrelated".into(),
            close: Some(run("run-1")),
            ..Default::default()
        };
        let confirmation = || TaskConfirmation {
            id: "game".into(),
            action: run("run-1"),
        };
        assert_eq!(confirmation().page(&card).note, "游戏 · 未保存的进度将丢失");
        let cards = std::slice::from_ref(&card);
        assert!(confirmation().submit(cards, "task.cancel").is_none());
        assert!(matches!(
            confirmation().submit(cards, "task.confirm"),
            Some(Command::Close { id, action }) if id == "game" && action == run("run-1")
        ));
        card.id = "other".into();
        assert!(!confirmation().matches(&card));
        card.id = "game".into();
        card.close = Some(run("run-2"));
        assert!(confirmation().submit(&[card], "task.confirm").is_none());
    }
}
