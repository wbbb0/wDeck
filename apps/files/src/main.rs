use std::path::PathBuf;
use wdeck_protocol::*;
use wdeck_ui::{
    browser::{Browser, Operation, SourceScope},
    hints,
    scroll::Surface,
    Action, Context,
};

fn main() -> anyhow::Result<()> {
    wdeck_ui::run(Role::Files, Files::default())
}

#[derive(Default)]
struct Files {
    tabs: Vec<Browser>,
    index: usize,
    network: bool,
    source_scope: SourceScope,
}

impl Files {
    fn send_to_import(&mut self, c: &mut Context, selection: PickedPath) {
        if let Some(selection) = self.source_scope.offer(c, selection) {
            c.send(Command::Select {
                purpose: Pick::Source,
                selection,
            });
        }
    }
    fn open(&mut self, c: &mut Context, path: PathBuf, force: bool, picker: Option<Pick>) {
        if self.source_scope.dismiss() {
            c.clear();
        }
        if !force {
            if let Some(n) = self
                .tabs
                .iter()
                .position(|b| b.path == path && b.picker == picker)
            {
                self.index = n;
                self.tabs[n].refresh(c);
                return;
            }
        }
        if self.tabs.len() >= 9 && !picker.is_some_and(Pick::is_repair) {
            c.message("已有 9 个标签页，请先关闭一个");
            return;
        }
        let mut b = Browser::default();
        b.picker = picker;
        b.path = path;
        b.refresh(c);
        self.index = self.tabs.len();
        self.tabs.push(b);
    }
    fn close(&mut self, c: &mut Context) {
        self.tabs[self.index].cancel(c);
        if self.tabs.len() > 1 {
            self.tabs.remove(self.index);
            self.index = self.index.min(self.tabs.len() - 1);
        } else {
            c.send(Command::Exit);
        }
    }
}
impl wdeck_ui::Application for Files {
    fn scroll(&mut self, surface: Surface, dy: f32) -> bool {
        surface == Surface::Sheet
            && self
                .tabs
                .get_mut(self.index)
                .is_some_and(|tab| tab.scroll(dy))
    }

    fn handle(&mut self, c: &mut Context, event: Action) {
        match event {
            Action::Receive(Event::LocationsChanged) => {
                for tab in &mut self.tabs {
                    tab.invalidate_locations();
                }
            }
            Action::Receive(Event::OpenPath(path)) => self.open(c, path, false, None),
            Action::Receive(Event::Pick { path, purpose }) => {
                if purpose.is_repair() {
                    for tab in &mut self.tabs {
                        if tab.picker.is_some_and(Pick::is_repair) {
                            tab.cancel(c);
                        }
                    }
                    self.tabs
                        .retain(|tab| !tab.picker.is_some_and(Pick::is_repair));
                    self.index = self.index.min(self.tabs.len().saturating_sub(1));
                }
                self.open(c, path, false, Some(purpose))
            }
            Action::Receive(Event::Activation { active, .. }) => {
                if !active && self.source_scope.dismiss() {
                    c.clear();
                } else if active && self.tabs.is_empty() {
                    self.open(c, PathBuf::new(), false, None);
                }
            }
            Action::Receive(Event::Browse(page)) => {
                if let Some((index, tab)) = self
                    .tabs
                    .iter_mut()
                    .enumerate()
                    .find(|(_, t)| t.waiting_for(&page))
                {
                    let visible = index == self.index && c.active;
                    if !tab.receive_inspection(c, &page, visible) {
                        tab.receive(page);
                    }
                }
            }
            Action::Receive(_) | Action::Resize | Action::Render => {}
            _ if self.tabs.is_empty() => {}
            Action::Nav(Nav::Lb) => {
                self.index = (self.index + self.tabs.len() - 1) % self.tabs.len()
            }
            Action::Nav(Nav::Rb) => self.index = (self.index + 1) % self.tabs.len(),
            Action::Nav(Nav::X) if self.tabs[self.index].picker.is_none() => {
                self.open(c, PathBuf::new(), true, None)
            }
            Action::Nav(Nav::New) => self.open(c, PathBuf::new(), true, None),
            Action::Nav(Nav::Close) => self.close(c),
            Action::Tab(i) if i < self.tabs.len() => self.index = i,
            Action::Change(id, _) if id.starts_with("scope-") => {
                if let Some(selection) = self.source_scope.accept(&id) {
                    c.send(Command::Select {
                        purpose: Pick::Source,
                        selection,
                    });
                }
            }
            Action::Change(id, _) if id == "close" => self.close(c),
            Action::Change(id, _) if id == "network" => {
                self.network = true;
                c.show(
                    Page::new("network", "网络存储")
                        .style(Style::Dialog)
                        .note("使用系统已配置的挂载点，打开目录时才连接。")
                        .fields([
                            Field::new("nas", "NAS").note("~/NasRoot").glyph("folder"),
                            Field::new("locations", "其他位置").glyph("folder"),
                        ]),
                );
            }
            Action::Change(id, _) if self.network => {
                self.network = false;
                let path = if id == "nas" {
                    PathBuf::from(":nas")
                } else {
                    PathBuf::new()
                };
                self.tabs[self.index].go(c, path);
            }
            Action::Dismiss => {
                self.network = false;
                self.source_scope.dismiss();
            }
            Action::Custom(id) if id == "Exit" => c.send(Command::Exit),
            ev => {
                let tab = &mut self.tabs[self.index];
                let action = match ev {
                    Action::Change(ref key, _) if key != "files.search" => tab.menu_action(c, key),
                    _ => tab.handle(c, ev),
                };
                match action {
                    Operation::Back if tab.picker.is_some() => {
                        if let Some(purpose) = tab.picker.filter(|purpose| purpose.is_repair()) {
                            c.send(Command::CancelRepairPick(purpose));
                        } else {
                            c.send(Command::Back);
                        }
                        self.close(c);
                    }
                    Operation::Back => c.send(Command::Open(Route::Library)),
                    Operation::Menu => tab.menu(c, tab.picker.is_none()),
                    Operation::Select(selection) => {
                        if let Some(purpose) = tab.picker.take() {
                            c.send(Command::Select { purpose, selection });
                            self.close(c);
                        } else {
                            self.send_to_import(c, selection);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    fn render(&mut self, c: &mut Context) {
        if self.tabs.is_empty() {
            return;
        }
        let mut names: Vec<_> = self.tabs.iter().map(Browser::name).collect();
        if names.len() > 5 {
            for (i, name) in names.iter_mut().enumerate() {
                if i != self.index {
                    *name = (i + 1).to_string();
                }
            }
        }
        c.w.set_tab(self.index as i32);
        c.tabs(&names);
        let tab = &mut self.tabs[self.index];
        tab.render(c);
        if tab.picker.is_none() {
            hints(
                &c.w,
                &[
                    (Nav::Lb, "上一页"),
                    (Nav::Rb, "下一页"),
                    (Nav::X, "新建标签"),
                    (Nav::Y, "菜单"),
                    (Nav::B, "上一级"),
                    (Nav::A, "打开"),
                ],
            );
        }
    }
}
