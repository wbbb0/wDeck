//! A service advertisement is used only to pre-fill the manual connection form.
use super::*;
use std::{
    io::Read,
    net::Ipv4Addr,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    process::{Command, Stdio},
};

const AVAHI: &str = include_str!("avahi.py");
type Hosts = std::result::Result<Vec<DiscoveredHost>, NetworkError>;

pub(super) fn browse(stop: &dyn Fn() -> bool) -> Hosts {
    if stop() {
        return Err(NetworkError::Cancelled);
    }
    let mut child = Command::new("/usr/bin/python3")
        .args(["-I", "-B", "-c", AVAHI])
        .env_remove("DBUS_SYSTEM_BUS_ADDRESS")
        .env_remove("LD_PRELOAD")
        .env_remove("LD_AUDIT")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| NetworkError::Unavailable)?;
    loop {
        if stop() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(NetworkError::Cancelled);
        }
        match child.try_wait() {
            Ok(None) => thread::sleep(Duration::from_millis(40)),
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => return Err(NetworkError::Unavailable),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(NetworkError::Unavailable);
            }
        }
    }
    // The helper emits at most 48 IPv4/port/interface tuples, below PIPE_BUF.
    let mut bytes = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .take(4097)
        .read_to_end(&mut bytes)
        .map_err(|_| NetworkError::Unavailable)?;
    decode(&bytes)
}

fn decode(bytes: &[u8]) -> Hosts {
    if bytes.len() > 4096 {
        return Err(NetworkError::Limit);
    }
    let rows: Vec<(Ipv4Addr, u16, String)> =
        serde_json::from_slice(bytes).map_err(|_| NetworkError::Unavailable)?;
    let mut seen = HashSet::new();
    let mut results = Vec::new();
    for (ip, port, interface) in rows {
        if port == 0
            || ip.is_unspecified()
            || ip.is_loopback()
            || ip.is_multicast()
            || ip.is_broadcast()
            || interface.is_empty()
            || interface.len() >= libc::IFNAMSIZ
            || !interface
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
            || !seen.insert((ip, port, interface.clone()))
        {
            continue;
        }
        results.push(DiscoveredHost {
            host: ip.to_string(),
            port,
            interface,
            protocol: DiscoveryProtocol::Smb,
        });
    }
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
    fn only_concrete_unique_service_endpoints_survive() {
        let hosts = decode(
            br#"[["192.168.1.2",445,"wlan0"],["192.168.1.2",445,"wlan0"],
          ["192.168.1.2",1445,"eth0"],["0.0.0.0",445,"eth0"],["127.0.0.1",445,"lo"],
          ["10.0.0.3",0,"eth0"],["10.0.0.5",445,"bad\\nname"]]"#,
        )
        .unwrap();
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[1].port, 1445);
        assert_eq!(hosts[0].interface, "wlan0");
        assert!(decode(br#"[["a@b",445,"wlan0"]]"#).is_err());
        assert_eq!(decode(&[0; 4097]), Err(NetworkError::Limit));
        assert!(Watch::new(Some("wifi1".into())).changed(&Some("wifi2".into())));
        assert_eq!(browse(&|| true), Err(NetworkError::Cancelled));
    }
}
