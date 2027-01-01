//! HTTP(S) transfers into caller-owned Linux files. See the README for the
//! authorization, checkpoint durability and file ownership contract.
mod budget;
mod checkpoint;
mod driver;
mod headers;
mod transfer;

pub use budget::{configure, Limits};
pub use checkpoint::Checkpoint;
pub use driver::download;

use std::{
    fmt, io,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use url::Url;

/// Upper bound per file. A non-replayable request always uses one stream.
pub const MAX_WORKERS: usize = 8;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Replay {
    #[default]
    Once,
    Allowed,
}

/// Each call represents a new authorization. Persist that intent before
/// calling, including when no response or byte is ultimately received.
#[derive(Clone)]
pub struct Request {
    pub url: String,
    pub replay: Replay,
    /// Keep a public direct-link grant scoped to the exact authorized URL.
    pub deny_redirects: bool,
    pub workers: usize,
    pub max_bytes: u64,
    /// HTTP proxy endpoint without credentials. None always means direct.
    pub proxy: Option<String>,
    /// Explicit libcurl bypass list. Empty never inherits the environment.
    pub no_proxy: String,
    pub connect_timeout: Duration,
    pub idle_timeout: Duration,
    /// Force one full GET, e.g. after committing a reset to a new empty file.
    pub single_stream: bool,
    expected: Option<transfer::Expected>,
}

impl Request {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            replay: Replay::Once,
            deny_redirects: false,
            workers: MAX_WORKERS,
            max_bytes: 1 << 40,
            proxy: None,
            no_proxy: String::new(),
            connect_timeout: Duration::from_secs(15),
            idle_timeout: Duration::from_secs(30),
            single_stream: false,
            expected: None,
        }
    }

    /// Bind a caller-authorized full-stream fallback to the original
    /// resource. Does not grant replay permission or truncate anything.
    pub fn require_same_resource(&mut self, checkpoint: &Checkpoint) {
        self.single_stream = true;
        self.expected = Some(transfer::Expected {
            source: checkpoint.source,
            resource: checkpoint.resource,
            tag: Some(checkpoint.tag.clone()),
            total: Some(checkpoint.total()),
        });
    }

    fn validate(&self) -> Result<Url, Error> {
        if self.no_proxy.len() > 32768
            || self.no_proxy.chars().any(char::is_control)
            || !(1..=MAX_WORKERS).contains(&self.workers)
            || self.max_bytes > i64::MAX as u64
            || [self.idle_timeout, self.connect_timeout]
                .iter()
                .any(|t| !(Duration::from_millis(1)..=Duration::from_secs(3600)).contains(t))
        {
            return Err(Error::InvalidRequest);
        }
        if let Some(proxy) = &self.proxy {
            let endpoint = parse_url(proxy, None)?;
            if endpoint.scheme() != "http"
                || endpoint.path() != "/"
                || endpoint.query().is_some()
                || proxy.contains('#')
                || !proxy.is_ascii()
            {
                return Err(Error::InvalidRequest);
            }
        }
        let url = parse_url(&self.url, None)?;
        if let Some(expected) = &self.expected {
            if !self.single_stream || self.replay != Replay::Allowed {
                return Err(Error::InvalidRequest);
            }
            if expected.source != checkpoint::identity(&url) {
                return Err(Error::Changed);
            }
            if expected.total.is_some_and(|n| n > self.max_bytes) {
                return Err(Error::Limit);
            }
        }
        Ok(url)
    }
}

fn parse_url(text: &str, base: Option<&Url>) -> Result<Url, Error> {
    const LIMIT: usize = 8192;
    if text.len() > LIMIT
        || text.is_empty()
        || text.contains('\\')
        || text.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(Error::InvalidRequest);
    }
    let mut url = Url::options()
        .base_url(base)
        .parse(text)
        .map_err(|_| Error::InvalidRequest)?;
    url.set_fragment(None);
    if !matches!(url.scheme(), "http" | "https")
        || !url.has_host()
        || url.port() == Some(0)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.as_str().len() > LIMIT
        || base.is_some_and(|prev| prev.scheme() == "https" && url.scheme() != "https")
    {
        return Err(Error::InvalidRequest);
    }
    Ok(url)
}

#[derive(Clone, Default)]
pub struct Cancellation(Arc<AtomicBool>);

impl Cancellation {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
        budget::wake();
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Progress {
    /// Includes verified checkpoint prefixes. Not a persistence receipt.
    pub bytes: u64,
    pub total: Option<u64>,
    pub workers: usize,
    pub resumable: bool,
    /// A suggested basename only, never a path or an overwrite permission.
    pub filename: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub bytes: u64,
    /// Maximum simultaneously active transfers for this download.
    pub workers: usize,
    pub filename: Option<String>,
}

/// No URLs, raw response text or filesystem paths are included.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Cancelled,
    InvalidRequest,
    InvalidTarget,
    InvalidCheckpoint,
    CheckpointRejected,
    Changed,
    RangeIgnored,
    Protocol,
    Redirect,
    Limit,
    Timeout,
    Network,
    Proxy,
    Tls,
    Io(io::ErrorKind),
    Http {
        status: u16,
        retry_after: Option<Duration>,
    },
    Busy,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for Error {}
impl From<io::Error> for Error {
    fn from(err: io::Error) -> Self {
        Self::Io(err.kind())
    }
}

#[cfg(test)]
mod tests;
