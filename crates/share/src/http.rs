use super::lan::{self, headers, parse, Endpoint};
use super::*;
use std::{
    collections::HashMap,
    io::{self, BufRead, BufReader, SeekFrom},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    thread,
    time::{Duration, Instant},
};

#[cfg(test)]
mod tests;

const MAX_CLIENTS: usize = 16;
const HEADER: usize = 8192;
const JSON: u64 = 512 * 1024;
const TIMEOUT: Duration = Duration::from_secs(15);

pub struct Server {
    live: Arc<Live>,
    pub address: SocketAddr,
    url: String,
}
struct Live {
    open: AtomicBool,
    clients: Mutex<HashMap<u64, TcpStream>>,
    service: Arc<dyn Service>,
    listener: TcpListener,
}
struct Connected(Arc<Live>, u64);
impl Drop for Connected {
    fn drop(&mut self) {
        self.0.clients.lock().unwrap().remove(&self.1);
    }
}
impl Live {
    fn open(&self) -> bool {
        self.open.load(Ordering::Acquire)
    }
    fn close(&self) {
        if self.open.swap(false, Ordering::AcqRel) {
            self.service.revoke();
            // On Linux shutdown stops accepting synchronously and wakes poll.
            // A bookmark may immediately reopen on this same port.
            let _ = socket2::SockRef::from(&self.listener).shutdown(Shutdown::Both);
            for stream in self.clients.lock().unwrap().values() {
                let _ = stream.shutdown(Shutdown::Both);
            }
        }
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.close()
    }
}

impl Server {
    pub fn url(&self) -> &str {
        &self.url
    }
    pub fn close(&self) {
        self.live.close()
    }
    pub fn running(&self) -> bool {
        self.live.open()
    }
    pub fn clients(&self) -> usize {
        self.live.clients.lock().unwrap().len()
    }

    pub(super) fn listen(
        ip: Ipv4Addr,
        interface: Option<(&str, u32)>,
        service: Arc<dyn Service>,
        port: Option<u16>,
    ) -> io::Result<Self> {
        let listener = lan::bind(ip, interface, port.unwrap_or(0))?;
        let address = listener.local_addr()?;
        let endpoint = Arc::new(Endpoint::new(address, port.is_some()));
        let url = endpoint.url();
        let live = Arc::new(Live {
            open: true.into(),
            clients: Mutex::default(),
            service,
            listener,
        });
        let owner = live.clone();
        thread::Builder::new()
            .name("share-listen".into())
            .spawn(move || {
                accept(&owner, endpoint);
                owner.close();
            })?;
        Ok(Server { live, address, url })
    }
}

fn accept(live: &Arc<Live>, endpoint: Arc<Endpoint>) {
    use std::os::fd::AsRawFd;
    let mut poll = libc::pollfd {
        fd: live.listener.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let mut serial = 0u64;
    while live.open() {
        // SAFETY: the listener stays open until the listener thread exits.
        let ready = unsafe { libc::poll(&mut poll, 1, -1) };
        if ready == 0
            || (ready < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted)
        {
            continue;
        }
        if ready < 0 || !live.open() || poll.revents & libc::POLLIN == 0 {
            break;
        }
        let (mut stream, _) = match live.listener.accept() {
            Ok(pair) => pair,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::Interrupted
                        | io::ErrorKind::ConnectionAborted
                ) =>
            {
                continue
            }
            Err(_) => break,
        };
        let Ok(handle) = stream.try_clone() else {
            continue;
        };
        {
            let mut clients = live.clients.lock().unwrap();
            if !live.open() {
                break;
            }
            if clients.len() >= MAX_CLIENTS {
                continue;
            }
            serial = serial.wrapping_add(1);
            clients.insert(serial, handle);
        }
        let connection = Connected(live.clone(), serial);
        let target = endpoint.clone();
        let _ = thread::Builder::new()
            .name("share-request".into())
            .spawn(move || {
                let owner = &connection.0;
                if stream.set_nonblocking(false).is_ok()
                    && stream.set_read_timeout(Some(TIMEOUT)).is_ok()
                    && stream.set_write_timeout(Some(TIMEOUT)).is_ok()
                    && owner.open()
                {
                    let _ = handle_one(&mut stream, &target, owner);
                }
                drop(connection);
            });
    }
}

fn failure_status(error: &Failure) -> &'static str {
    use Failure::*;
    match error {
        Invalid => "400 Bad Request",
        Expired => "404 Not Found",
        Busy => "429 Too Many Requests",
        Conflict(_) => "409 Conflict",
        Storage => "507 Insufficient Storage",
        UploadFailed { cause, .. } => failure_status(cause),
    }
}

fn respond(out: &mut dyn Write, result: Result<Value>) -> io::Result<()> {
    let (status, value) = match result {
        Ok(value) => ("200 OK", value),
        Err(e) => {
            let status = failure_status(&e);
            let mut value = serde_json::json!({"error":e.message()});
            if let Failure::UploadFailed { receipt, .. } = e {
                value["receipt"] = receipt;
            }
            (status, value)
        }
    };
    let bytes = serde_json::to_vec(&value)?;
    headers(
        out,
        status,
        "application/json; charset=utf-8",
        Some(bytes.len() as u64),
        "",
    )?;
    out.write_all(&bytes)
}

fn handle_one(socket: &mut TcpStream, endpoint: &Endpoint, live: &Live) -> io::Result<()> {
    let mut reader = BufReader::new(socket.try_clone()?);
    let mut buf = Vec::new();
    let started = Instant::now();
    while !buf.ends_with(b"\r\n\r\n") {
        if buf.len() >= HEADER || started.elapsed() > TIMEOUT {
            return Ok(());
        }
        let cap = (HEADER - buf.len()) as u64;
        if reader.by_ref().take(cap).read_until(b'\n', &mut buf)? == 0 {
            return Ok(());
        }
    }
    let Some(mut req) = parse(&buf, endpoint) else {
        return respond(socket, Err(Failure::Expired));
    };
    if !live.open() {
        return Ok(());
    }
    let Some(path) = endpoint.relative(req.path) else {
        return headers(socket, "410 Gone", "text/plain", Some(0), "");
    };
    req.path = path;
    let service = &live.service;
    let head = req.method == "HEAD";
    if matches!(req.method, "GET" | "HEAD") && req.len == 0 {
        let html;
        let asset = match req.path {
            "" => {
                html = endpoint.index(include_str!("../web/index.html"));
                Some(("text/html; charset=utf-8", html.as_str()))
            }
            "app.js" => Some((
                "text/javascript; charset=utf-8",
                include_str!("../web/app.js"),
            )),
            "style.css" => Some(("text/css; charset=utf-8", include_str!("../web/style.css"))),
            _ => None,
        };
        if let Some((ty, body)) = asset {
            headers(socket, "200 OK", ty, Some(body.len() as u64), "")?;
            if !head {
                socket.write_all(body.as_bytes())?
            }
            return Ok(());
        }
        if let Some((key, id)) = object(req.path) {
            let kind = match key {
                "file" => Resource::File,
                "thumb" => Resource::Thumb,
                "preview" => Resource::Preview,
                "zip" if !head && req.range.is_none() => {
                    let archive = match service.archive(id) {
                        Ok(a) => a,
                        Err(e) => return respond(socket, Err(e)),
                    };
                    headers(socket,"200 OK","application/zip",None,"Content-Disposition: attachment; filename=\"wDeck.zip\"\r\nTransfer-Encoding: chunked\r\n")?;
                    let mut sink = Chunked(io::BufWriter::with_capacity(128 * 1024, socket));
                    archive.write(&mut sink)?;
                    sink.0.write_all(b"0\r\n\r\n")?;
                    return sink.flush();
                }
                _ => return respond(socket, Err(Failure::Expired)),
            };
            let inline = !matches!(kind, Resource::File);
            return match service.download(kind, id) {
                Ok(file) => send_file(socket, file, head, inline, req.range),
                Err(e) => respond(socket, Err(e)),
            };
        }
    }
    let mut body = reader.take(req.len);
    let result = match (req.method, req.path) {
        ("POST", "api") if req.json && req.len <= JSON => {
            let mut data = Vec::with_capacity(req.len as usize);
            body.read_to_end(&mut data)?;
            if body.limit() != 0 || !live.open() {
                return Ok(());
            }
            serde_json::from_slice(&data)
                .map_err(|_| Failure::Invalid)
                .and_then(|r| service.request(r))
        }
        ("PUT", path) if matches!(object(path), Some(("put", _))) => {
            service.upload(&path[4..], req.len, &mut body)
        }
        _ => Err(Failure::Invalid),
    };
    respond(socket, result)
}

fn object(path: &str) -> Option<(&str, &str)> {
    let (key, id) = path.split_once('/')?;
    (!id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')))
    .then_some((key, id))
}

struct Chunked<W>(W);
impl<W: Write> Write for Chunked<W> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        if b.is_empty() {
            return Ok(0);
        }
        write!(self.0, "{:x}\r\n", b.len())?;
        self.0.write_all(b)?;
        self.0.write_all(b"\r\n")?;
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

fn byte_range(header: &str, len: u64) -> Option<(u64, u64)> {
    let (left, right) = header.strip_prefix("bytes=")?.split_once('-')?;
    let number = |s: &str| {
        s.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| s.parse::<u64>().ok())
            .flatten()
    };
    let last = len.checked_sub(1)?;
    if left.is_empty() {
        let count = number(right)?.min(len);
        return (count > 0).then_some((len - count, last));
    }
    let first = number(left)?;
    let end = if right.is_empty() {
        last
    } else {
        number(right)?.min(last)
    };
    (first <= end).then_some((first, end))
}
fn send_file(
    socket: &mut TcpStream,
    mut file: Download,
    head: bool,
    inline: bool,
    range: Option<&str>,
) -> io::Result<()> {
    use std::fmt::Write as _;
    let len = file.len;
    let mut extra = String::from("Accept-Ranges: bytes\r\n");
    let (status, offset, count) = if let Some(value) = range {
        let Some((first, end)) = byte_range(value, len) else {
            return headers(
                socket,
                "416 Range Not Satisfiable",
                "text/plain",
                Some(0),
                &format!("Content-Range: bytes */{len}\r\n"),
            );
        };
        let _ = write!(extra, "Content-Range: bytes {first}-{end}/{len}\r\n");
        ("206 Partial Content", first, end - first + 1)
    } else {
        ("200 OK", 0, len)
    };
    let ty = match (inline, file.content) {
        (true, Some(MediaType::Jpeg)) => "image/jpeg",
        (true, Some(MediaType::Png)) => "image/png",
        (true, Some(MediaType::Mp4)) => "video/mp4",
        (true, None) => return respond(socket, Err(Failure::Expired)),
        _ => {
            extra.push_str("Content-Disposition: attachment; filename*=UTF-8''");
            for byte in file.name.bytes() {
                let _ = write!(extra, "%{byte:02X}");
            }
            extra.push_str("\r\n");
            "application/octet-stream"
        }
    };
    file.reader.seek(SeekFrom::Start(offset))?;
    headers(socket, status, ty, Some(count), &extra)?;
    if !head && io::copy(&mut file.reader.take(count), socket)? != count {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}
