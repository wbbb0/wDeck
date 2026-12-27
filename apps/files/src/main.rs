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
                .position(|b| !b.network_active() && b.path == path && b.picker == picker)
            {
                self.index = n;
                self.tabs[n].refresh(c);
                return;
            }
        }
        if self.tabs.len() >= 9 && !picker.is_some_and(|pick| pick.is_repair() || pick.is_local()) {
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
    fn close(&mut self, c: &mut Context, selection: Option<PickedPath>) {
        let tab = &mut self.tabs[self.index];
        let result = if tab.take_network_add() {
            Some(FileTabResult::CancelConnection)
        } else {
            tab.picker
                .take()
                .map(|purpose| FileTabResult::Pick { purpose, selection })
        };
        // Cancel pending reads while this process still holds its focus lease.
        tab.cancel(c);
        let last = self.tabs.len() == 1;
        if let Some(result) = result {
            c.send(Command::FinishFileTab { last, result });
        } else if last {
            c.send(Command::Exit);
        }
        self.tabs.remove(self.index);
        self.index = self.index.min(self.tabs.len().saturating_sub(1));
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
        let previous = self.index;
        match event {
            Action::Receive(Event::Network(event)) => {
                if matches!(event, NetworkEvent::Add)
                    && (self.tabs.is_empty() || self.tabs[self.index].picker.is_some())
                {
                    if self.tabs.len() >= 9 {
                        c.send(Command::Network(Box::new(NetworkCommand::CancelAdd)));
                        c.message("标签页已满，请先关闭一个标签");
                        return;
                    }
                    self.open(c, PathBuf::new(), true, None)
                }
                for (index, tab) in self.tabs.iter_mut().enumerate() {
                    tab.network_event(c, &event, index == self.index);
                }
            }
            Action::Receive(Event::LocationsChanged) => {
                for tab in &mut self.tabs {
                    tab.invalidate_locations();
                }
            }
            Action::Receive(Event::OpenPath(path)) => self.open(c, path, false, None),
            Action::Receive(Event::Pick { path, purpose }) => {
                if purpose.is_repair() || purpose.is_local() {
                    for tab in &mut self.tabs {
                        if tab.picker.is_some_and(|pick| {
                            (purpose.is_repair() && pick.is_repair())
                                || (purpose.is_local() && pick.is_local())
                        }) {
                            tab.cancel(c);
                        }
                    }
                    self.tabs.retain(|tab| {
                        !tab.picker.is_some_and(|pick| {
                            (purpose.is_repair() && pick.is_repair())
                                || (purpose.is_local() && pick.is_local())
                        })
                    });
                    self.index = self.index.min(self.tabs.len().saturating_sub(1));
                }
                self.open(c, path, false, Some(purpose))
            }
            Action::Receive(Event::Activation { active, .. }) => {
                if !active {
                    for tab in &mut self.tabs {
                        tab.clear_connection_password();
                    }
                }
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
            Action::Nav(Nav::X)
                if self.tabs[self.index].picker.is_none()
                    && !self.tabs[self.index].editing_connection() =>
            {
                self.open(c, PathBuf::new(), true, None)
            }
            Action::Nav(Nav::New) => self.open(c, PathBuf::new(), true, None),
            Action::Nav(Nav::Close) => self.close(c, None),
            Action::Tab(i) if i < self.tabs.len() => self.index = i,
            Action::Change(id, _) if id.starts_with("scope-") => {
                if let Some(selection) = self.source_scope.accept(&id) {
                    c.send(Command::Select {
                        purpose: Pick::Source,
                        selection,
                    });
                }
            }
            Action::Change(id, _) if id == "files-home" => c.send(Command::Open(Route::Library)),
            Action::Change(id, _) if id == "close" => self.close(c, None),
            Action::Dismiss => {
                self.source_scope.dismiss();
            }
            Action::Custom(id) if id == "Exit" => c.send(Command::Exit),
            ev => {
                let tab = &mut self.tabs[self.index];
                let action = match ev {
                    Action::Change(ref key, _)
                        if !tab.network_active() && key != "files.search" =>
                    {
                        tab.menu_action(c, key)
                    }
                    _ => tab.handle(c, ev),
                };
                match action {
                    Operation::Back if tab.picker.is_some() => self.close(c, None),
                    Operation::Back => c.show(
                        Page::new("files-home", "返回主页？")
                            .style(Style::Confirm)
                            .fields([
                                Field::new("cancel", "取消").cancel(),
                                Field::new("files-home", "返回主页").confirm(Emphasis::Primary),
                            ]),
                    ),
                    Operation::Menu => tab.menu(c, tab.picker.is_none()),
                    Operation::Select(selection) => {
                        if tab.picker.is_some() {
                            self.close(c, Some(selection));
                        } else {
                            self.send_to_import(c, selection);
                        }
                    }
                    _ => {}
                }
            }
        }
        if previous != self.index {
            if let Some(tab) = self.tabs.get_mut(previous) {
                tab.clear_connection_password();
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
        if tab.picker.is_none() && !tab.network_active() {
            hints(
                &c.w,
                &[
                    (Nav::X, "新建标签"),
                    (Nav::Close, "关标签"),
                    (Nav::Y, "菜单"),
                    (
                        Nav::B,
                        if tab.path.as_os_str().is_empty() {
                            "返回"
                        } else {
                            "上一级"
                        },
                    ),
                ],
            );
        }
    }
}
