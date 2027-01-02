//! The same directory navigation and embedded picker are used by Files and Import.
mod connection;
mod network;
pub(crate) mod rows;
use crate::{Action, Context, Panel};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
use wdeck_protocol::*;

static SERIAL: AtomicU64 = AtomicU64::new(1);
const SHARE_FILES: &str = "share-files";

#[derive(Clone)]
struct Bookmark {
    focus: BrowseFocus,
    offset: usize,
}

/// A list can retain its geometry when a fresh snapshot replaces the
/// selection authority. Never carry a tap or footer command across that grant.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Target {
    browser: u64,
    network: bool,
    layout: u64,
    grant: u64,
}

impl Target {
    pub(crate) fn keeps_scroll(self, next: Self) -> bool {
        self.browser == next.browser && self.network == next.network && self.layout == next.layout
    }
}

#[derive(Default)]
pub struct Browser {
    net: network::Network,
    ordinary: bool,
    return_at_start: bool,
    visit: Option<(u64, PathBuf)>,
    layout: u64,
    pub path: PathBuf,
    pub entries: Vec<Item>,
    patch_rows: Vec<usize>,
    panel: Panel,
    pub hidden: bool,
    pub loading: bool,
    refresh_required: bool,
    stack: Vec<PathBuf>,
    memory: HashMap<PathBuf, Bookmark>,
    before_search: Option<Bookmark>,
    restoring: Option<Bookmark>,
    actual: Option<PathBuf>,
    id: u64,
    serial: u64,
    inspection: Option<(u64, PathBuf)>,
    snapshot: u64,
    start: usize,
    total: usize,
    truncated: bool,
    pub error: String,
    pub filter: String,
    pub picker: Option<Pick>,
    pub ready: bool,
}
pub enum Operation {
    Back,
    Menu,
    ShareFiles,
    Select(PickedPath),
    None,
}
impl Browser {
    /// Network delegates have no picker either. Only Files creates ordinary tabs.
    pub fn ordinary(path: PathBuf) -> Self {
        Self {
            ordinary: true,
            path,
            ..Self::default()
        }
    }

    /// A fresh tab locates a file with the same paginated bookmark used
    /// when navigating back. The listing is still the only row authority.
    pub fn reveal(path: &Path, return_at_start: bool) -> Option<Self> {
        let parent = path.parent().filter(|p| p.is_absolute())?;
        let mut tab = Self::ordinary(parent.to_owned());
        tab.return_at_start = return_at_start;
        tab.hidden = path.file_name()?.as_encoded_bytes().starts_with(b".");
        tab.restoring = Some(Bookmark {
            focus: BrowseFocus {
                path: path.to_owned(),
                index: 0,
            },
            offset: 0,
        });
        Some(tab)
    }

    /// A normal bookmark can fall back to a nearby row. A specific patch
    /// request may never inherit that fallback.
    pub fn patch_for_file(&self, path: &Path) -> Option<PatchCommand> {
        let selected = self.selected()?;
        if selected.directory || selected.path != path {
            return None;
        }
        self.patch_source().map(|(_, command)| command)
    }

    fn share_location(&self) -> bool {
        self.ordinary
            && !self.return_at_start
            && self.picker.is_none()
            && self.path.as_os_str().is_empty()
            && self.filter.is_empty()
            && !self.loading
            && !self.refresh_required
    }

    pub(crate) fn target(&self) -> Target {
        let (layout, grant) = if self.net.active {
            self.net.target()
        } else {
            (self.layout, self.serial)
        };
        Target {
            browser: self.id,
            network: self.net.active,
            layout,
            grant,
        }
    }

    /// Dispatch in the original tab order. Only the owner of a validated
    /// directory reply moves its entries. Broadcasts remain intact for all tabs.
    pub fn network_event(&mut self, c: &mut Context, event: &mut NetworkEvent, visible: bool) {
        if !matches!(self.picker, None | Some(Pick::Source)) {
            return;
        }
        self.net.browser = self.id;
        let locations = match &*event {
            NetworkEvent::Catalog(items)
                if self.path.as_os_str().is_empty()
                    && self.filter.is_empty()
                    && self.net.catalog.as_ref() != Some(items) =>
            {
                Some(self.net.same_connections(items, true))
            }
            _ => None,
        };
        self.net.receive(c, event, self.picker.is_some(), visible);
        if let Some(same_connections) = locations {
            // A connectivity update need not reset the location panel's flow.
            let page = self.listing_page();
            if !same_connections || !self.panel.keeps_scroll_layout(&page) {
                self.layout = self.layout.wrapping_add(1);
            }
            // A removed pin belongs to Network Storage. Do not let the next
            // activation fall through to an unrelated location or sharing.
            if !same_connections
                && self.panel.field().is_some_and(|field| {
                    field.key.starts_with("net.") && page.field(&field.key).is_none()
                })
            {
                self.panel.locate("net");
            }
            self.panel.replace(page);
        }
    }
    pub fn network_selection(&self, browser: u64, serial: u64) -> bool {
        self.id == browser && self.net.selecting == Some(serial)
    }
    /// A cancelled first frame never dispatched its queued reads. Keep the
    /// tab and bookmark, and issue a fresh read only when it is visible again.
    pub fn discard_setup(&mut self, command: &Command) {
        match command {
            Command::Browse(read)
                if self.loading && self.browser_ref() == (read.browser, read.serial) =>
            {
                self.loading = false;
                self.refresh_required = true;
            }
            Command::Network(command) => {
                if let NetworkCommand::Query {
                    serial,
                    query: NetworkQuery::Discover,
                    ..
                } = command.as_ref()
                {
                    self.net.discard_discovery(*serial);
                }
            }
            _ => {}
        }
    }
    pub fn network_active(&self) -> bool {
        self.net.active
    }
    pub fn leave_connection_editor(&mut self, c: &mut Context, visible: bool) {
        self.net.leave_editor(c, self.picker.is_some(), visible);
    }
    pub fn editing_connection(&self) -> bool {
        self.net.active && self.net.editing()
    }
    pub fn take_network_add(&mut self) -> bool {
        self.net.take_add()
    }
    pub fn name(&self) -> String {
        if self.net.active {
            return self.net.name();
        }
        if self.path.as_os_str().is_empty() {
            "位置".into()
        } else {
            self.actual
                .as_ref()
                .unwrap_or(&self.path)
                .file_name()
                .and_then(|p| p.to_str())
                .unwrap_or("文件系统")
                .into()
        }
    }
    pub fn browser_ref(&self) -> (u64, u64) {
        (self.id, self.serial)
    }

    pub fn selected_row(&self) -> Option<usize> {
        self.panel
            .field()?
            .key
            .parse::<usize>()
            .ok()
            .filter(|index| *index < self.entries.len())
    }

    pub fn selected(&self) -> Option<&Item> {
        self.entries.get(self.selected_row()?)
    }

    pub fn refresh_affected(&mut self, c: &mut Context, paths: &[PathBuf]) {
        if paths
            .iter()
            .any(|path| *path == self.path || self.actual.as_ref() == Some(path))
        {
            self.refresh(c);
        }
    }
    fn bookmark(&self) -> Option<Bookmark> {
        let key = &self.panel.field()?.key;
        let position = key.parse::<usize>().ok()?;
        let item = self.entries.get(position)?;
        Some(Bookmark {
            focus: BrowseFocus {
                path: item.path.clone(),
                index: self.start + position,
            },
            offset: self.panel.offset,
        })
    }
    fn remember(&mut self) {
        if let Some(bookmark) = self.bookmark() {
            if self.memory.len() >= 100 {
                self.memory.clear();
            }
            self.memory.insert(self.path.clone(), bookmark);
        }
    }
    pub fn go(&mut self, c: &mut Context, path: PathBuf) {
        if self.path == path {
            self.refresh(c);
            return;
        }
        if self.stack.len() >= 64 {
            self.stack.remove(0);
        }
        self.stack.push(self.path.clone());
        self.navigate(c, path);
    }

    fn navigate(&mut self, c: &mut Context, path: PathBuf) {
        self.remember();
        self.path = path;
        self.actual = None;
        self.filter.clear();
        self.before_search = None;
        let bookmark = self.memory.get(&self.path).cloned();
        c.send(self.request(0, 0, bookmark));
    }
    /// Discard only the synthetic locations page. Inactive tabs cannot
    /// dispatch requests until their client owns the focus generation.
    pub fn invalidate_locations(&mut self) {
        if !self.path.as_os_str().is_empty() {
            return;
        }
        self.invalidate_listing();
    }
    /// Keep a bookmark, never the previous serial's actionable rows.
    pub fn invalidate_listing(&mut self) {
        if self.restoring.is_none() {
            self.restoring = self.bookmark();
        }
        self.loading = false;
        self.ready = false;
        self.inspection = None;
        self.refresh_required = true;
        self.entries.clear();
        self.patch_rows.clear();
        self.error.clear();
        self.rebuild();
    }
    pub fn refresh(&mut self, c: &mut Context) {
        let bookmark = self.bookmark().or_else(|| self.restoring.clone());
        c.send(self.request(0, 0, bookmark));
    }
    /// Reserve the same ID used for listing reads before binding a delegated tab.
    pub fn ensure_id(&mut self) -> u64 {
        if self.id == 0 {
            self.id = SERIAL.fetch_add(1, Ordering::Relaxed);
        }
        self.id
    }

    fn request(&mut self, snapshot: u64, start: usize, bookmark: Option<Bookmark>) -> Command {
        self.ensure_id();
        self.serial = SERIAL.fetch_add(1, Ordering::Relaxed);
        self.inspection = None;
        self.loading = true;
        self.refresh_required = false;
        self.ready = false;
        self.error.clear();
        self.entries.clear();
        self.patch_rows.clear();
        self.truncated = false;
        self.restoring = bookmark;
        self.rebuild();
        Command::Browse(BrowseRequest {
            serial: self.serial,
            browser: self.id,
            path: self.path.clone(),
            hidden: self.hidden,
            query: self.filter.clone(),
            snapshot,
            start,
            focus: self
                .restoring
                .as_ref()
                .map(|bookmark| bookmark.focus.clone()),
            file: None,
        })
    }
    pub fn receive(&mut self, result: Listing) {
        if !self.listing_matches(&result) {
            return;
        }
        if !result.error.is_empty() {
            self.loading = false;
            self.error = result.error;
            self.rebuild();
            return;
        }
        self.loading = false;
        self.ready = true;
        self.snapshot = result.snapshot;
        self.start = result.start;
        self.total = result
            .total
            .max(result.start.saturating_add(result.entries.len()));
        self.truncated = result.truncated;
        self.actual = result
            .parent
            .or_else(|| self.path.is_absolute().then(|| self.path.clone()));
        self.entries = result.entries;
        self.patch_rows = result.patch_rows;
        if let Some(parent) = self.actual.as_ref() {
            for item in &mut self.entries {
                if !item.path.is_absolute() {
                    item.path = parent.join(&item.path);
                }
            }
        }
        self.rebuild();
        if let Some(bookmark) = self.restoring.take() {
            let index = result
                .focus
                .and_then(|index| index.checked_sub(self.start))
                .or_else(|| {
                    self.entries
                        .iter()
                        .position(|item| item.path == bookmark.focus.path)
                });
            if let Some(i) = index {
                self.panel.locate(&i.to_string());
                self.panel.offset = bookmark.offset.min(i);
            }
        }
    }
    fn listing_matches(&self, result: &Listing) -> bool {
        self.loading
            && self.browser_ref() == (result.browser, result.serial)
            && (!result.error.is_empty() || result.path == self.path)
    }

    pub fn waiting_for(&self, result: &Listing) -> bool {
        (self.id == result.browser && self.inspecting(result.serial))
            || self.listing_matches(result)
    }
    fn inspecting(&self, serial: u64) -> bool {
        self.inspection
            .as_ref()
            .is_some_and(|(current, _)| *current == serial)
    }
    fn inspect(&mut self, c: &mut Context) {
        let Some(item) = self.selected().filter(|item| !item.directory) else {
            return;
        };
        let request = BrowseRequest {
            serial: SERIAL.fetch_add(1, Ordering::Relaxed),
            browser: self.id,
            path: self.path.clone(),
            file: item
                .path
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned),
            ..BrowseRequest::default()
        };
        if request.file.is_some() {
            self.inspection = Some((request.serial, item.path.clone()));
            c.send(Command::Browse(request));
            c.message("正在读取文件属性…");
        }
    }
    pub fn receive_inspection(&mut self, c: &mut Context, result: &Listing, visible: bool) -> bool {
        if self.id != result.browser || !self.inspecting(result.serial) {
            return false;
        }
        let (_, path) = self.inspection.take().unwrap();
        if !visible
            || self.net.active
            || c.picker_active()
            || c.panel().is_some()
            || self.selected().is_none_or(|item| item.path != path)
        {
            return true;
        }
        if !result.error.is_empty() {
            c.message(&result.error);
        } else if let (Some(parent), [file]) = (&result.parent, result.entries.as_slice()) {
            let label = if file.detail.is_empty() {
                "文件"
            } else {
                &file.detail
            };
            let size = file.size.map(crate::uri::bytes).unwrap_or_default();
            let mut page = Page::new("file-properties", "文件属性").style(Style::Dialog);
            page.path("path", "路径", parent.join(&file.path).as_path());
            page.push(Field::new("type", "类型").value(label).readonly());
            page.push(Field::new("size", "大小").value(size).readonly());
            page.push(Field::new("leave-properties", "关闭").cancel());
            c.show(page);
        }
        true
    }
    pub fn cancel(&mut self, c: &mut Context) {
        self.net.close(c);
        if self.id != 0 && matches!(self.picker, None | Some(Pick::Source)) {
            network::send(c, NetworkCommand::Close { browser: self.id });
        }
        if let Some(serial) = self
            .inspection
            .take()
            .map(|(serial, _)| serial)
            .or_else(|| self.loading.then_some(self.serial))
        {
            c.send(Command::CancelBrowse {
                browser: self.id,
                serial,
            });
        }
        self.loading = false;
    }
    fn search(&mut self, c: &mut Context, q: String) {
        if q == self.filter {
            return;
        }
        if self.filter.is_empty() {
            self.before_search = self.bookmark();
        }
        let bookmark = if q.is_empty() {
            self.before_search.take()
        } else {
            None
        };
        self.filter = q;
        c.send(self.request(0, 0, bookmark));
    }
    fn turn_page(&mut self, c: &mut Context, forward: bool) {
        if !self.ready || self.snapshot == 0 {
            return;
        }
        let start = if forward {
            let next = self.start + self.entries.len();
            if next >= self.total {
                return;
            }
            next
        } else if let Some(previous) = self.start.checked_sub(1) {
            previous
        } else {
            return;
        };
        c.send(self.request(self.snapshot, start, None));
    }
    fn rebuild(&mut self) {
        self.layout = self.layout.wrapping_add(1);
        self.panel = Panel::new(self.listing_page());
    }

    fn listing_page(&self) -> Page {
        let title = match self.picker {
            Some(Pick::Source) => "选择游戏文件或文件夹",
            Some(Pick::Logo) => "选择游戏 Logo",
            Some(Pick::Icon) => "选择图标",
            Some(Pick::Hero) => "选择横向背景",
            Some(Pick::Cover) => "选择竖版封面",
            Some(Pick::Entry) => "选择启动程序",
            Some(Pick::RepairEntry(_)) => "选择新的启动程序",
            Some(Pick::RepairDirectory(_)) => "选择原游戏的新位置",
            Some(Pick::LocalFile(_)) => "选择本地文件",
            Some(Pick::LocalDirectory(_)) => "选择本地文件夹",
            Some(Pick::Save) => "选择存档目录",
            Some(Pick::Root) | Some(Pick::Directory) => "选择文件夹",
            None if self.path.as_os_str().is_empty() => "位置",
            None => "文件管理",
        };
        let mut page = Page::new("files", title).style(Style::Browser);
        page.note = if self.loading {
            "读取中…".into()
        } else if !self.filter.is_empty() {
            format!("搜索   {}", self.filter)
        } else if self.path.as_os_str().is_empty() {
            if self.net.catalog.is_some() {
                "本机、已挂载的存储与网络连接".into()
            } else {
                "本机与已挂载的存储".into()
            }
        } else {
            self.actual
                .as_ref()
                .unwrap_or(&self.path)
                .to_string_lossy()
                .into()
        };
        page.error = if self.truncated {
            "已达到目录读取上限，结果可能不完整".into()
        } else {
            self.error.clone()
        };
        for (i, item) in self.entries.iter().enumerate() {
            let info = if !item.detail.is_empty() {
                item.detail.clone()
            } else if item.directory {
                "文件夹".into()
            } else {
                item.size.map(crate::uri::bytes).unwrap_or_default()
            };
            let field = entry_field(i.to_string(), &item.name, item.directory, info);
            page.push(if !item.directory && self.picker.is_none() {
                field.menu()
            } else {
                field
            });
        }
        if self.ready {
            page_links(&mut page, self.start, self.entries.len(), self.total);
        }
        if self.path.as_os_str().is_empty()
            && matches!(self.picker, None | Some(Pick::Source))
            && self.filter.is_empty()
        {
            self.net.locations(&mut page)
        }
        if page.fields.is_empty() && !self.loading {
            page.push(if self.error.is_empty() {
                Field::new("empty", "这里没有可显示的文件").readonly()
            } else {
                Field::new("retry", "重新读取").action()
            });
        }
        if self.share_location() {
            page.push(
                Field::new(SHARE_FILES, "远程文件管理")
                    .glyph("wifi")
                    .child(),
            );
        }
        page
    }
    /// Ordinary tabs keep their own history. A jump temporarily stops Back
    /// at its destination, even when the tab already had a parent.
    pub fn set_visit(&mut self, request: Option<u64>) {
        self.visit = request.map(|id| (id, self.path.clone()));
    }

    pub fn visit_at_start(&self) -> Option<u64> {
        self.visit.as_ref().and_then(|(id, path)| {
            (*path == self.path && self.filter.is_empty() && !self.net.active).then_some(*id)
        })
    }

    pub fn up(&mut self, c: &mut Context) -> bool {
        if self.visit_at_start().is_some() {
            return false;
        }
        if !self.filter.is_empty() {
            self.search(c, String::new());
            return true;
        }
        if let Some(p) = self.stack.pop() {
            self.navigate(c, p);
            true
        } else if !self.return_at_start && !self.path.as_os_str().is_empty() {
            self.navigate(c, PathBuf::new());
            true
        } else {
            false
        }
    }
    pub fn select(&self, current: bool) -> Option<PickedPath> {
        if !self.ready {
            return None;
        }
        if current {
            if matches!(self.picker, Some(Pick::RepairEntry(_) | Pick::LocalFile(_))) {
                return None;
            }
            return self.actual.as_ref().map(|path| PickedPath {
                entry_hint: None,
                path: path.clone(),
                directory: true,
            });
        }
        let item = self.selected()?;
        let allowed = match self.picker {
            Some(
                Pick::Directory
                | Pick::Root
                | Pick::Save
                | Pick::RepairDirectory(_)
                | Pick::LocalDirectory(_),
            ) => item.directory,
            Some(
                Pick::Icon
                | Pick::Cover
                | Pick::Logo
                | Pick::Hero
                | Pick::Entry
                | Pick::RepairEntry(_)
                | Pick::LocalFile(_),
            ) => !item.directory,
            _ => true,
        };
        allowed.then(|| PickedPath {
            entry_hint: None,
            path: item.path.clone(),
            directory: item.directory,
        })
    }
    pub fn scroll(&mut self, dy: f32) -> bool {
        if self.net.active {
            return self.net.panel.pan(dy, true);
        }
        !self.loading && self.panel.pan(dy, true)
    }

    pub fn handle(&mut self, c: &mut Context, event: Action) -> Operation {
        use Operation::*;
        if self.net.active && !matches!(event, Action::Receive(Event::Browse(_))) {
            self.net.handle(c, event, self.picker.is_some());
            return None;
        }
        let context = matches!(event, Action::Context(_) | Action::Nav(Nav::Y));
        if let Action::Click(id) | Action::Context(id) = &event {
            if !self.panel.locate(id) {
                return None;
            }
        }
        if matches!(
            event,
            Action::Nav(Nav::A | Nav::Y) | Action::Click(_) | Action::Context(_)
        ) {
            if let Some(key) = self
                .panel
                .field()
                .map(|f| f.key.as_str())
                .filter(|s| *s == "net" || s.starts_with("net."))
            {
                self.net.open(c, key, self.picker.is_some(), context);
                return None;
            }
        }
        let nav = match event {
            Action::Nav(nav) => nav,
            Action::Wheel(_, dy) => {
                self.panel.pan(-dy, false);
                return None;
            }
            Action::Click(_) => Nav::A,
            Action::Context(_) => return Menu,
            Action::Change(key, value) if key == "files.search" => {
                self.search(c, value);
                return None;
            }
            Action::Receive(Event::Browse(result)) => {
                self.receive(result);
                return None;
            }
            _ => return None,
        };
        match nav {
            Nav::Up | Nav::Down | Nav::Lt | Nav::Rt => {
                self.panel.step(nav);
            }
            Nav::B => {
                if !self.up(c) {
                    return Back;
                }
            }
            Nav::A => {
                let key = self.panel.field().map(|field| field.key.as_str());
                if key == Some(SHARE_FILES) && self.share_location() {
                    return ShareFiles;
                } else if matches!(key, Some("previous-page" | "next-page")) {
                    self.turn_page(c, key == Some("next-page"));
                } else if let Some(item) = self.selected() {
                    if item.directory {
                        self.go(c, item.path.clone());
                    } else if self.picker.is_none() {
                        return Menu;
                    } else if let Some(p) = self.select(false) {
                        return Select(p);
                    }
                } else if !self.error.is_empty() {
                    self.refresh(c);
                }
            }
            Nav::Y if self.picker.is_some() => {
                if let Some(p) = self.select(false) {
                    return Select(p);
                } else {
                    c.message("请选择可用项目");
                }
            }
            Nav::X | Nav::Y => return Menu,
            Nav::Search => c.edit("files.search", "搜索当前目录", &self.filter, 180, false),
            _ => {}
        }
        None
    }
    pub fn menu(&self, c: &mut Context, files: bool) {
        self.menu_with_actions(c, files, Vec::new());
    }

    /// Bind the menu to the exact delivered row, even across a local refresh.
    fn patch_source(&self) -> Option<(String, PatchCommand)> {
        let row = self.selected_row()?;
        if !self.ready
            || self.picker.is_some()
            || self.net.active
            || self.path.as_os_str().is_empty()
            || !self.patch_rows.contains(&row)
        {
            return None;
        }
        let (browser, serial) = self.browser_ref();
        Some((
            format!("patch-{browser}-{serial}-{row}"),
            PatchCommand::FromFiles {
                browser,
                serial,
                row,
            },
        ))
    }
    pub fn menu_with_actions(&self, c: &mut Context, files: bool, extra: Vec<Field>) {
        let mut p = Page::new(
            "file-actions",
            self.selected().map_or("文件管理", |it| &it.name),
        )
        .style(Style::Dialog);
        // Keep the file manager's default action and group game operations
        // before the longer list of file-management commands.
        let mut extra = extra.into_iter();
        if let Some(primary) = extra.next() {
            p.push(primary);
        }
        if files {
            p.push(
                Field::new("send", "作为游戏导入")
                    .off(self.selected().is_none())
                    .jump(),
            );
            if let Some((key, _)) = self.patch_source() {
                p.push(Field::new(key, "作为游戏补丁安装").glyph("gamepad").jump());
            }
        }
        p.fields.extend(extra);
        if files {
            p.push(
                Field::new("inspect-file", "文件属性")
                    .off(self.selected().is_none_or(|item| item.directory))
                    .child(),
            );
        }
        if !files
            && matches!(
                self.picker,
                Some(
                    Pick::Source
                        | Pick::Root
                        | Pick::Directory
                        | Pick::Save
                        | Pick::RepairDirectory(_)
                        | Pick::LocalDirectory(_)
                )
            )
        {
            p.push(
                Field::new("current", "选择当前目录")
                    .off(!self.ready || self.actual.is_none())
                    .action(),
            );
        }
        if self.ready && self.start > 0 {
            p.push(Field::new("previous-page", "上一页").action());
        }
        if self.ready && self.start + self.entries.len() < self.total {
            p.push(Field::new("next-page", "下一页").action());
        }
        p.push(Field::new("roots", "所有位置").glyph("folder").jump());
        p.push(Field::new("search", "搜索当前目录").action());
        p.push(Field::new("refresh", "重新读取").action());
        p.push(
            Field::new(
                "hidden",
                if self.hidden {
                    "隐藏点文件"
                } else {
                    "显示隐藏文件"
                },
            )
            .action(),
        );
        if files {
            p.push(Field::new("close", "关闭标签页").action());
        } else {
            p.push(Field::new("done", "返回向导").action());
        }
        c.show(p);
    }
    pub fn menu_action(&mut self, c: &mut Context, key: &str) -> Operation {
        match key {
            key if key.starts_with("patch-") => {
                if let Some((_, request)) = self.patch_source().filter(|(id, _)| id == key) {
                    c.send(Command::Patch(request));
                }
            }
            "roots" => self.go(c, PathBuf::new()),
            "search" => c.edit("files.search", "搜索当前目录", &self.filter, 180, false),
            "refresh" => self.refresh(c),
            "previous-page" => self.turn_page(c, false),
            "next-page" => self.turn_page(c, true),
            "hidden" => {
                self.hidden = !self.hidden;
                self.refresh(c);
            }
            "inspect-file" => self.inspect(c),
            "send" | "current" => {
                if let Some(p) = self.select(key == "current") {
                    return Operation::Select(p);
                }
            }
            "done" => return Operation::Back,
            _ => {}
        }
        Operation::None
    }
    fn reusable_listing(&self, role: Role) -> Option<Target> {
        (self.ordinary
            && role == Role::Files
            && self.ready
            && self.id != 0
            && self.picker.is_none()
            && !self.path.as_os_str().is_empty()
            && self.filter.is_empty()
            && !self.entries.is_empty())
        .then(|| self.target())
    }

    pub fn render(&mut self, c: &mut Context) {
        if self.net.active {
            return self.net.render(c, self.picker.is_some());
        }
        if c.active && !c.picker_active() && self.refresh_required {
            self.refresh(c);
        }
        c.w.set_page(true);
        let content = if let Some(source) = self.reusable_listing(c.role) {
            self.panel.render_pane(
                &mut c.art,
                &c.w,
                false,
                true,
                c.input_epoch,
                crate::panel::Pane::Files(source),
            )
        } else {
            c.render_panel(&mut self.panel, true)
        };
        c.w.set_data(content);
        let up = if self.path.as_os_str().is_empty()
            || self.visit_at_start().is_some()
            || (self.return_at_start && self.stack.is_empty() && self.filter.is_empty())
        {
            "返回"
        } else {
            "上一级"
        };
        if self.picker.is_some() {
            c.set_base_hints(&[
                (Nav::B, up),
                (Nav::X, "菜单"),
                (Nav::Y, "选择"),
                (Nav::Lt, "回到顶部"),
                (Nav::Rt, "下翻"),
            ]);
        } else {
            c.set_base_hints(&[
                (Nav::X, "新建标签"),
                (Nav::Close, "关标签"),
                (Nav::Y, "菜单"),
                (Nav::B, up),
            ]);
        }
    }
}
pub(crate) fn entry_field(key: String, name: &str, directory: bool, detail: String) -> Field {
    let field = Field::new(key, name)
        .glyph(if directory { "folder" } else { "file" })
        .value(detail);
    if directory {
        field.child()
    } else {
        field
    }
}

pub(crate) fn page_links(page: &mut Page, start: usize, count: usize, total: usize) {
    if start > 0 {
        page.push(Field::new("previous-page", "上一页").action());
    }
    if start.saturating_add(count) < total {
        page.push(Field::new("next-page", "下一页").action());
    }
}

pub fn is_root(path: &Path) -> bool {
    path.as_os_str().is_empty()
}

#[derive(Default)]
pub struct SourceScope {
    pending: Option<(LocalSelection, Vec<u8>)>,
}

fn needs_scope(path: &Path, directory: bool) -> bool {
    !directory
        && path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
}

fn import_scope(key: &str) -> Page {
    Page::new(key, "选择导入范围")
        .style(Style::Dialog)
        .note("游戏含其他文件时，请选整个目录。")
}

fn scope_choices(file: PickedPath) -> Vec<(u8, PickedPath)> {
    (0..=PickedPath::MAX_SCOPE)
        .filter_map(|depth| file.import_scope(depth).map(|choice| (depth, choice)))
        .collect()
}

impl SourceScope {
    pub fn offer(
        &mut self,
        c: &mut Context,
        browser: &Browser,
        selection: PickedPath,
    ) -> Option<LocalSelection> {
        if browser.path.as_os_str().is_empty() {
            c.message("请先打开文件夹，再选择要导入的项目");
            return None;
        }
        let choice = if selection.directory && browser.actual.as_ref() == Some(&selection.path) {
            FileChoice::Current
        } else {
            let index = browser.selected_row()?;
            let item = browser.entries.get(index)?;
            if item.path != selection.path || item.directory != selection.directory {
                return None;
            }
            FileChoice::Row(index)
        };
        let local = LocalSelection {
            browser: browser.id,
            serial: browser.serial,
            purpose: browser.picker.unwrap_or(Pick::Source),
            choice,
            scope: 0,
        };
        if local.purpose != Pick::Source || !needs_scope(&selection.path, selection.directory) {
            return Some(local);
        }
        let choices = scope_choices(selection);
        self.pending = Some((local, choices.iter().map(|(depth, _)| *depth).collect()));
        let mut page = import_scope("source-scope");
        for (depth, choice) in &choices {
            let name = choice
                .path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy();
            let label = if choice.directory {
                format!("目录  {name}")
            } else {
                format!("仅此 EXE  {name}")
            };
            page.push(
                Field::new(format!("scope-{depth}"), label)
                    .note(choice.path.to_string_lossy())
                    .action(),
            );
        }
        page.push(Field::new("scope-cancel", "取消").cancel());
        c.show(page);
        None
    }

    pub fn accept(&mut self, key: &str) -> Option<LocalSelection> {
        let (mut local, depths) = self.pending.take()?;
        let depth = key.strip_prefix("scope-")?.parse::<u8>().ok()?;
        if !depths.contains(&depth) {
            return None;
        }
        local.scope = depth;
        Some(local)
    }

    pub fn dismiss(&mut self) -> bool {
        self.pending.take().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_visit_stops_only_on_the_original_unfiltered_directory() {
        let mut tab = Browser::ordinary("/games".into());
        tab.stack.push(PathBuf::new());
        tab.set_visit(Some(7));
        assert_eq!(tab.visit_at_start(), Some(7));
        tab.filter = "filter".into();
        assert_eq!(tab.visit_at_start(), None);
        tab.filter.clear();
        tab.path.push("nested");
        assert_eq!(tab.visit_at_start(), None);
        tab.path.pop();
        assert_eq!(tab.visit_at_start(), Some(7));
        tab.set_visit(None);
        assert_eq!(tab.visit_at_start(), None);
        assert_eq!(tab.stack, [PathBuf::new()]);
    }

    #[test]
    fn only_an_ordinary_locations_page_offers_sharing() {
        let offers = |tab: &Browser| tab.listing_page().field(SHARE_FILES).is_some();
        let mut tab = Browser::ordinary(PathBuf::new());
        assert!(offers(&tab));
        assert!(!offers(&Browser::default())); // Unfiltered network delegate.
        assert!(!offers(&Browser::ordinary("/local".into())));
        tab.picker = Some(Pick::Source);
        assert!(!offers(&tab));
        tab.picker = None;
        tab.filter = "game".into();
        assert!(!offers(&tab));
        tab.filter.clear();
        tab.invalidate_locations();
        assert!(!offers(&tab));
        let Command::Browse(request) = tab.request(0, 0, None) else {
            unreachable!()
        };
        assert!(!offers(&tab));
        tab.receive(Listing {
            browser: request.browser,
            serial: request.serial,
            error: "offline".into(),
            ..Default::default()
        });
        assert!(tab.panel.page.field("retry").is_some());
        assert!(tab.panel.page.field(SHARE_FILES).is_some());
    }

    #[test]
    fn local_receipts_only_change_the_matching_local_target() {
        let mut tab = Browser {
            path: "/local".into(),
            ..Default::default()
        };
        let Command::Browse(first) = tab.request(0, 0, None) else {
            unreachable!()
        };
        let Command::Browse(second) = tab.request(0, 0, None) else {
            unreachable!()
        };
        let waiting = tab.target();
        let mut reply = Listing {
            browser: first.browser,
            serial: first.serial,
            path: first.path,
            ..Default::default()
        };
        assert!(!tab.waiting_for(&reply));
        tab.receive(reply.clone());
        reply.serial = second.serial;
        reply.path = "/wrong".into();
        assert!(!tab.waiting_for(&reply));
        tab.receive(reply.clone());
        assert_eq!(waiting, tab.target());

        tab.net.active = true;
        let remote = tab.target();
        assert!(!waiting.keeps_scroll(remote));
        reply.path = second.path;
        assert!(tab.waiting_for(&reply));
        tab.receive(reply.clone());
        assert!(tab.ready && !tab.waiting_for(&reply));
        assert_eq!(remote, tab.target());
        tab.net.active = false;
        let loaded = tab.target();
        assert!(!waiting.keeps_scroll(loaded));
        reply.serial = first.serial;
        tab.receive(reply);
        tab.invalidate_locations();
        assert_eq!(loaded, tab.target());
    }

    #[test]
    fn revealing_a_patch_requires_the_exact_requested_file_on_the_delivered_page() {
        let path = Path::new("/games/pack.zip");
        let mut tab = Browser::reveal(path, true).unwrap();
        let Command::Browse(read) = tab.request(0, 0, tab.restoring.clone()) else {
            panic!()
        };
        assert_eq!(read.path, Path::new("/games"));
        assert_eq!(read.focus.unwrap().path, path);
        let mut reply = Listing {
            browser: read.browser,
            serial: read.serial,
            path: read.path,
            start: 96,
            total: 98,
            focus: Some(97),
            entries: vec![
                Item::default(),
                Item {
                    path: "other.zip".into(),
                    ..Default::default()
                },
            ],
            patch_rows: vec![1],
            ..Default::default()
        };
        let mut stale = reply.clone();
        stale.serial -= 1;
        tab.receive(stale);
        assert!(tab.patch_for_file(path).is_none());
        tab.receive(reply.clone());
        assert!(tab.patch_for_file(path).is_none());
        let mut tab = Browser::reveal(path, true).unwrap();
        let Command::Browse(read) = tab.request(0, 0, tab.restoring.clone()) else {
            panic!()
        };
        reply.browser = read.browser;
        reply.serial = read.serial;
        reply.entries[1].path = "pack.zip".into();
        tab.receive(reply);
        assert_eq!(tab.selected().unwrap().path, path);
        assert_eq!(
            tab.patch_for_file(path),
            Some(PatchCommand::FromFiles {
                browser: read.browser,
                serial: read.serial,
                row: 1,
            })
        );
        tab.entries[1].directory = true;
        assert!(tab.patch_for_file(path).is_none());
    }

    #[test]
    fn patch_menu_names_a_local_row_in_one_ordinary_snapshot_only() {
        let mut tab = Browser {
            path: "/mods".into(),
            ..Default::default()
        };
        let Command::Browse(read) = tab.request(0, 96, None) else {
            unreachable!()
        };
        tab.receive(Listing {
            browser: read.browser,
            serial: read.serial,
            path: read.path,
            start: 96,
            total: 98,
            entries: vec![Item::default(), Item::default()],
            patch_rows: vec![1],
            ..Default::default()
        });
        assert!(tab.patch_source().is_none());
        tab.panel.locate("1");
        let (key, source) = tab.patch_source().unwrap();
        assert_eq!(
            source,
            PatchCommand::FromFiles {
                browser: read.browser,
                serial: read.serial,
                row: 1
            }
        );
        tab.picker = Some(Pick::Source);
        assert!(tab.patch_source().is_none());
        tab.picker = None;
        tab.net.active = true;
        assert!(tab.patch_source().is_none());
        tab.net.active = false;
        tab.serial += 1;
        assert_ne!(tab.patch_source().unwrap().0, key);
        tab.path.clear();
        assert!(tab.patch_source().is_none());
    }
    #[test]
    fn remote_selection_receipt_dismisses_only_the_submitting_browser_once() {
        let mut browser = Browser {
            id: 19,
            ..Default::default()
        };
        browser.net.selecting = Some(31);
        assert!(!browser.network_selection(18, 31));
        assert!(!browser.network_selection(19, 30));
        assert!(browser.network_selection(19, 31));
        browser.net.selecting = None;
        assert!(!browser.network_selection(19, 31));
    }

    #[test]
    fn cancelled_setup_reloads_only_the_affected_picker_with_a_new_request() {
        let mut tab = Browser {
            path: "/tmp".into(),
            picker: Some(Pick::Root),
            ..Default::default()
        };
        let old = tab.request(0, 0, None);
        let current = tab.request(0, 0, None);
        tab.discard_setup(&old);
        assert!(tab.loading && !tab.refresh_required);
        let (_, serial) = tab.browser_ref();
        tab.discard_setup(&current);
        assert!(!tab.loading && tab.refresh_required);
        let Command::Browse(next) = tab.request(0, 0, None) else {
            unreachable!()
        };
        assert_ne!(next.serial, serial);
        assert!(tab.loading && !tab.refresh_required);
        assert_eq!(tab.picker, Some(Pick::Root));
    }

    #[test]
    fn changed_library_retires_the_old_locations_request_in_every_tab() {
        let mut tabs = [
            Browser::default(),
            Browser::default(),
            Browser {
                path: "/Downloads".into(),
                ..Default::default()
            },
        ];
        for (i, b) in tabs.iter_mut().enumerate() {
            let Command::Browse(request) = b.request(0, 0, None) else {
                unreachable!()
            };
            b.invalidate_locations();
            let mut old = Listing {
                browser: request.browser,
                serial: request.serial,
                path: request.path,
                ..Default::default()
            };
            if i < 2 {
                assert!(!b.ready && !b.waiting_for(&old) && b.refresh_required);
                let Command::Browse(new) = b.request(0, 0, None) else {
                    unreachable!()
                };
                assert!(!b.refresh_required);
                b.receive(old.clone());
                assert!(!b.ready && b.loading);
                old.serial = new.serial;
            } else {
                assert!(!b.refresh_required && b.waiting_for(&old));
            }
            b.receive(old);
            assert!(b.ready);
        }
    }
    #[test]
    fn late_result_and_error_with_empty_path_cannot_select_current_directory() {
        let mut b = Browser {
            serial: 19,
            id: 3,
            loading: true,
            path: "/game".into(),
            picker: Some(Pick::Source),
            ..Default::default()
        };
        let mut r = Listing {
            serial: 18,
            browser: 3,
            error: "无法浏览该位置".into(),
            ..Default::default()
        };
        b.receive(r.clone());
        assert!(b.loading);
        r.serial = 19;
        r.browser = 4;
        b.receive(r.clone());
        assert!(b.loading);
        r.browser = 3;
        b.receive(r);
        assert!(!b.loading);
        assert_eq!(b.path, Path::new("/game"));
        assert_eq!(b.select(false), None);
        assert_eq!(b.select(true), None);
    }

    #[test]
    fn cross_page_bookmark_reconstructs_selection_and_offset() {
        let mut b = Browser {
            path: "/game".into(),
            ..Default::default()
        };
        let bookmark = Bookmark {
            focus: BrowseFocus {
                path: "/game/focus".into(),
                index: 102,
            },
            offset: 4,
        };
        let Command::Browse(request) = b.request(0, 0, Some(bookmark)) else {
            panic!()
        };
        assert_eq!(request.focus.unwrap().path, Path::new("/game/focus"));
        b.receive(Listing {
            browser: request.browser,
            serial: request.serial,
            path: b.path.clone(),
            parent: Some(b.path.clone()),
            start: 96,
            focus: Some(102),
            entries: (0..12)
                .map(|i| Item {
                    name: format!("item-{i}"),
                    path: if i == 6 {
                        "focus".into()
                    } else {
                        format!("item-{i}").into()
                    },
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        });
        assert_eq!(b.select(false).unwrap().path, Path::new("/game/focus"));
        assert_eq!(b.panel.offset, 4);
        assert!(b.select(true).unwrap().directory);
    }

    #[test]
    fn only_executable_files_need_a_scope_choice() {
        assert!(needs_scope(Path::new("launch.ExE"), false));
        assert!(!needs_scope(Path::new("save.exe"), true));
        assert!(!needs_scope(Path::new("game.exe.rar"), false));
        assert!(!needs_scope(Path::new("game"), false));
    }

    #[test]
    fn scope_choices_default_to_file_and_keep_actual_depths() {
        let file = |path: &str| PickedPath {
            entry_hint: None,
            path: path.into(),
            directory: false,
        };
        let source = file("/one/two/three/four/five/Test.EXE");
        let choices = scope_choices(source.clone());
        assert_eq!(choices.len(), 5);
        assert_eq!(choices[0], (0, source));
        assert_eq!(choices[1].1.path, Path::new("/one/two/three/four/five"));
        assert_eq!(choices[4].1.path, Path::new("/one/two"));
        assert!(choices[1..].iter().all(|(_, choice)| choice.directory));
        assert_eq!(
            choices.iter().map(|(depth, _)| *depth).collect::<Vec<_>>(),
            [0, 1, 2, 3, 4]
        );
        assert_eq!(
            choices[1].1.entry_hint.as_deref(),
            Some(Path::new("Test.EXE"))
        );
        assert_eq!(
            choices[4].1.entry_hint.as_deref(),
            Some(Path::new("three/four/five/Test.EXE"))
        );
        assert_eq!(
            scope_choices(file("/test.exe")),
            vec![(0, file("/test.exe"))]
        );
        let shallow = scope_choices(file("/one/test.exe"));
        assert_eq!(
            shallow.iter().map(|(depth, _)| *depth).collect::<Vec<_>>(),
            [0, 1]
        );
    }

    #[test]
    fn scope_accept_uses_offered_depth_not_option_position() {
        let local = || LocalSelection {
            browser: 7,
            serial: 11,
            purpose: Pick::Source,
            choice: FileChoice::Row(3),
            scope: 0,
        };
        for depth in [0, 2, 4] {
            let mut scope = SourceScope {
                pending: Some((local(), vec![0, 2, 4])),
            };
            assert_eq!(
                scope.accept(&format!("scope-{depth}")).unwrap().scope,
                depth
            );
            assert!(scope.accept(&format!("scope-{depth}")).is_none());
        }
        for key in ["scope-1", "scope-3", "scope-5", "scope-256", "scope-cancel"] {
            let mut scope = SourceScope {
                pending: Some((local(), vec![0, 2, 4])),
            };
            assert!(scope.accept(key).is_none());
            assert!(!scope.dismiss());
        }
    }

    #[test]
    fn repair_pickers_keep_files_and_directories_separate() {
        let mut browser = Browser {
            path: "/game".into(),
            picker: Some(Pick::RepairEntry(41)),
            ..Default::default()
        };
        let Command::Browse(request) = browser.request(0, 0, None) else {
            panic!()
        };
        browser.receive(Listing {
            browser: request.browser,
            serial: request.serial,
            path: browser.path.clone(),
            entries: vec![
                Item {
                    name: "bin".into(),
                    path: "bin".into(),
                    directory: true,
                    ..Default::default()
                },
                Item {
                    name: "game.exe".into(),
                    path: "game.exe".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        });
        assert_eq!(browser.selected().unwrap().name, "bin");
        assert!(browser.select(false).is_none());
        assert!(browser.select(true).is_none());
        browser.picker = Some(Pick::LocalFile(41));
        assert!(browser.select(false).is_none());
        assert!(browser.select(true).is_none());
        browser.picker = Some(Pick::LocalDirectory(41));
        assert_eq!(browser.select(false).unwrap().path, Path::new("/game/bin"));
        assert_eq!(browser.select(true).unwrap().path, Path::new("/game"));
        browser.picker = Some(Pick::RepairDirectory(42));
        assert_eq!(browser.select(false).unwrap().path, Path::new("/game/bin"));
        assert_eq!(browser.select(true).unwrap().path, Path::new("/game"));
        browser.panel.step(Nav::Down);
        assert!(browser.select(false).is_none());
        browser.picker = Some(Pick::RepairEntry(43));
        assert_eq!(
            browser.select(false).unwrap().path,
            Path::new("/game/game.exe")
        );
    }
}
