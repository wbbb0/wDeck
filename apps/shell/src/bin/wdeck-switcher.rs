#[path = "wdeck-switcher/memory.rs"]
mod memory;
#[path = "wdeck-switcher/preview.rs"]
mod preview;
#[path = "../sidebar.rs"]
mod sidebar;
use wdeck_protocol::*;
use wdeck_ui::{
    hints,
    scroll::{Axis, Surface},
    sync_rows, Action, Context, Line, OperationHint, SheetData, Size,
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
    previews: preview::Previews,
    memory: memory::Memory,
    cards: Vec<Card>,
    index: usize,
    scroll: f32,
    pitch: f32,
    pending: String,
    pending_run: Option<String>,
    pending_action: String,
    dragging: bool,
    transition: Option<MotionCards>,
}
struct MotionCards {
    source: Line,
    anchor: Line,
    index: i32,
    scroll: f32,
}
const TERMINATE: &str = "请求结束进程";
fn actionable_close(card: &Card) -> Option<&str> {
    (!card.close_label.is_empty()).then_some(card.close_label.as_str())
}
fn task_line(card: &Card, c: &mut Context) -> Line {
    Line {
        id: card.id.as_str().into(),
        title: card.title.as_str().into(),
        note: card.subtitle.as_str().into(),
        pix: c.image(&card.art, Size::Cover),
        kind: if card.id.starts_with("app:") {
            "task-icon"
        } else {
            ""
        }
        .into(),
        icon: match card.id.as_str() {
            "files" => "folder",
            "steam" => "steam",
            s if s.starts_with("import:") => "add",
            _ => "gamepad",
        }
        .into(),
        on: card.attention,
        ..Default::default()
    }
}
impl Switcher {
    fn begin_previews(&mut self, c: &mut Context) {
        self.previews.activate(true);
        c.w.set_preview_fade_task(Default::default());
        let _ = c.w.get_preview_progress();
        self.dragging = true;
    }

    fn cancel_pending(&mut self) {
        self.pending.clear();
        self.pending_run = None;
        self.pending_action.clear();
    }

    fn footer_hints(&self) -> [(Nav, &str); 4] {
        let selected = self.cards.get(self.index);
        [
            (Nav::Lt, "主页"),
            (Nav::X, selected.and_then(actionable_close).unwrap_or("")),
            (Nav::B, if self.cards.is_empty() { "返回" } else { "" }),
            (
                Nav::Y,
                if selected.is_some_and(|card| card.terminate_run.is_some()) {
                    "任务操作"
                } else {
                    ""
                },
            ),
        ]
    }

    fn with_preview(&self, mut line: Line, card: Option<&Card>) -> Line {
        line.value = self.memory.label(line.id.as_str()).into();
        line.snapshot = card
            .and_then(|card| self.previews.image(card))
            .unwrap_or_default();
        line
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
    fn close(&mut self, c: &mut Context, label: &str, run: Option<String>) {
        let Some(card) = self.cards.get(self.index) else {
            return;
        };
        self.pending = card.id.clone();
        self.pending_action = label.to_owned();
        self.pending_run = run;
        let note = if self.pending_run.is_some() {
            format!("{} · 未保存的进度可能丢失", card.title)
        } else {
            card.title.clone()
        };
        c.show(
            Page::new("close", format!("{label}？"))
                .note(note)
                .style(Style::Confirm)
                .fields([
                    Field::new("cancel", "取消").cancel(),
                    Field::new("confirm", label).confirm(if self.pending_run.is_some() {
                        Emphasis::Danger
                    } else {
                        Emphasis::Warning
                    }),
                ]),
        );
    }
    fn normal_close(&mut self, c: &mut Context) {
        if let Some(label) = self
            .cards
            .get(self.index)
            .and_then(actionable_close)
            .map(str::to_owned)
        {
            self.close(c, &label, None);
        }
    }
    fn task_menu(&mut self, c: &mut Context) {
        if let Some(card) = self
            .cards
            .get(self.index)
            .filter(|card| card.terminate_run.is_some())
        {
            self.pending = card.id.clone();
            self.pending_run = card.terminate_run.clone();
            c.show(
                Page::new("task-actions", "任务操作")
                    .style(Style::Menu)
                    .note(card.title.clone())
                    .fields([Field::new("terminate", TERMINATE).action()]),
            );
        }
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
        !self
            .cards
            .iter()
            .map(|card| &card.id)
            .eq(cards.iter().map(|card| &card.id))
    }

    fn handle(&mut self, c: &mut Context, event: Action) {
        if let Action::Receive(Event::Activation { active, .. }) = &event {
            let next = match (*active, c.sidebar()) {
                (false, _) => Presentation::Hidden,
                (true, true) => Presentation::Sidebar,
                (true, false) => Presentation::Tasks,
            };
            let previous = std::mem::replace(&mut self.presented, next);
            if previous == Presentation::Sidebar && next != Presentation::Sidebar {
                self.sidebar.close(c);
                c.w.set_sidebar_focus(wdeck_ui::SidebarFocus::Content);
            }
            if *active && (previous == Presentation::Sidebar || next == Presentation::Sidebar) {
                if previous == Presentation::Hidden {
                    self.begin_previews(c);
                }
                self.cancel_pending();
                self.transition = None;
                if next == Presentation::Sidebar {
                    self.sidebar.handle(c, event);
                }
                return;
            }
        }
        if self.presented == Presentation::Sidebar
            && !matches!(
                event,
                Action::Receive(Event::Tasks(_) | Event::TaskMemory(_))
            )
        {
            self.sidebar.handle(c, event);
            return;
        }
        match event {
            Action::Receive(Event::Transition { visual, .. }) => {
                self.transition = visual.map(|spec| {
                    let find = |id: &str| self.cards.iter().position(|card| card.id == id);
                    let source = find(&spec.source);
                    let anchor = spec.anchor.as_deref().and_then(find);
                    if spec.kind == MotionKind::Enter {
                        self.index = anchor.unwrap_or(0);
                        self.scroll = self.rows().reveal(self.scroll, self.index / 3);
                        self.dragging = true;
                    }
                    let mut line = |index: Option<usize>| {
                        index
                            .map(|i| task_line(&self.cards[i], c))
                            .unwrap_or_default()
                    };
                    MotionCards {
                        source: line(source),
                        anchor: line(anchor),
                        index: anchor.map_or(-1, |i| i as i32),
                        scroll: self.scroll,
                    }
                });
            }
            Action::Receive(Event::TaskMemory(entries)) => {
                c.w.set_memory(self.memory.update(entries));
            }
            Action::Receive(Event::Tasks(list)) => {
                let old = self.cards.get(self.index).map(|g| &g.id);
                self.index = list
                    .iter()
                    .position(|e| Some(&e.id) == old)
                    .unwrap_or_else(|| self.index.min(list.len().saturating_sub(1)));
                self.previews.reconcile(&list);
                self.cards = list;
                if !self.pending.is_empty()
                    && !self.cards.iter().any(|g| {
                        g.id == self.pending
                            && match &self.pending_run {
                                Some(run) => g.terminate_run.as_ref() == Some(run),
                                None => {
                                    !g.close_label.is_empty()
                                        && g.close_label == self.pending_action
                                }
                            }
                    })
                {
                    self.cancel_pending();
                    c.clear();
                }
            }
            Action::Receive(Event::Activation { active: false, .. }) => {
                self.memory = Default::default();
                c.w.set_memory(Default::default());
                self.previews.activate(false);
                c.w.set_preview_fade_task(Default::default());
                let _ = c.w.get_preview_progress();
                self.transition = None;
                c.w.set_origin_card(Line::default());
                c.w.set_anchor_card(Line::default());
                c.w.set_switcher_data(SheetData::default());
            }
            Action::Receive(Event::Activation { active: true, .. }) => {
                self.begin_previews(c);
                self.cancel_pending();
                self.transition = None;
                c.clear();
            }
            Action::Nav(Nav::A) => self.choose(c),
            Action::Nav(Nav::B | Nav::Home) => c.send(Command::Back),
            Action::Nav(Nav::X) => self.normal_close(c),
            Action::Nav(Nav::Y) => self.task_menu(c),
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
                    self.normal_close(c);
                }
            }
            Action::Change(id, _) if id == "terminate" => {
                let run = self.pending_run.take();
                if let Some(i) = self.cards.iter().position(|card| {
                    card.id == self.pending && card.terminate_run == run && run.is_some()
                }) {
                    self.index = i;
                    self.close(c, TERMINATE, run);
                }
            }
            Action::Change(id, _) if id == "confirm" => {
                let id = std::mem::take(&mut self.pending);
                if let Some(card) = self.cards.iter().find(|card| card.id == id) {
                    match self.pending_run.take() {
                        Some(run) if card.terminate_run.as_ref() == Some(&run) => {
                            c.send(Command::Terminate { id, run });
                        }
                        None if actionable_close(card) == Some(&self.pending_action) => {
                            c.send(Command::Close { id });
                        }
                        _ => {}
                    }
                }
            }
            Action::Custom(id) if id == "Exit" => c.send(Command::Back),
            _ => {}
        }
        self.index = self.index.min(self.cards.len().saturating_sub(1));
        self.scroll = self.rows().reveal(self.scroll, self.index / 3);
    }
    fn render_underlay(&mut self, c: &mut Context) {
        if let Some(task) = self.previews.update() {
            c.w.set_preview_fade_task(task.into());
            let _ = c.w.get_preview_progress();
        }
        self.pitch = (c.w.get_switcher_height().max(300.) / 2.).max(1.);
        let rows = self.rows().window(self.scroll, 1);
        let first = rows.start * 3;
        let lines = c.w.get_switcher_data().lines;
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
                .map(|card| self.with_preview(task_line(card, c), Some(card)))
                .collect(),
            |lines| data.lines = lines,
        );
        if let Some(card) = &self.transition {
            let preview = |line: &Line| {
                self.with_preview(
                    line.clone(),
                    self.cards.iter().find(|card| card.id == line.id.as_str()),
                )
            };
            c.w.set_origin_card(preview(&card.source));
            c.w.set_anchor_card(preview(&card.anchor));
            c.w.set_origin_index(card.index);
            c.w.set_origin_scroll(card.scroll);
        } else {
            c.w.set_origin_card(Line::default());
            c.w.set_anchor_card(Line::default());
            c.w.set_origin_index(-1);
            c.w.set_origin_scroll(0.);
        }
        c.w.set_switcher_data(data);
        if self.presented == Presentation::Sidebar {
            sync_rows(
                c.w.get_switcher_hints(),
                self.footer_hints()
                    .into_iter()
                    .filter_map(|(nav, label)| OperationHint::new(nav, label).render())
                    .collect(),
                |rows| c.w.set_switcher_hints(rows),
            );
        }
    }

    fn render(&mut self, c: &mut Context) {
        if self.presented == Presentation::Sidebar {
            self.sidebar.render(c);
        } else {
            hints(&c.w, &self.footer_hints());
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
    fn normal_window_close_never_becomes_a_process_signal_on_timeout() {
        let mut card = Card {
            close_label: "关闭窗口".into(),
            ..Default::default()
        };
        assert_eq!(actionable_close(&card), Some("关闭窗口"));
        card.terminate_run = Some("this-run-only".into());
        assert_eq!(actionable_close(&card), Some("关闭窗口"));
        card.close_label.clear();
        assert_eq!(actionable_close(&card), None);
        card.terminate_run = None;
        assert_eq!(actionable_close(&card), None);
    }
}
