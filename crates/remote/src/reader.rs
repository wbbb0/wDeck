use super::*;
use crate::private_io::{Secret, Sensitive};
use crate::save::{Action, SavePath};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{Read, Write},
    os::fd::FromRawFd,
};

pub trait Provider {
    fn make_save_directory(&mut self, _dir: &SaveDirectory) -> Result<()> {
        Err(NetworkError::Invalid)
    }

    fn publish_save(
        &mut self,
        _target: &SaveTarget,
        _data: &[u8],
        _commit: &mut dyn FnMut() -> Result<()>,
    ) -> Result<bool> {
        Err(NetworkError::Invalid)
    }

    fn list(&mut self, path: &[String]) -> Result<DirectoryListing>;
    fn stat(&mut self, path: &[String]) -> std::result::Result<FileDetails, ReadFailure>;
    fn stream(
        &mut self,
        path: &[String],
        spec: ReadSpec,
        sink: &mut dyn FnMut(ReadEvent<'_>) -> Result<bool>,
    ) -> std::result::Result<bool, ReadFailure>;
}

const WINDOW: usize = 64 * 1024;

#[derive(Serialize, Deserialize)]
pub struct ReadSpec {
    pub expected: Option<FileDetails>,
    pub offset: u64,
    pub probes: Vec<(u64, usize)>,
    pub limit: u64,
}

impl ReadSpec {
    pub fn validate(&self, size: Option<u64>) -> Result<()> {
        if size.is_some_and(|size| size > self.limit) {
            return Err(NetworkError::Limit);
        }
        if self.limit > i64::MAX as u64
            || self.probes.len() > 4
            || (self.offset != 0
                && (self.probes.is_empty()
                    || self.expected.is_none()
                    || size.is_none_or(|size| self.offset > size)))
        {
            return Err(NetworkError::Invalid);
        }
        let mut last = 0;
        for &(offset, bytes) in &self.probes {
            if bytes == 0 || bytes > WINDOW || offset < last {
                return Err(NetworkError::Invalid);
            }
            last = offset
                .checked_add(bytes as u64)
                .filter(|end| *end <= self.offset)
                .ok_or(NetworkError::Invalid)?;
        }
        Ok(())
    }
}

pub enum ReadEvent<'a> {
    Start(FileDetails),
    Probe(&'a [u8]),
    Data(&'a [u8]),
}
#[derive(Serialize, Deserialize)]
pub(super) enum Request {
    Connect(Endpoint),
    List(Vec<String>),
    Stat(Vec<String>),
    Read(Vec<String>, ReadSpec),
    Resume(bool),
    SaveDirectory(SavePath),
    Publish(SavePath, Action, usize),
}
#[derive(Serialize, Deserialize)]
pub(super) enum Reply {
    Ok,
    List(DirectoryListing),
    Stamp(FileDetails),
    Start(FileDetails),
    Probe(usize),
    Chunk(usize),
    Restart,
    Prepared,
    Published(bool),
    Error(NetworkError),
    ReadError(ReadFailure),
}

fn reply(out: &mut std::fs::File, msg: &Reply) -> Result<()> {
    wdeck_protocol::send(out, msg, wdeck_protocol::EVENT_LIMIT).map_err(|_| NetworkError::Offline)
}
fn run(
    out: &mut std::fs::File,
    connect: impl FnOnce(Endpoint, Secret) -> Result<Box<dyn Provider>>,
) -> Result<()> {
    // Bubblewrap exposes only the executable, read-only OS files and private scratch.
    unsafe {
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
    }
    // This subprocess owns stdin. Read the short password into wipeable
    // storage without retaining a second copy in a buffered stdin reader.
    let mut input = unsafe { File::from_raw_fd(libc::STDIN_FILENO) };
    let Ok(Request::Connect(endpoint)) =
        wdeck_protocol::receive(&mut input, wdeck_protocol::REQUEST_LIMIT)
    else {
        return Err(NetworkError::Invalid);
    };
    validate(&endpoint)?;
    let mut size = [0; 1];
    input
        .read_exact(&mut size)
        .map_err(|_| NetworkError::Invalid)?;
    let mut bytes = Sensitive(vec![0; size[0] as usize]);
    input
        .read_exact(&mut bytes.0)
        .map_err(|_| NetworkError::Invalid)?;
    let pass = Secret::new(
        std::str::from_utf8(&bytes.0)
            .map_err(|_| NetworkError::Invalid)?
            .to_owned(),
    )?;
    drop(bytes);
    let mut provider = connect(endpoint.clone(), pass)?;
    reply(out, &Reply::Ok)?;
    out.flush().map_err(|_| NetworkError::Offline)?;
    while let Ok(request) = wdeck_protocol::receive(&mut input, wdeck_protocol::REQUEST_LIMIT) {
        match request {
            Request::Connect(..) | Request::Resume(..) => return Err(NetworkError::Invalid),
            Request::SaveDirectory(path) => {
                provider.make_save_directory(&path.directory(&endpoint)?)?;
                reply(out, &Reply::Ok)?;
            }
            Request::Publish(path, action, len) => {
                let target = path.target(&endpoint, action, len)?;
                let mut data = vec![0; len];
                input
                    .read_exact(&mut data)
                    .map_err(|_| NetworkError::Offline)?;
                let published = provider.publish_save(&target, &data, &mut || {
                    reply(out, &Reply::Prepared)?;
                    match wdeck_protocol::receive(&mut input, wdeck_protocol::REQUEST_LIMIT) {
                        Ok(Request::Resume(true)) => Ok(()),
                        _ => Err(NetworkError::Cancelled),
                    }
                })?;
                reply(out, &Reply::Published(published))?;
            }
            Request::List(parts) => reply(out, &Reply::List(provider.list(&parts)?))?,
            Request::Stat(parts) => match provider.stat(&parts) {
                Ok(stamp) => reply(out, &Reply::Stamp(stamp))?,
                Err(failure) => {
                    reply(out, &Reply::ReadError(failure))?;
                    return Ok(());
                }
            },
            Request::Read(parts, spec) => {
                let result = provider.stream(&parts, spec, &mut |event| match event {
                    ReadEvent::Start(stamp) => {
                        reply(out, &Reply::Start(stamp))?;
                        Ok(true)
                    }
                    ReadEvent::Probe(data) => {
                        reply(out, &Reply::Probe(data.len()))?;
                        out.write_all(data).map_err(|_| NetworkError::Offline)?;
                        let Ok(Request::Resume(accept)) =
                            wdeck_protocol::receive(&mut input, wdeck_protocol::REQUEST_LIMIT)
                        else {
                            return Err(NetworkError::Invalid);
                        };
                        Ok(accept)
                    }
                    ReadEvent::Data(data) => {
                        reply(out, &Reply::Chunk(data.len()))?;
                        out.write_all(data).map_err(|_| NetworkError::Offline)?;
                        Ok(true)
                    }
                });
                match result {
                    Ok(true) => reply(out, &Reply::Ok)?,
                    Ok(false) => reply(out, &Reply::Restart)?,
                    Err(failure) => {
                        reply(out, &Reply::ReadError(failure))?;
                        return Ok(());
                    }
                }
            }
        }
        out.flush().map_err(|_| NetworkError::Offline)?;
    }
    Ok(())
}
pub fn reader_main() -> std::process::ExitCode {
    reader_process(|endpoint, pass| Ok(Box::new(smb::Smb::connect(endpoint, pass)?)))
}

/// Alternate isolated reader entry point. Shares framing and credential
/// handling while keeping its network library out of the SMB process.
pub fn reader_main_with(
    connect: impl FnOnce(Endpoint, &str) -> Result<Box<dyn Provider>>,
) -> std::process::ExitCode {
    reader_process(|endpoint, password| {
        let password =
            std::str::from_utf8(password.as_bytes()).map_err(|_| NetworkError::Invalid)?;
        connect(endpoint, password)
    })
}

fn reader_process(
    connect: impl FnOnce(Endpoint, Secret) -> Result<Box<dyn Provider>>,
) -> std::process::ExitCode {
    // Third-party libraries can write diagnostics to stdout even at debug
    // level zero. Keep all of that output off the framed data channel.
    let mut out = unsafe {
        let fd = libc::fcntl(libc::STDOUT_FILENO, libc::F_DUPFD_CLOEXEC, 3);
        if fd < 0 || libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO) < 0 {
            return std::process::ExitCode::FAILURE;
        }
        std::fs::File::from_raw_fd(fd)
    };
    if let Err(e) = run(&mut out, connect) {
        let _ = reply(&mut out, &Reply::Error(e));
    }
    std::process::ExitCode::SUCCESS
}

#[test]
fn range_windows_are_bounded_and_must_be_inside_the_read_offset() {
    let stamp = FileStamp {
        size: 6 * 1024 * 1024 * 1024,
        modified: (100, 0),
        changed: None,
        file_number: std::num::NonZeroU64::new(5),
    };
    let boundary = 5 * 1024 * 1024 * 1024;
    let mut spec = ReadSpec {
        expected: Some(stamp.into()),
        offset: boundary,
        probes: vec![(0, WINDOW), (boundary - WINDOW as u64, WINDOW)],
        limit: i64::MAX as u64,
    };
    assert!(spec.validate(Some(stamp.size)).is_ok());
    spec.probes.push((boundary, 1));
    assert_eq!(spec.validate(Some(stamp.size)), Err(NetworkError::Invalid));
    spec.probes.pop();
    spec.probes[1].0 = u64::MAX - 1;
    assert_eq!(spec.validate(Some(stamp.size)), Err(NetworkError::Invalid));
    spec.probes[1].0 = 4;
    assert_eq!(spec.validate(Some(stamp.size)), Err(NetworkError::Invalid));
}
