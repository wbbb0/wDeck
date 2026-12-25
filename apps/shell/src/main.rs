mod touch;
use wdeck_protocol::*;
use wdeck_ui::{hints, model, Action, Context, ShelfItem};

fn main() -> anyhow::Result<()> {
    if std::env::args_os().any(|x| x == "--bottom") {
        wdeck_ui::run(Role::Bottom, touch::Bottom::default())
    } else {
        wdeck_ui::run(Role::Shell, Sidebar::default())
    }
}

#[derive(Default)]
struct Sidebar {
    keyboard: touch::Overlay,
    tab: ShelfTab,
    rail: bool,
    page: Option<String>,
}
impl Sidebar {
    fn select(&mut self, c: &mut Context, tab: ShelfTab, focus: bool) {
        if tab == self.tab && c.remote.as_ref().is_some_and(|p| p.page.shelf_root()) {
            self.rail = !focus;
            c.w.set_on_rail(self.rail);
            return;
        }
        self.tab = tab;
        self.rail = !focus;
        c.end_adjustment();
        c.w.set_on_rail(self.rail);
        c.send(Command::Shelf { tab });
    }
    fn change(&mut self, c: &mut Context, delta: isize, includes_power: bool, rail: bool) {
        let tabs = if includes_power {
            &ShelfTab::ALL[..]
        } else {
            &ShelfTab::ALL[..4]
        };
        let next = (self.tab.index() as isize + delta).rem_euclid(tabs.len() as isize);
        self.select(c, tabs[next as usize], !rail);
    }
}
impl wdeck_ui::Application for Sidebar {
    fn handle(&mut self, c: &mut Context, event: Action) {
        if self.keyboard.handle(c, &event) {
            return;
        }
        match event {
            Action::Receive(Event::Activation { active: true, .. }) => {
                self.rail = false;
                self.tab = ShelfTab::Controls;
                self.page = None;
            }
            Action::Receive(Event::Tabs { tab }) => {
                self.tab = tab;
                self.rail = false;
                c.end_adjustment();
            }
            Action::Receive(Event::Page(_)) => {
                let next = c.remote.as_ref().map(|panel| &panel.page);
                if next.map(|p| p.id.as_str()) != self.page.as_deref() {
                    if next.is_some_and(|p| !p.shelf_root()) {
                        self.rail = false;
                    }
                    self.page = next.map(|p| p.id.clone());
                }
            }
            Action::Tab(i) => {
                if let Some(&tab) = ShelfTab::ALL.get(i) {
                    self.select(c, tab, true);
                }
            }
            Action::Nav(Nav::Lb) => self.change(c, -1, false, false),
            Action::Nav(Nav::Rb) => self.change(c, 1, false, false),
            Action::Nav(Nav::Up) if self.rail => self.change(c, -1, true, true),
            Action::Nav(Nav::Down) if self.rail => self.change(c, 1, true, true),
            Action::Nav(Nav::B) if self.rail => c.send(Command::Back),
            Action::Nav(Nav::B) => self.rail = true,
            Action::Nav(Nav::A) => {
                if self.tab == ShelfTab::Power {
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
        use wdeck_ui::slint::Model as _;
        if c.w.get_shelf_tabs().row_count() == 0 {
            let tabs = ShelfTab::ALL.into_iter().map(|tab| ShelfItem {
                id: tab.id().into(),
                title: tab.title().into(),
                icon: tab.icon().into(),
            });
            c.w.set_shelf_tabs(model(tabs.collect()));
        }
        c.w.set_tab(self.tab.index() as i32);
        if !c.w.get_on_rail() {
            self.rail = false;
        }
        if self.rail {
            hints(&c.w, &[(Nav::B, "收起")]);
        } else if let Some(field) = c.adjusted_control() {
            let (prev, next) = if matches!(field.control, Control::Choice { .. }) {
                ("上一项", "下一项")
            } else {
                ("减小", "增大")
            };
            hints(
                &c.w,
                &[
                    (Nav::Left, prev),
                    (Nav::Right, next),
                    (Nav::A, "完成"),
                    (Nav::B, "退出调整"),
                ],
            );
        } else if c.adjustable_control().is_some() {
            hints(&c.w, &[(Nav::A, "调整"), (Nav::B, "返回")]);
        } else if c
            .remote
            .as_ref()
            .and_then(|p| p.field())
            .is_some_and(|f| !f.details.is_empty())
        {
            hints(&c.w, &[(Nav::Y, "详情"), (Nav::B, "返回")]);
        } else {
            hints(&c.w, &[(Nav::B, "返回")]);
        }
    }
}
