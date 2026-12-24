use wdeck_protocol::*;
use wdeck_ui::{
    hints,
    scroll::{Axis, Surface},
    sync_rows, Action, Context, Line, SheetData, Size,
};

fn main() -> anyhow::Result<()> {
    wdeck_ui::run(Role::Switcher, Switcher::default())
}
#[derive(Default)]
struct Switcher {
    cards: Vec<Card>,
    index: usize,
    scroll: f32,
    pitch: f32,
    pending: String,
    pending_run: Option<String>,
    pending_action: String,
    opening: bool,
    dragging: bool,
}
const TERMINATE: &str = "请求结束进程";
fn options(card: &Card) -> (&str, &str) {
    match (card.close_label.is_empty(), card.terminate_run.is_some()) {
        (true, true) => (TERMINATE, ""),
        (false, true) => (&card.close_label, TERMINATE),
        _ => (&card.close_label, ""),
    }
}
fn task_line(card: &Card, c: &mut Context) -> Line {
    Line {
        id: card.id.as_str().into(),
        title: card.title.as_str().into(),
        note: card.subtitle.as_str().into(),
        pix: c.image(&card.art, Size::Cover),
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
    fn close(&mut self, c: &mut Context, alternate: bool) {
        let Some(card) = self.cards.get(self.index) else {
            return;
        };
        let (normal, extra) = options(card);
        let label = if alternate && !extra.is_empty() {
            extra
        } else {
            normal
        };
        if label.is_empty() {
            return;
        }
        self.pending = card.id.clone();
        self.pending_action = label.to_owned();
        self.pending_run = if label == TERMINATE {
            card.terminate_run.clone()
        } else {
            None
        };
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
        match event {
            Action::Receive(Event::Transition { destination, .. }) => {
                if let Some(i) = self.cards.iter().position(|card| card.id == destination) {
                    self.index = i;
                }
            }
            Action::Receive(Event::Tasks(list)) => {
                let old = if std::mem::take(&mut self.opening) {
                    None
                } else {
                    self.cards.get(self.index).map(|g| &g.id)
                };
                self.index = list
                    .iter()
                    .position(|e| Some(&e.id) == old)
                    .or_else(|| list.iter().position(|e| e.foreground))
                    .unwrap_or(0);
                self.cards = list;
                if !self.cards.iter().any(|g| {
                    g.id == self.pending
                        && match &self.pending_run {
                            Some(run) => g.terminate_run.as_ref() == Some(run),
                            None => {
                                !g.close_label.is_empty() && g.close_label == self.pending_action
                            }
                        }
                }) {
                    self.pending.clear();
                    self.pending_run = None;
                    c.clear();
                }
            }
            Action::Receive(Event::Activation { active: true, .. }) => {
                self.opening = true;
                self.dragging = true;
                self.index = self.cards.iter().position(|g| g.foreground).unwrap_or(0);
                self.pending.clear();
                self.pending_run = None;
                c.clear();
            }
            Action::Nav(Nav::A) => self.choose(c),
            Action::Nav(Nav::B | Nav::Home) => c.send(Command::Back),
            Action::Nav(Nav::X) => self.close(c, false),
            Action::Nav(Nav::Y) => self.close(c, true),
            Action::Nav(Nav::Down) if self.index / 3 + 1 < self.cards.len().div_ceil(3) => {
                self.index += 3
            }
            Action::Nav(Nav::Up) => self.index = self.index.saturating_sub(3),
            Action::Nav(Nav::Right) if self.index % 3 != 2 => self.index += 1,
            Action::Nav(Nav::Left) if !self.index.is_multiple_of(3) => self.index -= 1,
            Action::Nav(Nav::Lt) => self.index = 0,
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
                    self.close(c, false);
                }
            }
            Action::Change(id, _) if id == "confirm" => {
                let id = std::mem::take(&mut self.pending);
                if let Some(run) = self.pending_run.take() {
                    c.send(Command::Terminate { id, run });
                } else {
                    c.send(Command::Close { id });
                }
            }
            Action::Custom(id) if id == "Exit" => c.send(Command::Back),
            _ => {}
        }
        self.index = self.index.min(self.cards.len().saturating_sub(1));
        self.scroll = self.rows().reveal(self.scroll, self.index / 3);
    }
    fn render(&mut self, c: &mut Context) {
        self.pitch = ((c.dimensions().1 - 108.) / 2.).max(1.);
        let rows = self.rows().window(self.scroll, 1);
        let first = rows.start * 3;
        let lines = c.w.get_data().lines;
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
                .map(|card| task_line(card, c))
                .collect(),
            |lines| data.lines = lines,
        );
        let origin = self
            .cards
            .iter()
            .position(|card| card.foreground)
            .unwrap_or(self.index);
        // The previous task may be far outside the virtualized target page.
        let source = self
            .cards
            .get(origin)
            .map(|card| task_line(card, c))
            .unwrap_or_default();
        c.w.set_origin_card(source);
        c.w.set_origin_index(origin as i32);
        c.w.set_data(data);
        let (close, extra) = self.cards.get(self.index).map_or(("", ""), options);
        hints(
            &c.w,
            &[
                (Nav::B, "返回"),
                (
                    Nav::A,
                    if self.cards.get(self.index).is_some_and(|c| c.inspect) {
                        "查看"
                    } else {
                        "切换"
                    },
                ),
                (Nav::X, close),
                (Nav::Y, extra),
                (Nav::Lt, "主页"),
            ],
        );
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
        assert_eq!(options(&card), ("关闭窗口", ""));
        card.terminate_run = Some("this-run-only".into());
        assert_eq!(options(&card), ("关闭窗口", TERMINATE));
        card.close_label.clear();
        assert_eq!(options(&card), (TERMINATE, ""));
        card.terminate_run = None;
        assert_eq!(options(&card), ("", ""));
    }
}
