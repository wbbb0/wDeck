use super::{connection::Editor, *};

#[derive(Default)]
pub(super) struct Network {
    pub catalog: Option<Vec<NetworkSummary>>,
    pub active: bool,
    pub panel: Panel,
    detail: Panel,
    edit: Option<Editor>,
    path: Option<RemotePath>,
    entries: Vec<RemoteItem>,
    page: usize,
    snapshot: u64,
    restore: Option<String>,
    filter: String,
    pending: Option<(u64, NetworkQuery)>,
    challenge: Option<NetworkQuery>,
    menu: Option<ConnectionInfo>,
    scope: Vec<RemoteSource>,
    shares: Vec<RemoteItem>,
    error: String,
    from_import: bool,
    checkpoints: Vec<(usize, String, String)>,
}
const PAGE: usize = 256;
fn send(c: &mut Context, cmd: NetworkCommand) {
    c.send(Command::Network(Box::new(cmd)))
}
fn action(key: &str, label: &str) -> Field {
    Field::new(key, label).action()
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
    fn items(&self) -> &[NetworkSummary] {
        self.catalog.as_deref().unwrap_or_default()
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
                .glyph("folder")
                .value(format!("{} 个连接", self.items().len())),
        );
        for item in self.items().iter().filter(|i| i.info.pinned) {
            page.push(
                action(&format!("net.{}", item.info.key), &item.info.label)
                    .glyph("folder")
                    .value("SMB"),
            );
        }
    }
    pub fn cancel(&mut self, c: &mut Context) {
        if let Some((serial, _)) = self.pending.take() {
            send(c, NetworkCommand::Cancel(serial))
        }
        self.challenge = None;
    }
    pub fn close(&mut self, c: &mut Context) {
        self.cancel(c);
        if std::mem::take(&mut self.from_import) {
            send(c, NetworkCommand::CancelAdd);
        }
    }
    fn reset(&mut self, c: &mut Context) {
        self.cancel(c);
        self.edit = None;
        self.path = None;
        self.menu = None;
        self.scope.clear();
        self.entries.clear();
        self.checkpoints.clear();
        self.restore = None;
        self.snapshot = 0;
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
                if context && !picker {
                    self.manage(c, id)
                } else {
                    self.list(c, item.info.root(), picker)
                }
            }
        }
    }
    fn rebuild(&mut self, picker: bool) {
        let mut page = if let Some(edit) = &self.edit {
            edit.page()
        } else if let Some(path) = &self.path {
            let mut p = Page::new("network-list", self.name()).style(Style::Browser);
            let label = self.find(&path.key).map_or("", |s| s.info.label.as_str());
            p.note = format!("只读  ·  {label} / {}", path.parts.join(" / "));
            if !self.filter.is_empty() {
                p.note += &format!("  ·  搜索 {}", self.filter)
            }
            let filter = self.filter.to_lowercase();
            let matches = self
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| filter.is_empty() || e.name.to_lowercase().contains(&filter))
                .collect::<Vec<_>>();
            if !self.error.is_empty() {
                p.push(action("retry", "重新连接"))
            }
            for (i, e) in matches.iter().skip(self.page * PAGE).take(PAGE) {
                p.push(
                    action(&format!("entry.{i}"), &e.name)
                        .glyph(if e.directory { "folder" } else { "file" })
                        .value(if e.directory {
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
            if matches.len() > (self.page + 1) * PAGE {
                p.push(action("next", "下一页"))
            }
            if p.fields.is_empty() && self.pending.is_none() {
                p.push(action("retry", "目录为空，重新读取"))
            }
            p
        } else {
            let mut p = Page::new("connections", "网络存储").style(Style::Browser);
            for item in self.items() {
                let info = &item.info;
                let ep = &info.endpoint;
                let NetworkProtocol::Smb { share, .. } = &ep.protocol;
                let state = if item.busy {
                    "使用中"
                } else if item.connected {
                    "已连接"
                } else {
                    "按需连接"
                };
                let pin = if info.pinned { "已固定 · " } else { "" };
                p.push(
                    action(&format!("net.{}", info.key), &info.label)
                        .glyph("folder")
                        .value(format!("{pin}{state}"))
                        .note(format!(
                            "SMB  ·  {}:{}/{}  ·  {}",
                            ep.host,
                            ep.port,
                            share,
                            identity(ep)
                        )),
                );
            }
            p.push(action(
                "new",
                if picker {
                    "在文件管理中添加"
                } else {
                    "添加连接"
                },
            ));
            p
        };
        if self.pending.is_some() {
            page.note = "连接中…".into()
        }
        page.error = self.error.clone();
        if self.panel.page.id == page.id {
            self.panel.replace(page)
        } else {
            self.panel = Panel::new(page)
        }
    }
    fn query(&mut self, c: &mut Context, query: NetworkQuery, password: Option<String>) {
        self.cancel(c);
        let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
        self.error.clear();
        self.pending = Some((serial, query.clone()));
        send(
            c,
            NetworkCommand::Query {
                serial,
                query,
                password,
            },
        );
    }
    fn list(&mut self, c: &mut Context, path: RemotePath, picker: bool) {
        if self.path.as_ref() != Some(&path) {
            self.filter.clear();
            self.page = 0;
            self.entries.clear();
            self.snapshot = 0;
            self.panel = Panel::default();
        }
        self.path = Some(path.clone());
        self.query(c, NetworkQuery::List(path), None);
        self.rebuild(picker)
    }
    fn challenge(&mut self, c: &mut Context, query: NetworkQuery) {
        self.challenge = Some(query);
        c.edit("net-password", "连接密码", "", 255, true);
    }
    fn probe(&mut self, c: &mut Context, ep: Endpoint, shares: bool) {
        let user = !ep.user.is_empty();
        let query = NetworkQuery::Probe {
            endpoint: ep,
            shares,
        };
        if user {
            self.challenge(c, query)
        } else {
            self.query(c, query, None)
        }
    }
    fn edit(&mut self, c: &mut Context, info: ConnectionInfo, copy: bool) {
        self.reset(c);
        self.active = true;
        self.edit = Some(Editor::new(info, copy));
        self.rebuild(false);
    }
    fn manage(&mut self, c: &mut Context, id: &str) {
        let Some(item) = self.find(id) else { return };
        let info = &item.info;
        let mut page = menu(&info.label);
        let ep = &info.endpoint;
        let NetworkProtocol::Smb { share, .. } = &ep.protocol;
        page.note = format!(
            "SMB  ·  {} / {} / {}  ·  {}",
            ep.host,
            share,
            ep.base.join("/"),
            identity(ep)
        );
        page.push(action("open", "打开"));
        page.push(action("test", "测试连接"));
        page.push(action("edit", "编辑"));
        page.push(action(
            "toggle",
            if info.pinned {
                "取消固定"
            } else {
                "固定到位置"
            },
        ));
        page.push(action("duplicate", "复制为新连接"));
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
    fn select(&mut self, c: &mut Context) {
        let Some(source) = self.chosen() else { return };
        if source.directory
            || !source
                .location
                .parts
                .last()
                .is_some_and(|n| n.to_ascii_lowercase().ends_with(".exe"))
        {
            send(
                c,
                NetworkCommand::Select {
                    snapshot: self.snapshot,
                    source,
                },
            );
            return;
        }
        let mut page =
            menu("选择导入范围").note("只选 EXE 不会复制游戏资源。请选择游戏所在的文件夹。");
        self.scope.clear();
        let mut parent = source.location.clone();
        for _ in 0..4 {
            parent.parts.pop();
            let Some(name) = parent.parts.last() else {
                break;
            };
            page.push(
                action(&format!("scope.{}", self.scope.len()), name).note(parent.parts.join("/")),
            );
            self.scope.push(RemoteSource {
                location: parent.clone(),
                directory: true,
            });
        }
        page.push(action(&format!("scope.{}", self.scope.len()), "仅此 EXE"));
        self.scope.push(source);
        c.show(page);
    }
    fn directory_menu(&self, c: &mut Context, picker: bool) {
        let mut p = menu(&self.name());
        if self.chosen().is_some() {
            p.push(action(
                "pick",
                if picker {
                    "选择"
                } else {
                    "发送到导入器"
                },
            ))
        }
        p.push(action("search", "搜索当前目录"));
        p.push(action("retry", "刷新"));
        if !picker {
            p.push(action("close", "关闭标签页"))
        }
        c.show(p)
    }
    pub fn receive(&mut self, c: &mut Context, event: &NetworkEvent, picker: bool, visible: bool) {
        match event {
            NetworkEvent::Catalog(items) => {
                if self.catalog.as_ref() == Some(items) {
                    return;
                }
                self.catalog = Some(items.clone());
                if !self.active {
                    return;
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
            }
            NetworkEvent::Add if visible => {
                self.from_import = true;
                self.edit(c, ConnectionInfo::default(), false)
            }
            NetworkEvent::Saved(id) if visible => {
                self.from_import = false;
                self.reset(c);
                self.active = true;
                self.rebuild(picker);
                self.panel.locate(&format!("net.{id}"));
                c.message("已保存连接");
            }
            NetworkEvent::AddFinished(Some(id)) if picker => {
                self.open(c, "net", true, false);
                self.panel.locate(&format!("net.{id}"));
            }
            NetworkEvent::Error(text) if visible => {
                self.error = text.clone();
                c.message(text)
            }
            NetworkEvent::Result { serial, result }
                if self.pending.as_ref().is_some_and(|(id, _)| id == serial) =>
            {
                let (_, query) = self.pending.take().unwrap();
                match result {
                    Err(NetworkError::Password) if visible && c.active => self.challenge(c, query),
                    Err(error) => {
                        self.error = error.message().into();
                        if matches!(query, NetworkQuery::Probe { shares: true, .. }) {
                            self.error += "，可直接填写共享名"
                        }
                    }
                    Ok(list) => match query {
                        NetworkQuery::List(p) if self.path.as_ref() == Some(&p) => {
                            let previous =
                                self.chosen().and_then(|s| s.location.parts.last().cloned());
                            self.snapshot = *serial;
                            self.entries = list.clone();
                            let count = self
                                .entries
                                .iter()
                                .filter(|e| {
                                    self.filter.is_empty()
                                        || e.name
                                            .to_lowercase()
                                            .contains(&self.filter.to_lowercase())
                                })
                                .count();
                            self.page = self.page.min(count.saturating_sub(1) / PAGE);
                            self.error.clear();
                            self.rebuild(picker);
                            if let Some(focus) = self.restore.take().or(previous) {
                                if let Some(i) =
                                    self.entries.iter().position(|entry| entry.name == focus)
                                {
                                    self.panel.locate(&format!("entry.{i}"));
                                }
                            }
                            if self.panel.field().is_none() {
                                self.panel.index = 0
                            }
                        }
                        NetworkQuery::Probe { shares: true, .. } if visible => {
                            self.shares = list.clone();
                            if list.is_empty() {
                                self.error = "没有可列举的共享，可直接填写共享名".into()
                            } else {
                                c.show(
                                    menu("可用共享").fields(
                                        list.iter()
                                            .enumerate()
                                            .map(|(i, s)| action(&format!("share.{i}"), &s.name)),
                                    ),
                                )
                            }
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
        if let Some(i) = k
            .strip_prefix("scope.")
            .and_then(|n| n.parse::<usize>().ok())
        {
            if let Some(s) = self.scope.get(i) {
                send(
                    c,
                    NetworkCommand::Select {
                        snapshot: self.snapshot,
                        source: s.clone(),
                    },
                )
            }
            self.scope.clear();
            return;
        }
        match k {
            "net-password" => {
                if let Some(query) = self.challenge.take() {
                    self.query(c, query, Some(v.into()))
                }
            }
            "net-search" => {
                self.page = 0;
                self.filter = v.into();
                self.panel = Panel::default();
            }
            "new-smb" => self.edit(c, ConnectionInfo::default(), false),
            "pick" => self.select(c),
            "search" => c.edit("net-search", "搜索当前目录", &self.filter, 180, false),
            "retry" => {
                if let Some(p) = self.path.clone() {
                    self.list(c, p, picker)
                }
            }
            _ if self.edit.is_some() => {
                let edit = self.edit.as_mut().unwrap();
                let result = if let Some(i) = k
                    .strip_prefix("share.")
                    .and_then(|n| n.parse::<usize>().ok())
                {
                    if let Some(item) = self.shares.get(i) {
                        edit.apply("share", &item.name)
                    } else {
                        return;
                    }
                } else {
                    edit.apply(k, v)
                };
                self.error = result.err().unwrap_or_default().into();
            }
            _ => {
                let Some(mut info) = self.menu.clone() else {
                    return;
                };
                match k {
                    "open" => self.list(c, info.root(), picker),
                    "test" => self.probe(c, info.endpoint, false),
                    "edit" | "duplicate" => self.edit(c, info, k == "duplicate"),
                    "toggle" => {
                        info.pinned = !info.pinned;
                        send(c, NetworkCommand::Save(info));
                    }
                    "disconnect" => send(c, NetworkCommand::Disconnect(info.root())),
                    "remove" => {
                        let page = Page::new("forget", "移除此连接？")
                            .style(Style::Confirm)
                            .note("关联标签将返回位置，未下载的任务需要重选。远端文件和已下载数据会保留。");
                        c.show(page.fields([
                            Field::new("cancel", "取消").cancel(),
                            Field::new("forget", "移除").confirm(Emphasis::Danger),
                        ]));
                    }
                    "forget" => send(c, NetworkCommand::Remove(info.root())),
                    _ => {}
                }
            }
        }
    }
    fn editor_action(&mut self, c: &mut Context, nav: Nav, key: &str) {
        let edit = self.edit.as_ref().unwrap();
        if matches!(nav, Nav::X | Nav::Y) || key == "shares" {
            let shares = key == "shares" && nav == Nav::A;
            match edit.value(shares) {
                Err(message) => self.error = message.into(),
                Ok(info) if nav == Nav::Y => send(
                    c,
                    if self.from_import {
                        NetworkCommand::SaveForImport(info)
                    } else {
                        NetworkCommand::Save(info)
                    },
                ),
                Ok(info) => self.probe(c, info.endpoint, shares),
            }
            return;
        }
        let Some(field) = self.panel.field() else {
            return;
        };
        match key {
            "account" | "remember" => {
                let values = if key == "account" {
                    ["访客", "账号"]
                } else {
                    ["每次连接询问", "仅本次会话"]
                };
                c.show(
                    menu(&field.label).fields(
                        values
                            .iter()
                            .enumerate()
                            .map(|(i, v)| action(&format!("opt.{key}.{i}"), v)),
                    ),
                );
            }
            "pin" | "advanced" => self.change(c, key, "", false),
            _ => c.edit(
                key,
                &field.label,
                &field.value,
                if key == "port" { 5 } else { 512 },
                false,
            ),
        }
    }
    fn back(&mut self, c: &mut Context, picker: bool) {
        if self.pending.is_some() {
            self.cancel(c);
            if self.path.is_some() && self.entries.is_empty() {
                self.reset(c);
            } else {
                self.error = "已取消".into();
            }
            return;
        }
        if self.edit.is_some() {
            self.close(c);
            self.reset(c);
        } else if !self.filter.is_empty() {
            self.filter.clear();
            self.page = 0
        } else if let Some(mut path) = self.path.clone() {
            if path.parts.pop().is_some() {
                self.list(c, path, picker);
                if let Some((page, filter, index)) = self.checkpoints.pop() {
                    self.page = page;
                    self.filter = filter;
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
                if let Some((k, v)) = key.strip_prefix("opt.").and_then(|s| s.split_once('.')) {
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
            _ if self.pending.is_some() => return,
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
            Nav::A if key == "new" => {
                if picker {
                    send(c, NetworkCommand::Add)
                } else {
                    c.show(menu("选择协议").fields([action("new-smb", "SMB  ·  Windows 文件共享")]))
                }
            }
            Nav::A | Nav::Y if key.starts_with("net.") => {
                let id = &key[4..];
                if nav == Nav::Y && !picker {
                    self.manage(c, id)
                } else if let Some(item) = self.find(id) {
                    self.list(c, item.info.root(), picker)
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
                        self.list(c, source.location, picker);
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
                action("new-smb", "添加 SMB 连接"),
                action("close", "关闭标签页"),
            ])),
            _ => return,
        }
        self.rebuild(picker)
    }
    pub fn editing(&self) -> bool {
        self.edit.is_some()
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
        let NetworkProtocol::Smb { share, .. } = &ep.protocol;
        let mut detail = Page::new("connection-detail", &info.label);
        let row =
            |key: &str, title: &str, value: &str| Field::new(key, title).value(value).readonly();
        detail.push(row("type", "协议", "SMB"));
        detail.push(row("server", "服务器", &format!("{}:{}", ep.host, ep.port)));
        let path = std::iter::once(share.as_str())
            .chain(ep.base.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join("/");
        detail.push(row("path", "共享 / 目录", &path));
        detail.push(row("identity", "身份", identity(ep)));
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
            hints(
                &c.w,
                &[(Nav::B, "取消"), (Nav::X, "测试"), (Nav::Y, "保存")],
            )
        } else if picker {
            hints(
                &c.w,
                &[(Nav::B, "返回"), (Nav::X, "菜单"), (Nav::Y, "选择")],
            )
        } else {
            hints(
                &c.w,
                &[(Nav::B, "返回"), (Nav::X, "新建标签"), (Nav::Y, "菜单")],
            )
        }
    }
}
