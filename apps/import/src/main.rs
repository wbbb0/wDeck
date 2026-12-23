use wdeck_protocol::*;
use wdeck_ui::{
    browser::{Browser, Operation},
    strings, Action, Context,
};

fn main() -> anyhow::Result<()> {
    wdeck_ui::run(Role::Import, Wizard::default())
}

#[derive(Default)]
struct Wizard {
    browser: Option<Browser>,
    task: String,
    page: Option<Page>,
}
impl Wizard {
    fn dismiss(&mut self, c: &mut Context) {
        self.browser = None;
        c.set_page(self.page.take());
    }
}
impl wdeck_ui::Application for Wizard {
    fn handle(&mut self, c: &mut Context, event: Action) {
        match event {
            Action::Receive(Event::Activation {
                task, active: true, ..
            }) => {
                if task != self.task {
                    self.task = task;
                    self.browser = None;
                    self.page = None;
                }
            }
            Action::Receive(Event::Pick { purpose, path }) => {
                self.page = c.remote.take().map(|p| p.page);
                let mut b = Browser::default();
                b.picker = Some(purpose);
                b.path = if purpose == Pick::Source && self.task.ends_with(":draft") {
                    Default::default()
                } else {
                    path
                };
                b.refresh(c);
                self.browser = Some(b);
            }
            Action::Receive(Event::Page(_)) if self.browser.is_some() => {
                if let Some(p) = c.remote.take() {
                    self.page = Some(p.page);
                }
            }
            Action::Custom(s) if s == "Exit" => c.send(Command::Exit),
            ev if self.browser.is_some() => {
                let b = self.browser.as_mut().unwrap();
                let op = match ev {
                    Action::Change(ref key, _) if key != "files.search" => b.menu_action(c, key),
                    _ => b.handle(c, ev),
                };
                match op {
                    Operation::Menu => b.menu(c, false),
                    Operation::Select(path) => {
                        let purpose = b.picker.unwrap_or_default();
                        self.dismiss(c);
                        c.send(Command::Select { purpose, path });
                    }
                    Operation::Back => self.dismiss(c),
                    Operation::None => {}
                }
            }
            Action::Nav(Nav::B) => c.send(Command::Back),
            _ => {}
        }
    }
    fn render(&mut self, c: &mut Context) {
        c.w.set_tabs(strings(["添加游戏"]));
        c.w.set_tab(0);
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
