use crate::transport::{error, failed, Transport, METADATA_LIMIT};
use chrono::NaiveDateTime;
use wdeck_protocol::{Endpoint, NetworkError as Error, RemoteItem};
use wdeck_remote::{
    DirectoryListing, FileDetails, FileVersion, ListedVersion, Omission, Provider, ReadEvent,
    ReadFailure, ReadPhase, ReadSpec, Result,
};

pub(crate) struct Ftp(Transport);

impl Ftp {
    pub fn new(endpoint: Endpoint, password: &str) -> Self {
        Self(Transport::new(endpoint, password))
    }

    fn lookup(&mut self, path: &[String]) -> Result<FileDetails> {
        let (name, parent) = path.split_last().ok_or(Error::Invalid)?;
        let list = self.list(parent)?;
        list.require(name, false)?;
        let (index, item) = list
            .items
            .iter()
            .enumerate()
            .find(|(_, item)| item.name == *name)
            .ok_or(Error::Missing)?;
        let unique = match list.versions.get(index).and_then(Option::as_ref) {
            Some(ListedVersion::Ftp { unique }) => unique.clone(),
            _ => None,
        };
        Ok(FileDetails {
            size: item.size,
            modified: item.modified,
            version: FileVersion::Ftp { unique },
        })
    }
}

impl Provider for Ftp {
    fn list(&mut self, path: &[String]) -> Result<DirectoryListing> {
        let secured = matches!(
            self.0.endpoint.protocol,
            wdeck_protocol::NetworkProtocol::Ftps
        );
        let easy = self.0.request(path, true, true)?;
        easy.custom_request("MLSD").map_err(error)?;
        let mut listing = Vec::new();
        let mut too_large = false;
        let result = {
            let mut transfer = easy.transfer();
            transfer
                .write_function(|bytes| {
                    if listing.len() + bytes.len() > METADATA_LIMIT {
                        too_large = true;
                        return Ok(0);
                    }
                    listing.extend_from_slice(bytes);
                    Ok(bytes.len())
                })
                .map_err(error)?;
            transfer.perform()
        };
        if too_large {
            return Err(Error::Limit);
        }
        let code = easy.response_code().map_err(error)?;
        let outcome = result.map_err(error);
        if matches!(
            outcome,
            Err(Error::Certificate | Error::TlsRequired | Error::Denied)
        ) {
            return Err(outcome.unwrap_err());
        }
        if secured && matches!(code, 522 | 534 | 536) {
            return Err(Error::TlsRequired);
        }
        if matches!(code, 500 | 501 | 502 | 504) {
            return Err(Error::UnsupportedListing);
        }
        outcome?;
        if !matches!(code, 226 | 250) {
            return Err(Error::Offline);
        }
        parse(&listing)
    }

    fn stat(&mut self, path: &[String]) -> std::result::Result<FileDetails, ReadFailure> {
        self.lookup(path)
            .map_err(|e| failed(ReadPhase::StatBefore, e))
    }

    fn stream(
        &mut self,
        path: &[String],
        mut spec: ReadSpec,
        out: &mut dyn FnMut(ReadEvent<'_>) -> Result<bool>,
    ) -> std::result::Result<bool, ReadFailure> {
        let open = |e| failed(ReadPhase::Open, e);
        let read = |e| failed(ReadPhase::Read, e);
        let details = match spec.expected.take() {
            Some(file) if matches!(file.version, FileVersion::Ftp { .. }) => file,
            Some(_) => return Err(open(Error::Invalid)),
            None => self.lookup(path).map_err(open)?,
        };
        spec.validate(details.size).map_err(open)?;
        if spec.offset != 0 {
            return Err(open(Error::Invalid));
        }
        let size = details.size;
        let easy = self.0.request(path, false, false).map_err(open)?;
        out(ReadEvent::Start(details)).map_err(read)?;
        let mut seen = 0u64;
        let mut aborted = None;
        let result = {
            let mut transfer = easy.transfer();
            transfer
                .write_function(|body| {
                    let Some(next) = seen
                        .checked_add(body.len() as u64)
                        .filter(|&next| next <= spec.limit)
                    else {
                        aborted = Some(Error::Limit);
                        return Ok(0);
                    };
                    if size.is_some_and(|size| next > size) {
                        aborted = Some(Error::Changed);
                        return Ok(0);
                    }
                    for chunk in body.chunks(256 * 1024) {
                        if let Err(error) = out(ReadEvent::Data(chunk)) {
                            aborted = Some(error);
                            return Ok(0);
                        }
                    }
                    seen = next;
                    Ok(body.len())
                })
                .map_err(|e| read(error(e)))?;
            transfer.perform()
        };
        if let Some(error) = aborted {
            return Err(read(error));
        }
        result.map_err(|e| read(error(e)))?;
        if !matches!(easy.response_code().map_err(|e| read(error(e)))?, 226 | 250) {
            // Data EOF and the expected byte count are insufficient when the
            // server's control channel reports an aborted transmission.
            return Err(read(Error::Offline));
        }
        if size.is_some_and(|size| seen != size) {
            return Err(read(Error::Changed));
        }
        Ok(true)
    }
}

fn parse(bytes: &[u8]) -> Result<DirectoryListing> {
    let bytes = std::str::from_utf8(bytes).map_err(|_| Error::Invalid)?;
    let mut result = DirectoryListing::default();
    for line in bytes.lines() {
        if line.is_empty() {
            continue;
        }
        let (facts, name) = line.split_once(' ').ok_or(Error::Invalid)?;
        if !facts.ends_with(';') {
            return Err(Error::Invalid);
        }
        let (mut kind, mut size, mut modified, mut unique) = (None, None, None, None);
        for fact in facts.split_terminator(';') {
            let (key, value) = fact.split_once('=').ok_or(Error::Invalid)?;
            if key.eq_ignore_ascii_case("type") {
                assign(&mut kind, value)?;
            } else if key.eq_ignore_ascii_case("size") {
                if !value.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err(Error::Invalid);
                }
                assign(&mut size, value.parse::<u64>().map_err(|_| Error::Invalid)?)?;
            } else if key.eq_ignore_ascii_case("modify") {
                assign(&mut modified, modification_time(value)?)?;
            } else if key.eq_ignore_ascii_case("unique") {
                if value.is_empty() || value.len() > 256 || value.chars().any(char::is_control) {
                    return Err(Error::Invalid);
                }
                assign(&mut unique, Box::<str>::from(value))?;
            }
        }
        let kind = kind.ok_or(Error::Invalid)?;
        if kind.eq_ignore_ascii_case("cdir") || kind.eq_ignore_ascii_case("pdir") {
            continue;
        }
        let directory = kind.eq_ignore_ascii_case("dir");
        let file = kind.eq_ignore_ascii_case("file");
        let item = RemoteItem {
            name: name.into(),
            directory,
            size: size.filter(|_| file),
            modified,
        };
        if directory || file {
            result.push(item, None)?;
            result.versions.push(Some(ListedVersion::Ftp { unique }));
        } else {
            result.push(item, Some(Omission::UnsupportedType))?;
        }
    }
    Ok(result)
}

fn assign<T>(slot: &mut Option<T>, value: T) -> Result<()> {
    if slot.replace(value).is_some() {
        Err(Error::Invalid)
    } else {
        Ok(())
    }
}

fn modification_time(value: &str) -> Result<(i64, i64)> {
    let (whole, fractional) = value.split_once('.').unwrap_or((value, ""));
    if whole.len() != 14
        || fractional.len() > 32
        || !whole
            .bytes()
            .chain(fractional.bytes())
            .all(|byte| byte.is_ascii_digit())
    {
        return Err(Error::Invalid);
    }
    let time = NaiveDateTime::parse_from_str(whole, "%Y%m%d%H%M%S").map_err(|_| Error::Invalid)?;
    let mut nanos = 0;
    for (index, digit) in fractional.bytes().take(9).enumerate() {
        nanos += i64::from(digit - b'0') * 10_i64.pow(8 - index as u32);
    }
    Ok((time.and_utc().timestamp(), nanos))
}

#[test]
fn structured_list_preserves_names_and_excludes_navigation_entries() {
    let view = parse(
        concat!(
            "Type=cdir; .\r\n",
            "type=pdir; ..\r\n",
            "type=file;size=5;modify=20260617011133.25;unique=a-1;  開 始;type=i.exe\r\n",
            "type=OS.unix=slink; link\r\n",
        )
        .as_bytes(),
    )
    .unwrap();
    assert_eq!(view.items[0].name, " 開 始;type=i.exe");
    assert_eq!(view.items[0].size, Some(5));
    assert_eq!(view.items[0].modified.unwrap().1, 250_000_000);
    assert_eq!(view.omitted[0].name, "link");
    assert_eq!(view.total(), 2);
    assert!(parse(b"size=3; a\r\n").is_err());
    assert!(parse(b"type=file;size=1;size=2; a\r\n").is_err());
}
