use super::*;
use std::sync::atomic::AtomicUsize;

#[derive(Default)]
struct Fixture {
    closed: AtomicUsize,
}

impl Service for Fixture {
    fn request(&self, q: Request) -> Result<Value> {
        match q {
            Request::List { id, .. } if id == "root" => Ok(serde_json::json!({"name":"收件"})),
            _ => Err(Failure::Invalid),
        }
    }
    fn download(&self, _: Resource, id: &str) -> Result<Download> {
        if id != "sample" {
            return Err(Failure::Expired);
        }
        Ok(Download {
            name: "sample.txt".into(),
            content: None,
            len: 6,
            reader: Box::new(io::Cursor::new(b"abcdef")),
        })
    }
    fn upload(&self, _: &str, _: u64, _: &mut dyn Read) -> Result<Value> {
        Err(Failure::Invalid)
    }
    fn archive(&self, _: &str) -> Result<Box<dyn Archive>> {
        Err(Failure::Invalid)
    }
    fn revoke(&self) {
        self.closed.fetch_add(1, Ordering::SeqCst);
    }
}
fn send(server: &Server, method: &str, path: &str, headers: &str, body: &str) -> String {
    let mut conn = TcpStream::connect(server.address).unwrap();
    conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let root = server
        .url()
        .strip_prefix(&format!("http://{}", server.address))
        .unwrap();
    write!(
        conn,
        "{method} {root}{path} HTTP/1.1\r\nHost: {}\r\n{headers}",
        server.address
    )
    .unwrap();
    if !body.is_empty() {
        write!(conn, "Content-Length: {}\r\n", body.len()).unwrap();
    }
    conn.write_all(b"\r\n").unwrap();
    conn.write_all(body.as_bytes()).unwrap();
    let mut b = String::new();
    conn.read_to_string(&mut b).unwrap();
    b
}
#[test]
fn one_scope_and_strict_ranges() {
    let srv = serve(Ipv4Addr::LOCALHOST, Arc::new(Fixture::default())).unwrap();
    let get = |path: &str, headers: &str| send(&srv, "GET", path, headers, "");
    let got = get("file/sample", "Range: bytes=1-3\r\n");
    assert!(
        got.starts_with("HTTP/1.1 206")
            && got.ends_with("bcd")
            && got.contains("Cache-Control: no-store")
            && got.contains("Content-Disposition: attachment")
    );
    assert!(get("file/sample", "Range: bytes=-2\r\n").ends_with("ef"));
    assert!(get("file/sample", "Range: bytes=6-\r\n").contains("416 Range"));
    assert!(send(&srv, "HEAD", "file/sample", "", "").ends_with("\r\n\r\n"));
    assert!(get("preview/sample", "").contains("404 Not Found"));
    let list = r#"{"op":"list","id":"root"}"#;
    assert!(send(
        &srv,
        "POST",
        "api",
        "Content-Type: application/json\r\n",
        list
    )
    .contains("收件"));
    assert!(get("", "").contains("text/html"));
    assert_eq!(
        byte_range("bytes=4294967296-", 4294967297),
        Some((4294967296, 4294967296))
    );
    assert_eq!(byte_range("bytes=0-0", 0), None);
}
#[test]
fn stop_revokes_and_interrupts_incomplete_requests() {
    let api = Arc::new(Fixture::default());
    let server = serve(Ipv4Addr::LOCALHOST, api.clone()).unwrap();
    let mut sockets = Vec::new();
    for _ in 0..3 {
        let mut socket = TcpStream::connect(server.address).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        socket.write_all(b"GET /").unwrap();
        sockets.push(socket);
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while server.clients() != 3 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(1))
    }
    assert_eq!(server.clients(), 3);
    server.close();
    server.close();
    assert_eq!(api.closed.load(Ordering::SeqCst), 1);
    for mut socket in sockets {
        assert!(!matches!(socket.read(&mut [0; 1]), Ok(1)))
    }
    while server.clients() != 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(1))
    }
    assert_eq!(server.clients(), 0);
}
