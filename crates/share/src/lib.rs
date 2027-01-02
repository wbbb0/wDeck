//! On-demand file exchange. Session supplies exactly one authorized scope per listener.

mod http;
pub mod lan;
mod scope;
pub use scope::{Admission, Scope, Zone};
pub mod games;
pub mod inbox;
pub mod media;
pub mod saves;
mod upload;
mod zip;
use zip::archive;

use std::{
    io::{Read, Write},
    net::Ipv4Addr,
    sync::Arc,
};

pub use http::Server;
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Member {
    pub path: String,
    pub size: u64,
    #[serde(default)]
    pub directory: bool,
    pub target: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Edit {
    Mkdir,
    Rename,
    Move,
    Trash,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase", deny_unknown_fields)]
pub enum Request {
    List {
        id: String,
        cursor: Option<String>,
    },
    Zip {
        ids: Vec<String>,
        #[serde(default)]
        all: bool,
    },
    Edit {
        request: uuid::Uuid,
        action: Edit,
        ids: Vec<String>,
        parent: Option<String>,
        name: Option<String>,
    },
    Begin {
        request: uuid::Uuid,
        parent: String,
        name: String,
        directory: bool,
        count: usize,
        bytes: u64,
    },
    Manifest {
        group: String,
        offset: usize,
        files: Vec<Member>,
    },
    Seal {
        group: String,
    },
    Slot {
        group: String,
        index: usize,
    },
    Status {
        group: String,
    },
    Finish {
        group: String,
    },
    Cancel {
        group: String,
    },
}

pub enum Resource {
    File,
    Thumb,
    Preview,
    Zip,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MediaType {
    Png,
    Jpeg,
    Mp4,
}

pub trait ReadSeek: Read + std::io::Seek + Send {}
impl<T: Read + std::io::Seek + Send> ReadSeek for T {}

pub struct Download {
    pub name: String,
    pub content: Option<MediaType>,
    pub len: u64,
    pub reader: Box<dyn ReadSeek>,
}

#[derive(Debug)]
pub enum Failure {
    Invalid,
    Expired,
    Busy,
    Conflict(&'static str),
    Storage,
    /// The request failed and the upload group itself reached a terminal state.
    UploadFailed {
        cause: Box<Failure>,
        receipt: Value,
    },
}

impl Failure {
    fn message(&self) -> &'static str {
        match self {
            Self::Invalid => "请求无效",
            Self::Expired => "链接或文件已失效",
            Self::Busy => "传输繁忙，请稍后重试",
            Self::Conflict(message) => message,
            Self::Storage => "请检查存储位置和可用空间",
            Self::UploadFailed { cause, .. } => cause.message(),
        }
    }
}

impl From<std::io::Error> for Failure {
    fn from(_: std::io::Error) -> Self {
        Self::Storage
    }
}

pub type Result<T> = std::result::Result<T, Failure>;

pub trait Service: Send + Sync + 'static {
    fn request(&self, query: Request) -> Result<Value>;
    fn upload(&self, ticket: &str, bytes: u64, body: &mut dyn Read) -> Result<Value>;
    fn download(&self, kind: Resource, id: &str) -> Result<Download>;
    fn archive(&self, ticket: &str) -> Result<Box<dyn Archive>>;
    /// Revoke new operations and commit rights. Do not wait for filesystem work.
    fn revoke(&self);
}

pub trait Archive: Send {
    fn write(self: Box<Self>, output: &mut dyn Write) -> std::io::Result<()>;
}

pub enum Entry {
    Files,
    Selection,
}

pub fn serve_on(
    entry: Entry,
    address: Ipv4Addr,
    interface: &str,
    index: u32,
    service: Arc<dyn Service>,
) -> std::io::Result<Server> {
    Server::listen(
        address,
        Some((interface, index)),
        service,
        match entry {
            Entry::Files => Some(lan::FILES_PORT),
            Entry::Selection => None,
        },
    )
}

pub fn serve(address: Ipv4Addr, service: Arc<dyn Service>) -> std::io::Result<Server> {
    if !address.is_loopback() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    Server::listen(address, None, service, None)
}
