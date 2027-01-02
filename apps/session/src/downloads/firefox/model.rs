//! Browser transfers are observations, never owners of a wDeck write permit.
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) enum State {
    #[default]
    Waiting,
    Connected,
    Outdated,
    Repair,
}

#[derive(Default)]
pub(crate) struct Status<'a> {
    pub state: State,
    pub reason: &'a str,
    pub published: bool,
    pub install_hint: bool,
    pub firefox_open: bool,
    pub busy: bool,
    pub show: bool,
    pub can_show: bool,
    pub mode: usize,
    pub can_capture: bool,
    pub ask_location: bool,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) enum TaskState {
    #[default]
    Running,
    Paused,
    Interrupted,
    Completed,
    Cancelled,
}

#[derive(Default, Clone)]
pub(crate) struct Task {
    pub id: Uuid,
    pub generation: u64,
    pub revision: u64,
    pub name: String,
    pub state: TaskState,
    pub offline: bool,
    pub pending: bool,
    pub received: u64,
    pub total: Option<u64>,
    pub speed: u64,
    pub pause: bool,
    pub resume: bool,
    pub cancel: bool,
    pub locate: bool,
    pub exists: bool,
    pub error: Option<String>,
}
#[derive(Default, Clone, Serialize, Deserialize)]
pub(crate) struct Rule {
    pub id: Uuid,
    pub origin: String,
    pub url: String,
    pub enabled: bool,
}
#[derive(Default, Clone)]
pub(crate) struct Intent {
    pub id: Uuid,
    pub name: String,
    pub origin: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Action {
    HideInstallHint,
    Install,
    Open,
    Check,
    Repair,
    Show(bool),
    Mode(usize),
    AskLocation(bool),
    Pause(Uuid),
    Resume(Uuid),
    Cancel(Uuid),
    Locate(Uuid),
    Forget(Uuid),
    Import(Uuid),
    Patch(Uuid),
    AddRule(String),
    ToggleRule(Uuid, bool),
    RemoveRule(Uuid),
    Recover(Uuid),
    Discard(Uuid),
}

pub(crate) fn rule_url(input: &str) -> Result<String> {
    let text = input.trim();
    ensure!(
        text.len() <= 1024 && !text.chars().any(|c| c.is_control() || c == '\\'),
        "请输入完整直链"
    );
    let url = url::Url::parse(text)?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some()
            && url.port() != Some(0)
            && url.username().is_empty()
            && url.password().is_none()
            && !text.contains('@')
            && url.query().is_none()
            && url.fragment().is_none()
            && !url.path().ends_with('/')
            && !url.path().contains(';')
            && url.as_str().len() <= 1024,
        "只允许不含凭据、查询或片段的公开文件直链"
    );
    Ok(url.into())
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Settings {
    pub enabled: Option<bool>,
    pub grant: Uuid,
    pub show: bool,
    pub mode: usize,
    pub ask_location: bool,
    pub rules: Vec<Rule>,
    pub hidden: Vec<(Uuid, Uuid, super::native::Key)>,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: None,
            grant: Uuid::new_v4(),
            show: false,
            mode: 0,
            ask_location: false,
            rules: Vec::new(),
            hidden: Vec::new(),
        }
    }
}
impl Settings {
    pub(super) fn allows(&self, url: &str, origin: &str) -> bool {
        self.enabled == Some(true)
            && self.mode > 0
            && self
                .rules
                .iter()
                .any(|r| r.enabled && r.url == url && r.origin == origin)
    }
    pub(super) fn apply(&mut self, a: Action) -> Result<()> {
        use Action::*;
        match a {
            Show(value) => {
                if self.show != value {
                    self.grant = Uuid::new_v4();
                    self.hidden.clear();
                    self.show = value;
                }
            }
            Mode(index) if index <= 2 => self.mode = index,
            AskLocation(value) => self.ask_location = value,
            AddRule(text) => {
                let url = rule_url(&text)?;
                ensure!(
                    self.rules.len() < 12
                        && self.rules.iter().map(|r| r.url.len()).sum::<usize>() + url.len()
                            <= 8192,
                    "已达到规则上限"
                );
                ensure!(!self.rules.iter().any(|r| r.url == url), "规则已存在");
                let origin = url::Url::parse(&url)?.origin().ascii_serialization();
                self.rules.push(Rule {
                    id: Uuid::new_v4(),
                    origin,
                    url,
                    enabled: true,
                })
            }
            ToggleRule(id, on) => {
                if let Some(rule) = self.rules.iter_mut().find(|r| r.id == id) {
                    rule.enabled = on
                }
            }
            RemoveRule(id) => self.rules.retain(|r| r.id != id),
            _ => anyhow::bail!("Firefox 扩展设置已失效"),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rules_are_exact_opt_in_and_same_origin() {
        for bad in [
            "https://user:a@example.org/file",
            "https://example.org/a?token=1",
            "https://example.org/a#b",
            "https://example.org/",
            "file:///tmp/test",
            "https://example.org:0/foo",
            "https://example.org/a;b",
        ] {
            assert!(rule_url(bad).is_err());
        }
        let mut p = Settings {
            enabled: Some(true),
            ..Default::default()
        };
        let link = "https://example.org:444/foo.zip";
        p.apply(Action::AddRule(link.into())).unwrap();
        assert!(!p.allows(link, "https://example.org:444"));
        p.apply(Action::Mode(2)).unwrap();
        assert!(p.allows(link, "https://example.org:444"));
        assert!(!p.allows(link, "https://example.org"));
        assert!(!p.allows(
            "https://example.org:444/foo.zip2",
            "https://example.org:444"
        ));
        p.apply(Action::ToggleRule(p.rules[0].id, false)).unwrap();
        assert!(!p.allows(link, "https://example.org:444"));
    }
}
