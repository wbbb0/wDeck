mod touch;
use wdeck_protocol::*;
use wdeck_ui::{hints, Action, Context};

fn main() -> anyhow::Result<()> {
    if std::env::args_os().any(|x| x == "--bottom") {
        wdeck_ui::run(Role::Bottom, touch::Bottom::default())
    } else {
        wdeck_ui::run(Role::Shell, Sidebar::default())
    }
}

#[derive(Default)]
struct Sidebar {
    tab: usize,
    rail: bool,
}
impl Sidebar {
    fn select(&mut self, c: &mut Context, tab: usize, focus: bool) {
        self.tab = tab.min(3);
        self.rail = !focus;
        c.w.set_on_rail(self.rail);
        c.send(Command::Shelf {
            tab: self.tab as u8,
        });
    }
}
impl wdeck_ui::Application for Sidebar {
    fn handle(&mut self, c: &mut Context, event: Action) {
        match event {
            Action::Receive(Event::Activation { active: true, .. }) => {
                self.rail = true;
                self.tab = 0;
            }
            Action::Receive(Event::Tabs { tab }) => {
                self.tab = (tab as usize).min(3);
                self.rail = false;
            }
            Action::Receive(Event::Page(_)) => {
                if c.remote
                    .as_ref()
                    .is_some_and(|p| !p.page.id.starts_with("rail."))
                {
                    self.rail = false;
                }
            }
            Action::Tab(i) => self.select(c, i, true),
            Action::Nav(Nav::Lb) => self.select(c, (self.tab + 2) % 3, false),
            Action::Nav(Nav::Rb) => self.select(c, (self.tab + 1) % 3, false),
            Action::Nav(Nav::Up) if self.rail => self.select(c, (self.tab + 3) % 4, false),
            Action::Nav(Nav::Down) if self.rail => self.select(c, (self.tab + 1) % 4, false),
            Action::Nav(Nav::B) if self.rail => c.send(Command::Back),
            Action::Nav(Nav::B | Nav::Left) => self.rail = true,
            Action::Nav(Nav::A | Nav::Right) => {
                if self.tab == 3 {
                    c.send(Command::Open(Route::Power));
                } else {
                    self.rail = false;
                }
            }
            Action::Custom(s) if s == "Exit" => c.send(Command::Back),
            _ => {}
        }
        c.w.set_on_rail(self.rail);
    }
    fn render(&mut self, c: &mut Context) {
        c.w.set_tab(self.tab as i32);
        if !c.w.get_on_rail() {
            self.rail = false;
        }
        if self.rail {
            hints(
                &c.w,
                &[
                    (Nav::Lb, "上一项"),
                    (Nav::Rb, "下一项"),
                    (Nav::A, "进入"),
                    (Nav::B, "收起"),
                ],
            );
        } else {
            hints(
                &c.w,
                &[
                    (Nav::B, "返回"),
                    (Nav::A, "选择"),
                    (Nav::Lb, "上页"),
                    (Nav::Rb, "下页"),
                ],
            );
        }
    }
}
