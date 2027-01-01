use super::receive::Request;
use crossbeam_channel::{bounded, Receiver, Sender};
use serde_json::Value;
use std::{
    io::{self, Read, Write},
    net::Shutdown,
    os::{
        fd::AsRawFd,
        unix::net::{UnixDatagram, UnixStream},
    },
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Weak,
    },
    time::{Duration, Instant},
};
use uuid::Uuid;

pub(super) const LIMIT: usize = 16_384;
pub(super) const MAX_PEERS: usize = 8;
// Initial snapshots and visible progress can arrive in the same burst.
const BURST: u32 = 512;
const MESSAGES_PER_SECOND: u32 = 128;
const BYTE_BURST: u32 = 2 * 1024 * 1024;
const BYTES_PER_SECOND: u32 = 512 * 1024;
const DATA_EVENTS: usize = BURST as usize;
const OUTBOX: usize = 16;
const FRAME_TIME: Duration = Duration::from_secs(2);

pub(crate) enum Event {
    Offer(Request),
    Connected { peer: Peer, hello: Value },
    Message { id: Uuid, message: Value },
    Disconnected { id: Uuid },
}

#[derive(Clone)]
pub(crate) struct Peer {
    id: Uuid,
    control: Weak<Control>,
    outbox: Sender<Vec<u8>>,
}

impl Peer {
    pub(crate) fn id(&self) -> Uuid {
        self.id
    }

    pub(crate) fn is_open(&self) -> bool {
        self.control
            .upgrade()
            .is_some_and(|control| !control.closed.load(Ordering::Acquire))
    }

    pub(crate) fn send(&self, message: Value) -> bool {
        let Some(control) = self.control.upgrade() else {
            return false;
        };
        if control.closed.load(Ordering::Acquire) || !message.is_object() {
            return false;
        }
        let mut line = Line(Vec::new());
        if serde_json::to_writer(&mut line, &message).is_err() {
            return false;
        }
        line.0.push(b'\n');
        if self.outbox.try_send(line.0).is_err() {
            return false;
        }
        match control.wake.send(&[1]) {
            Ok(_) => true,
            // A full datagram queue already has a pending wakeup.
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => true,
            Err(_) => {
                control.close();
                false
            }
        }
    }

    pub(crate) fn close(&self) {
        if let Some(control) = self.control.upgrade() {
            control.close();
        }
    }
}

struct Line(Vec<u8>);

impl Write for Line {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() >= LIMIT - self.0.len() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Control {
    stream: Arc<UnixStream>,
    wake: UnixDatagram,
    closed: AtomicBool,
}

impl Control {
    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

#[derive(Clone)]
pub(super) struct Events(Arc<Mutex<Sender<Event>>>);

impl Events {
    pub(super) fn channel() -> (Self, Receiver<Event>) {
        let (send, receive) = bounded(DATA_EVENTS + MAX_PEERS + 1);
        (Self(Arc::new(Mutex::new(send))), receive)
    }

    pub(super) fn push(&self, event: Event) -> bool {
        let send = self.0.lock().unwrap();
        // Reserve capacity for the single pending menu offer and each peer's disconnect.
        (matches!(&event, Event::Offer(_) | Event::Disconnected { .. }) || send.len() < DATA_EVENTS)
            && send.try_send(event).is_ok()
    }
}

pub(super) fn serve(
    stream: Arc<UnixStream>,
    events: &Events,
    hello: Value,
    remaining: &[u8],
) -> io::Result<()> {
    stream.set_nonblocking(true)?;
    let (wake, waiter) = UnixDatagram::pair()?;
    wake.set_nonblocking(true)?;
    waiter.set_nonblocking(true)?;
    let control = Arc::new(Control {
        stream,
        wake,
        closed: AtomicBool::new(false),
    });
    let (outbox, outgoing) = bounded(OUTBOX);
    let id = Uuid::new_v4();
    let peer = Peer {
        id,
        control: Arc::downgrade(&control),
        outbox,
    };
    if !events.push(Event::Connected { peer, hello }) {
        return Ok(());
    }
    let result = exchange(
        &control,
        &waiter,
        &outgoing,
        incoming(events, id),
        remaining,
    );
    control.close();
    events.push(Event::Disconnected { id });
    result
}

struct Incoming<'a> {
    events: &'a Events,
    id: Uuid,
    data: Vec<u8>,
    deadline: Option<Instant>,
    message_credits: f64,
    byte_credits: f64,
    charged_at: Instant,
}

fn incoming(events: &Events, id: Uuid) -> Incoming<'_> {
    Incoming {
        events,
        id,
        data: Vec::new(),
        deadline: None,
        message_credits: f64::from(BURST),
        byte_credits: f64::from(BYTE_BURST),
        charged_at: Instant::now(),
    }
}

impl Incoming<'_> {
    fn append(&mut self, bytes: &[u8]) -> Option<()> {
        for line in bytes.split_inclusive(|&byte| byte == b'\n') {
            let now = Instant::now();
            if self.deadline.is_some_and(|deadline| now >= deadline)
                || line.len() > LIMIT - self.data.len()
            {
                return None;
            }
            self.data.extend_from_slice(line);
            if !line.ends_with(b"\n") {
                if self.data.len() == LIMIT {
                    return None;
                }
                self.deadline.get_or_insert(now + FRAME_TIME);
                continue;
            }

            let elapsed = (now - self.charged_at).as_secs_f64();
            self.message_credits = (self.message_credits
                + elapsed * f64::from(MESSAGES_PER_SECOND))
            .min(f64::from(BURST));
            self.byte_credits = (self.byte_credits + elapsed * f64::from(BYTES_PER_SECOND))
                .min(f64::from(BYTE_BURST));
            self.charged_at = now;
            let bytes = self.data.len() as f64;
            if self.message_credits < 1.0 || self.byte_credits < bytes {
                return None;
            }
            self.message_credits -= 1.0;
            self.byte_credits -= bytes;
            let message: Value = serde_json::from_slice(&self.data).ok()?;
            self.data.clear();
            self.deadline = None;
            if !message.is_object() || message["type"] == "hello" {
                return None;
            }
            if !self.events.push(Event::Message {
                id: self.id,
                message,
            }) {
                return None;
            }
        }
        Some(())
    }
}

struct WriteFrame {
    line: Vec<u8>,
    offset: usize,
    deadline: Instant,
}

fn exchange(
    control: &Control,
    waiter: &UnixDatagram,
    outgoing: &Receiver<Vec<u8>>,
    mut input: Incoming<'_>,
    remaining: &[u8],
) -> io::Result<()> {
    if input.append(remaining).is_none() {
        return Ok(());
    }

    let mut stream = &*control.stream;
    let mut pending = None::<WriteFrame>;
    let mut buffer = [0; 8_192];
    while !control.closed.load(Ordering::Acquire) {
        if pending.is_none() {
            pending = outgoing.try_recv().ok().map(|line| WriteFrame {
                line,
                offset: 0,
                deadline: Instant::now() + FRAME_TIME,
            });
        }
        let deadline = [input.deadline, pending.as_ref().map(|frame| frame.deadline)]
            .into_iter()
            .flatten()
            .min();
        let timeout = match deadline {
            Some(deadline) => {
                let duration = deadline.saturating_duration_since(Instant::now());
                if duration.is_zero() {
                    return Ok(());
                }
                duration.as_millis() as libc::c_int + 1
            }
            None => -1,
        };
        let mut poll = [
            libc::pollfd {
                fd: stream.as_raw_fd(),
                events: libc::POLLIN | if pending.is_some() { libc::POLLOUT } else { 0 },
                revents: 0,
            },
            libc::pollfd {
                fd: waiter.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // Both descriptors remain open while this connection worker is running.
        if unsafe { libc::poll(poll.as_mut_ptr(), poll.len() as _, timeout) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if poll[1].revents != 0 {
            let _ = waiter.recv(&mut [0]);
        }
        let events = poll[0].revents;
        if control.closed.load(Ordering::Acquire) || events & libc::POLLNVAL != 0 {
            return Ok(());
        }
        if events & libc::POLLIN != 0 {
            match stream.read(&mut buffer) {
                Ok(0) => return Ok(()),
                Ok(count) if input.append(&buffer[..count]).is_none() => return Ok(()),
                Ok(_) => (),
                Err(error) if retry(&error) => (),
                Err(error) => return Err(error),
            }
        } else if events & (libc::POLLERR | libc::POLLHUP) != 0 {
            return Ok(());
        }
        if events & libc::POLLOUT != 0 && events & (libc::POLLERR | libc::POLLHUP) == 0 {
            if let Some(frame) = &mut pending {
                if Instant::now() >= frame.deadline {
                    return Ok(());
                }
                match stream.write(&frame.line[frame.offset..]) {
                    Ok(0) => return Ok(()),
                    Ok(count) => {
                        frame.offset += count;
                        if frame.offset == frame.line.len() {
                            pending = None;
                        }
                    }
                    Err(error) if retry(&error) => (),
                    Err(error) => return Err(error),
                }
            }
        }
    }
    Ok(())
}

fn retry(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}
