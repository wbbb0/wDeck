use super::*;

pub(super) struct PasswordPrompt {
    key: String,
    query: NetworkQuery,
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

fn login_page(item: &NetworkSummary, issue: Option<&AccessIssue>) -> Page {
    let info = &item.info;
    let title = match issue {
        Some(issue) if item.saved || issue.login_attempt => "重新输入连接密码",
        Some(_) => "连接登录",
        None => "修改登录信息",
    };
    let mut page = Page::new("network-login", title)
        .style(Style::Dialog)
        .note(format!("{}  ·  {}", info.label, identity(&info.endpoint)));
    if let Some(issue) = issue {
        page.error = issue.message(item).into();
    }
    let session_note = if item.saved {
        "保留已保存的密码"
    } else {
        "会话结束后清除"
    };
    page.push(action("password-session", "仅本次使用").note(session_note));
    page.push(action("password-save", "记住密码").note("验证成功后保存到此设备"));
    page.push(action("login-forget", "忘记密码"));
    page.push(Field::new("login-cancel", "取消").cancel());
    page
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
        c.edit(&key, "连接密码", "", 255, true);
        self.challenge = Some(PasswordPrompt { key, query });
    }

    pub(super) fn submit_password(&mut self, c: &mut Context, key: &str, password: String) {
        if let Some(prompt) = self.challenge.take_if(|p| p.key == key) {
            if matches!(&prompt.query, NetworkQuery::Authenticate { path, .. } if self.current(path).is_none())
            {
                self.error = NetworkError::Changed.message().into();
                return;
            }
            self.query(c, prompt.query, Some(password));
        }
    }

    pub(super) fn login_modes(&mut self, c: &mut Context, path: RemotePath, picker: bool) {
        let Some(item) = self.current(&path) else {
            self.error = NetworkError::Changed.message().into();
            return;
        };
        if item.info.endpoint.user.is_empty() {
            self.change_account(c, &path, picker);
            return;
        }
        let issue = self.issue.as_ref().filter(|issue| issue.path == path);
        let page = login_page(item, issue);
        self.login = Some(path);
        c.show(page);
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
        let NetworkProtocol::Smb { share, .. } = &ep.protocol;
        let mut folder = ep.base.clone();
        folder.extend(path.parts.iter().cloned());
        let location = std::iter::once(ep.host.as_str())
            .chain(std::iter::once(share.as_str()).filter(|s| !s.is_empty()))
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
        self.login = Some(path);
        c.show(page.fields([
            Field::new("login-cancel", "取消").cancel(),
            Field::new("login-confirm-forget", "忘记密码").confirm(Emphasis::Danger),
        ]));
    }

    pub(super) fn login_action(&mut self, c: &mut Context, key: &str) {
        let Some(path) = self.login.take() else {
            return;
        };
        match key {
            "password-session" | "password-save" => {
                if self.current(&path).is_some() {
                    self.challenge(
                        c,
                        NetworkQuery::Authenticate {
                            path,
                            remember: key == "password-save",
                        },
                    );
                }
            }
            "login-forget" => self.confirm_forget(c, path),
            "login-confirm-forget" => {
                if let Some(item) = self.current(&path) {
                    send(c, NetworkCommand::Forget(item.info.root()));
                    self.issue = None;
                    if self.path.as_ref().is_some_and(|p| p.key == path.key) {
                        self.entries.clear();
                        self.snapshot = 0;
                        self.page = 0;
                        self.error = "请在连接菜单中重新登录，或重新连接".into();
                    } else {
                        self.error.clear();
                    }
                }
            }
            _ => {}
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
            self.entries.clear();
            self.snapshot = 0;
            self.page = 0;
        }
        self.issue = Some(issue);
        if !login_attempt && error == NetworkError::Password && visible && c.active && !c.busy() {
            self.login_modes(c, path, picker);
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
            page.push(action(
                "issue-account",
                if picker {
                    "在文件管理中更换账号"
                } else {
                    "更换账号"
                },
            ));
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
        page.push(action("issue-manage", "管理连接"));
    }

    pub(super) fn issue_action(&mut self, c: &mut Context, key: &str, picker: bool) {
        let Some(path) = self.issue.as_ref().map(|issue| issue.path.clone()) else {
            return;
        };
        match key {
            "issue-login" => self.login_modes(c, path, picker),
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
    fn session_is_first_and_persistence_requires_an_explicit_choice() {
        let item = NetworkSummary {
            info: ConnectionInfo::default(),
            connected: false,
            remembered: false,
            saved: true,
            blocked: false,
            busy: false,
        };
        let page = login_page(&item, None);
        assert_eq!(page.fields[0].key, "password-session");
        assert_eq!(page.fields[1].key, "password-save");
        assert_eq!(page.fields[2].key, "login-forget");
        assert_eq!(page.fields[3].key, "login-cancel");
        assert_eq!(page.fields[0].detail, "保留已保存的密码");
        assert!(page.fields.iter().all(|field| field.value.is_empty()));
    }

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
        assert!(page.field("issue-account").is_some());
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
