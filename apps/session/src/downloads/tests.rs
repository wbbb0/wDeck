//! Drive the session, file workers and transfer subprocess against a local origin.
use super::*;
use std::{
    io::{BufRead, BufReader, ErrorKind, Read, Write},
    net::{TcpListener, TcpStream},
    process::Command,
};
use transfer::Event;

const WAIT: Duration = Duration::from_secs(10);
const BLOCK: u64 = 8 << 20;
const TOTAL: u64 = 8 * BLOCK;

// The real file worker resolves proxy policy from the session environment.
fn isolated() -> Result<bool> {
    let home = tempfile::tempdir()?;
    crate::test_process::enter(|program| {
        let mut command = Command::new(program);
        command
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path())
            .env("XDG_RUNTIME_DIR", home.path());
        command
    })
}

struct Fixture {
    db: Connection,
    state: State,
    id: Uuid,
    origin: TcpListener,
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new(replay: bool) -> Result<Self> {
        let db = persistence_tests::memory()?;
        let mut state = State::load(&db)?;
        state.live = true;
        let dir = tempfile::tempdir()?;
        let origin = TcpListener::bind("127.0.0.1:0")?;
        origin.set_nonblocking(true)?;
        let url = format!("http://{}/game.zip", origin.local_addr()?);
        let id = state.add(&db, &url, "", Destination::select(dir.path())?, replay)?;
        Ok(Self {
            db,
            state,
            id,
            origin,
            dir,
        })
    }

    fn task(&self) -> &Task {
        self.state.get(self.id).unwrap()
    }

    fn until(&mut self, ready: impl Fn(&Task) -> bool) -> Result<()> {
        let timeout = crossbeam_channel::after(WAIT);
        loop {
            self.state.schedule(&self.db);
            if ready(self.task()) {
                return Ok(());
            }
            ensure!(
                self.state.busy(),
                "unexpected stop: {}",
                self.task().status()
            );
            crossbeam_channel::select! {
                recv(self.state.io) -> r => self.state.io_done(&self.db, r?)?,
                recv(self.state.events) -> e => self.state.receive(&self.db, e?),
                recv(timeout) -> _ => anyhow::bail!("timed out: {}", self.task().status()),
            }
        }
    }

    fn request(&self) -> Result<(TcpStream, String)> {
        let deadline = Instant::now() + WAIT;
        let mut tcp = loop {
            match self.origin.accept() {
                Ok((tcp, _)) => break tcp,
                Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(e) => return Err(e.into()),
            }
        };
        tcp.set_read_timeout(Some(WAIT))?;
        tcp.set_write_timeout(Some(WAIT))?;
        let mut reader = BufReader::new(&mut tcp);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            ensure!(reader.read_line(&mut headers)? > 0);
        }
        assert!(headers.starts_with("GET /game.zip HTTP/1.1\r\n"));
        Ok((tcp, headers))
    }

    fn no_request(&self) {
        assert!(!self.state.busy());
        assert_eq!(
            self.origin.accept().unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
    }

    // Retain every socket. Serial downloads cannot pass the eight-request barrier.
    fn hold_ranges(&mut self, prefix: u64) -> Result<Vec<TcpStream>> {
        self.until(|t| t.op == Op::Fetch)?;
        if prefix == 0 {
            let (mut probe, headers) = self.request()?;
            assert!(headers.contains("Range: bytes=0-0\r\n"));
            write!(probe, "HTTP/1.1 206 Partial\r\nContent-Range: bytes 0-0/{TOTAL}\r\nETag: \"v\"\r\nContent-Length: 1\r\n\r\na")?;
        }
        let mut held = Vec::new();
        let mut expected: HashSet<_> = (0..8)
            .map(|i| format!("{}-{}", i * BLOCK + prefix, (i + 1) * BLOCK - 1))
            .collect();
        while !expected.is_empty() {
            let (mut socket, headers) = self.request()?;
            let range = headers
                .lines()
                .find_map(|s| s.strip_prefix("Range: bytes="))
                .context("missing range")?;
            assert!(expected.remove(range), "unexpected range: {range}");
            assert!(headers.contains("If-Range: \"v\""));
            let length = BLOCK - prefix;
            write!(socket, "HTTP/1.1 206 Partial\r\nContent-Range: bytes {range}/{TOTAL}\r\nETag: \"v\"\r\nContent-Length: {length}\r\n\r\na")?;
            held.push(socket);
        }
        self.until(|t| t.bytes() == 8 * (prefix + 1))?;
        assert_eq!(self.task().record.workers, 8);
        let busy = self
            .task()
            .record
            .stage
            .as_ref()
            .unwrap()
            .open()
            .unwrap_err();
        assert_eq!(wdeck_storage::issue(&busy), wdeck_storage::Issue::Busy);
        Ok(held)
    }

    fn stopped(&mut self, sockets: Vec<TcpStream>, prefix: u64) -> Result<()> {
        assert_eq!(self.task().op, Op::Stopping);
        self.until(|t| !t.active())?;
        for mut socket in sockets {
            assert_eq!(socket.read(&mut [0])?, 0);
        }
        let saved = State::load(&self.db)?;
        let task = saved.get(self.id).unwrap();
        assert_eq!(task.record.problem, None);
        assert_eq!(task.record.bytes, 8 * prefix);
        let cp = http::Checkpoint::decode(task.checkpoint.as_deref().unwrap())?;
        assert_eq!(cp.ranges().count(), 8);
        assert!(cp.ranges().all(|(_, n)| n == prefix));
        assert_eq!(
            task.record.stage.as_ref().unwrap().bytes()?,
            7 * BLOCK + prefix
        );
        assert!(!self.dir.path().join("game.zip").exists());
        self.no_request();
        Ok(())
    }
}

#[test]
fn pause_sleep_and_close_preserve_eight_independent_prefixes() -> Result<()> {
    if !isolated()? {
        return Ok(());
    }
    let mut f = Fixture::new(true)?;
    let first = f.hold_ranges(0)?;
    let token = f.task().token;
    f.state.pause(Some(f.id));
    f.stopped(first, 1)?;
    f.state.sleep(true);
    f.state.sleep(false);
    f.state.invalidate();
    f.state.schedule(&f.db);
    f.no_request();

    assert_eq!(f.state.resume(Some(f.id)), 0);
    let second = f.hold_ranges(1)?;
    assert_ne!(f.task().token, token);
    f.state.receive(
        &f.db,
        Event::Finished {
            token,
            result: Err(http::Error::Network),
            lost: true,
        },
    );
    f.state.io_done(
        &f.db,
        work::Report {
            token,
            result: work::Finish::Failed(Problem::Disk),
        },
    )?;
    assert_eq!(f.task().op, Op::Fetch);
    assert_eq!(f.task().bytes(), 16);
    f.state.sleep(true);
    f.stopped(second, 2)?;
    assert!(f.task().live());
    f.state.sleep(false);
    let third = f.hold_ranges(2)?;
    f.state.close();
    f.stopped(third, 3)?;
    assert_eq!(f.state.count(), 0);
    f.state.live = true;
    f.state.invalidate();
    f.state.schedule(&f.db);
    f.no_request();
    assert_eq!(f.state.resume(None), 0);
    let fourth = f.hold_ranges(3)?;
    f.state.pause(None);
    assert!(!f.state.drained());
    f.stopped(fourth, 4)?;
    let until = Instant::now() + WAIT;
    while !f.state.drained() {
        ensure!(Instant::now() < until, "download subprocess did not retire");
        thread::sleep(Duration::from_millis(5));
    }
    f.task().record.stage.as_ref().unwrap().open()?;
    Ok(())
}

#[test]
fn ambiguous_once_requires_a_new_attempt_before_publication() -> Result<()> {
    if !isolated()? {
        return Ok(());
    }
    let mut f = Fixture::new(false)?;
    f.until(|t| t.op == Op::Fetch)?;
    let (socket, headers) = f.request()?;
    assert!(!headers.contains("Range:"));
    assert!(State::load(&f.db)?.get(f.id).unwrap().record.issued);
    drop(socket);
    f.until(|t| !t.active())?;
    assert_eq!(f.task().record.problem, Some(Problem::RequestUsed));
    assert_eq!(f.state.resume(None), 1);
    f.state.invalidate();
    f.state.sleep(true);
    f.state.sleep(false);
    f.state.schedule(&f.db);
    f.no_request();

    f.state.restart(&f.db, f.id, None)?;
    f.until(|t| t.op == Op::Fetch)?;
    assert_eq!(f.task().record.attempt, 2);
    let (mut socket, headers) = f.request()?;
    assert!(!headers.contains("Range:"));
    write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\ndata")?;
    // Close before accepting the plan. Another file can claim the intended
    // name while the local commit is paused. Neither case permits a new GET.
    f.until(|t| t.op == Op::Plan)?;
    f.state.close();
    f.until(|t| !t.active())?;
    let original = f.dir.path().join("game.zip");
    let paused = State::load(&f.db)?;
    let plan = paused.get(f.id).unwrap().record.plan.as_ref().unwrap();
    assert_eq!(plan.path(), original);
    assert!(!original.exists());
    fs::write(&original, b"original")?;
    f.state.live = true;
    f.state.schedule(&f.db);
    f.no_request();
    assert_eq!(f.state.resume(Some(f.id)), 0);
    f.until(Task::done)?;
    let saved = State::load(&f.db)?;
    let task = saved.get(f.id).unwrap();
    let file = task.record.published.as_ref().unwrap().verify()?;
    assert_eq!(fs::read(file)?, b"data");
    assert_eq!(fs::read(original)?, b"original");
    assert!(task.record.stage.is_none() && task.record.plan.is_none());
    assert!(!task.has_url() && !task.live());
    f.no_request();
    Ok(())
}

#[test]
fn cannot_issue_a_get_without_a_durable_attempt() -> Result<()> {
    if !isolated()? {
        return Ok(());
    }
    let mut f = Fixture::new(false)?;
    f.db.execute_batch("PRAGMA query_only = ON")?;
    f.until(|t| !t.active())?;
    assert_eq!(f.task().record.problem, Some(Problem::Save));
    assert!(!f.task().live());
    assert!(f.state.pool.is_none());
    assert!(!State::load(&f.db)?.get(f.id).unwrap().record.issued);
    f.db.execute_batch("PRAGMA query_only = OFF")?;
    f.state.schedule(&f.db);
    let saved = State::load(&f.db)?;
    let task = saved.get(f.id).unwrap();
    assert_eq!(task.record.problem, Some(Problem::Save));
    assert!(!task.record.issued);
    assert_eq!(task.record.stage.as_ref().unwrap().bytes()?, 0);
    f.no_request();
    Ok(())
}
