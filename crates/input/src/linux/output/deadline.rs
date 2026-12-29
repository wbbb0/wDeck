//! One cancellable alarm per output owner. Only the input thread can arm it.
//! Each arm owns its socket, never a raw number borrowed across a reconnect.
use super::*;
use std::{
    os::fd::{AsFd, OwnedFd},
    sync::{mpsc, Arc, Condvar, Mutex},
    thread,
};
use x11rb::{
    reexports::x11rb_protocol::{parse_display::parse_display, xauth::get_auth},
    rust_connection::DefaultStream,
};

pub(super) type Socket = Arc<OwnedFd>;
const TIMEOUT: &str = "main Xwayland input deadline exceeded";

pub(super) fn interrupt(fd: &Socket) {
    // SAFETY: this private duplicate lives at least through shutdown.
    unsafe {
        libc::shutdown(fd.as_raw_fd(), libc::SHUT_RDWR);
    }
}

#[derive(Default)]
struct State {
    active: Option<(Instant, Socket)>,
    sleeping_until: Option<Instant>,
    closed: bool,
    retired: std::sync::Weak<OwnedFd>,
}

#[derive(Default)]
struct Alarm {
    state: Mutex<State>,
    signal: Condvar,
}

impl Alarm {
    fn monitor(&self) {
        let mut state = self.state.lock().unwrap();
        while !state.closed {
            state.sleeping_until = state.active.as_ref().map(|(end, _)| *end);
            match state.sleeping_until {
                None => state = self.signal.wait(state).unwrap(),
                Some(end) => {
                    let left = end.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        if let Some((_, socket)) = state.active.take() {
                            state.retired = Arc::downgrade(&socket);
                            interrupt(&socket);
                        }
                    } else {
                        state = self.signal.wait_timeout(state, left).unwrap().0;
                    }
                }
            }
        }
    }
}

pub(super) struct Timer(Arc<Alarm>);
pub(super) struct Guard(Option<Arc<Alarm>>);

impl Timer {
    pub(super) fn new() -> Result<Self, OutputLoss> {
        let alarm = Arc::new(Alarm::default());
        let worker = alarm.clone();
        thread::Builder::new()
            .name("input-x-alarm".into())
            .spawn(move || worker.monitor())
            .map_err(xerror)?;
        Ok(Self(alarm))
    }

    pub(super) fn arm(&self, socket: &Socket, end: Instant) -> Result<Guard, OutputLoss> {
        let mut state = self.0.state.lock().unwrap();
        assert!(state.active.is_none());
        if state.retired.as_ptr() == Arc::as_ptr(socket) {
            return Err(TIMEOUT.into());
        }
        if Instant::now() >= end {
            state.retired = Arc::downgrade(socket);
            interrupt(socket);
            return Err(TIMEOUT.into());
        }
        state.active = Some((end, socket.clone()));
        // Don't wake for each poll. If the previous (cancelled) timeout
        // comes first, the monitor will see the new arm under this lock.
        if state.sleeping_until.is_none_or(|wake| end < wake) {
            self.0.signal.notify_one();
        }
        Ok(Guard(Some(self.0.clone())))
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().closed = true;
        self.0.signal.notify_one();
    }
}

impl Guard {
    pub(super) fn finish<T>(mut self, result: Result<T, OutputLoss>) -> Result<T, OutputLoss> {
        let alarm = self.0.take().unwrap();
        let mut state = alarm.state.lock().unwrap();
        if let Some((end, socket)) = state.active.take() {
            if Instant::now() < end {
                return result;
            }
            state.retired = Arc::downgrade(&socket);
            interrupt(&socket);
        }
        Err(TIMEOUT.into())
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(alarm) = &self.0 {
            let mut state = alarm.state.lock().unwrap();
            if let Some((_, socket)) = state.active.take() {
                state.retired = Arc::downgrade(&socket);
                interrupt(&socket);
            }
        }
    }
}

type Auth = (Vec<u8>, Vec<u8>);
struct Open {
    stream: DefaultStream,
    index: usize,
    auth: mpsc::Receiver<Auth>,
}

// DNS, connect and Xauthority lookup may block before x11rb owns a usable
// connection. One producer per owner, one pending request at most.
// A late stream is dropped on the producer. Never join a blocked resolver.
type Request = (String, mpsc::Sender<Result<Open, OutputLoss>>);
#[derive(Default)]
pub(super) struct Connector {
    request: Option<mpsc::SyncSender<Request>>,
}

fn open(display: &str, result: &mpsc::Sender<Result<Open, OutputLoss>>) -> Result<(), OutputLoss> {
    let parsed = parse_display(Some(display)).map_err(xerror)?;
    let (stream, (family, address)) = parsed
        .connect_instruction()
        .find_map(|addr| DefaultStream::connect(&addr).ok())
        .ok_or("cannot open main Xwayland socket")?;
    let (tx, auth) = mpsc::channel();
    if result
        .send(Ok(Open {
            stream,
            index: parsed.screen.into(),
            auth,
        }))
        .is_ok()
    {
        let _ = tx.send(
            get_auth(family, &address, parsed.display)
                .ok()
                .flatten()
                .unwrap_or_default(),
        );
    }
    Ok(())
}

fn wait<T>(rx: &mpsc::Receiver<T>, end: Instant) -> Result<T, OutputLoss> {
    rx.recv_timeout(end.saturating_duration_since(Instant::now()))
        .map_err(|_| TIMEOUT.into())
}

impl Connector {
    pub(super) fn connect<T>(
        &mut self,
        timer: &Timer,
        display: &str,
        end: Instant,
        init: impl FnOnce(RustConnection, usize, Socket) -> Result<T, OutputLoss>,
    ) -> Result<T, OutputLoss> {
        if Instant::now() >= end {
            return Err(TIMEOUT.into());
        }
        if self.request.is_none() {
            let (tx, rx) = mpsc::sync_channel::<Request>(1);
            thread::Builder::new()
                .name("input-x-open".into())
                .spawn(move || {
                    for (name, result) in rx {
                        if let Err(error) = open(&name, &result) {
                            let _ = result.send(Err(error));
                        }
                    }
                })
                .map_err(xerror)?;
            self.request = Some(tx);
        }
        let (tx, rx) = mpsc::channel();
        self.request
            .as_ref()
            .unwrap()
            .try_send((display.to_owned(), tx))
            .map_err(|_| "main Xwayland connection still pending")?;
        let Open {
            stream,
            index,
            auth,
        } = wait(&rx, end)??;
        let socket = Arc::new(stream.as_fd().try_clone_to_owned().map_err(xerror)?);
        let guard = timer.arm(&socket, end)?;
        let result = (|| {
            let (name, data) = wait(&auth, end)?;
            let c = RustConnection::connect_to_stream_with_auth_info(stream, index, name, data)
                .map_err(xerror)?;
            init(c, index, socket)
        })();
        guard.finish(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    #[test]
    fn cached_success_cannot_beat_expiry_or_cancel_a_later_arm() {
        let timer = Timer::new().unwrap();
        let (stream, _peer) = UnixStream::pair().unwrap();
        let fd = Arc::new(OwnedFd::from(stream));
        let arm = timer
            .arm(&fd, Instant::now() + Duration::from_millis(25))
            .unwrap();
        std::thread::sleep(Duration::from_millis(40));
        assert!(arm.finish(Ok(())).is_err());
        assert!(timer.arm(&fd, Instant::now() + IO_BUDGET).is_err());
        drop(fd);
        let (stream, _peer) = UnixStream::pair().unwrap();
        let fd = Arc::new(OwnedFd::from(stream));
        timer
            .arm(&fd, Instant::now() + Duration::from_millis(25))
            .unwrap()
            .finish(Ok(()))
            .unwrap();
        let next = timer.arm(&fd, Instant::now() + IO_BUDGET).unwrap();
        std::thread::sleep(Duration::from_millis(40));
        next.finish(Ok(())).unwrap();
        assert_eq!(Arc::strong_count(&fd), 1);
    }

    #[test]
    fn stalled_opener_is_bounded_and_disconnected_on_retirement() {
        let timer = Timer::new().unwrap();
        let (tx, rx) = mpsc::sync_channel(1);
        let mut connector = Connector { request: Some(tx) };
        let start = Instant::now();
        let request = |opener: &mut Connector| {
            opener.connect(
                &timer,
                ":1",
                Instant::now() + Duration::from_millis(30),
                |_, _, _| Ok(()),
            )
        };
        assert!(request(&mut connector).is_err());
        for _ in 0..10 {
            assert!(request(&mut connector).is_err());
        }
        drop(connector);
        assert!(start.elapsed() < Duration::from_millis(250));
        let (_, late) = rx.try_recv().unwrap();
        assert!(late.send(Err(TIMEOUT.into())).is_err());
        assert!(rx.try_recv().is_err());
    }
}
