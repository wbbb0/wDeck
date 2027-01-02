//! Firefox extension management belongs to Downloads.
use super::*;
use crate::downloads::firefox::model::{Action, State, Status};

fn label(state: State) -> &'static str {
    if state == State::Connected {
        "已连接"
    } else {
        "未连接"
    }
}

fn settings(s: Status<'_>, available: bool, managed: bool) -> Page {
    let mut p = Page::new("downloads.browser", "Firefox 扩展");
    let connected = s.state == State::Connected;
    p.push(
        Field::new("status", "Firefox")
            .value(label(s.state))
            .note(if !available && !connected && s.reason.is_empty() {
                "未找到 Firefox，请先安装浏览器"
            } else {
                s.reason
            })
            .readonly(),
    );
    if !connected {
        if s.state == State::Repair && managed {
            p.push(Field::new("repair", "修复本机通信").off(s.busy));
        }
        if available && s.published {
            p.push(
                Field::new(
                    "install",
                    if s.state == State::Outdated {
                        "更新扩展"
                    } else {
                        "安装扩展"
                    },
                )
                .note("请在 Firefox 中确认")
                .off(s.busy),
            );
        }
        if available {
            p.push(
                Field::new(
                    "open",
                    if s.firefox_open {
                        "切回 Firefox"
                    } else {
                        "打开 Firefox"
                    },
                )
                .off(s.busy),
            );
        }
    }
    p.push(Field::new("check", "重新检测").off(s.busy));
    p.push(
        Field::new("ask", "下载前确认保存位置")
            .toggle(s.ask_location)
            .off(s.busy),
    );
    p
}

pub(super) fn expired() -> Page {
    Page::new("downloads.expired", "此项已失效").fields([Field::new("back", "返回")])
}

pub(super) fn install_hint(page: &mut Page) {
    if let Some(more) = page.fields.iter_mut().find(|f| f.key == "downloads.more") {
        more.label = "安装 Firefox 扩展或关闭提示".into();
        if let Some(action) = &mut more.footer {
            action.show_hint = true;
        }
    }
}

pub(super) fn menu(page: &mut Page, state: State, hint: bool) {
    page.push(
        Field::new("browser", "Firefox 扩展")
            .jump()
            .value(label(state)),
    );
    if hint {
        page.push(Field::new("hide-install-hint", "不再提示安装 Firefox 扩展"));
    }
}

impl Core {
    pub(super) fn show_install_hint(&self, status: &Status<'_>) -> bool {
        status.install_hint && self.has_application(downloads::firefox::APP)
    }

    pub(super) fn browser_settings_page(&self) -> Page {
        settings(
            self.browser_downloads.status(),
            self.has_application(downloads::firefox::APP),
            self.managed && !crate::enabled("WDECK_TRIAL"),
        )
    }
    pub(super) fn browser_setting_field(
        &mut self,
        role: Role,
        key: &str,
        value: &str,
    ) -> Result<()> {
        let action = match key {
            "install" => Action::Install,
            "open" => Action::Open,
            "repair" => Action::Repair,
            "check" => Action::Check,
            "ask" => Action::AskLocation(value == "true"),
            _ => return Ok(()),
        };
        self.browser_action(role, action)?;
        self.render_page(role)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn firefox_ui_fixture() -> Result<()> {
        let list = Page::download_list("", ["下载中 (0)", "已完成 (0)"], 0);
        let connected = settings(
            Status {
                state: State::Connected,
                ask_location: true,
                ..Default::default()
            },
            true,
            true,
        );
        let mut hint = list.clone();
        install_hint(&mut hint);
        assert!(!same_list(&list, &hint));
        assert_eq!(hint.fields.len(), list.fields.len());
        let mut more = Page::new("downloads.more", "更多").style(Style::Menu);
        more.push(Field::new("settings", "下载设置").jump());
        menu(&mut more, State::Waiting, true);
        assert!(more.accepts(more.revision, "hide-install-hint", ""));
        let mut normal = Page::new("downloads.more", "更多").style(Style::Menu);
        menu(&mut normal, State::Waiting, false);
        assert!(!normal.accepts(normal.revision, "hide-install-hint", ""));
        assert!(normal.accepts(normal.revision, "browser", ""));
        if let Some(path) = std::env::var_os("WD_FIREFOX_PAGES") {
            let waiting = settings(
                Status {
                    state: State::Waiting,
                    published: true,
                    ..Default::default()
                },
                true,
                true,
            );
            let outdated = settings(
                Status {
                    state: State::Outdated,
                    published: true,
                    firefox_open: true,
                    reason: "请更新 Firefox 扩展",
                    ..Default::default()
                },
                true,
                true,
            );
            let pages = serde_json::json!({
                "list": list, "settings": connected,
                "hint":hint, "more":more, "waiting":waiting, "outdated":outdated,
            });
            std::fs::write(path, serde_json::to_vec(&pages)?)?;
        }
        Ok(())
    }

    #[test]
    fn connection_and_diagnostics_follow_browser_and_release_availability() {
        for state in [
            State::Waiting,
            State::Connected,
            State::Outdated,
            State::Repair,
        ] {
            for published in [false, true] {
                for available in [false, true] {
                    let page = settings(
                        Status {
                            state,
                            published,
                            firefox_open: true,
                            ..Default::default()
                        },
                        available,
                        true,
                    );
                    let connected = state == State::Connected;
                    assert_eq!(
                        page.field("status").unwrap().value,
                        if connected { "已连接" } else { "未连接" }
                    );
                    for key in ["enable", "disable", "release", "mode", "show", "rules"] {
                        assert!(page.field(key).is_none());
                    }
                    assert_eq!(
                        page.field("install").is_some(),
                        available && published && !connected
                    );
                    assert_eq!(page.field("open").is_some(), available && !connected);
                    assert_eq!(page.field("repair").is_some(), state == State::Repair);
                    assert!(page.accepts(page.revision, "check", ""));
                }
            }
        }
    }

    #[test]
    fn missing_registration_does_not_grant_repairs_outside_managed_sessions() {
        let page = settings(
            Status {
                state: State::Repair,
                ..Default::default()
            },
            true,
            false,
        );
        assert!(page.field("repair").is_none());
        assert!(page.accepts(page.revision, "ask", "true"));
        assert!(page.accepts(page.revision, "check", ""));
    }
}
