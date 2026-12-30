use crate::{
    check_scope, invalid,
    network::{Kind, Network, Primary, Snapshot},
    Route, Scope, Settings, LEGACY_FORMAT, SCOPES,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
};
use uuid::Uuid;

pub const MAX_NETWORK_BINDINGS: usize = 512;
pub const MAX_TEMPORARY_BINDINGS: usize = 64;
pub(crate) const FORMAT: u32 = 3;

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActiveIdentity {
    pub bus_id: String,
    pub owner: String,
    pub active_path: String,
    pub uuid: String,
}

impl ActiveIdentity {
    pub(crate) fn validate(&self) -> io::Result<()> {
        (self.bus_id.len() == 32
            && self.bus_id.bytes().all(|b| b.is_ascii_hexdigit())
            && self.owner.len() <= 32
            && self.owner.strip_prefix(':').is_some_and(|unique| {
                unique.contains('.')
                    && unique
                        .split('.')
                        .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
            })
            && self
                .active_path
                .strip_prefix("/org/freedesktop/NetworkManager/ActiveConnection/")
                .is_some_and(|id| {
                    (1..=20).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit())
                })
            && canonical_uuid(&self.uuid))
        .then_some(())
        .ok_or_else(|| invalid("临时网络身份无效，请重新连接"))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NetworkKey {
    Saved(String),
    Temporary(ActiveIdentity),
}

impl From<&Network> for NetworkKey {
    fn from(network: &Network) -> Self {
        match network.kind {
            Kind::Saved => Self::Saved(network.uuid.clone()),
            Kind::Temporary => Self::Temporary(ActiveIdentity {
                bus_id: network.bus.clone(),
                owner: network.owner.clone(),
                active_path: network.active.clone(),
                uuid: network.uuid.clone(),
            }),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PolicyRoute {
    Inherit,
    Apply(Route),
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Policy {
    pub(crate) revision: Option<Uuid>,
    enabled: BTreeSet<Scope>,
    network_bindings: BTreeMap<String, String>,
}

impl Policy {
    pub(crate) fn validate(&self) -> io::Result<()> {
        if self.network_bindings.len() > MAX_NETWORK_BINDINGS
            || self
                .network_bindings
                .iter()
                .any(|(uuid, id)| !canonical_uuid(uuid) || Uuid::parse_str(id).is_err())
        {
            return Err(invalid("网络代理绑定无效或超出保存上限"));
        }
        Ok(())
    }
}

pub(crate) fn canonical_uuid(s: &str) -> bool {
    let mut buffer = Uuid::encode_buffer();
    Uuid::parse_str(s).is_ok_and(|id| id.hyphenated().encode_lower(&mut buffer) == s)
}

pub(crate) type TemporaryMap = BTreeMap<ActiveIdentity, String>;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) enum Temporary {
    #[default]
    Disabled,
    Error,
    Ready {
        revision: Option<Uuid>,
        bindings: TemporaryMap,
    },
}

impl Temporary {
    pub(crate) fn empty() -> Self {
        Self::Ready {
            revision: None,
            bindings: BTreeMap::new(),
        }
    }

    pub(crate) fn bindings(&self) -> impl Iterator<Item = (&ActiveIdentity, &String)> {
        let bindings = match self {
            Self::Ready { bindings, .. } => Some(bindings),
            _ => None,
        };
        bindings.into_iter().flat_map(BTreeMap::iter)
    }
}

impl Settings {
    pub fn is_per_network(&self) -> bool {
        self.proxy_schema == FORMAT
    }

    pub fn migration_pending(&self) -> bool {
        !self.is_per_network()
            && SCOPES
                .into_iter()
                .any(|scope| self.selected(scope).is_some())
    }

    pub fn enabled(&self, scope: Scope) -> bool {
        self.policy.as_ref().map_or_else(
            || self.selected(scope).is_some(),
            |policy| policy.enabled.contains(&scope),
        )
    }

    pub fn set_enabled(&mut self, scope: Scope, enabled: bool) -> io::Result<()> {
        check_scope(scope)?;
        if self.policy.is_none() && !self.migration_pending() {
            self.migrate_to_network(None)?;
        }
        let broken_armada = self.broken_armada();
        let policy = self.policy.as_mut().ok_or_else(migration_required)?;
        if enabled {
            if scope == Scope::Armada && broken_armada {
                return Err(invalid("旧 Armada 代理已失效，请先停用后重新启用"));
            }
            policy.enabled.insert(scope);
        } else {
            if scope == Scope::Armada {
                self.armada_update_profile = None;
            }
            policy.enabled.remove(&scope);
        }
        Ok(())
    }

    pub fn migrate_to_network(&mut self, target: Option<(&NetworkKey, &str)>) -> io::Result<()> {
        if self.proxy_schema != LEGACY_FORMAT {
            return Err(invalid("配置已按网络选择代理"));
        }
        let mut policy = Policy::default();
        for scope in SCOPES {
            if self.selected(scope).is_some() {
                policy.enabled.insert(scope);
            }
        }
        let selected = |id: &str| {
            self.profiles.iter().any(|profile| profile.id == id)
                && SCOPES
                    .into_iter()
                    .any(|scope| self.selected(scope) == Some(id))
        };
        if let Some((key, id)) = target {
            let NetworkKey::Saved(uuid) = key else {
                return Err(invalid("请选择已保存的网络迁移旧代理"));
            };
            if !canonical_uuid(uuid) || !selected(id) {
                return Err(invalid("迁移目标或旧代理已变化，请重新选择"));
            }
            policy.network_bindings.insert(uuid.clone(), id.to_owned());
        } else if self.profiles.iter().any(|profile| selected(&profile.id)) {
            return Err(invalid("请选择旧代理和目标网络"));
        }
        if crate::integration::external_hooks_supported()
            && self
                .armada_update_profile
                .as_ref()
                .is_some_and(|id| self.find(id).is_ok())
        {
            self.armada_update_profile = None;
        }
        self.assignments.clear();
        self.proxy_schema = FORMAT;
        self.policy = Some(policy);
        Ok(())
    }

    pub fn saved_bindings(&self) -> &BTreeMap<String, String> {
        static EMPTY: BTreeMap<String, String> = BTreeMap::new();
        self.policy
            .as_ref()
            .map_or(&EMPTY, |policy| &policy.network_bindings)
    }

    pub fn temporary_bindings(&self) -> impl Iterator<Item = (&ActiveIdentity, &str)> {
        self.temporary
            .bindings()
            .map(|(identity, id)| (identity, id.as_str()))
    }

    pub fn temporary_supported(&self) -> bool {
        matches!(self.temporary, Temporary::Ready { .. })
    }

    pub fn selected_network(&self, key: &NetworkKey) -> Option<&str> {
        match key {
            NetworkKey::Saved(uuid) => self.saved_bindings().get(uuid).map(String::as_str),
            NetworkKey::Temporary(identity) => {
                let Temporary::Ready { bindings, .. } = &self.temporary else {
                    return None;
                };
                bindings.get(identity).map(String::as_str)
            }
        }
    }

    pub fn select_network(&mut self, key: &NetworkKey, id: Option<&str>) -> io::Result<()> {
        if let Some(id) = id {
            self.find(id)?;
        }
        if self.policy.is_none() && !self.migration_pending() {
            self.migrate_to_network(None)?;
        }
        let policy = self.policy.as_mut().ok_or_else(migration_required)?;
        match key {
            NetworkKey::Saved(uuid) => {
                if !canonical_uuid(uuid) {
                    return Err(invalid("网络配置身份无效，请重新选择"));
                }
                bind(&mut policy.network_bindings, uuid, id, MAX_NETWORK_BINDINGS)
            }
            NetworkKey::Temporary(identity) => {
                identity.validate()?;
                let Temporary::Ready { bindings, .. } = &mut self.temporary else {
                    return Err(invalid("无法安全保存临时网络代理"));
                };
                bind(bindings, identity, id, MAX_TEMPORARY_BINDINGS)
            }
        }
    }

    /// Reclaim slots only after observing the full live list from its current owner.
    pub fn prune_disconnected(&mut self, snapshot: &Snapshot) {
        let Some(paths) = &snapshot.active_paths else {
            return;
        };
        if snapshot.bus.is_empty() || snapshot.owner.is_empty() {
            return;
        }
        if let Temporary::Ready { bindings, .. } = &mut self.temporary {
            bindings.retain(|identity, _| {
                identity.bus_id == snapshot.bus
                    && identity.owner == snapshot.owner
                    && paths.contains(&identity.active_path)
            });
        }
    }

    pub fn replace_profile(&mut self, id: &str, replacement: Option<&str>) -> io::Result<()> {
        let index = self.find(id)?;
        if let Some(other) = replacement {
            if other == id {
                return Err(invalid("请选择其他代理或直连"));
            }
            self.find(other)?;
        }
        if self.temporary == Temporary::Error {
            return Err(invalid("临时网络代理记录待修复，请重新登录后重试"));
        }
        if self.armada_update_profile.as_deref() == Some(id) {
            check_scope(Scope::Armada)?;
        }
        if self.policy.is_none() && !self.migration_pending() {
            self.migrate_to_network(None)?;
        }
        let policy = self.policy.as_mut().ok_or_else(migration_required)?;
        if self.armada_update_profile.as_deref() == Some(id) {
            self.armada_update_profile = replacement.map(str::to_owned);
        }
        replace(&mut policy.network_bindings, id, replacement);
        if let Temporary::Ready { bindings, .. } = &mut self.temporary {
            replace(bindings, id, replacement);
        }
        self.profiles.remove(index);
        Ok(())
    }

    pub(crate) fn broken_armada(&self) -> bool {
        self.armada_update_profile
            .as_ref()
            .is_some_and(|id| self.find(id).is_err())
    }

    /// The same network binding serves all enabled consumers. Do not
    /// schedule health checks for an inherited or entirely bypassed route.
    pub fn effective_profile(&self, primary: &Primary) -> io::Result<Option<&crate::Profile>> {
        if self.bypass.iter().any(|item| item == "*")
            || !SCOPES
                .into_iter()
                .any(|scope| check_scope(scope).is_ok() && self.needs_network(scope))
        {
            return Ok(None);
        }
        let network = match primary {
            Primary::Offline => return Ok(None),
            Primary::Unknown => return Err(invalid("当前网络身份尚未确认")),
            Primary::Known(network) => network,
        };
        let Some(id) = self.network_profile(network)? else {
            return Ok(None);
        };
        self.profiles
            .iter()
            .find(|p| p.id == id)
            .map(Some)
            .ok_or_else(|| invalid("网络代理记录不完整"))
    }

    pub fn needs_network(&self, scope: Scope) -> bool {
        self.is_per_network()
            && self.enabled(scope)
            && (scope != Scope::System || self.managed(scope))
            && (scope != Scope::Armada || !self.broken_armada())
    }

    /// A confirmed offline state permits local app startup with an explicit direct route.
    pub fn resolve_launch(&self, scope: Scope, primary: &Primary) -> io::Result<PolicyRoute> {
        if matches!(scope, Scope::System | Scope::Steam)
            && matches!(primary, Primary::Offline)
            && self.needs_network(scope)
        {
            return self.route_for(None).map(PolicyRoute::Apply);
        }
        self.resolve(scope, primary)
    }

    pub fn resolve(&self, scope: Scope, primary: &Primary) -> io::Result<PolicyRoute> {
        check_scope(scope)?;
        if scope == Scope::System && !self.managed(scope) {
            return Ok(PolicyRoute::Inherit);
        }
        if !self.is_per_network() {
            return self.route(scope).map(PolicyRoute::Apply);
        }
        if scope == Scope::Armada && self.broken_armada() {
            return Err(invalid(
                "旧 Armada 代理已失效，请在代理设置中停用后重新选择",
            ));
        }
        if !self.enabled(scope) {
            return self.route_for(None).map(PolicyRoute::Apply);
        }
        let Primary::Known(network) = primary else {
            let (kind, text) = match primary {
                Primary::Offline => (io::ErrorKind::NotConnected, "当前没有主网络连接"),
                _ => (
                    io::ErrorKind::WouldBlock,
                    "当前网络身份尚未确认，请稍后重试",
                ),
            };
            return Err(io::Error::new(kind, text));
        };
        self.route_on(self.network_profile(network)?, Some(network))
            .map(PolicyRoute::Apply)
    }

    fn network_profile(&self, network: &Network) -> io::Result<Option<&str>> {
        let key = NetworkKey::from(network);
        match &key {
            NetworkKey::Temporary(identity) => {
                identity.validate()?;
                if !self.temporary_supported() {
                    return Err(invalid("无法核对临时网络代理，请重新登录后重试"));
                }
            }
            NetworkKey::Saved(uuid) if !canonical_uuid(uuid) => {
                return Err(invalid("当前网络身份尚未确认，请稍后重试"));
            }
            NetworkKey::Saved(_) => {}
        }
        Ok(self.selected_network(&key))
    }
}

fn bind<K: Clone + Ord>(
    bindings: &mut BTreeMap<K, String>,
    key: &K,
    id: Option<&str>,
    max: usize,
) -> io::Result<()> {
    if let Some(id) = id {
        if bindings.len() >= max && !bindings.contains_key(key) {
            return Err(invalid("网络代理绑定已满，请先解除不再使用的绑定"));
        }
        bindings.insert(key.clone(), id.to_owned());
    } else {
        bindings.remove(key);
    }
    Ok(())
}

fn replace<K: Ord>(bindings: &mut BTreeMap<K, String>, from: &str, to: Option<&str>) {
    bindings.retain(|_, id| {
        if id != from {
            return true;
        }
        if let Some(to) = to {
            to.clone_into(id);
        }
        to.is_some()
    });
}

pub(crate) fn migration_required() -> io::Error {
    invalid("请先完成旧代理迁移")
}
