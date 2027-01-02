//! One private listener for menu offers and bounded Firefox connections.
use super::transport::{self, Event, Events, LIMIT, MAX_PEERS};
use anyhow::{ensure, Result};
use crossbeam_channel::{bounded, never, Receiver, Sender};
use serde::Deserialize;
use std::{
    fs::{self, File, OpenOptions, Permissions},
    io::{self, Read, Write},
    net::Shutdown,
    os::{
        fd::AsRawFd,
        unix::{
            fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
            net::{UnixDatagram, UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Weak,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use uuid::{Uuid, Variant, Version};
use wdeck_storage::fs::Dir;

const SOCKET: &str = "wdeck-downloads.sock";
const PENDING: usize = 8;
const READ: Duration = Duration::from_millis(200);
const ANSWER: Duration = Duration::from_millis(400);

pub(crate) struct Request {
    pub id: Uuid,
    pub created: u64,
    pub url: String,
    deadline: Instant,
    answer: Sender<bool>,
    slot: OfferSlot,
}

struct OfferSlot(Arc<AtomicBool>);

impl Drop for OfferSlot {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Request {
    pub(crate) fn is_live(&self) -> bool {
        Instant::now() < self.deadline
    }

    pub(crate) fn reply(self, accepted: bool) {
        let accepted = accepted && self.is_live();
        drop(self.slot);
        let _ = self.answer.try_send(accepted);
    }
}

pub(crate) struct Inbox {
    pub connections: Receiver<Event>,
    server: Option<Server>,
}

impl Default for Inbox {
    fn default() -> Self {
        Self {
            connections: never(),
            server: None,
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
    _lock: super::FileLock,
}

fn same_socket(file: &File, path: &Path) -> bool {
    let (Ok(held), Ok(current)) = (file.metadata(), fs::symlink_metadata(path)) else {
        return false;
    };
    held.file_type().is_socket() && held.dev() == current.dev() && held.ino() == current.ino()
}

impl Drop for Server {
    fn drop(&mut self) {
        // Wake accept on the duplicate so it can close every admitted connection.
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
    pub(super) fn listening(&self) -> bool {
        self.server
            .as_ref()
            .and_then(|server| server.worker.as_ref())
            .is_some_and(|worker| !worker.is_finished())
    }

    #[cfg(test)]
    pub(super) fn interrupt(&self) {
        let server = self.server.as_ref().unwrap();
        assert_eq!(
            unsafe { libc::shutdown(server.listener.as_raw_fd(), libc::SHUT_RDWR) },
            0
        );
    }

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
        let lock = super::FileLock::acquire(lock)?;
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
        if unsafe { libc::listen(server.listener.as_raw_fd(), PENDING as libc::c_int) } < 0 {
            return Err(io::Error::last_os_error().into());
        }
        let incoming = server.listener.try_clone()?;
        let (events, connections) = Events::channel();
        server.worker = Some(
            thread::Builder::new()
                .name("firefox-offer".into())
                .spawn(move || serve(incoming, events))?,
        );
        Ok(Self {
            connections,
            server: Some(server),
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

fn first_line(mut stream: &UnixStream, data: &mut [u8; LIMIT]) -> Option<(usize, usize)> {
    let deadline = Instant::now() + READ;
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
        if let Some(end) = data[start..size].iter().position(|&byte| byte == b'\n') {
            return Some((start + end + 1, size));
        }
    }
    None
}

fn offer(line: &[u8], events: &Events, pending: &Arc<AtomicBool>) -> Option<bool> {
    if line.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
        return None;
    }
    let value: Offer = serde_json::from_slice(line).ok()?;
    let id = Uuid::parse_str(&value.id).ok()?;
    if id.get_version() != Some(Version::Random)
        || id.get_variant() != Variant::RFC4122
        || id.to_string() != value.id
        || value.url.is_empty()
    {
        return None;
    }
    if pending.swap(true, Ordering::AcqRel) {
        return None;
    }
    let slot = OfferSlot(Arc::clone(pending));
    let (answer, result) = bounded(1);
    let deadline = Instant::now() + ANSWER;
    if !events.push(Event::Offer(Request {
        id,
        created: value.created,
        url: value.url,
        deadline,
        answer,
        slot,
    })) {
        return None;
    }
    result.recv_deadline(deadline).ok()
}

struct Worker {
    stream: Weak<UnixStream>,
    thread: JoinHandle<()>,
}

struct PeerSlot<'a>(&'a AtomicUsize);

impl<'a> PeerSlot<'a> {
    fn acquire(count: &'a AtomicUsize) -> Option<Self> {
        count
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                (count < MAX_PEERS).then_some(count + 1)
            })
            .ok()?;
        Some(Self(count))
    }
}

impl Drop for PeerSlot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

fn route(stream: Arc<UnixStream>, events: &Events, offers: &Arc<AtomicBool>, count: &AtomicUsize) {
    let mut data = [0; LIMIT];
    let line = first_line(&stream, &mut data);
    if let Some((end, size)) = line {
        if let Ok(hello) = serde_json::from_slice::<serde_json::Value>(&data[..end]) {
            if hello.is_object() && hello["type"] == "hello" {
                if let Some(_slot) = PeerSlot::acquire(count) {
                    let _ = transport::serve(stream, events, hello, &data[end..size]);
                }
                return;
            }
        }
    }
    let accepted = line.is_some_and(|(end, size)| {
        end == size && offer(&data[..end], events, offers) == Some(true)
    });
    if stream.set_nonblocking(true).is_ok() {
        let mut stream = &*stream;
        let _ = stream.write_all(if accepted {
            b"{\"accepted\":true}\n"
        } else {
            b"{\"accepted\":false}\n"
        });
    }
}

fn serve(incoming: UnixListener, events: Events) {
    let offers = Arc::new(AtomicBool::new(false));
    let count = Arc::new(AtomicUsize::new(0));
    let mut workers = Vec::<Worker>::with_capacity(MAX_PEERS + PENDING);
    while let Ok((stream, _)) = incoming.accept() {
        workers.retain(|worker| !worker.thread.is_finished());
        if workers.len() >= MAX_PEERS + PENDING || !same_user(&stream) {
            continue;
        }
        let stream = Arc::new(stream);
        let weak = Arc::downgrade(&stream);
        let events = events.clone();
        let offers = Arc::clone(&offers);
        let count = Arc::clone(&count);
        if let Ok(thread) = thread::Builder::new()
            .name("firefox-peer".into())
            .spawn(move || route(stream, &events, &offers, &count))
        {
            workers.push(Worker {
                stream: weak,
                thread,
            });
        }
    }
    for worker in &workers {
        if let Some(stream) = worker.stream.upgrade() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
    for worker in workers {
        let _ = worker.thread.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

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

    fn next_offer(inbox: &Inbox) -> Result<Request> {
        let Event::Offer(offer) = inbox.connections.recv_timeout(Duration::from_secs(2))? else {
            anyhow::bail!("expected a menu offer");
        };
        Ok(offer)
    }

    #[test]
    fn offers_only_and_reports_the_sessions_answer() -> Result<()> {
        let dir = runtime()?;
        let inbox = Inbox::listen(dir.path())?;
        let id = Uuid::new_v4();
        for accepted in [false, true] {
            let stream = connect(dir.path(), line(id).as_bytes())?;
            let request = next_offer(&inbox)?;
            assert!(request.is_live());
            assert_eq!(request.id, id);
            assert_eq!(request.created, 50);
            assert_eq!(request.url, "https://example.invalid/?q=1");
            request.reply(accepted);
            assert_eq!(result(stream)?, accepted);
        }
        assert!(matches!(
            Inbox::default().connections.try_recv(),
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
            assert!(inbox.connections.is_empty());
        }
        let maximum = valid.replace("q=1", &"v".repeat(LIMIT - valid.len() + 3));
        assert_eq!(maximum.len(), LIMIT);
        let stream = connect(dir.path(), maximum.as_bytes())?;
        next_offer(&inbox)?.reply(true);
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
        let expired = next_offer(&inbox)?;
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
    fn peers_and_stalled_first_frames_leave_the_menu_available() -> Result<()> {
        let dir = runtime()?;
        let inbox = Inbox::listen(dir.path())?;
        let stalled = connect(dir.path(), b"{")?;
        let mut peers = Vec::new();
        for ind in 0..MAX_PEERS {
            let stream = connect(dir.path(), b"{\"type\":\"hello\"}\n{\"type\":\"item\"}\n")?;
            let Event::Connected { peer, hello } =
                inbox.connections.recv_timeout(Duration::from_secs(2))?
            else {
                panic!("connection must come first");
            };
            assert_eq!(hello["type"], "hello");
            assert!(peer.is_open());
            let Event::Message { id, message } =
                inbox.connections.recv_timeout(Duration::from_secs(2))?
            else {
                panic!("pipelined object must follow hello");
            };
            assert_eq!(id, peer.id());
            assert_eq!(message["type"], "item");
            assert!(peer.send(serde_json::json!({"index": ind})));
            let mut line = String::new();
            std::io::BufRead::read_line(&mut std::io::BufReader::new(&stream), &mut line)?;
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&line)?["index"],
                ind
            );
            peers.push((stream, peer));
        }

        let extra = connect(dir.path(), b"{\"type\":\"hello\"}\n")?;
        assert_eq!((&extra).read(&mut [0])?, 0);
        assert!(inbox.connections.is_empty());
        let menu = connect(dir.path(), line(Uuid::new_v4()).as_bytes())?;
        next_offer(&inbox)?.reply(true);
        assert!(result(menu)?);
        drop(stalled);

        let (_, peer) = &peers[0];
        assert!(!peer.send(serde_json::json!([])));
        assert!(!peer.send(serde_json::json!({"text": "x".repeat(LIMIT)})));
        peer.close();
        let Event::Disconnected { id } = inbox.connections.recv_timeout(Duration::from_secs(2))?
        else {
            panic!("explicit close must report disconnect");
        };
        assert_eq!(id, peer.id());
        assert!(!peer.is_open());
        drop(inbox);
        assert!(!dir.path().join(SOCKET).exists());
        assert!(peers.iter().all(|(_, peer)| !peer.is_open()));
        Ok(())
    }

    #[test]
    fn saturation_keeps_disconnects_and_rejects_invalid_peer_objects() -> Result<()> {
        let dir = runtime()?;
        let inbox = Inbox::listen(dir.path())?;
        for invalid in [
            b"[]\n".as_slice(),
            b"null\n",
            b"{\"type\":\"hello\"}\n",
            &[b'x'; LIMIT],
        ] {
            let mut socket = connect(dir.path(), b"{\"type\":\"hello\"}\n")?;
            let Event::Connected { peer, .. } =
                inbox.connections.recv_timeout(Duration::from_secs(2))?
            else {
                panic!("missing connection");
            };
            socket.write_all(invalid)?;
            assert!(matches!(
                inbox.connections.recv_timeout(Duration::from_secs(2))?,
                Event::Disconnected { id } if id == peer.id()
            ));
        }
        let mut socket = connect(dir.path(), b"{\"type\":\"hello\"}\n")?;
        let Event::Connected { peer, .. } =
            inbox.connections.recv_timeout(Duration::from_secs(2))?
        else {
            panic!("missing connection");
        };
        let capacity = inbox.connections.capacity().unwrap();
        socket.write_all(&b"{\"type\":\"item\"}\n".repeat(capacity))?;
        assert_eq!((&socket).read(&mut [0])?, 0);
        let mut count = 0;
        loop {
            match inbox.connections.recv_timeout(Duration::from_secs(2))? {
                Event::Message { id, .. } if id == peer.id() => count += 1,
                Event::Disconnected { id } if id == peer.id() => break,
                _ => panic!("unexpected event"),
            }
        }
        assert!(count >= 400);
        assert!(count < capacity);
        Ok(())
    }

    #[test]
    fn full_peer_event_queue_reserves_space_for_menu_offer() -> Result<()> {
        let (events, incoming) = Events::channel();
        let id = Uuid::new_v4();
        let mut filled = 0;
        while events.push(Event::Message {
            id,
            message: serde_json::json!({"type": "item"}),
        }) {
            filled += 1;
        }
        let pending = Arc::new(AtomicBool::new(false));
        let data = line(id);
        thread::scope(|scope| -> Result<()> {
            let worker = scope.spawn(|| offer(data.as_bytes(), &events, &pending));
            let start = Instant::now();
            while incoming.len() == filled && start.elapsed() < ANSWER {
                thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(incoming.len(), filled + 1);
            assert_eq!(offer(data.as_bytes(), &events, &pending), None);
            for _ in 0..filled {
                assert!(matches!(incoming.try_recv()?, Event::Message { .. }));
            }
            let Event::Offer(request) = incoming.try_recv()? else {
                panic!("menu offer was not queued");
            };
            request.reply(true);
            assert_eq!(worker.join().unwrap(), Some(true));
            Ok(())
        })
    }

    #[test]
    fn live_owner_or_replacement_is_never_removed() -> Result<()> {
        // Other tests can fork while the independent replacement listener is open.
        if !crate::test_process::isolated()? {
            return Ok(());
        }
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
        let _inherited = inbox.server.as_ref().unwrap()._lock.0.try_clone()?;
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
