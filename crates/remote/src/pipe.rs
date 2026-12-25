use super::{
    reader::{Reply, Request},
    *,
};
use std::{
    io::{self, Read},
    os::fd::AsRawFd,
    process::{Child, Command, Stdio},
};
struct Input<'a> {
    child: &'a mut Child,
    stop: &'a dyn Fn() -> bool,
    deadline: Instant,
}
impl Read for Input<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let out = self.child.stdout.as_mut().unwrap();
        while !(self.stop)() && Instant::now() < self.deadline {
            let mut fd = libc::pollfd {
                fd: out.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            match unsafe { libc::poll(&mut fd, 1, 50) } {
                0 => continue,
                -1 => return Err(io::Error::last_os_error()),
                _ => return out.read(buf),
            }
        }
        Err(io::ErrorKind::TimedOut.into())
    }
}
// Linux delivers the parent-death signal when the spawning *thread* exits.
// Queries and imports use short-lived threads. Keep a small, sleeping owner
// alive for exactly the cached process lifetime, including between queries.
pub(super) struct Pipe {
    child: Child,
    _owner: std::sync::mpsc::Sender<()>,
}
impl Drop for Pipe {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
impl Pipe {
    pub fn start(ep: Endpoint, pass: String, stop: &dyn Fn() -> bool) -> Result<Self> {
        let (ready, child) = std::sync::mpsc::sync_channel(0);
        let (owner, released) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("network-reader".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                if ready.send(Self::spawn()).is_ok() {
                    let _ = released.recv();
                }
            })
            .map_err(|_| NetworkError::Unavailable)?;
        let mut child = Self {
            child: child.recv().map_err(|_| NetworkError::Unavailable)??,
            _owner: owner,
        };
        child.send(&Request::Connect(ep, pass))?;
        match child.read(stop)? {
            Reply::Ok => Ok(child),
            _ => Err(NetworkError::Unavailable),
        }
    }
    fn spawn() -> Result<Child> {
        Command::new("/usr/bin/bwrap")
            .args([
                "--die-with-parent",
                "--new-session",
                "--unshare-pid",
                "--unshare-ipc",
                "--unshare-uts",
                "--ro-bind",
                "/usr",
                "/usr",
                "--ro-bind",
                "/etc",
                "/etc",
                "--ro-bind-try",
                "/run/systemd/resolve",
                "/run/systemd/resolve",
                "--ro-bind-try",
                "/lib",
                "/lib",
                "--ro-bind-try",
                "/lib64",
                "/lib64",
                "--proc",
                "/proc",
                "--dev",
                "/dev",
                "--tmpfs",
                "/tmp",
                "--ro-bind",
            ])
            .arg(std::env::current_exe().map_err(|_| NetworkError::Unavailable)?)
            .args(["/reader", "--", "/reader", "--network-reader"])
            .current_dir("/")
            .env_clear()
            .env("LANG", "C.UTF-8")
            .env("KRB5_CONFIG", "/dev/null")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| NetworkError::Unavailable)
    }
    fn send(&mut self, request: &Request) -> Result<()> {
        wdeck_protocol::send(
            self.child.stdin.as_mut().unwrap(),
            request,
            wdeck_protocol::REQUEST_LIMIT,
        )
        .map_err(|_| NetworkError::Offline)
    }
    fn input<'a>(&'a mut self, stop: &'a dyn Fn() -> bool) -> Input<'a> {
        Input {
            child: &mut self.child,
            stop,
            deadline: Instant::now() + Duration::from_secs(6),
        }
    }
    fn read(&mut self, stop: &dyn Fn() -> bool) -> Result<Reply> {
        let mut input = self.input(stop);
        match wdeck_protocol::receive(&mut input, wdeck_protocol::EVENT_LIMIT) {
            Ok(Reply::Error(error)) => Err(error),
            Ok(reply) => Ok(reply),
            Err(_) if stop() => Err(NetworkError::Cancelled),
            Err(_) if Instant::now() >= input.deadline => Err(NetworkError::Timeout),
            Err(_) => Err(NetworkError::Offline),
        }
    }
    pub fn list(
        &mut self,
        path: &[String],
        shares: bool,
        stop: &dyn Fn() -> bool,
    ) -> Result<Vec<RemoteItem>> {
        self.send(&Request::List(path.to_owned(), shares))?;
        match self.read(stop)? {
            Reply::List(items) if items.len() <= MAX_LIST => {
                for item in &items {
                    check_name(&item.name)?
                }
                Ok(items)
            }
            _ => Err(NetworkError::Invalid),
        }
    }
    pub fn stream(
        &mut self,
        path: &[String],
        stop: &dyn Fn() -> bool,
        mut sink: impl FnMut(&[u8]) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        self.send(&Request::Read(path.to_owned()))?;
        let mut buf = vec![0; CHUNK];
        loop {
            match self.read(stop)? {
                Reply::Chunk(n) if n > 0 && n <= buf.len() => {
                    self.input(stop).read_exact(&mut buf[..n])?;
                    sink(&buf[..n])?;
                }
                Reply::Ok => return Ok(()),
                _ => return Err(NetworkError::Invalid.into()),
            }
        }
    }
}
