use crate::{
    dav_listing,
    http::{self, Headers},
    transport::{error, failed, Transport, METADATA_LIMIT},
};
use wdeck_protocol::{Endpoint, NetworkError as Error};
use wdeck_remote::{
    DirectoryListing, FileDetails, FileVersion, Provider, ReadEvent, ReadFailure, ReadPhase,
    ReadSpec, Result,
};

mod saves;

const PROPERTIES: &[u8] = br#"<d:propfind xmlns:d="DAV:"><d:prop><d:resourcetype/><d:getcontentlength/><d:getlastmodified/><d:getetag/></d:prop></d:propfind>"#;

pub(crate) struct WebDav(Transport);

impl WebDav {
    pub fn new(endpoint: Endpoint, password: &str) -> Self {
        Self(Transport::new(endpoint, password))
    }

    fn head(&mut self, path: &[String]) -> Result<FileDetails> {
        let easy = self.0.request(path, false, true)?;
        easy.nobody(true).map_err(error)?;
        let response = http::request(easy, &[], |_, data| {
            if data.is_some() {
                Err(Error::Invalid)
            } else {
                Ok(true)
            }
        })?;
        match response.code {
            200 if response.length.is_some() => return Ok(response.file()),
            200 | 405 | 501 => {}
            code => return Err(http::status(code)),
        }

        // Stopping the body on a server which ignores Range keeps a stat
        // bounded even when the ordinary file is very large.
        let easy = self.0.request(path, false, true)?;
        easy.range("0-0").map_err(error)?;
        let mut bytes = 0;
        let response = http::request(easy, &[], |headers, data| {
            if headers.code != 206 {
                return Ok(false);
            }
            let Some(data) = data else {
                return Ok(true);
            };
            bytes += data.len();
            if bytes > 1 {
                return Err(Error::Changed);
            }
            Ok(true)
        })?;
        match response.code {
            206 => {
                let range = response.range.ok_or(Error::Invalid)?;
                response.same_range(0, range.total, 0)?;
                if bytes != 1 {
                    return Err(Error::Changed);
                }
                Ok(response.file())
            }
            200 => Ok(response.file()),
            416 => Ok(FileDetails {
                size: None,
                modified: None,
                version: FileVersion::WebDav { etag: None },
            }),
            code => Err(http::status(code)),
        }
    }
}

impl Provider for WebDav {
    fn make_save_directory(&mut self, dir: &wdeck_remote::SaveDirectory) -> Result<()> {
        self.mkdir_save(dir)
    }

    fn publish_save(
        &mut self,
        target: &wdeck_remote::SaveTarget,
        data: &[u8],
        commit: &mut dyn FnMut() -> Result<()>,
    ) -> Result<bool> {
        self.write_save(target, data, commit)
    }

    fn list(&mut self, path: &[String]) -> Result<DirectoryListing> {
        let url = self.0.url(path, true)?;
        let easy = self.0.request(path, true, true)?;
        easy.post_fields_copy(PROPERTIES).map_err(error)?;
        easy.custom_request("PROPFIND").map_err(error)?;
        let mut bytes = Vec::new();
        let reply = http::request(
            easy,
            &[
                ("Depth", "1"),
                ("Content-Type", "application/xml; charset=utf-8"),
            ],
            |headers, data| {
                if headers.code != 207 {
                    return Ok(false);
                }
                let Some(data) = data else {
                    return Ok(true);
                };
                if bytes.len() + data.len() > METADATA_LIMIT {
                    return Err(Error::Limit);
                }
                bytes.extend_from_slice(data);
                Ok(true)
            },
        )?;
        if reply.code != 207 {
            return Err(http::status(reply.code));
        }
        dav_listing::parse(&bytes, &url)
    }

    fn stat(&mut self, path: &[String]) -> std::result::Result<FileDetails, ReadFailure> {
        self.head(path)
            .map_err(|e| failed(ReadPhase::StatBefore, e))
    }

    fn stream(
        &mut self,
        path: &[String],
        spec: ReadSpec,
        out: &mut dyn FnMut(ReadEvent<'_>) -> Result<bool>,
    ) -> std::result::Result<bool, ReadFailure> {
        let mut file = Download::new(&spec, out).map_err(|e| failed(ReadPhase::StatBefore, e))?;
        let easy = self
            .0
            .request(path, false, false)
            .map_err(|e| failed(ReadPhase::Open, e))?;
        let mut request_headers = Vec::new();
        if let Some(FileVersion::WebDav { etag: Some(tag) }) =
            spec.expected.as_ref().map(|file| &file.version)
        {
            request_headers.push(("If-Match", tag.as_ref()));
        }
        if file.probe_bytes != 0 {
            easy.range(&format!("{}-", file.anchor))
                .map_err(|e| failed(ReadPhase::Open, error(e)))?;
        }
        let headers = http::request(easy, &request_headers, |headers, body| {
            if let Some(body) = body {
                file.push(body)
            } else {
                file.start(headers)?;
                Ok(!file.restarted)
            }
        })
        .map_err(|e| failed(ReadPhase::Read, e))?;
        file.finish(&headers)
            .map_err(|e| failed(ReadPhase::StatAfter, e))
    }
}

struct Download<'a, 'b> {
    spec: &'a ReadSpec,
    out: &'b mut dyn FnMut(ReadEvent<'_>) -> Result<bool>,
    anchor: u64,
    probe: Vec<u8>,
    probe_bytes: usize,
    received: u64,
    expected_size: Option<u64>,
    started: bool,
    restarted: bool,
}

impl<'a, 'b> Download<'a, 'b> {
    fn new(
        spec: &'a ReadSpec,
        out: &'b mut dyn FnMut(ReadEvent<'_>) -> Result<bool>,
    ) -> Result<Self> {
        spec.validate(spec.expected.as_ref().and_then(|file| file.size))?;
        let (anchor, probe_bytes) = match spec.probes.as_slice() {
            [] if spec.offset == 0 => (0, 0),
            [(start, length)]
                if spec
                    .expected
                    .as_ref()
                    .is_some_and(FileDetails::is_webdav_strong)
                    && start.checked_add(*length as u64) == Some(spec.offset) =>
            {
                (*start, *length)
            }
            _ => return Err(Error::Invalid),
        };
        Ok(Self {
            spec,
            out,
            anchor,
            probe: Vec::with_capacity(probe_bytes),
            probe_bytes,
            received: anchor,
            expected_size: None,
            started: false,
            restarted: false,
        })
    }

    fn start(&mut self, headers: &Headers) -> Result<()> {
        let mut observed = headers.file();
        if !matches!(headers.code, 200 | 206) {
            return Err(http::status(headers.code));
        }
        if self
            .spec
            .expected
            .as_ref()
            .is_some_and(|expected| !expected.permits(&observed))
        {
            return Err(Error::Changed);
        }
        if self.probe_bytes != 0 {
            if headers.code == 206 {
                let size = self
                    .spec
                    .expected
                    .as_ref()
                    .and_then(|file| file.size)
                    .ok_or(Error::Changed)?;
                headers.same_range(
                    self.anchor,
                    size,
                    size.checked_sub(1).ok_or(Error::Changed)?,
                )?;
                if !observed.is_webdav_strong() {
                    return Err(Error::Changed);
                }
            } else {
                self.restarted = true;
            }
        } else if headers.code != 200 || headers.range.is_some() {
            return Err(Error::Changed);
        }
        observed.size = observed.size.or_else(|| {
            self.spec
                .expected
                .as_ref()
                .and_then(|expected| expected.size)
        });
        self.spec.validate(observed.size)?;
        self.expected_size = observed.size;
        (self.out)(ReadEvent::Start(observed))?;
        self.started = true;
        Ok(())
    }

    fn push(&mut self, mut body: &[u8]) -> Result<bool> {
        self.received = self
            .received
            .checked_add(body.len() as u64)
            .filter(|&received| received <= self.spec.limit)
            .ok_or(Error::Limit)?;
        if self.expected_size.is_some_and(|size| self.received > size) {
            return Err(Error::Changed);
        }
        if self.probe.len() < self.probe_bytes {
            let capture = body.len().min(self.probe_bytes - self.probe.len());
            self.probe.extend_from_slice(&body[..capture]);
            body = &body[capture..];
            if self.probe.len() == self.probe_bytes && !(self.out)(ReadEvent::Probe(&self.probe))? {
                self.restarted = true;
                return Ok(false);
            }
        }
        for chunk in body.chunks(256 * 1024) {
            (self.out)(ReadEvent::Data(chunk))?;
        }
        Ok(true)
    }

    fn finish(&mut self, headers: &Headers) -> Result<bool> {
        if !self.started {
            self.start(headers)?;
        }
        if self.restarted {
            return Ok(false);
        }
        if self.probe.len() != self.probe_bytes
            || self.expected_size.is_some_and(|size| self.received != size)
        {
            return Err(Error::Changed);
        }
        Ok(true)
    }
}
