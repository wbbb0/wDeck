//! No network path is a local pathname. Passwords travel only on the private request pipe.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ConnectionInfo {
    pub key: String,
    pub revision: u64,
    pub label: String,
    pub pinned: bool,
    #[serde(default)]
    pub save_password: bool,
    pub endpoint: Endpoint,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Endpoint {
    pub host: String,
    pub port: u16,
    pub base: Vec<String>,
    pub user: String,
    pub remember_session: bool,
    pub protocol: NetworkProtocol,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum NetworkProtocol {
    Smb {
        share: String,
        domain: String,
    },
    WebDav,
    Ftps,
    Ftp {
        #[serde(default)]
        confirmed: Option<Box<PlainFtpScope>>,
    },
}

impl NetworkProtocol {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Smb { .. } => "SMB",
            Self::WebDav => "WebDAV / HTTPS",
            Self::Ftps => "FTPS / 显式 TLS",
            Self::Ftp { .. } => "FTP / 明文",
        }
    }

    pub fn default_port(&self) -> u16 {
        match self {
            Self::Smb { .. } => 445,
            Self::WebDav => 443,
            Self::Ftps | Self::Ftp { .. } => 21,
        }
    }

    pub fn is_smb(&self) -> bool {
        matches!(self, Self::Smb { .. })
    }

    pub fn saves_password(&self) -> bool {
        !matches!(self, Self::Ftp { .. })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PlainFtpScope {
    host: String,
    port: u16,
    root: Vec<String>,
    user: String,
}

pub fn checked_network_name(name: &str) -> Result<(), NetworkError> {
    if name.is_empty()
        || name.len() > 255
        || matches!(name, "." | "..")
        || name.contains(['\\', '/', ':'])
        || name.chars().any(char::is_control)
    {
        return Err(NetworkError::Invalid);
    }
    Ok(())
}

/// Work with URL segments before a URL library has removed dot segments.
/// A successful decode validates the same components that go on the wire.
pub fn network_path(raw: &str, percent_encoded: bool) -> Result<Vec<String>, NetworkError> {
    if raw.len() > 12_288 {
        return Err(NetworkError::Limit);
    }
    let raw = raw.strip_prefix('/').unwrap_or(raw);
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let raw = raw.strip_suffix('/').unwrap_or(raw);
    raw.split('/')
        .map(|part| {
            let mut output = Vec::with_capacity(part.len());
            let mut in_bytes = part.as_bytes().iter().copied();
            while let Some(ch) = in_bytes.next() {
                if ch == b'%' && percent_encoded {
                    let mut hex = || {
                        in_bytes
                            .next()
                            .and_then(|b| (b as char).to_digit(16))
                            .ok_or(NetworkError::Invalid)
                    };
                    output.push((hex()? * 16 + hex()?) as u8);
                } else {
                    output.push(ch);
                }
            }
            let part = String::from_utf8(output).map_err(|_| NetworkError::Invalid)?;
            checked_network_name(&part)?;
            Ok(part)
        })
        .collect()
}
impl Default for NetworkProtocol {
    fn default() -> Self {
        Self::Smb {
            share: String::new(),
            domain: String::new(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Default, Serialize, Deserialize)]
pub struct RemotePath {
    pub key: String,
    pub revision: u64,
    pub parts: Vec<String>,
}
impl Endpoint {
    pub fn requires_confirmation(&self) -> bool {
        match &self.protocol {
            NetworkProtocol::Ftp { confirmed } => confirmed.as_ref().is_none_or(|scope| {
                scope.host != self.host
                    || scope.port != self.port
                    || scope.root != self.base
                    || scope.user != self.user
            }),
            _ => false,
        }
    }

    pub fn confirm_plain_ftp(&mut self) {
        if let NetworkProtocol::Ftp { confirmed } = &mut self.protocol {
            *confirmed = Some(Box::new(PlainFtpScope {
                host: self.host.clone(),
                port: self.port,
                root: self.base.clone(),
                user: self.user.clone(),
            }));
        }
    }

    /// A server connection lists shares first. Older scoped connections keep their root.
    pub fn server_root(&self) -> bool {
        matches!(&self.protocol, NetworkProtocol::Smb { share, .. } if share.is_empty())
    }
}

impl ConnectionInfo {
    /// Neither the server nor a whole share is an import source.
    pub fn can_import(&self, path: &RemotePath) -> bool {
        self.key == path.key
            && self.revision == path.revision
            && path.parts.len() > usize::from(self.endpoint.server_root())
    }

    pub fn root(&self) -> RemotePath {
        RemotePath {
            key: self.key.clone(),
            revision: self.revision,
            parts: Vec::new(),
        }
    }
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RemoteSource {
    pub location: RemotePath,
    pub directory: bool,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RemoteItem {
    pub name: String,
    pub directory: bool,
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(default)]
    pub modified: Option<(i64, i64)>,
}
#[derive(Clone, Serialize, Deserialize)]
pub enum NetworkQuery {
    List(RemotePath),
    Discover,
    Authenticate {
        path: RemotePath,
        remember: bool,
    },
    Probe {
        endpoint: Endpoint,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        configuration: Option<RemotePath>,
    },
}
#[derive(Clone, Serialize, Deserialize)]
pub struct ConnectionLogin {
    pub password: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub enum NetworkCommand {
    Query {
        browser: u64,
        serial: u64,
        query: NetworkQuery,
        password: Option<String>,
    },
    Cancel(u64),
    EndDiscovery(u64),
    Save {
        browser: u64,
        serial: u64,
        info: ConnectionInfo,
        request: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        login: Option<ConnectionLogin>,
    },
    Disconnect {
        browser: u64,
        path: RemotePath,
    },
    Forget {
        browser: u64,
        path: RemotePath,
    },
    Remove {
        browser: u64,
        path: RemotePath,
    },
    Select {
        browser: u64,
        serial: u64,
        snapshot: u64,
        source: RemoteSource,
        scope: u8,
    },
    Add {
        browser: u64,
        serial: u64,
    },
    CancelAdd {
        browser: u64,
        request: u64,
    },
    AckAdd {
        browser: u64,
        request: u64,
    },
    Close {
        browser: u64,
    },
    Release {
        browser: u64,
        snapshot: u64,
    },
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NetworkSummary {
    pub info: ConnectionInfo,
    pub connected: bool,
    #[serde(default)]
    pub remembered: bool,
    #[serde(default)]
    pub saved: bool,
    #[serde(default)]
    pub blocked: bool,
    pub busy: bool,
}
#[derive(Clone, Serialize, Deserialize)]
pub enum NetworkEvent {
    Catalog(Vec<NetworkSummary>),
    Discovered {
        serial: u64,
        result: Result<Vec<DiscoveredHost>, NetworkError>,
    },
    DiscoveryReset,
    Result {
        serial: u64,
        #[serde(default)]
        omitted: usize,
        result: Result<Vec<RemoteItem>, NetworkError>,
    },
    Saved {
        serial: u64,
        result: Result<String, NetworkError>,
    },
    Add {
        request: u64,
        browser: u64,
    },
    AddFinished {
        request: u64,
        browser: u64,
        serial: u64,
        result: Result<String, NetworkError>,
    },
    Selected {
        browser: u64,
        serial: u64,
        result: Result<(), NetworkError>,
    },
    Error {
        browser: u64,
        error: NetworkError,
    },
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum NetworkError {
    Password,
    Vault,
    Denied,
    Invalid,
    UnsupportedEntry,
    Missing,
    Changed,
    Timeout,
    Offline,
    Limit,
    Unavailable,
    Certificate,
    TlsRequired,
    UnsupportedListing,
    ConfirmPlainFtp,
    Busy,
    Cancelled,
}
impl NetworkError {
    pub fn legacy_category(self) -> Self {
        match self {
            Self::Certificate | Self::TlsRequired | Self::UnsupportedListing => Self::Unavailable,
            Self::ConfirmPlainFtp => Self::Denied,
            error => error,
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::Password => "请输入连接密码",
            Self::Vault => "无法使用系统凭据存储，可选择仅本次使用",
            Self::Denied => "登录失败或无权访问，请检查账号、密码和共享权限",
            Self::Invalid => "地址或文件名无效，请检查主机、共享和目录",
            Self::UnsupportedEntry => "来源包含不支持的链接或特殊文件，请选择其他来源",
            Self::Missing => "共享或目录不存在，请检查路径",
            Self::Changed => "连接或来源已更改，请重新选择",
            Self::Timeout => "连接超时，请检查网络后重试",
            Self::Offline => "无法访问服务器，请检查网络和端口",
            Self::Limit => "目录过大或层级过深，请选择较小的目录",
            Self::Unavailable => "设备缺少可用的网络协议组件",
            Self::Certificate => "无法验证服务器证书，请检查地址和系统信任库",
            Self::TlsRequired => "服务器未建立所需的 TLS 连接，请检查协议和端口",
            Self::UnsupportedListing => "服务器缺少可核对的目录列表",
            Self::ConfirmPlainFtp => "请先确认此连接使用明文 FTP",
            Self::Busy => "连接正在使用，请稍后重试",
            Self::Cancelled => "已取消",
        }
    }
}
impl std::fmt::Display for NetworkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}
impl std::error::Error for NetworkError {}

/// Untrusted service advertisements are hints, never connection identities.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DiscoveredHost {
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub details: String,
    pub protocol: DiscoveryProtocol,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum DiscoveryProtocol {
    Smb,
}

#[cfg(test)]
mod network_scope_tests {
    use super::*;

    #[test]
    fn plain_ftp_consent_is_specific_to_the_endpoint() {
        let mut endpoint = Endpoint {
            host: "fixture".into(),
            port: 21,
            base: vec!["incoming".into()],
            user: "temporary".into(),
            protocol: NetworkProtocol::Ftp { confirmed: None },
            ..Endpoint::default()
        };
        assert!(endpoint.requires_confirmation());
        endpoint.confirm_plain_ftp();
        assert!(!endpoint.requires_confirmation());
        assert!(!endpoint.protocol.saves_password());
        let mut changed = endpoint.clone();
        changed.port = 2121;
        assert!(changed.requires_confirmation());
        let mut changed = endpoint.clone();
        changed.user.push_str("-2");
        assert!(changed.requires_confirmation());
        let mut changed = endpoint;
        changed.base.push("nested".into());
        assert!(changed.requires_confirmation());
    }

    #[test]
    fn validates_raw_url_boundaries_before_percent_decoding() {
        assert_eq!(
            network_path("/folder/%E9%81%8A%20%25%3Btype%3Di.exe/", true).unwrap(),
            ["folder", "遊 %;type=i.exe"]
        );
        for input in [
            "//folder",
            "/folder//item",
            "/folder/%2E%2E/item",
            "/folder/a%2Fb",
            "/folder/%00",
        ] {
            assert_eq!(network_path(input, true), Err(NetworkError::Invalid));
        }
    }
}
