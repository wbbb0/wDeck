use super::*;
use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpStream},
    os::unix::net::UnixStream,
    sync::mpsc,
};
use wdeck_input::remote::{Button, Reason};

impl Monitor for UnixStream {
    fn valid(&mut self) -> bool {
        true // Closing the peer makes the descriptor readable.
    }
}

#[derive(Default)]
struct Fake {
    status: Mutex<Status>,
    cancelled: Mutex<Vec<u64>>,
    actions: Mutex<Vec<(u64, Action)>>,
    pending: Mutex<Option<mpsc::Sender<Outcome>>>,
    defer: AtomicBool,
    outcome: Mutex<Option<Outcome>>,
}

impl Fake {
    fn ready(&self, epoch: u64) {
        *self.status.lock().unwrap() = Status {
            epoch,
            reason: Reason::Ready,
            pointer: true,
            text: true,
            remaining_ms: 0,
        };
    }
}

impl Sink for Fake {
    fn status(&self, _: u64) -> Status {
        *self.status.lock().unwrap()
    }

    fn cancel(&self, id: u64) {
        self.cancelled.lock().unwrap().push(id);
        *self.status.lock().unwrap() = Status::default();
    }

    fn submit(&self, _: u64, epoch: u64, seq: u64, action: Action) -> Receipt {
        assert_eq!(epoch, self.status.lock().unwrap().epoch);
        self.actions.lock().unwrap().push((seq, action));
        let (tx, rx) = mpsc::channel();
        if self.defer.load(Ordering::Acquire) {
            *self.pending.lock().unwrap() = Some(tx);
        } else {
            tx.send(self.outcome.lock().unwrap().take().unwrap_or(Outcome::Sent))
                .unwrap();
        }
        Ok(rx)
    }
}

struct Site {
    server: Server,
    fake: Arc<Fake>,
    link: UnixStream,
    addr: SocketAddr,
    prefix: String,
    notices: Arc<AtomicU64>,
}

fn request(addr: SocketAddr, path: &str, body: Option<&str>) -> TcpStream {
    let mut socket = TcpStream::connect(addr).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let frame = if let Some(body) = body {
        format!("POST {path} HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len())
    } else {
        format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\n\r\n")
    };
    socket.write_all(frame.as_bytes()).unwrap();
    socket
}

fn read(mut socket: TcpStream, code: u16) -> String {
    let mut response = String::new();
    socket.read_to_string(&mut response).unwrap();
    assert!(
        response.starts_with(&format!("HTTP/1.1 {code} ")),
        "{response}"
    );
    assert!(response.contains("Cache-Control: no-store"));
    response.split_once("\r\n\r\n").unwrap().1.to_owned()
}

#[test]
fn abandoned_start_never_serves_a_page() {
    let (_link, monitor) = UnixStream::pair().unwrap();
    let listener = lan::bind(Ipv4Addr::LOCALHOST, None, 0).unwrap();
    let addr = listener.local_addr().unwrap();
    let server = Server::listen(listener, monitor, Arc::new(Fake::default()), 1, || {}).unwrap();
    let mut stream = request(addr, "/", None);
    stream
        .set_read_timeout(Some(Duration::from_millis(75)))
        .unwrap();
    let mut b = [0];
    assert!(matches!(
        stream.read(&mut b).unwrap_err().kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    ));
    drop(server);
    assert!(!matches!(stream.read(&mut b), Ok(1)));
    assert!(lan::bind(Ipv4Addr::LOCALHOST, None, addr.port()).is_ok());
}

impl Site {
    fn new() -> Self {
        let fake = Arc::new(Fake::default());
        let (link, monitor) = UnixStream::pair().unwrap();
        let listener = lan::bind(Ipv4Addr::LOCALHOST, None, 0).unwrap();
        let addr = listener.local_addr().unwrap();
        let notices = Arc::new(AtomicU64::new(0));
        let changed = notices.clone();
        let mut server = Server::listen(listener, monitor, fake.clone(), 1, move || {
            changed.fetch_add(1, Ordering::Release);
        })
        .unwrap();
        assert_eq!(server.url(), format!("http://{addr}/"));
        server.activate();
        let root = read(request(addr, "/", None), 200);
        let prefix = root
            .split_once("/app.js\"")
            .unwrap()
            .0
            .rsplit_once('"')
            .unwrap()
            .1
            .to_owned();
        Self {
            server,
            fake,
            link,
            addr,
            prefix,
            notices,
        }
    }

    fn send(&self, path: &str, body: Value) -> TcpStream {
        request(
            self.addr,
            &format!("{}/{path}", self.prefix),
            Some(&body.to_string()),
        )
    }

    fn post(&self, path: &str, body: Value) -> Value {
        serde_json::from_str(&read(self.send(path, body), 200)).unwrap()
    }

    fn join(&self) -> String {
        let state = self.post("join", json!({}));
        let id = state["connection"].as_str().unwrap();
        assert_eq!(self.server.connection(), Some(id.parse().unwrap()));
        self.fake.ready(17);
        id.to_owned()
    }

    fn input(&self, id: &str, seq: u64, actions: Value) -> TcpStream {
        self.send(
            &format!("input/{id}"),
            json!({"connection":id, "epoch":"17", "seq":seq,"actions":actions}),
        )
    }

    fn sent(&self, id: &str, seq: u64, actions: Value) {
        let state: Value = serde_json::from_str(&read(self.input(id, seq, actions), 200)).unwrap();
        assert_eq!(state["seq"], seq);
        assert_eq!(state["outcome"], "sent");
    }
}

fn wait_for(mut check: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(2);
    while !check() {
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(2));
    }
}

fn press() -> Value {
    json!([{"type":"button","button":"left","down":true}])
}

#[test]
fn root_and_assets_are_inert_and_only_one_page_controls() {
    let s = Site::new();
    for asset in ["style.css", "app.js"] {
        let path = format!("{}/{asset}", s.prefix);
        assert!(!read(request(s.addr, &path, None), 200).is_empty());
    }
    read(request(s.addr, "/join", Some("{}")), 410);
    read(request(s.addr, &format!("{}/join", s.prefix), None), 404);
    for (host, origin) in [
        (s.addr.to_string(), "http://other".to_owned()),
        ("other".to_owned(), format!("http://{}", s.addr)),
    ] {
        let mut socket = TcpStream::connect(s.addr).unwrap();
        write!(socket, "POST {}/join HTTP/1.1\r\nHost: {host}\r\nOrigin: {origin}\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{{}}",s.prefix).unwrap();
        read(socket, 400);
    }
    assert!(s.server.connection().is_none());
    let first = s.post("join", json!({}));
    assert_eq!(first["reason"], "disabled");
    let id = first["connection"].as_str().unwrap();
    read(s.send("join", json!({})), 409);
    read(s.send("leave", json!({"connection":id})), 204);
    let next = s.join();
    read(s.send("leave", json!({"connection":id})), 410);
    read(s.input(id, 1, press()), 410);
    read(
        request(s.addr, &format!("{}/input/{next}", s.prefix), None),
        404,
    );
    assert_ne!(id, next);
    assert_eq!(s.server.connection(), Some(next.parse().unwrap()));
    assert_eq!(s.fake.cancelled.lock().unwrap().len(), 1);
    assert_eq!(s.server.activity(), 0);
    assert_eq!(s.notices.load(Ordering::Acquire), 3);
}

#[test]
fn ordered_edges_speed_fraction_scroll_and_exact_text_do_not_echo() {
    let s = Site::new();
    let id = s.join();
    s.server.set_speed(0);
    let unit = json!([{"type":"move","x":1,"y":-1}]);
    s.sent(&id, 1, unit.clone());
    assert_eq!(s.server.activity(), 0);
    s.sent(&id, 2, unit);
    s.server.set_speed(2);
    s.sent(
        &id,
        3,
        json!([
            {"type":"button","button":"middle","down":true},
            {"type":"move","x":-2048,"y":6},
            {"type":"scroll","x":-32,"y":32},
            {"type":"button","button":"middle","down":false},
            {"type":"click","button":"right"}
        ]),
    );
    let text = format!("  中{} ", "\\".repeat(8186));
    let answer = read(s.input(&id, 4, json!([{"type":"text","text":text}])), 200);
    assert!(!answer.contains('中'));
    assert!(s.server.active());
    assert_eq!(s.server.activity(), 7);
    let events = s.fake.actions.lock().unwrap();
    assert!(events.windows(2).all(|pair| pair[0].0 < pair[1].0));
    assert!(matches!(&events[..], [
        (_,Action::Move(1,-1)),(_,Action::Button(Button::Middle,true)),
        (_,Action::Move(-4096,12)),(_,Action::Scroll(-32,32)),
        (_,Action::Button(Button::Middle,false)),(_,Action::Click(Button::Right)),
        (_,Action::Text(t))] if t == &text));
    drop(events);
    wait_for(|| !s.server.active());
    assert!(s.server.connection().is_some());
}

#[test]
fn stale_epoch_and_failed_receipts_never_admit_following_actions() {
    let s = Site::new();
    let id = s.join();
    *s.fake.status.lock().unwrap() = Status {
        reason: Reason::Local,
        remaining_ms: 3000,
        ..Default::default()
    };
    let state = s.post("ping", json!({"connection":id}));
    assert_eq!(state["reason"], "local");
    assert_eq!(state["remainingMs"], 3000);
    assert!(read(s.input(&id, 1, press()), 200).contains("rejected"));
    assert!(s.fake.actions.lock().unwrap().is_empty());
    for (seq, outcome, label) in [
        (2, Outcome::Rejected, "rejected"),
        (3, Outcome::Partial, "partial"),
        (4, Outcome::Unknown, "unknown"),
    ] {
        s.fake.ready(17);
        *s.fake.outcome.lock().unwrap() = Some(outcome);
        let actions = json!([{"type":"click","button":"left"},{"type":"move","x":3,"y":2}]);
        assert!(read(s.input(&id, seq, actions), 200).contains(label));
    }
    assert_eq!(s.fake.actions.lock().unwrap().len(), 3);
    assert_eq!(s.server.activity(), 1);
}

#[test]
fn gaps_duplicates_and_invalid_batches_release_without_replay() {
    let s = Site::new();
    for (seq, bad) in [
        (1, press()),
        (3, press()),
        (2, json!([{"type":"text","text":"\n"}])),
        (2, json!([{"type":"text","text":"x".repeat(8193)}])),
        (2, json!([{"type":"move","x":-32768,"y":0}])),
        (
            2,
            json!([{"type":"scroll","x":20,"y":0},{"type":"scroll","x":-13,"y":0}]),
        ),
        (
            2,
            json!([{"type":"click","button":"left"},{"type":"text","text":"x"}]),
        ),
        (2, json!([{"type":"click","button":"left","target":3}])),
        (2, json!([{"type":"key","key":"Enter"}])),
        (2, Value::Array(vec![press()[0].clone(); 9])),
    ] {
        let id = s.join();
        s.sent(&id, 1, press());
        let count = s.fake.actions.lock().unwrap().len();
        read(s.input(&id, seq, bad), 400);
        assert!(s.server.connection().is_none());
        assert_eq!(count, s.fake.actions.lock().unwrap().len());
    }
}

#[test]
fn cancellation_bypasses_backlog_and_a_pending_text_receipt() {
    let s = Site::new();
    let id = s.join();
    s.fake.defer.store(true, Ordering::Release);
    let text = s.input(&id, 1, json!([{"type":"text","text":"sample"}]));
    wait_for(|| s.fake.pending.lock().unwrap().is_some());
    let _clients: Vec<_> = (0..24)
        .map(|_| TcpStream::connect(s.addr).unwrap())
        .collect();
    let state = s.post("cancel", json!({"connection":id}));
    assert_eq!(state["epoch"], "0");
    assert!(read(text, 200).contains("unknown"));
    assert!(s
        .fake
        .pending
        .lock()
        .unwrap()
        .take()
        .unwrap()
        .send(Outcome::Sent)
        .is_err());
    assert_eq!(s.server.activity(), 0);
    s.fake.ready(17);
    s.fake.defer.store(false, Ordering::Release);
    s.sent(&id, 2, press());
}

#[test]
fn disconnect_watch_and_manual_stop_have_independent_immediate_revocation() {
    let s = Site::new();
    let id = s.join();
    s.sent(&id, 1, press());
    wait_for(|| s.server.connection().is_none());
    assert_eq!(s.fake.cancelled.lock().unwrap().len(), 1);
    let next = s.join();
    s.sent(&next, 1, press());
    drop(s.link);
    wait_for(|| s.server.finished());
    assert_eq!(s.fake.cancelled.lock().unwrap().len(), 2);
    let other = Site::new();
    let id = other.join();
    other.sent(&id, 1, press());
    other.server.stop();
    other.server.stop();
    assert!(other.server.finished());
    assert!(other.server.connection().is_none());
    assert_eq!(other.fake.cancelled.lock().unwrap().len(), 1);
    let _reopened = lan::bind(Ipv4Addr::LOCALHOST, None, other.addr.port()).unwrap();
}

#[test]
fn rate_bytes_and_truncated_traffic_cannot_leave_a_press_behind() {
    let s = Site::new();
    let id = s.join();
    for seq in 1..=100 {
        s.sent(&id, seq, json!([{"type":"move","x":3,"y":0}]));
    }
    read(s.input(&id, 101, press()), 429);
    assert!(s.server.connection().is_none());
    let next = s.join();
    let text = json!([{"type":"text","text":"a".repeat(8192)}]);
    for seq in 1..=7 {
        s.sent(&next, seq, text.clone());
    }
    read(s.input(&next, 8, text), 429);
    let id = s.join();
    s.sent(&id, 1, press());
    let mut socket = TcpStream::connect(s.addr).unwrap();
    write!(socket,"POST {}/input/{id} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: 18433\r\n\r\n",s.prefix,s.addr).unwrap();
    read(socket, 413);
    assert!(s.server.connection().is_none());
    let id = s.join();
    s.sent(&id, 1, press());
    let mut socket = TcpStream::connect(s.addr).unwrap();
    write!(socket,"POST {}/input/{id} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: 180\r\n\r\n{{",s.prefix,s.addr).unwrap();
    drop(socket);
    wait_for(|| s.server.connection().is_none());
    assert_eq!(s.fake.cancelled.lock().unwrap().len(), 4);
}

#[test]
fn receipt_timeout_and_mid_batch_target_change_do_not_continue() {
    let s = Site::new();
    let id = s.join();
    s.fake.defer.store(true, Ordering::Release);
    let actions = json!([{"type":"click","button":"left"},{"type":"move","x":1,"y":1}]);
    let batch = s.input(&id, 1, actions.clone());
    wait_for(|| s.fake.pending.lock().unwrap().is_some());
    s.fake.ready(18);
    s.fake
        .pending
        .lock()
        .unwrap()
        .take()
        .unwrap()
        .send(Outcome::Sent)
        .unwrap();
    assert!(read(batch, 200).contains("partial"));
    s.fake.ready(17);
    assert!(read(s.input(&id, 2, actions), 200).contains("unknown"));
    assert_eq!(s.fake.actions.lock().unwrap().len(), 2);
    assert_eq!(s.server.activity(), 1);
    assert_eq!(s.fake.cancelled.lock().unwrap().len(), 2);
}

struct Files;
impl wdeck_share::Service for Files {
    fn download(
        &self,
        _: wdeck_share::Resource,
        _: &str,
    ) -> wdeck_share::Result<wdeck_share::Download> {
        let bytes = vec![1u8; 8 * 1024 * 1024];
        Ok(wdeck_share::Download {
            name: "sample.bin".to_owned(),
            content: None,
            len: bytes.len() as u64,
            reader: Box::new(io::Cursor::new(bytes)),
        })
    }
    fn request(&self, _: wdeck_share::Request) -> wdeck_share::Result<Value> {
        unreachable!()
    }
    fn upload(&self, _: &str, _: u64, _: &mut dyn Read) -> wdeck_share::Result<Value> {
        unreachable!()
    }
    fn archive(&self, _: &str) -> wdeck_share::Result<Box<dyn wdeck_share::Archive>> {
        unreachable!()
    }
    fn revoke(&self) {}
}

#[test]
fn sharing_and_input_have_independent_sockets_queues_and_shutdown() {
    let files = wdeck_share::serve(Ipv4Addr::LOCALHOST, Arc::new(Files)).unwrap();
    let path = format!("/{}/file/sample", files.url().split('/').nth(3).unwrap());
    let s = Site::new();
    let id = s.join();
    let mut download = request(files.address, &path, None);
    let mut header = [0u8; 12];
    download.read_exact(&mut header).unwrap();
    assert_eq!(&header, b"HTTP/1.1 200");
    s.sent(&id, 1, press());
    for _ in 0..4 {
        thread::sleep(Duration::from_millis(120));
        assert_eq!(s.post("ping", json!({"connection":id}))["reason"], "ready");
    }
    s.sent(
        &id,
        2,
        json!([{"type":"button","button":"left","down":false}]),
    );
    s.server.stop();
    assert!(io::copy(&mut download, &mut io::sink()).unwrap() >= 8 * 1024 * 1024);
    let other = Site::new();
    let next = other.join();
    files.close();
    other.sent(&next, 1, press());
}

#[test]
fn a_trickling_action_cannot_become_fresh_when_the_body_finally_arrives() {
    let s = Site::new();
    let id = s.join();
    let mut socket = TcpStream::connect(s.addr).unwrap();
    let body = json!({"connection":id,"epoch":"17","seq":1,"actions":press()}).to_string();
    write!(socket,"POST {}/input/{id} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{{",s.prefix,s.addr,body.len()).unwrap();
    wait_for(|| s.server.connection().is_none());
    let _ = socket.write_all(&body.as_bytes()[1..]);
    assert_eq!(s.fake.cancelled.lock().unwrap().len(), 1);
    assert!(s.fake.actions.lock().unwrap().is_empty());
}
