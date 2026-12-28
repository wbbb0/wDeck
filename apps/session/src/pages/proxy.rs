//! Settings owns the draft. Only a confirmed change reaches the serialized I/O lane.
use super::*;
use wdeck_proxy::{integration, Endpoint, Scope, Settings};

const LEGACY_ARMADA_REFERENCE: &str = "此代理仍用于 Armada 更新，请先在 Armada 的代理页面解除分配";

const ASSIGNMENTS: [(Scope, &str, &str); 4] = [
    (Scope::Wdeck, "proxy.wdeck", "wDeck 代理"),
    (Scope::System, "proxy.system", "系统应用代理"),
    (Scope::Steam, "proxy.steam", "Steam 客户端代理"),
    (Scope::Armada, "proxy.armada", "Armada 更新代理"),
];

pub(crate) struct Change {
    original: Settings,
    next: Settings,
    approval: Option<integration::Plan>,
}

pub(crate) enum Request {
    Load,
    Save(Box<Change>),
}

pub(crate) enum Reply {
    Loaded(Settings),
    Saved(Settings),
    Confirm(Box<Change>),
    Error(&'static str),
}

impl Request {
    pub(crate) fn run(self) -> Reply {
        let Self::Save(mut change) = self else {
            return match Settings::load() {
                Ok(value) => Reply::Loaded(value),
                Err(_) => Reply::Error("无法读取代理配置，请检查 proxy.json"),
            };
        };
        let hooks = integration::external_hooks_supported();
        if !hooks
            && (change.approval.is_some()
                || change.original.selected(Scope::Armada) != change.next.selected(Scope::Armada))
        {
            return Reply::Error("当前平台不使用 Armada 更新代理或外部启动设置");
        }
        let result = (|| {
            if hooks && change.approval.is_none() && change.next.managed(Scope::System) {
                let plan = integration::inspect(&change.next)?;
                if !plan.conflicts().is_empty() {
                    change.approval = Some(plan);
                    return Ok(Reply::Confirm(change));
                }
            }
            change
                .next
                .save_checked(&change.original, change.approval.as_ref())?;
            Ok(Reply::Saved(change.next))
        })();
        result.unwrap_or_else(|error: std::io::Error| {
            let message = if error.kind() == std::io::ErrorKind::AlreadyExists {
                "代理设置已被修改，请重新打开后重试"
            } else {
                integration::message(&error).unwrap_or("代理设置保存失败，请重新打开后重试")
            };
            Reply::Error(message)
        })
    }
}

#[derive(Debug, Eq, PartialEq)]
enum Completion {
    Stale,
    Current,
    Released(Option<&'static str>),
}

#[derive(Default)]
pub(super) struct State {
    settings: Option<Settings>,
    panel: Panel,
    pending: Option<u64>,
    released: bool,
    approval: Option<Box<Change>>,
    error: String,
    cursor: String,
}

#[derive(Default, PartialEq, Debug)]
enum Panel {
    #[default]
    Overview,
    Profiles,
    Bypass,
    Editor(Draft),
    Delete(Draft),
}

#[derive(PartialEq, Debug)]
enum Draft {
    Profile {
        id: Option<String>,
        name: String,
        url: String,
    },
    Bypass {
        old: Option<String>,
        value: String,
    },
}

impl Draft {
    fn parent(&self) -> Panel {
        match self {
            Self::Profile { .. } => Panel::Profiles,
            Self::Bypass { .. } => Panel::Bypass,
        }
    }

    fn key(&self, settings: Option<&Settings>) -> Option<String> {
        match self {
            Self::Profile { id, .. } => id.as_ref().map(|id| format!("profile.{id}")),
            Self::Bypass { old, .. } => settings?
                .bypass()
                .iter()
                .position(|v| Some(v) == old.as_ref())
                .map(|i| format!("rule.{i}")),
        }
    }

    fn page(&self, settings: &Settings) -> Page {
        let mut page = match self {
            Self::Profile { id, name, url } => {
                let mut page = Page::new(
                    "proxy.profile",
                    if id.is_some() {
                        "编辑代理"
                    } else {
                        "添加代理"
                    },
                )
                .fields([
                    Field::new("name", "名称")
                        .value(name)
                        .keep_edit()
                        .edit(wdeck_proxy::MAX_NAME_CHARS),
                    Field::new("url", "代理 URL")
                        .value(url)
                        .note("http://主机:端口")
                        .keep_edit()
                        .edit(Endpoint::MAX_LENGTH),
                ]);
                if let Some(id) = id {
                    let hooks = integration::external_hooks_supported();
                    let users = assignments(hooks)
                        .filter(|(scope, _, _)| settings.selected(*scope) == Some(id.as_str()))
                        .map(|(_, _, label)| label)
                        .collect::<Vec<_>>()
                        .join("、");
                    let mut delete = delete_action();
                    if !hooks && settings.selected(Scope::Armada) == Some(id.as_str()) {
                        delete = delete.unavailable(LEGACY_ARMADA_REFERENCE);
                    } else if !users.is_empty() {
                        delete = delete.unavailable(format!("请先解除分配 · {users}"));
                    }
                    page.push(delete);
                }
                page
            }
            Self::Bypass { old, value } => {
                let mut page = Page::new(
                    "proxy.exception",
                    if old.is_some() {
                        "编辑绕过规则"
                    } else {
                        "添加绕过规则"
                    },
                )
                .fields([Field::new("address", "域名、IP 或网段")
                    .value(value)
                    .keep_edit()
                    .edit(wdeck_proxy::MAX_BYPASS_CHARS)]);
                if old.is_some() {
                    page.push(delete_action());
                }
                page
            }
        };
        page.push(Field::new("save", "保存").confirm(Emphasis::Primary));
        page
    }

    fn apply(&self, settings: &mut Settings, remove: bool) -> std::io::Result<()> {
        match self {
            Self::Profile { id: Some(id), .. } if remove => settings.remove_profile(id)?,
            Self::Bypass { old: Some(old), .. } if remove => settings.remove_bypass(old)?,
            _ if remove => return Err(std::io::Error::other("该条目已不存在")),
            Self::Profile { id, name, url } => {
                settings.put_profile(id.as_deref(), name, url)?;
            }
            Self::Bypass { old, value } => {
                settings.put_bypass(old.as_deref(), value)?;
            }
        }
        Ok(())
    }
}

fn delete_action() -> Field {
    Field::new("delete", "删除").action().danger()
}

fn assignments(hooks: bool) -> impl Iterator<Item = (Scope, &'static str, &'static str)> {
    ASSIGNMENTS
        .into_iter()
        .filter(move |(scope, _, _)| hooks || *scope != Scope::Armada)
        .map(move |(scope, key, label)| {
            let label = if !hooks && scope == Scope::System {
                "wDeck 启动的应用代理"
            } else {
                label
            };
            (scope, key, label)
        })
}

fn overview(settings: &Settings) -> Page {
    let mut page = Page::new("proxy", "网络代理");
    page.push(
        Field::new("profiles", "代理配置").value(format!("{} 项", settings.profiles().len())),
    );
    let hooks = integration::external_hooks_supported();
    for (scope, key, title) in assignments(hooks) {
        let selected = settings.selected(scope);
        let index = settings
            .profiles()
            .iter()
            .position(|p| Some(p.id.as_str()) == selected)
            .map_or(0, |i| i + 1);
        let choices = std::iter::once("不启用代理").chain(
            settings
                .profiles()
                .iter()
                .map(|profile| profile.name.as_str()),
        );
        let field = Field::new(key, title).choice(choices, index);
        page.push(match scope {
            Scope::Armada if selected.is_some() && index == 0 => {
                field.note("配置已失效，更新已暂停，请重新选择")
            }
            Scope::Armada => field.note("从 wDeck 检查和下载系统更新"),
            Scope::Wdeck => field
                .section("分配代理")
                .note("游戏资料、wDeck 更新与运行器下载"),
            Scope::System if !hooks && !settings.managed(scope) => {
                field.note("仅适用于从 wDeck 启动的应用 · 当前沿用会话设置")
            }
            Scope::System if !hooks => field.note("仅对从 wDeck 启动的应用生效"),
            Scope::Steam if !hooks => field.note("仅用于从 wDeck 启动的客户端 · 重启 Steam 后生效"),
            Scope::System if !settings.managed(scope) => {
                field.note("尚未接管 · 当前沿用用户会话设置")
            }
            Scope::Steam if !settings.managed(scope) => {
                field.note("当前仅用于从 wDeck 启动的客户端")
            }
            Scope::System => field.note("重新登录后对当前用户生效"),
            Scope::Steam => field.note("客户端更新、登录与商店 · 重启 Steam 后生效"),
        });
    }
    page
}

fn list(settings: &Settings, bypass: bool) -> Page {
    let mut page = if bypass {
        let mut p = Page::new("proxy.bypass", "绕过代理");
        for (i, entry) in settings.bypass().iter().enumerate() {
            p.push(Field::new(format!("rule.{i}"), entry));
        }
        if settings.bypass().is_empty() {
            p.push(Field::new("empty", "暂无绕过规则").readonly());
        }
        p
    } else {
        let mut p = Page::new("proxy.profiles", "代理配置");
        p.push(Field::new("bypass", "绕过代理").value(format!("{} 项", settings.bypass().len())));
        for (index, profile) in settings.profiles().iter().enumerate() {
            let mut field = Field::new(format!("profile.{}", profile.id), &profile.name)
                .note(profile.endpoint.url());
            if index == 0 {
                field = field.section("代理");
            }
            p.push(field);
        }
        p
    };
    page.push(Field::new("add", "添加").confirm(Emphasis::Primary));
    page.editable_list(false)
}

fn confirm(id: &str, title: &str, note: &str, label: &str) -> Page {
    Page::new(id, title)
        .style(Style::Confirm)
        .note(note)
        .fields([
            Field::new("cancel", "取消").cancel(),
            Field::new("yes", label).confirm(Emphasis::Danger),
        ])
}

impl State {
    /// The serialized worker still owns a submitted change. A new instance
    /// waits for its settlement without inheriting the old editor or consent.
    pub(super) fn release(&mut self) {
        *self = Self {
            pending: self.pending,
            released: self.pending.is_some(),
            ..Self::default()
        };
    }

    pub(super) fn has_draft(&self) -> bool {
        !self.idle()
            || self.approval.is_some()
            || matches!(self.panel, Panel::Editor(_) | Panel::Delete(_))
    }

    pub(super) fn exclusive(&self) -> bool {
        self.approval.is_some() || matches!(self.panel, Panel::Delete(_))
    }

    pub(super) fn needs_load(&self) -> bool {
        self.idle() && self.settings.is_none()
    }

    pub(super) fn idle(&self) -> bool {
        self.pending.is_none()
    }

    pub(super) fn page(&self) -> Page {
        let Some(settings) = &self.settings else {
            let mut page = Page::new("proxy", "网络代理");
            if self.pending.is_some() {
                return page.waiting("正在读取代理配置");
            }
            page.error.clone_from(&self.error);
            page.push(Field::new("reload", "重新读取").action());
            return page;
        };
        let approval = if integration::external_hooks_supported() {
            self.approval.as_ref().and_then(|c| c.approval.as_ref())
        } else {
            None
        };
        let mut page = if let Some(plan) = approval {
            confirm(
                "proxy.takeover",
                "接管已有代理设置？",
                &plan.conflicts().join("、"),
                "接管并保存",
            )
        } else {
            match &self.panel {
                Panel::Overview => overview(settings),
                Panel::Profiles | Panel::Bypass => list(settings, self.panel == Panel::Bypass),
                Panel::Editor(draft) => draft.page(settings),
                Panel::Delete(draft) => {
                    let target = match draft {
                        Draft::Profile { id, .. } => settings
                            .profiles()
                            .iter()
                            .find(|p| Some(&p.id) == id.as_ref())
                            .map(|p| p.name.as_str()),
                        Draft::Bypass { old, .. } => old.as_deref(),
                    };
                    confirm(
                        "proxy.delete",
                        "删除这条配置？",
                        target.unwrap_or_default(),
                        "删除",
                    )
                }
            }
        };
        if page.field(&self.cursor).is_some() {
            page.cursor.clone_from(&self.cursor);
        }
        if self.pending.is_some() {
            return page.waiting("正在核对代理设置");
        }
        page.error.clone_from(&self.error);
        page
    }

    pub(super) fn back(&mut self) -> bool {
        if self.pending.is_some() {
            return false;
        }
        self.error.clear();
        if self.approval.take().is_some() {
            if matches!(self.panel, Panel::Delete(_)) {
                return self.back();
            }
            return true;
        }
        self.cursor = match &self.panel {
            Panel::Editor(draft) => draft.key(self.settings.as_ref()).unwrap_or_default(),
            Panel::Profiles => "profiles".into(),
            Panel::Bypass => "bypass".into(),
            Panel::Delete(_) => "delete".into(),
            Panel::Overview => String::new(),
        };
        self.panel = match std::mem::take(&mut self.panel) {
            Panel::Overview => return false,
            Panel::Profiles => Panel::Overview,
            Panel::Bypass => Panel::Profiles,
            Panel::Editor(draft) => draft.parent(),
            Panel::Delete(draft) => Panel::Editor(draft),
        };
        true
    }
    fn act(&mut self, key: &str, value: &str) -> std::io::Result<Option<Request>> {
        if self.pending.is_some() {
            return Ok(None);
        }
        self.error.clear();
        self.cursor.clear();
        if key == "cancel" {
            self.back();
            return Ok(None);
        }
        if self.approval.is_some() {
            if !integration::external_hooks_supported() {
                self.approval = None;
                return Ok(None);
            }
            return Ok(if key == "yes" {
                self.approval.take().map(Request::Save)
            } else {
                None
            });
        }
        let Some(settings) = &self.settings else {
            return Ok((key == "reload").then_some(Request::Load));
        };
        let save = |next: Settings| {
            Some(Request::Save(Box::new(Change {
                original: settings.clone(),
                next,
                approval: None,
            })))
        };
        match (&mut self.panel, key) {
            (Panel::Overview, "profiles") => self.panel = Panel::Profiles,
            (Panel::Overview, _) => {
                let Some((scope, _, _)) = assignments(integration::external_hooks_supported())
                    .find(|(_, k, _)| key == *k)
                else {
                    return Ok(None);
                };
                let Some(index) = value.parse::<usize>().ok() else {
                    return Ok(None);
                };
                let id = match index {
                    0 => None,
                    i => {
                        let Some(profile) = settings.profiles().get(i - 1) else {
                            return Ok(None);
                        };
                        Some(profile.id.as_str())
                    }
                };
                if scope == Scope::Armada && settings.selected(scope) == id {
                    return Ok(None);
                }
                let mut next = settings.clone();
                next.assign(scope, id)?;
                return Ok(save(next));
            }
            (Panel::Profiles, "bypass") => self.panel = Panel::Bypass,
            (Panel::Profiles, "add") => {
                self.panel = Panel::Editor(Draft::Profile {
                    id: None,
                    name: String::new(),
                    url: String::new(),
                })
            }
            (Panel::Bypass, "add") => {
                self.panel = Panel::Editor(Draft::Bypass {
                    old: None,
                    value: String::new(),
                })
            }
            (Panel::Profiles, _) => {
                if let Some(profile) = settings
                    .profiles()
                    .iter()
                    .find(|p| Some(p.id.as_str()) == key.strip_prefix("profile."))
                {
                    self.panel = Panel::Editor(Draft::Profile {
                        id: Some(profile.id.clone()),
                        name: profile.name.clone(),
                        url: profile.endpoint.url().to_owned(),
                    });
                }
            }
            (Panel::Bypass, _) => {
                if let Some(old) = key
                    .strip_prefix("rule.")
                    .and_then(|i| i.parse::<usize>().ok())
                    .and_then(|i| settings.bypass().get(i))
                {
                    self.panel = Panel::Editor(Draft::Bypass {
                        old: Some(old.clone()),
                        value: old.clone(),
                    });
                }
            }
            (Panel::Editor(Draft::Profile { name, .. }), "name") => value.clone_into(name),
            (Panel::Editor(Draft::Profile { url, .. }), "url") => {
                if value.contains('@') {
                    return Err(std::io::Error::other("不支持包含凭据的代理地址"));
                }
                value.clone_into(url);
            }
            (Panel::Editor(Draft::Bypass { value: entry, .. }), "address") => {
                value.clone_into(entry)
            }
            (Panel::Editor(_), "delete") => {
                if let Panel::Editor(draft) = std::mem::take(&mut self.panel) {
                    self.panel = Panel::Delete(draft);
                }
            }
            (Panel::Editor(draft), "save") | (Panel::Delete(draft), "yes") => {
                let mut next = settings.clone();
                draft.apply(&mut next, key == "yes")?;
                return Ok(save(next));
            }
            _ => {}
        }
        Ok(None)
    }

    fn complete(&mut self, ticket: u64, reply: Reply) -> Completion {
        if self.pending != Some(ticket) {
            return Completion::Stale;
        }
        self.pending = None;
        if std::mem::take(&mut self.released) {
            return Completion::Released(match reply {
                Reply::Error(message) => Some(message),
                Reply::Confirm(_) => Some("未接管已有代理设置，请重新打开网络代理并确认"),
                Reply::Loaded(_) | Reply::Saved(_) => None,
            });
        }
        match reply {
            Reply::Loaded(value) => self.settings = Some(value),
            Reply::Saved(value) => {
                if let Panel::Editor(draft) = &self.panel {
                    self.cursor = match draft {
                        Draft::Profile { url, .. } => url
                            .parse::<Endpoint>()
                            .ok()
                            .and_then(|e| value.profiles().iter().find(|p| p.endpoint == e))
                            .map(|p| format!("profile.{}", p.id)),
                        Draft::Bypass { .. } => draft.key(self.settings.as_ref()).or_else(|| {
                            value
                                .bypass()
                                .len()
                                .checked_sub(1)
                                .map(|i| format!("rule.{i}"))
                        }),
                    }
                    .unwrap_or_default();
                }
                self.settings = Some(value);
                if let Panel::Editor(draft) | Panel::Delete(draft) = &self.panel {
                    self.panel = draft.parent();
                }
            }
            Reply::Confirm(change) if integration::external_hooks_supported() => {
                self.approval = Some(change);
            }
            Reply::Confirm(_) => self.error = "当前平台不使用外部代理启动设置".into(),
            Reply::Error(message) => {
                if matches!(self.panel, Panel::Delete(_)) {
                    self.back();
                }
                self.error = message.into();
            }
        }
        Completion::Current
    }
}

impl Core {
    pub(super) fn proxy_request(&mut self, request: Request) {
        let ticket = self.pages.next();
        if self.workers.queue(Work::Proxy(ticket, request)) {
            self.pages.proxy.pending = Some(ticket);
        } else {
            self.pages.proxy.error = "任务队列繁忙，请稍后重试".into();
        }
    }

    pub(super) fn proxy_field(&mut self, role: Role, key: &str, value: &str) -> Result<()> {
        if !self.pages.settings_current(role, &View::Proxy) {
            return Ok(());
        }
        match self.pages.proxy.act(key, value) {
            Ok(Some(request)) => self.proxy_request(request),
            Ok(None) => {}
            Err(reason) => self.pages.proxy.error = reason.to_string(),
        }
        self.render_page(role)
    }

    pub(crate) fn proxy_complete(&mut self, ticket: u64, reply: Reply) -> Result<()> {
        // A temporarily covered editor still owns its reply. Leaving settings
        // entirely forfeits any request for approval but never masks a failed write.
        if self.pages.proxy.pending != Some(ticket) {
            return Ok(());
        }
        if let Reply::Saved(after) = &reply {
            let before = self.pages.proxy.settings.as_ref();
            let changed =
                |scope| before.and_then(|s| s.route(scope).ok()) != after.route(scope).ok();
            self.updater.invalidate(
                self.updater.armada_supported() && changed(Scope::Armada),
                changed(Scope::Steam),
            );
        }
        match self.pages.proxy.complete(ticket, reply) {
            Completion::Stale => return Ok(()),
            Completion::Released(message) => {
                if let Some(message) = message {
                    self.inform(message);
                }
                if self.pages.view(SETTINGS) == Some(View::Proxy) {
                    self.proxy_request(Request::Load);
                    self.render_page(SETTINGS)?;
                }
                return Ok(());
            }
            Completion::Current => {}
        }
        match self.pages.view(SETTINGS) {
            Some(View::Proxy) => self.render_page(SETTINGS)?,
            Some(_) if !self.pages.proxy.exclusive() => {
                if !self.pages.proxy.error.is_empty() {
                    self.inform(self.pages.proxy.error.clone());
                }
            }
            _ => {
                let state = std::mem::take(&mut self.pages.proxy);
                if state.approval.is_some() {
                    self.inform("未接管已有代理设置，请重新打开网络代理并确认");
                } else if state.settings.is_some() && !state.error.is_empty() {
                    self.inform(state.error);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
