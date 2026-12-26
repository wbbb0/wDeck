//! A service advertisement is used only to pre-fill the manual connection form.
use super::*;
use std::{
    io::{self, Read},
    net::Ipv4Addr,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    process::{Command, Stdio},
};

const DISCOVERY: &str = concat!(include_str!("avahi.py"), "\n", include_str!("wsd.py"));
type Hosts = std::result::Result<Vec<DiscoveredHost>, NetworkError>;

pub(super) fn browse(stop: &dyn Fn() -> bool) -> Hosts {
    if stop() {
        return Err(NetworkError::Cancelled);
    }
    let mut child = Command::new("/usr/bin/python3")
        .args(["-I", "-B", "-c", DISCOVERY])
        .env_remove("DBUS_SYSTEM_BUS_ADDRESS")
        .env_remove("LD_PRELOAD")
        .env_remove("LD_AUDIT")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| NetworkError::Unavailable)?;
    let result = collect(&mut child, stop);
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

// Drain while the helper runs. Names and TXT summaries can exceed a pipe buffer.
const MAX_OUTPUT: usize = 48 * 1024;
fn collect(child: &mut std::process::Child, stop: &dyn Fn() -> bool) -> Hosts {
    let mut pipe = child.stdout.take().ok_or(NetworkError::Unavailable)?;
    // SAFETY: the child stdout descriptor stays open for the entire call.
    if unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
        return Err(NetworkError::Unavailable);
    }
    let mut bytes = Vec::new();
    let mut buf = [0; 4096];
    loop {
        if stop() {
            return Err(NetworkError::Cancelled);
        }
        match pipe.read(&mut buf) {
            Ok(0) => match child.try_wait() {
                Ok(Some(status)) if status.success() => return decode(&bytes),
                Ok(None) => (),
                _ => return Err(NetworkError::Unavailable),
            },
            Ok(n) => {
                if bytes.len() + n > MAX_OUTPUT {
                    return Err(NetworkError::Limit);
                }
                bytes.extend_from_slice(&buf[..n]);
                continue;
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(_) => return Err(NetworkError::Unavailable),
        }
        thread::sleep(Duration::from_millis(40));
    }
}

fn decode(bytes: &[u8]) -> Hosts {
    if bytes.len() > MAX_OUTPUT {
        return Err(NetworkError::Limit);
    }
    let rows: Vec<(Ipv4Addr, u16, String, String)> =
        serde_json::from_slice(bytes).map_err(|_| NetworkError::Unavailable)?;
    if rows.len() > 48 {
        return Err(NetworkError::Limit);
    }
    let mut seen = HashSet::new();
    let mut results = Vec::new();
    for (ip, port, name, details) in rows {
        if port == 0
            || ip.is_unspecified()
            || ip.is_loopback()
            || ip.is_multicast()
            || ip.is_broadcast()
            || name.chars().count() > 64
            || details.chars().count() > 96
            || name.chars().chain(details.chars()).any(char::is_control)
            || !seen.insert((ip, port))
        {
            continue;
        }
        results.push(DiscoveredHost {
            host: ip.to_string(),
            port,
            name,
            details,
            protocol: DiscoveryProtocol::Smb,
        });
    }
    results.sort_by_cached_key(|row| row.name.to_lowercase());
    Ok(results)
}

/// Listen only while a discovery result might still be on screen. Address and
/// route changes also catch Ethernet and switching between identically named APs.
pub(super) struct Watch {
    socket: Option<OwnedFd>,
    wifi: Option<String>,
}
impl Watch {
    pub fn new(wifi: Option<String>) -> Self {
        Self {
            socket: changes(),
            wifi,
        }
    }
    pub fn changed(&self, wifi: &Option<String>) -> bool {
        self.wifi != *wifi
            || self.socket.as_ref().is_some_and(|fd| {
                let mut poll = libc::pollfd {
                    fd: fd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: poll points to one live descriptor for the duration of this call.
                unsafe { libc::poll(&mut poll, 1, 0) > 0 }
            })
    }
}

fn changes() -> Option<OwnedFd> {
    // SAFETY: no references outlive the socket. The kernel assigns the port id,
    // the initialized sockaddr_nl has the exact length expected by bind().
    unsafe {
        let raw = libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            libc::NETLINK_ROUTE,
        );
        if raw < 0 {
            return None;
        }
        let fd = OwnedFd::from_raw_fd(raw);
        let mut addr: libc::sockaddr_nl = std::mem::zeroed();
        addr.nl_family = libc::AF_NETLINK as _;
        addr.nl_groups = (libc::RTMGRP_IPV4_IFADDR | libc::RTMGRP_IPV4_ROUTE) as _;
        let rc = libc::bind(
            raw,
            (&raw const addr).cast(),
            std::mem::size_of_val(&addr) as _,
        );
        (rc == 0).then_some(fd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn display_metadata_is_restricted_to_the_matching_smb_server() {
        let tests = r#"
key = (2, IPV4, "Studio", SERVICE, "local")
host, ip = "studio.LOCAL.", "192.0.2.1"
reply = [2, IPV4, "Studio", DEVICE_INFO, "local", host, IPV4, ip, 0,
         [b"model=MyNAS", b"secret=omitted"], 0]
extra = device_metadata(key, host, ip, reply)
assert describe(host, "Studio", extra + [b"OS=Linux"]) == ("studio", "Linux · MyNAS")
assert describe("", "NAS\u202e\nA", []) == ("NASA", "")
for i in (0, 1, 2, 3, 4, 5, 6, 7):
    other = reply.copy()
    other[i] = None
    assert not device_metadata(key, host, ip, other)

token, endpoint, path = uuid.uuid4().urn, uuid.uuid4().urn, "/" + str(uuid.uuid4())
body = (f'<d:ProbeMatches><d:ProbeMatch><a:EndpointReference><a:Address>{endpoint}</a:Address>'
        f'</a:EndpointReference><d:Types>p:Computer</d:Types><d:XAddrs>http://{ip}:5357{path}</d:XAddrs>'
        '</d:ProbeMatch></d:ProbeMatches>')
packet = envelope(DISCOVERY + "/ProbeMatches", "local", token, body).replace(b"MessageID", b"RelatesTo")
assert computer(packet, token, ip) == (endpoint, path)
assert computer(packet, token, "192.0.2.2") == (endpoint, None)
assert not computer(packet, "unrelated", ip)
assert not computer(packet.replace(b"Computer", b"Printer"), token, ip)
for bad in [b"<!DOCTYPE test>" + packet, b"<bad", packet + bytes(MAX_XML), b"\x00"]:
    assert not computer(bad, token, ip)
assert merge_services([(ip, 445, "A", "model"), (ip, 1445, "B", "")], {ip: "A", "192.0.2.2": "C"}) == [
    (ip, 445, "A", "model"), (ip, 1445, "B", ""), ("192.0.2.2", 445, "C", "")]
"#;
        assert!(Command::new("/usr/bin/python3")
            .args([
                "-I",
                "-B",
                "-c",
                &format!("__name__ = 'fixture'\n{DISCOVERY}\n{tests}")
            ])
            .status()
            .unwrap()
            .success());
    }

    #[test]
    fn only_concrete_unique_service_endpoints_survive() {
        let hosts = decode(
            br#"[["192.168.1.2",445,"Alpha","NAS"],["192.168.1.2",445,"Alpha","NAS"],
          ["192.168.1.2",1445,"Beta",""],["0.0.0.0",445,"Beta",""],["127.0.0.1",445,"Beta",""],
          ["10.0.0.3",0,"Beta",""],["10.0.0.5",445,"bad\nname",""]]"#,
        )
        .unwrap();
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[1].port, 1445);
        assert_eq!(hosts[0].name, "Alpha");
        assert!(decode(br#"[["a@b",445,"Alpha","NAS"]]"#).is_err());
        assert_eq!(decode(&[0; MAX_OUTPUT + 1]), Err(NetworkError::Limit));
        assert!(Watch::new(Some("wifi1".into())).changed(&Some("wifi2".into())));
        assert_eq!(browse(&|| true), Err(NetworkError::Cancelled));
    }
}
