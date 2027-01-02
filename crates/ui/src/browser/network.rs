use super::{connection::Editor, *};

mod credentials;
mod discovery;
use credentials::{AccessIssue, PasswordPrompt};
use discovery::AddPage;

#[derive(Default)]
pub(super) struct Network {
    pub catalog: Option<Vec<NetworkSummary>>,
    pub active: bool,
    pub panel: Panel,
    detail: Panel,
    add: Option<AddPage>,
    edit: Option<Editor>,
    path: Option<RemotePath>,
    entries: Vec<RemoteItem>,
    matches: Option<Vec<usize>>,
    omitted: usize,
    page: usize,
    snapshot: u64,
    layout: u64,
    restore: Option<String>,
    filter: String,
    pending: Option<(u64, NetworkQuery)>,
    login_cancelling: bool,
    saving: Option<u64>,
    plain_ftp: Option<PlainConfirmation>,
    challenge: Option<PasswordPrompt>,
    forget: Option<RemotePath>,
    issue: Option<AccessIssue>,
    menu: Option<ConnectionInfo>,
    scope: Vec<(u8, RemoteSource)>,
    error: String,
    pub(super) browser: u64,
    pub(super) selecting: Option<u64>,
    requested: Option<u64>,
    delegation: Option<u64>,
    checkpoints: Vec<(usize, String, String)>,
}
struct PlainConfirmation {
    serial: u64,
    choice: Nav,
    endpoint: ConnectionInfo,
}

const PAGE: usize = 256;
pub(super) fn send(c: &mut Context, cmd: NetworkCommand) {
    c.send(Command::Network(Box::new(cmd)))
}
fn action(key: &str, label: &str) -> Field {
    Field::new(key, label).action()
}
fn change_account_entry(key: &str, picker: bool) -> Field {
    if picker {
        action(key, "在文件管理中更换账号")
    } else {
        action(key, "更换账号").jump()
    }
}
fn menu(label: &str) -> Page {
    Page::new("network-menu", label).style(Style::Dialog)
}
fn identity(ep: &Endpoint) -> &str {
    if ep.user.is_empty() {
        "访客"
    } else {
        &ep.user
    }
}
impl Network {
    pub(super) fn target(&self) -> (u64, u64) {
        (self.layout, self.snapshot)
    }

    fn items(&self) -> &[NetworkSummary] {
        self.catalog.as_deref().unwrap_or_default()
    }
    pub(super) fn same_connections(&self, next: &[NetworkSummary], pinned_only: bool) -> bool {
        let shown = |item: &&NetworkSummary| !pinned_only || item.info.pinned;
        self.items()
            .iter()
            .filter(shown)
            .map(|item| (&item.info.key, item.info.revision))
            .eq(next
                .iter()
                .filter(shown)
                .map(|item| (&item.info.key, item.info.revision)))
    }

    fn find(&self, id: &str) -> Option<&NetworkSummary> {
        self.items().iter().find(|i| i.info.key == id)
    }
    pub fn name(&self) -> String {
        self.path
            .as_ref()
            .and_then(|p| {
                p.parts
                    .last()
                    .cloned()
                    .or_else(|| self.find(&p.key).map(|s| s.info.label.clone()))
            })
            .unwrap_or_else(|| "网络存储".into())
    }
    pub fn locations(&self, page: &mut Page) {
        if self.catalog.is_none() {
            return;
        }
        page.push(
            action("net", "网络存储")
                .child()
                .glyph("folder")
                .value(format!("{} 个连接", self.items().len())),
        );
        for item in self.items().iter().filter(|i| i.info.pinned) {
            page.push(
                action(&format!("net.{}", item.info.key), &item.info.label)
                    .child()
                    .glyph("folder")
                    .value(item.info.endpoint.protocol.label()),
            );
        }
    }
    pub fn cancel(&mut self, c: &mut Context) {
        if let Some((serial, _)) = self.pending.take() {
            send(c, NetworkCommand::Cancel(serial))
        }
        self.login_cancelling = false;
        self.challenge = None;
    }
    fn request_login_cancel(&mut self) -> Option<NetworkCommand> {
        let Some((serial, NetworkQuery::Authenticate { .. })) = self.pending.as_ref() else {
            return None;
        };
        (!std::mem::replace(&mut self.login_cancelling, true))
            .then_some(NetworkCommand::Cancel(*serial))
    }
    pub(super) fn pending_query(&self, serial: u64) -> Option<&NetworkQuery> {
        self.pending
            .as_ref()
            .filter(|(id, _)| *id == serial)
            .map(|(_, query)| query)
    }

    fn take_reply(&mut self, serial: u64) -> Option<NetworkQuery> {
        self.pending_query(serial)?;
        let (_, query) = self.pending.take()?;
        self.login_cancelling = false;
        Some(query)
    }
    pub(super) fn discard_discovery(&mut self, serial: u64) {
        if matches!(self.pending, Some((id, NetworkQuery::Discover)) if id == serial) {
            self.pending = None;
            self.add = None;
            self.active = false;
            self.delegation = None;
        }
    }
    pub fn leave_editor(&mut self, c: &mut Context, picker: bool, visible: bool) {
        let dialog = self.plain_ftp.take().is_some();
        let probe_prompt = self.challenge.take_if(PasswordPrompt::is_probe).is_some();
        if visible && (dialog || probe_prompt) {
            c.clear();
        }
        if matches!(self.pending, Some((_, NetworkQuery::Probe { .. }))) {
            self.cancel(c);
        }
        if let Some(serial) = self.saving {
            send(c, NetworkCommand::Cancel(serial));
        }
        if self
            .edit
            .as_mut()
            .is_some_and(Editor::clear_temporary_access)
        {
            self.rebuild(picker);
        }
    }
    pub fn close(&mut self, c: &mut Context) {
        self.reset(c);
        if let Some(request) = self.delegation.take() {
            send(
                c,
                NetworkCommand::CancelAdd {
                    browser: self.browser,
                    request,
                },
            );
        }
    }
    pub fn take_add(&mut self) -> bool {
        self.delegation.take().is_some()
    }
    fn save(&mut self, c: &mut Context, info: ConnectionInfo) {
        if self.saving.is_none() {
            let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
            self.saving = Some(serial);
            send(
                c,
                NetworkCommand::Save {
                    serial,
                    login: self.edit.as_ref().and_then(Editor::login),
                    info,
                    browser: self.browser,
                    request: self.delegation,
                },
            );
        }
    }
    fn reset(&mut self, c: &mut Context) {
        if self.snapshot != 0 {
            send(
                c,
                NetworkCommand::Release {
                    browser: self.browser,
                    snapshot: self.snapshot,
                },
            );
        }
        if let Some((snapshot, NetworkQuery::List(_) | NetworkQuery::Authenticate { .. })) =
            &self.pending
        {
            send(
                c,
                NetworkCommand::Release {
                    browser: self.browser,
                    snapshot: *snapshot,
                },
            );
        }
        self.selecting = None;
        if let Some(serial) = self.saving.take() {
            send(c, NetworkCommand::Cancel(serial));
        }
        self.end_discovery(c);
        self.cancel(c);
        self.add = None;
        self.edit = None;
        self.plain_ftp = None;
        self.path = None;
        self.menu = None;
        self.forget = None;
        self.issue = None;
        self.scope.clear();
        self.clear_entries();
        self.checkpoints.clear();
        self.restore = None;
        self.page = 0;
        self.filter.clear();
        self.error.clear();
    }
    pub fn open(&mut self, c: &mut Context, key: &str, picker: bool, context: bool) {
        self.reset(c);
        self.active = true;
        self.rebuild(picker);
        if let Some(id) = key.strip_prefix("net.") {
            self.panel.locate(key);
            if let Some(item) = self.find(id) {
                if context {
                    self.manage(c, id, picker)
                } else {
                    self.list(c, item.info.root());
                    self.rebuild(picker);
                }
            }
        }
    }
    fn at_server(&self) -> bool {
        self.path.as_ref().is_some_and(|p| {
            p.parts.is_empty()
                && self
                    .current(p)
                    .is_some_and(|item| item.info.endpoint.server_root())
        })
    }
    fn rebuild(&mut self, picker: bool) {
        let mut page = if let Some(edit) = &self.edit {
            edit.page()
        } else if let Some(add) = &self.add {
            add.page(self.pending.is_some(), !self.error.is_empty())
        } else if let Some(path) = &self.path {
            let mut p = Page::new("network-list", self.name()).style(Style::Browser);
            let label = self.find(&path.key).map_or("", |s| s.info.label.as_str());
            let server = self.at_server();
            p.note = if server {
                "只读  ·  全部共享".into()
            } else {
                format!("只读  ·  {label} / {}", path.parts.join(" / "))
            };
            if self.omitted != 0 {
                p.note = format!("已略过 {} 个不支持的项目  ·  {}", self.omitted, p.note);
            }
            if !self.filter.is_empty() {
                p.note += &format!("  ·  搜索 {}", self.filter)
            }
            self.recovery(&mut p, picker);
            if self.issue.is_none() && !self.error.is_empty() {
                p.push(action("retry", "重新连接"));
            }
            let count = self.match_count();
            let start = self.page * PAGE;
            for i in self.visible_indices() {
                let e = &self.entries[i];
                p.push(
                    {
                        let entry = action(&format!("entry.{i}"), &e.name);
                        if e.directory || server {
                            entry.child()
                        } else if picker {
                            entry
                        } else {
                            entry.menu()
                        }
                    }
                    .glyph(if e.directory { "folder" } else { "file" })
                    .value(if server {
                        "共享".into()
                    } else if e.directory {
                        "文件夹".into()
                    } else {
                        e.size
                            .map(crate::uri::bytes)
                            .unwrap_or_else(|| "文件".into())
                    }),
                );
            }
            if self.page > 0 {
                p.push(action("prev", "上一页"))
            }
            if count > start + PAGE {
                p.push(action("next", "下一页"))
            }
            if p.fields.is_empty() && self.pending.is_none() {
                p.push(action(
                    "retry",
                    if !self.filter.is_empty() {
                        "没有匹配项，重新读取"
                    } else if self.omitted > 0 {
                        "没有可浏览的项目，重新读取"
                    } else if server {
                        "没有可列出的共享，重新读取"
                    } else {
                        "目录为空，重新读取"
                    },
                ))
            }
            p
        } else {
            let mut p = Page::new("connections", "网络存储").style(Style::Browser);
            self.recovery(&mut p, picker);
            for item in self.items() {
                let info = &item.info;
                let ep = &info.endpoint;
                let state = if item.blocked && !item.connected {
                    "需要重新登录"
                } else if item.busy {
                    "使用中"
                } else if item.connected {
                    "已连接"
                } else {
                    "按需连接"
                };
                let pin = if info.pinned { "已固定 · " } else { "" };
                p.push(
                    action(&format!("net.{}", info.key), &info.label)
                        .child()
                        .glyph("folder")
                        .value(format!("{pin}{state}"))
                        .note(format!(
                            "{}  ·  {}:{}  ·  {}",
                            item.info.endpoint.protocol.label(),
                            ep.host,
                            ep.port,
                            identity(ep)
                        )),
                );
            }
            p.push(if picker {
                action("new", "在文件管理中添加").jump()
            } else {
                action("new", "添加连接").child()
            });
            p
        };
        if self.login_cancelling {
            page.note = "正在取消登录…".into()
        } else if self.pending.is_some() && (self.edit.is_some() || self.add.is_none()) {
            page.note = "连接中…".into()
        }
        if self.saving.is_some() {
            page.note = "正在保存连接…".into();
        }
        page.error = self.error.clone();
        // Numeric entry keys are indices into a snapshot. The same index
        // can now name another object, even with an unchanged row count.
        if !self.panel.keeps_scroll_layout(&page)
            || self
                .panel
                .page
                .fields
                .iter()
                .zip(&page.fields)
                .any(|(old, new)| {
                    old.key.starts_with("entry.")
                        && (old.label != new.label || old.icon != new.icon)
                })
        {
            self.layout = self.layout.wrapping_add(1);
        }
        if self.panel.page.id == page.id {
            self.panel.replace(page)
        } else {
            self.panel = Panel::new(page)
        }
    }
    fn query(&mut self, c: &mut Context, query: NetworkQuery, password: Option<String>) -> u64 {
        self.cancel(c);
        let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
        self.error.clear();
        self.selecting = None;
        self.pending = Some((serial, query.clone()));
        send(
            c,
            NetworkCommand::Query {
                browser: self.browser,
                serial,
                query,
                password,
            },
        );
        serial
    }
    fn list(&mut self, c: &mut Context, path: RemotePath) {
        self.issue = None;
        if self.path.as_ref() != Some(&path) {
            self.filter.clear();
            self.page = 0;
            self.clear_entries();
            self.panel = Panel::default();
        }
        self.path = Some(path.clone());
        self.query(c, NetworkQuery::List(path), None);
    }
    fn probe(&mut self, c: &mut Context, ep: Endpoint, configuration: Option<RemotePath>) {
        if configuration
            .as_ref()
            .is_some_and(|path| self.current(path).is_none())
        {
            self.error = NetworkError::Changed.message().into();
            return;
        }
        let user = !ep.user.is_empty();
        let query = NetworkQuery::Probe {
            endpoint: ep,
            configuration,
        };
        let password = self
            .edit
            .as_ref()
            .and_then(Editor::login)
            .map(|l| l.password);
        if user && password.is_none() {
            if self.edit.as_ref().is_some_and(|e| e.info.key.is_empty()) {
                self.panel.locate("password");
                self.error = "请先填写密码".into();
            } else {
                self.challenge(c, query)
            }
        } else {
            self.query(c, query, password);
        }
    }
    fn edit(&mut self, c: &mut Context, info: ConnectionInfo, copy: bool) {
        self.reset(c);
        self.active = true;
        self.edit = Some(Editor::new(info, copy));
        self.rebuild(false);
    }
    fn manage(&mut self, c: &mut Context, id: &str, picker: bool) {
        let Some(item) = self.find(id) else { return };
        let info = &item.info;
        let mut page = menu(&info.label);
        let ep = &info.endpoint;
        page.note = format!(
            "{}  ·  {}:{}  ·  {}  ·  {}",
            info.endpoint.protocol.label(),
            ep.host,
            ep.port,
            identity(ep),
            credentials::status(item),
        );
        page.push(action("open", "打开").child());
        page.push(if ep.user.is_empty() {
            change_account_entry("login-edit", picker)
        } else {
            action("login-edit", "重新输入密码")
        });
        page.push(action("password-forget", "忘记密码"));
        if picker {
            self.menu = Some(info.clone());
            c.show(page);
            return;
        }
        page.push(action("test", "测试连接"));
        page.push(action("edit", "编辑").child());
        page.push(action(
            "toggle",
            if info.pinned {
                "取消固定"
            } else {
                "固定到位置"
            },
        ));
        page.push(action("duplicate", "复制为新连接").child());
        if item.connected || item.remembered {
            page.push(action("disconnect", "断开"))
        }
        page.push(action("remove", "移除"));
        self.menu = Some(info.clone());
        c.show(page);
    }
    fn chosen(&self) -> Option<RemoteSource> {
        let mut location = self.path.clone()?;
        let key = &self.panel.field()?.key;
        let item = self
            .entries
            .get(key.strip_prefix("entry.")?.parse::<usize>().ok()?)?;
        location.parts.push(item.name.clone());
        Some(RemoteSource {
            location,
            directory: item.directory,
        })
    }
    fn can_import(&self, path: &RemotePath) -> bool {
        self.current(path)
            .is_some_and(|item| item.info.can_import(path))
    }
    fn submit_source(&mut self, c: &mut Context, source: RemoteSource, scope: u8) {
        if self.selecting.is_none() && self.snapshot != 0 {
            let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
            self.selecting = Some(serial);
            send(
                c,
                NetworkCommand::Select {
                    browser: self.browser,
                    serial,
                    snapshot: self.snapshot,
                    source,
                    scope,
                },
            );
        }
    }
    fn select(&mut self, c: &mut Context) {
        let Some(source) = self.chosen().filter(|s| self.can_import(&s.location)) else {
            return;
        };
        if !source
            .location
            .parts
            .last()
            .is_some_and(|name| needs_scope(Path::new(name), source.directory))
        {
            self.submit_source(c, source, 0);
            return;
        }
        let mut page = import_scope("network-menu");
        self.scope.clear();
        let mut parent = source.location.clone();
        page.push(action("scope.0", "仅此 EXE").note(parent.parts.join("/")));
        self.scope.push((0, source.clone()));
        for depth in 1..=PickedPath::MAX_SCOPE {
            parent.parts.pop();
            if !self.can_import(&parent) {
                break;
            }
            let Some(name) = parent.parts.last() else {
                break;
            };
            page.push(
                action(&format!("scope.{depth}"), &format!("目录  {name}"))
                    .note(parent.parts.join("/")),
            );
            self.scope.push((depth, source.clone()));
        }
        c.show(page);
    }
    fn directory_menu(&self, c: &mut Context, picker: bool) {
        let mut p = menu(&self.name());
        if self.chosen().is_some_and(|s| self.can_import(&s.location)) {
            p.push(if picker {
                action("pick", "选择")
            } else {
                action("pick", "作为游戏导入").jump()
            })
        }
        p.push(action("search", "搜索当前目录"));
        p.push(action("retry", "刷新"));
        p.push(action("manage", "管理连接").menu());
        if !picker {
            p.push(action("close", "关闭标签页"))
        }
        c.show(p)
    }
    fn clear_entries(&mut self) {
        self.entries = Vec::new();
        self.matches = None;
        self.omitted = 0;
        self.snapshot = 0;
    }
    fn refresh_matches(&mut self) {
        self.matches = (!self.filter.is_empty()).then(|| {
            let filter = self.filter.to_lowercase();
            self.entries
                .iter()
                .enumerate()
                .filter_map(|(index, item)| {
                    item.name.to_lowercase().contains(&filter).then_some(index)
                })
                .collect()
        });
    }
    fn set_filter(&mut self, filter: String) {
        if self.filter != filter {
            self.filter = filter;
            self.refresh_matches();
        }
    }
    fn match_count(&self) -> usize {
        self.matches.as_ref().map_or(self.entries.len(), Vec::len)
    }
    fn visible_indices(&self) -> impl Iterator<Item = usize> + '_ {
        let start = self.page * PAGE;
        (start..(start + PAGE).min(self.match_count())).map(|position| {
            self.matches
                .as_ref()
                .map_or(position, |rows| rows[position])
        })
    }
    fn listed(
        &mut self,
        serial: u64,
        path: RemotePath,
        list: &mut Vec<RemoteItem>,
        omitted: usize,
        picker: bool,
    ) {
        if self.path.as_ref() != Some(&path) {
            self.filter.clear();
            self.page = 0;
            self.checkpoints.clear();
            self.restore = None;
            self.panel = Panel::default();
        }
        let previous = self.chosen().and_then(|s| s.location.parts.last().cloned());
        self.path = Some(path);
        self.issue = None;
        self.snapshot = serial;
        // Both a listing and a successful login can yield an empty directory.
        // The caller has checked the pending serial and path or login revision.
        self.entries = std::mem::take(list);
        self.omitted = omitted;
        self.refresh_matches();
        self.page = self.page.min(self.match_count().saturating_sub(1) / PAGE);
        self.error.clear();
        self.rebuild(picker);
        if let Some(focus) = self.restore.take().or(previous) {
            if let Some(i) = self.entries.iter().position(|entry| entry.name == focus) {
                // Panel::replace already retained the anchor for an unchanged row.
                let key = format!("entry.{i}");
                if self.panel.field().is_none_or(|f| f.key != key) {
                    self.panel.locate(&key);
                }
            }
        }
        if self.panel.field().is_none() {
            self.panel.index = 0;
        }
    }
    pub fn receive(
        &mut self,
        c: &mut Context,
        event: &mut NetworkEvent,
        picker: bool,
        visible: bool,
    ) {
        match event {
            NetworkEvent::Catalog(items) => {
                if self.catalog.as_ref() == Some(items) {
                    return;
                }
                if self.active
                    && self.panel.page.id == "connections"
                    && !self.same_connections(items, false)
                {
                    self.layout = self.layout.wrapping_add(1);
                }
                self.catalog = Some(items.clone());
                if !self.active {
                    return;
                }
                if self.edit.as_ref().is_some_and(|edit| {
                    !edit.info.key.is_empty() && self.current(&edit.info.root()).is_none()
                }) {
                    self.leave_editor(c, picker, visible);
                    self.edit = None;
                    self.error = NetworkError::Changed.message().into();
                    if visible {
                        c.clear();
                    }
                }
                if self.path.as_ref().is_some_and(|p| {
                    self.find(&p.key)
                        .is_none_or(|s| s.info.revision != p.revision)
                }) {
                    self.reset(c);
                    self.active = false;
                    if visible {
                        c.clear()
                    }
                    return;
                }
                if self
                    .issue
                    .as_ref()
                    .is_some_and(|issue| self.current(&issue.path).is_none())
                {
                    self.issue = None;
                    self.error.clear();
                }
            }
            NetworkEvent::Add { request, browser }
                if !picker && *browser == self.browser && self.delegation.is_none() =>
            {
                self.delegation = Some(*request);
                if visible && c.active {
                    self.add(c);
                } else {
                    self.reset(c);
                    self.active = true;
                    self.add = Some(AddPage::default());
                }
            }
            NetworkEvent::Saved { serial, result } if self.saving == Some(*serial) => {
                self.saving = None;
                match result {
                    Ok(id) => {
                        self.delegation = None;
                        self.reset(c);
                        self.active = true;
                        self.rebuild(picker);
                        self.panel.locate(&format!("net.{id}"));
                        if visible {
                            c.message("已保存连接");
                        }
                        return;
                    }
                    Err(error) => self.error = error.message().into(),
                }
            }
            NetworkEvent::AddFinished {
                request,
                browser,
                serial,
                result,
            } if picker && *browser == self.browser => {
                if *request != 0 {
                    send(
                        c,
                        NetworkCommand::AckAdd {
                            browser: self.browser,
                            request: *request,
                        },
                    );
                }
                if self.requested != Some(*serial) {
                    return;
                }
                self.requested = None;
                match result {
                    Ok(id) => {
                        self.open(c, "net", true, false);
                        self.panel.locate(&format!("net.{id}"));
                        return;
                    }
                    Err(NetworkError::Cancelled) => return,
                    Err(error) => self.error = error.message().into(),
                }
            }
            NetworkEvent::Selected {
                browser,
                serial,
                result,
            } if *browser == self.browser && self.selecting == Some(*serial) => {
                self.selecting = None;
                if let Err(error) = result {
                    self.error = error.message().into();
                    if visible {
                        c.message(error.message());
                    }
                }
            }
            NetworkEvent::Error { browser, error } if *browser == self.browser => {
                self.error = error.message().into();
                if visible {
                    c.message(error.message());
                }
            }
            NetworkEvent::Discovered { serial, result } => {
                if !self.discovery_result(*serial, result) {
                    return;
                }
            }
            NetworkEvent::DiscoveryReset => {
                if !self.reset_discovery(c) {
                    return;
                }
            }
            NetworkEvent::Result {
                serial,
                result: Err(NetworkError::Cancelled),
                ..
            } if self.saving == Some(*serial) => {
                self.saving = None;
                self.error = NetworkError::Cancelled.message().into();
            }
            NetworkEvent::Result {
                serial,
                result,
                omitted,
            } => {
                let Some(query) = self.take_reply(*serial) else {
                    return;
                };
                match result {
                    Err(error) => match query {
                        NetworkQuery::List(path) => {
                            self.access_failed(c, path, *error, false, picker, visible)
                        }
                        NetworkQuery::Authenticate { .. } if *error == NetworkError::Cancelled => {
                            self.error = "已取消登录".into();
                        }
                        NetworkQuery::Authenticate { path, .. } => {
                            self.access_failed(c, path, *error, true, picker, visible)
                        }
                        _ => {
                            self.error = error.message().into();
                        }
                    },
                    Ok(list) => match query {
                        NetworkQuery::List(p) if self.path.as_ref() == Some(&p) => {
                            self.listed(*serial, p, list, *omitted, picker);
                            return;
                        }
                        NetworkQuery::Authenticate { path, remember }
                            if self.current(&path).is_some() =>
                        {
                            self.listed(*serial, path, list, *omitted, picker);
                            if visible && c.active {
                                c.message(if remember {
                                    "已保存密码"
                                } else {
                                    "已登录本次会话"
                                });
                            }
                            return;
                        }
                        NetworkQuery::Probe { .. } if visible => {
                            c.message("连接成功，可以读取目录")
                        }
                        _ => {}
                    },
                }
            }
            _ => return,
        }
        if self.active {
            self.rebuild(picker)
        }
    }
    fn change(&mut self, c: &mut Context, k: &str, v: &str, picker: bool) {
        if let Some(depth) = k.strip_prefix("scope.").and_then(|n| n.parse::<u8>().ok()) {
            if let Some((_, s)) = self.scope.iter().find(|(offered, _)| *offered == depth) {
                self.submit_source(c, s.clone(), depth);
            }
            self.scope.clear();
            return;
        }
        match k {
            "login-cancel" | "login-confirm-forget" => {
                self.finish_forget(c, k == "login-confirm-forget")
            }
            "issue-login" | "issue-session" | "issue-check" | "issue-account" | "issue-manage" => {
                self.issue_action(c, k, picker)
            }
            "net-search" => {
                self.page = 0;
                self.set_filter(v.into());
                self.panel = Panel::default();
            }
            "new-smb" => self.add(c),
            "pick" => self.select(c),
            "search" => c.edit("net-search", "搜索当前目录", &self.filter, 180, false),
            "retry" => {
                if let Some(p) = self.path.clone() {
                    self.list(c, p)
                }
            }
            "manage" => {
                if let Some(path) = self.path.clone() {
                    self.manage(c, &path.key, picker)
                }
            }
            _ if self.edit.is_some() => {
                let edit = self.edit.as_mut().unwrap();
                let before = edit.value().ok().map(|info| info.endpoint);
                let result = edit.apply(k, v);
                let changed = edit.value().ok().map(|info| info.endpoint) != before;
                if changed {
                    self.plain_ftp = None;
                    self.cancel(c);
                }
                self.error = result.err().unwrap_or_default().into();
            }
            _ => {
                let Some(mut info) = self
                    .menu
                    .as_ref()
                    .and_then(|info| self.current(&info.root()))
                    .map(|item| item.info.clone())
                else {
                    return;
                };
                match k {
                    "open" => self.list(c, self.manage_target(&info)),
                    "login-edit" => self.prompt_login(c, self.manage_target(&info), picker),
                    "password-forget" => self.confirm_forget(c, self.manage_target(&info)),
                    _ if picker => {}
                    "test" => {
                        let configuration = info.root();
                        self.probe(c, info.endpoint, Some(configuration));
                    }
                    "edit" | "duplicate" => self.edit(c, info, k == "duplicate"),
                    "toggle" => {
                        info.pinned = !info.pinned;
                        self.save(c, info);
                    }
                    "disconnect" => send(
                        c,
                        NetworkCommand::Disconnect {
                            browser: self.browser,
                            path: info.root(),
                        },
                    ),
                    "remove" => {
                        let page = Page::new("forget", "移除此连接？")
                            .style(Style::Confirm)
                            .note("关联标签将返回位置，未下载的任务需要重选。远端文件和已下载数据会保留。");
                        c.show(page.fields([
                            Field::new("cancel", "取消").cancel(),
                            Field::new("forget", "移除").confirm(Emphasis::Danger),
                        ]));
                    }
                    "forget" => send(
                        c,
                        NetworkCommand::Remove {
                            browser: self.browser,
                            path: info.root(),
                        },
                    ),
                    _ => {}
                }
            }
        }
    }
    fn editor_action(&mut self, c: &mut Context, nav: Nav, key: &str) {
        let edit = self.edit.as_ref().unwrap();
        if matches!(nav, Nav::X | Nav::Y) {
            match edit.value() {
                Err(message) => self.error = message.into(),
                Ok(info) if info.endpoint.requires_confirmation() => {
                    self.confirm_plain_ftp(c, nav, info);
                }
                Ok(info) if nav == Nav::Y => self.save(c, info),
                Ok(info) => {
                    let configuration = (!info.key.is_empty()).then(|| info.root());
                    self.probe(c, info.endpoint, configuration);
                }
            }
            return;
        }
        let Some(field) = self.panel.field() else {
            return;
        };
        match key {
            "account" => {
                let values = ["访客", "账号"];
                c.show(
                    menu(&field.label).fields(
                        values
                            .iter()
                            .enumerate()
                            .map(|(i, v)| action(&format!("opt.{key}.{i}"), v)),
                    ),
                );
            }
            "transport" => c.show(menu("传输方式").fields([
                action("opt.transport.0", "FTPS / 显式 TLS"),
                action("opt.transport.1", "FTP / 明文"),
            ])),
            "password" => match edit.value() {
                Ok(_) => c.edit("password", "连接密码", "", 255, true),
                Err(message) => self.error = message.into(),
            },
            "pin" | "advanced" | "remember" => self.change(c, key, "", false),
            _ => c.edit(
                key,
                &field.label,
                &field.value,
                if key == "port" { 5 } else { 512 },
                false,
            ),
        }
    }
    fn confirm_plain_ftp(&mut self, c: &mut Context, choice: Nav, endpoint: ConnectionInfo) {
        let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
        self.plain_ftp = Some(PlainConfirmation {
            serial,
            choice,
            endpoint,
        });
        c.show(Page::new("plain-ftp", "使用明文 FTP？")
            .style(Style::Confirm)
            .note("同一网络中的其他设备可能看到服务器、账号、密码和传输内容。此确认仅用于这条连接。")
            .fields([
                Field::new(format!("plain-ftp.back.{serial}"), "返回").cancel(),
                Field::new(format!("plain-ftp.confirm.{serial}"), "使用明文 FTP").confirm(Emphasis::Warning),
            ]));
    }

    fn finish_plain_ftp(&mut self, c: &mut Context, field: &str) {
        let Some((action, id)) = field
            .strip_prefix("plain-ftp.")
            .and_then(|rest| rest.split_once('.'))
        else {
            return;
        };
        let Some(confirm) = self
            .plain_ftp
            .take_if(|prompt| id.parse::<u64>().ok() == Some(prompt.serial))
        else {
            return;
        };
        if action != "confirm" {
            return;
        }
        let Some(edit) = self
            .edit
            .as_mut()
            .filter(|edit| edit.value().ok().as_ref() == Some(&confirm.endpoint))
        else {
            return;
        };
        edit.confirm_plain();
        self.editor_action(c, confirm.choice, "");
    }

    fn back(&mut self, c: &mut Context, picker: bool) {
        if self.plain_ftp.take().is_some() {
            return;
        }
        if self.edit.is_none() && self.add.is_some() {
            self.close(c);
            return;
        }
        if let Some((_, NetworkQuery::Authenticate { .. })) = self.pending {
            if let Some(cancel) = self.request_login_cancel() {
                send(c, cancel);
            }
            return;
        }
        if self.pending.is_some() {
            self.cancel(c);
            if self.path.is_some() && self.entries.is_empty() {
                self.reset(c);
            } else {
                self.error = "已取消".into();
            }
            return;
        }
        if self.edit.is_some() && self.add.is_some() {
            self.edit = None;
            self.discover(c);
        } else if self.edit.is_some() || self.add.is_some() {
            self.close(c);
        } else if !self.filter.is_empty() {
            self.set_filter(String::new());
            self.page = 0
        } else if let Some(mut path) = self.path.clone() {
            if path.parts.pop().is_some() {
                self.list(c, path);
                if let Some((page, filter, index)) = self.checkpoints.pop() {
                    self.page = page;
                    self.set_filter(filter);
                    self.restore = Some(index);
                }
            } else {
                self.reset(c);
                self.rebuild(picker);
                self.panel.locate(&format!("net.{}", path.key));
            }
        } else {
            self.reset(c);
            self.active = false
        }
    }
    pub fn handle(&mut self, c: &mut Context, event: Action, picker: bool) {
        if let Some(serial) = self.saving {
            if matches!(event, Action::Nav(Nav::B)) {
                // Wait for the authoritative reply in case publication already completed.
                send(c, NetworkCommand::Cancel(serial));
            }
            return;
        }
        let nav = match event {
            Action::Nav(n) => n,
            Action::Wheel(_, dy) => {
                self.panel.pan(-dy, false);
                return;
            }
            Action::Click(ref id) | Action::Context(ref id) => {
                if !self.panel.locate(id) {
                    return;
                }
                if matches!(event, Action::Context(_)) {
                    Nav::Y
                } else {
                    Nav::A
                }
            }
            Action::Change(key, value) => {
                if key == "password" {
                    if let Some(edit) = self.edit.as_mut() {
                        self.error = edit.set_password(value).err().unwrap_or_default().into();
                    }
                } else if key.starts_with("plain-ftp.") {
                    self.finish_plain_ftp(c, &key);
                } else if key.starts_with("net-password.") {
                    self.submit_password(c, &key, value);
                } else if let Some((k, v)) =
                    key.strip_prefix("opt.").and_then(|s| s.split_once('.'))
                {
                    self.change(c, k, v, picker)
                } else {
                    self.change(c, &key, &value, picker)
                }
                self.rebuild(picker);
                return;
            }
            _ => return,
        };
        let key = self
            .panel
            .field()
            .map(|f| f.key.clone())
            .unwrap_or_default();
        match nav {
            Nav::B => self.back(c, picker),
            Nav::A if self.add.is_some() && self.edit.is_none() => self.add_action(c, &key),
            Nav::X if self.add.is_some() && self.edit.is_none() => {
                if self.pending.is_none() {
                    self.discover(c);
                }
            }
            _ if self.pending.is_some() && (self.add.is_none() || self.edit.is_some()) => return,
            Nav::Up | Nav::Down | Nav::Left | Nav::Right | Nav::Lt | Nav::Rt => {
                self.panel.step(nav);
                return;
            }
            Nav::A | Nav::X | Nav::Y if self.edit.is_some() => self.editor_action(c, nav, &key),
            Nav::Search if self.path.is_some() => self.change(c, "search", "", picker),
            Nav::A if key == "prev" || key == "next" => {
                if key == "prev" {
                    self.page = self.page.saturating_sub(1)
                } else {
                    self.page += 1
                }
                self.panel = Panel::default()
            }
            Nav::A if key == "retry" => self.change(c, "retry", "", picker),
            Nav::A if key.starts_with("issue-") => self.change(c, &key, "", picker),
            Nav::A if key == "new" => {
                if picker {
                    let serial = *self
                        .requested
                        .get_or_insert_with(|| SERIAL.fetch_add(1, Ordering::Relaxed));
                    send(
                        c,
                        NetworkCommand::Add {
                            browser: self.browser,
                            serial,
                        },
                    )
                } else {
                    self.add(c);
                }
            }
            Nav::A | Nav::Y if key.starts_with("net.") => {
                let id = &key[4..];
                if nav == Nav::Y {
                    self.manage(c, id, picker)
                } else if let Some(item) = self.find(id) {
                    self.list(c, item.info.root())
                }
            }
            Nav::A if self.path.is_some() => {
                if let Some(source) = self.chosen() {
                    if source.directory {
                        self.checkpoints.push((
                            self.page,
                            self.filter.clone(),
                            source.location.parts.last().cloned().unwrap_or_default(),
                        ));
                        self.list(c, source.location);
                    } else if picker {
                        self.select(c)
                    } else {
                        self.directory_menu(c, picker)
                    }
                }
            }
            Nav::Y if picker => self.select(c),
            Nav::X | Nav::Y if self.path.is_some() => self.directory_menu(c, picker),
            Nav::Y if !picker => c.show(menu("网络存储").fields([
                action("new-smb", "添加网络连接").child(),
                action("close", "关闭标签页"),
            ])),
            _ => return,
        }
        self.rebuild(picker)
    }
    pub fn editing(&self) -> bool {
        self.edit.is_some() || self.add.is_some()
    }
    fn selected_detail(&self) -> Option<Page> {
        let key = &self.panel.field()?.key;
        if key == "new" && !self.items().is_empty() {
            return Some(
                Page::new("connection-new", "添加连接")
                    .note("连接到共享文件夹，按需浏览和导入游戏。"),
            );
        }
        let id = key.strip_prefix("net.")?;
        let summary = self.find(id)?;
        let info = &summary.info;
        let ep = &info.endpoint;
        let share = match &ep.protocol {
            NetworkProtocol::Smb { share, .. } => share.as_str(),
            _ => "",
        };
        let mut detail = Page::new("connection-detail", &info.label);
        let row =
            |key: &str, title: &str, value: &str| Field::new(key, title).value(value).readonly();
        detail.push(row("type", "协议", ep.protocol.label()));
        detail.push(row("server", "服务器", &format!("{}:{}", ep.host, ep.port)));
        let path = std::iter::once(share)
            .filter(|share| !share.is_empty())
            .chain(ep.base.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join("/");
        detail.push(row(
            "path",
            "范围",
            if ep.server_root() {
                "全部共享"
            } else {
                if path.is_empty() {
                    "/"
                } else {
                    &path
                }
            },
        ));
        detail.push(row("identity", "身份", identity(ep)));
        detail.push(row("credential", "密码", credentials::status(summary)));
        detail.push(row(
            "pinned",
            "固定到位置",
            if info.pinned { "是" } else { "否" },
        ));
        Some(detail)
    }
    pub fn render(&mut self, c: &mut Context, picker: bool) {
        c.w.set_page(true);
        if let Some(detail) = self.selected_detail() {
            self.detail.replace(detail);
            c.render_detail(&mut self.detail);
        }
        let content = c.render_panel(&mut self.panel, true);
        c.w.set_data(content);
        if self.edit.is_some() {
            c.set_base_hints(&[
                (
                    Nav::B,
                    if self.add.is_some() {
                        "返回"
                    } else {
                        "取消"
                    },
                ),
                (Nav::X, "测试"),
                (Nav::Y, "保存"),
            ])
        } else if self.add.is_some() {
            c.set_base_hints(&[(Nav::B, "返回"), (Nav::X, "重新扫描")])
        } else if picker {
            if self.at_server() {
                c.set_base_hints(&[(Nav::B, "返回"), (Nav::X, "菜单")])
            } else if self.path.is_some() {
                c.set_base_hints(&[(Nav::B, "返回"), (Nav::X, "菜单"), (Nav::Y, "选择")])
            } else if self
                .panel
                .field()
                .is_some_and(|field| field.key.starts_with("net."))
            {
                c.set_base_hints(&[(Nav::B, "返回"), (Nav::Y, "管理连接")])
            } else {
                c.set_base_hints(&[(Nav::B, "返回")])
            }
        } else {
            c.set_base_hints(&[(Nav::B, "返回"), (Nav::X, "新建标签"), (Nav::Y, "菜单")])
        }
    }
}

#[test]
fn abandoned_discovery_only_resets_the_matching_delegation() {
    let mut network = Network {
        active: true,
        delegation: Some(11),
        pending: Some((4, NetworkQuery::Discover)),
        add: Some(AddPage::default()),
        ..Default::default()
    };
    network.discard_discovery(3);
    assert!(network.active && network.delegation == Some(11) && network.pending.is_some());
    network.discard_discovery(4);
    assert!(!network.active && network.delegation.is_none());
    assert!(network.add.is_none() && network.pending.is_none());
}

#[test]
fn partial_results_do_not_create_selectable_rows_or_leak_into_the_next_listing() {
    let mut browser = Network::default();
    let path = RemotePath::default();
    browser.listed(1, path.clone(), &mut Vec::new(), 2, false);
    assert!(browser.panel.page.note.contains("已略过 2"));
    assert!(browser.panel.page.fields[0].label.contains("没有可浏览"));
    assert!(browser.chosen().is_none());
    let item = RemoteItem {
        name: "visible".into(),
        directory: true,
        size: None,
        modified: None,
    };
    browser.listed(2, path.clone(), &mut vec![item], 1, true);
    assert_eq!(browser.panel.page.fields.len(), 1);
    assert!(browser.panel.page.note.contains("已略过 1"));
    browser.listed(3, path, &mut Vec::new(), 0, false);
    assert!(!browser.panel.page.note.contains("已略过"));
    assert!(browser.panel.page.fields[0].label.contains("目录为空"));
}

#[cfg(test)]
fn fixture_entries(count: usize) -> Vec<RemoteItem> {
    (0..count)
        .map(|index| RemoteItem {
            name: format!(
                "{index:05}{}",
                if index.is_multiple_of(2) {
                    "-Game"
                } else {
                    "-Guide"
                }
            ),
            directory: false,
            size: None,
            modified: None,
        })
        .collect()
}

#[test]
fn accepted_directory_takes_the_reply_buffer_including_empty_results() {
    let mut browser = Network::default();
    let path = RemotePath::default();
    let mut rows = fixture_entries(32_768);
    let buffer = rows.as_ptr();
    let last_name = rows.last().unwrap().name.as_ptr();
    browser.listed(41, path.clone(), &mut rows, 3, false);
    assert_eq!(browser.entries.as_ptr(), buffer);
    assert_eq!(browser.entries.last().unwrap().name.as_ptr(), last_name);
    assert_eq!(rows.capacity(), 0);
    assert_eq!((browser.snapshot, browser.omitted), (41, 3));

    browser.set_filter("game".into());
    browser.page = 63;
    browser.rebuild(false);
    assert!(browser.panel.locate("entry.32766"));
    let mut refreshed = fixture_entries(32_768);
    browser.listed(42, path.clone(), &mut refreshed, 1, true);
    assert_eq!(browser.page, 63);
    assert_eq!(browser.match_count(), 16_384);
    assert_eq!(browser.chosen().unwrap().location.parts, ["32766-Game"]);
    assert_eq!((browser.snapshot, browser.omitted), (42, 1));

    // An empty directory is still an authoritative snapshot.
    let mut empty = Vec::with_capacity(4);
    let allocated = empty.as_ptr();
    browser.listed(43, path, &mut empty, 0, true);
    assert_eq!(browser.entries.as_ptr(), allocated);
    assert_eq!((browser.snapshot, browser.omitted), (43, 0));
    assert!(browser.entries.is_empty() && browser.chosen().is_none());
    assert_eq!(browser.page, 0);
}

#[test]
fn identical_remote_rows_keep_motion_but_not_the_old_selection_grant() {
    let mut tab = Browser::default();
    tab.net.active = true;
    let path = RemotePath::default();
    let mut rows = fixture_entries(60);
    tab.net.listed(7, path.clone(), &mut rows.clone(), 0, false);
    assert!(tab.net.panel.locate("entry.6"));
    tab.net.panel.restore_anchor(23.5);
    let first = tab.target();
    let anchor = tab.net.panel.anchor();
    assert_eq!(anchor, Some(23.5));
    tab.net.listed(8, path.clone(), &mut rows.clone(), 0, false);
    assert_ne!(first, tab.target());
    assert!(first.keeps_scroll(tab.target()));
    assert_eq!(anchor, tab.net.panel.anchor());
    rows[0].name = "another".into();
    tab.net.listed(9, path.clone(), &mut rows.clone(), 0, false);
    assert!(!first.keeps_scroll(tab.target()));
    let changed = tab.target();
    rows[0].directory = true;
    tab.net.listed(10, path, &mut rows, 0, false);
    assert!(!changed.keeps_scroll(tab.target()));
}

#[test]
fn directory_matching_preserves_entry_indices_on_page_turn_and_query_change() {
    let mut browser = Network::default();
    let path = RemotePath::default();
    browser.listed(1, path.clone(), &mut fixture_entries(1024), 0, false);
    assert!(browser.matches.is_none());

    browser.set_filter("GAME".into());
    assert_eq!(browser.match_count(), 512);
    browser.page = 1;
    browser.rebuild(false);
    assert_eq!(browser.panel.page.fields[0].key, "entry.512");
    assert!(browser.panel.locate("entry.512"));
    assert_eq!(browser.chosen().unwrap().location.parts, ["00512-Game"]);
    assert_eq!(browser.visible_indices().last(), Some(1022));

    browser.set_filter("Guide".into());
    assert_eq!(browser.match_count(), 512);
    assert_eq!(browser.visible_indices().next(), Some(513));
    browser.listed(2, path, &mut fixture_entries(4), 0, false);
    assert_eq!(browser.page, 0);
    assert_eq!(browser.visible_indices().collect::<Vec<_>>(), [1, 3]);
    browser.clear_entries();
    assert!(browser.matches.is_none());
    assert_eq!(browser.match_count(), 0);
}

#[test]
fn login_cancel_preserves_the_pending_reply_until_the_matching_serial() {
    let path = RemotePath::default();
    let mut browser = Network {
        path: Some(path.clone()),
        ..Default::default()
    };
    for remember in [false, true] {
        browser.pending = Some((
            9,
            NetworkQuery::Authenticate {
                path: path.clone(),
                remember,
            },
        ));
        assert!(matches!(
            browser.request_login_cancel(),
            Some(NetworkCommand::Cancel(9))
        ));
        browser.rebuild(true);
        assert_eq!(browser.panel.page.note, "正在取消登录…");
        assert!(browser.request_login_cancel().is_none());
        assert!(browser.pending_query(8).is_none());
        assert!(browser.pending_query(9).is_some());
        assert!(browser.take_reply(8).is_none());
        assert!(browser.pending_query(9).is_some());
        assert!(browser.login_cancelling);
        assert!(matches!(
            browser.take_reply(9),
            Some(NetworkQuery::Authenticate { remember: saved, .. }) if saved == remember
        ));
        assert!(!browser.login_cancelling);
        assert!(browser.take_reply(9).is_none());
    }
}

#[test]
#[ignore = "manual remote listing index benchmark"]
fn benchmark_remote_listing_page_indices() {
    use std::{hint::black_box, time::Instant};

    let mut browser = Network {
        entries: fixture_entries(32_768),
        ..Default::default()
    };
    for filter in ["", "Game"] {
        let start = Instant::now();
        browser.set_filter(filter.into());
        let index_time = start.elapsed();
        let pages = browser.match_count().div_ceil(PAGE);
        let rounds = 512;

        let start = Instant::now();
        let mut previous = 0;
        for round in 0..rounds {
            let filter = black_box(filter).to_lowercase();
            let matches = black_box(&browser.entries)
                .iter()
                .enumerate()
                .filter(|(_, item)| filter.is_empty() || item.name.to_lowercase().contains(&filter))
                .collect::<Vec<_>>();
            previous += matches
                .iter()
                .skip(round % pages * PAGE)
                .take(PAGE)
                .map(|(i, _)| *i)
                .sum::<usize>();
        }
        let previous_time = start.elapsed();

        let start = Instant::now();
        let mut cached = 0;
        for round in 0..rounds {
            browser.page = round % pages;
            cached += black_box(&browser).visible_indices().sum::<usize>();
        }
        let cached_time = start.elapsed();
        assert_eq!(black_box(previous), black_box(cached));
        eprintln!(
            "{filter:?}: {rounds} pages, previous {previous_time:?}, index {index_time:?}, indexed pages {cached_time:?}"
        );
    }
}
