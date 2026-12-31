//! A single Settings route owns the picker. Only an explicit directory
//! action can submit a network query, never page construction or replay.
use super::*;
use crate::save_settings::{self, destination, supported, Config, NAME_LIMIT};
use wdeck_remote::{DirectoryListing, LoginRevision};

#[cfg(test)]
mod tests;

const PAGE_SIZE: usize = 32;

#[derive(Default)]
pub(super) enum Picker {
    #[default]
    Closed,
    Connections,
    Loading {
        serial: u64,
        path: RemotePath,
    },
    Failed {
        path: RemotePath,
        error: NetworkError,
    },
    Browse(Directory),
    Review(Directory),
}

pub(super) struct Directory {
    path: RemotePath,
    login: LoginRevision,
    listed: Instant,
    folders: Vec<String>,
    page: usize,
}

impl Directory {
    fn current(&self) -> bool {
        self.login.current() && self.listed.elapsed() < wdeck_remote::BROWSE_IDLE
    }

    fn child(&self, key: &str) -> Option<RemotePath> {
        let index: usize = key.strip_prefix("folder.")?.parse().ok()?;
        if index / PAGE_SIZE != self.page {
            return None;
        }
        let mut path = self.path.clone();
        path.parts.push(self.folders.get(index)?.clone());
        Some(path)
    }

    fn page(&self, info: &ConnectionInfo) -> Page {
        let mut page =
            Page::new("save-sync.folder", "选择同步目录").note(location(info, &self.path));
        page.push(
            Field::new("choose", "使用当前目录")
                .action()
                .unavailable_if(!destination(info, &self.path), "请选择可用的共享目录"),
        );
        if !self.path.parts.is_empty() {
            page.push(Field::new("up", "上一级").glyph("folder"));
        }
        for (index, folder) in self
            .folders
            .iter()
            .enumerate()
            .skip(self.page * PAGE_SIZE)
            .take(PAGE_SIZE)
        {
            page.push(Field::new(format!("folder.{index}"), folder).glyph("folder"));
        }
        let count = self.folders.len().div_ceil(PAGE_SIZE);
        if count > 1 {
            page.fields
                .extend(Field::page_buttons("prev", "next", self.page, count));
        }
        page.push(Field::new("cancel", "返回连接").cancel());
        page
    }
}

impl Picker {
    fn complete(
        &mut self,
        serial: u64,
        result: wdeck_remote::Result<(DirectoryListing, LoginRevision)>,
    ) -> bool {
        let Self::Loading {
            serial: pending,
            path,
        } = self
        else {
            return false;
        };
        if *pending != serial {
            return false;
        }
        let path = std::mem::take(path);
        *self = match result {
            Ok((list, login)) => Self::Browse(Directory {
                path,
                login,
                listed: Instant::now(),
                page: 0,
                folders: list
                    .items
                    .into_iter()
                    .filter(|item| {
                        item.directory
                            && !item
                                .name
                                .trim_end_matches([' ', '.'])
                                .eq_ignore_ascii_case("wdeck-saves-v1")
                    })
                    .map(|item| item.name)
                    .collect(),
            }),
            Err(error) => Self::Failed { path, error },
        };
        true
    }
}

fn connection_key(info: &ConnectionInfo) -> String {
    format!("connection.{}.{}", info.key, info.revision)
}

// A scoped share and endpoint.base are already applied by the provider.
// Only a server-root SMB connection carries its share in RemotePath.parts.
fn location(info: &ConnectionInfo, path: &RemotePath) -> String {
    let endpoint = &info.endpoint;
    let mut address = format!("{} · {}:{}", info.label, endpoint.host, endpoint.port);
    if let NetworkProtocol::Smb { share, .. } = &endpoint.protocol {
        if !share.is_empty() {
            address.push('/');
            address.push_str(share);
        }
    }
    for part in endpoint.base.iter().chain(&path.parts) {
        address.push('/');
        address.push_str(part);
    }
    address
}

fn connections(items: &[ConnectionInfo]) -> Page {
    let mut page = Page::new("save-sync.connections", "选择连接");
    for info in items.iter().filter(|c| supported(c)) {
        page.push(
            Field::new(connection_key(info), &info.label)
                .value(info.endpoint.protocol.label())
                .note(location(info, &info.root()))
                .glyph("folder"),
        );
    }
    if page.fields.is_empty() {
        page.note = "请先在文件管理中添加 SMB 或 WebDAV 连接。".into();
    }
    page.push(Field::new("cancel", "返回").cancel());
    page
}

fn failure(path: &RemotePath, error: NetworkError, info: Option<&ConnectionInfo>) -> Page {
    let mut page = Page::new("save-sync.failed", "无法读取目录").note(error.message());
    if let Some(info) = info {
        if !info.endpoint.user.is_empty()
            && matches!(
                error,
                NetworkError::Password | NetworkError::Vault | NetworkError::Denied
            )
        {
            page.push(
                Field::new("password", "输入密码并连接")
                    .password()
                    .note("仅用于本次会话"),
            );
        }
        page.push(
            Field::new("retry", "重试")
                .action()
                .note(location(info, path)),
        );
    }
    page.push(Field::new("cancel", "返回连接").cancel());
    page
}

fn describe(path: &RemotePath, items: &[ConnectionInfo]) -> String {
    items
        .iter()
        .find(|info| destination(info, path))
        .map(|info| location(info, path))
        .unwrap_or_else(|| "连接已更改，请重新选择".into())
}

fn review(config: &Config, path: &RemotePath, items: &[ConnectionInfo]) -> Page {
    let mut page = Page::new("save-sync.review", "使用此同步目录？");
    if let Some(old) = &config.target {
        page.path("old", "原目录", describe(old, items).as_ref());
        page.note = "不会移动或删除原目录中的存档。".into();
    }
    page.path("new", "新目录", describe(path, items).as_ref());
    page.confirmation(
        Field::new("cancel", "取消"),
        Field::new("apply", "确认使用"),
        Emphasis::Warning,
    )
}

fn overview(
    config: &Config,
    items: &[ConnectionInfo],
    cached: impl FnOnce() -> (String, Vec<(uuid::Uuid, String)>),
) -> Page {
    let valid = config
        .target
        .as_ref()
        .is_some_and(|path| items.iter().any(|c| destination(c, path)));
    // Missing/revised connections still require a cold-launch decision.
    // Keep the user's toggle and old target until they explicitly change it.
    let enabled = valid && config.enabled;
    let (summary, devices) = if enabled {
        cached()
    } else {
        Default::default()
    };
    let reason = if valid {
        "请先开启存档同步"
    } else {
        "请先选择同步目录"
    };
    let mut page = Page::new("save-sync", "存档同步");
    page.push(
        Field::new("enabled", "存档同步")
            .toggle(config.enabled)
            .note("仅同步非 Steam 游戏。关闭后保留设置和存档。")
            .unavailable_if(!valid && !config.enabled, reason),
    );
    page.push(
        Field::new("target", "连接与目录").glyph("folder").note(
            config
                .target
                .as_ref()
                .map_or_else(|| "选择 SMB 或 WebDAV 目录".into(), |p| describe(p, items)),
        ),
    );
    page.row([
        Field::new("test", "测试连接")
            .action()
            .unavailable_if(!enabled, reason),
        Field::new("sync", "立即同步全部")
            .action()
            .unavailable_if(!enabled, reason),
    ]);
    if enabled && !summary.is_empty() {
        page.push(Field::new("status", "同步状态").readonly().note(summary));
    }
    page.push(
        Field::new("device-name", "设备名称")
            .section("设备关联")
            .value(&config.name)
            .edit(NAME_LIMIT)
            .keep_edit()
            .note("在其他设备上选择同一目录即可关联。"),
    );
    page.push(
        Field::new("local-id", "本机 ID")
            .readonly()
            .note(config.device.to_string()),
    );
    for (id, name) in devices {
        if id != config.device {
            page.push(
                Field::new(format!("peer.{id}"), name)
                    .readonly()
                    .note(id.to_string()),
            );
        }
    }
    page
}

impl Core {
    pub(super) fn save_settings_page(&self) -> Page {
        let items = self.network.connections();
        match &self.pages.save_picker {
            Picker::Closed => overview(&self.save_config, items, || {
                (self.sync_summary(), self.sync_devices())
            }),
            Picker::Connections => connections(items),
            Picker::Loading { .. } => Page::new("save-sync.loading", "正在读取目录")
                .fields([Field::new("cancel", "取消").cancel()]),
            Picker::Failed { path, error } => {
                failure(path, *error, self.network.available(path).ok())
            }
            Picker::Browse(dir) | Picker::Review(dir) => match self.network.available(&dir.path) {
                Ok(info) if dir.current() => {
                    if matches!(self.pages.save_picker, Picker::Review(_)) {
                        review(&self.save_config, &dir.path, items)
                    } else {
                        dir.page(info)
                    }
                }
                _ => failure(&dir.path, NetworkError::Changed, None),
            },
        }
    }

    pub(crate) fn refresh_save_settings(&mut self) -> Result<()> {
        if self.pages.settings_current(SETTINGS, &View::SaveSync)
            && matches!(self.pages.save_picker, Picker::Closed)
        {
            self.render_page(SETTINGS)?;
        }
        Ok(())
    }

    pub(crate) fn save_connections_changed(&mut self) {
        if self.pages.settings_current(SETTINGS, &View::SaveSync)
            && self.render_page(SETTINGS).is_err()
        {
            self.inform("请重新打开存档同步设置");
        }
    }

    fn browse_saves(&mut self, path: RemotePath, password: Option<String>) {
        self.pages.save_picker = match self.browse_save_directory(path.clone(), password) {
            Ok(serial) => Picker::Loading { serial, path },
            Err(error) => Picker::Failed { path, error },
        };
    }

    pub(crate) fn save_directory_result(
        &mut self,
        serial: u64,
        result: wdeck_remote::Result<(DirectoryListing, LoginRevision)>,
    ) {
        if self.pages.settings_current(SETTINGS, &View::SaveSync)
            && self.pages.save_picker.complete(serial, result)
            && self.render_page(SETTINGS).is_err()
        {
            self.inform("无法显示同步目录");
        }
    }

    pub(super) fn close_save_picker(&mut self) {
        if matches!(self.pages.save_picker, Picker::Loading { .. }) {
            self.network.forget_ui(SETTINGS);
        }
        self.pages.save_picker = Picker::Closed;
    }

    pub(super) fn save_picker_back(&mut self) -> bool {
        self.pages.save_picker = match std::mem::take(&mut self.pages.save_picker) {
            Picker::Closed => return false,
            Picker::Connections => Picker::Closed,
            Picker::Review(dir) => Picker::Browse(dir),
            Picker::Loading { .. } => {
                self.network.forget_ui(SETTINGS);
                Picker::Connections
            }
            Picker::Browse(_) | Picker::Failed { .. } => Picker::Connections,
        };
        true
    }

    fn can_sync_to(&self, target: &RemotePath) -> bool {
        self.network
            .available(target)
            .is_ok_and(|info| destination(info, target))
    }

    fn save_sync_config(&mut self, next: Config) -> Result<bool> {
        if next != self.save_config {
            if next.target != self.save_config.target
                && next
                    .target
                    .as_ref()
                    .is_some_and(|dir| !self.can_park_sync_exits(dir))
            {
                self.inform("请先切回原目录核对未记录的存档");
                return Ok(false);
            }
            if !next.store(&self.db)? {
                self.inform("暂时无法保存同步设置，请重试");
                return Ok(false);
            }
            self.save_config = next;
            if self.sync_config_changed().is_err() {
                self.inform("设置已保存，无法刷新同步状态");
            }
        }
        Ok(true)
    }

    pub(super) fn save_settings_field(&mut self, key: &str, value: String) -> Result<()> {
        if !self.pages.settings_current(SETTINGS, &View::SaveSync) {
            return Ok(());
        }
        match key {
            "enabled" | "test" | "sync" => {
                let valid = self
                    .save_config
                    .target
                    .as_ref()
                    .is_some_and(|path| self.can_sync_to(path));
                if key == "enabled" {
                    let enabled: bool = value.parse()?;
                    if !enabled || valid {
                        self.save_sync_config(Config {
                            enabled,
                            ..self.save_config.clone()
                        })?;
                    } else {
                        self.inform("请重新选择同步目录");
                    }
                } else if valid && self.save_config.enabled {
                    return self.sync_all(key == "test");
                } else {
                    self.inform("请检查连接和存档同步设置");
                }
            }
            "device-name" => {
                let name = value.trim();
                if save_settings::valid_name(name) {
                    self.save_sync_config(Config {
                        name: name.into(),
                        ..self.save_config.clone()
                    })?;
                } else {
                    self.inform("请输入设备名称");
                }
            }
            "target" => self.pages.save_picker = Picker::Connections,
            "cancel" => {
                self.save_picker_back();
            }
            "retry" | "password" => {
                if let Picker::Failed { path, .. } = &self.pages.save_picker {
                    self.browse_saves(path.clone(), (key == "password").then_some(value));
                }
            }
            _ => match &mut self.pages.save_picker {
                Picker::Connections => {
                    let path = self
                        .network
                        .connections()
                        .iter()
                        .find(|info| supported(info) && connection_key(info) == key)
                        .map(ConnectionInfo::root);
                    if let Some(path) = path {
                        self.browse_saves(path, None);
                    }
                }
                Picker::Browse(dir) | Picker::Review(dir) if !dir.current() => {
                    self.pages.save_picker = Picker::Connections;
                    self.inform("目录已过期，请重新选择");
                }
                Picker::Browse(dir) => match key {
                    "prev" => dir.page = dir.page.saturating_sub(1),
                    "next" if (dir.page + 1) * PAGE_SIZE < dir.folders.len() => dir.page += 1,
                    "up" if !dir.path.parts.is_empty() => {
                        let mut path = dir.path.clone();
                        path.parts.pop();
                        self.browse_saves(path, None);
                    }
                    "choose" => {
                        if self.save_config.target.as_ref() == Some(&dir.path) {
                            self.pages.save_picker = Picker::Closed;
                        } else if let Picker::Browse(dir) =
                            std::mem::take(&mut self.pages.save_picker)
                        {
                            self.pages.save_picker = Picker::Review(dir);
                        }
                    }
                    _ => {
                        if let Some(child) = dir.child(key) {
                            self.browse_saves(child, None);
                        }
                    }
                },
                Picker::Review(dir) if key == "apply" => {
                    let target = dir.path.clone();
                    if self.can_sync_to(&target) {
                        if self.save_sync_config(Config {
                            target: Some(target),
                            ..self.save_config.clone()
                        })? {
                            self.pages.save_picker = Picker::Closed;
                        }
                    } else {
                        self.inform("连接已更改，请重新选择");
                        self.pages.save_picker = Picker::Connections;
                    }
                }
                _ => {}
            },
        }
        self.render_page(SETTINGS)
    }
}
