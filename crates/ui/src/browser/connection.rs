//! Presentation and validation of connection fields. Passwords are deliberately
//! absent: the separate challenge is discarded after one request.
use wdeck_protocol::*;

pub(super) struct Editor {
    pub info: ConnectionInfo,
    pub port: String,
    account: bool,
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
            info,
        }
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
        p.row([
            field("share", "共享名", share),
            field("shares", "列出可用共享", ""),
        ]);
        p.row([
            field("base", "起始目录", &ep.base.join("/")),
            field(
                "account",
                "身份",
                if self.account { "账号" } else { "访客" },
            ),
        ]);
        if self.account {
            p.row([
                field("user", "用户名", &ep.user),
                field(
                    "remember",
                    "密码",
                    if ep.remember_session {
                        "仅本次会话"
                    } else {
                        "每次连接询问"
                    },
                ),
            ]);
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
    pub fn apply(&mut self, key: &str, text: &str) -> Result<(), &'static str> {
        let value = text.trim();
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
            "remember" => ep.remember_session = value == "1",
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
                if !host
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
                    || port.is_some_and(|p| p.parse::<u16>().is_err())
                {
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
}
