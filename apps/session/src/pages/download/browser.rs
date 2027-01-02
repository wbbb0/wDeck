//! Settings and Downloads share the same Firefox settings and permissions.
use super::*;
use crate::downloads::firefox::model::{rule_url, Action, Rule, State, Status};

const RULE_LIMIT: usize = 1024;

impl Pages {
    pub(crate) fn reviewing_download_rule(&self) -> bool {
        self.browser_rule_drafts.contains_key(&DOWNLOADS)
    }
}

pub(in crate::pages) fn rule_editor(page: &Page, key: &str, limit: usize) -> bool {
    page.id == "downloads.rules" && key == "rule-url" && limit == RULE_LIMIT
}

impl Screen {
    pub(crate) fn shared_settings(self) -> bool {
        matches!(
            self,
            Self::Settings
                | Self::Browser
                | Self::DisableBrowser
                | Self::Rules
                | Self::ReviewRule
                | Self::Rule(_)
        )
    }

    // Settings keeps a single typed Downloads route. Its transient subpages
    // must return inside that route before the client pops the category.
    pub(in crate::pages) fn settings_parent(self) -> Option<(Self, String)> {
        Some(match self {
            Self::Browser => (Self::Settings, "browser".into()),
            Self::DisableBrowser => (Self::Browser, "disable".into()),
            Self::Rules => (Self::Browser, "rules".into()),
            Self::ReviewRule => (Self::Rules, "rule-url".into()),
            Self::Rule(id) => (Self::Rules, format!("rule.{id}")),
            _ => return None,
        })
    }
}

fn label(state: State) -> &'static str {
    match state {
        State::Disabled => "未设置",
        State::Waiting => "等待连接",
        State::Connected => "已连接",
        State::Outdated => "需要更新",
        State::Repair => "需要修复",
    }
}

fn settings(s: Status<'_>, rules: usize) -> Page {
    let mut p = Page::new("downloads.browser", "浏览器下载");
    p.push(
        Field::new("status", "Firefox")
            .value(label(s.state))
            .note(s.reason)
            .readonly(),
    );
    let disabled = s.state == State::Disabled;
    if disabled {
        p.push(Field::new("enable", "注册助手").off(s.busy));
    }
    if !s.published {
        let release = Field::new("release", "扩展尚未发布").readonly();
        p.push(if disabled {
            release.note("已有扩展可在注册助手后连接。")
        } else {
            release
        });
    } else if !disabled && s.state != State::Connected {
        p.push(Field::new("install", "安装或更新扩展").off(s.busy));
    }
    if disabled {
        return p;
    }
    if s.state != State::Connected {
        p.push(Field::new("open", "打开 Firefox").off(s.busy));
    }
    p.push(Field::new("check", "重新检测").off(s.busy));
    if matches!(s.state, State::Waiting | State::Repair) {
        p.push(Field::new("repair", "修复助手").off(s.busy));
    }
    p.push(
        Field::new("show", "显示 Firefox 下载")
            .toggle(s.show)
            .off(s.busy)
            .unavailable_if(!s.show && !s.can_show, "请在 Firefox 中允许扩展访问下载"),
    );
    if s.can_capture || s.mode != 0 || rules != 0 {
        p.push(
            Field::new("mode", "用 wDeck 下载")
                .choice(["关闭", "每次询问", "自动"], s.mode)
                .note("仅适用于 Firefox 右键菜单中的已授权直链。")
                .off(s.busy)
                .unavailable_if(!s.can_capture, "请连接支持此功能的扩展"),
        );
        if s.mode != 0 {
            p.push(
                Field::new("ask", "下载前确认保存位置")
                    .toggle(s.ask_location)
                    .off(s.busy || !s.can_capture),
            );
        }
        p.push(
            Field::new("rules", "直链规则")
                .child()
                .value(rules.to_string())
                .off(s.busy),
        );
    }
    p.push(Field::new("disable", "停用助手").danger().off(s.busy));
    p
}

pub(super) fn expired() -> Page {
    Page::new("downloads.expired", "此项已失效").fields([Field::new("back", "返回")])
}

fn review(url: &str) -> Page {
    let mut p = Page::new("downloads.review-rule", "允许 wDeck 重复请求？")
        .note("请确认文件可匿名重复下载，仅授权同源页面的这条直链。");
    p.path("url", "直链", std::path::Path::new(url));
    p.confirmation(
        Field::new("back", "取消"),
        Field::new("ok", "授权并添加"),
        Emphasis::Warning,
    )
}

fn rules_page(rules: &[Rule], editable: bool) -> Page {
    let mut p = Page::new("downloads.rules", "直链规则")
        .note("添加后，请在 Firefox 的 wDeck 扩展中允许访问对应网站。");
    p.push(
        Field::new("rule-url", "添加公开直链")
            .edit(RULE_LIMIT)
            .note("输入完整链接，不能带查询参数或登录信息。")
            .off(!editable),
    );
    for rule in rules {
        p.push(
            Field::new(format!("rule.{}", rule.id), &rule.origin)
                .child()
                .note(&rule.url)
                .value(if rule.enabled {
                    "已启用"
                } else {
                    "已停用"
                }),
        );
    }
    p
}

impl Core {
    pub(super) fn browser_settings_link(&self) -> Field {
        Field::new("browser", "浏览器下载").child().value(format!(
            "Firefox · {}",
            label(self.browser_downloads.status().state)
        ))
    }

    pub(super) fn browser_settings_page(&self, role: Role, screen: Screen) -> Page {
        let b = &self.browser_downloads;
        let s = b.status();
        match screen {
            Screen::Browser => settings(s, b.rules().len()),
            Screen::DisableBrowser if s.state != State::Disabled && !s.busy => confirm(
                "停用 Firefox 助手？",
                "将停止接收浏览器下载。Firefox 中的扩展和已有下载会保留。",
                "停用",
            ),
            Screen::Rules => rules_page(b.rules(), !s.busy && s.can_capture),
            Screen::ReviewRule if s.can_capture && !s.busy => self
                .pages
                .browser_rule_drafts
                .get(&role)
                .map_or_else(expired, |url| review(url)),
            Screen::Rule(id) => {
                let Some(rule) = b.rules().iter().find(|r| r.id == id) else {
                    return expired();
                };
                let mut p = Page::new(format!("downloads.rule.{id}"), "直链规则");
                p.path("origin", "页面来源", std::path::Path::new(&rule.origin));
                p.path("url", "允许重复请求的链接", std::path::Path::new(&rule.url));
                p.push(
                    Field::new("enabled", "启用规则")
                        .toggle(rule.enabled)
                        .off(s.busy || !rule.enabled && !s.can_capture),
                );
                p.push(Field::new("remove", "移除规则").danger().off(s.busy));
                p
            }
            _ => expired(),
        }
    }

    pub(super) fn browser_setting_field(
        &mut self,
        role: Role,
        screen: Screen,
        key: &str,
        value: &str,
    ) -> Result<()> {
        let action = match (screen, key) {
            (Screen::Browser, "enable") => Action::Enable,
            (Screen::Browser, "install") => Action::Install,
            (Screen::Browser, "open") => Action::Open,
            (Screen::Browser, "repair") => Action::Repair,
            (Screen::Browser, "check") => Action::Check,
            (Screen::Browser, "disable") => {
                return self.push(role, View::Download(Screen::DisableBrowser))
            }
            (Screen::DisableBrowser, "ok") => Action::Disable,
            (Screen::Browser, "show") => Action::Show(value == "true"),
            (Screen::Browser, "mode") => Action::Mode(value.parse()?),
            (Screen::Browser, "ask") => Action::AskLocation(value == "true"),
            (Screen::Browser, "rules") => return self.push(role, View::Download(Screen::Rules)),
            (Screen::Rules, "rule-url") => {
                let Ok(url) = rule_url(value.trim()) else {
                    self.inform("请输入不含登录信息、查询参数或片段的公开直链");
                    return Ok(());
                };
                self.pages.browser_rule_drafts.insert(role, url);
                let result = self.push(role, View::Download(Screen::ReviewRule));
                if result.is_err() {
                    self.pages.browser_rule_drafts.remove(&role);
                }
                return result;
            }
            (Screen::Rules, row) => {
                let Some(id) = row.strip_prefix("rule.").and_then(|v| v.parse().ok()) else {
                    return Ok(());
                };
                return self.push(role, View::Download(Screen::Rule(id)));
            }
            (Screen::ReviewRule, "ok") => {
                let Some(url) = self.pages.browser_rule_drafts.get(&role) else {
                    return self.render_page(role);
                };
                Action::AddRule(url.clone())
            }
            (Screen::Rule(id), "enabled") => Action::ToggleRule(id, value == "true"),
            (Screen::Rule(id), "remove") => Action::RemoveRule(id),
            _ => return Ok(()),
        };
        self.browser_action(role, action)?;
        if matches!(key, "ok" | "remove") {
            self.download_back(role, screen)
        } else {
            self.render_page(role)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn firefox_ui_fixture() -> Result<()> {
        use crate::downloads::firefox::model::{Intent, Task, TaskState};
        let task = Task {
            id: Uuid::new_v4(),
            name: "冰川地图高清材质包.zip".into(),
            revision: 7,
            received: 128 << 20,
            total: Some(512 << 20),
            speed: 8 << 20,
            pause: true,
            cancel: true,
            ..Default::default()
        };
        let offline = Task {
            id: Uuid::new_v4(),
            name: "深海探险.7z".into(),
            revision: 9,
            received: 55000,
            offline: true,
            ..Default::default()
        };
        let done = Task {
            id: Uuid::new_v4(),
            name: "山谷之旅.rar".into(),
            revision: 12,
            state: TaskState::Completed,
            exists: true,
            locate: true,
            received: 380 << 20,
            ..Default::default()
        };
        let rule = Rule {
            id: Uuid::new_v4(),
            enabled: true,
            origin: "https://example.org".into(),
            url: "https://example.org/releases/maps/northern-sky.zip".into(),
        };
        let intent = Intent {
            id: Uuid::new_v4(),
            name: "northern-sky.zip".into(),
            origin: rule.origin.clone(),
        };
        let mut list =
            Page::download_list(speed(task.speed), ["下载中 (3) · 需处理", "已完成 (1)"], 0);
        list.push(firefox::intent_row(&intent));
        list.push(firefox::row(&task));
        list.push(firefox::row(&offline));
        let mut history = Page::download_list("", ["下载中 (3) · 需处理", "已完成 (1)"], 1);
        history.push(firefox::row(&done));
        let settings = settings(
            Status {
                state: State::Connected,
                show: true,
                can_show: true,
                mode: 2,
                can_capture: true,
                ask_location: true,
                ..Default::default()
            },
            1,
        );
        let rules = rules_page(std::slice::from_ref(&rule), true);
        assert!(rules.accepts(rules.revision, "rule-url", &rule.url));
        assert!(list.accepts(list.revision, &format!("firefox.{}", task.id), "quick"));
        if let Some(path) = std::env::var_os("WD_FIREFOX_PAGES") {
            let pages = serde_json::json!({
                "list": list, "history": history, "settings": settings, "rules": rules,
                "review": review(&rule.url),
                "detail": firefox::task_page(&task, TaskPage::Detail),
                "completed": firefox::task_page(&done, TaskPage::Detail),
                "pause": firefox::task_page(&task, TaskPage::Pause),
            });
            std::fs::write(path, serde_json::to_vec(&pages)?)?;
        }
        Ok(())
    }

    #[test]
    fn unpublished_extension_still_accepts_registration_but_never_installation() {
        let first = settings(Status::default(), 0);
        assert!(first.accepts(first.revision, "enable", ""));
        assert_eq!(first.field("release").unwrap().label, "扩展尚未发布");
        assert!(first.field("install").is_none());
        let waiting = settings(
            Status {
                state: State::Waiting,
                reason: "等待扩展连接",
                ..Default::default()
            },
            0,
        );
        assert_eq!(waiting.field("status").unwrap().detail, "等待扩展连接");
        for key in ["open", "check", "repair", "disable"] {
            assert!(waiting.accepts(waiting.revision, key, ""));
        }
        assert!(!waiting.accepts(waiting.revision, "show", "true"));
        assert!(waiting.field("mode").is_none() && waiting.field("install").is_none());
        let published = settings(
            Status {
                state: State::Outdated,
                published: true,
                ..Default::default()
            },
            0,
        );
        assert!(published.accepts(published.revision, "install", ""));
        assert!(published.field("release").is_none());
    }

    #[test]
    fn download_visibility_is_independent_from_capture_and_rule_management() {
        let page = settings(
            Status {
                state: State::Connected,
                can_capture: true,
                mode: 1,
                ..Default::default()
            },
            2,
        );
        assert!(!page.accepts(page.revision, "show", "true"));
        assert!(page.accepts(page.revision, "mode", "2"));
        assert!(!page.accepts(page.revision, "mode", "3"));
        assert!(page.accepts(page.revision, "ask", "true"));
        assert!(page.accepts(page.revision, "rules", ""));
        let offline = settings(
            Status {
                state: State::Waiting,
                show: true,
                mode: 2,
                ..Default::default()
            },
            2,
        );
        assert!(offline.accepts(offline.revision, "show", "false"));
        assert!(!offline.accepts(offline.revision, "mode", "1"));
        assert!(offline.accepts(offline.revision, "rules", ""));
        for view in [page, offline] {
            assert_eq!(view.field("rules").unwrap().control, Control::Link);
            assert_eq!(view.field("check").unwrap().control, Control::Action);
        }
    }

    #[test]
    fn rule_confirmation_includes_the_entire_canonical_link_and_starts_on_cancel() {
        let link = format!("https://example.org/{}/game.zip", "a".repeat(135));
        let page = review(&link);
        let shown = page
            .fields
            .iter()
            .filter(|f| f.key.starts_with("url-"))
            .map(|f| format!("{}{}", f.detail, f.value))
            .collect::<String>();
        assert_eq!(shown, link);
        assert_eq!(page.cursor, "back");
        assert!(page.accepts(page.revision, "ok", ""));
        assert!(!page.accepts(page.revision, "ok", "another link"));
    }
}
