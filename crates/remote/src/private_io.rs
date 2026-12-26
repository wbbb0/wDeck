use std::{
    io::{self, Read, Write},
    os::fd::AsRawFd,
    time::{Duration, Instant},
};

use crate::{NetworkError, Result};

pub(crate) const MAX_PASSWORD: usize = 255;
pub(crate) struct Secret(String);

impl Secret {
    pub(crate) fn new(value: String) -> Result<Self> {
        let secret = Self(value);
        if secret.as_bytes().len() > MAX_PASSWORD || secret.as_bytes().contains(&0) {
            return Err(NetworkError::Invalid);
        }
        Ok(secret)
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        self.0.as_bytes()
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        wipe(unsafe { self.0.as_bytes_mut() });
    }
}

pub(crate) fn wipe(bytes: &mut [u8]) {
    for byte in bytes {
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
}

pub(crate) struct Sensitive(pub Vec<u8>);

impl Drop for Sensitive {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

pub(crate) struct Deadline<'a> {
    until: Instant,
    stop: &'a dyn Fn() -> bool,
}
impl<'a> Deadline<'a> {
    pub(crate) fn new(duration: Duration, stop: &'a dyn Fn() -> bool) -> Self {
        Self {
            until: Instant::now() + duration,
            stop,
        }
    }

    pub(crate) fn check(&self) -> Result<()> {
        if (self.stop)() {
            return Err(NetworkError::Cancelled);
        }
        if Instant::now() >= self.until {
            return Err(NetworkError::Timeout);
        }
        Ok(())
    }

    pub(crate) fn pause(&self) -> Result<()> {
        self.check()?;
        std::thread::sleep(
            Duration::from_millis(20).min(self.until.saturating_duration_since(Instant::now())),
        );
        self.check()
    }

    fn ready(&self, fd: &impl AsRawFd, events: libc::c_short) -> Result<()> {
        let mut item = libc::pollfd {
            fd: fd.as_raw_fd(),
            events,
            revents: 0,
        };
        loop {
            self.check()?;
            let ms = self
                .until
                .saturating_duration_since(Instant::now())
                .as_millis()
                .clamp(1, 25) as i32;
            match unsafe { libc::poll(&mut item, 1, ms) } {
                0 => continue,
                -1 if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => continue,
                -1 => return Err(NetworkError::Offline),
                _ => return self.check(),
            }
        }
    }

    pub(crate) fn read(&self, input: &mut (impl Read + AsRawFd), buf: &mut [u8]) -> Result<usize> {
        loop {
            self.ready(input, libc::POLLIN)?;
            match input.read(buf) {
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                    ) =>
                {
                    continue
                }
                Err(_) => return Err(NetworkError::Offline),
                Ok(n) => return Ok(n),
            }
        }
    }

    pub(crate) fn write(&self, out: &mut (impl Write + AsRawFd), mut bytes: &[u8]) -> Result<()> {
        while !bytes.is_empty() {
            self.ready(out, libc::POLLOUT)?;
            match out.write(bytes) {
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                    ) =>
                {
                    continue
                }
                Err(_) | Ok(0) => return Err(NetworkError::Offline),
                Ok(n) => bytes = &bytes[n..],
            }
        }
        Ok(())
    }
}

pub(crate) fn nonblocking(fd: &impl AsRawFd) -> io::Result<()> {
    let fd = fd.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
