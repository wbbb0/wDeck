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
    organize: Organize,
}

#[derive(Default)]
struct Organize {
    enabled: bool,
    marked: bool,
    revision: Option<u64>,
    permit: Option<(u64, u64, u64, Vec<bool>)>,
}

impl Organize {
    fn token(&self, browser: &Browser) -> Option<(u64, &[bool])> {
        let (id, serial) = browser.browser_ref();
        let (expected, page, token, rows) = self.permit.as_ref()?;
        (self.enabled
            && browser.picker.is_none()
            && browser.ready
            && !browser.network_active()
            && id == *expected
            && serial == *page)
            .then_some((*token, rows))
    }

    fn menu(&self, browser: &Browser) -> Vec<Field> {
        if !self.enabled || browser.picker.is_some() {
            return Vec::new();
        }
        let permit = self.token(browser);
        let row = browser.selected_row();
        let can_use =
            permit.is_some_and(|(_, rows)| row.is_some_and(|row| rows.get(row) == Some(&true)));
        let available = permit.is_some();
        let mut fields = vec![
            Field::new("organize-do-rename", "重命名")
                .action()
                .off(!can_use),
            Field::new("organize-do-copy", "复制")
                .action()
                .off(!can_use),
            Field::new("organize-do-move", "移动")
                .action()
                .off(!can_use),
            Field::new("organize-do-trash", "移至回收站")
                .action()
                .off(!can_use),
            Field::new("organize-do-folder", "新建文件夹")
                .action()
                .off(!available),
            Field::new("organize-do-file", "新建空白文件")
                .action()
                .off(!available),
            Field::new("organize-do-history", "文件操作记录").action(),
        ];
        if self.marked {
            fields.push(
                Field::new("organize-do-paste", "在这里粘贴")
                    .action()
                    .off(!available),
            );
            fields.push(Field::new("organize-do-unmark", "清除待粘贴来源").action());
        }
        fields
    }
}

impl Files {
    // Local exchange pickers hold a one-focus authorization in Session.
    // Retiring that tab is not a user cancellation: no command may be sent
    // for the expired ticket. Keep unrelated tabs and their selection intact.
    fn retire_pickers(
        &mut self,
        matches: impl Fn(Pick) -> bool,
        mut release: impl FnMut(&mut Browser),
    ) -> bool {
        let mut active_retired = false;
        let mut next = self.index;
        let mut pos = 0usize;
        self.tabs.retain_mut(|tab| {
            let remove = tab.picker.is_some_and(&matches);
            if remove {
                release(tab);
                active_retired |= pos == self.index;
                if pos < self.index {
                    next -= 1;
                }
            }
            pos += 1;
            !remove
        });
        self.index = next.min(self.tabs.len().saturating_sub(1));
        active_retired
    }

    fn active_browser(&mut self, c: &mut Context) {
        if !self.organize.enabled || !c.active {
            return;
        }
        self.organize.permit = None;
        self.organize.revision = None;
        let tab = self
            .tabs
            .get_mut(self.index)
            .filter(|tab| tab.picker.is_none());
        let browser = tab.as_ref().map(|tab| tab.browser_ref().0);
        c.send(Command::FileAction(FileActionCommand::Browser(browser)));
        if let Some(tab) = tab {
            tab.refresh(c);
        }
    }

    fn file_event(&mut self, c: &mut Context, event: FileActionEvent) {
        match event {
            FileActionEvent::Available => {
                self.organize = Organize {
                    enabled: true,
                    ..Default::default()
                };
                self.active_browser(c);
            }
            FileActionEvent::Permit {
                browser,
                serial,
                token,
                rows,
            } => {
                if self.tabs.get(self.index).is_some_and(|tab| {
                    tab.browser_ref() == (browser, serial) && tab.picker.is_none()
                }) {
                    self.organize.permit = Some((browser, serial, token, rows));
                }
            }
            FileActionEvent::Mark(marked) => self.organize.marked = marked,
            FileActionEvent::Page(page) => {
                if let Some(page) = page {
                    if !c.active
                        || self
                            .tabs
                            .get(self.index)
                            .is_none_or(|tab| tab.picker.is_some())
                    {
                        return;
                    }
                    self.organize.revision = Some(page.revision);
                    c.show(*page);
                } else if self.organize.revision.take().is_some() {
                    c.clear();
                }
            }
            FileActionEvent::Refresh(paths) => {
                if c.active {
                    for tab in &mut self.tabs {
                        tab.refresh_affected(c, &paths);
                    }
                }
            }
        }
    }

    fn file_command(&mut self, c: &mut Context, key: &str, value: String) {
        let command = if let Some(menu) = key.strip_prefix("organize-do-") {
            match menu {
                "history" => FileActionCommand::History,
                "unmark" => FileActionCommand::ClearMark,
                menu => {
                    let Some(tab) = self.tabs.get(self.index) else {
                        return;
                    };
                    let Some((permit, _)) = self.organize.token(tab) else {
                        return;
                    };
                    if menu == "paste" {
                        FileActionCommand::Paste(permit)
                    } else {
                        let (kind, row) = match menu {
                            "folder" => (FileActionKind::NewFolder, None),
                            "file" => (FileActionKind::NewFile, None),
                            "copy" => (FileActionKind::Copy, tab.selected_row()),
                            "move" => (FileActionKind::Move, tab.selected_row()),
                            "rename" => (FileActionKind::Rename, tab.selected_row()),
                            "trash" => (FileActionKind::Trash, tab.selected_row()),
                            _ => return,
                        };
                        FileActionCommand::Start { permit, row, kind }
                    }
                }
            }
        } else {
            let Some(revision) = self.organize.revision else {
                return;
            };
            FileActionCommand::Field {
                revision,
                key: key.into(),
                value,
            }
        };
        c.send(Command::FileAction(command));
    }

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
    fn discard_setup(&mut self, command: &Command) {
        for tab in &mut self.tabs {
            tab.discard_setup(command);
        }
    }

    fn scroll(&mut self, surface: Surface, dy: f32) -> bool {
        surface == Surface::Sheet
            && self
                .tabs
                .get_mut(self.index)
                .is_some_and(|tab| tab.scroll(dy))
    }

    fn handle(&mut self, c: &mut Context, event: Action) {
        let previous = self.index;
        let browser = self
            .tabs
            .get(previous)
            .map(Browser::browser_ref)
            .map(|(id, _)| id);
        match event {
            Action::Receive(Event::FileAction(event)) => self.file_event(c, event),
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
                    self.retire_pickers(
                        |pick| {
                            (purpose.is_repair() && pick.is_repair())
                                || (purpose.is_local() && pick.is_local())
                        },
                        |tab| tab.cancel(c),
                    );
                }
                self.open(c, path, false, Some(purpose))
            }
            Action::Receive(Event::Activation { active, .. }) => {
                if !active {
                    let expired = self.retire_pickers(Pick::is_local, |tab| tab.cancel(c));
                    if self.organize.revision.take().is_some() || expired {
                        c.clear();
                    }
                    self.organize = Organize::default();
                    for (index, tab) in self.tabs.iter_mut().enumerate() {
                        tab.leave_connection_editor(c, index == self.index);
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
            Action::Change(id, value) if id.starts_with("organize-") => {
                self.file_command(c, &id, value)
            }
            Action::Dismiss => {
                if self.organize.revision.take().is_some() {
                    c.send(Command::FileAction(FileActionCommand::Cancel));
                }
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
                    Operation::Menu => {
                        tab.menu_with_actions(c, tab.picker.is_none(), self.organize.menu(tab))
                    }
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
        if self
            .tabs
            .get(self.index)
            .map(Browser::browser_ref)
            .map(|(id, _)| id)
            != browser
        {
            self.active_browser(c);
        }
        if previous != self.index {
            if let Some(tab) = self.tabs.get_mut(previous) {
                tab.leave_connection_editor(c, true);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_local_picker_leaves_normal_tabs_and_import_sources_in_place() {
        let mut files = Files::default();
        for pick in [
            None,
            Some(Pick::LocalDirectory(7)),
            Some(Pick::Source),
            Some(Pick::RepairEntry(3)),
        ] {
            let mut tab = Browser::default();
            tab.picker = pick;
            files.tabs.push(tab);
        }
        files.index = 2;
        let mut released = Vec::new();
        assert!(!files.retire_pickers(Pick::is_local, |tab| released.push(tab.picker)));
        assert_eq!(released, [Some(Pick::LocalDirectory(7))]);
        assert_eq!(files.index, 1);
        assert_eq!(files.tabs[1].picker, Some(Pick::Source));
        assert_eq!(files.tabs[2].picker, Some(Pick::RepairEntry(3)));
        files.tabs[1].picker = Some(Pick::LocalFile(10));
        assert!(files.retire_pickers(Pick::is_local, |_| {}));
        assert_eq!(files.index, 1);
        assert_eq!(files.tabs.len(), 2);
    }
}
