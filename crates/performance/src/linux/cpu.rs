//! The supervisor's administrator-installed helper owns the frequency limits
//! and their recovery. Only three mode bytes can be sent on this connection.
use super::socket_peer;
use crate::CpuAcceleration;
use std::{
    io::{self, Read, Write},
    mem,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::net::UnixStream,
    },
    time::Duration,
};

pub(crate) struct Lease {
    socket: UnixStream,
    pub mode: CpuAcceleration,
}

pub(crate) fn lease_socket(channel: &str) -> io::Result<UnixStream> {
    // Nonblocking connect also bounds a full listen backlog. The leading
    // NUL denotes a Linux abstract address, with no filesystem residue.
    let name = format!("\0wdeck-{channel}-v1-{}", unsafe { libc::getppid() });
    if name.len() > 107 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // sockaddr_un contains only integers and a fixed-size byte array.
    let mut address: libc::sockaddr_un = unsafe { mem::zeroed() };
    address.sun_family = libc::AF_UNIX as _;
    for (out, byte) in address.sun_path.iter_mut().zip(name.bytes()) {
        *out = byte as _;
    }
    let length = mem::offset_of!(libc::sockaddr_un, sun_path) + name.len();
    // The new descriptor is owned exclusively by socket on success.
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let socket = unsafe { UnixStream::from_raw_fd(fd) };
    if unsafe { libc::connect(socket.as_raw_fd(), (&raw const address).cast(), length as _) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if !matches!(socket_peer(&socket), Ok((0, _))) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    socket.set_nonblocking(false)?;
    Ok(socket)
}

impl Lease {
    pub fn connect() -> io::Result<Self> {
        Self::handshake(lease_socket("power")?)
    }

    fn handshake(socket: UnixStream) -> io::Result<Self> {
        let timeout = Some(Duration::from_millis(500));
        socket.set_read_timeout(timeout)?;
        socket.set_write_timeout(timeout)?;
        let mut lease = Self {
            socket,
            mode: CpuAcceleration::Auto,
        };
        lease.confirm(CpuAcceleration::Auto)?;
        Ok(lease)
    }

    pub fn set(&mut self, mode: CpuAcceleration) -> io::Result<()> {
        self.socket.write_all(&[b'0' + mode as u8])?;
        self.confirm(mode)
    }

    fn confirm(&mut self, mode: CpuAcceleration) -> io::Result<()> {
        let mut response = [0];
        self.socket.read_exact(&mut response)?;
        if response[0] != b'0' + mode as u8 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.mode = mode;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirms_each_mode_and_never_accepts_a_stale_receipt() {
        let (one, mut two) = UnixStream::pair().unwrap();
        two.write_all(b"1").unwrap();
        let mut lease = Lease::handshake(one).unwrap();
        assert_eq!(lease.mode, CpuAcceleration::Auto);
        for (byte, mode) in b"012".iter().zip(CpuAcceleration::ALL) {
            two.write_all(&[*byte]).unwrap();
            lease.set(mode).unwrap();
            let mut out = [0];
            two.read_exact(&mut out).unwrap();
            assert_eq!(out, [*byte]);
            assert_eq!(lease.mode, mode);
        }
        two.write_all(b"2").unwrap();
        assert!(lease.set(CpuAcceleration::Off).is_err());
        assert_eq!(lease.mode, CpuAcceleration::Sustained);
        drop(two);
        assert!(lease.set(CpuAcceleration::Auto).is_err());
    }

    #[test]
    fn rejects_incompatible_or_disconnected_helpers() {
        let (one, mut two) = UnixStream::pair().unwrap();
        two.write_all(b"?").unwrap();
        assert!(Lease::handshake(one).is_err());
        let (one, two) = UnixStream::pair().unwrap();
        drop(two);
        assert!(Lease::handshake(one).is_err());
    }
}
