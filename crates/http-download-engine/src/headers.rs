use crate::Error;
use percent_encoding::percent_decode_str;
use std::time::{Duration, SystemTime};

#[derive(Default)]
pub(super) struct Headers {
    pub status: u16,
    pub length: Option<u64>,
    pub span: Option<Span>,
    pub tag: Option<String>,
    pub location: Option<String>,
    pub filename: Option<String>,
    pub encoding: Option<String>,
    pub retry: Option<Duration>,
    pub html: bool,
    chunked: bool,
    ended: bool,
    size: usize,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Span {
    Bytes(u64, u64, Option<u64>),
    Unsatisfied(u64),
}

fn number(s: &str) -> Result<u64, Error> {
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::Protocol);
    }
    s.parse().map_err(|_| Error::Protocol)
}

impl Span {
    fn parse(s: &str) -> Result<Self, Error> {
        let (unit, rest) = s.split_once(' ').ok_or(Error::Protocol)?;
        if !unit.eq_ignore_ascii_case("bytes") {
            return Err(Error::Protocol);
        }
        let (range, total) = rest.split_once('/').ok_or(Error::Protocol)?;
        if range == "*" {
            return Ok(Self::Unsatisfied(number(total)?));
        }
        let (first, last) = range.split_once('-').ok_or(Error::Protocol)?;
        let (first, last) = (number(first)?, number(last)?);
        let total = (total != "*").then(|| number(total)).transpose()?;
        if first > last || total.is_some_and(|n| n <= last) {
            return Err(Error::Protocol);
        }
        Ok(Self::Bytes(first, last, total))
    }
}

pub(super) fn strong(s: &str) -> bool {
    (2..=256).contains(&s.len())
        && s.starts_with('"')
        && s.ends_with('"')
        && s.as_bytes()[1..s.len() - 1]
            .iter()
            .all(|b| matches!(*b, 0x21 | 0x23..=0x7e))
}

fn set<T>(slot: &mut Option<T>, value: T) -> Result<(), Error> {
    if slot.replace(value).is_some() {
        return Err(Error::Protocol);
    }
    Ok(())
}

impl Headers {
    pub fn encoded(&self) -> bool {
        self.encoding.as_deref().is_some_and(|v| v != "identity")
    }

    /// One final response per handle. Ignore informational headers and
    /// trailers, which may never revise the accepted representation.
    pub fn read(&mut self, line: &[u8]) -> Result<bool, Error> {
        self.size += line.len();
        if self.size > 65536 {
            return Err(Error::Limit);
        }
        let line = line.strip_suffix(b"\n").ok_or(Error::Protocol)?;
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if self.ended {
            return Ok(false);
        }
        if self.status == 0 {
            if !line.starts_with(b"HTTP/") {
                return Err(Error::Protocol);
            }
            let code = line.split(|b| *b == b' ').nth(1).ok_or(Error::Protocol)?;
            let code = std::str::from_utf8(code).map_err(|_| Error::Protocol)?;
            self.status = code.parse().map_err(|_| Error::Protocol)?;
            if code.len() != 3 || !(100..=599).contains(&self.status) || self.status == 101 {
                return Err(Error::Protocol);
            }
        } else if line.is_empty() {
            if self.status < 200 {
                self.status = 0;
                return Ok(false);
            }
            if self.chunked && self.length.is_some() {
                return Err(Error::Protocol);
            }
            self.ended = true;
            return Ok(true);
        } else if self.status >= 200 {
            let colon = line
                .iter()
                .position(|b| *b == b':')
                .ok_or(Error::Protocol)?;
            let name = std::str::from_utf8(&line[..colon]).map_err(|_| Error::Protocol)?;
            if name.is_empty() || name.bytes().any(|b| b <= 32) {
                return Err(Error::Protocol);
            }
            let raw = &line[colon + 1..];
            let value = || {
                std::str::from_utf8(raw)
                    .map(|s| s.trim_matches([' ', '\t']))
                    .map_err(|_| Error::Protocol)
            };
            match name.to_ascii_lowercase().as_str() {
                "content-length" => set(&mut self.length, number(value()?)?)?,
                "content-range" => set(&mut self.span, Span::parse(value()?)?)?,
                "etag" => {
                    let tag = value()?;
                    if tag.len() > 256 {
                        return Err(Error::Limit);
                    }
                    set(&mut self.tag, tag.to_owned())?;
                }
                "location" => set(&mut self.location, value()?.to_owned())?,
                "content-encoding" => set(&mut self.encoding, value()?.to_ascii_lowercase())?,
                "transfer-encoding" => {
                    if self.chunked || !value()?.eq_ignore_ascii_case("chunked") {
                        return Err(Error::Protocol);
                    }
                    self.chunked = true;
                }
                "content-type" => {
                    let mime = value()?.split(';').next().unwrap_or_default().trim();
                    if mime
                        .get(..10)
                        .is_some_and(|s| s.eq_ignore_ascii_case("multipart/"))
                    {
                        return Err(Error::Protocol);
                    }
                    self.html |= mime.eq_ignore_ascii_case("text/html")
                        || mime.eq_ignore_ascii_case("application/xhtml+xml");
                }
                "content-disposition" if self.filename.is_none() => {
                    self.filename = value().ok().and_then(filename);
                }
                "retry-after" => {
                    let raw = value()?;
                    self.retry = number(raw)
                        .ok()
                        .map(Duration::from_secs)
                        .or_else(|| {
                            httpdate::parse_http_date(raw)
                                .ok()
                                .map(|t| t.duration_since(SystemTime::now()).unwrap_or_default())
                        })
                        .map(|t| t.min(Duration::from_secs(3600)));
                }
                _ => {}
            }
        }
        Ok(false)
    }
}

fn filename(value: &str) -> Option<String> {
    fn safe(s: &str) -> bool {
        !matches!(s, "" | "." | "..")
            && s.len() <= 255
            && !s.contains(['/', '\\'])
            && !s.chars().any(char::is_control)
    }
    let mut fallback = None;
    for field in value.split(';').skip(1) {
        let Some((key, raw)) = field.trim().split_once('=') else {
            continue;
        };
        let raw = raw.trim();
        if key.trim().eq_ignore_ascii_case("filename*") {
            let mut parts = raw.splitn(3, '\'');
            if parts.next()?.eq_ignore_ascii_case("utf-8") && parts.next().is_some() {
                if let Some(decoded) = parts
                    .next()
                    .and_then(|v| percent_decode_str(v).decode_utf8().ok())
                {
                    if safe(&decoded) {
                        return Some(decoded.into_owned());
                    }
                }
            }
        } else if key.trim().eq_ignore_ascii_case("filename") {
            let name = raw
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(raw)
                .trim();
            if safe(name) && !name.contains('"') {
                fallback = Some(name.to_owned());
            }
        }
    }
    fallback
}
