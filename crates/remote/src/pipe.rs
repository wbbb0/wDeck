use super::{
    private_io::{nonblocking, Deadline, Secret},
    reader::{ReadSpec, Reply, Request},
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
    server_root: bool,
    login_pending: bool,
    // Listing evidence cannot survive reconnecting a transfer subprocess.
    save_session: Option<std::sync::Arc<()>>,
}

impl Pipe {
    pub fn start(ep: Endpoint, pass: Option<&Secret>, stop: &dyn Fn() -> bool) -> Result<Self> {
        Self::start_with_owner(ep, pass, stop, drop)
    }

    /// Only private previews need to join the reaper before releasing their
    /// worker slot. Ordinary session pipes continue to retire asynchronously.
    pub fn start_with_owner(
        ep: Endpoint,
        pass: Option<&Secret>,
        stop: &dyn Fn() -> bool,
        started: impl FnOnce(std::thread::JoinHandle<()>),
    ) -> Result<Self> {
        if stop() {
            return Err(NetworkError::Cancelled);
        }
        let (ready, child) = mpsc::sync_channel(0);
        let (owner, released) = mpsc::channel();
        let smb = ep.protocol.is_smb();
        let reaper = std::thread::Builder::new()
            .name("network-reader".into())
            .stack_size(256 * 1024)
            .spawn(move || match Self::spawn(smb) {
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
        started(reaper);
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
            server_root: ep.server_root(),
            login_pending: !ep.user.is_empty(),
            save_session: None,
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
    fn spawn(smb: bool) -> Result<Child> {
        let executable = std::env::current_exe().map_err(|_| NetworkError::Unavailable)?;
        let reader = if smb {
            executable
        } else {
            executable.with_file_name("wdeck-network-transfer")
        };
        if !reader.is_file() {
            return Err(NetworkError::Unavailable);
        }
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
            .arg(reader)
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

    pub fn save_session(&mut self) -> &std::sync::Arc<()> {
        self.save_session
            .get_or_insert_with(|| std::sync::Arc::new(()))
    }

    pub fn make_save_directory(
        &mut self,
        path: crate::save::SavePath,
        stop: &dyn Fn() -> bool,
    ) -> Result<()> {
        self.send(&Request::SaveDirectory(path), stop)?;
        match self.read(stop)? {
            Reply::Ok => Ok(()),
            _ => Err(NetworkError::Invalid),
        }
    }

    pub fn publish_save(
        &mut self,
        path: crate::save::SavePath,
        action: crate::save::Action,
        bytes: &[u8],
        stop: &dyn Fn() -> bool,
    ) -> Result<bool> {
        self.send(&Request::Publish(path, action, bytes.len()), stop)?;
        Deadline::new(IO_TIME, stop).write(&mut self.stdin, bytes)?;
        match self.read(stop)? {
            Reply::Published(false) => return Ok(false),
            Reply::Prepared => (),
            _ => return Err(NetworkError::Invalid),
        }
        // Recheck cancellation and the exact login after the slow upload,
        // immediately before the provider publishes the staged object.
        self.send(&Request::Resume(true), stop)?;
        match self.read(stop)? {
            Reply::Published(created) => Ok(created),
            _ => Err(NetworkError::Invalid),
        }
    }

    pub fn list(&mut self, path: &[String], stop: &dyn Fn() -> bool) -> Result<DirectoryListing> {
        let stage = if self.server_root && path.is_empty() {
            "shares"
        } else {
            "directory"
        };
        let result = self.read_listing(path, stop);
        // Samba performs authentication on the first list. Denied there may
        // also be a root ACL refusal. Do not report it as a bad password.
        let login = std::mem::take(&mut self.login_pending);
        // Do not forward Samba's free-form diagnostics, credentials or path components.
        match &result {
            Ok(list) if !list.omitted.is_empty() => eprintln!(
                "wDeck network: stage={stage} omitted={} reason={:?}",
                list.omitted.len(),
                list.omitted[0].reason
            ),
            Err(error) if *error != NetworkError::Cancelled => {
                eprintln!("wDeck network: stage={stage} login_check={login} error={error:?}");
            }
            _ => {}
        }
        result
    }

    fn read_listing(
        &mut self,
        path: &[String],
        stop: &dyn Fn() -> bool,
    ) -> Result<DirectoryListing> {
        self.send(&Request::List(path.to_owned()), stop)?;
        let Reply::List(list) = self.read(stop)? else {
            return Err(NetworkError::Invalid);
        };
        list.validate()?;
        Ok(list)
    }
    pub fn stat(
        &mut self,
        path: &[String],
        stop: &dyn Fn() -> bool,
    ) -> anyhow::Result<FileDetails> {
        self.send(&Request::Stat(path.to_owned()), stop)?;
        match self.read(stop)? {
            Reply::Stamp(stamp) => Ok(stamp),
            Reply::ReadError(failure) => Err(failure.into_error()),
            _ => Err(NetworkError::Invalid.into()),
        }
    }

    fn bytes(&mut self, buf: &mut [u8], stop: &dyn Fn() -> bool) -> Result<()> {
        let deadline = Deadline::new(IO_TIME, stop);
        let mut at = 0;
        while at < buf.len() {
            let received = deadline.read(&mut self.stdout, &mut buf[at..])?;
            if received == 0 {
                return Err(NetworkError::Offline);
            }
            at += received;
        }
        Ok(())
    }

    pub fn stream(
        &mut self,
        path: &[String],
        spec: ReadSpec,
        probes: &[(u64, Vec<u8>)],
        stop: &dyn Fn() -> bool,
        check_open: impl FnOnce(&FileDetails) -> bool,
        mut sink: impl FnMut(&[u8]) -> anyhow::Result<()>,
    ) -> anyhow::Result<bool> {
        let offset = spec.offset;
        let limit = spec.limit;
        let expected = spec.expected.clone();
        self.send(&Request::Read(path.to_owned(), spec), stop)?;
        let stamp = match self.read(stop)? {
            Reply::Start(stamp) => stamp,
            Reply::ReadError(failure) => return Err(failure.into_error()),
            _ => return Err(NetworkError::Invalid.into()),
        };
        if stamp.size.is_some_and(|size| size > limit) {
            return Err(NetworkError::Limit.into());
        }
        if offset != 0 && stamp.size.is_none_or(|size| offset > size) {
            return Err(NetworkError::Invalid.into());
        }
        if expected.is_some_and(|expected| !expected.permits(&stamp)) || !check_open(&stamp) {
            return Err(NetworkError::Changed.into());
        }
        let mut buf = vec![0; CHUNK];
        if offset != 0 {
            let size: usize = probes.iter().map(|(_, bytes)| bytes.len()).sum();
            match self.read(stop)? {
                Reply::Probe(n) if n == size && n <= buf.len() => {
                    self.bytes(&mut buf[..n], stop)?;
                    let accept = buf[..n]
                        .iter()
                        .eq(probes.iter().flat_map(|(_, bytes)| bytes));
                    self.send(&Request::Resume(accept), stop)?;
                    if !accept {
                        return match self.read(stop)? {
                            Reply::Restart => Ok(false),
                            Reply::ReadError(failure) => Err(failure.into_error()),
                            _ => Err(NetworkError::Invalid.into()),
                        };
                    }
                }
                Reply::Restart => return Ok(false),
                Reply::ReadError(failure) => return Err(failure.into_error()),
                _ => return Err(NetworkError::Invalid.into()),
            }
        }
        let mut received = offset;
        loop {
            match self.read(stop)? {
                Reply::Chunk(n) if n > 0 && n <= buf.len() => {
                    received = received
                        .checked_add(n as u64)
                        .filter(|&n| n <= limit)
                        .ok_or(NetworkError::Limit)?;
                    if stamp.size.is_some_and(|size| received > size) {
                        return Err(NetworkError::Changed.into());
                    }
                    self.bytes(&mut buf[..n], stop)?;
                    sink(&buf[..n])?;
                }
                Reply::Ok if stamp.size.is_none_or(|size| received == size) => return Ok(true),
                Reply::Ok | Reply::Chunk(_) => return Err(NetworkError::Changed.into()),
                Reply::ReadError(failure) => return Err(failure.into_error()),
                _ => return Err(NetworkError::Invalid.into()),
            }
        }
    }
}
