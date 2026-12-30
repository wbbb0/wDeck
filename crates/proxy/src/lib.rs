//! Shared proxy profiles. Applications resolve an explicit route for each new job.
pub mod integration;
pub mod network;
mod persist;
mod policy;
mod rules;
mod runtime;
mod target;
#[cfg(test)]
mod tests;

pub(crate) use persist::settings_path;
pub use policy::{
    ActiveIdentity, NetworkKey, PolicyRoute, MAX_NETWORK_BINDINGS, MAX_TEMPORARY_BINDINGS,
};
use policy::{Policy, Temporary, FORMAT};
pub use rules::{Endpoint, InvalidEndpoint, Route, PROXY_KEYS};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{collections::BTreeMap, io};
pub use target::{Host, ResolveError, Target};
use unicode_casefold::UnicodeCaseFold;
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

pub const MAX_PROFILES: usize = 64;
pub const MAX_NAME_CHARS: usize = 48;
pub const MAX_BYPASS: usize = 128;
pub const MAX_BYPASS_CHARS: usize = 253;
const LEGACY_FORMAT: u32 = 2;
const LEGACY_SCOPES: [Scope; 3] = [Scope::Wdeck, Scope::System, Scope::Steam];
const SCOPES: [Scope; 4] = [Scope::Wdeck, Scope::System, Scope::Steam, Scope::Armada];

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Wdeck,
    System,
    Steam,
    Armada,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub endpoint: Target,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    proxy_schema: u32,
    profiles: Vec<Profile>,
    bypass: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    assignments: BTreeMap<Scope, Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    policy: Option<Policy>,
    #[serde(skip)]
    temporary: Temporary,
    // A missing legacy Armada reference can be carried into v3 until explicitly disabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    armada_update_profile: Option<String>,
    managed: bool,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            proxy_schema: FORMAT,
            profiles: vec![],
            bypass: rules::LOOPBACK.map(String::from).into(),
            assignments: BTreeMap::new(),
            policy: Some(Policy::default()),
            temporary: Temporary::default(),
            armada_update_profile: None,
            managed: false,
            extra: Map::new(),
        }
    }
}

fn name_key(value: &str) -> String {
    value
        .nfkc()
        .case_fold()
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn checked_name(value: &str) -> io::Result<&str> {
    let name = value.trim();
    if name.is_empty() || name.chars().count()>MAX_NAME_CHARS || value.chars().any(|c|c.is_control()
        ||matches!(c,'\u{00ad}'|'\u{061c}'|'\u{200b}'..='\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{2060}'..='\u{206f}'|'\u{feff}')) {
        return Err(invalid("名称需为 1 至 48 个可见字符"));
    }
    if name_key(name) == "不启用代理" {
        return Err(invalid("该名称已用于停用代理，请换一个名称"));
    }
    Ok(name)
}

impl Settings {
    /// Legacy format for compatibility fixtures and conversion of unversioned files.
    #[doc(hidden)]
    pub fn legacy() -> Self {
        Self {
            proxy_schema: LEGACY_FORMAT,
            policy: None,
            assignments: LEGACY_SCOPES
                .into_iter()
                .map(|scope| (scope, None))
                .collect(),
            ..Self::default()
        }
    }

    pub fn profiles(&self) -> &[Profile] {
        &self.profiles
    }
    pub fn bypass(&self) -> &[String] {
        &self.bypass
    }
    pub fn selected(&self, scope: Scope) -> Option<&str> {
        if scope == Scope::Armada {
            return self.armada_update_profile.as_deref();
        }
        self.assignments.get(&scope).and_then(Option::as_deref)
    }
    /// Steam and app assignments share the existing route opt-in.
    /// Only supported platforms publish external launch hooks.
    pub fn managed(&self, scope: Scope) -> bool {
        matches!(scope, Scope::System | Scope::Steam) && self.managed
    }
    pub fn enable_integration(&mut self) {
        self.managed = true;
    }

    fn find(&self, id: &str) -> io::Result<usize> {
        self.profiles
            .iter()
            .position(|p| p.id == id)
            .ok_or_else(|| invalid("代理配置不存在，请重新选择"))
    }

    pub fn assign(&mut self, scope: Scope, id: Option<&str>) -> io::Result<()> {
        check_scope(scope)?;
        if self.is_per_network() {
            return Err(invalid("按网络选择代理后请使用网络绑定"));
        }
        if let Some(id) = id {
            self.find(id)?;
        }
        if scope == Scope::Armada {
            self.armada_update_profile = id.map(str::to_owned);
            return Ok(());
        }
        self.assignments.insert(scope, id.map(str::to_owned));
        if scope != Scope::Wdeck {
            self.enable_integration();
        }
        Ok(())
    }

    fn sort_profiles(&mut self) {
        self.profiles.sort_by(|a, b| a.endpoint.cmp(&b.endpoint));
    }

    pub fn put_profile(&mut self, id: Option<&str>, name: &str, url: &str) -> io::Result<String> {
        let endpoint = url
            .parse::<Endpoint>()
            .map_err(|_| invalid("请输入无需认证的 HTTP 代理，例如 http://127.0.0.1:7890"))?;
        self.put_target(id, name, endpoint.into())
    }

    pub fn put_target(
        &mut self,
        id: Option<&str>,
        name: &str,
        endpoint: Target,
    ) -> io::Result<String> {
        let name = checked_name(name)?;
        if endpoint.fixed().is_none() && self.migration_pending() {
            return Err(policy::migration_required());
        }
        let index = id.map(|s| self.find(s)).transpose()?;
        let key = name_key(name);
        if matches!(key.as_str(), "直连" | "添加代理")
            && index.is_none_or(|index| self.profiles[index].name != name)
        {
            return Err(invalid("该名称已用于代理菜单，请换一个名称"));
        }
        for other in self.profiles.iter().filter(|p| Some(p.id.as_str()) != id) {
            if name_key(&other.name) == key {
                return Err(invalid("已存在同名代理"));
            }
            if other.endpoint == endpoint {
                return Err(invalid("该代理地址已存在"));
            }
        }
        let id = id
            .map(str::to_owned)
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let profile = Profile {
            id: id.clone(),
            name: name.to_owned(),
            endpoint,
        };
        if index.is_none() && self.profiles.len() >= MAX_PROFILES {
            return Err(invalid("最多可保存 64 个代理"));
        }
        if profile.endpoint.fixed().is_none() && !self.is_per_network() {
            self.migrate_to_network(None)?;
        }
        if let Some(i) = index {
            self.profiles[i] = profile;
        } else {
            self.profiles.push(profile);
        }
        self.sort_profiles();
        Ok(id)
    }
    pub fn remove_profile(&mut self, id: &str) -> io::Result<()> {
        if self.is_per_network() {
            if self.saved_bindings().values().any(|binding| binding == id)
                || self.temporary_bindings().any(|(_, binding)| binding == id)
            {
                return Err(invalid("该代理仍有网络绑定，请先解除或替换"));
            }
            return self.replace_profile(id, None);
        }
        let index = self.find(id)?;
        if self.selected(Scope::Armada) == Some(id) && !integration::external_hooks_supported() {
            return Err(invalid(
                "该代理仍用于 Armada 更新，请先在 Armada 的代理页面解除分配",
            ));
        }
        if SCOPES.into_iter().any(|s| self.selected(s) == Some(id)) {
            return Err(invalid("该代理正在使用，请先解除所有分配"));
        }
        self.profiles.remove(index);
        Ok(())
    }
    fn rule_index(&self, value: &str) -> io::Result<usize> {
        self.bypass
            .iter()
            .position(|v| v == value)
            .ok_or_else(|| invalid("此绕过条目已不存在"))
    }
    pub fn put_bypass(&mut self, old: Option<&str>, value: &str) -> io::Result<String> {
        let normalized = rules::bypass_rule(value)?;
        let index = old.map(|s| self.rule_index(s)).transpose()?;
        if self
            .bypass
            .iter()
            .enumerate()
            .any(|(i, v)| Some(i) != index && *v == normalized)
        {
            return Err(invalid("该绕过条目已存在"));
        }
        let mut next = self.bypass.clone();
        if let Some(i) = index {
            next[i].clone_from(&normalized);
        } else {
            next.push(normalized.clone());
        }
        check_budget(&next)?;
        self.bypass = next;
        Ok(normalized)
    }
    pub fn remove_bypass(&mut self, value: &str) -> io::Result<()> {
        self.bypass.remove(self.rule_index(value)?);
        Ok(())
    }

    pub fn route(&self, scope: Scope) -> io::Result<Route> {
        check_scope(scope)?;
        if self.needs_network(scope)
            || (self.is_per_network() && scope == Scope::Armada && self.broken_armada())
        {
            return Err(invalid("代理解析需要当前网络身份"));
        }
        self.route_for(self.selected(scope))
    }

    fn route_for(&self, id: Option<&str>) -> io::Result<Route> {
        self.route_on(id, None)
    }

    fn route_on(&self, id: Option<&str>, network: Option<&network::Network>) -> io::Result<Route> {
        let Some(id) = id else {
            return Ok(Route::Direct {
                no_proxy: if self.bypass.iter().any(|item| item == "*") {
                    "*".into()
                } else {
                    self.bypass.join(",")
                },
            });
        };
        let target = &self.profiles[self.find(id)?].endpoint;
        if target.fixed().is_none() && self.bypass.iter().any(|v| v == "*") {
            return self.route_for(None);
        }
        let endpoint = match network {
            Some(current) => target.resolve(current).map_err(io::Error::other)?,
            None => target
                .fixed()
                .cloned()
                .ok_or_else(|| invalid("代理解析需要当前网络身份"))?,
        };
        let mut bypass = self.bypass.clone();
        // curl recognizes '*' only when it is the entire no_proxy string.
        let no_proxy = if bypass.iter().any(|item| item == "*") {
            "*".into()
        } else {
            if !bypass.iter().any(|item| item == endpoint.host()) {
                bypass.push(endpoint.host().into());
            }
            bypass.join(",")
        };
        Ok(Route::Http { endpoint, no_proxy })
    }
    fn validate(&self) -> io::Result<()> {
        match (self.proxy_schema, &self.policy) {
            (LEGACY_FORMAT, None)
                if self.assignments.len() == LEGACY_SCOPES.len()
                    && LEGACY_SCOPES
                        .iter()
                        .all(|scope| self.assignments.contains_key(scope)) => {}
            (FORMAT, Some(policy)) if self.assignments.is_empty() => policy.validate()?,
            _ => return Err(invalid("代理配置版本或内容无效")),
        }
        if self.profiles.len() > MAX_PROFILES
            || self
                .armada_update_profile
                .as_ref()
                .is_some_and(|id| Uuid::parse_str(id).is_err())
        {
            return Err(invalid("代理配置版本或内容无效"));
        }
        let mut ids = std::collections::HashSet::new();
        let mut names = std::collections::HashSet::new();
        let mut urls = std::collections::HashSet::new();
        for p in &self.profiles {
            if Uuid::parse_str(&p.id).is_err()
                || !ids.insert(&p.id)
                || checked_name(&p.name)? != p.name
                || !names.insert(name_key(&p.name))
                || !urls.insert(&p.endpoint)
                || (!self.is_per_network() && p.endpoint.fixed().is_none())
            {
                return Err(invalid("代理编号、名称或地址重复或无效"));
            }
        }
        if !self.is_per_network() {
            for scope in LEGACY_SCOPES {
                if let Some(id) = self.selected(scope) {
                    self.find(id)?;
                }
            }
        }
        check_budget(&self.bypass)?;
        let mut rules = std::collections::HashSet::new();
        for item in &self.bypass {
            if rules::bypass_rule(item)? != *item || !rules.insert(item) {
                return Err(invalid("绕过列表有重复或无效的条目"));
            }
        }
        Ok(())
    }
}

fn check_scope(scope: Scope) -> io::Result<()> {
    if scope == Scope::Armada && !integration::external_hooks_supported() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "当前平台不使用 Armada 更新代理",
        ));
    }
    Ok(())
}

fn check_budget(bypass: &[String]) -> io::Result<()> {
    // Leave room for the proxy host and its comma in all derived routes.
    if bypass.len() > MAX_BYPASS || bypass.join(",").len() + MAX_BYPASS_CHARS + 1 > 4096 {
        Err(invalid("绕过列表过长，请减少条目"))
    } else {
        Ok(())
    }
}
