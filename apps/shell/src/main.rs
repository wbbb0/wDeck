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
    page: Option<String>,
    saved_rail: Option<bool>,
}
impl Sidebar {
    fn select(&mut self, c: &mut Context, tab: ShelfTab) {
        c.end_adjustment();
        if tab == self.tab && c.remote.as_ref().is_some_and(|p| p.page.shelf_root()) {
            return;
        }
        self.tab = tab;
        c.send(Command::Shelf { tab });
    }
    fn change(&mut self, c: &mut Context, direction: Nav) {
        let step = if matches!(direction, Nav::Up | Nav::Lb) {
            -1
        } else {
            1
        };
        let tabs = ShelfTab::ALL;
        let mut i = self.tab.index() as isize;
        loop {
            i = (i + step).rem_euclid(tabs.len() as isize);
            let next = tabs[i as usize];
            if next != ShelfTab::Power || matches!(direction, Nav::Up | Nav::Down) {
                self.select(c, next);
                break;
            }
        }
    }
}
impl wdeck_ui::Application for Sidebar {
    fn handle(&mut self, c: &mut Context, event: Action) {
        if self.keyboard.handle(c, &event) {
            return;
        }
        match event {
            Action::Receive(Event::Activation { active: false, .. }) => {
                if let Some(rail) = self.saved_rail.take() {
                    c.w.set_on_rail(rail);
                }
            }
            Action::Receive(Event::Tabs { tab }) => {
                if self.tab != tab {
                    c.w.set_on_rail(false);
                }
                self.tab = tab;
                c.end_adjustment();
            }
            Action::Receive(Event::Page(_)) => {
                let next = c.remote.as_ref().map(|panel| &panel.page);
                if next.map(|p| p.id.as_str()) != self.page.as_deref() {
                    if next.is_some_and(|p| p.floating_reader()) {
                        self.saved_rail.get_or_insert(c.w.get_on_rail());
                    } else if let Some(rail) = self.saved_rail.take() {
                        c.w.set_on_rail(rail);
                    }
                    if next.is_some_and(|p| !p.shelf_root()) {
                        c.w.set_on_rail(false);
                    }
                    self.page = next.map(|p| p.id.clone());
                }
            }
            Action::Tab(i) => {
                if let Some(&tab) = ShelfTab::ALL.get(i) {
                    c.w.set_on_rail(false);
                    self.select(c, tab);
                }
            }
            Action::Nav(n @ (Nav::Lb | Nav::Rb)) => self.change(c, n),
            Action::Nav(n @ (Nav::Up | Nav::Down)) if c.w.get_on_rail() => self.change(c, n),
            Action::Nav(Nav::Right) if c.w.get_on_rail() => c.w.set_on_rail(false),
            Action::Nav(Nav::B) => c.send(Command::Back),
            Action::Nav(Nav::A) if c.w.get_on_rail() && self.tab == ShelfTab::Power => {
                c.send(Command::Open(Route::Power));
            }
            Action::Custom(s) if s == "Exit" => c.send(Command::Back),
            _ => {}
        }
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
        let back = if c.w.get_floating_reader()
            || c.remote.as_ref().is_some_and(|p| p.page.shelf_root())
        {
            "收起"
        } else {
            "返回"
        };
        if c.w.get_on_rail() {
            hints(&c.w, &[(Nav::B, back)]);
        } else if c.adjusted_control().is_some() {
            hints(
                &c.w,
                &[
                    (Nav::Left, "减小"),
                    (Nav::Right, "增大"),
                    (Nav::A, "完成"),
                    (Nav::B, "退出调整"),
                ],
            );
        } else if c.adjustable_control().is_some() {
            hints(&c.w, &[(Nav::A, "调整"), (Nav::B, back)]);
        } else if c
            .remote
            .as_ref()
            .and_then(|p| p.field())
            .is_some_and(|f| !f.details.is_empty())
        {
            hints(&c.w, &[(Nav::Y, "详情"), (Nav::B, back)]);
        } else {
            hints(&c.w, &[(Nav::B, back)]);
        }
    }
}
