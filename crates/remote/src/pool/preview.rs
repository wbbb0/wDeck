//! An auxiliary read of one selected executable. Nothing from this reader
//! participates in the transfer plan, resume checkpoints or cached lanes.
use super::{Client, LoginRevision, Reader};
use crate::{
    check_parts, FileDetails, FileVersion, ListedVersion, NetworkError, NetworkProtocol, ReadSpec,
};
use std::{
    io::{self, Write},
    path::Path,
    time::{Duration, Instant},
};

pub const EXE_PREVIEW_LIMIT: u64 = 16 * 1024 * 1024;
const PREVIEW_TIME: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub enum PreviewError {
    TooLarge { size: u64, limit: u64 },
    UnknownSize,
    Timeout,
    Cancelled,
    Remote(NetworkError),
    Write(io::Error),
}

impl From<NetworkError> for PreviewError {
    fn from(error: NetworkError) -> Self {
        match error {
            NetworkError::Cancelled => Self::Cancelled,
            NetworkError::Timeout => Self::Timeout,
            other => Self::Remote(other),
        }
    }
}

fn failure(error: anyhow::Error) -> PreviewError {
    if let Some(error) = error.downcast_ref::<NetworkError>() {
        return (*error).into();
    }
    match error.downcast::<io::Error>() {
        Ok(error) => PreviewError::Write(error),
        Err(_) => PreviewError::Remote(NetworkError::Offline),
    }
}

impl Client {
    /// Worker only. The caller binds the selected entry to its import source,
    /// passes the full connection-relative path and owns the private output.
    /// Discard the output on every error, including cancellation after a write.
    pub fn preview_file(
        &self,
        path: &[String],
        login: &LoginRevision,
        remaining: u64,
        deadline: Instant,
        cancelled: &dyn Fn() -> bool,
        out: &mut dyn Write,
    ) -> Result<FileVersion, PreviewError> {
        let deadline = deadline.min(Instant::now() + PREVIEW_TIME);
        let endpoint = &self.0.endpoint;
        check_parts(path)?;
        if !matches!(
            endpoint.protocol,
            NetworkProtocol::Smb { .. } | NetworkProtocol::WebDav
        ) || path.len() <= usize::from(endpoint.server_root())
            || !path
                .last()
                .and_then(|name| Path::new(name).extension())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        {
            return Err(NetworkError::Invalid.into());
        }
        let interrupted = || cancelled() || !self.login_is_current(login);
        let stop = || interrupted() || Instant::now() >= deadline;
        let mut owner = None;
        let result = (|| {
            if remaining == 0 {
                return Err(NetworkError::Limit.into());
            }
            let pipe = self.auxiliary_pipe(login, &stop, |handle| owner = Some(handle))?;
            let mut reader = Reader {
                pipe,
                root: None,
                stopped: &stop,
                failed: false,
                slot: &self.0,
                generation: login.generation,
            };
            read_exe(&mut reader, path, remaining.min(EXE_PREVIEW_LIMIT), out)
        })();
        // Drop the private pipes first, then wait for kill + wait even on
        // connect timeout. A new preview cannot race a still-running reader.
        if let Some(owner) = owner {
            owner.join().map_err(|_| NetworkError::Unavailable)?;
        }
        if interrupted() {
            Err(PreviewError::Cancelled)
        } else if Instant::now() >= deadline {
            Err(PreviewError::Timeout)
        } else {
            result
        }
    }
}

fn read_exe(
    reader: &mut Reader,
    path: &[String],
    limit: u64,
    out: &mut dyn Write,
) -> Result<FileVersion, PreviewError> {
    let mut listing = reader.selected_parent(path, false)?;
    let name = path.last().ok_or(NetworkError::Invalid)?;
    let index = listing
        .items
        .iter()
        .position(|entry| &entry.name == name)
        .ok_or(NetworkError::Changed)?;
    // A directory can contain thousands of siblings. Release it before
    // waiting for metadata or the body of this one selection.
    let item = listing.items.swap_remove(index);
    let listed = listing.versions.get_mut(index).and_then(Option::take);
    drop(listing);
    let mut expected = if item.size.is_none() {
        Some(reader.stat(path).map_err(failure)?)
    } else {
        None
    };
    let size = item
        .size
        .or_else(|| expected.as_ref().and_then(|file| file.size))
        .ok_or(PreviewError::UnknownSize)?;
    if size > limit {
        return Err(PreviewError::TooLarge { size, limit });
    }
    // Carry a strong directory tag through to the conditional GET, even
    // when HEAD supplied only a missing length. Never mix two versions.
    if let Some(ListedVersion::WebDav { etag }) = &listed {
        let file = expected.get_or_insert(FileDetails {
            size: Some(size),
            modified: item.modified,
            version: FileVersion::WebDav { etag: None },
        });
        let FileVersion::WebDav { etag: observed } = &mut file.version else {
            return Err(NetworkError::Changed.into());
        };
        if observed.is_none() {
            observed.clone_from(etag);
        } else if etag.is_some() && observed != etag {
            return Err(NetworkError::Changed.into());
        }
    }
    let spec = ReadSpec {
        expected,
        offset: 0,
        probes: Vec::new(),
        limit: size,
    };
    let mut version = None;
    // Both sides of the pipe enforce the measured size. The provider also
    // verifies SMB's open handle at EOF or the DAV response framing.
    let check_open = |opened: &FileDetails| {
        let changed = match (&listed, &opened.version) {
            (
                Some(ListedVersion::Smb {
                    changed: Some(time),
                    ..
                }),
                FileVersion::Smb { change, .. },
            ) => change.as_ref() != Some(time),
            _ => false,
        };
        if changed
            || opened.size != Some(size)
            || item
                .modified
                .zip(opened.modified)
                .is_some_and(|(a, b)| a != b)
        {
            return false;
        }
        version = Some(opened.version.clone());
        true
    };
    let complete = reader
        .pipe
        .stream(path, spec, &[], reader.stopped, check_open, |bytes| {
            Ok(out.write_all(bytes)?)
        })
        .map_err(failure)?;
    if !complete {
        return Err(NetworkError::Changed.into());
    }
    out.flush().map_err(PreviewError::Write)?;
    version.ok_or_else(|| NetworkError::Changed.into())
}
