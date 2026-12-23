use wdeck_protocol::*;
use wdeck_ui::{hints, model, Action, Context, Line, SheetData, Size};

fn main() -> anyhow::Result<()> {
    wdeck_ui::run(Role::Switcher, Switcher::default())
}
#[derive(Default)]
struct Switcher {
    cards: Vec<Card>,
    index: usize,
    offset: usize,
    pending: String,
}
impl Switcher {
    fn choose(&self, c: &mut Context) {
        if let Some(card) = self.cards.get(self.index) {
            c.send(Command::Switch {
                id: card.id.clone(),
            });
        }
    }
    fn close(&mut self, c: &mut Context) {
        let Some(card) = self.cards.get(self.index) else {
            return;
        };
        if card.close_label.is_empty() {
            return;
        }
        self.pending = card.id.clone();
        c.show(
            Page::new("close", format!("{}？", card.close_label))
                .note(&card.title)
                .style(Style::Confirm)
                .fields([
                    Field::new("cancel", "返回").action(),
                    Field::new("confirm", &card.close_label).action(),
                ]),
        );
    }
}
impl wdeck_ui::Application for Switcher {
    fn handle(&mut self, c: &mut Context, event: Action) {
        match event {
            Action::Receive(Event::Tasks(list)) => {
                let old = self.cards.get(self.index).map(|g| &g.id);
                self.index = list
                    .iter()
                    .position(|e| Some(&e.id) == old)
                    .or_else(|| list.iter().position(|e| e.foreground))
                    .unwrap_or(0);
                self.cards = list;
                if !self.cards.iter().any(|g| g.id == self.pending) {
                    c.clear();
                }
            }
            Action::Receive(Event::Activation { active: true, .. }) => {
                self.index = self.cards.iter().position(|g| g.foreground).unwrap_or(0);
                self.pending.clear();
            }
            Action::Nav(Nav::A) => self.choose(c),
            Action::Nav(Nav::B | Nav::Home) => c.send(Command::Back),
            Action::Nav(Nav::X | Nav::Y) => self.close(c),
            Action::Nav(Nav::Down) if self.index / 3 + 1 < self.cards.len().div_ceil(3) => {
                self.index += 3
            }
            Action::Nav(Nav::Up) => self.index = self.index.saturating_sub(3),
            Action::Nav(Nav::Right) if self.index % 3 != 2 => self.index += 1,
            Action::Nav(Nav::Left) if self.index % 3 != 0 => self.index -= 1,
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
                    self.close(c);
                }
            }
            Action::Change(id, _) if id == "confirm" => c.send(Command::Close {
                id: std::mem::take(&mut self.pending),
            }),
            Action::Custom(id) if id == "Exit" => c.send(Command::Back),
            _ => {}
        }
        self.index = self.index.min(self.cards.len().saturating_sub(1));
        if self.index >= self.offset + 6 {
            self.offset = (self.index / 3 - 1) * 3;
        }
        if self.index < self.offset {
            self.offset = self.index / 3 * 3;
        }
    }
    fn render(&mut self, c: &mut Context) {
        let lines = model(
            self.cards
                .iter()
                .skip(self.offset)
                .take(6)
                .map(|card| Line {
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
                })
                .collect(),
        );
        c.w.set_data(SheetData {
            lines,
            focus: self.index as i32,
            offset: self.offset as i32,
            total: self.cards.len() as i32,
            ..Default::default()
        });
        let close = self.cards.get(self.index).map_or("", |x| &x.close_label);
        hints(
            &c.w,
            &[
                (Nav::B, "返回"),
                (Nav::A, "切换"),
                (Nav::X, close),
                (Nav::Lt, "主页"),
            ],
        );
    }
}
