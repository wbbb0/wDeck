//! Private stream socket. One marker carrying at most one SCM_RIGHTS file
//! precedes each length-delimited control message and opaque checkpoint.
use super::{Seal, MAX_CHECKPOINT};
use crossbeam_channel::{bounded, Receiver};
use http_download_engine::{Error, Outcome, Progress};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{self, Read, Write},
    mem::{self, size_of},
    net::Shutdown,
    os::{
        fd::{AsRawFd, FromRawFd, RawFd},
        unix::net::UnixStream,
    },
    thread,
    time::Duration,
};

#[derive(Serialize, Deserialize)]
#[serde(remote = "Progress")]
struct ProgressWire {
    bytes: u64,
    total: Option<u64>,
    workers: usize,
    resumable: bool,
    filename: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Outcome")]
struct OutcomeWire {
    bytes: u64,
    workers: usize,
    filename: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Error")]
enum Failure {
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
    Io(#[serde(with = "kind")] io::ErrorKind),
    Http {
        status: u16,
        retry_after: Option<Duration>,
    },
    Busy,
}

mod kind {
    use serde::{Deserialize, Deserializer, Serializer};
    use std::io::ErrorKind;

    pub fn serialize<S: Serializer>(kind: &ErrorKind, s: S) -> Result<S::Ok, S::Error> {
        let errno = match kind {
            ErrorKind::StorageFull => libc::ENOSPC,
            ErrorKind::QuotaExceeded => libc::EDQUOT,
            ErrorKind::PermissionDenied => libc::EACCES,
            ErrorKind::ReadOnlyFilesystem => libc::EROFS,
            ErrorKind::NotFound => libc::ENOENT,
            ErrorKind::FileTooLarge => libc::EFBIG,
            ErrorKind::InvalidInput => libc::EINVAL,
            ErrorKind::OutOfMemory => libc::ENOMEM,
            ErrorKind::TimedOut => libc::ETIMEDOUT,
            _ => libc::EIO,
        };
        s.serialize_i32(errno)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<ErrorKind, D::Error> {
        Ok(std::io::Error::from_raw_os_error(i32::deserialize(d)?).kind())
    }
}

#[derive(Serialize, Deserialize)]
pub(super) enum Message {
    Start {
        token: u64,
        url: String,
        replay: bool,
        direct: bool,
        proxy: Option<String>,
        no_proxy: String,
        max_bytes: u64,
        fallback: bool,
    },
    Cancel(u64),
    Ack {
        token: u64,
        sequence: u64,
        accepted: bool,
    },
    Configure {
        connections: usize,
        per_origin: usize,
        bytes_per_second: Option<u64>,
    },
    Progress {
        token: u64,
        #[serde(with = "ProgressWire")]
        progress: Progress,
    },
    Save {
        token: u64,
        sequence: u64,
        bytes: u64,
    },
    Done {
        token: u64,
        #[serde(with = "OutcomeWire")]
        outcome: Outcome,
        seal: Box<Seal>,
    },
    Failed {
        token: u64,
        #[serde(with = "Failure")]
        error: Error,
    },
}

pub(super) struct Frame {
    pub message: Message,
    pub file: Option<File>,
    pub data: Vec<u8>,
}

impl From<Message> for Frame {
    fn from(message: Message) -> Self {
        Self {
            message,
            file: None,
            data: Vec::new(),
        }
    }
}

const HEADER: usize = 128 * 1024;
const MARKER: u8 = 0x44;
fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

impl Frame {
    pub fn send(self, socket: &mut UnixStream) -> io::Result<()> {
        let header = serde_json::to_vec(&self.message).map_err(|_| invalid())?;
        if header.len() > HEADER || self.data.len() > MAX_CHECKPOINT {
            return Err(invalid());
        }
        marker(socket, self.file.as_ref().map(AsRawFd::as_raw_fd), true)?;
        socket.write_all(&(header.len() as u32).to_le_bytes())?;
        socket.write_all(&(self.data.len() as u32).to_le_bytes())?;
        socket.write_all(&header)?;
        socket.write_all(&self.data)
    }

    fn receive(socket: &mut UnixStream) -> io::Result<Self> {
        let file = marker(socket, None, false)?;
        let mut size = [0; 4];
        socket.read_exact(&mut size)?;
        let len = u32::from_le_bytes(size) as usize;
        socket.read_exact(&mut size)?;
        let aux = u32::from_le_bytes(size) as usize;
        if len > HEADER || aux > MAX_CHECKPOINT {
            return Err(invalid());
        }
        let mut header = vec![0; len];
        socket.read_exact(&mut header)?;
        let message = serde_json::from_slice(&header).map_err(|_| invalid())?;
        if matches!(message, Message::Start { .. }) != file.is_some()
            || (aux > 0 && !matches!(message, Message::Start { .. } | Message::Save { .. }))
        {
            return Err(invalid());
        }
        let mut data = vec![0; aux];
        socket.read_exact(&mut data)?;
        Ok(Self {
            message,
            file,
            data,
        })
    }
}

// Linux closes excess rights on MSG_CTRUNC. Limit the receive buffer to
// CMSG_LEN(1 fd), excluding any alignment padding that could fit a second.
fn marker(socket: &UnixStream, file: Option<RawFd>, send: bool) -> io::Result<Option<File>> {
    let mut byte = MARKER;
    let mut data = libc::iovec {
        iov_base: (&mut byte as *mut u8).cast(),
        iov_len: 1,
    };
    let mut control = [0usize; 8];
    // SAFETY: the aligned ancillary buffer covers CMSG_SPACE(one fd). All
    // pointers below live until the syscall returns. Received rights become
    // owned Files before any error path can discard them.
    unsafe {
        let mut msg: libc::msghdr = mem::zeroed();
        msg.msg_iov = &mut data;
        msg.msg_iovlen = 1;
        let len = libc::CMSG_LEN(size_of::<RawFd>() as u32) as usize;
        if !send || file.is_some() {
            msg.msg_control = control.as_mut_ptr().cast();
            msg.msg_controllen = len;
        }
        if let Some(fd) = file {
            msg.msg_controllen = libc::CMSG_SPACE(size_of::<RawFd>() as u32) as usize;
            let header = libc::CMSG_FIRSTHDR(&msg);
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            (*header).cmsg_len = len;
            libc::CMSG_DATA(header).cast::<RawFd>().write_unaligned(fd);
        }
        let count = loop {
            let n = if send {
                libc::sendmsg(socket.as_raw_fd(), &msg, libc::MSG_NOSIGNAL)
            } else {
                libc::recvmsg(socket.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC)
            };
            if n >= 0 {
                break n;
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        };
        let header = libc::CMSG_FIRSTHDR(&msg);
        let received = if !send && !header.is_null() {
            if (*header).cmsg_level != libc::SOL_SOCKET
                || (*header).cmsg_type != libc::SCM_RIGHTS
                || (*header).cmsg_len != len
            {
                return Err(invalid());
            }
            Some(File::from_raw_fd(
                libc::CMSG_DATA(header).cast::<RawFd>().read_unaligned(),
            ))
        } else {
            None
        };
        if count != 1 || byte != MARKER || msg.msg_flags & (libc::MSG_CTRUNC | libc::MSG_TRUNC) != 0
        {
            return Err(invalid());
        }
        Ok(received)
    }
}

/// A blocked peer can never prevent the coordinator from handling a stop
/// deadline. Closing the socket wakes the reader, dropping the queue also
/// releases a sender blocked behind an undrained frame.
pub(super) struct Link {
    pub writer: UnixStream,
    pub incoming: Receiver<Frame>,
    reader: Option<thread::JoinHandle<()>>,
}

impl Link {
    pub fn new(writer: UnixStream) -> io::Result<Self> {
        writer.set_write_timeout(Some(Duration::from_millis(500)))?;
        let mut socket = writer.try_clone()?;
        let (sender, incoming) = bounded(8);
        let reader = thread::Builder::new()
            .name("download-ipc".into())
            .spawn(move || {
                while let Ok(frame) = Frame::receive(&mut socket) {
                    if sender.send(frame).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            writer,
            incoming,
            reader: Some(reader),
        })
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        let _ = self.writer.shutdown(Shutdown::Both);
        self.incoming = crossbeam_channel::never();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}
