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
    dialog: Option<TaskDialog>,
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

fn has_task_actions(card: &Card) -> bool {
    card.pause_run.is_some() || card.terminate_run.is_some()
}

#[derive(PartialEq, Eq)]
struct TaskActions {
    close: Option<String>,
    terminate: Option<String>,
    pause: Option<(String, bool)>,
}

impl TaskActions {
    fn for_card(card: &Card) -> Self {
        Self {
            close: actionable_close(card).map(str::to_owned),
            terminate: card.terminate_run.clone(),
            pause: card.pause_run.clone().map(|run| (run, !card.paused)),
        }
    }

    fn matches(&self, card: &Card) -> bool {
        self.close.as_deref() == actionable_close(card)
            && self.terminate == card.terminate_run
            && self.pause.as_ref().map(|(run, _)| run) == card.pause_run.as_ref()
            && self
                .pause
                .as_ref()
                .is_none_or(|(_, pause)| *pause != card.paused)
    }

    fn page(&self, card: &Card) -> Page {
        let mut page = Page::new("task-actions", "任务操作")
            .style(Style::Menu)
            .note(&card.title);
        if let Some((_, pause)) = &self.pause {
            let mut field = Field::new(
                "task.pause",
                if *pause {
                    "暂停运行"
                } else {
                    "恢复后台运行"
                },
            )
            .action();
            if *pause && card.foreground {
                field = field.note("暂停当前游戏后返回主页");
            }
            page.push(field);
        }
        if let Some(label) = &self.close {
            page.push(Field::new("task.close", label).action());
        }
        if self.terminate.is_some() {
            page.push(Field::new("task.terminate", TERMINATE).action());
        }
        page
    }
}

enum CloseAction {
    Normal(String),
    Terminate(String),
}

impl CloseAction {
    fn page(&self, card: &Card) -> Page {
        let (label, note, emphasis) = match self {
            Self::Normal(label) => (label.as_str(), card.title.clone(), Emphasis::Warning),
            Self::Terminate(_) => (
                TERMINATE,
                format!("{} · 未保存的进度可能丢失", card.title),
                Emphasis::Danger,
            ),
        };
        Page::new("task-confirm", format!("{label}？"))
            .note(note)
            .style(Style::Confirm)
            .fields([
                Field::new("task.cancel", "取消").cancel(),
                Field::new("task.confirm", label).confirm(emphasis),
            ])
    }

    fn matches(&self, card: &Card) -> bool {
        match self {
            Self::Normal(label) => actionable_close(card) == Some(label.as_str()),
            Self::Terminate(run) => card.terminate_run.as_deref() == Some(run.as_str()),
        }
    }

    fn command(self, id: String) -> Command {
        match self {
            Self::Normal(_) => Command::Close { id },
            Self::Terminate(run) => Command::Terminate { id, run },
        }
    }
}

enum TaskDialog {
    Menu { id: String, actions: TaskActions },
    Confirm { id: String, action: CloseAction },
}

enum Submission {
    Confirm(usize, CloseAction),
    Send(Command),
}

impl TaskDialog {
    fn matches(&self, card: &Card) -> bool {
        match self {
            Self::Menu { id, actions } => card.id == *id && actions.matches(card),
            Self::Confirm { id, action } => card.id == *id && action.matches(card),
        }
    }

    fn submit(self, cards: &[Card], key: &str) -> Option<Submission> {
        let index = cards.iter().position(|card| self.matches(card))?;
        match self {
            Self::Menu { id, actions } => match key {
                "task.pause" => {
                    let (run, paused) = actions.pause?;
                    Some(Submission::Send(Command::Pause { id, run, paused }))
                }
                "task.close" => Some(Submission::Confirm(
                    index,
                    CloseAction::Normal(actions.close?),
                )),
                "task.terminate" => Some(Submission::Confirm(
                    index,
                    CloseAction::Terminate(actions.terminate?),
                )),
                _ => None,
            },
            Self::Confirm { id, action } if key == "task.confirm" => {
                Some(Submission::Send(action.command(id)))
            }
            _ => None,
        }
    }
}

fn task_line(card: &Card, c: &mut Context) -> Line {
    Line {
        id: card.id.as_str().into(),
        title: card.title.as_str().into(),
        note: card.subtitle.as_str().into(),
        pix: c.image(&card.art, Size::Cover),
        details: card.pause_run.is_some(),
        kind: if card.paused {
            "task-paused"
        } else if card.id.starts_with("app:") {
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

    fn footer_hints(&self) -> [(Nav, &str); 5] {
        let selected = self.cards.get(self.index);
        [
            (Nav::Lt, "主页"),
            (Nav::X, selected.and_then(actionable_close).unwrap_or("")),
            (Nav::B, if self.cards.is_empty() { "返回" } else { "" }),
            (
                Nav::Y,
                if selected.is_some_and(has_task_actions) {
                    "任务操作"
                } else {
                    ""
                },
            ),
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
    fn confirm_close(&mut self, c: &mut Context, action: CloseAction) {
        let Some(card) = self.cards.get(self.index) else {
            return;
        };
        c.show(action.page(card));
        self.dialog = Some(TaskDialog::Confirm {
            id: card.id.clone(),
            action,
        });
    }
    fn normal_close(&mut self, c: &mut Context) {
        if let Some(label) = self
            .cards
            .get(self.index)
            .and_then(actionable_close)
            .map(str::to_owned)
        {
            self.confirm_close(c, CloseAction::Normal(label));
        }
    }
    fn task_menu(&mut self, c: &mut Context) {
        if let Some(card) = self
            .cards
            .get(self.index)
            .filter(|card| has_task_actions(card))
        {
            let actions = TaskActions::for_card(card);
            c.show(actions.page(card));
            self.dialog = Some(TaskDialog::Menu {
                id: card.id.clone(),
                actions,
            });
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
                if self.dialog.take().is_some() {
                    c.clear();
                }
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
                if self
                    .dialog
                    .as_ref()
                    .is_some_and(|dialog| !self.cards.iter().any(|card| dialog.matches(card)))
                {
                    self.dialog = None;
                    c.clear();
                }
            }
            Action::Receive(Event::Activation { active: false, .. }) => {
                if self.dialog.take().is_some() {
                    c.clear();
                }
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
                self.dialog = None;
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
                    if self.cards[i].pause_run.is_some() {
                        self.task_menu(c);
                    } else {
                        self.normal_close(c);
                    }
                }
            }
            Action::Dismiss => self.dialog = None,
            Action::Change(key, _) => {
                match self
                    .dialog
                    .take()
                    .and_then(|dialog| dialog.submit(&self.cards, &key))
                {
                    Some(Submission::Confirm(index, action)) => {
                        self.index = index;
                        self.confirm_close(c, action);
                    }
                    Some(Submission::Send(command)) => c.send(command),
                    None => {}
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

    #[test]
    fn pause_menu_binds_to_the_run_and_shown_state() {
        let mut card = Card {
            id: "game".into(),
            pause_run: Some("game-run".into()),
            ..Default::default()
        };
        let menu = |card: &Card| TaskDialog::Menu {
            id: card.id.clone(),
            actions: TaskActions::for_card(card),
        };
        assert!(has_task_actions(&card));
        assert!(matches!(
            menu(&card).submit(std::slice::from_ref(&card), "task.pause"),
            Some(Submission::Send(Command::Pause { id, run, paused: true }))
                if id == "game" && run == "game-run"
        ));
        let stale = menu(&card);
        card.paused = true;
        assert!(stale
            .submit(std::slice::from_ref(&card), "task.pause")
            .is_none());
        assert!(matches!(
            menu(&card).submit(std::slice::from_ref(&card), "task.pause"),
            Some(Submission::Send(Command::Pause { paused: false, .. }))
        ));
        let stale = menu(&card);
        card.pause_run = Some("new-run".into());
        assert!(stale.submit(&[card], "task.pause").is_none());
    }

    #[test]
    fn close_confirmation_and_pause_use_separate_actions() {
        let card = Card {
            id: "game".into(),
            close_label: "关闭窗口".into(),
            terminate_run: Some("terminate-run".into()),
            pause_run: Some("pause-run".into()),
            ..Default::default()
        };
        let cards = [card];
        let menu = || TaskDialog::Menu {
            id: cards[0].id.clone(),
            actions: TaskActions::for_card(&cards[0]),
        };
        assert!(menu().submit(&cards, "task.confirm").is_none());
        let confirm = |key| {
            let Some(Submission::Confirm(_, action)) = menu().submit(&cards, key) else {
                panic!("expected close confirmation");
            };
            TaskDialog::Confirm {
                id: cards[0].id.clone(),
                action,
            }
        };
        assert!(confirm("task.terminate")
            .submit(&cards, "task.pause")
            .is_none());
        assert!(confirm("task.terminate")
            .submit(&cards, "task.cancel")
            .is_none());
        assert!(matches!(
            confirm("task.terminate").submit(&cards, "task.confirm"),
            Some(Submission::Send(Command::Terminate { run, .. })) if run == "terminate-run"
        ));
        assert!(matches!(
            confirm("task.close").submit(&cards, "task.confirm"),
            Some(Submission::Send(Command::Close { .. }))
        ));
    }
}
