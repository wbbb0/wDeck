use wdeck_protocol::*;
use wdeck_ui::{model, Action, Context, ControlActions, Panel, ShelfItem, SidebarFocus};

#[derive(Default)]
pub(crate) struct Sidebar {
    tab: ShelfTab,
    page: Option<String>,
    origin: Option<(ShelfTab, String, SidebarFocus)>,
}
impl Sidebar {
    pub(crate) fn close(&mut self, c: &mut Context) {
        self.page = None;
        c.w.set_previous_control(Default::default());
        self.origin = None;
        // Ordinary tab selection survives reopening. Power is an action.
        if c.w.get_sidebar_focus() == SidebarFocus::Power {
            c.w.set_sidebar_focus(SidebarFocus::Content);
        }
    }

    fn page_focus(&mut self, panel: &mut Panel, current: SidebarFocus) -> SidebarFocus {
        if panel.page.dialog() || panel.page.floating_reader() {
            // Replacing one dialog with another keeps the first caller.
            if let Some(id) = self.page.take() {
                self.origin = Some((self.tab, id, current));
            }
            return SidebarFocus::Content;
        }
        let changed = self.page.as_ref() != Some(&panel.page.id);
        if changed {
            self.page = Some(panel.page.id.clone());
        }
        if let Some((tab, id, focus)) = self.origin.take() {
            if tab != self.tab || id != panel.page.id {
                return SidebarFocus::Content;
            }
            // Panel already restores the surviving key or its neighbour.
            if focus == SidebarFocus::Content && panel.field().is_some_and(|f| f.disabled) {
                let fields = &panel.page.fields;
                let Some(next) = fields[panel.index..]
                    .iter()
                    .chain(fields[..panel.index].iter().rev())
                    .find(|f| !f.disabled)
                else {
                    return SidebarFocus::Tab;
                };
                panel.locate(&next.key.clone());
            }
            return focus;
        }
        if changed && !panel.page.shelf_root() {
            SidebarFocus::Content
        } else {
            current
        }
    }

    fn select(&mut self, c: &mut Context, tab: ShelfTab) {
        c.end_adjustment();
        if tab == self.tab && c.remote.as_ref().is_some_and(|p| p.page.shelf_root()) {
            return;
        }
        self.origin = None;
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
                    self.origin = None;
                    c.w.set_sidebar_focus(SidebarFocus::Content);
                }
                self.tab = tab;
                c.end_adjustment();
            }
            Action::Receive(Event::Page(_)) => {
                if let Some(panel) = c.remote.as_mut() {
                    let focus = self.page_focus(panel, c.w.get_sidebar_focus());
                    c.w.set_sidebar_focus(focus);
                } else {
                    self.close(c);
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
        // Panel has already restored a surviving row and split off shortcuts.
        // A hidden header while reading is still a row. A tab switch can also
        // leave the previous (empty) sheet on screen until the reply arrives.
        if c.w.get_sidebar_focus() == SidebarFocus::Content
            && c.remote.as_ref().is_some_and(|panel| {
                panel.page.fields.is_empty()
                    && panel.page.id.strip_prefix("rail.") == Some(self.tab.id())
            })
        {
            c.w.set_sidebar_focus(SidebarFocus::Tab);
        }
        // A card can have two independent actions. Keep the same footer
        // height when crossing grid cells or moving to its inner list.
        if c.w.get_floating_reader() {
            c.set_base_hints(&[(Nav::B, "收起")]);
        } else if let Some(panel) = c
            .remote
            .as_ref()
            .filter(|p| matches!(p.page.style, Style::ControlCenter | Style::ControlDetail))
        {
            let expanded = panel.page.style == Style::ControlDetail;
            let card = panel
                .field()
                .filter(|_| !c.w.get_on_rail())
                .map(|f| ControlActions::new(f, expanded))
                .unwrap_or_default();
            let actions: &[(Nav, &str)] = match (expanded, card.details, card.toggle) {
                _ if c.adjusted_control().is_some() => &[(Nav::B, "完成")],
                (true, true, true) => &[(Nav::Y, "切换"), (Nav::B, "收起")],
                (true, ..) => &[(Nav::B, "收起")],
                (false, true, true) => &[(Nav::A, "展开"), (Nav::Y, "切换")],
                (false, true, false) => &[(Nav::A, "展开")],
                (false, false, true) => &[(Nav::A, "切换")],
                _ if card.adjust => &[(Nav::A, "调整")],
                _ if card.action => &[(Nav::A, "执行")],
                _ => &[],
            };
            c.set_base_hints(actions);
        } else {
            c.set_base_hints(&[]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_original_page_and_tab_can_restore_a_dialog_source() {
        use SidebarFocus::{Content, Power, Tab};
        let mut sidebar = Sidebar::default();
        let mut panel = Panel::new(Page::new("controls.hud", "").style(Style::ControlDetail));
        let mut dialog = Panel::new(Page::new("power", "").style(Style::Dialog));
        assert_eq!(sidebar.page_focus(&mut panel, Tab), Content);
        assert_eq!(sidebar.page_focus(&mut dialog, Power), Content);
        dialog.replace(Page::new("confirm", "").style(Style::Confirm));
        assert_eq!(sidebar.page_focus(&mut dialog, Content), Content);
        assert_eq!(sidebar.page_focus(&mut panel, Content), Power);

        sidebar.page_focus(&mut dialog, Power);
        sidebar.tab = ShelfTab::System;
        assert_eq!(sidebar.page_focus(&mut panel, Content), Content);
        sidebar.page_focus(&mut dialog, Power);
        panel.replace(Page::new("rail.system", ""));
        assert_eq!(sidebar.page_focus(&mut panel, Content), Content);
    }

    #[test]
    fn returning_to_an_unavailable_row_selects_a_survivor_or_the_rail() {
        use SidebarFocus::{Content, Tab};
        let mut sidebar = Sidebar::default();
        let mut page = Page::new("rail.controls", "").fields([
            Field::new("one", ""),
            Field::new("two", ""),
            Field::new("three", ""),
        ]);
        let mut panel = Panel::new(page.clone());
        let mut dialog = Panel::new(Page::new("power", "").style(Style::Dialog));
        sidebar.page_focus(&mut panel, Content);
        sidebar.page_focus(&mut dialog, Content);
        page.fields.remove(0);
        page.fields[0].disabled = true;
        panel.replace(page.clone());
        assert_eq!(sidebar.page_focus(&mut panel, Content), Content);
        assert_eq!(panel.field().unwrap().key, "three");
        sidebar.page_focus(&mut dialog, Content);
        page.fields[1].disabled = true;
        panel.replace(page);
        assert_eq!(sidebar.page_focus(&mut panel, Content), Tab);
    }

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
        assert_eq!(neighbor(Controls, Tab, Nav::Up), (Notices, Tab));
        assert_eq!(neighbor(Notices, Tab, Nav::Up), (Notices, Power));
        assert_eq!(neighbor(System, Tab, Nav::Down), (System, Power));
        assert_eq!(neighbor(Controls, Power, Nav::Up), (System, Tab));
        assert_eq!(neighbor(Notices, Power, Nav::Down), (Notices, Tab));
        assert_eq!(neighbor(Controls, Power, Nav::Lb), (Notices, Tab));
        assert_eq!(neighbor(Notices, Power, Nav::Rb), (Controls, Tab));
    }
}
