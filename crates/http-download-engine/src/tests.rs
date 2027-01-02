use super::*;
use crate::{checkpoint::THRESHOLD, headers::Headers};
use flate2::{write::GzEncoder, Compression};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    os::unix::fs::FileExt,
    sync::{atomic::AtomicUsize, Mutex},
    thread::{self, JoinHandle},
    time::Instant,
};
use tempfile::tempfile;

struct Server {
    url: String,
    stop: Cancellation,
    requests: Arc<Mutex<Vec<String>>>,
    handle: Option<JoinHandle<()>>,
}

impl Server {
    fn new(handler: impl Fn(String, TcpStream) + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/path", listener.local_addr().unwrap());
        let stop = Cancellation::default();
        let done = stop.clone();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        let handle = thread::spawn(move || {
            thread::scope(|scope| {
                for stream in listener.incoming() {
                    if done.is_cancelled() {
                        break;
                    }
                    let mut stream = stream.unwrap();
                    let log = &log;
                    let handler = &handler;
                    scope.spawn(move || {
                        stream
                            .set_read_timeout(Some(Duration::from_secs(3)))
                            .unwrap();
                        let mut lines = String::new();
                        let mut reader = BufReader::new(&mut stream);
                        while !lines.ends_with("\r\n\r\n") {
                            if reader.read_line(&mut lines).unwrap_or(0) == 0 {
                                return;
                            }
                        }
                        log.lock().unwrap().push(lines.clone());
                        handler(lines, stream);
                    });
                }
            })
        });
        Self {
            url,
            stop,
            requests,
            handle: Some(handle),
        }
    }
    fn fixed(response: impl Into<Vec<u8>>) -> Self {
        let response = response.into();
        Self::new(move |_, mut stream| {
            let _ = stream.write_all(&response);
        })
    }
    fn reads(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
    fn replay(&self) -> Request {
        let mut req = Request::new(&self.url);
        req.replay = Replay::Allowed;
        req
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.cancel();
        let _ = TcpStream::connect(
            self.url
                .trim_start_matches("http://")
                .trim_end_matches("/path"),
        );
        self.handle.take().unwrap().join().unwrap();
    }
}

fn run(req: &Request, file: &File) -> Result<Outcome, Error> {
    download(req, file, None, &Cancellation::default(), |_| {}, |_| true)
}

#[test]
fn single_use_no_probe_or_redirect_even_after_silent_drop() {
    for (reply, err) in [
        (
            "HTTP/1.1 302 Found\r\nLocation: /other\r\n\r\n",
            Error::Redirect,
        ),
        (
            "HTTP/1.1 206 Partial\r\nContent-Range: bytes 0-0/4\r\n\r\nx",
            Error::Protocol,
        ),
        ("", Error::Network),
    ] {
        let server = Server::fixed(reply);
        let file = tempfile().unwrap();
        assert_eq!(run(&Request::new(&server.url), &file), Err(err));
        assert_eq!(server.reads(), 1);
        let requests = server.requests.lock().unwrap();
        assert!(requests[0].starts_with("GET /path HTTP/1.1\r\n"));
        assert!(!requests[0].contains("Range:"));
        assert_eq!(file.metadata().unwrap().len(), 0);
    }
}

#[test]
fn exact_file_grant_never_follows_a_redirect_even_when_replayable() {
    let destination = Server::fixed("HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabc");
    let origin = Server::fixed(format!(
        "HTTP/1.1 302 Found\r\nLocation: {}\r\n\r\n",
        destination.url
    ));
    let mut request = origin.replay();
    request.direct_file = true;
    let file = tempfile().unwrap();
    assert_eq!(run(&request, &file), Err(Error::Redirect));
    assert_eq!((origin.reads(), destination.reads()), (1, 0));
    assert_eq!(file.metadata().unwrap().len(), 0);
}

#[test]
fn direct_downloads_reject_disguised_login_pages_without_an_extra_request() {
    for (mime, body, reject) in [
        ("Text/HTML; charset=utf-8", "sign in", true),
        ("application/xhtml+xml", "auth", true),
        (
            "application/octet-stream",
            "\u{feff}\n  <!DOCTYPE HTML><form>",
            true,
        ),
        ("application/zip", "<HTML lang=en>", true),
        ("application/zip", "<!-- proxy -->\r\n<html>", true),
        (
            "application/zip",
            "<?xml version='1.0'?> <!-- auth --> <form>",
            true,
        ),
        ("application/zip", "<!-- note --> <header>", false),
        ("application/zip", "<header>ok", false),
        ("application/zip", "PK", false),
    ] {
        for direct in [false, true] {
            let server = Server::fixed(format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ));
            let mut request = Request::new(&server.url);
            request.direct_file = direct;
            let result = run(&request, &tempfile().unwrap());
            if direct && reject {
                assert_eq!(result, Err(Error::Protocol));
            } else {
                assert_eq!(result.unwrap().bytes, body.len() as u64);
            }
            assert_eq!(server.reads(), 1);
            assert!(!server.requests.lock().unwrap()[0].contains("Range:"));
        }
    }
}

#[test]
fn manual_redirect_probe_200_consumes_same_connection() {
    let destination = Server::fixed("HTTP/1.1 200 OK\r\nContent-Length: 3\r\nContent-Disposition: attachment; filename=a; filename*=UTF-8''%E6%B8%B8.zip\r\n\r\nabc");
    let server = Server::fixed(format!(
        "HTTP/1.1 307 Temporary\r\nLocation: {}#private\r\n\r\n",
        destination.url
    ));
    let file = tempfile().unwrap();
    let outcome = run(&server.replay(), &file).unwrap();
    assert_eq!(outcome.filename.as_deref(), Some("游.zip"));
    assert_eq!(outcome.bytes, 3);
    assert_eq!((server.reads(), destination.reads()), (1, 1));
    let mut bytes = [0; 3];
    file.read_exact_at(&mut bytes, 0).unwrap();
    assert_eq!(&bytes, b"abc");
}

#[test]
fn redirect_policy_and_request_limits() {
    let base = Url::parse("https://example.test/path").unwrap();
    for target in [
        "http://example.test",
        "ftp://example.test",
        "//name:pass@host/",
        "/dir\n/x",
        "/dir\\x",
    ] {
        assert!(parse_url(target, Some(&base)).is_err());
    }
    let server = Server::fixed("HTTP/1.1 302 Found\r\nLocation: /again\r\n\r\n");
    assert_eq!(
        run(&server.replay(), &tempfile().unwrap()),
        Err(Error::Redirect)
    );
    assert_eq!(server.reads(), 6);
    let mut req = server.replay();
    assert_eq!(req.workers, 8);
    req.workers = MAX_WORKERS + 1;
    assert_eq!(run(&req, &tempfile().unwrap()), Err(Error::InvalidRequest));
}

#[test]
fn empty_416_needs_independent_confirmation() {
    for (body, success) in [("", true), ("wrong", false)] {
        let server = Server::new(move |request, mut tcp| {
            if request.contains("Range: bytes=0-0") {
                write!(
                    tcp,
                    "HTTP/1.1 416 Empty\r\nContent-Range: bytes */0\r\n\r\n"
                )
                .unwrap();
            } else {
                write!(
                    tcp,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let file = tempfile().unwrap();
        assert_eq!(run(&server.replay(), &file).is_ok(), success);
        assert_eq!(file.metadata().unwrap().len(), 0);
        assert_eq!(server.reads(), 2);
    }
}

#[test]
fn weak_small_or_unknown_range_is_discarded() {
    for range in ["0-0/16777216", "0-0/*", "0-0/3"] {
        let server = Server::new(move |request, mut tcp| {
            if request.contains("Range: bytes=0-0") {
                write!(tcp, "HTTP/1.1 206 Partial\r\nContent-Range: bytes {range}\r\nETag: W/\"v\"\r\nContent-Length: 1\r\n\r\nx").unwrap();
            } else {
                write!(tcp, "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nabc").unwrap();
            }
        });
        let file = tempfile().unwrap();
        let result = run(&server.replay(), &file);
        if range == "0-0/16777216" {
            assert_eq!(result, Err(Error::Changed));
            continue;
        }
        assert_eq!(result.unwrap().bytes, 3);
        assert_eq!(server.reads(), 2);
        let mut bytes = [0; 3];
        file.read_exact_at(&mut bytes, 0).unwrap();
        assert_eq!(&bytes, b"abc");
    }
}

#[test]
fn compressed_and_unknown_bodies_cannot_exceed_cap() {
    let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
    gz.write_all(&[9; 16384]).unwrap();
    let compressed = gz.finish().unwrap();
    let mut reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
        compressed.len()
    )
    .into_bytes();
    reply.extend(compressed);
    let gzip = Server::fixed(reply);
    let stream = Server::fixed(format!(
        "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}",
        "a".repeat(4096)
    ));
    for server in [&gzip, &stream] {
        let file = tempfile().unwrap();
        let mut req = Request::new(&server.url);
        req.max_bytes = 1024;
        assert_eq!(run(&req, &file), Err(Error::Limit));
        assert!(file.metadata().unwrap().len() <= 1024);
    }
    assert_eq!(
        run(&gzip.replay(), &tempfile().unwrap()).unwrap().bytes,
        16384
    );
}

#[test]
fn proxy_is_explicit_and_response_backoff_shared() {
    let server = Server::fixed("HTTP/1.1 429 Later\r\nRetry-After: 7200\r\n\r\n");
    let mut req = Request::new("http://host.invalid/path");
    req.proxy = Some(server.url.trim_end_matches("/path").to_owned());
    for _ in 0..2 {
        assert!(matches!(run(&req, &tempfile().unwrap()),
            Err(Error::Http { status: 429, retry_after: Some(delay) }) if delay <= Duration::from_secs(3600)));
    }
    assert_eq!(server.reads(), 1);
    assert!(server.requests.lock().unwrap()[0].starts_with("GET http://host.invalid/path HTTP/1.1"));
}

#[test]
fn no_wait_for_server_on_cancel_or_idle_timeout() {
    let server = Server::new(|_, mut stream| {
        let mut line = String::new();
        let _ = BufReader::new(&mut stream).read_line(&mut line);
    });
    let cancel = Cancellation::default();
    let mut request = Request::new(&server.url);
    request.idle_timeout = Duration::from_millis(150);
    assert_eq!(run(&request, &tempfile().unwrap()), Err(Error::Timeout));
    request.idle_timeout = Duration::from_secs(10);
    thread::scope(|scope| {
        let worker = scope.spawn(|| {
            download(
                &request,
                &tempfile().unwrap(),
                None,
                &cancel,
                |_| {},
                |_| true,
            )
        });
        let start = Instant::now();
        while server.reads() < 2 {
            assert!(start.elapsed() < Duration::from_secs(4));
            thread::sleep(Duration::from_millis(5));
        }
        let begin = Instant::now();
        cancel.cancel();
        assert_eq!(worker.join().unwrap(), Err(Error::Cancelled));
        assert!(begin.elapsed() < Duration::from_secs(1));
    });
}

#[test]
fn rejects_duplicate_bounds_and_unsafe_name() {
    let mut h = Headers::default();
    h.read(b"HTTP/1.1 200 OK\r\n").unwrap();
    h.read(b"Content-Disposition: attachment; filename*=UTF-8''..%2Fsecret\r\n")
        .unwrap();
    assert_eq!(h.filename, None);
    h.read(b"Content-Length: 1\r\n").unwrap();
    assert_eq!(h.read(b"Content-Length: 1\r\n"), Err(Error::Protocol));
}

#[test]
fn checkpoint_rejects_corruption_oversize_and_wrong_identity_before_get() {
    let server = Server::fixed("");
    let source = Url::parse(&server.url).unwrap();
    let mut cp = Checkpoint::new(&source, &source, "\"x\"".to_owned(), THRESHOLD);
    cp.sequence = 1;
    cp.prefixes[0].bytes = 4;
    cp.prefixes[0].digest = Sha256::digest(b"data").into();
    let file = tempfile().unwrap();
    file.set_len(THRESHOLD).unwrap();
    for bytes in [b"same", b"\0\0\0\0"] {
        file.write_all_at(bytes, 0).unwrap();
        let result = download(
            &server.replay(),
            &file,
            Some(&cp),
            &Cancellation::default(),
            |_| {},
            |_| true,
        );
        assert_eq!(result, Err(Error::InvalidCheckpoint));
    }
    let mut req = server.replay();
    req.url.push_str("?new");
    assert_eq!(
        download(
            &req,
            &file,
            Some(&cp),
            &Cancellation::default(),
            |_| {},
            |_| true
        ),
        Err(Error::Changed)
    );
    assert_eq!(server.reads(), 0);
    let mut data = cp.encode();
    data[42] ^= 1;
    assert!(matches!(
        Checkpoint::decode(&data),
        Err(Error::InvalidCheckpoint)
    ));
    assert!(Checkpoint::decode(&vec![0; 200_000]).is_err());
    cp.prefixes[0].bytes = THRESHOLD;
    assert!(Checkpoint::decode(&cp.encode()).is_err());
}

fn probe(tcp: &mut TcpStream, total: u64) {
    write!(tcp, "HTTP/1.1 206 Partial\r\nContent-Range: bytes 0-0/{total}\r\nETag: \"v\"\r\nContent-Length: 1\r\n\r\nx").unwrap();
}

#[test]
fn malformed_piece_stops_without_overwrite_or_retry() {
    for (response, err) in [
        ("200 OK\r\nContent-Length: 16777216\r\nETag: \"v\"", Error::RangeIgnored),
        ("206 Partial\r\nContent-Range: bytes 0-8388607/16777216\r\nETag: \"w\"", Error::Changed),
        ("206 Partial\r\nContent-Range: bytes 1-8388607/16777216\r\nETag: \"v\"", Error::Changed),
        ("206 Partial\r\nContent-Range: bytes 0-8388607/16777216\r\nETag: \"v\"\r\nContent-Encoding: gzip", Error::Changed),
        ("416 Error\r\nContent-Range: bytes */16777216", Error::Changed),
    ] {
        let server = Server::new(move |req, mut tcp| {
            if req.contains("Range: bytes=0-0\r\n") { probe(&mut tcp, THRESHOLD); }
            else { write!(tcp, "HTTP/1.1 {response}\r\n\r\nBAD").unwrap(); }
        });
        let mut req = server.replay();
        req.workers = 1;
        let file = tempfile().unwrap();
        assert_eq!(run(&req, &file), Err(err));
        assert_eq!(server.reads(), 2);
        assert_eq!(file.metadata().unwrap().len(), 0);
    }
}

#[test]
fn concurrent_segments_interrupt_and_reopen_only_missing_prefixes() {
    const BLOCK: u64 = 8 << 20;
    const TOTAL: u64 = BLOCK * 2 + 17;
    let arrived = AtomicUsize::new(0);
    let file = tempfile().unwrap();
    let observed = file.try_clone().unwrap();
    let server = Server::new(move |request, mut tcp| {
        if request.contains("Range: bytes=0-0\r\n") {
            return probe(&mut tcp, TOTAL);
        }
        assert!(request.contains("If-Range: \"v\""));
        let (first, last) = request
            .lines()
            .find_map(|s| s.strip_prefix("Range: bytes="))
            .unwrap()
            .split_once('-')
            .unwrap();
        let (first, last) = (first.parse::<u64>().unwrap(), last.parse::<u64>().unwrap());
        let size = last - first + 1;
        write!(tcp, "HTTP/1.1 206 Partial\r\nETag: \"v\"\r\nContent-Range: bytes {first}-{last}/{TOTAL}\r\nContent-Length: {size}\r\n\r\n").unwrap();
        if arrived.fetch_add(1, Ordering::SeqCst) < 2 {
            tcp.write_all(&vec![(first / BLOCK) as u8 + 1; 4096])
                .unwrap();
            // Sending to both sockets does not imply both file writes have
            // happened. Hold each response open until both prefixes exist.
            let deadline = Instant::now() + Duration::from_secs(5);
            for (offset, expected) in [(4095, 1), (BLOCK + 4095, 2)] {
                let mut last = [0];
                while observed.read_exact_at(&mut last, offset).is_err() || last != [expected] {
                    assert!(Instant::now() < deadline);
                    thread::sleep(Duration::from_millis(2));
                }
            }
        } else {
            tcp.write_all(&vec![(first / BLOCK) as u8 + 1; size as usize])
                .unwrap();
        }
    });
    let mut req = server.replay();
    req.workers = 2;
    let mut encoded = Vec::new();
    assert_eq!(
        download(
            &req,
            &file,
            None,
            &Cancellation::default(),
            |_| {},
            |cp| {
                encoded = cp.encode();
                true
            }
        ),
        Err(Error::Network)
    );
    let saved = Checkpoint::decode(&encoded).unwrap();
    assert_eq!(saved.bytes(), 8192);
    assert_eq!(server.reads(), 3);
    req.workers = 1;
    let mut final_cp = None;
    let outcome = download(
        &req,
        &file,
        Some(&saved),
        &Cancellation::default(),
        |_| {},
        |cp| {
            final_cp = Some(cp.clone());
            true
        },
    )
    .unwrap();
    assert_eq!(outcome.bytes, TOTAL);
    assert_eq!(server.reads(), 6);
    for (i, (range, prefix)) in saved.ranges().enumerate() {
        let mut bytes = vec![0; (range.end - range.start) as usize];
        file.read_exact_at(&mut bytes, range.start).unwrap();
        assert!(bytes.iter().all(|b| *b == i as u8 + 1));
        assert!(server.requests.lock().unwrap()[i + 3].contains(&format!(
            "Range: bytes={}-{}",
            range.start + prefix,
            range.end - 1
        )));
    }
    let cp = final_cp.unwrap();
    assert!(cp.sequence() > saved.sequence());
    assert_eq!(cp.bytes(), TOTAL);
    assert_eq!(
        download(
            &req,
            &file,
            Some(&cp),
            &Cancellation::default(),
            |_| {},
            |_| false
        ),
        Err(Error::CheckpointRejected)
    );
    assert_eq!(server.reads(), 6);
}

#[test]
fn redirectors_never_receive_the_final_validator() {
    let destination = Server::new(|request, mut tcp| {
        if request.contains("Range: bytes=0-0\r\n") {
            probe(&mut tcp, THRESHOLD);
        } else {
            write!(
                tcp,
                "HTTP/1.1 200 OK\r\nETag: \"v\"\r\nContent-Length: {THRESHOLD}\r\n\r\n"
            )
            .unwrap();
        }
    });
    let start = Server::fixed(format!(
        "HTTP/1.1 302 Redirect\r\nLocation: {}\r\n\r\n",
        destination.url
    ));
    let mut req = start.replay();
    req.workers = 1;
    let mut checkpoint = None;
    let file = tempfile().unwrap();
    let result = download(
        &req,
        &file,
        None,
        &Cancellation::default(),
        |_| {},
        |cp| {
            checkpoint = Some(cp.clone());
            true
        },
    );
    assert_eq!(result, Err(Error::RangeIgnored));
    assert_eq!(start.reads(), 2);
    assert!(start
        .requests
        .lock()
        .unwrap()
        .iter()
        .all(|s| !s.contains("If-Range:")));
    assert!(destination.requests.lock().unwrap()[1].contains("If-Range: \"v\""));
    let mut fallback = req.clone();
    fallback.require_same_resource(&checkpoint.unwrap());
    fallback.url = destination.url.clone();
    assert_eq!(run(&fallback, &file), Err(Error::Changed));
    assert_eq!(destination.reads(), 2);
}

#[test]
fn full_fallback_keeps_tag_total_and_resource() {
    for (reply, success) in [
        (
            "HTTP/1.1 200 OK\r\nConnection: close\r\nETag: \"v\"\r\n\r\nx",
            false,
        ),
        (
            "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nETag: \"other\"\r\n\r\nabc",
            false,
        ),
        (
            "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nETag: \"v\"\r\n\r\nabc",
            true,
        ),
    ] {
        let server = Server::new(move |request, mut stream| {
            if request.contains("Range: bytes=") {
                probe(&mut stream, 3);
            } else {
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        let outcome = run(&server.replay(), &tempfile().unwrap());
        if success {
            assert_eq!(outcome.unwrap().bytes, 3);
        } else {
            assert_eq!(outcome, Err(Error::Changed));
        }
    }
}

#[test]
fn malformed_checkpoint_geometry_cannot_allocate_unbounded_segments() {
    let source = Url::parse("http://example.test/private?secret=42").unwrap();
    let mut cp = Checkpoint::new(
        &source,
        &source,
        format!("\"{}\"", "x".repeat(254)),
        i64::MAX as u64,
    );
    cp.sequence = 1;
    let encoded = cp.encode();
    assert_eq!(encoded.len(), 164_228);
    assert!(!encoded.windows(6).any(|s| s == b"secret"));
    let loaded = Checkpoint::decode(&encoded).unwrap();
    assert_eq!(loaded.ranges().count(), 4096);
    assert_eq!(loaded.ranges().last().unwrap().0.end, loaded.total());
    let mut malformed = encoded;
    malformed[76..84].copy_from_slice(&1_u64.to_le_bytes());
    let len = malformed.len() - 32;
    let digest = Sha256::digest(&malformed[..len]);
    malformed[len..].copy_from_slice(&digest);
    assert!(Checkpoint::decode(&malformed).is_err());
}

#[test]
fn terminal_refusal_joins_all_writers_and_retains_old_file() {
    let server = Server::new(|request, mut tcp| {
        if request.contains("Range: bytes=0-0\r\n") {
            probe(&mut tcp, THRESHOLD);
        } else {
            write!(tcp, "HTTP/1.1 206 Partial\r\nContent-Length: 8388608\r\nETag: \"v\"\r\nContent-Range: bytes 0-8388607/{THRESHOLD}\r\n\r\nabc").unwrap();
        }
    });
    let file = tempfile().unwrap();
    let mut req = server.replay();
    req.workers = 1;
    let result = download(
        &req,
        &file,
        None,
        &Cancellation::default(),
        |_| {},
        |cp| {
            assert_eq!(cp.bytes(), 3);
            let mut bytes = [0; 3];
            file.read_exact_at(&mut bytes, 0).unwrap();
            assert_eq!(&bytes, b"abc");
            false
        },
    );
    assert_eq!(result, Err(Error::CheckpointRejected));
    assert_eq!(run(&req, &file), Err(Error::InvalidTarget));
    assert_eq!(server.reads(), 2);
}

#[test]
fn same_resource_fallback_must_not_publish_a_login_page() {
    let server = Server::fixed("HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nlogin");
    let url = Url::parse(&server.url).unwrap();
    let cp = Checkpoint::new(&url, &url, "\"v\"".into(), THRESHOLD);
    let mut req = server.replay();
    req.require_same_resource(&cp);
    let file = tempfile().unwrap();
    assert_eq!(run(&req, &file), Err(Error::Changed));
    assert_eq!(file.metadata().unwrap().len(), 0);
    assert_eq!(server.reads(), 1);
    assert!(!server.requests.lock().unwrap()[0].contains("Range:"));
}

#[test]
fn known_unencoded_length_also_bounds_decoded_fallback() {
    let mut gzip = GzEncoder::new(Vec::new(), Compression::fast());
    gzip.write_all(&[1; 32_768]).unwrap();
    let bytes = gzip.finish().unwrap();
    let server = Server::new(move |request, mut tcp| {
        if request.contains("Range: bytes=") {
            write!(
                tcp,
                "HTTP/1.1 206 Partial\r\nContent-Range: bytes 0-0/3\r\nContent-Length: 1\r\n\r\nx"
            )
            .unwrap();
        } else {
            write!(
                tcp,
                "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
                bytes.len()
            )
            .unwrap();
            tcp.write_all(&bytes).unwrap();
        }
    });
    let file = tempfile().unwrap();
    assert_eq!(run(&server.replay(), &file), Err(Error::Changed));
    assert!(file.metadata().unwrap().len() <= 3);
}
