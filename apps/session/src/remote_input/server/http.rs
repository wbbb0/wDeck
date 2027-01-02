use super::*;
use std::{
    io::{Read, Write},
    net::TcpStream,
};

const SOCKETS: usize = 16;
const HEADER: usize = 8192;
// A legal 8192-byte string can double in size when JSON-escaped.
const BODY: u64 = 18 * 1024;
const TIMEOUT: Duration = Duration::from_secs(2);
const BAD: &str = "400 Bad Request";

pub(super) enum Reply {
    Pending(wire::Batch),
    Write(Vec<u8>, usize),
}

impl Reply {
    fn new(code: &str, ty: &str, body: &[u8]) -> Self {
        let mut bytes = Vec::with_capacity(body.len() + 512);
        let length = (!code.starts_with("204")).then_some(body.len() as u64);
        lan::headers(&mut bytes, code, ty, length, "").unwrap();
        bytes.extend_from_slice(body);
        Self::Write(bytes, 0)
    }

    pub(super) fn empty(code: &str) -> Self {
        Self::new(code, "text/plain", &[])
    }

    pub(super) fn json(value: serde_json::Value) -> Self {
        Self::new(
            "200 OK",
            "application/json",
            &serde_json::to_vec(&value).unwrap(),
        )
    }
}

struct Peer {
    socket: TcpStream,
    deadline: Instant,
    request: Vec<u8>,
    path: String,
    body: Option<(usize, usize)>,
    reply: Option<Reply>,
}

impl Peer {
    fn new(socket: TcpStream) -> Self {
        Self {
            socket,
            deadline: Instant::now() + TIMEOUT,
            request: Vec::new(),
            path: String::new(),
            body: None,
            reply: None,
        }
    }

    fn event(&self) -> libc::c_short {
        match self.reply {
            Some(Reply::Write(..)) => libc::POLLOUT,
            _ => libc::POLLIN,
        }
    }

    fn parse(
        &mut self,
        worker: &mut Worker,
        previous: usize,
    ) -> Result<Option<Reply>, &'static str> {
        if self.body.is_none() {
            let from = previous.saturating_sub(3);
            let Some(offset) = self.request[from..]
                .windows(4)
                .position(|s| s == b"\r\n\r\n")
            else {
                return if self.request.len() >= HEADER {
                    Err(BAD)
                } else {
                    Ok(None)
                };
            };
            let pos = from + offset + 4;
            if pos > HEADER {
                return Err(BAD);
            }
            let endpoint = &worker.endpoint;
            let head = lan::parse(&self.request[..pos], endpoint).ok_or(BAD)?;
            let path = endpoint.relative(head.path).ok_or("410 Gone")?;
            if head.method == "POST" && head.json {
                self.path = path.to_owned();
                if path.starts_with("input/") {
                    self.deadline = self.deadline - TIMEOUT + wire::POINTER_TIMEOUT;
                    if Instant::now() >= self.deadline {
                        return Err("408 Request Timeout");
                    }
                }
            }
            if head.range.is_some() {
                return Err(BAD);
            }
            if head.method == "GET" && head.len == 0 && self.request.len() == pos {
                let page = match path {
                    "" => Reply::new(
                        "200 OK",
                        "text/html; charset=utf-8",
                        endpoint.index(include_str!("../web/index.html")).as_bytes(),
                    ),
                    "style.css" => Reply::new(
                        "200 OK",
                        "text/css; charset=utf-8",
                        include_bytes!("../web/style.css"),
                    ),
                    "app.js" => Reply::new(
                        "200 OK",
                        "text/javascript; charset=utf-8",
                        include_bytes!("../web/app.js"),
                    ),
                    _ => return Err("404 Not Found"),
                };
                return Ok(Some(page));
            }
            if head.method != "POST" || !head.json || head.len == 0 {
                return Err(BAD);
            }
            if head.len > BODY {
                return Err("413 Content Too Large");
            }
            self.body = Some((pos, pos + head.len as usize));
        }
        let (start, end) = self.body.unwrap();
        match self.request.len().cmp(&end) {
            std::cmp::Ordering::Less => Ok(None),
            std::cmp::Ordering::Greater => Err(BAD),
            std::cmp::Ordering::Equal => worker.post(&self.path, &self.request[start..]).map(Some),
        }
    }

    // One bounded read per ready socket per turn. A pending text receipt
    // never blocks release, new pings, or a network change.
    fn step(&mut self, worker: &mut Worker, events: libc::c_short) -> bool {
        if let Some(Reply::Pending(_)) = self.reply {
            let Some(Reply::Pending(batch)) = self.reply.take() else {
                unreachable!()
            };
            if events != 0 {
                batch.abandon(worker);
                return false;
            }
            self.reply = Some(batch.advance(worker));
            self.deadline = Instant::now() + TIMEOUT;
        } else if Instant::now() >= self.deadline {
            worker.bad_input(&self.path);
            return false;
        } else if events == 0 {
            return true;
        } else if self.reply.is_none() {
            let mut buf = [0; 4096];
            let count = match self.socket.read(&mut buf) {
                Ok(0) => {
                    worker.bad_input(&self.path);
                    return false;
                }
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return true,
                Err(_) => {
                    worker.bad_input(&self.path);
                    return false;
                }
            };
            let previous = self.request.len();
            if previous == 0 {
                // Measure from the first byte, not from a speculative TCP open.
                self.deadline = Instant::now() + TIMEOUT;
            }
            self.request.extend_from_slice(&buf[..count]);
            self.reply = match self.parse(worker, previous) {
                Ok(None) => return true,
                Ok(reply) => reply,
                Err(code) => {
                    worker.bad_input(&self.path);
                    Some(Reply::empty(code))
                }
            };
            self.request.fill(0);
            self.request.clear();
            self.deadline = Instant::now() + TIMEOUT;
        }
        let Some(Reply::Write(bytes, pos)) = &mut self.reply else {
            return true;
        };
        match self.socket.write(&bytes[*pos..]) {
            Ok(n) if n != 0 => {
                *pos += n;
                *pos < bytes.len()
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => true,
            _ => {
                worker.bad_input(&self.path);
                false
            }
        }
    }
}

fn pollfd(fd: impl AsRawFd, events: libc::c_short) -> libc::pollfd {
    libc::pollfd {
        fd: fd.as_raw_fd(),
        events,
        revents: 0,
    }
}

impl Worker {
    pub(super) fn run(&mut self) -> io::Result<()> {
        let mut peers = Vec::with_capacity(SOCKETS);
        let result = self.serve(&mut peers);
        // Revoke before closing any sockets, including on watch or poll failure.
        self.shared.close();
        result
    }

    fn serve(&mut self, peers: &mut Vec<Peer>) -> io::Result<()> {
        let mut fds = Vec::with_capacity(SOCKETS + 2);
        while self.shared.open.load(Ordering::Acquire) {
            self.expire(Instant::now());
            fds.clear();
            fds.push(pollfd(self.shared.listener.as_raw_fd(), libc::POLLIN));
            fds.push(pollfd(self.watch.as_fd(), libc::POLLIN));
            let mut deadline = self.deadline();
            for peer in peers.iter() {
                fds.push(pollfd(peer.socket.as_raw_fd(), peer.event()));
                // Engine receipts are std channels without a pollable fd.
                // Poll only for a pending receipt, less often for long text.
                let end = match &peer.reply {
                    Some(Reply::Pending(batch)) => batch.next_check(),
                    _ => peer.deadline,
                };
                deadline = Some(deadline.map_or(end, |t| t.min(end)));
            }
            if !self.watch.valid() {
                break;
            }
            let ms = deadline.map_or(-1, |d| {
                d.saturating_duration_since(Instant::now())
                    .as_nanos()
                    .div_ceil(1_000_000) as i32
            });
            // SAFETY: the descriptors refer to live sockets and the monitor.
            // The vector is writable and is not mutated for the entire call.
            if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, ms) } < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            if !self.shared.open.load(Ordering::Acquire)
                || fds[1].revents != 0
                || !self.watch.valid()
            {
                break;
            }
            for i in (0..peers.len()).rev() {
                self.expire(Instant::now());
                let events = fds[i + 2].revents;
                if events == 0
                    && !matches!(peers[i].reply, Some(Reply::Pending(_)))
                    && Instant::now() < peers[i].deadline
                {
                    continue;
                }
                if !self.watch.valid() || !self.shared.open.load(Ordering::Acquire) {
                    return Ok(());
                }
                if !peers[i].step(self, events) {
                    peers.swap_remove(i);
                }
            }
            if fds[0].revents != 0 {
                match self.shared.listener.accept() {
                    Ok((socket, _)) => {
                        if socket.set_nonblocking(true).is_err() {
                            continue;
                        }
                        if peers.len() == SOCKETS {
                            // Make room for a cancellation even if every other
                            // client stalled mid-header. Never evict a receipt.
                            let Some(i) = (0..peers.len())
                                .filter(|&i| !matches!(peers[i].reply, Some(Reply::Pending(_))))
                                .min_by_key(|&i| peers[i].deadline)
                            else {
                                continue;
                            };
                            let dropped = peers.swap_remove(i);
                            self.bad_input(&dropped.path);
                        }
                        peers.push(Peer::new(socket));
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock
                                | io::ErrorKind::ConnectionAborted
                                | io::ErrorKind::Interrupted
                        ) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(())
    }
}
