//! A fresh HTTP/1.1 handle for each admitted hop. Nothing follows a
//! redirect or retries inside the transport.
use crate::{
    budget,
    checkpoint::{identity, THRESHOLD},
    driver::Shared,
    headers::{strong, Headers, Span},
    parse_url, Error, Replay,
};
use curl::{
    easy::{Easy2, Handler, HttpVersion, List, NetRc, WriteError},
    multi::Multi,
};
use flate2::write::GzDecoder;
use sha2::{Digest, Sha256};
use std::{
    io::{self, Write},
    os::unix::fs::FileExt,
    sync::Arc,
    time::{Duration, Instant},
};
use url::Url;

#[derive(Clone)]
pub(super) struct Expected {
    pub source: [u8; 32],
    pub resource: [u8; 32],
    pub total: Option<u64>,
    pub tag: Option<String>,
}

pub(super) enum Mode {
    Probe,
    Whole(Option<Expected>),
    Piece {
        index: usize,
        first: u64,
        end: u64,
        prefix: u64,
        total: u64,
        tag: Arc<str>,
        resource: [u8; 32],
        hash: Sha256,
    },
}
pub(super) struct Job {
    pub url: Arc<Url>,
    pub hops: usize,
    mode: Mode,
}

impl Job {
    pub fn new(source: &Arc<Url>, mode: Mode) -> Self {
        Self {
            url: source.clone(),
            hops: 0,
            mode,
        }
    }
    pub fn origin(&self) -> String {
        self.url.origin().ascii_serialization()
    }
}

pub(super) enum Reply {
    Done,
    Redirect(Url),
    Full(Expected),
    Split {
        resource: Url,
        tag: String,
        total: u64,
    },
}

struct Output<'a> {
    shared: &'a Shared<'a>,
    job: &'a Job,
    written: u64,
    hash: Sha256,
    error: Option<Error>,
}

impl Output<'_> {
    fn append(&mut self, data: &[u8]) -> Result<(), Error> {
        self.shared.stop.check()?;
        let next = self
            .written
            .checked_add(data.len() as u64)
            .ok_or(Error::Limit)?;
        let mut offset = self.written;
        if let Mode::Piece { first, end, .. } = self.job.mode {
            if next > end - first {
                return Err(Error::Protocol);
            }
            offset += first;
        } else {
            if next > self.shared.request.max_bytes {
                return Err(Error::Limit);
            }
            if let Mode::Whole(Some(expected)) = &self.job.mode {
                if expected.total.is_some_and(|n| next > n) {
                    return Err(Error::Changed);
                }
            }
        }
        self.shared.file.write_all_at(data, offset)?;
        self.written = next;
        if let Mode::Piece {
            index,
            prefix,
            first,
            end,
            ..
        } = self.job.mode
        {
            self.hash.update(data);
            // Keep the last chunk tentative until curl confirms a clean end,
            // including the terminating chunk on a chunked response.
            if next < end - first {
                self.shared.update(index, prefix + next, &self.hash);
            }
        } else {
            self.shared.update(0, next, &self.hash);
        }
        Ok(())
    }
}

impl Write for Output<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.error.is_some() {
            return Err(io::Error::other("stopped"));
        }
        self.append(data).map_err(|e| {
            self.error = Some(e);
            io::Error::other("output")
        })?;
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

enum Body<'a> {
    Plain(Output<'a>),
    Gzip(Box<GzDecoder<Output<'a>>>),
    Probe,
}

struct Response<'a> {
    shared: &'a Shared<'a>,
    job: &'a Job,
    headers: Headers,
    body: Option<Body<'a>>,
    reply: Option<Reply>,
    error: Option<Error>,
    received: u64,
    last: Instant,
}

impl<'a> Response<'a> {
    fn accept(&mut self) -> Result<(), Error> {
        let req = self.shared.request;
        let url = self.job.url.as_ref();
        let h = &self.headers;
        if matches!(h.status, 301 | 302 | 303 | 307 | 308) {
            if req.direct_file || req.replay == Replay::Once || self.job.hops >= 5 {
                return Err(Error::Redirect);
            }
            let next = parse_url(h.location.as_deref().ok_or(Error::Redirect)?, Some(url))
                .map_err(|_| Error::Redirect)?;
            self.reply = Some(Reply::Redirect(next));
            return Ok(());
        }
        if h.status == 416
            && matches!(self.job.mode, Mode::Probe)
            && h.span == Some(Span::Unsatisfied(0))
        {
            self.reply = Some(Reply::Full(Expected {
                source: identity(url),
                resource: identity(url),
                total: Some(0),
                tag: None,
            }));
            return Ok(());
        }
        if matches!(h.status, 412 | 416) && matches!(self.job.mode, Mode::Piece { .. }) {
            return Err(Error::Changed);
        }
        if !(200..300).contains(&h.status) {
            if h.status == 429 || (h.status == 503 && h.retry.is_some()) {
                budget::backoff(
                    self.job.origin(),
                    h.status,
                    h.retry
                        .unwrap_or(Duration::from_secs(2))
                        .max(Duration::from_secs(1)),
                );
            }
            if h.status == 407 {
                return Err(Error::Proxy);
            }
            return Err(Error::Http {
                status: h.status,
                retry_after: h.retry,
            });
        }
        if req.direct_file && h.html {
            return Err(Error::Protocol);
        }
        let mut hash = Sha256::new();
        match &self.job.mode {
            Mode::Probe if h.status == 206 => {
                let Some(Span::Bytes(0, 0, total)) = h.span else {
                    return Err(Error::Protocol);
                };
                if !h.encoded() && h.length.is_some_and(|len| len != 1) {
                    return Err(Error::Protocol);
                }
                if total.is_some_and(|n| n > req.max_bytes) {
                    return Err(Error::Limit);
                }
                self.shared.metadata(total, h.filename.clone());
                self.reply = Some(match (total, h.tag.as_ref()) {
                    (Some(n), Some(tag)) if n >= THRESHOLD && strong(tag) && !h.encoded() => {
                        Reply::Split {
                            resource: url.clone(),
                            tag: tag.clone(),
                            total: n,
                        }
                    }
                    _ => Reply::Full(Expected {
                        source: identity(url),
                        resource: identity(url),
                        total: total.filter(|_| !h.encoded()),
                        tag: h.tag.clone().filter(|s| strong(s) && !h.encoded()),
                    }),
                });
                // A compressed probe is discarded before any representation
                // bytes can enter the file. The full GET validates its stream.
                if !h.encoded() {
                    self.body = Some(Body::Probe);
                }
                return Ok(());
            }
            Mode::Piece {
                first,
                end,
                total,
                tag,
                resource,
                hash: initial,
                ..
            } => {
                if identity(url) != *resource
                    || h.tag.as_deref() != Some(tag.as_ref())
                    || h.encoded()
                {
                    return Err(Error::Changed);
                }
                if h.status == 200 && h.span.is_none() && h.length == Some(*total) {
                    return Err(Error::RangeIgnored);
                }
                if h.status != 206
                    || h.span != Some(Span::Bytes(*first, end - 1, Some(*total)))
                    || h.length.is_some_and(|n| n != end - first)
                {
                    return Err(Error::Changed);
                }
                self.shared.metadata(Some(*total), h.filename.clone());
                hash = initial.clone();
            }
            _ => {
                if h.status != 200 || h.span.is_some() {
                    return Err(Error::Protocol);
                }
                if let Mode::Whole(Some(expected)) = &self.job.mode {
                    if identity(url) != expected.resource
                        || (expected.tag.is_some() && h.encoded())
                        || expected
                            .tag
                            .as_ref()
                            .is_some_and(|v| h.tag.as_ref() != Some(v))
                        || (expected.total == Some(0) && h.encoded())
                        || (!h.encoded()
                            && expected.total.zip(h.length).is_some_and(|(a, b)| a != b))
                    {
                        return Err(Error::Changed);
                    }
                }
                if h.length.is_some_and(|n| n > req.max_bytes) {
                    return Err(Error::Limit);
                }
                self.shared.metadata(
                    if h.encoded() { None } else { h.length },
                    h.filename.clone(),
                );
            }
        }
        let out = Output {
            shared: self.shared,
            job: self.job,
            written: 0,
            hash,
            error: None,
        };
        self.body = Some(match h.encoding.as_deref() {
            None | Some("identity") => Body::Plain(out),
            Some("gzip" | "x-gzip") => Body::Gzip(Box::new(GzDecoder::new(out))),
            _ => return Err(Error::Protocol),
        });
        Ok(())
    }

    fn consume(&mut self, data: &[u8]) -> Result<(), Error> {
        let len = self
            .received
            .checked_add(data.len() as u64)
            .ok_or(Error::Limit)?;
        if self.headers.length.is_some_and(|n| len > n) {
            return Err(Error::Protocol);
        }
        if !matches!(self.body, Some(Body::Probe)) && len > self.shared.request.max_bytes {
            return Err(Error::Limit);
        }
        budget::charge(data.len(), &self.shared.stop)?;
        match self.body.as_mut().ok_or(Error::Protocol)? {
            Body::Probe if len > 1 => return Err(Error::Protocol),
            Body::Probe => (),
            Body::Plain(out) => out.append(data)?,
            Body::Gzip(decoder) => decoder
                .write_all(data)
                .map_err(|_| decoder.get_ref().error.unwrap_or(Error::Protocol))?,
        }
        self.received = len;
        self.last = Instant::now();
        Ok(())
    }

    fn finish(&mut self, result: Result<(), curl::Error>) -> Result<Reply, Error> {
        if let Some(err) = self.error {
            return Err(err);
        }
        if self.body.is_none() {
            if let Some(reply) = self.reply.take() {
                return Ok(reply);
            }
        }
        result.map_err(|e| network(e, self.shared.request.proxy.is_some()))?;
        if self.headers.length.is_some_and(|n| self.received != n) {
            return Err(Error::Protocol);
        }
        match self.body.as_mut().ok_or(Error::Protocol)? {
            Body::Probe if self.received != 1 => return Err(Error::Protocol),
            Body::Probe => (),
            Body::Plain(out) => {
                if let Mode::Piece {
                    first,
                    end,
                    index,
                    prefix,
                    ..
                } = self.job.mode
                {
                    if self.received != end - first || out.written != self.received {
                        return Err(Error::Protocol);
                    }
                    self.shared.update(index, prefix + self.received, &out.hash);
                }
            }
            Body::Gzip(decoder) => decoder
                .try_finish()
                .map_err(|_| decoder.get_ref().error.unwrap_or(Error::Protocol))?,
        }
        if let Mode::Whole(Some(expected)) = &self.job.mode {
            let actual = match self.body.as_ref() {
                Some(Body::Gzip(decoder)) => decoder.get_ref().written,
                _ => self.received,
            };
            if expected.total.is_some_and(|n| actual != n) {
                return Err(Error::Changed);
            }
        }
        Ok(self.reply.take().unwrap_or(Reply::Done))
    }
}

impl Handler for Response<'_> {
    fn header(&mut self, line: &[u8]) -> bool {
        let result = self
            .shared
            .stop
            .check()
            .and_then(|_| self.headers.read(line))
            .and_then(|ready| {
                if ready {
                    self.accept().map(|_| self.body.is_some())
                } else {
                    Ok(true)
                }
            });
        result.unwrap_or_else(|e| {
            self.error = Some(e);
            false
        })
    }
    fn write(&mut self, data: &[u8]) -> Result<usize, WriteError> {
        if let Err(err) = self.consume(data) {
            self.error = Some(err);
            return Ok(0);
        }
        Ok(data.len())
    }
}

fn network(error: curl::Error, proxy: bool) -> Error {
    use curl_sys::*;
    match error.code() {
        CURLE_OPERATION_TIMEDOUT => Error::Timeout,
        CURLE_COULDNT_RESOLVE_PROXY => Error::Proxy,
        CURLE_COULDNT_CONNECT if proxy => Error::Proxy,
        CURLE_SSL_CONNECT_ERROR | CURLE_PEER_FAILED_VERIFICATION | CURLE_SSL_CACERT_BADFILE => {
            Error::Tls
        }
        CURLE_BAD_CONTENT_ENCODING | CURLE_FTP_WEIRD_SERVER_REPLY => Error::Protocol,
        _ => Error::Network,
    }
}

fn setup(
    easy: &mut Easy2<Response<'_>>,
    job: &Job,
    shared: &Shared<'_>,
) -> Result<(), curl::Error> {
    let req = shared.request;
    easy.url(job.url.as_str())?;
    easy.proxy(req.proxy.as_deref().unwrap_or(""))?;
    easy.noproxy(&req.no_proxy)?;
    easy.netrc(NetRc::Ignored)?;
    easy.http_version(HttpVersion::V11)?;
    easy.fresh_connect(true)?;
    easy.forbid_reuse(true)?;
    easy.follow_location(false)?;
    easy.signal(false)?;
    easy.ssl_verify_peer(true)?;
    easy.ssl_verify_host(true)?;
    easy.connect_timeout(req.connect_timeout)?;
    easy.http_content_decoding(false)?;
    // CURLOPT_SUPPRESS_CONNECT_HEADERS (curl.h, long option 265) is absent
    // from curl-sys. Never interpret a proxy's CONNECT 200 as an origin GET.
    // SAFETY: easy is live, the option takes a C long and keeps no reference.
    let code = unsafe {
        curl_sys::curl_easy_setopt(
            easy.raw(),
            curl_sys::CURLOPTTYPE_LONG + 265,
            1 as libc::c_long,
        )
    };
    if code != curl_sys::CURLE_OK {
        return Err(curl::Error::new(code));
    }
    let mut list = List::new();
    list.append("Accept-Encoding: identity")?;
    match &job.mode {
        Mode::Probe => list.append("Range: bytes=0-0")?,
        Mode::Piece {
            first,
            end,
            tag,
            resource,
            ..
        } => {
            list.append(&format!("Range: bytes={first}-{}", end - 1))?;
            if identity(&job.url) == *resource {
                list.append(&format!("If-Range: {tag}"))?;
            }
        }
        Mode::Whole(_) => (),
    }
    easy.http_headers(list)
}

pub(super) fn perform(shared: &Shared<'_>, job: &Job) -> Result<Reply, Error> {
    shared.stop.check()?;
    if !curl::Version::get().feature_async_dns() {
        return Err(Error::Network);
    }
    let response = Response {
        shared,
        job,
        headers: Headers::default(),
        body: None,
        reply: None,
        error: None,
        received: 0,
        last: Instant::now(),
    };
    let mut easy = Easy2::new(response);
    setup(&mut easy, job, shared).map_err(|e| network(e, shared.request.proxy.is_some()))?;
    let multi = Multi::new();
    let mut handle = multi.add2(easy).map_err(|_| Error::Network)?;
    loop {
        shared.stop.check()?;
        if multi.perform().map_err(|_| Error::Network)? == 0 {
            break;
        }
        let remaining = shared
            .request
            .idle_timeout
            .checked_sub(handle.get_ref().last.elapsed())
            .ok_or(Error::Timeout)?;
        multi
            .poll(&mut [], remaining.min(Duration::from_millis(50)))
            .map_err(|_| Error::Network)?;
    }
    let mut completion = None;
    multi.messages(|m| {
        completion = m.result_for2(&handle);
    });
    handle.get_mut().finish(completion.ok_or(Error::Network)?)
}
