//! One worker owns the LAN controller and its HTTP sockets. Session alone
//! selects a foreground target. The worker only gets the sender for its owner.
use std::{
    io,
    net::TcpListener,
    os::fd::{AsFd, AsRawFd},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering},
        mpsc::Receiver,
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use wdeck_device::links::{Link, Watch};
use wdeck_input::remote::{Action, Control, Outcome, Status};
use wdeck_share::lan::{self, Endpoint, INPUT_PORT};

mod http;
#[cfg(test)]
mod tests;
mod wire;

const FLASH: Duration = Duration::from_millis(450);
const KEEPALIVE: Duration = Duration::from_secs(4);
const HELD: Duration = Duration::from_millis(600);

pub(super) struct Server {
    shared: Arc<Shared>,
    url: String,
    activate: Option<std::sync::mpsc::Sender<()>>,
}

impl Server {
    // Watch startup may block. Call on the network startup worker.
    pub(super) fn start(
        link: Link,
        control: Control,
        speed: u8,
        notify: impl Fn() + Send + Sync + 'static,
        cancel: &AtomicBool,
    ) -> anyhow::Result<Self> {
        let session = std::env::var("WDECK_SESSION_ID")?;
        let watch = Watch::start_input(&link, &session)?;
        anyhow::ensure!(!cancel.load(Ordering::Acquire), "cancelled");
        let listener = lan::bind(
            link.address,
            Some((&link.interface, link.index)),
            INPUT_PORT,
        )?;
        Ok(Self::listen(
            listener,
            watch,
            Arc::new(control),
            speed,
            notify,
        )?)
    }

    fn listen(
        listener: TcpListener,
        mut watch: impl Monitor,
        sink: Arc<dyn Sink>,
        speed: u8,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> io::Result<Self> {
        let endpoint = Endpoint::new(listener.local_addr()?, true);
        let url = endpoint.url();
        if !watch.valid() {
            return Err(io::ErrorKind::AddrNotAvailable.into());
        }
        let shared = Arc::new(Shared {
            listener,
            sink,
            notify: Box::new(notify),
            open: true.into(),
            connection: Mutex::new(None),
            speed: speed.into(),
            activity: 0.into(),
            active: false.into(),
        });
        let mut worker = Worker {
            shared: shared.clone(),
            endpoint,
            watch: Box::new(watch),
            owner: None,
            last_activity: None,
            last_notice: Instant::now(),
        };
        // Do not accept any HTTP request until Session has adopted this
        // exact scan. Dropping a stale reply disconnects the worker.
        let (activate, ready) = std::sync::mpsc::channel();
        thread::Builder::new()
            .name("input-http".into())
            .spawn(move || {
                if ready.recv().is_ok()
                    && worker.shared.open.load(Ordering::Acquire)
                    && worker.watch.valid()
                {
                    let _ = worker.run();
                }
            })?;
        Ok(Self {
            shared,
            url,
            activate: Some(activate),
        })
    }

    pub(super) fn activate(&mut self) {
        if let Some(activate) = self.activate.take() {
            let _ = activate.send(());
        }
    }

    pub(super) fn url(&self) -> &str {
        &self.url
    }

    pub(super) fn connection(&self) -> Option<u64> {
        *self.shared.connection.lock().unwrap()
    }

    pub(super) fn activity(&self) -> u64 {
        self.shared.activity.load(Ordering::Acquire)
    }

    pub(super) fn active(&self) -> bool {
        self.shared.active.load(Ordering::Acquire)
    }

    pub(super) fn set_speed(&self, speed: u8) {
        self.shared.speed.store(speed, Ordering::Release);
    }

    pub(super) fn finished(&self) -> bool {
        !self.shared.open.load(Ordering::Acquire)
    }

    pub(super) fn stop(&self) {
        self.shared.close()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

trait Monitor: AsFd + Send + 'static {
    fn valid(&mut self) -> bool;
}

impl Monitor for Watch {
    fn valid(&mut self) -> bool {
        Watch::valid(self)
    }
}

type Receipt = Result<Receiver<Outcome>, Outcome>;
trait Sink: Send + Sync {
    fn status(&self, id: u64) -> Status;
    fn cancel(&self, id: u64);
    fn submit(&self, id: u64, epoch: u64, seq: u64, action: Action) -> Receipt;
}

impl Sink for Control {
    fn status(&self, id: u64) -> Status {
        self.sender(id).status()
    }
    fn cancel(&self, id: u64) {
        self.sender(id).cancel()
    }
    fn submit(&self, id: u64, epoch: u64, seq: u64, action: Action) -> Receipt {
        self.sender(id).submit(epoch, seq, action)
    }
}

struct Shared {
    listener: TcpListener,
    sink: Arc<dyn Sink>,
    notify: Box<dyn Fn() + Send + Sync>,
    open: AtomicBool,
    // Serialize stop with publication and admission, never with network I/O
    // or pending receipts. Cancel before Session observes a departed owner.
    connection: Mutex<Option<u64>>,
    speed: AtomicU8,
    activity: AtomicU64,
    active: AtomicBool,
}

impl Shared {
    fn close(&self) {
        let mut connection = self.connection.lock().unwrap();
        if !self.open.load(Ordering::Acquire) {
            return;
        }
        if let Some(id) = connection.take() {
            self.sink.cancel(id);
        }
        self.active.store(false, Ordering::Release);
        // SAFETY: the live listener belongs to self. On Linux shutdown wakes
        // poll and releases the fixed port without waiting for worker cleanup.
        unsafe { libc::shutdown(self.listener.as_raw_fd(), libc::SHUT_RDWR) };
        self.open.store(false, Ordering::Release);
        drop(connection);
        (self.notify)();
    }
}

struct Worker {
    shared: Arc<Shared>,
    endpoint: Endpoint,
    watch: Box<dyn Monitor>,
    owner: Option<wire::Owner>,
    last_activity: Option<Instant>,
    last_notice: Instant,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.shared.close();
    }
}

impl Worker {
    fn leave(&mut self) {
        let mut connection = self.shared.connection.lock().unwrap();
        if let Some(id) = connection.take() {
            self.shared.sink.cancel(id);
        }
        self.owner = None;
        self.last_activity = None;
        self.shared.active.store(false, Ordering::Release);
        drop(connection);
        (self.shared.notify)();
    }

    fn delivered(&mut self, id: u64) {
        let connection = self.shared.connection.lock().unwrap();
        if *connection != Some(id) {
            return;
        }
        self.shared.activity.fetch_add(1, Ordering::Release);
        let now = Instant::now();
        self.last_activity = Some(now);
        let first = !self.shared.active.swap(true, Ordering::AcqRel);
        drop(connection);
        if first || now.duration_since(self.last_notice) >= Duration::from_millis(250) {
            self.last_notice = now;
            (self.shared.notify)();
        }
    }

    fn deadline(&self) -> Option<Instant> {
        self.owner.as_ref().map(|owner| {
            let end = owner.deadline();
            self.last_activity.map_or(end, |t| end.min(t + FLASH))
        })
    }

    fn expire(&mut self, now: Instant) {
        if self.owner.as_ref().is_some_and(|o| now >= o.deadline()) {
            self.leave();
        } else if self.last_activity.is_some_and(|t| now >= t + FLASH) {
            self.last_activity = None;
            self.shared.active.store(false, Ordering::Release);
            (self.shared.notify)();
        }
    }
}
