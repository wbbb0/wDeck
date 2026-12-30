//! Read-only NetworkManager facts shared by settings and cold-start consumers.
//! Only worker threads and short-lived command-line helpers may call these functions.
use crate::{PolicyRoute, Route, Scope, Settings};
use serde::Deserialize;
use std::io;
mod local;
pub use local::{Candidate, Local};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Saved,
    Temporary,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Network {
    pub kind: Kind,
    pub uuid: String,
    pub name: String,
    #[serde(rename = "type")]
    pub medium: String,
    pub bus: String,
    pub owner: String,
    pub active: String,
    pub path: String,
    pub binding: Box<str>,
    #[serde(default)]
    pub local: Option<Box<Local>>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", content = "network", rename_all = "snake_case")]
pub enum Primary {
    Offline,
    Unknown,
    Known(Network),
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Snapshot {
    pub primary: Primary,
    pub active: Vec<Network>,
    pub active_paths: Option<Vec<String>>,
    pub profile: Option<Network>,
    pub bus: String,
    pub owner: String,
}

pub fn read(uuid: Option<&str>) -> io::Result<Snapshot> {
    if uuid.is_some_and(|id| uuid::Uuid::parse_str(id).is_err()) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    #[cfg(target_os = "linux")]
    {
        adapter::read(uuid, 5500)
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(io::ErrorKind::Unsupported.into())
    }
}

// The inherited desktop hook allows five seconds including process startup.
pub(crate) fn for_login() -> io::Result<Snapshot> {
    #[cfg(target_os = "linux")]
    {
        adapter::read(None, 3500)
    }
    #[cfg(not(target_os = "linux"))]
    {
        read(None)
    }
}

pub fn launch_policy(scope: Scope) -> io::Result<PolicyRoute> {
    resolve(scope, Settings::resolve_launch)
}

fn resolve(
    scope: Scope,
    policy: fn(&Settings, Scope, &Primary) -> io::Result<PolicyRoute>,
) -> io::Result<PolicyRoute> {
    let settings = Settings::load()?;
    if !settings.needs_network(scope) {
        return policy(&settings, scope, &Primary::Unknown);
    }
    let snapshot = read(None)?;
    // An edit during the bus round-trip must not silently resurrect a deleted proxy.
    policy(&Settings::load()?, scope, &snapshot.primary)
}

pub fn route(scope: Scope) -> io::Result<Route> {
    match resolve(scope, Settings::resolve)? {
        PolicyRoute::Apply(route) => Ok(route),
        PolicyRoute::Inherit => Err(io::ErrorKind::InvalidInput.into()),
    }
}

#[cfg(target_os = "linux")]
type Follow = Option<(String, u32, Option<std::net::Ipv4Addr>)>;

#[cfg(target_os = "linux")]
pub struct Watch {
    wake: std::os::unix::net::UnixStream,
    follow: std::sync::Arc<std::sync::Mutex<Follow>>,
}

#[cfg(target_os = "linux")]
impl Watch {
    /// Update the passive neighbor filter only after the session accepts
    /// the route observation. A full pipe already carries a wakeup.
    pub fn follow(&self, target: Option<(&str, u32, Option<std::net::Ipv4Addr>)>) {
        use std::io::Write;
        let next = target.map(|(mac, index, ip)| (mac.to_owned(), index, ip));
        let mut state = self.follow.lock().unwrap();
        if *state != next {
            *state = next;
            let _ = (&self.wake).write(&[1]);
        }
    }
}

/// Dropping the returned watch interrupts both the subscription and the
/// reconnect delay. The observer owns and reaps its single helper process.
#[cfg(target_os = "linux")]
pub fn watch(mut changed: impl FnMut() + Send + 'static) -> io::Result<Watch> {
    use std::{io::Read, os::unix::net::UnixStream, time::Duration};
    let (owner, mut stop) = UnixStream::pair()?;
    owner.set_nonblocking(true)?;
    let watch = Watch {
        wake: owner,
        follow: Default::default(),
    };
    let follow = watch.follow.clone();
    std::thread::Builder::new()
        .name("network-events".into())
        .spawn(move || {
            let mut pause = 1;
            let mut connected = false;
            loop {
                let result = adapter::events(&mut stop, &follow, &mut || {
                    connected = true;
                    changed();
                });
                if result.is_ok() {
                    break;
                }
                if connected {
                    changed();
                    connected = false;
                }
                if stop
                    .set_read_timeout(Some(Duration::from_secs(pause)))
                    .is_err()
                {
                    break;
                }
                match stop.read(&mut [0]) {
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        ) => {}
                    Ok(n) if n > 0 => {}
                    _ => break,
                }
                pause = (pause * 2).min(60);
            }
        })?;
    Ok(watch)
}

#[cfg(target_os = "linux")]
mod adapter {
    use super::*;
    use std::{
        io::{Read, Write},
        os::fd::AsRawFd,
        process::{Child, Command, Stdio},
        time::{Duration, Instant},
    };

    const SCRIPT: &str = concat!(
        "__name__ = 'proxy_network'\n",
        include_str!("../../device/src/platform.py"),
        "\n",
        include_str!("../../device/src/links/netlink.py"),
        "\n",
        include_str!("network/local.py"),
        "\nmain()\n",
    );
    const MAX_REPLY: usize = 512 * 1024;

    pub(super) struct Process(pub Child);
    impl Drop for Process {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    pub(super) fn spawn(request: serde_json::Value) -> io::Result<Process> {
        let child = Command::new("/usr/bin/python3")
            .args(["-IB", "-c", SCRIPT])
            .env_clear()
            .env("PATH", "/usr/bin:/usr/sbin")
            .env("LC_ALL", "C.UTF-8")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut child = Process(child);
        writeln!(child.0.stdin.as_mut().unwrap(), "{request}")?;
        Ok(child)
    }

    pub(super) fn events(
        stop: &mut std::os::unix::net::UnixStream,
        follow: &std::sync::Mutex<Follow>,
        changed: &mut impl FnMut(),
    ) -> io::Result<()> {
        let initial = follow.lock().unwrap().clone();
        let mut child = spawn(serde_json::json!({"op":"network.watch","follow":initial}))?;
        let input = child.0.stdin.as_mut().unwrap();
        // SAFETY: input is the private control pipe, exclusively owned by this worker.
        if unsafe { libc::fcntl(input.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
            return Err(io::Error::last_os_error());
        }
        let mut stdout = child.0.stdout.take().unwrap();
        let mut fds = [stop.as_raw_fd(), stdout.as_raw_fd()].map(|fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        });
        let mut pending = Vec::new();
        let mut buffer = [0; 1024];
        let mut wait = 6000;
        let mut dirty = false;
        loop {
            // Wait for the startup record before writing past the helper's
            // buffered request reader. Later updates use an unbuffered fd.
            if dirty && wait == -1 {
                let target = follow.lock().unwrap().clone();
                let mut line = serde_json::to_vec(&target)?;
                line.push(b'\n');
                input.write_all(&line)?;
                dirty = false;
            }
            // SAFETY: the two owned descriptors remain open until this function returns.
            let count = unsafe { libc::poll(fds.as_mut_ptr(), 2, wait) };
            if count < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if fds[0].revents != 0 {
                if stop.read(&mut buffer)? == 0 {
                    return Ok(());
                }
                dirty = true;
                continue;
            }
            if count == 0 {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let n = stdout.read(&mut buffer)?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            for byte in &buffer[..n] {
                if pending.len() > 256 {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                if *byte == b'\n' {
                    let msg: serde_json::Value = serde_json::from_slice(&pending)?;
                    if msg["event"] != "network_changed" {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    pending.clear();
                    wait = -1;
                    changed();
                } else {
                    pending.push(*byte)
                }
            }
        }
    }

    pub(super) fn read(uuid: Option<&str>, budget_ms: u64) -> io::Result<Snapshot> {
        let mut request = serde_json::json!({"op":"network.read"});
        if let Some(uuid) = uuid {
            request["uuid"] = uuid.into();
        }
        let mut child = spawn(request)?;
        drop(child.0.stdin.take());
        let mut output = child.0.stdout.take().unwrap();
        let end = Instant::now() + Duration::from_millis(budget_ms);
        let mut response = Vec::new();
        let mut buffer = [0; 8192];
        let mut fd = libc::pollfd {
            fd: output.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            let timeout = end.saturating_duration_since(Instant::now()).as_millis() as i32;
            if timeout == 0 {
                return Err(io::ErrorKind::TimedOut.into());
            }
            // SAFETY: the single pollfd and the owned pipe remain live across poll.
            let n = unsafe { libc::poll(&mut fd, 1, timeout) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if n == 0 {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let count = output.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            if response.len() + count > MAX_REPLY {
                return Err(io::ErrorKind::InvalidData.into());
            }
            response.extend_from_slice(&buffer[..count]);
        }
        #[derive(Deserialize)]
        struct Response {
            ok: Option<Snapshot>,
        }
        let result: Response = serde_json::from_slice(&response)?;
        result
            .ok
            .ok_or_else(|| io::Error::other("无法确认网络身份"))
    }
}
