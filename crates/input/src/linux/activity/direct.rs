//! The monitor discovers devices. Only the input worker consumes their events.
use super::*;
use crate::linux::devices::Devices;
use crate::{remote::Observation, wake::readable};
use evdev::AbsoluteAxisCode as Abs;
use std::os::fd::RawFd;
use std::sync::Mutex;

#[derive(Clone)]
pub(in crate::linux) struct Node {
    fd: RawFd,
    reader: Arc<Mutex<Reader>>,
}
impl AsRawFd for Node {
    fn as_raw_fd(&self) -> RawFd {
        self.fd
    }
}
impl Node {
    pub(super) fn new(raw: RawDevice) -> Self {
        let fd = raw.as_raw_fd();
        let reader = Reader::new(raw);
        Self {
            fd,
            reader: Arc::new(Mutex::new(reader)),
        }
    }
}
type Registry = BTreeMap<PathBuf, Node>;
type Inventory = (ActivityCoverage, Registry, Vec<ProxySource>);

pub(super) fn channel() -> (mpsc::SyncSender<Inventory>, Direct) {
    let (tx, rx) = mpsc::sync_channel(1);
    (
        tx,
        Direct {
            rx,
            fds: Vec::new(),
            nodes: BTreeMap::new(),
            proxy: Vec::new(),
            coverage: None,
            observation: Observation::default(),
            idle_at: Instant::now(),
        },
    )
}

pub(in crate::linux) struct Direct {
    rx: Receiver<Inventory>,
    nodes: Registry,
    proxy: Vec<ProxySource>,
    fds: Vec<libc::pollfd>,
    coverage: Option<ActivityCoverage>,
    pub(in crate::linux) observation: Observation,
    idle_at: Instant,
}

impl Direct {
    pub(in crate::linux) fn extend(&self, fds: &mut Vec<libc::pollfd>) {
        fds.extend_from_slice(&self.fds);
    }
    pub(in crate::linux) fn poll(
        &mut self,
        devices: &Devices,
        now: Instant,
        idle: bool,
        batch: &mut crate::worker::Batch,
    ) {
        let mut state = Observation::default();
        let mut changed = false;
        if let Ok((coverage, mut nodes, proxy)) = self.rx.try_recv() {
            nodes.retain(|path, _| !devices.observing(path));
            changed = self.proxy != proxy
                || nodes.len() != self.nodes.len()
                || nodes.iter().any(|(p, n)| {
                    self.nodes
                        .get(p)
                        .is_none_or(|old| !Arc::ptr_eq(&n.reader, &old.reader))
                })
                || self.coverage.is_none_or(|old| old.proxy != coverage.proxy);
            self.fds.clear();
            self.fds.extend(nodes.values().map(|n| readable(n.fd)));
            self.nodes = nodes;
            self.proxy = proxy;
            self.coverage = Some(coverage);
        }
        let Some(coverage) = self.coverage else {
            return;
        };
        state.trusted = coverage.reliable
            && now.saturating_duration_since(coverage.observed_at) < Duration::from_secs(2)
            && devices.remote_trusted(coverage.proxy);
        let mut idle_edge = false;
        state.trusted &= crate::wake::wait(&mut self.fds, Some(Duration::ZERO)).is_ok();
        for ((path, node), fd) in self.nodes.iter().zip(&mut self.fds) {
            if fd.fd < 0 || devices.observing(path) {
                state.trusted = false;
                fd.fd = -1;
                continue;
            }
            let mut reader = node.reader.lock().unwrap();
            match reader.poll(&mut state, fd.revents != 0) {
                Ok(active) => idle_edge |= active,
                Err(_) => {
                    state.trusted = false;
                    fd.fd = -1;
                }
            }
        }
        if idle && (idle_edge || now >= self.idle_at || state.trusted != self.observation.trusted) {
            self.idle_at = now + Duration::from_millis(100);
            batch.push(Ok(PhysicalEvent::LocalActivity {
                active: idle_edge,
                coverage: ActivityCoverage {
                    reliable: state.trusted,
                    ..coverage
                },
            }));
        }
        state.activity |= changed;
        self.observation = state;
    }
}

#[derive(Default)]
struct Levels {
    keys: BTreeSet<u16>,
    contacts: u64,
    slot: usize,
    axes: BTreeMap<u16, (i32, i32, bool)>,
}
impl Levels {
    fn axis(&mut self, code: u16, value: i32) -> bool {
        if code == Abs::ABS_MT_SLOT.0 {
            self.slot = value as usize;
            return false;
        }
        if code == Abs::ABS_MT_TRACKING_ID.0 && self.slot < 64 {
            let mask = 1 << self.slot;
            if value >= 0 {
                self.contacts |= mask;
            } else {
                self.contacts &= !mask;
            }
            return true;
        }
        let Some((min, max, held)) = self.axes.get_mut(&code) else {
            return false;
        };
        let was = *held;
        let span = i64::from(*max) - i64::from(*min);
        let offset = i64::from(value) - i64::from(*min);
        *held = if was && !(0x10..=0x17).contains(&code) {
            let distance = if matches!(code, 2 | 5 | 9 | 10) {
                offset
            } else {
                (2 * offset - span).abs()
            };
            distance * 100 > span * 25
        } else {
            axis_active(code, value, *min, *max)
        };
        was || *held
    }
    fn touching(&self) -> bool {
        self.contacts != 0 || self.axes.values().any(|a| a.2)
    }
}

struct Reader {
    raw: RawDevice,
    levels: Levels,
    lost: bool,
    mouse: bool,
    dropped: bool,
}
impl Reader {
    fn new(raw: RawDevice) -> Self {
        let mouse = raw
            .supported_keys()
            .is_some_and(|k| k.contains(KeyCode::BTN_LEFT));
        let mut out = Self {
            raw,
            levels: Levels::default(),
            lost: false,
            dropped: false,
            mouse,
        };
        out.lost = out.snapshot().is_err();
        out
    }
    fn snapshot(&mut self) -> std::io::Result<()> {
        let mut levels = Levels::default();
        let keys = self.raw.get_key_state()?;
        levels.keys.extend(keys.iter().map(|k| k.0));
        if let Some(axes) = self.raw.supported_absolute_axes() {
            let state = self.raw.get_abs_state()?;
            let pad = self
                .raw
                .supported_keys()
                .is_some_and(|k| k.iter().any(|v| (0x120..=0x13f).contains(&v.0)));
            if pad {
                for axis in axes.iter().filter(|a| a.0 <= 0x17) {
                    let v = state[axis.0 as usize];
                    levels.axes.insert(axis.0, (v.minimum, v.maximum, false));
                    levels.axis(axis.0, v.value);
                }
            }
            if axes.contains(Abs::ABS_MT_TRACKING_ID) {
                let slot = state[Abs::ABS_MT_SLOT.0 as usize];
                if !axes.contains(Abs::ABS_MT_SLOT)
                    || slot.minimum != 0
                    || !(0..64).contains(&slot.maximum)
                {
                    return Err(std::io::ErrorKind::Unsupported.into());
                }
                levels.slot = slot.value as usize;
                let mut contacts = [0i32; 65];
                contacts[0] = i32::from(Abs::ABS_MT_TRACKING_ID.0);
                // EVIOCGMTSLOTS returns every contact, including those held
                // before this read-only observer was attached.
                let len = (slot.maximum as usize + 2) * std::mem::size_of::<i32>();
                let request = 0x8000_450a_u64 | ((len as u64) << 16);
                if unsafe { libc::ioctl(self.raw.as_raw_fd(), request as _, contacts.as_mut_ptr()) }
                    < 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                for (i, id) in contacts[1..=slot.maximum as usize + 1].iter().enumerate() {
                    if *id >= 0 {
                        levels.contacts |= 1 << i;
                    }
                }
            }
        }
        self.levels = levels;
        Ok(())
    }
    fn poll(&mut self, state: &mut Observation, readable: bool) -> std::io::Result<bool> {
        let mut idle = false;
        if self.lost && !readable {
            self.snapshot()?;
            self.lost = false;
            state.activity = true;
        }
        if readable {
            match self.raw.fetch_events() {
                Ok(events) => {
                    for e in events {
                        if self.dropped {
                            if matches!(
                                e.destructure(),
                                EventSummary::Synchronization(
                                    _,
                                    evdev::SynchronizationCode::SYN_REPORT,
                                    _
                                )
                            ) {
                                self.dropped = false;
                                self.lost = true;
                            }
                            continue;
                        }
                        if self.lost {
                            continue;
                        }
                        match e.destructure() {
                            EventSummary::Key(_, key, value) => {
                                if value == 0 {
                                    self.levels.keys.remove(&key.0);
                                } else {
                                    self.levels.keys.insert(key.0);
                                }
                                state.activity = true;
                                idle |= value != 0 && activity_key(key);
                            }
                            EventSummary::RelativeAxis(_, _, v) if v != 0 => {
                                idle = true;
                                state.activity = true;
                            }
                            EventSummary::AbsoluteAxis(_, axis, value) => {
                                state.activity |= self.levels.axis(axis.0, value);
                            }
                            EventSummary::Synchronization(
                                _,
                                evdev::SynchronizationCode::SYN_DROPPED,
                                _,
                            ) => self.dropped = true,
                            _ => (),
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => (),
                Err(e) => return Err(e),
            }
        }
        state.trusted &= !self.lost && !self.dropped;
        state.held |= !self.levels.keys.is_empty() || self.levels.touching();
        state.direct_mouse |= self.mouse;
        Ok(idle
            || self.levels.keys.iter().any(|&k| activity_key(KeyCode(k)))
            || self.levels.touching())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn remote_inventory_distinguishes_replacement_and_loss_from_renumbered_order() {
        let first = "source event2 /sys/devices/fixture/input/input2/event2 7 11 15\n";
        let second = "source event5 /sys/devices/fixture/input/input5/event5 7 22 23\n";
        let original = parse_proxy_sources(&format!("{first}{second}")).unwrap();
        assert!(original == parse_proxy_sources(&format!("{second}{first}")).unwrap());
        assert!(original != parse_proxy_sources(first).unwrap());
        assert!(
            original
                != parse_proxy_sources(&format!("{first}{second}").replace("22 23", "24 23"))
                    .unwrap()
        );
    }
    #[test]
    fn remote_observer_keeps_other_contacts_and_axis_hysteresis() {
        let mut levels = Levels::default();
        levels.axis(Abs::ABS_MT_TRACKING_ID.0, 0);
        levels.axis(Abs::ABS_MT_SLOT.0, 3);
        levels.axis(Abs::ABS_MT_TRACKING_ID.0, 1);
        levels.axis(Abs::ABS_MT_TRACKING_ID.0, -1);
        assert!(levels.touching());
        levels.axis(Abs::ABS_MT_SLOT.0, 0);
        levels.axis(Abs::ABS_MT_TRACKING_ID.0, -1);
        assert!(!levels.touching());
        levels.axes.insert(0, (-100, 100, false));
        assert!(!levels.axis(0, 2));
        assert!(levels.axis(0, 90));
        assert!(levels.axis(0, 27));
        assert!(levels.touching());
        levels.axis(0, 10);
        assert!(!levels.touching());
    }
}
