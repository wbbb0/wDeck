use wdeck_protocol::*;
use wdeck_ui::{hints, model, Action, Context, ShelfItem, SidebarFocus};

#[derive(Default)]
pub(crate) struct Sidebar {
    tab: ShelfTab,
    page: Option<String>,
    saved_focus: Option<SidebarFocus>,
}
impl Sidebar {
    pub(crate) fn close(&mut self, c: &mut Context) {
        self.page = None;
        if let Some(rail) = self.saved_focus.take() {
            c.w.set_sidebar_focus(rail);
        }
    }

    fn select(&mut self, c: &mut Context, tab: ShelfTab) {
        c.end_adjustment();
        if tab == self.tab && c.remote.as_ref().is_some_and(|p| p.page.shelf_root()) {
            return;
        }
        self.tab = tab;
        c.send(Command::Shelf { tab });
    }
    fn change(&mut self, c: &mut Context, direction: Nav) {
        let (tab, focus) = neighbor(self.tab, c.w.get_sidebar_focus(), direction);
        c.w.set_sidebar_focus(focus);
        if focus != SidebarFocus::Power {
            self.select(c, tab);
        }
    }

    fn power(&mut self, c: &mut Context) {
        if c.remote
            .as_ref()
            .is_some_and(|p| !p.page.dialog() && !p.page.floating_reader())
        {
            c.end_adjustment();
            c.w.set_sidebar_focus(SidebarFocus::Power);
            c.send(Command::Open(Route::Power));
        }
    }
}

// Only vertical navigation visits the action below the tabs. It never changes
// the content tab, so Left, shoulders and reopening use the same page identity.
fn neighbor(tab: ShelfTab, focus: SidebarFocus, direction: Nav) -> (ShelfTab, SidebarFocus) {
    let tabs = ShelfTab::ALL;
    let vertical = matches!(direction, Nav::Up | Nav::Down);
    let count = tabs.len() + usize::from(vertical);
    let index = if vertical && focus == SidebarFocus::Power {
        tabs.len()
    } else {
        tab.index()
    };
    let offset = if matches!(direction, Nav::Up | Nav::Lb) {
        count - 1
    } else {
        1
    };
    match tabs.get((index + offset) % count) {
        None => (tab, SidebarFocus::Power),
        Some(&next) if focus == SidebarFocus::Content => (next, focus),
        Some(&next) => (next, SidebarFocus::Tab),
    }
}
impl wdeck_ui::Application for Sidebar {
    fn handle(&mut self, c: &mut Context, event: Action) {
        match event {
            Action::Receive(Event::Activation { active: false, .. }) => self.close(c),
            Action::Receive(Event::Tabs { tab }) => {
                if self.tab != tab {
                    c.w.set_sidebar_focus(SidebarFocus::Content);
                }
                self.tab = tab;
                c.end_adjustment();
            }
            Action::Receive(Event::Page(_)) => {
                let next = c.remote.as_ref().map(|panel| &panel.page);
                if next.map(|p| p.id.as_str()) != self.page.as_deref() {
                    if next.is_some_and(|p| p.floating_reader() || p.dialog()) {
                        self.saved_focus.get_or_insert(c.w.get_sidebar_focus());
                    } else if let Some(rail) = self.saved_focus.take() {
                        c.w.set_sidebar_focus(rail);
                    }
                    if next.is_some_and(|p| !p.shelf_root()) {
                        c.w.set_sidebar_focus(SidebarFocus::Content);
                    }
                    self.page = next.map(|p| p.id.clone());
                }
            }
            Action::Tab(i) => {
                if let Some(&tab) = ShelfTab::ALL.get(i) {
                    c.w.set_sidebar_focus(SidebarFocus::Content);
                    self.select(c, tab);
                }
            }
            Action::Nav(n @ (Nav::Lb | Nav::Rb)) => self.change(c, n),
            Action::Nav(n @ (Nav::Up | Nav::Down)) if c.w.get_on_rail() => self.change(c, n),
            Action::Nav(Nav::Right) if c.w.get_on_rail() => {
                c.w.set_sidebar_focus(SidebarFocus::Content)
            }
            Action::Nav(Nav::B) => c.send(Command::Back),
            Action::Nav(Nav::Power) => self.power(c),
            Action::Nav(Nav::A) if c.w.get_sidebar_focus() == SidebarFocus::Power => self.power(c),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn power_is_an_action_outside_the_shoulder_cycle() {
        use ShelfTab::*;
        use SidebarFocus::{Content, Power, Tab};
        for tab in ShelfTab::ALL {
            for focus in [Content, Tab, Power] {
                let (next, target) = neighbor(tab, focus, Nav::Rb);
                assert_eq!(target, if focus == Content { Content } else { Tab });
                assert_eq!(neighbor(next, target, Nav::Lb), (tab, target));
            }
        }
        assert_eq!(neighbor(Controls, Tab, Nav::Up), (Controls, Power));
        assert_eq!(neighbor(Notices, Tab, Nav::Down), (Notices, Power));
        assert_eq!(neighbor(Controls, Power, Nav::Up), (Notices, Tab));
        assert_eq!(neighbor(Notices, Power, Nav::Down), (Controls, Tab));
        assert_eq!(neighbor(Controls, Power, Nav::Lb), (Notices, Tab));
        assert_eq!(neighbor(Notices, Power, Nav::Rb), (Controls, Tab));
    }
}
