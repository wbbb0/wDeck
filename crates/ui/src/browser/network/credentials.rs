use super::*;

pub(super) struct PasswordPrompt {
    key: String,
    query: NetworkQuery,
}

impl PasswordPrompt {
    pub(super) fn is_probe(&mut self) -> bool {
        matches!(self.query, NetworkQuery::Probe { .. })
    }
}

pub(super) struct AccessIssue {
    pub path: RemotePath,
    error: NetworkError,
    login_attempt: bool,
}

impl AccessIssue {
    fn authentication(&self) -> bool {
        matches!(self.error, NetworkError::Password | NetworkError::Vault)
    }

    fn message(&self, item: &NetworkSummary) -> &'static str {
        match self.error {
            NetworkError::Password if self.login_attempt => "登录未通过，请重新输入密码",
            NetworkError::Password if item.blocked => "自动登录已暂停，请手动重新登录",
            NetworkError::Password => "连接需要密码",
            error => error.message(),
        }
    }
}

pub(super) fn status(item: &NetworkSummary) -> &'static str {
    if item.blocked {
        "需要手动登录"
    } else if item.saved {
        "已保存密码"
    } else if item.remembered {
        "仅本次会话"
    } else if item.info.endpoint.user.is_empty() {
        "访客登录"
    } else {
        "未保存密码"
    }
}

impl Network {
    pub(super) fn current(&self, path: &RemotePath) -> Option<&NetworkSummary> {
        self.find(&path.key)
            .filter(|item| item.info.revision == path.revision)
    }

    pub(super) fn manage_target(&self, info: &ConnectionInfo) -> RemotePath {
        self.path
            .clone()
            .filter(|p| p.key == info.key && p.revision == info.revision)
            .unwrap_or_else(|| info.root())
    }

    pub(super) fn challenge(&mut self, c: &mut Context, query: NetworkQuery) {
        let key = format!("net-password.{}", SERIAL.fetch_add(1, Ordering::Relaxed));
        let title = match &query {
            NetworkQuery::Authenticate { path, .. } => {
                let Some(item) = self.current(path) else {
                    return;
                };
                format!(
                    "连接密码 · {} · {}",
                    item.info.label,
                    identity(&item.info.endpoint)
                )
            }
            _ => "连接密码".into(),
        };
        c.edit(&key, &title, "", 255, true);
        self.challenge = Some(PasswordPrompt { key, query });
    }

    pub(super) fn submit_password(&mut self, c: &mut Context, key: &str, password: String) {
        if let Some(prompt) = self.challenge.take_if(|p| p.key == key) {
            let path = match &prompt.query {
                NetworkQuery::Authenticate { path, .. } => Some(path),
                NetworkQuery::Probe { configuration, .. } => configuration.as_ref(),
                _ => None,
            };
            if path.is_some_and(|path| self.current(path).is_none()) {
                self.error = NetworkError::Changed.message().into();
                return;
            }
            self.query(c, prompt.query, Some(password));
        }
    }

    pub(super) fn prompt_login(&mut self, c: &mut Context, path: RemotePath, picker: bool) {
        let Some(item) = self.current(&path) else {
            self.error = NetworkError::Changed.message().into();
            return;
        };
        if item.info.endpoint.user.is_empty() {
            self.change_account(c, &path, picker);
            return;
        }
        let remember = item.info.save_password;
        self.challenge(c, NetworkQuery::Authenticate { path, remember });
    }

    pub(super) fn change_account(&mut self, c: &mut Context, path: &RemotePath, picker: bool) {
        if picker {
            c.message("可在文件管理的连接菜单中更换账号");
        } else if let Some(item) = self.current(path) {
            let focus = if item.info.endpoint.user.is_empty() {
                "account"
            } else {
                "user"
            };
            self.edit(c, item.info.clone(), false);
            self.panel.locate(focus);
        }
    }

    fn check_permissions(&self, c: &mut Context, path: &RemotePath) {
        let Some(item) = self.current(path) else {
            return;
        };
        let ep = &item.info.endpoint;
        let share = match &ep.protocol {
            NetworkProtocol::Smb { share, .. } => share.as_str(),
            _ => "",
        };
        let mut folder = ep.base.clone();
        folder.extend(path.parts.iter().cloned());
        let location = std::iter::once(ep.host.as_str())
            .chain(std::iter::once(share).filter(|s| !s.is_empty()))
            .chain(folder.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join("/");
        let page = Page::new("network-permissions", "检查共享权限")
            .style(Style::Dialog)
            .note(format!(
                "请在服务器上核对 {} 对 {location} 的读取权限。",
                identity(ep),
            ));
        c.show(page.fields([Field::new("login-cancel", "关闭").cancel()]));
    }

    pub(super) fn confirm_forget(&mut self, c: &mut Context, path: RemotePath) {
        let Some(item) = self.current(&path) else {
            self.error = NetworkError::Changed.message().into();
            return;
        };
        let page = Page::new("network-forget-password", "忘记密码？")
            .style(Style::Confirm)
            .note(format!(
                "清除「{}」在此设备保存的密码及本次会话。待处理的下载需要重新登录。",
                item.info.label,
            ));
        self.forget = Some(path);
        c.show(page.fields([
            Field::new("login-cancel", "取消").cancel(),
            Field::new("login-confirm-forget", "忘记密码").confirm(Emphasis::Danger),
        ]));
    }

    pub(super) fn finish_forget(&mut self, c: &mut Context, confirmed: bool) {
        let Some(path) = self.forget.take() else {
            return;
        };
        if !confirmed {
            return;
        }
        if let Some(item) = self.current(&path) {
            send(
                c,
                NetworkCommand::Forget {
                    browser: self.browser,
                    path: item.info.root(),
                },
            );
            self.issue = None;
            if self.path.as_ref().is_some_and(|p| p.key == path.key) {
                self.clear_entries();
                self.page = 0;
                self.error = "请在连接菜单中重新登录，或重新连接".into();
            } else {
                self.error.clear();
            }
        }
    }

    pub(super) fn access_failed(
        &mut self,
        c: &mut Context,
        path: RemotePath,
        error: NetworkError,
        login_attempt: bool,
        picker: bool,
        visible: bool,
    ) {
        let issue = AccessIssue {
            path: path.clone(),
            error,
            login_attempt,
        };
        self.error = self
            .current(&path)
            .map_or_else(|| error.message(), |item| issue.message(item))
            .into();
        if self.path.as_ref() == Some(&path) {
            self.clear_entries();
            self.page = 0;
        }
        self.issue = Some(issue);
        if !login_attempt && error == NetworkError::Password && visible && c.active && !c.busy() {
            self.prompt_login(c, path, picker);
        }
    }

    pub(super) fn recovery(&self, page: &mut Page, picker: bool) {
        let Some(issue) = self.issue.as_ref().filter(|_| self.pending.is_none()) else {
            return;
        };
        let Some(item) = self.current(&issue.path) else {
            return;
        };
        if issue.error == NetworkError::Denied {
            page.push(action("issue-check", "检查权限"));
            page.push(change_account_entry("issue-account", picker));
        }
        if issue.error == NetworkError::Vault && !item.info.endpoint.user.is_empty() {
            page.push(action("issue-session", "仅本次使用"));
        } else if (issue.authentication() || issue.login_attempt || item.blocked)
            && !item.info.endpoint.user.is_empty()
        {
            page.push(action("issue-login", "重新输入密码"));
        } else if self.path.is_some() {
            page.push(action("retry", "重新连接"));
        }
        page.push(action("issue-manage", "管理连接").menu());
    }

    pub(super) fn issue_action(&mut self, c: &mut Context, key: &str, picker: bool) {
        let Some(path) = self.issue.as_ref().map(|issue| issue.path.clone()) else {
            return;
        };
        match key {
            "issue-login" => self.prompt_login(c, path, picker),
            "issue-session" => {
                if self.current(&path).is_some() {
                    self.challenge(
                        c,
                        NetworkQuery::Authenticate {
                            path,
                            remember: false,
                        },
                    );
                }
            }
            "issue-account" => self.change_account(c, &path, picker),
            "issue-check" => self.check_permissions(c, &path),
            "issue-manage" => self.manage(c, &path.key, picker),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejected_saved_password_and_access_denial_have_different_actions() {
        let info = ConnectionInfo {
            key: "nas".into(),
            revision: 1,
            endpoint: Endpoint {
                user: "user".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let path = info.root();
        let mut network = Network {
            catalog: Some(vec![NetworkSummary {
                info,
                connected: false,
                remembered: false,
                saved: true,
                blocked: true,
                busy: false,
            }]),
            issue: Some(AccessIssue {
                path,
                error: NetworkError::Password,
                login_attempt: false,
            }),
            ..Default::default()
        };
        let mut page = Page::default();
        network.recovery(&mut page, false);
        assert_eq!(page.fields[0].key, "issue-login");
        assert!(page.field("issue-account").is_none());
        network.issue.as_mut().unwrap().error = NetworkError::Denied;
        network.catalog.as_mut().unwrap()[0].blocked = false;
        let mut page = Page::default();
        network.recovery(&mut page, false);
        assert_eq!(page.fields[0].key, "issue-check");
        assert_eq!(page.field("issue-account").unwrap().control, Control::Jump);
        assert_eq!(page.field("issue-manage").unwrap().control, Control::Menu);
        let mut picker_page = Page::default();
        network.recovery(&mut picker_page, true);
        assert_eq!(
            picker_page.field("issue-account").unwrap().control,
            Control::Action
        );
        assert!(page.field("issue-login").is_none());
        network.catalog.as_mut().unwrap()[0].blocked = true;
        let mut page = Page::default();
        network.recovery(&mut page, false);
        assert!(page.field("issue-check").is_some());
        assert!(page.field("issue-login").is_some());
        network.issue.as_mut().unwrap().error = NetworkError::Vault;
        let mut page = Page::default();
        network.recovery(&mut page, false);
        assert_eq!(page.fields[0].key, "issue-session");
    }
}
