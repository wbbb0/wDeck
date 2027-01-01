//! One bounded local offer at a time. Authorization stays in the session.
use anyhow::{ensure, Result};
use crossbeam_channel::{bounded, never, Receiver, Sender};
use serde::Deserialize;
use std::{
    fs::{self, File, OpenOptions, Permissions},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
            net::{UnixDatagram, UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use uuid::{Uuid, Variant, Version};
use wdeck_storage::fs::Dir;

const SOCKET: &str = "wdeck-downloads.sock";
const LIMIT: usize = 16_384;
const READ: Duration = Duration::from_millis(200);
const ANSWER: Duration = Duration::from_millis(400);

pub(crate) struct Request {
    pub id: Uuid,
    pub created: u64,
    pub url: String,
    deadline: Instant,
    answer: Sender<bool>,
}

impl Request {
    pub(crate) fn is_live(&self) -> bool {
        Instant::now() < self.deadline
    }

    pub(crate) fn reply(self, accepted: bool) {
        let _ = self.answer.try_send(accepted && self.is_live());
    }
}

pub(crate) struct Inbox {
    pub events: Receiver<Request>,
    _server: Option<Server>,
}

impl Default for Inbox {
    fn default() -> Self {
        Self {
            events: never(),
            _server: None,
        }
    }
}

// The lock file stays in the runtime directory across launches. Never
// unlink it, even during shutdown, or successors could lock different inodes.
struct Server {
    listener: UnixListener,
    worker: Option<JoinHandle<()>>,
    path: PathBuf,
    socket: File,
    _directory: Dir,
    _lock: File,
}

fn same_socket(file: &File, path: &Path) -> bool {
    let (Ok(held), Ok(current)) = (file.metadata(), fs::symlink_metadata(path)) else {
        return false;
    };
    held.file_type().is_socket() && held.dev() == current.dev() && held.ino() == current.ino()
}

impl Drop for Server {
    fn drop(&mut self) {
        // Wake accept on the duplicate. In-flight reads and replies have
        // absolute deadlines, including when a client trickles one byte at a time.
        unsafe { libc::shutdown(self.listener.as_raw_fd(), libc::SHUT_RDWR) };
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        if same_socket(&self.socket, &self.path) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn socket_handle(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.file_type().is_socket() && meta.uid() == unsafe { libc::geteuid() },
        "unexpected inbox entry"
    );
    Ok(file)
}

impl Inbox {
    pub(crate) fn listen(runtime_dir: &Path) -> Result<Self> {
        let directory = Dir::open(runtime_dir)?;
        directory.check_private()?;
        let root = directory.descriptor_location();
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(root.join("wdeck-downloads.lock"))?;
        let meta = lock.metadata()?;
        ensure!(
            meta.is_file()
                && meta.uid() == unsafe { libc::geteuid() }
                && meta.mode() & 0o077 == 0
                && meta.nlink() == 1,
            "invalid inbox lock"
        );
        lock.try_lock()?;
        let path = root.join(SOCKET);
        if directory.has_name(SOCKET.as_ref())? {
            let previous = socket_handle(&path)?;
            // On Linux a datagram probe cannot enqueue a stream connection.
            // A live stream returns EPROTOTYPE. Only ECONNREFUSED is stale.
            let probe = UnixDatagram::unbound()?;
            probe.set_nonblocking(true)?;
            ensure!(
                matches!(probe.connect(&path), Err(e) if e.kind() == io::ErrorKind::ConnectionRefused)
                    && same_socket(&previous, &path),
                "inbox already in use"
            );
            fs::remove_file(&path)?;
        }
        let listener = UnixListener::bind(&path)?;
        let mut server = Server {
            socket: socket_handle(&path)?,
            path,
            listener,
            worker: None,
            _directory: directory,
            _lock: lock,
        };
        fs::set_permissions(
            format!("/proc/self/fd/{}", server.socket.as_raw_fd()),
            Permissions::from_mode(0o600),
        )?;
        // Keep the kernel backlog small enough for the helper's two-second timeout.
        if unsafe { libc::listen(server.listener.as_raw_fd(), 1) } < 0 {
            return Err(io::Error::last_os_error().into());
        }
        let incoming = server.listener.try_clone()?;
        let (send, events) = bounded(1);
        server.worker = Some(
            thread::Builder::new()
                .name("firefox-offer".into())
                .spawn(move || serve(incoming, send))?,
        );
        Ok(Self {
            events,
            _server: Some(server),
        })
    }
}

fn same_user(stream: &UnixStream) -> bool {
    let mut peer: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut peer as *mut libc::ucred).cast(),
            &mut len,
        ) == 0
            && len as usize == size_of::<libc::ucred>()
            && peer.uid == libc::geteuid()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Offer {
    id: String,
    created: u64,
    url: String,
}

fn read_offer(stream: &mut UnixStream) -> Option<Offer> {
    let deadline = Instant::now() + READ;
    let mut data = [0; LIMIT];
    let mut size = 0;
    while size < LIMIT {
        stream
            .set_read_timeout(Some(deadline.checked_duration_since(Instant::now())?))
            .ok()?;
        let count = stream.read(&mut data[size..]).ok()?;
        if count == 0 {
            return None;
        }
        let start = size;
        size += count;
        if let Some(end) = data[start..size].iter().position(|&b| b == b'\n') {
            let line = &data[..size];
            if end + 1 != count || line.iter().find(|c| !c.is_ascii_whitespace()) != Some(&b'{') {
                return None;
            }
            return serde_json::from_slice(line).ok();
        }
    }
    None
}

fn offer(stream: &mut UnixStream, events: &Sender<Request>) -> Option<bool> {
    let value = read_offer(stream)?;
    let id = Uuid::parse_str(&value.id).ok()?;
    if id.get_version() != Some(Version::Random)
        || id.get_variant() != Variant::RFC4122
        || id.to_string() != value.id
        || value.url.is_empty()
    {
        return None;
    }
    let (answer, result) = bounded(1);
    let deadline = Instant::now() + ANSWER;
    events
        .try_send(Request {
            id,
            created: value.created,
            url: value.url,
            deadline,
            answer,
        })
        .ok()?;
    result.recv_deadline(deadline).ok()
}

fn serve(incoming: UnixListener, events: Sender<Request>) {
    while let Ok((mut stream, _)) = incoming.accept() {
        if !same_user(&stream) {
            continue;
        }
        let accepted = offer(&mut stream, &events) == Some(true);
        if stream.set_nonblocking(true).is_ok() {
            let _ = stream.write_all(if accepted {
                b"{\"accepted\":true}\n"
            } else {
                b"{\"accepted\":false}\n"
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{net::Shutdown, os::unix::fs::symlink};

    fn runtime() -> Result<tempfile::TempDir> {
        let dir = tempfile::tempdir()?;
        fs::set_permissions(dir.path(), Permissions::from_mode(0o700))?;
        Ok(dir)
    }

    fn connect(dir: &Path, data: &[u8]) -> Result<UnixStream> {
        let mut stream = UnixStream::connect(dir.join(SOCKET))?;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        stream.write_all(data)?;
        Ok(stream)
    }

    fn result(mut stream: UnixStream) -> Result<bool> {
        let mut line = String::new();
        stream.read_to_string(&mut line)?;
        assert!(matches!(
            line.as_str(),
            "{\"accepted\":true}\n" | "{\"accepted\":false}\n"
        ));
        Ok(line == "{\"accepted\":true}\n")
    }

    fn line(id: Uuid) -> String {
        format!("{{\"id\":\"{id}\",\"created\":50,\"url\":\"https://example.invalid/?q=1\"}}\n")
    }

    #[test]
    fn offers_only_and_reports_the_sessions_answer() -> Result<()> {
        let dir = runtime()?;
        let inbox = Inbox::listen(dir.path())?;
        let id = Uuid::new_v4();
        for accepted in [false, true] {
            let stream = connect(dir.path(), line(id).as_bytes())?;
            let request = inbox.events.recv_timeout(Duration::from_secs(2))?;
            assert!(request.is_live());
            assert_eq!(request.id, id);
            assert_eq!(request.created, 50);
            assert_eq!(request.url, "https://example.invalid/?q=1");
            request.reply(accepted);
            assert_eq!(result(stream)?, accepted);
        }
        assert_eq!(inbox.events.capacity(), Some(1));
        assert!(matches!(
            Inbox::default().events.try_recv(),
            Err(crossbeam_channel::TryRecvError::Empty)
        ));
        Ok(())
    }

    #[test]
    fn only_one_bounded_json_object_with_a_v4_id() -> Result<()> {
        let dir = runtime()?;
        let inbox = Inbox::listen(dir.path())?;
        let id = Uuid::new_v4();
        let valid = line(id);
        for bad in [
            line(Uuid::nil()),
            valid.replace(":50,", ":-1,"),
            valid.replace("\"created\"", "\"path\":\"x\",\"created\""),
            valid.replace("\"url\"", "\"url\":\"x\",\"url\""),
            valid.trim().to_owned(),
            format!("[\"{id}\",50,\"x\"]\n"),
            format!("{valid}{valid}"),
            "x".repeat(LIMIT),
        ] {
            let stream = connect(dir.path(), bad.as_bytes())?;
            if bad.len() < LIMIT && !bad.ends_with('\n') {
                stream.shutdown(Shutdown::Write)?;
            }
            assert!(!result(stream)?);
            assert!(inbox.events.is_empty());
        }
        let maximum = valid.replace("q=1", &"v".repeat(LIMIT - valid.len() + 3));
        assert_eq!(maximum.len(), LIMIT);
        let stream = connect(dir.path(), maximum.as_bytes())?;
        inbox
            .events
            .recv_timeout(Duration::from_secs(2))?
            .reply(true);
        assert!(result(stream)?);
        Ok(())
    }

    #[test]
    fn timeout_full_queue_and_shutdown_are_bounded() -> Result<()> {
        let dir = runtime()?;
        let inbox = Inbox::listen(dir.path())?;
        assert!(!result(connect(dir.path(), b"{")?)?);
        let data = line(Uuid::new_v4());
        assert!(!result(connect(dir.path(), data.as_bytes())?)?);
        assert!(!result(connect(dir.path(), data.as_bytes())?)?);
        let expired = inbox.events.try_recv()?;
        assert!(!expired.is_live());
        expired.reply(true);
        let _blocked = connect(dir.path(), b"{")?;
        let start = Instant::now();
        drop(inbox);
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(!dir.path().join(SOCKET).exists());
        Ok(())
    }

    #[test]
    fn live_owner_or_replacement_is_never_removed() -> Result<()> {
        let dir = runtime()?;
        let path = dir.path().join(SOCKET);
        let other = UnixListener::bind(&path)?;
        assert!(Inbox::listen(dir.path()).is_err());
        assert!(path.exists());
        drop(other);
        let inbox = Inbox::listen(dir.path())?;
        assert_eq!(fs::metadata(&path)?.mode() & 0o777, 0o600);
        assert!(Inbox::listen(dir.path()).is_err());
        fs::remove_file(&path)?;
        let replacement = UnixListener::bind(&path)?;
        drop(inbox);
        assert!(UnixStream::connect(&path).is_ok());
        drop(replacement);
        drop(Inbox::listen(dir.path())?);
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn rejects_shared_directories_symlinks_and_unrelated_files() -> Result<()> {
        let dir = runtime()?;
        let path = dir.path().join(SOCKET);
        fs::set_permissions(dir.path(), Permissions::from_mode(0o755))?;
        assert!(Inbox::listen(dir.path()).is_err());
        fs::set_permissions(dir.path(), Permissions::from_mode(0o700))?;
        fs::write(&path, "keep")?;
        assert!(Inbox::listen(dir.path()).is_err());
        assert_eq!(fs::read_to_string(&path)?, "keep");
        fs::remove_file(&path)?;
        symlink("gone", &path)?;
        assert!(Inbox::listen(dir.path()).is_err());
        assert!(path.is_symlink());
        Ok(())
    }
}
