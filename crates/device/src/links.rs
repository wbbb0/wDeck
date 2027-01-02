//! Local IPv4 endpoints are independent of the outbound route and proxy.
//! Enumerate and start/stop observers on workers. Never move a live observer
//! to a replacement address, even if its interface name was reused.

use crate::{command, DeviceError, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fmt,
    io::{BufRead, BufReader, Write},
    net::Ipv4Addr,
    os::fd::{AsFd, AsRawFd, BorrowedFd},
    process::{Child, ChildStdout, Command, Stdio},
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

const ADAPTER: &str = concat!(
    "__name__ = 'wdeck_links'\n",
    include_str!("platform.py"),
    "\n",
    include_str!("links/netlink.py"),
    "\n",
    include_str!("links/lan.py"),
    "\n",
    include_str!("links/hotspot.py"),
    "\nmain()\n",
);

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct Link {
    pub interface: String,
    pub index: u32,
    pub address: Ipv4Addr,
    pub wireless: bool,
    generation: String,
    device: String,
}

impl Link {
    pub fn label(&self) -> String {
        format!("{} · {}", self.interface, self.address)
    }
}

fn adapter() -> Command {
    let mut cmd = command::command("python3", &["-I", "-B", "-c", ADAPTER]);
    cmd.env_remove("WDECK_DEVICE_ALLY")
        .env_remove("WDECK_DEVICE_ALLY_HELPER");
    cmd
}

fn reply<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    let mut value: Value = serde_json::from_slice(bytes).map_err(|_| DeviceError::Unavailable)?;
    if let Some(error) = value["error"].as_str() {
        return Err(DeviceError::from_backend(error));
    }
    serde_json::from_value(value.get_mut("ok").ok_or(DeviceError::Unavailable)?.take())
        .map_err(|_| DeviceError::Unavailable)
}

fn query<T: DeserializeOwned>(request: Value) -> Result<T> {
    reply(&command::run_command(
        adapter(),
        Some(request),
        Duration::from_secs(8),
    )?)
}

pub fn list() -> Result<Vec<Link>> {
    query(json!({"op": "list"}))
}

/// The child publishes one ready record, then stays silent until revocation.
/// A closed pipe, a child fault or any further data permanently revokes it.
pub struct Watch {
    child: Child,
    output: BufReader<ChildStdout>,
    revoked: bool,
}

impl AsFd for Watch {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.output.get_ref().as_fd()
    }
}

impl Watch {
    pub fn start(link: &Link) -> Result<Self> {
        let (watch, ()): (_, ()) = Self::launch(
            json!({"op": "watch", "link": link}),
            Duration::from_secs(8),
            || true,
        )?;
        Ok(watch)
    }

    /// Input follows a single active, unlocked local login. Do not attach
    /// this lease to a file share or the independent hotspot activation.
    pub fn start_input(link: &Link, session: &str) -> Result<Self> {
        if session.is_empty() || std::env::var("WDECK_SESSION_ID").as_deref() != Ok(session) {
            return Err(DeviceError::Inactive);
        }
        let (watch, ()): (_, ()) = Self::launch(
            json!({"op": "watch_input", "link": link, "session": session}),
            Duration::from_secs(8),
            || true,
        )?;
        Ok(watch)
    }

    pub fn valid(&mut self) -> bool {
        // A duplicate writer can outlive the observer and delay POLLHUP.
        if !self.revoked {
            self.revoked =
                !matches!(self.ready(0), Ok(false)) || !matches!(self.child.try_wait(), Ok(None));
        }
        !self.revoked
    }

    fn launch<T: DeserializeOwned>(
        request: Value,
        timeout: Duration,
        live: impl Fn() -> bool,
    ) -> Result<(Self, T)> {
        if !live() {
            return Err(DeviceError::Cancelled);
        }
        let mut cmd = if request["op"] == "watch_input" {
            command::platform_command(ADAPTER)
        } else {
            adapter()
        };
        let mut child = cmd
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|_| DeviceError::Unavailable)?;
        let output = child.stdout.take().expect("piped child stdout");
        let mut watch = Self {
            child,
            output: BufReader::new(output),
            revoked: false,
        };
        let input = watch.child.stdin.as_mut().ok_or(DeviceError::Unavailable)?;
        writeln!(input, "{request}").map_err(|_| DeviceError::Unavailable)?;
        let result = watch.receive(timeout, live)?;
        if !watch.valid() {
            return Err(DeviceError::Changed);
        }
        Ok((watch, result))
    }

    fn ready(&self, ms: i32) -> std::io::Result<bool> {
        if !self.output.buffer().is_empty() {
            return Ok(true);
        }
        let mut fd = libc::pollfd {
            fd: self.output.get_ref().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: fd is writable and the child pipe stays open for this call.
        match unsafe { libc::poll(&mut fd, 1, ms) } {
            -1 => Err(std::io::Error::last_os_error()),
            n => Ok(n > 0),
        }
    }

    fn receive<T: DeserializeOwned>(
        &mut self,
        timeout: Duration,
        live: impl Fn() -> bool,
    ) -> Result<T> {
        let end = Instant::now() + timeout;
        let mut line = Vec::new();
        while live() {
            let remaining = end.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(DeviceError::Timeout);
            }
            let ms = remaining.as_nanos().div_ceil(1_000_000).min(50) as i32;
            match self.ready(ms) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return Err(DeviceError::Unavailable),
            }
            let bytes = self
                .output
                .fill_buf()
                .map_err(|_| DeviceError::Unavailable)?;
            if bytes.is_empty() || line.len() + bytes.len() > 4096 {
                return Err(DeviceError::Changed);
            }
            let count = bytes.split_inclusive(|b| *b == b'\n').next().unwrap().len();
            line.extend_from_slice(&bytes[..count]);
            self.output.consume(count);
            if line.last() == Some(&b'\n') {
                let result = reply(&line);
                line.fill(0);
                return result;
            }
        }
        Err(DeviceError::Cancelled)
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.child.stdin.take();
        // Disconnecting the sole D-Bus client also withdraws any bound AP.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HotspotTarget {
    pub interface: String,
    pub connected: bool,
    device: String,
    generation: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum HotspotError {
    Radio,
    Unsupported,
    Upstream,
    Dhcp,
    Profile,
    #[serde(skip)]
    Device(DeviceError),
}

impl fmt::Display for HotspotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Radio => "请先打开 Wi-Fi",
            Self::Unsupported => "当前网卡或系统不支持临时热点",
            Self::Upstream => "存在其他活动网络、上行路由或 IP 转发，无法隔离热点",
            Self::Dhcp => "无法在此网卡上独占本地 DHCP 端口",
            Self::Profile => "当前 Wi-Fi 正在切换或无法安全恢复",
            Self::Device(error) => return error.fmt(f),
        })
    }
}

impl std::error::Error for HotspotError {}

/// Probe without changing the radio, routes, profiles or forwarding settings.
pub fn hotspots(session: &str) -> std::result::Result<Vec<HotspotTarget>, HotspotError> {
    #[derive(Deserialize)]
    struct Probe {
        targets: Vec<HotspotTarget>,
        reason: HotspotError,
    }
    if command::ally_platform() {
        return Err(HotspotError::Unsupported);
    }
    let probe: Probe =
        query(json!({"op": "hotspots", "session": session})).map_err(HotspotError::Device)?;
    if probe.targets.is_empty() {
        return Err(probe.reason);
    }
    Ok(probe.targets)
}

/// Keep on the owning worker. Credentials are transient and have no Debug
/// or serialization implementation. Stop explicitly on the wireless queue.
pub struct Hotspot {
    pub link: Link,
    pub ssid: String,
    pub password: String,
    watch: Watch,
    activation: Arc<()>,
}

impl Hotspot {
    pub fn start(target: &HotspotTarget, session: &str, live: impl Fn() -> bool) -> Result<Self> {
        #[derive(Deserialize)]
        struct Started {
            link: Link,
            ssid: String,
            password: String,
        }
        if command::ally_platform() {
            return Err(DeviceError::Unsupported);
        }
        let (watch, started): (_, Started) = Watch::launch(
            json!({"op": "start", "target": target, "session": session}),
            Duration::from_secs(35),
            live,
        )?;
        Ok(Self {
            link: started.link,
            ssid: started.ssid,
            password: started.password,
            watch,
            activation: Arc::new(()),
        })
    }

    /// Identifies this owned activation across worker transfers. A discarded
    /// response releases the last strong reference together with its bus.
    pub fn activation(&self) -> Weak<()> {
        Arc::downgrade(&self.activation)
    }

    pub fn valid(&mut self) -> bool {
        self.watch.valid()
    }

    /// Only a clean, explicit stop can request restoration. On loss of
    /// authority, cancellation or crash, drop only the client-bound AP.
    pub fn stop(self) -> Result<()> {
        self.stop_if(|| true)
    }

    pub fn stop_if(mut self, live: impl Fn() -> bool) -> Result<()> {
        if !live() {
            return Err(DeviceError::Cancelled);
        }
        if !self.valid() {
            return Err(DeviceError::Changed);
        }
        self.watch
            .child
            .stdin
            .as_mut()
            .ok_or(DeviceError::Changed)?
            .write_all(b"stop\n")
            .map_err(|_| DeviceError::Changed)?;
        self.watch.receive(Duration::from_secs(18), live)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watch(script: &str) -> Watch {
        let mut child = command::command("sh", &["-c", script])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        Watch {
            child,
            output,
            revoked: false,
        }
    }

    #[test]
    fn a_quiet_pipe_cannot_keep_a_dead_observer_alive() {
        use std::os::fd::OwnedFd;
        let (reader, writer) = std::io::pipe().unwrap();
        let mut child = command::command("sh", &["-c", "exit 0"])
            .stdout(writer.try_clone().unwrap())
            .spawn()
            .unwrap();
        assert!(child.wait().unwrap().success());
        let mut observer = Watch {
            child,
            output: BufReader::new(ChildStdout::from(OwnedFd::from(reader))),
            revoked: false,
        };
        assert!(observer.output.buffer().is_empty());
        assert!(!observer.ready(0).unwrap());
        assert!(
            !observer.valid(),
            "child exited, buffer empty, poll returned zero"
        );
        drop(writer);
        assert!(!observer.valid());
    }

    #[test]
    fn closed_stdout_revokes_even_while_the_observer_is_running() {
        let mut observer = watch("exec 1>&-; read -r unused");
        assert!(observer.ready(2000).unwrap());
        assert!(observer.child.try_wait().unwrap().is_none());
        assert!(!observer.valid());
        assert!(!observer.valid());
    }

    #[test]
    fn explicit_stop_still_consumes_the_final_reply() {
        let hotspot = Hotspot {
            link: Link {
                interface: "test".into(),
                index: 1,
                address: Ipv4Addr::LOCALHOST,
                wireless: true,
                generation: String::new(),
                device: String::new(),
            },
            ssid: String::new(),
            password: String::new(),
            watch: watch(r#"read -r op && [ "$op" = stop ] && printf '{"ok":null}\n'"#),
            activation: Arc::new(()),
        };
        let activation = hotspot.activation();
        hotspot.stop_if(|| true).unwrap();
        assert!(activation.upgrade().is_none());

        let mut exited = watch(r#"printf '{"ok":null}\n'"#);
        exited.child.wait().unwrap();
        exited
            .receive::<()>(Duration::from_secs(2), || true)
            .unwrap();
    }

    #[test]
    fn queued_invalidation_and_eof_permanently_revoke_the_watch() {
        let mut queued = watch(r#"printf '{"ok":null}\n{"error":"changed"}\n'; read -r unused"#);
        queued
            .receive::<()>(Duration::from_secs(2), || true)
            .unwrap();
        assert!(queued.ready(2000).unwrap());
        assert!(!queued.valid());
        assert_eq!(
            queued.receive::<()>(Duration::from_secs(2), || true),
            Err(DeviceError::Changed)
        );
        assert!(!queued.valid());

        let mut exited = watch("exit 0");
        exited.child.wait().unwrap();
        assert!(!exited.valid());
    }

    #[test]
    fn activation_wait_honors_cancellation_and_does_not_accept_partial_records() {
        let mut waiting = watch("read -r unused");
        assert_eq!(
            waiting.receive::<()>(Duration::from_secs(2), || false),
            Err(DeviceError::Cancelled)
        );
        let mut partial = watch(r#"printf '{"ok":null}'"#);
        assert_eq!(
            partial.receive::<()>(Duration::from_secs(2), || true),
            Err(DeviceError::Changed)
        );
    }
}
