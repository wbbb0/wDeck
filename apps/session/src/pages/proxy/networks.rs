//! Network identity and UI data stay local to the session. A selector is a
//! frozen target, never a lookup by display name or the current list index.
use super::*;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
use wdeck_proxy::network::{self, Kind, Network, Primary, Snapshot};
use wdeck_proxy::NetworkKey;

#[derive(Clone)]
pub(super) struct Epoch {
    source: Arc<AtomicU64>,
    value: u64,
}
impl Epoch {
    pub(super) fn new(source: Arc<AtomicU64>) -> Self {
        Self {
            value: source.load(Ordering::Acquire),
            source,
        }
    }

    pub(super) fn current(&self) -> bool {
        self.source.load(Ordering::Acquire) == self.value
    }
}

#[derive(Clone)]
pub(super) struct Target {
    pub network: Network,
    pub primary: bool,
    pub epoch: Option<Epoch>,
}
impl Target {
    pub(super) fn check(&self) -> std::io::Result<()> {
        let current = network::read(
            (!self.primary && self.network.kind == Kind::Saved)
                .then_some(self.network.uuid.as_str()),
        )?;
        self.matches(&current)
            .then_some(())
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotConnected, "网络目标已变更"))
    }

    pub(super) fn matches(&self, current: &Snapshot) -> bool {
        if self.primary {
            return self.epoch.as_ref().is_none_or(Epoch::current)
                && matches!(&current.primary, Primary::Known(network) if network.same_activation(&self.network));
        }
        match self.network.kind {
            Kind::Saved => current.profile.as_ref() == Some(&self.network),
            Kind::Temporary => current.active.contains(&self.network),
        }
    }

    pub(super) fn select(&self, settings: &mut Settings, id: Option<&str>) -> std::io::Result<()> {
        settings.select_network(&NetworkKey::from(&self.network), id)
    }
}

pub(crate) struct Networks {
    pub primary: Primary,
    pub active: Vec<Network>,
    pub profiles: Vec<Network>,
    pub snapshot: Option<Snapshot>,
    pub next: Option<String>,
    pub incomplete: bool,
}
impl Default for Networks {
    fn default() -> Self {
        Self {
            primary: Primary::Unknown,
            active: Vec::new(),
            profiles: Vec::new(),
            next: None,
            incomplete: false,
            snapshot: None,
        }
    }
}

impl Networks {
    pub(super) fn read(cursor: Option<&str>, catalog: bool) -> Self {
        let mut out = Self::default();
        if catalog {
            match wdeck_device::saved_networks(cursor) {
                Ok(batch) => {
                    out.profiles = batch.profiles;
                    out.next = batch.next;
                }
                Err(_) => out.incomplete = true,
            }
        }
        if let Ok(snapshot) = network::read(None) {
            out.snapshot = Some(snapshot.clone());
            out.primary = snapshot.primary;
            out.active = snapshot.active;
        }
        out
    }

    pub(super) fn primary(&self) -> Option<&Network> {
        match &self.primary {
            Primary::Known(n) => Some(n),
            _ => None,
        }
    }

    pub(super) fn name(&self, uuid: &str) -> String {
        self.profiles
            .iter()
            .chain(&self.active)
            .find(|p| p.uuid == uuid)
            .map(label)
            .unwrap_or_else(|| format!("配置 · {uuid}"))
    }

    pub(super) fn wired(&self) -> impl Iterator<Item = &Network> {
        self.profiles
            .iter()
            .chain(self.active.iter().filter(|n| n.kind == Kind::Temporary))
            .filter(|n| n.medium == "wired")
    }

    pub(super) fn wired_page(&self, settings: &Settings) -> Page {
        let mut page = Page::new("proxy.wired", "有线连接");
        for n in self.wired() {
            let mut field = network_field(settings, n, format!("wired.{}", n.uuid));
            if self
                .primary()
                .is_some_and(|p| NetworkKey::from(p) == NetworkKey::from(n))
            {
                field.detail = "当前主网络".into();
            }
            page.push(field);
        }
        if page.fields.is_empty() {
            page.note = "本批没有有线连接".into();
        }
        self.paging(&mut page);
        page
    }

    pub(super) fn paging(&self, page: &mut Page) {
        if self.next.is_some() {
            page.push(Field::new("next", "下一批网络").action());
        }
        page.push(Field::new("first", "刷新网络列表").action());
        if self.incomplete {
            page.error = "无法读取已保存网络，请刷新后重试".into();
        }
    }
}

pub(super) fn label(n: &Network) -> String {
    let name: String = n
        .name
        .chars()
        .filter(|c| {
            !c.is_control() && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .take(48)
        .collect();
    let suffix: String = n.uuid.chars().take(8).collect();
    format!("{name} · {suffix}")
}

pub(super) fn network_field(settings: &Settings, n: &Network, key: impl Into<String>) -> Field {
    let mut field = Field::new(key, label(n)).menu().glyph("settings");
    if n.kind == Kind::Temporary {
        field.detail = "仅本次连接".into();
        if !settings.temporary_supported() {
            return field.unavailable("无法安全保存临时代理");
        }
    }
    field.value(if settings.migration_pending() {
        "待迁移"
    } else if let Some(id) = settings.selected_network(&NetworkKey::from(n)) {
        profile_name(settings, id)
    } else {
        "直连"
    })
}

pub(super) fn profile_name<'a>(settings: &'a Settings, id: &str) -> &'a str {
    settings
        .profiles()
        .iter()
        .find(|p| p.id == id)
        .map_or("代理已失效", |p| &p.name)
}

pub(super) fn choices(settings: &Settings, n: &Network) -> Page {
    let selected = settings.selected_network(&NetworkKey::from(n));
    let mut page = Page::new("proxy.choose", label(n)).style(Style::Menu);
    if n.kind == Kind::Temporary {
        page.note = "仅本次连接".into();
    }
    let choice = |key: String, title: &str, checked: bool| {
        Field::new(key, title)
            .action()
            .value(if checked { "✓" } else { "" })
    };
    page.push(choice("direct".into(), "直连", selected.is_none()));
    for profile in settings.profiles() {
        let selected = selected == Some(&profile.id);
        let key = format!("use.{}", profile.id);
        if selected {
            page.cursor.clone_from(&key);
        }
        page.push(choice(key, &profile.name, selected).note(profile.endpoint.label()));
    }
    page.push(Field::new("add", "添加代理").child().glyph("add"));
    page
}

pub(super) fn references(settings: &Settings, id: &str) -> impl Iterator<Item = NetworkKey> {
    settings
        .saved_bindings()
        .iter()
        .filter(|(_, p)| p.as_str() == id)
        .map(|(uuid, _)| NetworkKey::Saved(uuid.clone()))
        .chain(
            settings
                .temporary_bindings()
                .filter(|(_, p)| *p == id)
                .map(|(identity, _)| NetworkKey::Temporary(identity.clone())),
        )
        .collect::<Vec<_>>()
        .into_iter()
}

pub(super) fn replacement(settings: &Settings, facts: &Networks, id: &str) -> Page {
    let mut page = Page::new("proxy.replace", "删除后使用").note(profile_name(settings, id));
    page.push(Field::new("direct", "全部改为直连").action());
    for p in settings.profiles().iter().filter(|p| p.id != id) {
        page.push(
            Field::new(format!("use.{}", p.id), &p.name)
                .note(p.endpoint.label())
                .action(),
        );
    }
    for (i, key) in references(settings, id).enumerate() {
        let name = match key {
            NetworkKey::Saved(uuid) => facts.name(&uuid),
            NetworkKey::Temporary(temp) => format!("仅本次 · {}", facts.name(&temp.uuid)),
        };
        let mut field = Field::new(format!("ref.{i}"), name).readonly();
        if i == 0 {
            field.section = "受影响的网络".into();
        }
        page.push(field);
    }
    page
}

pub(super) fn binding_keys(settings: &Settings) -> impl Iterator<Item = NetworkKey> + '_ {
    settings
        .saved_bindings()
        .keys()
        .cloned()
        .map(NetworkKey::Saved)
        .chain(
            settings
                .temporary_bindings()
                .map(|(id, _)| NetworkKey::Temporary(id.clone())),
        )
}

pub(super) fn binding_label(facts: &Networks, key: &NetworkKey) -> String {
    match key {
        NetworkKey::Saved(uuid) => facts.name(uuid),
        NetworkKey::Temporary(id) => format!("仅本次 · {}", facts.name(&id.uuid)),
    }
}

pub(super) fn bindings(settings: &Settings, facts: &Networks) -> Page {
    let mut page = Page::new("proxy.bindings", "关联网络");
    for (i, key) in binding_keys(settings).enumerate() {
        let profile = settings
            .selected_network(&key)
            .map_or("未知", |id| profile_name(settings, id));
        page.push(
            Field::new(format!("unlink.{i}"), binding_label(facts, &key))
                .value(profile)
                .action(),
        );
    }
    if page.fields.is_empty() {
        page.note = "尚无关联网络".into();
    }
    page
}
