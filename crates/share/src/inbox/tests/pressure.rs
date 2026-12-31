//! Run the load test alone with --ignored --nocapture --test-threads=1. Metrics include both
//! ends of the loopback connections and the sampler in the same Linux process.
use super::*;
use crate::{serve, Admission, Scope, Server, Zone};
use std::{
    io::{BufRead, BufReader, Write},
    net::{Ipv4Addr, TcpStream},
    os::unix::fs::OpenOptionsExt,
    thread,
};

const MIB: u64 = 1 << 20;
const EDGE: u64 = 1 << 32;
const HALF: u64 = 64 * MIB;
const UP: u64 = 16 * MIB;
const WAIT: Duration = Duration::from_secs(10);

impl Admission for Policy {
    fn admit(&self) -> Result<()> {
        assert!(!self.denied.load(Ordering::SeqCst));
        Ok(())
    }

    fn revoke(&self) {
        self.denied.store(true, Ordering::SeqCst);
    }
}

fn wait_for(ready: impl Fn() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(start.elapsed() < WAIT);
        thread::sleep(Duration::from_millis(1));
    }
}

fn request(server: &Server, method: &str, path: &str, headers: &str) -> TcpStream {
    let mut stream = TcpStream::connect_timeout(&server.address, WAIT).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    stream.set_write_timeout(Some(WAIT)).unwrap();
    let root = server
        .url()
        .strip_prefix(&format!("http://{}", server.address))
        .unwrap();
    write!(
        stream,
        "{method} {root}{path} HTTP/1.1\r\nHost: {}\r\n{headers}\r\n\r\n",
        server.address
    )
    .unwrap();
    stream
}

fn response(stream: TcpStream, status: &str) -> (String, BufReader<TcpStream>) {
    let mut reader = BufReader::new(stream);
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        assert!(head.len() < 8192 && reader.read_line(&mut head).unwrap() > 0);
    }
    assert!(head.starts_with(&format!("HTTP/1.1 {status} ")), "{head}");
    (head, reader)
}

fn reply(stream: TcpStream) -> Value {
    serde_json::from_reader(response(stream, "200").1).unwrap()
}

fn post(server: &Server, query: Value) -> Value {
    post_status(server, query, "200")
}

fn post_status(server: &Server, query: Value, status: &str) -> Value {
    let body = serde_json::to_vec(&query).unwrap();
    let headers = format!(
        "Content-Type: application/json\r\nContent-Length: {}",
        body.len()
    );
    let mut stream = request(server, "POST", "api", &headers);
    stream.write_all(&body).unwrap();
    serde_json::from_reader(response(stream, status).1).unwrap()
}

#[test]
fn manifest_rejection_carries_the_group_receipt_only_on_a_terminal_transition() {
    let tmp = tempfile::tempdir().unwrap();
    let policy = Arc::new(Policy::default());
    let inbox = Arc::new(setup(tmp.path(), policy.clone()));
    let scope = Arc::new(Scope::management(
        vec![(Zone::Inbox, inbox.clone())],
        policy,
    ));
    let server = serve(Ipv4Addr::LOCALHOST, scope).unwrap();
    for (name, path, code) in [
        ("private", ".trash/file", "400"),
        ("duplicate", "FILE", "409"),
    ] {
        let group = begin(&inbox, name, 2, 0, true);
        let req = json!({"op":"manifest","group":group,"offset":0,
            "files":[{"path":"file","size":0},{"path":path,"size":0}]});
        let failure = post_status(&server, req.clone(), code);
        let actual = post(&server, json!({"op":"status","group":group}));
        assert_eq!(actual["state"], "failed");
        assert_eq!(failure["receipt"], actual);
        assert_eq!(failure["error"], actual["message"]);
        // Out-of-phase requests are rejected without making a new decision.
        assert!(post_status(&server, req, "400").get("receipt").is_none());
        assert_eq!(post(&server, json!({"op":"cancel","group":group})), actual);
    }
    server.close();
}

fn manifest(server: &Server, name: &str, count: usize, size: u64) -> String {
    let start = Instant::now();
    let begin = post(
        server,
        json!({
            "op":"begin","request":Uuid::new_v4(),"parent":ROOT,"name":name,
            "directory":true,"count":count,"bytes":count as u64 * size
        }),
    );
    let group = begin["group"].as_str().unwrap();
    for offset in (0..count).step_by(64) {
        let files = (offset..(offset + 64).min(count))
            .map(|n| json!({"path":format!("{n}.bin"),"size":size}))
            .collect::<Vec<_>>();
        post(
            server,
            json!({"op":"manifest","group":group,"offset":offset,"files":files}),
        );
    }
    let sealed = post(server, json!({"op":"seal","group":group}));
    assert_eq!(sealed["state"], "ready");
    assert_eq!(sealed["message"].is_string(), count >= 16_384);
    eprintln!(
        "manifest entries={count} elapsed={:?} pss_kib={} fd={}",
        start.elapsed(),
        pss(),
        fds()
    );
    group.into()
}

fn pending(server: &Server, inbox: &Inbox, group: &str) -> Vec<TcpStream> {
    let streams = (0..4)
        .map(|i| {
            let slot = post(server, json!({"op":"slot","group":group,"index":i}));
            let path = format!("put/{}", slot["ticket"].as_str().unwrap());
            let mut socket = request(server, "PUT", &path, &format!("Content-Length: {UP}"));
            socket.write_all(&[i]).unwrap();
            socket
        })
        .collect();
    wait_for(|| {
        inbox
            .transfers()
            .iter()
            .any(|t| t.group == group && t.received == 4)
    });
    streams
}

fn range(server: &Server, path: &str) -> BufReader<TcpStream> {
    let first = EDGE - HALF;
    let end = EDGE + HALF - 1;
    let stream = request(server, "GET", path, &format!("Range: bytes={first}-{end}"));
    let (head, reader) = response(stream, "206");
    assert!(head.contains(&format!(
        "Content-Range: bytes {first}-{end}/{}\r\n",
        EDGE + HALF
    )));
    assert!(head.contains(&format!("Content-Length: {}\r\n", HALF * 2)));
    reader
}

fn fds() -> usize {
    fs::read_dir("/proc/self/fd").unwrap().count()
}

fn pss() -> u64 {
    fs::read_to_string("/proc/self/smaps_rollup")
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("Pss:"))
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

fn cpu() -> Duration {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: the destination is a live, writable timespec.
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut t) },
        0
    );
    Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
}

fn transfer(server: &Server, inbox: &Inbox, path: &str) {
    let group = manifest(server, "complete", 4, UP);
    let puts = pending(server, inbox, &group);
    let mut latencies = Vec::new();
    let mut max_pss = pss();
    let mut max_fd = fds();
    let cpu_start = cpu();
    let start = Instant::now();
    let elapsed = thread::scope(|scope| {
        let gets = [range(server, path), range(server, path)];
        max_pss = max_pss.max(pss());
        max_fd = max_fd.max(fds());
        let mut workers = Vec::new();
        for mut body in gets {
            workers.push(scope.spawn(move || {
                assert_eq!(
                    io::copy(&mut body.by_ref().take(HALF - 4), &mut io::sink()).unwrap(),
                    HALF - 4
                );
                let mut marker = [0; 8];
                body.read_exact(&mut marker).unwrap();
                assert_eq!(&marker, b"abcdEFGH");
                assert_eq!(io::copy(&mut body, &mut io::sink()).unwrap(), HALF - 4);
                start.elapsed()
            }));
        }
        for (i, mut stream) in puts.into_iter().enumerate() {
            workers.push(scope.spawn(move || {
                io::copy(&mut io::repeat(i as u8).take(UP - 1), &mut stream).unwrap();
                assert_eq!(reply(stream)["state"], "ready");
                start.elapsed()
            }));
        }
        loop {
            let tick = Instant::now();
            let page = post(server, json!({"op":"list","id":ROOT}));
            latencies.push(tick.elapsed());
            assert_eq!(page["items"].as_array().unwrap().len(), 1);
            max_pss = max_pss.max(pss());
            max_fd = max_fd.max(fds());
            if workers.iter().all(|h| h.is_finished()) {
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
        workers
            .into_iter()
            .map(|w| w.join().unwrap())
            .max()
            .unwrap()
    });
    let used = cpu() - cpu_start;
    latencies.sort_unstable();
    let n = latencies.len();
    let mib = (4 * HALF + 4 * (UP - 1)) as f64 / MIB as f64;
    eprintln!(
        "loopback 2 GET + 4 PUT {mib:.2} MiB in {elapsed:?} = {:.1} MiB/s cpu={used:?} sampled_peak_pss_kib={max_pss} sampled_peak_fd={max_fd} list n={n} p50={:?} p95={:?} max={:?}",
        mib / elapsed.as_secs_f64(), latencies[n / 2], latencies[(95 * n).div_ceil(100) - 1], latencies[n - 1]
    );
    let done = post(server, json!({"op":"finish","group":group}));
    assert_eq!(done["state"], "done");
    assert_eq!(done["received"], 4 * UP);
    for i in 0..4 {
        let mut f = File::open(inbox.path().join(format!("complete/{i}.bin"))).unwrap();
        assert_eq!(f.metadata().unwrap().len(), UP);
        let mut block = [0; 16 * 1024];
        for _ in 0..UP / block.len() as u64 {
            f.read_exact(&mut block).unwrap();
            assert!(block == [i; 16 * 1024]);
        }
    }
}

#[test]
#[ignore = "isolated Linux loopback load and process-wide resource measurements"]
fn loopback_transfers() {
    let tmp = tempfile::tempdir().unwrap();
    let initial_fd = fds();
    eprintln!("before pss_kib={} fd={initial_fd}", pss());
    let policy = Arc::new(Policy::default());
    let inbox = Arc::new(setup(tmp.path(), policy.clone()));
    let scope = Arc::new(Scope::management(
        vec![(Zone::Inbox, inbox.clone())],
        policy.clone(),
    ));
    let server = serve(Ipv4Addr::LOCALHOST, scope.clone()).unwrap();
    {
        let mut file = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(inbox.path().join("sparse"))
            .unwrap();
        file.set_len(EDGE + HALF).unwrap();
        file.seek(SeekFrom::Start(EDGE - 4)).unwrap();
        file.write_all(b"abcdEFGH").unwrap();
        assert!(file.metadata().unwrap().blocks() * 512 < MIB);
    }
    let list = post(&server, json!({"op":"list","id":ROOT}));
    let path = format!("file/{}", list["items"][0]["id"].as_str().unwrap());
    for count in [16_383, 16_384] {
        let group = manifest(&server, "batch", count, 0);
        assert_eq!(
            post(&server, json!({"op":"cancel","group":group}))["state"],
            "cancelled"
        );
        assert_eq!(policy.active.load(Ordering::SeqCst), 0);
        assert!(!inbox.path().join("batch").exists());
    }
    transfer(&server, &inbox, &path);
    let group = manifest(&server, "cancel", 4, UP);
    let held = pending(&server, &inbox, &group);
    assert_eq!(
        post(&server, json!({"op":"cancel","group":group}))["state"],
        "cancelled"
    );
    drop(held);
    wait_for(|| !scope.active() && policy.active.load(Ordering::SeqCst) == 0);
    let group = manifest(&server, "stop", 4, UP);
    let held = pending(&server, &inbox, &group);
    let downloads = [range(&server, &path), range(&server, &path)];
    wait_for(|| server.clients() == 6);
    let stop = Instant::now();
    server.close();
    wait_for(|| server.clients() == 0 && !scope.active());
    inbox.sweep();
    assert!(policy.denied.load(Ordering::SeqCst));
    assert_eq!(policy.active.load(Ordering::SeqCst), 0);
    assert!(!inbox.path().join("cancel").exists());
    assert!(!inbox.path().join("stop").exists());
    let peer = fs::read_dir(inbox.path().parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p != inbox.path())
        .unwrap();
    assert_eq!(fs::read_dir(peer).unwrap().count(), 0);
    drop((downloads, held, server, scope, inbox));
    wait_for(|| fds() == initial_fd);
    eprintln!(
        "shutdown+cleanup={:?} after pss_kib={} fd={}",
        stop.elapsed(),
        pss(),
        fds()
    );
}

// Pause the destination on either side of its real publication permit. No
// wall-clock race is needed to compare the HTTP and handheld receipts.
struct Paused {
    room: Dir,
    before: bool,
    fail: bool,
    entered: Arc<AtomicBool>,
    resume: Arc<AtomicBool>,
}

impl Destination for Paused {
    fn room(&self) -> &Dir {
        &self.room
    }
    fn validate(&self, _: &Member) -> Result<()> {
        Ok(())
    }
    fn publish(&self, _: &[Member], permit: &dyn Fn() -> Result<()>) -> Result<()> {
        if !self.before {
            permit()?;
        }
        self.entered.store(true, Ordering::Release);
        wait_for(|| self.resume.load(Ordering::Acquire));
        if self.before {
            permit()?;
        }
        if self.fail {
            return Err(Failure::Storage);
        }
        Ok(())
    }
}

#[test]
fn http_cancel_on_both_sides_of_publication_preserves_the_final_receipt() {
    let tmp = tempfile::tempdir().unwrap();
    let inbox = Arc::new(setup(tmp.path(), Arc::default()));
    let server = serve(Ipv4Addr::LOCALHOST, inbox.clone()).unwrap();
    for (before, fail, expected) in [
        (true, false, "cancelled"),
        (false, false, "done"),
        (false, true, "failed"),
    ] {
        let entered = Arc::new(AtomicBool::new(false));
        let resume = Arc::new(AtomicBool::new(false));
        let room = tempfile::tempdir().unwrap();
        let start = Begin {
            request: Uuid::new_v4(),
            parent: ROOT.into(),
            name: expected.into(),
            directory: true,
            count: 0,
            bytes: 0,
        };
        let result = inbox
            .uploads
            .begin(start, || {
                Ok(Box::new(Paused {
                    room: Dir::open(room.path())?,
                    before,
                    fail,
                    entered: entered.clone(),
                    resume: resume.clone(),
                }))
            })
            .unwrap();
        let group = result["group"].as_str().unwrap();
        let send = |op: &str| post(&server, json!({"op":op,"group":group}));
        assert_eq!(send("seal")["state"], "ready");
        let final_status = thread::scope(|s| {
            let finish = s.spawn(|| send("finish"));
            wait_for(|| entered.load(Ordering::Acquire));
            assert_eq!(send("status")["state"], "publishing");
            assert_eq!(inbox.transfers()[0].cancellable, before);
            let cancelled = send("cancel");
            resume.store(true, Ordering::Release);
            assert_eq!(
                cancelled["state"],
                if before { "cancelled" } else { "publishing" }
            );
            finish.join().unwrap()
        });
        assert_eq!(final_status["state"], expected);
        assert_eq!(inbox.transfers()[0].status, expected);
        if fail {
            assert_eq!(final_status["message"], "发布结果待核对，请刷新目录");
        }
        for op in ["cancel", "cancel", "finish", "status"] {
            assert_eq!(send(op), final_status);
        }
    }
}

#[test]
#[ignore = "requires Node, Playwright and a Chromium browser"]
fn browser_uploads() {
    let tmp = tempfile::tempdir().unwrap();
    let policy = Arc::new(Policy::default());
    let inbox = Arc::new(setup(tmp.path(), policy.clone()));
    let scope = Arc::new(Scope::management(
        vec![(Zone::Inbox, inbox.clone())],
        policy.clone(),
    ));
    let server = serve(Ipv4Addr::LOCALHOST, scope.clone()).unwrap();
    let mut browser = std::process::Command::new("node")
        .arg("web/browser.mjs")
        .env("WDECK_TEST_URL", server.url())
        .spawn()
        .unwrap();
    let mut partial = None;
    while browser.try_wait().unwrap().is_none() {
        if let Some(t) = inbox
            .transfers()
            .into_iter()
            .find(|t| t.name == "partial.bin" && t.received > 0 && t.received < t.bytes)
        {
            eprintln!(
                "Observed partial browser upload: {}/{} bytes",
                t.received, t.bytes
            );
            partial = Some(t.group);
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(browser.wait().unwrap().success());
    let group = partial.expect("the server must receive part of the browser PUT");
    wait_for(|| server.clients() == 0 && !scope.active());
    assert!(server.running());
    let status = post(&server, json!({"op":"status","group":group}));
    assert_eq!(status["state"], "ready");
    assert_eq!(status["completed"], 0);
    assert_eq!(status["received"], 0);
    assert_eq!(
        post(&server, json!({"op":"cancel","group":group}))["state"],
        "cancelled"
    );
    server.close();
    wait_for(|| server.clients() == 0 && !scope.active());
    inbox.sweep();
    wait_for(|| policy.active.load(Ordering::SeqCst) == 0);
    assert_eq!(
        fs::read(inbox.path().join("receipt.bin")).unwrap(),
        b"upload"
    );
    assert_eq!(fs::read_dir(inbox.path()).unwrap().count(), 1);
}
