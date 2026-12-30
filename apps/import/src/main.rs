mod icons;
use std::collections::HashMap;
use wdeck_protocol::*;
use wdeck_ui::{
    browser::{Browser, Operation, SourceScope},
    scroll::Surface,
    Action, Context, ImportContext,
};

fn main() -> anyhow::Result<()> {
    wdeck_ui::run(Role::Import, Importer::default())
}

#[derive(Default)]
struct Wizard {
    browser: Option<Browser>,
    suspended: Option<ImportContext>,
    page: Option<Page>,
    source_scope: SourceScope,
    icons: icons::Feedback,
}
impl Wizard {
    fn retire_browser(&mut self, c: &mut Context) {
        if let Some(mut browser) = self.browser.take() {
            browser.cancel(c);
        }
    }

    fn dismiss(&mut self, c: &mut Context) {
        self.retire_browser(c);
        if self.source_scope.dismiss() {
            c.clear();
        }
        c.set_page(self.page.take());
    }
}
#[derive(Default)]
struct Importer {
    task: String,
    current: Wizard,
    others: HashMap<String, Wizard>,
}

impl Importer {
    fn switch(&mut self, c: &mut Context, task: String) {
        if task == self.task {
            return;
        }
        c.w.invoke_expire_message();
        let mut previous = std::mem::take(&mut self.current);
        let old = std::mem::replace(&mut self.task, task);
        if old.starts_with("import:")
            && (previous.suspended.is_some() || previous.browser.is_some() || c.busy())
        {
            // Another switch may precede the first page of an inactive base.
            previous
                .suspended
                .get_or_insert_with(|| c.take_import_context());
            self.others.insert(old, previous);
        } else {
            c.take_import_context();
        }
        self.current = self.others.remove(&self.task).unwrap_or_default();
    }

    fn browsers(&mut self) -> impl Iterator<Item = (bool, &mut Browser)> {
        std::iter::once((true, &mut self.current))
            .chain(self.others.values_mut().map(|w| (false, w)))
            .filter_map(|(current, wizard)| {
                Some((
                    current && wizard.suspended.is_none(),
                    wizard.browser.as_mut()?,
                ))
            })
    }
}

impl wdeck_ui::Application for Importer {
    fn discard_setup(&mut self, command: &Command) {
        for (_, tab) in self.browsers() {
            tab.discard_setup(command);
        }
    }

    fn browser(&self) -> Option<&Browser> {
        self.current
            .browser
            .as_ref()
            .filter(|_| self.current.suspended.is_none())
    }

    fn scroll(&mut self, surface: Surface, dy: f32) -> bool {
        surface == Surface::Sheet
            && self.current.suspended.is_none()
            && self.current.browser.as_mut().is_some_and(|b| b.scroll(dy))
    }

    fn handle(&mut self, c: &mut Context, event: Action) {
        match event {
            Action::Receive(Event::Activation { task, .. }) => {
                if !c.active || self.task != task {
                    self.current.icons.discard_notice(c);
                }
                self.switch(c, task);
            }
            Action::Receive(Event::ImportClosed { task }) => {
                if self.task == task {
                    self.task.clear();
                    self.current.retire_browser(c);
                    c.take_import_context();
                    self.current = Wizard::default();
                } else if let Some(mut wizard) = self.others.remove(&task) {
                    wizard.retire_browser(c);
                }
            }
            Action::Receive(Event::ImportPickerClosed { task }) => {
                if self.task == task && self.current.suspended.is_none() {
                    if self.current.browser.is_some() {
                        c.clear();
                        self.current.dismiss(c);
                    }
                } else if let Some(wizard) = if self.task == task {
                    Some(&mut self.current)
                } else {
                    self.others.get_mut(&task)
                } {
                    if wizard.browser.is_some() {
                        wizard.retire_browser(c);
                        *wizard = Wizard::default();
                    }
                }
            }
            Action::Receive(Event::Browse(page)) => {
                if let Some((current, browser)) =
                    self.browsers().find(|(_, b)| b.waiting_for(&page))
                {
                    if !browser.receive_inspection(c, &page, current && c.active) {
                        browser.receive(page);
                    }
                }
            }
            Action::Receive(Event::LocationsChanged) => {
                for (_, browser) in self.browsers() {
                    browser.invalidate_locations();
                }
            }
            Action::Receive(Event::Network(
                mut event @ (NetworkEvent::Catalog(_)
                | NetworkEvent::Result { .. }
                | NetworkEvent::Saved { .. }
                | NetworkEvent::AddFinished { .. }
                | NetworkEvent::Error { .. }
                | NetworkEvent::Selected { result: Err(_), .. }
                | NetworkEvent::Discovered { .. }
                | NetworkEvent::DiscoveryReset),
            )) => {
                for (current, browser) in self.browsers() {
                    browser.network_event(c, &mut event, current && c.active);
                }
            }
            Action::Receive(Event::Page(Some(page))) if self.browser().is_some() => {
                self.current.page = Some(*page);
            }
            Action::Receive(Event::Page(page)) => {
                match page {
                    Some(fresh) => match self.current.suspended.take() {
                        Some(saved) => c.restore_import_context(saved, *fresh),
                        None => c.set_page(Some(*fresh)),
                    },
                    None => c.set_page(None),
                }
                if !c.active {
                    self.current.icons.discard_notice(c);
                }
                if self.current.browser.is_some() {
                    if let Some(panel) = c.remote.take() {
                        self.current.page = Some(panel.into_page());
                    }
                }
            }
            _ if self.current.suspended.is_some() => {}
            event => self.current.handle(c, event),
        }
    }

    fn render_underlay(&mut self, c: &mut Context) {
        if self.current.suspended.is_none() && self.current.browser.is_none() {
            self.current.icons.render(c);
        }
    }

    fn render(&mut self, c: &mut Context) {
        self.current.render(c);
    }
}

impl Wizard {
    fn handle(&mut self, c: &mut Context, event: Action) {
        match event {
            Action::Receive(Event::Network(NetworkEvent::Selected {
                browser,
                serial,
                result: Ok(()),
            })) if self
                .browser
                .as_ref()
                .is_some_and(|b| b.network_selection(browser, serial)) =>
            {
                self.dismiss(c)
            }
            Action::Receive(Event::Network(mut event)) => {
                if let Some(browser) = self.browser.as_mut() {
                    browser.network_event(c, &mut event, true)
                }
            }
            Action::Receive(Event::Pick { purpose, path }) => {
                if self.browser.is_some() {
                    self.dismiss(c);
                }
                self.page = c.remote.take().map(|p| p.into_page());
                let mut b = Browser::default();
                b.picker = Some(purpose);
                b.path = path;
                b.refresh(c);
                self.browser = Some(b);
            }
            Action::Change(key, _) if key.starts_with("scope-") => {
                if let Some(selection) = self.source_scope.accept(&key) {
                    c.send(Command::Select(selection));
                }
            }
            Action::Dismiss => {
                self.source_scope.dismiss();
            }
            Action::Receive(Event::ImportProgress(header)) => {
                if let Some(page) = self.page.as_mut().filter(|page| {
                    page.import
                        .as_ref()
                        .is_some_and(|current| current.task == header.task)
                }) {
                    page.import = Some(header);
                }
            }
            Action::Custom(s) if s == "Exit" => c.send(Command::Exit),
            ev if self.browser.is_some() => {
                let b = self.browser.as_mut().unwrap();
                let op = match ev {
                    Action::Change(ref key, _) if !b.network_active() && key != "files.search" => {
                        b.menu_action(c, key)
                    }
                    _ => b.handle(c, ev),
                };
                match op {
                    Operation::Menu => b.menu(c, false),
                    Operation::Select(selection) => {
                        // Only Session can close a successfully consumed picker. If
                        // verification fails the same browser remains available.
                        if let Some(selection) = self.source_scope.offer(c, b, selection) {
                            c.send(Command::Select(selection));
                        }
                    }
                    Operation::Back => {
                        self.dismiss(c);
                        c.send(Command::DismissPicker);
                    }
                    Operation::ShareFiles | Operation::None => {}
                }
            }
            Action::Nav(Nav::B) => c.send(Command::Back),
            _ => {}
        }
    }
    fn render(&mut self, c: &mut Context) {
        if let Some(b) = self.browser.as_mut().filter(|_| self.suspended.is_none()) {
            b.render(c);
        } else {
            // A restored task may open directly into a confirmation dialog.
            // Do not leave a loading label or another task under the modal.
            c.w.set_page(!c.remote.as_ref().is_some_and(|p| p.page.dialog()));
            if c.remote.is_none() {
                c.w.set_data(wdeck_ui::SheetData {
                    title: "正在打开导入任务…".into(),
                    ..Default::default()
                });
            }
        }
    }
}
