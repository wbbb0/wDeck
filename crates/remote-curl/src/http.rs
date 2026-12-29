use crate::transport::{error, METADATA_LIMIT};
use curl::easy::{Easy, List};
use std::{cell::RefCell, time::UNIX_EPOCH};
use wdeck_protocol::NetworkError as Error;
use wdeck_remote::{strong_etag, FileDetails, FileVersion, Result};

#[derive(Default)]
pub(crate) struct Headers {
    pub code: u16,
    pub length: Option<u64>,
    pub etag: Option<Box<str>>,
    pub range: Option<Range>,
    pub modified: Option<(i64, i64)>,
    encoding: Option<()>,
    content_type: Option<()>,
    ended: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Range {
    pub(crate) first: u64,
    pub(crate) last: u64,
    pub(crate) total: u64,
}

impl Range {
    fn parse(value: &str) -> Result<Self> {
        let (unit, rest) = value.split_once(' ').ok_or(Error::Invalid)?;
        if !unit.eq_ignore_ascii_case("bytes") {
            return Err(Error::Invalid);
        }
        let (span, total) = rest.split_once('/').ok_or(Error::Invalid)?;
        let (first, last) = span.split_once('-').ok_or(Error::Invalid)?;
        let range = Self {
            first: number(first)?,
            last: number(last)?,
            total: number(total)?,
        };
        if range.first > range.last || range.last >= range.total {
            return Err(Error::Invalid);
        }
        Ok(range)
    }

    pub fn len(self) -> u64 {
        self.last - self.first + 1
    }
}

fn number(value: &str) -> Result<u64> {
    if !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(Error::Invalid);
    }
    value.parse().map_err(|_| Error::Invalid)
}

impl Headers {
    fn read(&mut self, raw: &[u8]) -> Result<()> {
        let raw = raw
            .strip_suffix(b"\r\n")
            .or_else(|| raw.strip_suffix(b"\n"))
            .ok_or(Error::Invalid)?;
        if raw.starts_with(b"HTTP/") {
            let line = std::str::from_utf8(raw).map_err(|_| Error::Invalid)?;
            let code = line
                .split_ascii_whitespace()
                .nth(1)
                .and_then(|value| value.parse::<u16>().ok())
                .filter(|code| (100..=599).contains(code))
                .ok_or(Error::Invalid)?;
            *self = Self {
                code,
                ..Self::default()
            };
            return Ok(());
        }
        if raw.is_empty() {
            self.ended = true;
            return Ok(());
        }
        if self.ended || !(200..300).contains(&self.code) {
            return Ok(());
        }
        let line = std::str::from_utf8(raw).map_err(|_| Error::Invalid)?;
        let (name, value) = line.split_once(':').ok_or(Error::Invalid)?;
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            set(&mut self.length, number(value)?)?;
        } else if name.eq_ignore_ascii_case("content-range") {
            set(&mut self.range, Range::parse(value)?)?;
        } else if name.eq_ignore_ascii_case("etag") {
            if value.len() > 256 || value.chars().any(char::is_control) {
                return Err(Error::Invalid);
            }
            set(&mut self.etag, value.into())?;
        } else if name.eq_ignore_ascii_case("content-encoding") {
            if !value.eq_ignore_ascii_case("identity") {
                return Err(Error::Invalid);
            }
            set(&mut self.encoding, ())?;
        } else if name.eq_ignore_ascii_case("content-type") {
            if value
                .get(..10)
                .is_some_and(|mime| mime.eq_ignore_ascii_case("multipart/"))
            {
                return Err(Error::Invalid);
            }
            set(&mut self.content_type, ())?;
        } else if name.eq_ignore_ascii_case("last-modified") {
            if let Some(time) = modified(value) {
                set(&mut self.modified, time)?;
            }
        }
        Ok(())
    }

    pub fn file(&self) -> FileDetails {
        FileDetails {
            size: self.range.map(|range| range.total).or(self.length),
            modified: self.modified,
            version: FileVersion::WebDav {
                etag: self.etag.clone().filter(|tag| strong_etag(tag)),
            },
        }
    }

    pub fn same_range(&self, start: u64, size: u64, end: u64) -> Result<()> {
        let Some(range) = self
            .range
            .filter(|range| range.first == start && range.last == end && range.total == size)
        else {
            return Err(Error::Changed);
        };
        if self.length.is_some_and(|length| length != range.len()) {
            return Err(Error::Changed);
        }
        Ok(())
    }
}

fn set<T>(slot: &mut Option<T>, value: T) -> Result<()> {
    if slot.replace(value).is_some() {
        Err(Error::Invalid)
    } else {
        Ok(())
    }
}

pub(crate) fn modified(value: &str) -> Option<(i64, i64)> {
    let time = httpdate::parse_http_date(value).ok()?;
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs()
        .try_into()
        .ok()?;
    Some((seconds, 0))
}

pub(crate) fn status(code: u16) -> Error {
    match code {
        401 | 403 => Error::Denied,
        404 | 410 => Error::Missing,
        408 | 504 => Error::Timeout,
        409 | 412 | 416 => Error::Changed,
        301..=308 => Error::Invalid,
        405 | 501 => Error::UnsupportedListing,
        _ => Error::Offline,
    }
}

pub(crate) fn request(
    easy: &mut Easy,
    custom_headers: &[(&str, &str)],
    receive: impl FnMut(&Headers, Option<&[u8]>) -> Result<bool>,
) -> Result<Headers> {
    transfer(easy, custom_headers, None, receive)
}

pub(crate) fn put_temporary(easy: &mut Easy, bytes: &[u8]) -> Result<Headers> {
    easy.upload(true).map_err(error)?;
    easy.in_filesize(bytes.len() as u64).map_err(error)?;
    transfer(easy, &[("If-None-Match", "*")], Some(bytes), |_, data| {
        Ok(data.is_none())
    })
}

fn transfer(
    easy: &mut Easy,
    custom_headers: &[(&str, &str)],
    upload: Option<&[u8]>,
    mut receive: impl FnMut(&Headers, Option<&[u8]>) -> Result<bool>,
) -> Result<Headers> {
    let mut headers = List::new();
    headers.append("Accept-Encoding: identity").map_err(error)?;
    for (name, value) in custom_headers {
        headers.append(&format!("{name}: {value}")).map_err(error)?;
    }
    easy.http_headers(headers).map_err(error)?;
    easy.http_content_decoding(false).map_err(error)?;
    let state = RefCell::new(State::default());
    let receive = RefCell::new(&mut receive);
    let performed = {
        let mut transfer = easy.transfer();
        if let Some(mut bytes) = upload {
            transfer
                .read_function(move |out| {
                    let len = out.len().min(bytes.len());
                    out[..len].copy_from_slice(&bytes[..len]);
                    bytes = &bytes[len..];
                    Ok(len)
                })
                .map_err(error)?;
        }
        transfer
            .header_function(|line| {
                let mut state = state.borrow_mut();
                state.headers_received += line.len();
                if state.headers_received > 64 * 1024 {
                    state.error = Some(Error::Limit);
                    return false;
                }
                let was_ended = state.headers.ended;
                if let Err(error) = state.headers.read(line) {
                    state.error = Some(error);
                    return false;
                }
                if state.headers.ended && !was_ended {
                    // If-Match has definitively failed. Waiting for an error
                    // body could hide this behind a timeout or disconnect.
                    if state.headers.code == 412 {
                        state.error = Some(Error::Changed);
                        return false;
                    }
                    if (200..300).contains(&state.headers.code) {
                        return state.receive(|headers| receive.borrow_mut()(headers, None));
                    }
                }
                true
            })
            .map_err(error)?;
        transfer
            .write_function(|bytes| {
                let mut state = state.borrow_mut();
                if !state.headers.ended {
                    state.error = Some(Error::Invalid);
                    return Ok(0);
                }
                if !(200..300).contains(&state.headers.code) {
                    state.error_bytes = state.error_bytes.saturating_add(bytes.len());
                    if state.error_bytes > METADATA_LIMIT {
                        return Ok(0);
                    }
                    return Ok(bytes.len());
                }
                let accepted = state.receive(|headers| receive.borrow_mut()(headers, Some(bytes)));
                Ok(if accepted { bytes.len() } else { 0 })
            })
            .map_err(error)?;
        transfer.perform()
    };
    let state = state.into_inner();
    if let Some(error) = state.error {
        return Err(error);
    }
    if !state.stopped && state.error_bytes <= METADATA_LIMIT {
        performed.map_err(error)?;
    }
    if !state.headers.ended || state.headers.code != easy.response_code().map_err(error)? as u16 {
        return Err(Error::Invalid);
    }
    Ok(state.headers)
}

#[derive(Default)]
struct State {
    headers: Headers,
    headers_received: usize,
    error_bytes: usize,
    stopped: bool,
    error: Option<Error>,
}

impl State {
    fn receive(&mut self, next: impl FnOnce(&Headers) -> Result<bool>) -> bool {
        match next(&self.headers) {
            Ok(true) => true,
            Ok(false) => {
                self.stopped = true;
                false
            }
            Err(error) => {
                self.error = Some(error);
                false
            }
        }
    }
}

#[test]
fn rejects_multiple_ranges_and_duplicate_or_non_identity_headers() {
    assert!(Range::parse("bytes 0-0/1").is_ok());
    assert!(Range::parse("bytes 0-0/1, 3-4/5").is_err());
    let mut headers = Headers::default();
    headers.read(b"HTTP/1.1 206 Partial Content\r\n").unwrap();
    headers.read(b"ETag: \"first\"\r\n").unwrap();
    assert_eq!(headers.read(b"ETag: \"second\"\r\n"), Err(Error::Invalid));
    assert_eq!(
        headers.read(b"Content-Encoding: gzip\r\n"),
        Err(Error::Invalid)
    );
}
