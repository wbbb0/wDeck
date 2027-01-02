use std::path::PathBuf;
use wdeck_protocol::*;
use wdeck_ui::{
    browser::{Browser, Operation, SourceScope},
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
    links: Vec<Attached>,
    latest_request: u64,
    pending_patch: Option<(u64, u64)>,
    source_scope: SourceScope,
    share: wdeck_ui::share::Share,
    organize: Organize,
}

struct Attached {
    request: u64,
    browser: u64,
    origin: Option<u64>,
    purpose: FilePurpose,
    initial: PathBuf,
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
            Field::new("organize-do-history", "文件操作记录").child(),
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
    fn current(&self) -> Option<u64> {
        self.tabs.get(self.index).map(|tab| tab.browser_ref().0)
    }

    fn find_tab(&self, id: u64) -> Option<usize> {
        self.tabs.iter().position(|tab| tab.browser_ref().0 == id)
    }

    fn link(&self, browser: u64) -> Option<&Attached> {
        self.links.iter().find(|link| link.browser == browser)
    }

    fn file_actions_allowed(&self, id: u64) -> bool {
        self.link(id)
            .is_none_or(|link| matches!(link.purpose, FilePurpose::Reveal { .. }))
    }

    fn has_ordinary_slot(&self) -> bool {
        self.tabs.len() - self.links.len() < FILE_TABS
    }

    fn attach(&mut self, request: u64, purpose: FilePurpose, path: PathBuf) -> Option<(u64, bool)> {
        if let Some(prior) = self.links.iter().find(|link| link.request == request) {
            if prior.purpose != purpose || prior.initial != path {
                return None;
            }
            self.index = self.find_tab(prior.browser)?;
            return Some((prior.browser, false));
        }
        if request <= self.latest_request {
            return None;
        }
        self.latest_request = request;
        if self.links.len() >= FILE_REQUESTS {
            return None;
        }
        let mut tab = match purpose {
            FilePurpose::Reveal { .. } => Browser::reveal(&path, true)?,
            _ => {
                let mut tab = Browser::default();
                if let FilePurpose::Pick(pick) = purpose {
                    tab.picker = Some(pick);
                }
                tab.path = path.clone();
                tab
            }
        };
        let browser = tab.ensure_id();
        self.links.push(Attached {
            request,
            browser,
            origin: self.current(),
            purpose,
            initial: path.clone(),
        });
        self.index = self.tabs.len();
        self.tabs.push(tab);
        Some((browser, true))
    }

    fn remove_tab(&mut self, index: usize) -> Browser {
        let current = self.current();
        let tab = self.tabs.remove(index);
        let removed = tab.browser_ref().0;
        let origin = self
            .links
            .iter()
            .position(|link| link.browser == removed)
            .and_then(|at| self.links.remove(at).origin);
        let restore = if current == Some(removed) {
            origin
        } else {
            current
        };
        self.index = restore
            .and_then(|id| self.find_tab(id))
            .unwrap_or_else(|| index.min(self.tabs.len().saturating_sub(1)));
        tab
    }

    fn retire(&mut self, c: &mut Context, request: u64) {
        if let Some(index) = self
            .links
            .iter()
            .find(|link| link.request == request)
            .and_then(|link| self.find_tab(link.browser))
        {
            if index == self.index {
                c.clear();
            }
            let mut tab = self.remove_tab(index);
            // An authoritative retirement never initiates a second cancellation.
            tab.take_network_add();
            tab.cancel(c);
        }
        c.send(Command::FileTab(FileTabCommand::Closed {
            request,
            empty: self.tabs.is_empty(),
        }));
    }

    fn active_browser(&mut self, c: &mut Context) {
        if !self.organize.enabled || !c.active || c.picker_active() {
            return;
        }
        self.organize.permit = None;
        self.organize.revision = None;
        let ordinary = self
            .current()
            .is_some_and(|id| self.file_actions_allowed(id));
        let tab = self.tabs.get_mut(self.index).filter(|_| ordinary);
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
        if let Some(selection) = self
            .source_scope
            .offer(c, &self.tabs[self.index], selection)
        {
            c.send(Command::Select(selection));
        }
    }
    fn open(&mut self, c: &mut Context, path: PathBuf, force: bool) {
        self.open_path(c, path, force, false, None);
    }

    fn open_path(
        &mut self,
        c: &mut Context,
        path: PathBuf,
        force: bool,
        reveal: bool,
        visit: Option<u64>,
    ) {
        if let Some(tab) = self.tabs.get_mut(self.index) {
            tab.set_visit(None);
        }
        if self.source_scope.dismiss() {
            c.clear();
        }
        if !force && !reveal {
            if let Some(n) = self.tabs.iter().position(|b| {
                self.link(b.browser_ref().0).is_none() && !b.network_active() && b.path == path
            }) {
                self.index = n;
                self.tabs[n].set_visit(visit);
                self.tabs[n].refresh(c);
                return;
            }
        }
        if !self.has_ordinary_slot() {
            c.message("已有 9 个标签页，请先关闭一个");
            return;
        }
        let mut tab = if reveal {
            let Some(mut tab) = Browser::reveal(&path, false) else {
                return;
            };
            // With file actions enabled the new active tab refreshes after
            // its Browser registration. Otherwise request the listing here.
            if self.organize.enabled && c.active && !c.picker_active() {
                tab.ensure_id();
            } else {
                tab.refresh(c);
            }
            tab
        } else {
            let mut tab = Browser::ordinary(path);
            tab.refresh(c);
            tab
        };
        tab.set_visit(visit);
        self.index = self.tabs.len();
        self.tabs.push(tab);
    }

    fn ordinary_index(&self, preferred: Option<u64>) -> Option<usize> {
        preferred
            .into_iter()
            .chain(self.current())
            .find_map(|id| {
                self.find_tab(id).filter(|_| {
                    self.link(id).is_none()
                        || (preferred == Some(id) && self.file_actions_allowed(id))
                })
            })
            .or_else(|| {
                self.tabs
                    .iter()
                    .position(|tab| self.link(tab.browser_ref().0).is_none())
            })
    }

    fn open_ordinary(&mut self, c: &mut Context, preferred: Option<u64>) {
        if preferred.is_some() {
            self.source_scope.dismiss();
            c.clear();
            self.organize.permit = None;
            self.organize.revision = None;
        }
        if let Some(index) = self.ordinary_index(preferred) {
            self.index = index;
            if preferred.is_some() {
                self.tabs[index].invalidate_listing();
            }
        } else {
            self.open(c, PathBuf::new(), true);
        }
    }

    fn close(&mut self, c: &mut Context, selection: Option<PickedPath>) {
        self.pending_patch = None;
        let tab = &self.tabs[self.index];
        let (browser, serial) = tab.browser_ref();
        if let Some(link) = self.link(browser) {
            if selection.is_some() && tab.path.as_os_str().is_empty() {
                c.message("请先打开目标文件夹，再选择当前位置");
                return;
            }
            let selection = selection.map(|path| {
                tab.selected_row()
                    .filter(|_| tab.selected().is_some_and(|item| item.path == path.path))
                    .map_or(FileChoice::Current, FileChoice::Row)
            });
            c.send(Command::FileTab(FileTabCommand::Finish {
                request: link.request,
                browser,
                serial,
                selection,
            }));
            // Keep the tab until Session acknowledges settlement. A rejected
            // late command cannot leave an invisible, still-live request.
            return;
        }
        let mut tab = self.remove_tab(self.index);
        tab.cancel(c);
        if self.tabs.is_empty() {
            c.send(Command::Exit);
        }
    }
}
impl wdeck_ui::Application for Files {
    fn discard_setup(&mut self, command: &Command) {
        for tab in &mut self.tabs {
            tab.discard_setup(command);
        }
    }

    fn browser(&self) -> Option<&Browser> {
        self.tabs.get(self.index)
    }

    fn scroll(&mut self, surface: Surface, dy: f32) -> bool {
        surface == Surface::Sheet
            && self
                .tabs
                .get_mut(self.index)
                .is_some_and(|tab| tab.scroll(dy))
    }

    fn handle(&mut self, c: &mut Context, event: Action) {
        if matches!(
            &event,
            Action::Tab(_)
                | Action::Nav(Nav::Lb | Nav::Rb | Nav::New | Nav::Close)
                | Action::Receive(
                    Event::OpenPath(_)
                        | Event::VisitFiles { .. }
                        | Event::RevealFile(_)
                        | Event::RestoreFileTab(_)
                        | Event::FileRequest { .. }
                )
        ) || matches!(&event, Action::Custom(key) if key == "Exit")
        {
            self.share.close(c);
        }
        if self.share.handle(c, &event) {
            return;
        }
        let browser = self.current();
        let mut start_patch = false;
        match event {
            Action::Receive(Event::FileAction(event)) => self.file_event(c, event),
            // A grant renewed while a grid was covering this tab must not
            // refresh its source listing until the grid has been retired.
            Action::Receive(Event::Patch(_))
                if !c.picker_active() && self.organize.permit.is_none() =>
            {
                self.active_browser(c);
            }
            Action::Receive(Event::Network(mut event)) => {
                let active = c.active && !c.picker_active() && !self.share.active();
                if let NetworkEvent::Add { request, browser } = &event {
                    if self
                        .link(*browser)
                        .is_some_and(|entry| entry.purpose == FilePurpose::Network(*request))
                    {
                        if let Some(index) = self.find_tab(*browser) {
                            self.tabs[index].network_event(
                                c,
                                &mut event,
                                active && index == self.index,
                            );
                        }
                    }
                } else {
                    for (index, tab) in self.tabs.iter_mut().enumerate() {
                        tab.network_event(c, &mut event, active && index == self.index);
                    }
                }
            }
            Action::Receive(Event::LocationsChanged) => {
                for tab in &mut self.tabs {
                    tab.invalidate_locations();
                }
            }
            Action::Receive(Event::OpenPath(path)) => self.open(c, path, false),
            Action::Receive(Event::VisitFiles {
                request,
                path,
                reveal,
            }) => self.open_path(c, path, false, reveal, Some(request)),
            Action::Receive(Event::EndFileVisit) => {
                if let Some(tab) = self.tabs.get_mut(self.index) {
                    tab.set_visit(None);
                }
            }
            Action::Receive(Event::RevealFile(path)) => self.open_path(c, path, false, true, None),
            // Focus restoration also sends OpenFiles. Only an actual change
            // of tab below should end an existing share.
            Action::Receive(Event::OpenFiles) => self.open_ordinary(c, None),
            Action::Receive(Event::RestoreFileTab(id)) => self.open_ordinary(c, Some(id)),
            Action::Receive(Event::FileRequest {
                request,
                purpose,
                path,
            }) => {
                let Some((browser, fresh)) = self.attach(request, purpose, path) else {
                    c.send(Command::FileTab(FileTabCommand::Busy { request }));
                    return;
                };
                if self.source_scope.dismiss() {
                    c.clear();
                }
                c.send(Command::FileTab(FileTabCommand::Opened {
                    request,
                    browser,
                }));
                if fresh && matches!(purpose, FilePurpose::Pick(_)) {
                    self.tabs[self.index].refresh(c);
                }
                start_patch = fresh && matches!(purpose, FilePurpose::Reveal { patch: true });
            }
            Action::Receive(Event::RetireFileRequest(request)) => self.retire(c, request),
            Action::Receive(Event::Activation { active, .. }) => {
                if !active {
                    self.pending_patch = None;
                    if self.organize.revision.take().is_some() {
                        c.clear();
                    }
                    self.organize = Organize::default();
                    for (index, tab) in self.tabs.iter_mut().enumerate() {
                        tab.leave_connection_editor(c, index == self.index);
                    }
                }
                if !active && self.source_scope.dismiss() {
                    c.clear();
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
                        if self.pending_patch == Some(tab.browser_ref()) {
                            self.pending_patch = None;
                            if visible && !c.picker_active() {
                                let command = self
                                    .links
                                    .iter()
                                    .find(|link| link.browser == tab.browser_ref().0)
                                    .and_then(|link| tab.patch_for_file(&link.initial));
                                if let Some(command) = command {
                                    c.send(Command::Patch(command));
                                } else {
                                    c.message("文件已变化或无法作为补丁，请重新选择");
                                }
                            }
                        }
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
                self.open(c, PathBuf::new(), true)
            }
            Action::Nav(Nav::New) => self.open(c, PathBuf::new(), true),
            Action::Nav(Nav::Close) => self.close(c, None),
            Action::Tab(i) if i < self.tabs.len() => self.index = i,
            Action::Change(id, _) if id.starts_with("scope-") => {
                if let Some(selection) = self.source_scope.accept(&id) {
                    c.send(Command::Select(selection));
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
                let linked = browser.is_some_and(|id| self.link(id).is_some());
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
                    Operation::Back if tab.picker.is_some() || linked => self.close(c, None),
                    Operation::Back => {
                        if let Some(request) = tab.visit_at_start() {
                            c.send(Command::FileTab(FileTabCommand::Return { request }));
                        } else {
                            c.show(
                                Page::new("files-home", "返回主页？")
                                    .style(Style::Confirm)
                                    .fields([
                                        Field::new("cancel", "取消").cancel(),
                                        Field::new("files-home", "返回主页")
                                            .confirm(Emphasis::Primary),
                                    ]),
                            )
                        }
                    }
                    Operation::Menu => {
                        tab.menu_with_actions(c, tab.picker.is_none(), self.organize.menu(tab))
                    }
                    Operation::ShareFiles => {
                        let id = tab.browser_ref().0;
                        if c.active && !c.picker_active() && self.link(id).is_none() {
                            self.source_scope.dismiss();
                            self.share.files(c, id);
                        }
                    }
                    Operation::Select(selection) => {
                        if tab.picker.is_some() {
                            self.close(c, Some(selection));
                        } else {
                            self.send_to_import(c, selection);
                        }
                    }
                    Operation::None => {}
                }
            }
        }
        if self.current() != browser {
            self.share.close(c);
            if let Some(index) = browser.and_then(|id| self.find_tab(id)) {
                self.tabs[index].set_visit(None);
                self.tabs[index].leave_connection_editor(c, true);
            }
            if !self.links.is_empty() {
                c.send(Command::FileTab(FileTabCommand::Current {
                    browser: self.current(),
                }));
            }
            self.active_browser(c);
            self.pending_patch = start_patch.then(|| self.tabs[self.index].browser_ref());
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
        self.tabs[self.index].render(c);
        self.share.render(c);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ordinary(files: &mut Files) -> u64 {
        assert!(files.has_ordinary_slot());
        let mut browser = Browser::ordinary(PathBuf::new());
        let id = browser.ensure_id();
        files.index = files.tabs.len();
        files.tabs.push(browser);
        id
    }

    fn attach(files: &mut Files, id: u64, pick: Pick) -> u64 {
        files
            .attach(id, FilePurpose::Pick(pick), "/same".into())
            .unwrap()
            .0
    }

    #[test]
    fn reveal_uses_a_fresh_tab_and_preserves_the_original_and_other_picker() {
        let mut files = Files::default();
        let original = ordinary(&mut files);
        files.tabs[0].path = "/games".into();
        files.tabs[0].filter = "original".into();
        let picker = attach(&mut files, 1, Pick::Directory);
        let (browser, fresh) = files
            .attach(
                2,
                FilePurpose::Reveal { patch: true },
                "/games/game.zip".into(),
            )
            .unwrap();
        assert!(fresh);
        assert_eq!(files.tabs[2].path, std::path::Path::new("/games"));
        assert_ne!(browser, original);
        assert_ne!(browser, picker);
        assert!(!files.file_actions_allowed(picker));
        assert!(files.file_actions_allowed(browser));
        assert_eq!(files.ordinary_index(Some(browser)), Some(2));
        assert_eq!(files.ordinary_index(None), Some(0));
        files.remove_tab(2);
        assert_eq!(files.current(), Some(picker));
        files.remove_tab(1);
        assert_eq!(files.current(), Some(original));
        assert_eq!(files.tabs[0].filter, "original");
    }

    #[test]
    fn returning_to_an_ordinary_tab_never_selects_a_delegate_or_reused_slot() {
        let mut files = Files::default();
        let a = ordinary(&mut files);
        let b = ordinary(&mut files);
        assert_eq!(files.ordinary_index(Some(a)), Some(0));
        assert_eq!(files.ordinary_index(None), Some(1));
        files.remove_tab(0);
        let replacement = ordinary(&mut files);
        assert_eq!(files.ordinary_index(Some(a)), files.find_tab(replacement));
        let delegated = attach(&mut files, 1, Pick::Source);
        let (network, _) = files
            .attach(2, FilePurpose::Network(4), PathBuf::new())
            .unwrap();
        for id in [network, delegated, a] {
            assert_eq!(files.ordinary_index(Some(id)), files.find_tab(b));
        }
        files.remove_tab(0);
        files.remove_tab(0);
        assert_eq!(files.ordinary_index(Some(network)), None);
    }

    #[test]
    fn nine_ordinary_tabs_and_two_requests_have_independent_capacity() {
        let mut files = Files::default();
        let ordinary: Vec<_> = (0..9).map(|_| ordinary(&mut files)).collect();
        assert!(!files.has_ordinary_slot());
        let a = attach(&mut files, 1, Pick::Root);
        let b = attach(&mut files, 2, Pick::LocalDirectory(22));
        assert_ne!(a, b);
        assert_eq!(files.tabs.len(), 11);
        assert!(files
            .attach(3, FilePurpose::Pick(Pick::LocalFile(23)), "/same".into())
            .is_none());
        assert_eq!(attach(&mut files, 1, Pick::Root), a);
        assert_eq!(files.tabs.len(), 11);
        assert!(files
            .attach(1, FilePurpose::Pick(Pick::LocalFile(23)), "/same".into())
            .is_none());
        assert_eq!(attach(&mut files, 2, Pick::LocalDirectory(22)), b);
        files.remove_tab(files.index);
        assert_eq!(files.current(), Some(a));
        files.remove_tab(files.index);
        assert_eq!(files.current(), ordinary.last().copied());
        assert_eq!(
            files
                .tabs
                .iter()
                .map(|b| b.browser_ref().0)
                .collect::<Vec<_>>(),
            ordinary
        );
        assert!(files
            .attach(1, FilePurpose::Pick(Pick::Root), "/same".into())
            .is_none());
    }

    #[test]
    fn background_close_preserves_identity_and_missing_source_uses_the_neighbour() {
        let mut files = Files::default();
        let left = ordinary(&mut files);
        let middle = ordinary(&mut files);
        let right = ordinary(&mut files);
        files.index = 1;
        files.remove_tab(1);
        assert_eq!(files.current(), Some(right));
        assert!(files.find_tab(middle).is_none());
        let a = attach(&mut files, 10, Pick::LocalFile(100));
        let b = attach(&mut files, 11, Pick::LocalFile(101));
        files.remove_tab(files.find_tab(a).unwrap());
        assert_eq!(files.current(), Some(b));
        files.remove_tab(files.index);
        assert_eq!(files.current(), Some(right));
        files.remove_tab(files.index);
        assert_eq!(files.current(), Some(left));
        files.remove_tab(0);
        assert!(files.current().is_none());
    }
}
