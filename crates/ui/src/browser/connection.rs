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
    remember: bool,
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
            let NetworkProtocol::Smb { domain, .. } = &mut info.endpoint.protocol;
            domain.clear();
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
            remember: true,
            info,
        }
    }
    pub fn discovered(host: &DiscoveredHost) -> Result<Self, &'static str> {
        if host.host.is_empty() || !valid_host(&host.host) || host.port == 0 {
            return Err("发现的服务器地址无效，请手动输入");
        }
        Ok(Self::new(
            ConnectionInfo {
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
    pub fn page(&self) -> Page {
        let ep = &self.info.endpoint;
        let NetworkProtocol::Smb { share, domain } = &ep.protocol;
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
            field("label", "显示名称", &self.info.label),
            field("host", "服务器", &ep.host),
        ]);
        let account = field(
            "account",
            "身份",
            if self.account { "账号" } else { "访客" },
        );
        if self.account && self.info.key.is_empty() {
            p.row([
                account,
                Field::new("remember", "保存密码").toggle(self.remember),
            ]);
            p.row([
                field("user", "用户名", &ep.user),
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
        } else if self.account {
            p.row([account, field("user", "用户名", &ep.user)]);
        } else {
            p.push(account);
        }
        p.row([
            field("share", "共享名", share),
            field("shares", "列出可用共享", ""),
        ]);
        p.push(field("base", "起始目录", &ep.base.join("/")));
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
    pub fn value(&self, shares: bool) -> Result<ConnectionInfo, &'static str> {
        let mut info = self.info.clone();
        info.endpoint.port = self
            .port
            .parse::<u16>()
            .ok()
            .filter(|p| *p > 0)
            .ok_or("端口应在 1 到 65535 之间")?;
        let NetworkProtocol::Smb { share, .. } = &info.endpoint.protocol;
        if info.endpoint.host.is_empty() {
            return Err("请填写服务器");
        }
        if !shares && share.is_empty() {
            return Err("请填写共享名或列出可用共享");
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
            remember: self.remember,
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
        let NetworkProtocol::Smb { share, domain } = &mut ep.protocol;
        match key {
            "label" => self.info.label = value.into(),
            "port" => self.port = value.into(),
            "user" => ep.user = value.into(),
            "share" => *share = value.into(),
            "domain" => *domain = value.into(),
            "base" => ep.base = split(value)?,
            "account" => {
                self.account = value == "1";
                if !self.account {
                    ep.user.clear();
                    ep.remember_session = false;
                    domain.clear();
                }
            }
            "remember" => self.remember = !self.remember,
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
                let parts = split(tail)?;
                ep.host = host.into();
                if let Some(port) = port {
                    self.port = port.into();
                    self.advanced = true
                }
                if let Some((name, base)) = parts.split_first() {
                    *share = name.clone();
                    ep.base = base.to_vec()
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
fn split(text: &str) -> Result<Vec<String>, &'static str> {
    text.split(['\\', '/'])
        .filter(|p| !p.is_empty())
        .map(|p| {
            if matches!(p, "." | "..") || p.contains(':') {
                Err("请填写共享内的相对路径")
            } else {
                Ok(p.to_owned())
            }
        })
        .collect()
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
        assert_eq!(e.value(false).unwrap().endpoint.port, 1445);
        assert_eq!(e.info.endpoint.base, ["VN", "Inbox"]);
        assert!(e.apply("host", "smb://bad:pass@box/foo").is_err());
        assert!(e.apply("base", "a/../b").is_err());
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
        assert!(e.login().unwrap().remember);
        e.apply("share", "games").unwrap();
        e.apply("remember", "").unwrap();
        assert!(!e.login().unwrap().remember);
        assert!(e.login().unwrap().password == " sample ");
        assert!(!format!("{:?}", e.page()).contains("sample"));
        assert!(!format!("{:?}", e.value(false).unwrap()).contains("sample"));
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
    fn discovery_only_prefills_address_and_port() {
        let mut host = DiscoveredHost {
            host: "box.local".into(),
            port: 2445,
            protocol: DiscoveryProtocol::Smb,
            name: "Server".into(),
            details: "Linux".into(),
        };
        let editor = Editor::discovered(&host).unwrap();
        assert_eq!(
            editor.info,
            ConnectionInfo {
                endpoint: Endpoint {
                    host: "box.local".into(),
                    port: 2445,
                    ..Default::default()
                },
                ..Default::default()
            }
        );
        assert!(editor.advanced);
        assert!(editor.value(false).is_err());
        host.host = "box.local/share".into();
        assert!(Editor::discovered(&host).is_err());
    }
}
