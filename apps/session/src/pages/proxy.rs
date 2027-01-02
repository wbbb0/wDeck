//! Settings owns the draft. Only a confirmed change reaches the serialized I/O lane.
use super::*;
mod hosts;
mod migration;
mod networks;
use hosts::HostDraft;
use networks::{references, Epoch, Networks, Target};
use wdeck_proxy::{integration, Scope, Settings};
use wdeck_proxy::{
    network::{Kind, Network, Primary},
    NetworkKey,
};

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
    target: Option<Target>,
}

pub(crate) enum Request {
    Load,
    Wired,
    Batch(Option<String>),
    Identity,
    Refresh,
    Save(Box<Change>),
}

pub(crate) enum Reply {
    Loaded(Settings, Box<Networks>),
    Facts(Box<Networks>),
    Saved(Settings),
    Confirm(Box<Change>),
    Error(&'static str),
}

impl Request {
    pub(crate) fn run(self) -> Reply {
        let Self::Save(mut change) = self else {
            if let Self::Batch(cursor) = self {
                return Reply::Facts(Box::new(Networks::read(cursor.as_deref(), true)));
            }
            if matches!(self, Self::Identity) {
                return Reply::Facts(Box::new(Networks::read(None, false)));
            }
            return match Settings::load() {
                Ok(value) => {
                    let catalog = matches!(self, Self::Wired) || value.migration_pending();
                    Reply::Loaded(value, Box::new(Networks::read(None, catalog)))
                }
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
                let confirm =
                    !plan.conflicts().is_empty() || !change.original.managed(Scope::System);
                change.approval = Some(plan);
                if confirm {
                    return Ok(Reply::Confirm(change));
                }
            }
            change
                .next
                .save_checked_when(&change.original, change.approval.as_ref(), || {
                    change.target.as_ref().map_or(Ok(()), Target::check)
                })?;
            Ok(Reply::Saved(Settings::load()?))
        })();
        result.unwrap_or_else(|error: std::io::Error| {
            let message = if error.kind() == std::io::ErrorKind::AlreadyExists {
                "代理设置已被修改，请重新打开后重试"
            } else if error.kind() == std::io::ErrorKind::NotConnected {
                "网络已变化，请重新选择网络"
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
    identity_refresh: bool,
    released: bool,
    approval: Option<Box<Change>>,
    error: String,
    cursor: String,
    facts: Networks,
    epoch: Option<Epoch>,
    target: Option<Target>,
    origin: Origin,
    migration: Migration,
    replacement: Option<String>,
    refresh_due: bool,
    host_choices: Option<Vec<(String, String)>>,
    host_choice_offset: usize,
}

#[derive(Default, PartialEq, Debug)]
enum Origin {
    #[default]
    Overview,
    Wifi(String),
    Wired,
}

#[derive(Default)]
struct Migration {
    network: usize,
    profile: usize,
}

#[derive(Default, PartialEq, Debug)]
enum Panel {
    #[default]
    Overview,
    Profiles,
    Bypass,
    Wired,
    Migrate,
    Choose,
    Bindings,
    Unlink(NetworkKey),
    Replace(Draft),
    Editor(Draft),
    Delete(Draft),
}

#[derive(PartialEq, Debug)]
enum Draft {
    Profile {
        id: Option<String>,
        name: String,
        host: HostDraft,
    },
    Bypass {
        old: Option<String>,
        value: String,
    },
}

impl Draft {
    fn id(&self) -> Option<&str> {
        match self {
            Self::Profile { id, .. } => id.as_deref(),
            _ => None,
        }
    }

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

    fn page(&self, settings: &Settings, candidates: bool) -> Page {
        let mut page = match self {
            Self::Profile { id, name, host } => {
                let mut page = Page::new(
                    "proxy.profile",
                    if id.is_some() {
                        "编辑代理"
                    } else {
                        "添加代理"
                    },
                )
                .fields([Field::new("name", "名称")
                    .value(name)
                    .keep_edit()
                    .edit(wdeck_proxy::MAX_NAME_CHARS)]);
                host.fields(&mut page, candidates);
                if let Some(id) = id {
                    let hooks = integration::external_hooks_supported();
                    let mut delete = delete_action();
                    if !hooks && settings.selected(Scope::Armada) == Some(id.as_str()) {
                        delete = delete.unavailable(LEGACY_ARMADA_REFERENCE);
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
            Self::Profile { id, name, host } => {
                settings.put_target(id.as_deref(), name, host.target()?)?;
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

fn overview(settings: &Settings, facts: &Networks) -> Page {
    let mut page = Page::new("proxy", "网络代理");
    let current = match &facts.primary {
        Primary::Known(network) => networks::network_field(settings, network, "current"),
        Primary::Unknown => Field::new("current", "正在识别网络").readonly(),
        Primary::Offline => Field::new("current", "未连接").readonly(),
    };
    page.push(current.section("当前主网络"));
    page.push(
        Field::new("profiles", "代理清单")
            .child()
            .value(format!("{} 项", settings.profiles().len())),
    );
    page.push(Field::new("bindings", "关联网络").child().value(format!(
        "{} 项",
        settings.saved_bindings().len() + settings.temporary_bindings().count()
    )));
    let hooks = integration::external_hooks_supported();
    for (scope, key, title) in assignments(hooks) {
        let field = Field::new(key, title).toggle(settings.enabled(scope));
        page.push(match scope {
            Scope::Wdeck => field
                .section("跟随网络代理")
                .note("游戏资料、wDeck 更新与运行器下载"),
            Scope::System if !hooks && !settings.managed(scope) => {
                field.note("沿用会话设置，开启后仅适用于从 wDeck 启动的应用")
            }
            Scope::System if !hooks => field.note("仅适用于从 wDeck 启动的应用"),
            Scope::Steam if !hooks || !settings.managed(scope) => {
                field.note("仅用于从 wDeck 启动的客户端")
            }
            Scope::System if !settings.managed(scope) => field.note("尚未接管，沿用用户会话设置"),
            Scope::System => field.note("适用于新启动的应用，桌面会话在重新登录后生效"),
            Scope::Steam => field.note("下次启动 Steam 时使用"),
            Scope::Armada if settings.selected(scope).is_some() => {
                field.note("旧代理失效，请关闭后重新启用")
            }
            Scope::Armada => field.note("从 wDeck 检查和下载系统更新"),
        });
    }
    page
}

fn list(settings: &Settings, bypass: bool) -> Page {
    let mut page = if bypass {
        let mut p = Page::new("proxy.bypass", "绕过代理");
        for (i, entry) in settings.bypass().iter().enumerate() {
            p.push(Field::new(format!("rule.{i}"), entry).child());
        }
        if settings.bypass().is_empty() {
            p.push(Field::new("empty", "暂无绕过规则").readonly());
        }
        p
    } else {
        let mut p = Page::new("proxy.profiles", "代理清单");
        p.push(
            Field::new("bypass", "绕过代理")
                .child()
                .value(format!("{} 项", settings.bypass().len())),
        );
        for (index, profile) in settings.profiles().iter().enumerate() {
            let mut field = Field::new(format!("profile.{}", profile.id), &profile.name)
                .child()
                .note(profile.endpoint.label())
                .value(format!(
                    "{} 个网络",
                    references(settings, &profile.id).count()
                ));
            if index == 0 {
                field = field.section("代理");
            }
            p.push(field);
        }
        p
    };
    page.push(
        Field::new("add", "添加")
            .child()
            .footer(Nav::Y, Emphasis::Primary),
    );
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
            || matches!(
                self.panel,
                Panel::Editor(_) | Panel::Delete(_) | Panel::Replace(_) | Panel::Unlink(_)
            )
    }

    pub(super) fn exclusive(&self) -> bool {
        self.approval.is_some()
            || matches!(
                self.panel,
                Panel::Delete(_) | Panel::Replace(_) | Panel::Unlink(_)
            )
    }

    pub(super) fn needs_load(&self) -> bool {
        self.idle() && self.settings.is_none()
    }

    pub(super) fn idle(&self) -> bool {
        self.pending.is_none()
    }

    pub(super) fn wired() -> Self {
        Self {
            origin: Origin::Wired,
            panel: Panel::Wired,
            ..Self::default()
        }
    }

    pub(super) fn return_wifi(&self) -> Option<(String, String)> {
        if let Origin::Wifi(row) = &self.origin {
            Some((
                row.clone(),
                format!("device.wifi.proxy.{}", self.target.as_ref()?.network.uuid),
            ))
        } else {
            None
        }
    }

    pub(super) fn load_request(&self) -> Request {
        if self.origin == Origin::Wired {
            Request::Wired
        } else {
            Request::Load
        }
    }

    pub(super) fn overview_visible(&self) -> bool {
        self.settings.is_some() && !self.exclusive() && self.panel == Panel::Overview
    }

    fn ready_to_refresh(&self) -> bool {
        self.idle()
            && self.approval.is_none()
            && matches!(
                self.panel,
                Panel::Overview | Panel::Wired | Panel::Editor(Draft::Profile { .. })
            )
    }

    fn host_candidates(&self) -> Vec<(String, String)> {
        if self.identity_refresh
            || self.refresh_due
            || self.epoch.as_ref().is_some_and(|epoch| !epoch.current())
        {
            return vec![];
        }
        let Panel::Editor(Draft::Profile { host, .. }) = &self.panel else {
            return vec![];
        };
        hosts::candidates(&self.facts.primary, host.kind)
    }

    pub(super) fn page(&self) -> Page {
        if let Some(choices) = &self.host_choices {
            let mut page = Page::new("proxy.hosts", "选择局域网设备");
            for (index, (_, label)) in choices
                .iter()
                .enumerate()
                .skip(self.host_choice_offset)
                .take(12)
            {
                page.push(Field::new(format!("host-choice-{index}"), label).action());
            }
            if self.host_choice_offset > 0 {
                page.push(Field::new("host-previous", "上一页").action());
            }
            if self.host_choice_offset + 12 < choices.len() {
                page.push(Field::new("host-next", "下一页").action());
            }
            page.push(Field::new("cancel", "取消").cancel());
            return page;
        }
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
                &format!(
                    "同时接管系统应用和 Steam 外部启动入口。未开启跟随的入口将直连。{}",
                    plan.conflicts().join("、")
                ),
                "接管并保存",
            )
        } else {
            match &self.panel {
                Panel::Overview => overview(settings, &self.facts),
                Panel::Wired => self.facts.wired_page(settings),
                Panel::Migrate => self
                    .migration
                    .page(settings, &self.facts, self.target.as_ref()),
                Panel::Choose => networks::choices(
                    settings,
                    &self.target.as_ref().expect("selector target").network,
                ),
                Panel::Bindings => networks::bindings(settings, &self.facts),
                Panel::Unlink(key) => confirm(
                    "proxy.unlink",
                    "解除网络绑定？",
                    &networks::binding_label(&self.facts, key),
                    "改为直连",
                ),
                Panel::Replace(draft) => {
                    networks::replacement(settings, &self.facts, draft.id().unwrap_or_default())
                }
                Panel::Profiles | Panel::Bypass => list(settings, self.panel == Panel::Bypass),
                Panel::Editor(draft) => {
                    let mut page = draft.page(settings, !self.host_candidates().is_empty());
                    if self.target.is_some() {
                        if let Some(save) = page.fields.iter_mut().find(|f| f.key == "save") {
                            save.label = "保存并使用".into();
                        }
                    }
                    page
                }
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
                        &if draft
                            .id()
                            .is_some_and(|id| references(settings, id).next().is_some())
                        {
                            format!(
                                "删除「{}」，关联网络全部改用「{}」",
                                target.unwrap_or_default(),
                                self.replacement
                                    .as_ref()
                                    .map_or("直连", |id| networks::profile_name(settings, id))
                            )
                        } else {
                            target.unwrap_or_default().to_owned()
                        },
                        "删除",
                    )
                }
            }
        };
        if page.field(&self.cursor).is_some() {
            page.cursor.clone_from(&self.cursor);
        }
        if self.identity_refresh && matches!(self.panel, Panel::Editor(Draft::Profile { .. })) {
            for f in &mut page.fields {
                if !matches!(f.key.as_str(), "name" | "host-address" | "port") {
                    f.disabled = true
                }
            }
        } else if self.pending.is_some() {
            return page.waiting("正在核对代理设置");
        }
        if !self.error.is_empty() {
            page.error.clone_from(&self.error);
        }
        page
    }

    pub(super) fn back(&mut self) -> bool {
        if self.host_choices.take().is_some() {
            self.cursor = "host-address".into();
            return true;
        }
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
            Panel::Delete(_) | Panel::Replace(_) => "delete".into(),
            Panel::Choose if self.origin == Origin::Wired => self
                .target
                .as_ref()
                .map(|t| format!("wired.{}", t.network.uuid))
                .unwrap_or_default(),
            Panel::Choose => "current".into(),
            Panel::Bindings => "bindings".into(),
            _ => String::new(),
        };
        self.panel = match std::mem::take(&mut self.panel) {
            Panel::Overview | Panel::Wired | Panel::Migrate => return false,
            Panel::Choose => {
                if matches!(self.origin, Origin::Wifi(_)) {
                    return false;
                }
                self.target = None;
                if self.origin == Origin::Wired {
                    Panel::Wired
                } else {
                    Panel::Overview
                }
            }
            Panel::Bindings | Panel::Profiles => Panel::Overview,
            Panel::Unlink(_) => Panel::Bindings,
            Panel::Replace(draft) => Panel::Editor(draft),
            Panel::Editor(_) if self.target.is_some() => Panel::Choose,
            Panel::Bypass => Panel::Profiles,
            Panel::Editor(draft) => draft.parent(),
            Panel::Delete(draft) => Panel::Editor(draft),
        };
        true
    }
    fn act(&mut self, key: &str, value: &str) -> std::io::Result<Option<Request>> {
        if self.pending.is_some()
            && !(self.identity_refresh && matches!(key, "name" | "host-address" | "port"))
        {
            return Ok(None);
        }
        self.error.clear();
        self.cursor.clear();
        if key == "cancel" {
            self.back();
            return Ok(None);
        }
        if self.host_choices.is_some() {
            if key == "host-next" {
                self.host_choice_offset += 12;
            } else if key == "host-previous" {
                self.host_choice_offset = self.host_choice_offset.saturating_sub(12);
            } else if let Some(index) = key
                .strip_prefix("host-choice-")
                .and_then(|s| s.parse::<usize>().ok())
            {
                let choices = self.host_choices.take().unwrap_or_default();
                if let Some((value, _)) = choices
                    .get(index)
                    .filter(|choice| self.host_candidates().contains(choice))
                {
                    if let Panel::Editor(Draft::Profile { host, .. }) = &mut self.panel {
                        match host.kind {
                            0 => host.fixed.clone_from(value),
                            1 => host.mac.clone_from(value),
                            _ => {}
                        }
                    }
                }
                self.cursor = "host-address".into();
            }
            return Ok(None);
        }
        if key == "host-pick" {
            let choices = self.host_candidates();
            if !choices.is_empty() {
                self.host_choices = Some(choices);
                self.host_choice_offset = 0;
            }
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
        let save = |next: Settings, target: Option<Target>| {
            Some(Request::Save(Box::new(Change {
                original: settings.clone(),
                next,
                target,
                approval: None,
            })))
        };
        match (&mut self.panel, key) {
            (Panel::Wired | Panel::Migrate, "first" | "next") => {
                return Ok(Some(Request::Batch(if key == "first" {
                    None
                } else {
                    self.facts.next.clone()
                })));
            }
            (Panel::Migrate, "profile" | "network") => {
                let index = value
                    .parse()
                    .map_err(|_| std::io::Error::other("请选择有效项"))?;
                if key == "network" {
                    self.migration.network = index;
                } else {
                    self.migration.profile = index;
                }
            }
            (Panel::Migrate, "migrate") => {
                let (next, target) = self.migration.prepare(
                    settings,
                    &self.facts,
                    self.target.as_ref(),
                    self.epoch.clone(),
                )?;
                return Ok(save(next, target));
            }
            (Panel::Overview, "profiles") => self.panel = Panel::Profiles,
            (Panel::Overview, "bindings") => self.panel = Panel::Bindings,
            (Panel::Bindings, _) => {
                if let Some(index) = key
                    .strip_prefix("unlink.")
                    .and_then(|v| v.parse::<usize>().ok())
                {
                    if let Some(target) = networks::binding_keys(settings).nth(index) {
                        self.panel = Panel::Unlink(target);
                    }
                }
            }
            (Panel::Unlink(network), "yes") => {
                let mut next = settings.clone();
                next.select_network(network, None)?;
                return Ok(save(next, None));
            }
            (Panel::Overview, "current") | (Panel::Wired, _) => {
                let primary = key == "current";
                let candidate = if primary {
                    self.facts.primary()
                } else {
                    self.facts
                        .wired()
                        .find(|n| Some(n.uuid.as_str()) == key.strip_prefix("wired."))
                };
                if let Some(network) = candidate {
                    self.target = Some(Target {
                        network: network.clone(),
                        primary,
                        epoch: self.epoch.clone(),
                    });
                    self.panel = Panel::Choose;
                }
            }
            (Panel::Choose | Panel::Replace(_), _)
                if key == "direct" || key.starts_with("use.") =>
            {
                let id = key.strip_prefix("use.");
                if let Panel::Replace(draft) = &self.panel {
                    if draft.id() == id {
                        return Ok(None);
                    }
                    self.replacement = id.map(str::to_owned);
                    if let Panel::Replace(draft) = std::mem::take(&mut self.panel) {
                        self.panel = Panel::Delete(draft);
                    }
                } else if let Some(target) = &self.target {
                    let mut next = settings.clone();
                    if let Some(snapshot) = &self.facts.snapshot {
                        next.prune_disconnected(snapshot);
                    }
                    target.select(&mut next, id)?;
                    if &next == settings {
                        return Ok(None);
                    }
                    return Ok(save(next, Some(target.clone())));
                }
            }
            (Panel::Overview, _) => {
                let Some((scope, _, _)) = assignments(integration::external_hooks_supported())
                    .find(|(_, k, _)| key == *k)
                else {
                    return Ok(None);
                };
                let Ok(enabled) = value.parse::<bool>() else {
                    return Ok(None);
                };
                let mut next = settings.clone();
                next.set_enabled(scope, enabled)?;
                if enabled && matches!(scope, Scope::Steam | Scope::System) {
                    next.enable_integration();
                }
                if &next != settings {
                    return Ok(save(next, None));
                }
            }
            (Panel::Profiles, "bypass") => self.panel = Panel::Bypass,
            (Panel::Profiles | Panel::Choose, "add") => {
                self.panel = Panel::Editor(Draft::Profile {
                    id: None,
                    name: String::new(),
                    host: HostDraft::default(),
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
                        host: HostDraft::from_target(&profile.endpoint),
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
            (Panel::Editor(Draft::Profile { host, .. }), "host-kind") => {
                let kind = value
                    .parse::<u8>()
                    .ok()
                    .filter(|kind| *kind <= 2)
                    .ok_or_else(|| std::io::Error::other("请选择代理主机类型"))?;
                host.kind = kind;
                self.cursor = "host-kind".into();
            }
            (Panel::Editor(Draft::Profile { host, .. }), "host-address") => {
                if value.contains('@') || value.contains("://") {
                    return Err(std::io::Error::other(
                        "请输入不含协议、端口或凭据的主机地址",
                    ));
                }
                match host.kind {
                    0 => value.clone_into(&mut host.fixed),
                    1 => value.clone_into(&mut host.mac),
                    _ => {}
                }
            }
            (Panel::Editor(Draft::Profile { host, .. }), "port") => {
                value.clone_into(&mut host.port)
            }
            (Panel::Editor(Draft::Bypass { value: entry, .. }), "address") => {
                value.clone_into(entry)
            }
            (Panel::Editor(_), "delete") => {
                if let Panel::Editor(draft) = std::mem::take(&mut self.panel) {
                    self.replacement = None;
                    self.panel = if draft
                        .id()
                        .is_some_and(|id| references(settings, id).next().is_some())
                    {
                        Panel::Replace(draft)
                    } else {
                        Panel::Delete(draft)
                    };
                }
            }
            (Panel::Editor(draft), "save") | (Panel::Delete(draft), "yes") => {
                let mut next = settings.clone();
                if let Some(target) = &self.target {
                    let Draft::Profile {
                        id: None,
                        name,
                        host,
                    } = draft
                    else {
                        return Ok(None);
                    };
                    let id = next.put_target(None, name, host.target()?)?;
                    if let Some(snapshot) = &self.facts.snapshot {
                        next.prune_disconnected(snapshot);
                    }
                    target.select(&mut next, Some(&id))?;
                } else if let Some(id) = draft.id().filter(|_| key == "yes") {
                    next.replace_profile(id, self.replacement.as_deref())?;
                } else {
                    draft.apply(&mut next, key == "yes")?;
                }
                return Ok(save(next, self.target.clone()));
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
        self.identity_refresh = false;
        if std::mem::take(&mut self.released) {
            return Completion::Released(match reply {
                Reply::Error(message) => Some(message),
                Reply::Confirm(_) => Some("未接管已有代理设置，请重新打开网络代理并确认"),
                Reply::Loaded(..) | Reply::Facts(_) | Reply::Saved(_) => None,
            });
        }
        match reply {
            Reply::Loaded(value, facts) => {
                self.facts = *facts;
                if value.migration_pending() {
                    self.panel = Panel::Migrate;
                }
                self.settings = Some(value);
            }
            Reply::Facts(facts) => {
                self.host_choices = None;
                self.facts = *facts;
                self.migration.network = 0;
            }
            Reply::Saved(value) => {
                if let Panel::Editor(draft) = &self.panel {
                    self.cursor = match draft {
                        Draft::Profile { host, .. } => host
                            .target()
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
                if self.target.is_some() {
                    self.panel = Panel::Choose;
                    self.cursor.clear();
                } else if let Panel::Editor(draft) | Panel::Delete(draft) = &self.panel {
                    self.panel = draft.parent();
                } else if matches!(self.panel, Panel::Unlink(_)) {
                    self.panel = Panel::Bindings;
                } else if self.panel == Panel::Migrate {
                    self.panel = if self.origin == Origin::Wired {
                        Panel::Wired
                    } else {
                        Panel::Overview
                    };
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
    pub(crate) fn open_wifi_proxy(
        &mut self,
        ticket: u64,
        (network, settings): (Network, Settings),
    ) -> Result<()> {
        if self.pages.device.get(&SETTINGS) != Some(&ticket) {
            return Ok(());
        }
        self.pages.device.remove(&SETTINGS);
        let Some(permit) = self.pages.permits.get(&SETTINGS) else {
            return Ok(());
        };
        let Some(row) = permit.wire.id.strip_suffix(".actions") else {
            return Ok(());
        };
        if !matches!(&permit.view, View::Device(section) if section=="wifi")
            || !self.pages.settings_current(SETTINGS, &permit.view)
            || !self.focus.valid(self.focus.epoch, SETTINGS)
        {
            return Ok(());
        }
        if self.pages.proxy.has_draft() {
            self.inform("请先完成网络代理编辑");
            return Ok(());
        }
        let migrate = settings.migration_pending();
        self.pages.proxy = State {
            origin: Origin::Wifi(row.to_owned()),
            panel: if migrate {
                Panel::Migrate
            } else {
                Panel::Choose
            },
            target: Some(Target {
                network,
                primary: false,
                epoch: None,
            }),
            settings: Some(settings),
            ..State::default()
        };
        self.proxy_request(if migrate {
            Request::Batch(None)
        } else {
            Request::Identity
        });
        self.push(SETTINGS, View::Proxy)
    }

    pub(crate) fn proxy_overview_visible(&self) -> bool {
        self.pages.view_ref(SETTINGS) == Some(&View::Proxy) && self.pages.proxy.overview_visible()
    }

    pub(crate) fn proxy_network_changed(&mut self) -> Result<()> {
        for role in [SETTINGS, Role::Shell, Role::Home] {
            self.refresh_wifi_identity(role);
        }
        self.pages.proxy.refresh_due = true;
        self.pages.proxy.host_choices = None;
        if self.pages.view(SETTINGS) == Some(View::Proxy) {
            self.resume_proxy()?;
        }
        Ok(())
    }

    pub(super) fn resume_proxy(&mut self) -> Result<()> {
        let state = &self.pages.proxy;
        if state.refresh_due && state.ready_to_refresh() {
            let request = if state.panel == Panel::Wired {
                Request::Batch(None)
            } else if matches!(state.panel, Panel::Editor(Draft::Profile { .. })) {
                Request::Identity
            } else {
                Request::Refresh
            };
            self.proxy_request(request);
        }
        self.render_page(SETTINGS)
    }

    pub(super) fn proxy_request(&mut self, request: Request) {
        let ticket = self.pages.next();
        let identity = matches!(request, Request::Identity);
        let refresh = !matches!(request, Request::Save(_));
        let snapshot = refresh.then(|| Epoch::new(self.network_epoch()));
        if self.workers.queue(Work::Proxy(ticket, request)) {
            if refresh {
                self.pages.proxy.epoch = snapshot;
                self.pages.proxy.refresh_due = false;
            }
            self.pages.proxy.identity_refresh = identity;
            self.pages.proxy.pending = Some(ticket);
        } else {
            self.pages.proxy.error = "任务队列繁忙，请稍后重试".into();
        }
    }

    pub(super) fn proxy_field(&mut self, role: Role, key: &str, value: &str) -> Result<()> {
        if !self.pages.settings_current(role, &View::Proxy) {
            return Ok(());
        }
        if let Some(generation) = key
            .strip_prefix("health.retry.")
            .and_then(|v| v.parse().ok())
        {
            return self.proxy_retry(generation);
        }
        if key == "later" {
            return self.request_settings_back();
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
            let primary = &self.pages.proxy.facts.primary;
            let changed = |scope| {
                before.is_none_or(|s| {
                    match (s.resolve(scope, primary), after.resolve(scope, primary)) {
                        (Ok(old), Ok(new)) => old != new,
                        _ => s != after,
                    }
                })
            };
            self.proxy_routes_changed(
                self.updater.armada_supported() && changed(Scope::Armada),
                changed(Scope::Steam),
                changed(Scope::Wdeck),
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
            Some(View::Proxy) => self.resume_proxy()?,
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
