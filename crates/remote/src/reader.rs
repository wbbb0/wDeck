use super::*;
use crate::private_io::{Secret, Sensitive};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{Read, Write},
    os::fd::FromRawFd,
};

pub(super) trait Provider {
    fn list(&mut self, path: &[String], shares: bool) -> Result<Vec<RemoteItem>>;
    fn stream(&mut self, path: &[String], sink: &mut dyn FnMut(&[u8]) -> Result<()>) -> Result<()>;
}
#[derive(Serialize, Deserialize)]
pub(super) enum Request {
    Connect(Endpoint),
    List(Vec<String>, bool),
    Read(Vec<String>),
}
#[derive(Serialize, Deserialize)]
pub(super) enum Reply {
    Ok,
    List(Vec<RemoteItem>),
    Chunk(usize),
    Error(NetworkError),
}

fn reply(out: &mut std::fs::File, msg: &Reply) -> Result<()> {
    wdeck_protocol::send(out, msg, wdeck_protocol::EVENT_LIMIT).map_err(|_| NetworkError::Offline)
}
fn run(out: &mut std::fs::File) -> Result<()> {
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
    validate(&endpoint, true)?;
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
    let mut provider: Box<dyn Provider> = match endpoint.protocol {
        NetworkProtocol::Smb { .. } => Box::new(smb::Smb::connect(endpoint, pass)?),
    };
    reply(out, &Reply::Ok)?;
    out.flush().map_err(|_| NetworkError::Offline)?;
    while let Ok(request) = wdeck_protocol::receive(&mut input, wdeck_protocol::REQUEST_LIMIT) {
        match request {
            Request::Connect(..) => return Err(NetworkError::Invalid),
            Request::List(parts, shares) => {
                reply(out, &Reply::List(provider.list(&parts, shares)?))?
            }
            Request::Read(parts) => {
                provider.stream(&parts, &mut |data| {
                    reply(out, &Reply::Chunk(data.len()))?;
                    out.write_all(data).map_err(|_| NetworkError::Offline)
                })?;
                reply(out, &Reply::Ok)?;
            }
        }
        out.flush().map_err(|_| NetworkError::Offline)?;
    }
    Ok(())
}
pub fn reader_main() -> std::process::ExitCode {
    // Third-party libraries can write diagnostics to stdout even at debug
    // level zero. Keep all of that output off the framed data channel.
    let mut out = unsafe {
        let fd = libc::fcntl(libc::STDOUT_FILENO, libc::F_DUPFD_CLOEXEC, 3);
        if fd < 0 || libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO) < 0 {
            return std::process::ExitCode::FAILURE;
        }
        std::fs::File::from_raw_fd(fd)
    };
    if let Err(e) = run(&mut out) {
        let _ = reply(&mut out, &Reply::Error(e));
    }
    std::process::ExitCode::SUCCESS
}
