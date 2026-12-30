use super::*;
use wdeck_proxy::{Host, Target as ProxyTarget};

#[derive(Debug, PartialEq)]
pub(super) struct HostDraft {
    pub kind: u8,
    pub fixed: String,
    pub mac: String,
    pub port: String,
}
impl Default for HostDraft {
    fn default() -> Self {
        Self {
            kind: 0,
            fixed: String::new(),
            mac: String::new(),
            port: "8080".into(),
        }
    }
}
impl HostDraft {
    pub fn from_target(target: &ProxyTarget) -> Self {
        let mut draft = Self {
            port: target.port().to_string(),
            ..Self::default()
        };
        match target.host() {
            Host::Fixed(value) => draft.fixed = value,
            Host::Mac(value) => {
                draft.kind = 1;
                draft.mac = value;
            }
            Host::Gateway => draft.kind = 2,
        }
        draft
    }
    pub fn target(&self) -> std::io::Result<ProxyTarget> {
        let port = self
            .port
            .parse::<u16>()
            .ok()
            .filter(|p| *p > 0)
            .ok_or_else(|| std::io::Error::other("请输入 1–65535 之间的端口"))?;
        let host = match self.kind {
            0 => Host::Fixed(self.fixed.clone()),
            1 => Host::Mac(self.mac.clone()),
            2 => Host::Gateway,
            _ => return Err(std::io::Error::other("请选择代理主机类型")),
        };
        ProxyTarget::new(host, port)
    }
    pub fn fields(&self, page: &mut Page, available: bool) {
        page.push(
            Field::new("host-kind", "代理主机").choice(["IP", "MAC", "网关"], self.kind as usize),
        );
        if self.kind < 2 {
            let mut field = Field::new(
                "host-address",
                if self.kind == 0 {
                    "IP 或域名"
                } else {
                    "MAC 地址"
                },
            )
            .value(if self.kind == 0 {
                &self.fixed
            } else {
                &self.mac
            })
            .edit(253)
            .keep_edit()
            .candidate_text();
            field.edit_generation = u64::from(self.kind) + 1;
            if available {
                field = field.details("host-pick");
            }
            page.push(field);
        }
        page.push(
            Field::new("port", "端口")
                .value(&self.port)
                .edit(5)
                .keep_edit(),
        );
    }
}

pub(super) fn candidates(primary: &Primary, kind: u8) -> Vec<(String, String)> {
    let Primary::Known(network) = primary else {
        return vec![];
    };
    let items: Vec<_> = network
        .candidates()
        .into_iter()
        .filter_map(|item| {
            let value = match kind {
                0 => item.ip,
                1 => item.mac?,
                _ => return None,
            };
            if value.is_empty() {
                return None;
            }
            let name: String = item
                .name
                .chars()
                .filter(|c| !c.is_control())
                .take(128)
                .collect();
            Some((value, name, item.gateway))
        })
        .take(128)
        .collect();
    items
        .iter()
        .map(|(value, name, gateway)| {
            let label = if name.is_empty() {
                value.clone()
            } else if items.iter().filter(|(_, other, _)| other == name).count() > 1 {
                format!("{name} · {value}")
            } else {
                name.clone()
            };
            (
                value.clone(),
                format!("{label}{}", if *gateway { "（网关）" } else { "" }),
            )
        })
        .collect()
}
