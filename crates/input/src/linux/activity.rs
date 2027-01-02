//! Read-only physical input observation, off the output thread. No key content
//! crosses this module; uinput and compositor-injected events are excluded.
use crate::{ActivityCoverage, PhysicalEvent};
use evdev::{raw_stream::RawDevice, EventSummary, KeyCode};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Read as _, Write as _},
    os::{
        fd::AsRawFd,
        unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

mod direct;
pub(super) struct Monitor {
    pub direct: Option<direct::Direct>,
    stop: Arc<AtomicBool>,
    pub events: Receiver<PhysicalEvent>,
}
impl Drop for Monitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}
impl Monitor {
    pub fn start(wake: Option<Arc<crate::wake::Wake>>, remote: bool) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let (output, events) = mpsc::sync_channel(8);
        let (registry, direct) = direct::channel();

        thread::spawn(move || {
            let mut devices = BTreeMap::<PathBuf, RawDevice>::new();
            let mut nodes = BTreeMap::new();
            let request = ObserverRequest::open();
            let mut request_at = Instant::now() - Duration::from_secs(5);
            let mut request_ok = false;
            let mut last_coverage = None;
            let mut scanned = Instant::now() - Duration::from_secs(2);
            let mut reliable = false;
            let mut proxied = false;
            while !stopping.load(Ordering::Acquire) {
                let was_reliable = reliable;
                let rescan = scanned.elapsed() >= Duration::from_secs(1);
                if rescan {
                    scanned = Instant::now();
                    let proxy = request
                        .as_ref()
                        .map(|request| {
                            if !request_ok || request_at.elapsed() >= Duration::from_secs(5) {
                                request_ok = request.renew();
                                request_at = Instant::now();
                            }
                            if request_ok && super::devices::activity_targets_current() {
                                request.sources()
                            } else {
                                Vec::new()
                            }
                        })
                        .unwrap_or_default();
                    if remote {
                        let (uncovered, matched, verified) =
                            scan(&mut nodes, &proxy, direct::Node::new);
                        let coverage = ActivityCoverage {
                            observed_at: scanned,
                            reliable: uncovered.is_empty()
                                && verified == proxy.len()
                                && (!nodes.is_empty() || matched != 0),
                            direct: !nodes.is_empty(),
                            proxy: matched != 0,
                        };
                        if registry.try_send((coverage, nodes.clone(), proxy)).is_ok() {
                            if let Some(wake) = &wake {
                                wake.notify();
                            }
                        }
                    } else {
                        let (uncovered, matched, _) = scan(&mut devices, &proxy, |raw| raw);
                        proxied = matched != 0;
                        reliable = uncovered.is_empty();
                        let coverage = (uncovered, devices.len(), matched);
                        if last_coverage.as_ref() != Some(&coverage) {
                            eprintln!("wDeck idle input coverage={} direct_nodes={} proxy_sources={} uncovered={:?}",
                            if reliable { "ready" } else { "unavailable" }, coverage.1, coverage.2, coverage.0);
                            last_coverage = Some(coverage);
                        }
                    }
                }
                if remote {
                    thread::sleep(Duration::from_millis(100));
                    continue;
                }
                let mut active = false;
                let mut direct = false;
                devices.retain(|_, device| {
                    match device.fetch_events() {
                        Ok(events) => {
                            for event in events {
                                match event.destructure() {
                                    EventSummary::Key(_, key, 1 | 2) if activity_key(key) => {
                                        active = true
                                    }
                                    EventSummary::RelativeAxis(_, _, value) if value != 0 => {
                                        active = true
                                    }
                                    EventSummary::Synchronization(
                                        _,
                                        evdev::SynchronizationCode::SYN_DROPPED,
                                        _,
                                    ) => reliable = false,
                                    _ => {}
                                }
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                        Err(_) => {
                            reliable = false;
                            return false;
                        }
                    }
                    // EVIOCGKEY still observes held state when another process
                    // owns an evdev grab. Holding a control is real activity.
                    match device.get_key_state() {
                        Ok(keys) => {
                            active |= keys.iter().any(activity_key);
                            direct = direct
                                || device
                                    .supported_keys()
                                    .is_some_and(|keys| keys.iter().any(activity_key))
                                || device
                                    .supported_relative_axes()
                                    .is_some_and(|axes| axes.iter().next().is_some());
                        }
                        Err(_) => reliable = false,
                    }
                    let controller = device
                        .supported_keys()
                        .is_some_and(|keys| keys.iter().any(|k| (0x120..=0x13f).contains(&k.0)));
                    if let Some(axes) = device.supported_absolute_axes().filter(|_| controller) {
                        match device.get_abs_state() {
                            Ok(state) => {
                                for axis in axes.iter().filter(|a| a.0 <= 0x17) {
                                    let v = state[axis.0 as usize];
                                    active |= axis_active(axis.0, v.value, v.minimum, v.maximum);
                                }
                            }
                            Err(_) => reliable = false,
                        }
                    }
                    true
                });
                if (active || rescan || was_reliable != reliable)
                    && output
                        .try_send(PhysicalEvent::LocalActivity {
                            active,
                            coverage: ActivityCoverage {
                                observed_at: scanned,
                                reliable,
                                direct,
                                proxy: proxied,
                            },
                        })
                        .is_ok()
                {
                    if let Some(wake) = &wake {
                        wake.notify();
                    }
                }
                thread::sleep(Duration::from_millis(100));
            }
        });
        Self {
            stop,
            events,
            direct: remote.then_some(direct),
        }
    }
}
fn activity_key(key: KeyCode) -> bool {
    // The chassis bridge classifies the accepted power-down edge before it
    // wakes the screen. A copy here would make the press look already lit.
    key != KeyCode::KEY_POWER
}

fn axis_active(code: u16, value: i32, min: i32, max: i32) -> bool {
    if (0x10..=0x17).contains(&code) {
        return value != 0;
    }
    let span = i64::from(max) - i64::from(min);
    if span <= 0 {
        return false;
    }
    let value = i64::from(value) - i64::from(min);
    if matches!(code, 2 | 5 | 9 | 10) {
        value * 100 > span * 35
    } else {
        (2 * value - span).abs() * 100 > span * 35
    }
}
fn scan<T: AsRawFd>(
    devices: &mut BTreeMap<PathBuf, T>,
    proxy: &[ProxySource],
    attach: impl Fn(RawDevice) -> T,
) -> (BTreeSet<PathBuf>, usize, usize) {
    let mut uncovered = BTreeSet::new();
    let mut matched = 0;
    let mut verified = 0;
    let Ok(entries) = fs::read_dir("/sys/class/input") else {
        uncovered.insert(PathBuf::from("/sys/class/input"));
        return (uncovered, matched, verified);
    };
    let mut present = std::collections::BTreeSet::new();
    for entry in entries {
        let Ok(entry) = entry else {
            uncovered.insert(PathBuf::from("/sys/class/input"));
            continue;
        };
        if !entry.file_name().to_string_lossy().starts_with("event") {
            continue;
        }
        let Ok(sys) = fs::canonicalize(entry.path()) else {
            uncovered.insert(entry.path());
            continue;
        };
        // Bluetooth HID devices can live under virtual/misc/uhid. Only the
        // uinput tree (including InputPlumber and injected devices) is excluded.
        if sys.starts_with("/sys/devices/virtual/input") {
            continue;
        }
        let caps = sys.join("device/capabilities");
        let Some(has_keys) = bits(&caps.join("key")) else {
            uncovered.insert(entry.path());
            continue;
        };
        let Some(has_relative) = bits(&caps.join("rel")) else {
            uncovered.insert(entry.path());
            continue;
        };
        // Account for every member of the lease, including sensor nodes
        // that need neither an input observer nor a proxy activity signal.
        let node = Path::new("/dev/input").join(entry.file_name());
        let proxied = proxy.iter().any(|source| source.matches(&node, &sys));
        verified += usize::from(proxied);
        // Avoid opening accelerometers and I2C sensors on the input path.
        if !has_keys
            && !has_relative
            && !fs::read_to_string(caps.join("abs"))
                .ok()
                .and_then(|text| u64::from_str_radix(text.split_whitespace().last()?, 16).ok())
                .is_some_and(|v| v & (1 << 57) != 0)
        {
            continue;
        }
        if proxied {
            matched += 1;
            devices.remove(&node);
            continue;
        }
        present.insert(node.clone());
        if let Some(raw) = devices.get(&node) {
            use std::os::unix::fs::MetadataExt;
            let same = fs::metadata(&node)
                .ok()
                .zip(fs::metadata(format!("/proc/self/fd/{}", raw.as_raw_fd())).ok())
                .is_some_and(|(path, opened)| {
                    path.ino() == opened.ino() && path.rdev() == opened.rdev()
                });
            if same {
                continue;
            }
            devices.remove(&node);
        }
        let Ok(raw) = RawDevice::open(&node) else {
            uncovered.insert(node);
            continue;
        };
        let fd = raw.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            uncovered.insert(node);
            continue;
        }
        devices.insert(node, attach(raw));
    }
    devices.retain(|node, _| present.contains(node));
    (uncovered, matched, verified)
}

#[derive(PartialEq, Eq)]
struct ProxySource {
    node: PathBuf,
    sys: PathBuf,
    identity: (u64, u64, u64),
}
impl ProxySource {
    fn matches(&self, node: &Path, sys: &Path) -> bool {
        self.node == node
            && self.sys == sys
            && fs::symlink_metadata(node).is_ok_and(|meta| {
                meta.file_type().is_char_device()
                    && self.identity == (meta.dev(), meta.ino(), meta.rdev())
            })
    }
}
fn parse_proxy_sources(value: &str) -> Option<Vec<ProxySource>> {
    if value.len() > 4096 {
        return None;
    }
    let mut sources = Vec::<ProxySource>::new();
    for line in value.lines() {
        let mut words = line.split_ascii_whitespace();
        if words.next()? != "source" {
            return None;
        }
        let event = words.next()?;
        let digits = event.strip_prefix("event")?;
        if digits.is_empty() || !digits.bytes().all(|v| v.is_ascii_digit()) {
            return None;
        }
        let sys = PathBuf::from(words.next()?);
        if !sys.starts_with("/sys/devices")
            || sys.starts_with("/sys/devices/virtual/input")
            || sys.file_name()?.to_str()? != event
            || sys
                .components()
                .any(|p| matches!(p, std::path::Component::ParentDir))
        {
            return None;
        }
        let identity = (
            words.next()?.parse().ok()?,
            words.next()?.parse().ok()?,
            words.next()?.parse().ok()?,
        );
        let node = Path::new("/dev/input").join(event);
        if words.next().is_some() || sources.iter().any(|source| source.node == node) {
            return None;
        }
        sources.push(ProxySource {
            node,
            sys,
            identity,
        });
        if sources.len() > 4 {
            return None;
        }
    }
    sources.sort_by(|a, b| a.node.cmp(&b.node));
    (!sources.is_empty()).then_some(sources)
}
fn boottime_ms() -> u64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut now) } != 0 {
        return 0;
    }
    (now.tv_sec.max(0) as u64).saturating_mul(1000) + now.tv_nsec as u64 / 1_000_000
}
fn read_private(path: &Path, maximum: u64) -> Option<String> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o077 != 0
        || meta.len() > maximum
    {
        return None;
    }
    let mut value = String::new();
    file.take(maximum + 1).read_to_string(&mut value).ok()?;
    (value.len() as u64 <= maximum).then_some(value)
}
fn parse_proxy_proof(value: &str, observer: &str, now: u64) -> Option<Vec<ProxySource>> {
    let (header, sources) = value.split_once('\n')?;
    let mut words = header.split_ascii_whitespace();
    if words.next()? != "proof" || words.next()? != observer {
        return None;
    }
    let stamp = words.next()?.parse::<u64>().ok()?;
    if words.next().is_some() || now.checked_sub(stamp)? > 12_000 {
        return None;
    }
    parse_proxy_sources(sources)
}
struct ObserverRequest {
    root: PathBuf,
    id: String,
}
impl ObserverRequest {
    fn open() -> Option<Self> {
        if std::env::var("WDECK_MANAGED").as_deref() != Ok("1") {
            return None;
        }
        let root = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join("wdeck");
        let meta = fs::symlink_metadata(&root).ok()?;
        if !root.is_absolute()
            || !meta.is_dir()
            || meta.uid() != unsafe { libc::geteuid() }
            || meta.mode() & 0o077 != 0
        {
            return None;
        }
        static SERIAL: AtomicU64 = AtomicU64::new(1);
        Some(Self {
            root,
            id: format!(
                "{}-{}",
                std::process::id(),
                SERIAL.fetch_add(1, Ordering::Relaxed)
            ),
        })
    }
    fn renew(&self) -> bool {
        let stage = self.root.join(format!(".idle-observer-{}.tmp", self.id));
        let result = (|| -> std::io::Result<()> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
                .open(&stage)?;
            writeln!(file, "{} {}", self.id, boottime_ms())?;
            fs::rename(&stage, self.root.join("controller-idle-request"))
        })();
        let _ = fs::remove_file(stage);
        result.is_ok()
    }
    fn sources(&self) -> Vec<ProxySource> {
        read_private(&self.root.join("controller-idle-proof"), 4096)
            .and_then(|value| parse_proxy_proof(&value, &self.id, boottime_ms()))
            .unwrap_or_default()
    }
}
impl Drop for ObserverRequest {
    fn drop(&mut self) {
        let request = self.root.join("controller-idle-request");
        if read_private(&request, 128)
            .is_some_and(|value| value.split_ascii_whitespace().next() == Some(&self.id))
        {
            let _ = fs::remove_file(request);
        }
    }
}
fn bits(path: &Path) -> Option<bool> {
    let text = fs::read_to_string(path).ok()?;
    let mut any = false;
    for chunk in text.split_whitespace() {
        any |= u64::from_str_radix(chunk, 16).ok()? != 0;
    }
    Some(any)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_the_chassis_power_key_is_excluded_from_idle_activity() {
        assert!(!activity_key(KeyCode::KEY_POWER));
        assert!(activity_key(KeyCode::KEY_VOLUMEUP));
        assert!(activity_key(KeyCode::KEY_ENTER));
        assert!(activity_key(KeyCode::BTN_SOUTH));
    }
    #[test]
    fn rejects_drift_and_recognizes_sticks_triggers_and_hats() {
        assert!(!axis_active(0, 2500, -32768, 32767));
        assert!(axis_active(0, 20000, -32768, 32767));
        assert!(!axis_active(2, 0, 0, 255));
        assert!(axis_active(2, 180, 0, 255));
        assert!(!axis_active(16, 0, -1, 1));
        assert!(axis_active(16, -1, -1, 1));
    }
    #[test]
    fn proxy_proofs_cover_renumbered_physical_sources_without_name_exemptions() {
        // Two-source bundles from either supported composite use the same
        // contract. Event numbering is evidence, never an allowlist.
        for events in [[3, 5], [5, 6], [21, 34]] {
            let manifest = events.iter().map(|event| format!(
                "source event{event} /sys/devices/platform/fixture/input/input{event}/event{event} 7 123 456\n"))
                .collect::<String>();
            let sources = parse_proxy_sources(&manifest).unwrap();
            assert_eq!(sources.len(), 2);
            assert_eq!(
                sources[1].node,
                Path::new("/dev/input").join(format!("event{}", events[1]))
            );
        }
        for value in [
            "",
            "source event3 /sys/devices/virtual/input/input3/event3 7 1 2\n",
            "source event3 /sys/devices/platform/../input3/event3 7 1 2\n",
            "source event3 /sys/devices/platform/input3/event5 7 1 2\n",
            "source event../3 /sys/devices/platform/input3/event3 7 1 2\n",
            "source event3 /sys/devices/platform/input3/event3 7 1 2 extra\n",
        ] {
            assert!(parse_proxy_sources(value).is_none(), "accepted {value:?}");
        }
        let line = "source event3 /sys/devices/platform/input3/event3 7 1 2\n";
        assert!(parse_proxy_sources(&(line.to_owned() + line)).is_none());
    }
    #[test]
    fn proxy_proof_is_revoked_by_replaced_node_or_sysfs_identity() {
        let node = Path::new("/dev/null");
        let meta = fs::symlink_metadata(node).unwrap();
        let sys = Path::new("/sys/devices/platform/fixture/event3");
        let mut source = ProxySource {
            node: node.into(),
            sys: sys.into(),
            identity: (meta.dev(), meta.ino(), meta.rdev()),
        };
        assert!(source.matches(node, sys));
        assert!(!source.matches(node, Path::new("/sys/devices/platform/replacement/event3")));
        source.identity.1 += 1;
        assert!(!source.matches(node, sys));
    }
    #[test]
    fn proxy_proof_expires_and_cannot_outlive_its_request_or_resume() {
        let proof =
            "proof 42-1 5000\nsource event3 /sys/devices/platform/fixture/input3/event3 7 1 2\n";
        assert!(parse_proxy_proof(proof, "42-1", 5000).is_some());
        assert!(parse_proxy_proof(proof, "42-1", 17_000).is_some());
        assert!(parse_proxy_proof(proof, "42-1", 17_001).is_none());
        assert!(parse_proxy_proof(proof, "42-2", 5000).is_none());
        assert!(parse_proxy_proof(proof, "42-1", 4999).is_none());
    }
}
