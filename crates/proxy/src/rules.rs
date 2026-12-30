//! Validate values shared by curl, environment.d, Steam and command environments.
use super::invalid;
use serde::{Deserialize, Serialize};
use std::{
    fmt, io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    process::Command,
    str::FromStr,
};

pub const PROXY_KEYS: [&str; 6] = [
    "http_proxy",
    "HTTP_PROXY",
    "https_proxy",
    "HTTPS_PROXY",
    "all_proxy",
    "ALL_PROXY",
];
pub(crate) const LOOPBACK: [&str; 3] = ["localhost", "127.0.0.1", "::1"];

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, Hash, Ord, PartialOrd)]
#[serde(try_from = "String", into = "String")]
pub struct Endpoint(String);

impl Endpoint {
    pub const MAX_LENGTH: usize = 272;

    pub fn url(&self) -> &str {
        &self.0
    }
    pub fn authority(&self) -> &str {
        &self.0["http://".len()..]
    }
    pub fn port(&self) -> u16 {
        self.authority()
            .rsplit_once(':')
            .unwrap()
            .1
            .parse()
            .unwrap()
    }
    pub fn host(&self) -> &str {
        self.authority()
            .rsplit_once(':')
            .expect("validated endpoint")
            .0
            .trim_matches(['[', ']'])
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InvalidEndpoint;

impl fmt::Display for InvalidEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("请输入无需认证的 HTTP 代理，例如 http://127.0.0.1:7890")
    }
}

impl std::error::Error for InvalidEndpoint {}

fn domain(name: &str) -> Option<String> {
    let name = name.strip_suffix('.').unwrap_or(name);
    if name.len() > 253 || name.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    name.split('.')
        .all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        .then(|| name.to_ascii_lowercase())
}

impl FromStr for Endpoint {
    type Err = InvalidEndpoint;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.len() > Self::MAX_LENGTH {
            return Err(InvalidEndpoint);
        }
        let (scheme, authority) = value.split_once("://").ok_or(InvalidEndpoint)?;
        if !scheme.eq_ignore_ascii_case("http") {
            return Err(InvalidEndpoint);
        }
        let (host, port) = authority.rsplit_once(':').ok_or(InvalidEndpoint)?;
        let port = port
            .parse::<u16>()
            .ok()
            .filter(|n| *n != 0 && port.bytes().all(|b| b.is_ascii_digit()))
            .ok_or(InvalidEndpoint)?;
        let host = if let Some(ip) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            format!("[{}]", ip.parse::<Ipv6Addr>().map_err(|_| InvalidEndpoint)?)
        } else if let Ok(ip) = host.parse::<Ipv4Addr>() {
            ip.to_string()
        } else {
            domain(host).ok_or(InvalidEndpoint)?
        };
        Ok(Self(format!("http://{host}:{port}")))
    }
}

impl TryFrom<String> for Endpoint {
    type Error = InvalidEndpoint;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}
impl From<Endpoint> for String {
    fn from(value: Endpoint) -> Self {
        value.0
    }
}

fn cidr(value: &str, bits: &str) -> Option<String> {
    if !bits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let prefix = bits.parse::<u32>().ok()?;
    let network = match value.parse::<IpAddr>().ok()? {
        IpAddr::V4(ip) if prefix <= 32 => {
            IpAddr::V4((u32::from(ip) & u32::MAX.checked_shl(32 - prefix).unwrap_or(0)).into())
        }
        IpAddr::V6(ip) if prefix <= 128 => {
            IpAddr::V6((u128::from(ip) & u128::MAX.checked_shl(128 - prefix).unwrap_or(0)).into())
        }
        _ => return None,
    };
    Some(format!("{network}/{prefix}"))
}

pub(crate) fn bypass_rule(raw: &str) -> io::Result<String> {
    let value = raw.trim();
    let fail = || invalid("请输入域名、IP 地址或 CIDR 网段");
    if value.len() > 253 || raw.chars().any(char::is_control) {
        return Err(fail());
    }
    if value == "*" {
        return Ok(value.into());
    }
    if let Some((addr, bits)) = value.split_once('/') {
        return cidr(addr, bits).ok_or_else(fail);
    }
    if let Ok(ip) = value.parse::<IpAddr>() {
        return Ok(ip.to_string());
    }
    if let Some(ip) = value.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return ip
            .parse::<Ipv6Addr>()
            .map(|ip| ip.to_string())
            .map_err(|_| fail());
    }
    // curl treats an optional leading dot as a domain boundary, not a glob.
    domain(value.strip_prefix('.').unwrap_or(value)).ok_or_else(fail)
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Route {
    Direct {
        no_proxy: String,
    },
    Http {
        endpoint: Endpoint,
        no_proxy: String,
    },
}

impl Default for Route {
    fn default() -> Self {
        Self::Direct {
            no_proxy: LOOPBACK.join(","),
        }
    }
}

impl Route {
    pub fn endpoint(&self) -> Option<&Endpoint> {
        match self {
            Self::Direct { .. } => None,
            Self::Http { endpoint, .. } => Some(endpoint),
        }
    }
    pub fn no_proxy(&self) -> &str {
        match self {
            Self::Direct { no_proxy } | Self::Http { no_proxy, .. } => no_proxy,
        }
    }
    pub fn apply(&self, cmd: &mut Command) {
        for key in PROXY_KEYS {
            if let Some(endpoint) = self.endpoint() {
                cmd.env(key, endpoint.url());
            } else {
                cmd.env_remove(key);
            }
        }
        cmd.env("no_proxy", self.no_proxy())
            .env("NO_PROXY", self.no_proxy());
    }
    pub fn bootstrap_proxy(&self) -> Option<&str> {
        self.proxy_for_domain("client-update.steamstatic.com")
    }
    fn proxy_for_domain(&self, host: &str) -> Option<&str> {
        let endpoint = self.endpoint()?;
        let destination = domain(host)?;
        for item in self.no_proxy().split(',') {
            let rule = item.trim().trim_matches('.').to_ascii_lowercase();
            if rule == "*"
                || destination == rule
                || destination
                    .strip_suffix(&rule)
                    .is_some_and(|prefix| prefix.ends_with('.'))
            {
                return None;
            }
        }
        Some(endpoint.authority())
    }

    /// Only for a single HTTPS URL with redirects disabled, this explicit
    /// route and curl's trailing http_code + http_connect records.
    pub fn curl_evidence(&self, host: &str, exit: Option<i32>, output: &[u8]) -> Option<bool> {
        self.proxy_for_domain(host)?;
        match exit {
            Some(7) if output == b"\n000\n000" => Some(false),
            Some(0)
                if matches!(
                    output,
                    [
                        ..,
                        b'\n',
                        b'2',
                        b'0',
                        b'0',
                        b'\n',
                        b'2',
                        b'0'..=b'9',
                        b'0'..=b'9'
                    ]
                ) =>
            {
                Some(true)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod evidence_tests {
    use super::*;

    #[test]
    fn only_complete_non_bypassed_https_transfers_identify_the_proxy() {
        let host = "client-update.steamstatic.com";
        let proxy = |rules: &str| Route::Http {
            endpoint: "http://proxy.test:8080".parse().unwrap(),
            no_proxy: rules.into(),
        };
        let route = proxy("localhost,static.com");
        assert_eq!(
            route.curl_evidence(host, Some(7), b"\n000\n000"),
            Some(false)
        );
        assert_eq!(
            route.curl_evidence(host, Some(0), b"body\n200\n201"),
            Some(true)
        );
        for bypass in [
            Route::default(),
            proxy("*"),
            proxy(".STEAMSTATIC.com"),
            proxy(host),
        ] {
            assert_eq!(bypass.curl_evidence(host, Some(7), b"\n000\n000"), None);
            assert_eq!(bypass.curl_evidence(host, Some(0), b"\n200\n200"), None);
        }
        for (exit, body) in [
            (0, "bad\n200\n000"),
            (0, "\n429\n200"),
            (0, "\n502\n200"),
            (7, "partial\n000\n000"),
            (7, "\n000\n403"),
            (7, "\n000\n200"),
            (7, ""),
            (5, "\n000\n000"),
            (28, "\n000\n000"),
            (56, "\n000\n407"),
            (97, "\n000\n000"),
            (63, "\n200\n200"),
        ] {
            assert_eq!(route.curl_evidence(host, Some(exit), body.as_bytes()), None);
        }
    }
}
