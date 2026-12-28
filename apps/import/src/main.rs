use wdeck_protocol::*;
use wdeck_ui::{
    browser::{Browser, Operation, SourceScope},
    scroll::Surface,
    Action, Context,
};

fn main() -> anyhow::Result<()> {
    wdeck_ui::run(Role::Import, Wizard::default())
}

#[derive(Default)]
struct Wizard {
    browser: Option<Browser>,
    task: String,
    page: Option<Page>,
    source_scope: SourceScope,
}
impl Wizard {
    fn dismiss(&mut self, c: &mut Context) {
        if let Some(mut browser) = self.browser.take() {
            browser.cancel(c);
        }
        if self.source_scope.dismiss() {
            c.clear();
        }
        c.set_page(self.page.take());
    }

    fn select(&mut self, c: &mut Context, purpose: Pick, selection: PickedPath) {
        self.dismiss(c);
        c.send(Command::Select { purpose, selection });
    }
}
impl wdeck_ui::Application for Wizard {
    fn scroll(&mut self, surface: Surface, dy: f32) -> bool {
        surface == Surface::Sheet && self.browser.as_mut().is_some_and(|b| b.scroll(dy))
    }

    fn handle(&mut self, c: &mut Context, event: Action) {
        match event {
            Action::Receive(Event::Activation { task, .. }) => {
                if task != self.task {
                    self.task = task;
                    self.page = None;
                    self.dismiss(c);
                }
            }
            Action::Receive(Event::Network(NetworkEvent::Selected {
                browser,
                serial,
                result: Ok(()),
            })) if self.browser.as_ref().is_some_and(|b| b.network_selection(browser, serial)) => {
                self.dismiss(c)
            }
            Action::Receive(Event::Network(event)) => {
                if let Some(browser) = self.browser.as_mut() {
                    browser.network_event(c, &event, true)
                }
            }
            Action::Receive(Event::LocationsChanged) => {
                if let Some(browser) = self.browser.as_mut() {
                    browser.invalidate_locations();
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
                    self.select(c, Pick::Source, selection);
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
            Action::Receive(Event::Page(_)) if self.browser.is_some() => {
                if let Some(p) = c.remote.take() {
                    self.page = Some(p.into_page());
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
                        let purpose = b.picker.unwrap_or_default();
                        let selection = if purpose == Pick::Source {
                            self.source_scope.offer(c, selection)
                        } else {
                            Some(selection)
                        };
                        if let Some(selection) = selection {
                            self.select(c, purpose, selection);
                        }
                    }
                    Operation::Back => {
                        self.dismiss(c);
                        c.send(Command::DismissPicker);
                    }
                    Operation::None => {}
                }
            }
            Action::Nav(Nav::B) => c.send(Command::Back),
            _ => {}
        }
    }
    fn render(&mut self, c: &mut Context) {
        if let Some(b) = &mut self.browser {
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
