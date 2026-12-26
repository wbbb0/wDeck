//! The password stays in a short-lived, tab-local draft, outside page data and connection records.
use wdeck_protocol::*;

#[derive(Default)]
struct DraftPassword(String);
impl Drop for DraftPassword {
    fn drop(&mut self) {
        // SAFETY: replacing the entire string with zero bytes leaves valid UTF-8.
        for byte in unsafe { self.0.as_bytes_mut() } {
            unsafe { std::ptr::write_volatile(byte, 0) };
        }
    }
}

pub(super) struct Editor {
    pub info: ConnectionInfo,
    pub port: String,
    account: bool,
    password: DraftPassword,
    advanced: bool,
}
impl Editor {
    pub fn new(mut info: ConnectionInfo, copy: bool) -> Self {
        if copy {
            info.key.clear();
            info.label.clear();
            info.revision = 0;
            info.pinned = false;
            info.endpoint.user.clear();
            info.endpoint.remember_session = false;
            info.endpoint.protocol = NetworkProtocol::default();
            info.endpoint.base.clear();
        }
        if info.key.is_empty() || info.endpoint.user.is_empty() {
            info.save_password = true;
        }
        if info.endpoint.port == 0 {
            info.endpoint.port = 445
        }
        let NetworkProtocol::Smb { domain, .. } = &info.endpoint.protocol;
        Self {
            advanced: !domain.is_empty() || info.endpoint.port != 445,
            port: info.endpoint.port.to_string(),
            account: !info.endpoint.user.is_empty(),
            password: DraftPassword::default(),
            info,
        }
    }
    pub fn discovered(host: &DiscoveredHost) -> Result<Self, &'static str> {
        if host.host.is_empty() || !valid_host(&host.host) || host.port == 0 {
            return Err("发现的服务器地址无效，请手动输入");
        }
        Ok(Self::new(
            ConnectionInfo {
                label: host.name.trim().to_owned(),
                endpoint: Endpoint {
                    host: host.host.clone(),
                    port: host.port,
                    ..Default::default()
                },
                ..Default::default()
            },
            false,
        ))
    }
    fn label(&self) -> &str {
        if self.info.label.trim().is_empty() {
            &self.info.endpoint.host
        } else {
            self.info.label.trim()
        }
    }
    pub fn page(&self) -> Page {
        let ep = &self.info.endpoint;
        let NetworkProtocol::Smb { domain, .. } = &ep.protocol;
        let mut p = Page::new(
            "storage-edit",
            if self.info.key.is_empty() {
                "添加 SMB 连接"
            } else {
                "编辑 SMB 连接"
            },
        )
        .style(Style::Wizard);
        let field = |k: &str, n: &str, v: &str| Field::new(k, n).value(v).action();
        p.row([
            field("label", "显示名称", self.label()),
            field("host", "服务器", &ep.host),
        ]);
        let account = field(
            "account",
            "身份",
            if self.account { "账号" } else { "访客" },
        );
        if self.account {
            p.row([
                account,
                Field::new("remember", "保存密码").toggle(self.info.save_password),
            ]);
            let user = field("user", "用户名", &ep.user);
            if self.info.key.is_empty() {
                p.row([
                    user,
                    field(
                        "password",
                        "密码",
                        if self.password.0.is_empty() {
                            "留空仅保存连接"
                        } else {
                            "••••••••"
                        },
                    ),
                ]);
            } else {
                p.push(user);
            }
        } else {
            p.push(account);
        }
        p.row([
            Field::new("pin", "固定到位置").toggle(self.info.pinned),
            field(
                "advanced",
                "高级选项",
                if self.advanced { "收起" } else { "展开" },
            ),
        ]);
        if self.advanced {
            p.row([
                field("port", "端口", &self.port),
                field("domain", "域 / 工作组", domain),
            ]);
        }
        p
    }
    pub fn value(&self) -> Result<ConnectionInfo, &'static str> {
        let mut info = self.info.clone();
        info.endpoint.port = self
            .port
            .parse::<u16>()
            .ok()
            .filter(|p| *p > 0)
            .ok_or("端口应在 1 到 65535 之间")?;
        info.label = self.label().to_owned();
        info.save_password &= self.account;
        if info.endpoint.host.is_empty() {
            return Err("请填写服务器");
        }
        if self.account && info.endpoint.user.is_empty() {
            return Err("请填写用户名");
        }
        Ok(info)
    }
    pub fn clear_password(&mut self) -> bool {
        let had = !self.password.0.is_empty();
        self.password = DraftPassword::default();
        had
    }
    pub fn set_password(&mut self, text: String) -> Result<(), &'static str> {
        let password = DraftPassword(text);
        if !self.account || !self.info.key.is_empty() {
            return Err("请选择账号");
        }
        if password.0.len() > 255 || password.0.chars().any(char::is_control) {
            return Err("密码最多 255 字节，不能包含控制字符");
        }
        self.password = password;
        Ok(())
    }
    pub fn login(&self) -> Option<ConnectionLogin> {
        (!self.password.0.is_empty()).then(|| ConnectionLogin {
            password: self.password.0.clone(),
        })
    }
    pub fn apply(&mut self, key: &str, text: &str) -> Result<(), &'static str> {
        let value = text.trim();
        if matches!(key, "host" | "port" | "user" | "domain" | "account") {
            let previous = self.info.endpoint.clone();
            let port = self.port.clone();
            self.update(key, value)?;
            let NetworkProtocol::Smb { domain: old, .. } = previous.protocol;
            let NetworkProtocol::Smb { domain, .. } = &self.info.endpoint.protocol;
            if previous.host != self.info.endpoint.host
                || previous.user != self.info.endpoint.user
                || old != *domain
                || port != self.port
                || !self.account
            {
                self.clear_password();
            }
            return Ok(());
        }
        self.update(key, value)
    }
    fn update(&mut self, key: &str, value: &str) -> Result<(), &'static str> {
        let ep = &mut self.info.endpoint;
        let NetworkProtocol::Smb { domain, .. } = &mut ep.protocol;
        match key {
            "label" => self.info.label = value.into(),
            "port" => self.port = value.into(),
            "user" => ep.user = value.into(),
            "domain" => *domain = value.into(),
            "account" => {
                self.account = value == "1";
                if !self.account {
                    ep.user.clear();
                    ep.remember_session = false;
                    domain.clear();
                }
            }
            "remember" => self.info.save_password = !self.info.save_password,
            "advanced" => self.advanced = !self.advanced,
            "pin" => self.info.pinned = !self.info.pinned,
            "host" => {
                let value = value
                    .strip_prefix("smb://")
                    .unwrap_or(value)
                    .trim_start_matches(['\\', '/']);
                if value.contains(['@', '?', '#', ';']) {
                    return Err("请只填写服务器和共享路径，账号单独设置");
                }
                let (server, tail) = value.split_once(['\\', '/']).unwrap_or((value, ""));
                let (host, port) = server
                    .split_once(':')
                    .map_or((server, None), |(h, p)| (h, Some(p)));
                if !valid_host(host) || port.is_some_and(|p| p.parse::<u16>().is_err()) {
                    return Err("服务器地址无效");
                }
                if tail
                    .split(['\\', '/'])
                    .any(|p| matches!(p, "." | "..") || p.contains(':'))
                {
                    return Err("服务器地址无效");
                }
                ep.host = host.into();
                if let Some(port) = port {
                    self.port = port.into();
                    self.advanced = true
                }
            }
            _ => return Err("未知字段"),
        }
        Ok(())
    }
}
fn valid_host(host: &str) -> bool {
    host.len() <= 253
        && !host.starts_with('.')
        && host
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn address_and_copy() {
        let mut e = Editor::new(ConnectionInfo::default(), false);
        e.apply("host", "smb://box:1445/资源/VN/Inbox").unwrap();
        e.apply("account", "1").unwrap();
        e.apply("user", "me").unwrap();
        assert_eq!(e.value().unwrap().endpoint.port, 1445);
        assert!(e.info.endpoint.base.is_empty() && e.info.endpoint.server_root());
        assert_eq!(e.value().unwrap().label, "box");
        assert!(e.apply("host", "smb://bad:pass@box/foo").is_err());
        assert!(e.apply("host", "box/a/../b").is_err());
        assert!(Editor::new(e.info, true).info.endpoint.user.is_empty());
    }

    #[test]
    fn creation_password_is_private_and_bound_to_the_server_and_account() {
        let mut e = Editor::new(ConnectionInfo::default(), false);
        assert!(e.page().field("password").is_none());
        e.apply("account", "1").unwrap();
        e.apply("host", "box").unwrap();
        e.apply("user", "alice").unwrap();
        assert!(e.page().field("password").is_some());
        assert!(e.login().is_none());
        e.set_password(" sample ".into()).unwrap();
        assert!(e.value().unwrap().save_password);
        e.apply("label", "games").unwrap();
        e.apply("remember", "").unwrap();
        assert!(!e.value().unwrap().save_password);
        assert!(e.login().unwrap().password == " sample ");
        assert!(!format!("{:?}", e.page()).contains("sample"));
        assert!(!format!("{:?}", e.value().unwrap()).contains("sample"));
        for (k, v) in [
            ("host", "newhost"),
            ("port", "1445"),
            ("domain", "team"),
            ("user", "bob"),
            ("account", "0"),
        ] {
            e.set_password("temporary".into()).unwrap();
            e.apply(k, v).unwrap();
            assert!(e.login().is_none());
        }
        assert!(e.page().field("remember").is_none());
        assert!(e.set_password("guest".into()).is_err());
    }

    #[test]
    fn saved_policy_survives_an_offline_create_and_edit() {
        let mut e = Editor::new(ConnectionInfo::default(), false);
        e.apply("host", "server").unwrap();
        e.apply("account", "1").unwrap();
        e.apply("user", "user").unwrap();
        assert!(e.login().is_none());
        let mut info = e.value().unwrap();
        assert!(info.save_password);
        info.key = "existing".into();
        let mut edit = Editor::new(info, false);
        assert!(edit.page().field("remember").is_some());
        assert!(edit.page().field("password").is_none());
        edit.apply("remember", "").unwrap();
        let reopened = Editor::new(edit.value().unwrap(), false);
        assert!(!reopened.value().unwrap().save_password);
    }

    #[test]
    fn discovered_name_is_editable_and_falls_back_to_address() {
        let mut host = DiscoveredHost {
            host: "box.local".into(),
            port: 2445,
            protocol: DiscoveryProtocol::Smb,
            name: "Server".into(),
            details: "Linux".into(),
        };
        let mut editor = Editor::discovered(&host).unwrap();
        assert_eq!(
            editor.info,
            ConnectionInfo {
                label: "Server".into(),
                save_password: true,
                endpoint: Endpoint {
                    host: "box.local".into(),
                    port: 2445,
                    ..Default::default()
                },
                ..Default::default()
            }
        );
        assert!(editor.advanced);
        assert_eq!(editor.value().unwrap().label, "Server");
        assert!(editor.page().field("share").is_none());
        editor.apply("label", "Office").unwrap();
        assert_eq!(editor.value().unwrap().label, "Office");
        host.name.clear();
        host.host = "192.0.2.5".into();
        assert_eq!(
            Editor::discovered(&host).unwrap().value().unwrap().label,
            host.host
        );
        host.host = "box.local/share".into();
        assert!(Editor::discovered(&host).is_err());
    }
}
