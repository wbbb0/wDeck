//! Independent, versioned lease to the existing power helper. Only the
//! performance worker owns the socket. The session retains confirmed policy.
use crate::{linux::cpu::lease_socket, Profile};
use serde::{Deserialize, Serialize};
#[cfg(test)]
mod tests;
use std::{
    io::{self, Read, Write},
    os::fd::AsRawFd,
    os::unix::net::UnixStream,
    sync::mpsc::Sender,
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Boost {
    pub enabled: bool,
    pub strength: u8,
    #[serde(
        default = "default_duration",
        skip_serializing_if = "is_default_duration"
    )]
    pub duration_ms: u16,
}

fn default_duration() -> u16 {
    1000
}

fn is_default_duration(value: &u16) -> bool {
    *value == default_duration()
}

impl Default for Boost {
    fn default() -> Self {
        Self {
            enabled: true,
            strength: 50,
            duration_ms: default_duration(),
        }
    }
}

impl Boost {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Curve {
    pub points: [(u8, u8); 4],
    pub stop: bool,
    #[serde(default, skip_serializing_if = "Boost::is_default")]
    pub boost: Boost,
    pub h: u8,
    pub up: u8,
    pub down: u8,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Profiles<T> {
    pub eco: T,
    pub balanced: T,
    pub performance: T,
}

impl<T> std::ops::Index<Profile> for Profiles<T> {
    type Output = T;
    fn index(&self, p: Profile) -> &T {
        match p {
            Profile::Eco => &self.eco,
            Profile::Balanced => &self.balanced,
            Profile::Performance => &self.performance,
        }
    }
}
impl<T> std::ops::IndexMut<Profile> for Profiles<T> {
    fn index_mut(&mut self, p: Profile) -> &mut T {
        match p {
            Profile::Eco => &mut self.eco,
            Profile::Balanced => &mut self.balanced,
            Profile::Performance => &mut self.performance,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Capabilities {
    pub board: String,
    pub stop: bool,
    #[serde(default)]
    pub boost: bool,
    pub min_pwm: u8,
    pub quantum: u8,
    pub max_restart: u8,
    pub defaults: Profiles<Curve>,
    pub guards: Profiles<Vec<(u8, u8)>>,
}

impl Capabilities {
    fn valid(&self) -> bool {
        self.board == "ayn,odin3"
            && self.quantum == 8
            && self.min_pwm >= 40
            && self.max_restart == 51
            && Profile::ALL.iter().all(|&p| {
                let g = &self.guards[p];
                (2..=16).contains(&g.len())
                    && g[0].0 > 48
                    && g.last().is_some_and(|&(x, y)| x <= 100 && y == 255)
                    && g.windows(2).all(|w| w[0].0 < w[1].0 && w[0].1 <= w[1].1)
                    && self.allows(p, &self.defaults[p])
            })
    }

    pub fn minimum(&self) -> u8 {
        (u32::from(self.min_pwm) * 100).div_ceil(255) as u8
    }

    /// Round just once, after linear interpolation in raw PWM units.
    pub fn floor(&self, p: Profile, x: u8) -> u8 {
        let g = &self.guards[p];
        if x < g[0].0 {
            return self.minimum();
        }
        for w in g.windows(2) {
            let [(a, lo), (b, hi)] = [w[0], w[1]];
            if x <= b {
                let pwm = u32::from(lo) * u32::from(b - x) + u32::from(hi) * u32::from(x - a);
                return self
                    .minimum()
                    .max((pwm * 100).div_ceil(u32::from(b - a) * 255) as u8);
            }
        }
        100
    }

    pub fn allows(&self, p: Profile, c: &Curve) -> bool {
        let t = c.points[0].0;
        (30..=48).contains(&t)
            && c.h <= 5
            && t + c.h <= self.max_restart
            && (!c.stop || self.stop)
            && (self.boost || c.boost.is_default())
            && (20..=100).contains(&c.boost.strength)
            && c.boost.strength.is_multiple_of(5)
            && (200..=3000).contains(&c.boost.duration_ms)
            && c.boost.duration_ms.is_multiple_of(100)
            && c.up <= 2
            && c.down <= 2
            && self.guards[p].last().is_some_and(|g| c.points[3].0 <= g.0)
            && c.points
                .windows(2)
                .all(|w| w[1].0.saturating_sub(w[0].0) >= 3 && w[1].1 >= w[0].1)
            && c.points
                .iter()
                .all(|&(x, y)| (self.floor(p, x)..=100).contains(&y))
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    Automatic,
    Normal,
    Preview,
    Demand,
    Hot,
    Charging,
    Sleep,
    Sensor,
    Power,
    Fault,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Status {
    pub profile: Option<Profile>,
    pub accepted: Option<u64>,
    pub applied: Option<u64>,
    pub temp_mc: Option<i32>,
    pub pwm: Option<u8>,
    pub target: Option<u8>,
    pub preview: Option<Profile>,
    pub reason: Reason,
    pub epoch: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Action {
    Hello,
    Apply {
        rev: u64,
        profiles: Profiles<Curve>,
    },
    Preview {
        epoch: u64,
        rev: u64,
        profile: Profile,
        curve: Curve,
        step: u8,
        at_ms: u64,
    },
    Renew {
        epoch: u64,
    },
    Cancel,
    Status,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Request {
    pub ticket: u64,
    pub lease: u64,
    pub action: Action,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Reply {
    pub ticket: u64,
    pub state: Option<State>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct State {
    ok: bool,
    v: u8,
    seq: Option<u64>,
    pub lease: u64,
    pub caps: Option<Box<Capabilities>>,
    pub status: Status,
}

/// Same clock as the helper, including time spent suspended.
pub fn now_ms() -> Option<u64> {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    (unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut t) } == 0)
        .then(|| t.tv_sec as u64 * 1000 + t.tv_nsec as u64 / 1_000_000)
}

fn round_trip<'a>(
    stream: &mut UnixStream,
    body: &serde_json::Value,
    deadline: Instant,
    bytes: &'a mut [u8; 4096],
) -> io::Result<&'a [u8]> {
    let mut out = serde_json::to_vec(body)?;
    out.push(b'\n');
    stream.set_write_timeout(Some(deadline.saturating_duration_since(Instant::now())))?;
    stream.write_all(&out)?;
    let mut n = 0;
    loop {
        let timeout = deadline.saturating_duration_since(Instant::now());
        if timeout.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        stream.set_read_timeout(Some(timeout))?;
        let read = stream.read(&mut bytes[n..])?;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        n += read;
        if bytes[n - read..n].contains(&b'\n') {
            break;
        }
    }
    if bytes[n - 1] != b'\n' {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(&bytes[..n])
}

fn exchange(stream: &mut UnixStream, request: Request) -> io::Result<State> {
    let hello = request.action == Action::Hello;
    let mut body = serde_json::to_value(request.action)?;
    body["v"] = 1.into();
    if hello {
        body["boost"] = true.into();
    } else {
        body["lease"] = request.lease.into();
        body["seq"] = request.ticket.into();
    }
    let deadline = Instant::now() + Duration::from_millis(500);
    let mut buffer = [0; 4096];
    let mut bytes = round_trip(stream, &body, deadline, &mut buffer)?;
    // Original v1 keeps the connection in the handshake state when it
    // rejects an unknown hello field. Never retry commands or lost replies.
    if hello
        && serde_json::from_slice::<serde_json::Value>(bytes)?
            == serde_json::json!({"ok":false,"error":"invalid"})
    {
        bytes = round_trip(
            stream,
            &serde_json::json!({"op":"hello","v":1}),
            deadline,
            &mut buffer,
        )?;
    }
    let state: State = serde_json::from_slice(bytes)?;
    let s = &state.status;
    if !state.ok
        || state.v != 1
        || !(1..=i64::MAX as u64).contains(&state.lease)
        || s.epoch == 0
        || s.applied.is_some() && s.applied != s.accepted
        || s.accepted.is_some_and(|v| v > i64::MAX as u64)
        || if hello {
            state.seq.is_some() || !state.caps.as_ref().is_some_and(|c| c.valid())
        } else {
            state.lease != request.lease
                || state.seq != Some(request.ticket)
                || state.caps.is_some()
        }
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(state)
}

// The existing performance worker blocks on its command channel. Watch
// only hangups, without reading replies or adding a polling interval.
pub(crate) struct Lease {
    socket: UnixStream,
    watcher: Option<thread::JoinHandle<()>>,
}

impl Lease {
    fn watch(socket: UnixStream, lease: u64, events: Sender<crate::Event>) -> io::Result<Self> {
        let peer = socket.try_clone()?;
        let watcher = thread::Builder::new()
            .name("wdeck-fan-hup".into())
            .spawn(move || {
                let mut fd = libc::pollfd {
                    fd: peer.as_raw_fd(),
                    events: libc::POLLRDHUP,
                    revents: 0,
                };
                // The duplicate remains owned by this thread throughout poll.
                while unsafe { libc::poll(&mut fd, 1, -1) } < 0
                    && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
                {
                }
                let _ = events.send(crate::Event::FanClosed(lease));
            })?;
        Ok(Self {
            socket,
            watcher: Some(watcher),
        })
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(std::net::Shutdown::Both);
        if let Some(watcher) = self.watcher.take() {
            let _ = watcher.join();
        }
    }
}

pub(crate) fn handle(
    socket: &mut Option<Lease>,
    request: Request,
    enabled: bool,
    events: &Sender<crate::Event>,
) -> Reply {
    let state = if request.action == Action::Hello {
        *socket = None;
        enabled
            .then(|| lease_socket("fan").ok())
            .flatten()
            .and_then(|mut stream| {
                let state = exchange(&mut stream, request).ok()?;
                *socket = Some(Lease::watch(stream, state.lease, events.clone()).ok()?);
                Some(state)
            })
    } else {
        socket
            .as_mut()
            .and_then(|s| exchange(&mut s.socket, request).ok())
    };
    if state.is_none() {
        *socket = None;
    }
    Reply {
        ticket: request.ticket,
        state,
    }
}
