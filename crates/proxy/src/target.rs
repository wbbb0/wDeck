//! A saved host source cannot be passed to a transport until it has
//! resolved against this job's primary connection.
use crate::{invalid, network::Network, Endpoint};
use serde::{Deserialize, Serialize};
use std::{fmt, io, net::Ipv6Addr};

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum Host {
    Fixed(String),
    Mac(String),
    Gateway,
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Deserialize, Serialize)]
#[serde(transparent)]
pub struct Target(Source);

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Deserialize, Serialize)]
#[serde(untagged)]
enum Source {
    // Preserve the original representation, including old v2 backups.
    Fixed(Endpoint),
    Dynamic(Dynamic),
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case", deny_unknown_fields)]
enum Dynamic {
    Mac {
        mac: Mac,
        port: std::num::NonZeroU16,
    },
    Gateway {
        port: std::num::NonZeroU16,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub(crate) struct Mac(String);

impl TryFrom<String> for Mac {
    type Error = io::Error;

    fn try_from(input: String) -> io::Result<Self> {
        let text = input.trim();
        let bad = || invalid("请输入有效的设备 MAC 地址");
        let bytes = text.as_bytes();
        if !(bytes.len() == 12 && bytes.iter().all(u8::is_ascii_hexdigit)
            || bytes.len() == 17
                && matches!(bytes[2], b':' | b'-')
                && bytes.iter().enumerate().all(|(i, b)| {
                    if i % 3 == 2 {
                        *b == bytes[2]
                    } else {
                        b.is_ascii_hexdigit()
                    }
                }))
        {
            return Err(bad());
        }
        let compact = text.replace(['-', ':'], "").to_ascii_uppercase();
        if compact == "000000000000" || u8::from_str_radix(&compact[..2], 16).unwrap() & 1 != 0 {
            return Err(bad());
        }
        Ok(Self(
            (0..12)
                .step_by(2)
                .map(|i| &compact[i..i + 2])
                .collect::<Vec<_>>()
                .join(":"),
        ))
    }
}

impl Mac {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum ResolveError {
    Unavailable,
    MissingMac,
    ExpiredMac,
    AmbiguousMac,
    MissingGateway,
}

impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unavailable => "无法读取当前网络地址，请稍后重试",
            Self::MissingMac => "当前网络找不到此 MAC 地址，请重新选择或重试",
            Self::ExpiredMac => "MAC 地址对应的网络记录已过期，请重试",
            Self::AmbiguousMac => "此 MAC 地址对应多个 IP，请重新选择或重试",
            Self::MissingGateway => "当前网络没有可用网关，请切换网络或重试",
        })
    }
}

impl std::error::Error for ResolveError {}

impl From<Endpoint> for Target {
    fn from(endpoint: Endpoint) -> Self {
        Self(Source::Fixed(endpoint))
    }
}

impl Target {
    pub fn new(host: Host, port: u16) -> io::Result<Self> {
        let port = std::num::NonZeroU16::new(port).ok_or_else(|| invalid("端口应为 1 至 65535"))?;
        Ok(Self(match host {
            Host::Fixed(host) => {
                let name = host.trim();
                let authority = match name.parse::<Ipv6Addr>() {
                    Ok(ip) => format!("[{ip}]"),
                    Err(_) => name.to_owned(),
                };
                let endpoint = format!("http://{authority}:{port}")
                    .parse()
                    .map_err(|_| invalid("请输入域名、IPv4 或 IPv6 地址，不含端口或认证信息"))?;
                Source::Fixed(endpoint)
            }
            Host::Mac(mac) => Source::Dynamic(Dynamic::Mac {
                mac: mac.try_into()?,
                port,
            }),
            Host::Gateway => Source::Dynamic(Dynamic::Gateway { port }),
        }))
    }

    pub fn host(&self) -> Host {
        match &self.0 {
            Source::Fixed(e) => Host::Fixed(e.host().into()),
            Source::Dynamic(Dynamic::Mac { mac, .. }) => Host::Mac(mac.0.clone()),
            Source::Dynamic(Dynamic::Gateway { .. }) => Host::Gateway,
        }
    }

    pub fn port(&self) -> u16 {
        match &self.0 {
            Source::Fixed(e) => e.port(),
            Source::Dynamic(Dynamic::Mac { port, .. } | Dynamic::Gateway { port }) => port.get(),
        }
    }

    pub fn label(&self) -> String {
        match &self.0 {
            Source::Fixed(endpoint) => endpoint.url().into(),
            Source::Dynamic(Dynamic::Mac { mac, port }) => format!("MAC {} · {port}", mac.0),
            Source::Dynamic(Dynamic::Gateway { port }) => format!("当前网络网关 · {port}"),
        }
    }

    pub(crate) fn fixed(&self) -> Option<&Endpoint> {
        match &self.0 {
            Source::Fixed(endpoint) => Some(endpoint),
            _ => None,
        }
    }

    pub fn resolve(&self, network: &Network) -> Result<Endpoint, ResolveError> {
        let Source::Dynamic(source) = &self.0 else {
            return Ok(self.fixed().unwrap().clone());
        };
        let local = network.local.as_ref().ok_or(ResolveError::Unavailable)?;
        let ip = match source {
            Dynamic::Gateway { .. } => local.gateway.ok_or(ResolveError::MissingGateway)?,
            Dynamic::Mac { mac, .. } => local.follow(mac)?,
        };
        format!("http://{ip}:{}", self.port())
            .parse()
            .map_err(|_| ResolveError::Unavailable)
    }
}
