//! Network binding and HTTP framing shared by the two opt-in LAN services.
use socket2::{Domain, Socket, Type};
use std::{
    ffi::CString,
    io::{self, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener},
};
use uuid::Uuid;

pub const FILES_PORT: u16 = 8080;
pub const INPUT_PORT: u16 = 8081;

pub fn bind(ip: Ipv4Addr, interface: Option<(&str, u32)>, port: u16) -> io::Result<TcpListener> {
    if ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let socket = Socket::new(Domain::IPV4, Type::STREAM, None)?;
    if let Some((name, index)) = interface {
        let name = CString::new(name).map_err(|_| io::ErrorKind::InvalidInput)?;
        if index == 0 || name.as_bytes().is_empty() || name.as_bytes().len() >= libc::IFNAMSIZ {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        socket.bind_device(Some(name.as_bytes()))?;
        // SAFETY: name is NUL terminated and valid for the duration of the call.
        if unsafe { libc::if_nametoindex(name.as_ptr()) } != index {
            return Err(io::ErrorKind::AddrNotAvailable.into());
        }
    } else if !ip.is_loopback() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    socket.set_reuse_address(true)?;
    socket.bind(&SocketAddr::from((ip, port)).into())?;
    socket.listen(32)?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

pub struct Endpoint {
    host: String,
    prefix: String,
    root: bool,
}

impl Endpoint {
    pub fn new(address: SocketAddr, root: bool) -> Self {
        Self {
            host: address.to_string(),
            prefix: format!("/{}/", Uuid::new_v4().simple()),
            root,
        }
    }
    pub fn url(&self) -> String {
        format!(
            "http://{}{}",
            self.host,
            if self.root { "/" } else { &self.prefix }
        )
    }
    pub fn index(&self, html: &str) -> String {
        html.replace("\"./", &format!("\"{}", self.prefix))
    }
    pub fn relative<'a>(&self, path: &'a str) -> Option<&'a str> {
        if self.root && path == "/" {
            return Some("");
        }
        path.strip_prefix(&self.prefix)
            .filter(|p| !self.root || !p.is_empty())
    }
}

pub fn headers(
    out: &mut dyn Write,
    status: &str,
    ty: &str,
    length: Option<u64>,
    extra: &str,
) -> io::Result<()> {
    write!(out,"HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: {ty}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nCross-Origin-Resource-Policy: same-origin\r\nContent-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' blob:; media-src 'self' blob:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'\r\n{extra}")?;
    if let Some(n) = length {
        write!(out, "Content-Length: {n}\r\n")?;
    }
    out.write_all(b"\r\n")
}

pub struct Message<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub range: Option<&'a str>,
    pub len: u64,
    pub json: bool,
}

pub fn parse<'a>(buf: &'a [u8], endpoint: &Endpoint) -> Option<Message<'a>> {
    let mut slots = [httparse::EMPTY_HEADER; 40];
    let mut head = httparse::Request::new(&mut slots);
    if head.parse(buf).ok()? != httparse::Status::Complete(buf.len()) || head.version != Some(1) {
        return None;
    }
    let field = |name: &str| -> Option<Option<&'a str>> {
        let mut it = head
            .headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case(name));
        let first = it
            .next()
            .map(|h| std::str::from_utf8(h.value))
            .transpose()
            .ok()?;
        it.next().is_none().then_some(first)
    };
    if field("Host")?? != endpoint.host
        || field("Transfer-Encoding")?.is_some()
        || field("Expect")?.is_some()
        || field("Origin")?.is_some_and(|v| v.strip_prefix("http://") != Some(&endpoint.host))
    {
        return None;
    }
    let method = head.method?;
    let path = head.path?;
    let range = field("Range")?;
    let len = match field("Content-Length")? {
        Some(v) if v.bytes().all(|c| c.is_ascii_digit()) => v.parse().ok()?,
        None if matches!(method, "GET" | "HEAD") => 0,
        _ => return None,
    };
    let json = field("Content-Type")?.is_some_and(|v| {
        v.split(';')
            .next()
            .is_some_and(|t| t.trim().eq_ignore_ascii_case("application/json"))
    });
    Some(Message {
        method,
        path,
        range,
        len,
        json,
    })
}
