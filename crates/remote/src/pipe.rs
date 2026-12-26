use super::{
    private_io::{nonblocking, Deadline, Secret},
    reader::{Reply, Request},
    *,
};
use std::{
    io::{self, Read},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::mpsc,
    time::Duration,
};

const IO_TIME: Duration = Duration::from_secs(6);

struct Input<'a> {
    out: &'a mut ChildStdout,
    deadline: Deadline<'a>,
}
impl Read for Input<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.deadline.read(self.out, buf).map_err(io::Error::other)
    }
}

// Linux delivers the parent-death signal when the spawning thread exits.
// The owner reaps the child when the pipes are dropped, letting the session
// invalidate and release cached processes without waiting for child exit.
pub(super) struct Pipe {
    stdin: ChildStdin,
    stdout: ChildStdout,
    _owner: mpsc::Sender<()>,
}

impl Pipe {
    pub fn start(ep: Endpoint, pass: Option<&Secret>, stop: &dyn Fn() -> bool) -> Result<Self> {
        if stop() {
            return Err(NetworkError::Cancelled);
        }
        let (ready, child) = mpsc::sync_channel(0);
        let (owner, released) = mpsc::channel();
        std::thread::Builder::new()
            .name("network-reader".into())
            .stack_size(256 * 1024)
            .spawn(move || match Self::spawn() {
                Ok(mut child) => {
                    let fds = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
                    if ready.send(Ok(fds)).is_ok() {
                        let _ = released.recv();
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                }
                Err(err) => {
                    let _ = ready.send(Err(err));
                }
            })
            .map_err(|_| NetworkError::Unavailable)?;
        let deadline = Deadline::new(IO_TIME, stop);
        let (stdin, stdout) = loop {
            deadline.check()?;
            match child.recv_timeout(Duration::from_millis(25)) {
                Ok(fds) => break fds?,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(_) => return Err(NetworkError::Unavailable),
            }
        };
        nonblocking(&stdin).map_err(|_| NetworkError::Unavailable)?;
        nonblocking(&stdout).map_err(|_| NetworkError::Unavailable)?;
        let mut child = Self {
            stdin,
            stdout,
            _owner: owner,
        };
        child.send(&Request::Connect(ep), stop)?;
        let bytes = pass.map_or(&[][..], Secret::as_bytes);
        deadline.write(&mut child.stdin, &[bytes.len() as u8])?;
        deadline.write(&mut child.stdin, bytes)?;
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
    fn send(&mut self, request: &Request, stop: &dyn Fn() -> bool) -> Result<()> {
        let mut frame = Vec::new();
        wdeck_protocol::send(&mut frame, request, wdeck_protocol::REQUEST_LIMIT)
            .map_err(|_| NetworkError::Invalid)?;
        Deadline::new(IO_TIME, stop).write(&mut self.stdin, &frame)
    }

    fn read(&mut self, stop: &dyn Fn() -> bool) -> Result<Reply> {
        let mut input = Input {
            out: &mut self.stdout,
            deadline: Deadline::new(IO_TIME, stop),
        };
        match wdeck_protocol::receive(&mut input, wdeck_protocol::EVENT_LIMIT) {
            Ok(Reply::Error(error)) => Err(error),
            Ok(reply) => Ok(reply),
            Err(error) => Err(error
                .downcast_ref::<io::Error>()
                .and_then(|error| error.get_ref())
                .and_then(|error| error.downcast_ref::<NetworkError>())
                .copied()
                .unwrap_or(NetworkError::Offline)),
        }
    }
    pub fn list(
        &mut self,
        path: &[String],
        shares: bool,
        stop: &dyn Fn() -> bool,
    ) -> Result<Vec<RemoteItem>> {
        self.send(&Request::List(path.to_owned(), shares), stop)?;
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
        self.send(&Request::Read(path.to_owned()), stop)?;
        let mut buf = vec![0; CHUNK];
        loop {
            match self.read(stop)? {
                Reply::Chunk(n) if n > 0 && n <= buf.len() => {
                    let deadline = Deadline::new(IO_TIME, stop);
                    let mut offset = 0;
                    while offset < n {
                        let received = deadline.read(&mut self.stdout, &mut buf[offset..n])?;
                        if received == 0 {
                            return Err(NetworkError::Offline.into());
                        }
                        offset += received;
                    }
                    sink(&buf[..n])?;
                }
                Reply::Ok => return Ok(()),
                _ => return Err(NetworkError::Invalid.into()),
            }
        }
    }
}
