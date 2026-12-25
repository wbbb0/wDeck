//! No network path is a local pathname. Passwords travel only on the private request pipe.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ConnectionInfo {
    pub key: String,
    pub revision: u64,
    pub label: String,
    pub pinned: bool,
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
    Smb { share: String, domain: String },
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
impl ConnectionInfo {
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
    Probe { endpoint: Endpoint, shares: bool },
}
#[derive(Clone, Serialize, Deserialize)]
pub enum NetworkCommand {
    Query {
        serial: u64,
        query: NetworkQuery,
        password: Option<String>,
    },
    Cancel(u64),
    Save(ConnectionInfo),
    SaveForImport(ConnectionInfo),
    Disconnect(RemotePath),
    Remove(RemotePath),
    Select {
        snapshot: u64,
        source: RemoteSource,
    },
    Add,
    CancelAdd,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NetworkSummary {
    pub info: ConnectionInfo,
    pub connected: bool,
    #[serde(default)]
    pub remembered: bool,
    pub busy: bool,
}
#[derive(Clone, Serialize, Deserialize)]
pub enum NetworkEvent {
    Catalog(Vec<NetworkSummary>),
    Result {
        serial: u64,
        result: Result<Vec<RemoteItem>, NetworkError>,
    },
    Saved(String),
    Add,
    AddFinished(Option<String>),
    Selected,
    Error(String),
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum NetworkError {
    Password,
    Denied,
    Invalid,
    Missing,
    Changed,
    Timeout,
    Offline,
    Limit,
    Unavailable,
    Busy,
    Cancelled,
}
impl NetworkError {
    pub fn message(self) -> &'static str {
        match self {
            Self::Password => "请输入连接密码",
            Self::Denied => "登录失败或无权访问，请检查账号、密码和共享权限",
            Self::Invalid => "地址或文件名无效，请检查主机、共享和目录",
            Self::Missing => "共享或目录不存在，请检查路径",
            Self::Changed => "连接或来源已更改，请重新选择",
            Self::Timeout => "连接超时，请检查网络后重试",
            Self::Offline => "无法访问服务器，请检查网络和端口",
            Self::Limit => "目录过大或层级过深，请选择较小的目录",
            Self::Unavailable => "设备缺少可用的网络协议组件",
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
