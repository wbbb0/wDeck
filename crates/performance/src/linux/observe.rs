//! Read-only Gamescope feed for a base window verified by Session. No
//! journal, profile or frame-limit authority is obtained by this endpoint.
use super::{compositor_peer, compositor_socket, wayland::Limiter, Options};
use std::{
    io,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{ffi::OsStrExt, net::UnixStream},
    },
    path::Path,
    time::{Duration, Instant},
};

const WAIT: Duration = Duration::from_millis(240);

pub struct FrameReader {
    app: u32,
    wire: Limiter,
}

/// One v3 request on a private connection. This endpoint never binds the
/// performance feedback version or exposes the display's write controls.
pub struct Screenshot(Limiter);

/// Cancellation cannot issue a second request or change display settings.
pub struct ScreenshotCancel(UnixStream);

impl ScreenshotCancel {
    pub fn cancel(&self) {
        let _ = self.0.shutdown(std::net::Shutdown::Both);
    }
}

#[derive(Clone, Copy)]
pub enum ScreenshotMode {
    BasePlane = 1,
    FullComposition = 3,
}

impl Screenshot {
    pub fn open() -> Option<Self> {
        let path = Options::main_socket()?;
        let info = compositor_socket(&path).ok()?;
        let socket = connect(&path).ok()?;
        let (uid, _, _) = compositor_peer(&path, &info, &socket).ok()?;
        // SAFETY: geteuid has no arguments or memory preconditions.
        if uid != unsafe { libc::geteuid() } {
            return None;
        }
        Limiter::bind_version(socket, WAIT, 3).ok().map(Self)
    }

    pub fn interrupt(&self) -> io::Result<ScreenshotCancel> {
        self.0.stream().try_clone().map(ScreenshotCancel)
    }

    pub fn take(
        mut self,
        path: &Path,
        mode: ScreenshotMode,
        deadline: Instant,
    ) -> Result<(), String> {
        self.0.screenshot(path, mode as u32, deadline)
    }
}

impl FrameReader {
    pub fn open(app: u32) -> Option<Self> {
        if app == 0 {
            return None;
        }
        let path = Options::main_socket()?;
        let info = compositor_socket(&path).ok()?;
        let socket = connect(&path).ok()?;
        compositor_peer(&path, &info, &socket).ok()?;
        let wire = Limiter::bind(socket, WAIT).ok()?;
        Some(Self { app, wire })
    }

    /// A measured presentation interval in ns. Drop this feed on `None`.
    pub fn interval_ns(&mut self) -> Option<u64> {
        self.wire.observe_interval(self.app, Instant::now() + WAIT)
    }
}

// A stalled compositor may not even accept new connections. A blocking
// connect has no read timeout, so decline a full Unix socket backlog.
fn connect(path: &Path) -> io::Result<UnixStream> {
    let name = path.as_os_str().as_bytes();
    // All-zero sun_path supplies the required trailing NUL.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if name.len() >= address.sun_path.len() || name.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    address.sun_family = libc::AF_UNIX as _;
    for (dest, byte) in address.sun_path.iter_mut().zip(name) {
        *dest = *byte as _;
    }
    // Owned by stream below on success, automatically closed on every error.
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
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    let len = std::mem::offset_of!(libc::sockaddr_un, sun_path) + name.len() + 1;
    // len includes only the initialized address and its trailing NUL.
    let result = unsafe {
        libc::connect(
            stream.as_raw_fd(),
            std::ptr::from_ref(&address).cast(),
            len as libc::socklen_t,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    stream.set_nonblocking(false)?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feed_never_uses_a_null_application_or_a_regular_file() {
        assert!(FrameReader::open(0).is_none());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("display");
        std::fs::write(&path, b"").unwrap();
        assert!(compositor_socket(&path).is_err());
        assert!(connect(&path).is_err());
    }
}
