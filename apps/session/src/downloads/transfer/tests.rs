use super::*;
use http_download_engine::Checkpoint;
use std::{
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    os::unix::fs::FileExt,
    time::Duration,
};
use tempfile::tempfile;

#[test]
#[ignore = "private process entrypoint used by the transfer tests"]
fn worker_entry() {
    if std::env::args().any(|a| a == "downloads::transfer::tests::worker_entry") {
        worker().unwrap();
    }
}

const TOTAL: u64 = 16 << 20;
const WAIT: Duration = Duration::from_secs(8);

struct Fixture {
    pool: Pool,
    inbox: Receiver<Event>,
    server: TcpListener,
}

impl Fixture {
    fn new() -> Self {
        let (pool, inbox) = Pool::new();
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        server.set_nonblocking(true).unwrap();
        Self {
            pool,
            inbox,
            server,
        }
    }
    fn job(&self, file: &File, replay: Replay) -> Job {
        Job {
            file: file.try_clone().unwrap(),
            url: format!(
                "http://{}/file?hidden=example",
                self.server.local_addr().unwrap()
            ),
            replay,
            direct: false,
            proxy: Some("http://127.0.0.1:1".into()),
            no_proxy: "127.0.0.1".into(),
            max_bytes: TOTAL,
            resume: None,
            fallback: None,
        }
    }
    fn accept(&self) -> (TcpStream, String) {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Ok((mut tcp, _)) = self.server.accept() {
                tcp.set_read_timeout(Some(WAIT)).unwrap();
                let mut reader = BufReader::new(&mut tcp);
                let mut request = String::new();
                while !request.ends_with("\r\n\r\n") {
                    assert_ne!(reader.read_line(&mut request).unwrap(), 0);
                }
                return (tcp, request);
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
    }
    fn pieces(&self, file: &File) -> Vec<TcpStream> {
        assert!(self.pool.start(1, self.job(file, Replay::Allowed)));
        let (mut probe, first) = self.accept();
        assert!(first.contains("Range: bytes=0-0"));
        write!(probe, "HTTP/1.1 206 Partial\r\nContent-Range: bytes 0-0/{TOTAL}\r\nETag: \"v\"\r\nContent-Length: 1\r\n\r\nx").unwrap();
        let mut sockets = Vec::new();
        for _ in 0..2 {
            let (mut tcp, request) = self.accept();
            let range = request
                .lines()
                .find_map(|s| s.strip_prefix("Range: bytes="))
                .unwrap();
            write!(tcp, "HTTP/1.1 206 Partial\r\nContent-Range: bytes {range}/{TOTAL}\r\nETag: \"v\"\r\nContent-Length: 8388608\r\n\r\nabc").unwrap();
            sockets.push(tcp);
        }
        loop {
            match self.inbox.recv_timeout(WAIT).unwrap() {
                Event::Progress { token: 1, progress } if progress.bytes == 6 => break,
                Event::Progress { .. } => (),
                _ => panic!("premature terminal event"),
            }
        }
        sockets
    }
    fn checkpoint(&self) -> (u64, Vec<u8>) {
        loop {
            match self.inbox.recv_timeout(WAIT).unwrap() {
                Event::Progress { .. } => (),
                Event::Checkpoint {
                    token: 1,
                    sequence,
                    bytes,
                    data,
                } => {
                    let cp = Checkpoint::decode(&data).unwrap();
                    assert_eq!(cp.sequence(), sequence);
                    assert_eq!(cp.bytes(), bytes);
                    return (sequence, data);
                }
                _ => panic!("checkpoint missing"),
            }
        }
    }
    fn terminal(&self) -> (u64, Completion, bool) {
        loop {
            match self.inbox.recv_timeout(WAIT).unwrap() {
                Event::Progress { .. } => (),
                Event::Finished {
                    token,
                    result,
                    lost,
                } => return (token, result, lost),
                _ => panic!("unexpected checkpoint"),
            }
        }
    }
}

#[test]
fn transferred_file_and_once_semantics() {
    let f = Fixture::new();
    let root = tempfile::tempdir().unwrap();
    let (stage, file) = wdeck_storage::downloads::Destination::select(root.path())
        .unwrap()
        .create(uuid::Uuid::new_v4(), 1)
        .unwrap();
    f.pool.limits(Limits {
        connections: 1,
        ..Limits::default()
    });
    assert!(f.pool.start(10, f.job(&file, Replay::Once)));
    assert!(!f.pool.start(10, f.job(&file, Replay::Once)));
    drop(file);
    let (mut tcp, request) = f.accept();
    assert!(stage.open().is_err());
    assert!(request.starts_with("GET /file?hidden=example HTTP/1.1"));
    assert!(!request.contains("Range:"));
    write!(tcp, "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nContent-Disposition: attachment; filename=abc.zip\r\n\r\nabc").unwrap();
    let (token, result, lost) = f.terminal();
    assert_eq!((token, lost), (10, false));
    let (outcome, seal) = result.unwrap();
    assert_eq!(outcome.filename.as_deref(), Some("abc.zip"));
    let file = stage.open().unwrap();
    assert_eq!(*seal, Seal::capture(&file, outcome.bytes).unwrap());
    let mut bytes = [0; 3];
    file.read_exact_at(&mut bytes, 0).unwrap();
    assert_eq!(&bytes, b"abc");
    drop(file);
    stage.plan_sealed("abc.zip", &seal).unwrap();
    assert!(f.pool.start(11, f.job(&tempfile().unwrap(), Replay::Once)));
    drop(f.accept());
    assert_eq!(f.terminal(), (11, Err(Error::Network), false));
    assert!(f.server.accept().is_err());
}

#[test]
fn cancel_waits_for_exact_commit_and_resumes_only_gaps() {
    let f = Fixture::new();
    let file = tempfile().unwrap();
    let _streams = f.pieces(&file);
    f.pool.cancel(1);
    let (sequence, data) = f.checkpoint();
    assert_eq!(Checkpoint::decode(&data).unwrap().bytes(), 6);
    f.pool.ack(1, sequence + 1, true);
    f.pool.ack(99, sequence, true);
    assert!(f.inbox.recv_timeout(Duration::from_millis(120)).is_err());
    f.pool.ack(1, sequence, true);
    f.pool.ack(1, sequence, false);
    assert_eq!(f.terminal(), (1, Err(Error::Cancelled), false));
    let mut job = f.job(&file, Replay::Allowed);
    job.resume = Some(data);
    assert!(f.pool.start(2, job));
    let (mut tcp, request) = f.accept();
    assert!(
        request.contains("Range: bytes=3-8388607")
            || request.contains("Range: bytes=8388611-16777215")
    );
    assert!(request.contains("If-Range: \"v\""));
    write!(
        tcp,
        "HTTP/1.1 416 Changed\r\nContent-Range: bytes */4\r\n\r\n"
    )
    .unwrap();
    loop {
        match f.inbox.recv_timeout(WAIT).unwrap() {
            Event::Checkpoint {
                sequence: next,
                token: 2,
                ..
            } => {
                assert!(next > sequence);
                f.pool.ack(2, next, false);
                break;
            }
            Event::Progress { .. } => (),
            _ => panic!("missing rejection opportunity"),
        }
    }
    assert_eq!(f.terminal(), (2, Err(Error::CheckpointRejected), false));
}

#[test]
fn stalled_commit_reaps_every_writer_without_retrying_neighbors() {
    let f = Fixture::new();
    let file = tempfile().unwrap();
    let _streams = f.pieces(&file);
    assert!(f.pool.start(2, f.job(&tempfile().unwrap(), Replay::Once)));
    let (_silent, request) = f.accept();
    assert!(!request.contains("Range:"));
    f.pool.cancel(1);
    let _ = f.checkpoint();
    let mut replies = [f.terminal(), f.terminal()];
    replies.sort_by_key(|r| r.0);
    assert_eq!(replies[0], (1, Err(Error::Cancelled), true));
    assert_eq!(replies[1], (2, Err(Error::Network), true));
    assert!(f.server.accept().is_err());
    assert_eq!(file.metadata().unwrap().len(), (8 << 20) + 3);
}

#[test]
fn explicit_stream_reset_checks_entity_in_child() {
    let f = Fixture::new();
    let file = tempfile().unwrap();
    let _streams = f.pieces(&file);
    f.pool.cancel(1);
    let (sequence, data) = f.checkpoint();
    f.pool.ack(1, sequence, true);
    assert_eq!(f.terminal(), (1, Err(Error::Cancelled), false));
    let clean = tempfile().unwrap();
    let mut retry = f.job(&clean, Replay::Allowed);
    retry.fallback = Some(data);
    assert!(f.pool.start(2, retry));
    let (mut tcp, request) = f.accept();
    assert!(!request.contains("Range:"));
    write!(
        tcp,
        "HTTP/1.1 200 OK\r\nETag: \"changed\"\r\nContent-Length: {TOTAL}\r\n\r\nwrong"
    )
    .unwrap();
    assert_eq!(f.terminal(), (2, Err(Error::Changed), false));
    assert_eq!(clean.metadata().unwrap().len(), 0);
}

#[test]
fn four_jobs_share_one_live_connection_budget() {
    let f = Fixture::new();
    f.pool.limits(Limits {
        connections: 1,
        per_origin: 1,
        bytes_per_second: Some(1),
    });
    for token in 1..=4 {
        assert!(f
            .pool
            .start(token, f.job(&tempfile().unwrap(), Replay::Once)));
    }
    assert!(!f.pool.start(5, f.job(&tempfile().unwrap(), Replay::Once)));
    let mut streams = vec![f.accept().0];
    thread::sleep(Duration::from_millis(120));
    assert!(f.server.accept().is_err());
    f.pool.limits(Limits {
        connections: 4,
        per_origin: 4,
        bytes_per_second: Some(1),
    });
    for _ in 0..3 {
        streams.push(f.accept().0);
    }
    for tcp in &mut streams {
        write!(
            tcp,
            "HTTP/1.1 200 OK\r\nContent-Length: 1024\r\n\r\n{}",
            "b".repeat(1024)
        )
        .unwrap();
    }
    thread::sleep(Duration::from_millis(100));
    assert!(f
        .inbox
        .try_iter()
        .all(|e| matches!(e, Event::Progress { .. })));
    f.pool.limits(Limits::default());
    let mut done = Vec::new();
    for _ in 0..4 {
        let (token, result, lost) = f.terminal();
        assert!(!lost);
        assert_eq!(result.unwrap().0.bytes, 1024);
        done.push(token);
    }
    done.sort_unstable();
    assert_eq!(done, [1, 2, 3, 4]);
}

#[test]
fn no_retry_or_network_on_invalid_checkpoint_or_flags() {
    let f = Fixture::new();
    let file = tempfile().unwrap();
    let mut job = f.job(&file, Replay::Allowed);
    job.resume = Some(vec![]);
    assert!(!f.pool.start(1, job));
    let mut job = f.job(&file, Replay::Allowed);
    job.resume = Some(vec![0; MAX_CHECKPOINT]);
    assert!(f.pool.start(2, job));
    assert_eq!(f.terminal(), (2, Err(Error::InvalidCheckpoint), false));
    assert!(f.server.accept().is_err());
    let mut job = f.job(&file, Replay::Once);
    job.fallback = Some(vec![0; MAX_CHECKPOINT]);
    job.resume = Some(vec![0; MAX_CHECKPOINT]);
    assert!(!f.pool.start(3, job));
}

#[test]
fn default_child_holds_eight_disjoint_segments_while_first_is_stalled() {
    const BLOCK: u64 = 8 << 20;
    const SIZE: u64 = 8 * BLOCK;
    let f = Fixture::new();
    let file = tempfile().unwrap();
    let mut job = f.job(&file, Replay::Allowed);
    job.max_bytes = SIZE;
    f.pool.limits(Limits::default());
    assert!(f.pool.start(1, job));
    let (mut probe, first) = f.accept();
    assert!(first.contains("Range: bytes=0-0"));
    write!(probe, "HTTP/1.1 206 Partial\r\nContent-Range: bytes 0-0/{SIZE}\r\nETag: \"v\"\r\nContent-Length: 1\r\n\r\nx").unwrap();
    let mut held = Vec::new();
    let mut ranges = Vec::new();
    for _ in 0..8 {
        let (mut tcp, request) = f.accept();
        assert!(request.contains("If-Range: \"v\""));
        let range = request
            .lines()
            .find_map(|s| s.strip_prefix("Range: bytes="))
            .unwrap();
        ranges.push(range.to_owned());
        write!(tcp, "HTTP/1.1 206 Partial\r\nContent-Range: bytes {range}/{SIZE}\r\nETag: \"v\"\r\nContent-Length: {BLOCK}\r\n\r\na").unwrap();
        held.push(tcp);
    }
    for i in 0..8 {
        assert!(ranges.contains(&format!("{}-{}", i * BLOCK, (i + 1) * BLOCK - 1)));
    }
    loop {
        match f.inbox.recv_timeout(WAIT).unwrap() {
            Event::Progress { progress, .. } if progress.bytes == 8 => {
                assert_eq!(progress.workers, 8);
                break;
            }
            Event::Progress { .. } => (),
            _ => panic!("premature eight-way transfer termination"),
        }
    }
    f.pool.cancel(1);
    let (sequence, data) = f.checkpoint();
    let checkpoint = Checkpoint::decode(&data).unwrap();
    assert_eq!(checkpoint.ranges().count(), 8);
    assert!(checkpoint.ranges().all(|(_, bytes)| bytes == 1));
    f.pool.ack(1, sequence, true);
    assert_eq!(f.terminal(), (1, Err(Error::Cancelled), false));
    drop(held);
}
