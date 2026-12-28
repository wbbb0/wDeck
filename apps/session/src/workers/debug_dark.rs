//! React to USB power edges outside the session and input loops. The existing
//! Armada helper retains ownership of brightness, sleep protection and wake.
use super::backlight;
use crate::{db, Core, Paths};
use anyhow::Result;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{fs::OpenOptionsExt, net::UnixStream},
    },
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};
use wdeck_protocol::{DeviceKind, Field};

pub(crate) const SETTING: &str = "developer.debug-dark";
const PREFERENCE: &str = "debug_dark_on_usb";
const ONLINE: &str = "/sys/class/power_supply/qcom-battmgr-usb/online";
const SEAT: &str = "/run/systemd/seats/seat0";
const SETTLE: Duration = Duration::from_millis(300);

#[derive(Clone)]
struct Config {
    helper: PathBuf,
    runtime: PathBuf,
    seat: String,
    owner: String,
}

#[derive(Default)]
pub(crate) struct State {
    supported: bool,
    enabled: bool,
    config: Option<Config>,
    watcher: Option<Watcher>,
}

impl State {
    pub(crate) fn open(
        db: &rusqlite::Connection,
        paths: &Paths,
        kind: DeviceKind,
        seat: Option<&str>,
    ) -> Result<Self> {
        let Some(seat) = seat.filter(|_| {
            matches!(kind, DeviceKind::PocketDs | DeviceKind::Odin3)
                && std::env::var_os("WDECK_TRIAL").is_none()
        }) else {
            return Ok(Self::default());
        };
        let helper = paths.platform.join("armada-oled");
        let mut state = Self {
            supported: true,
            config: std::env::var("WDECK_DEBUG_DARK_OWNER")
                .ok()
                .filter(|owner| valid_owner(owner) && helper.is_file() && usb_online().is_some())
                .map(|owner| Config {
                    helper,
                    runtime: paths.runtime.clone(),
                    seat: seat.into(),
                    owner,
                }),
            ..Self::default()
        };
        state.apply(db::preference(db, PREFERENCE)?.unwrap_or(false));
        Ok(state)
    }

    #[cfg(test)]
    pub(crate) fn missing_helper() -> Self {
        Self {
            enabled: true,
            supported: true,
            ..Self::default()
        }
    }

    pub(crate) fn supported(&self) -> bool {
        self.supported
    }

    pub(crate) fn field(&self, base: Field) -> Field {
        let failed = self.enabled
            && self
                .watcher
                .as_ref()
                .is_none_or(|watcher| watcher.failed.load(Ordering::Acquire));
        let note = if self.config.is_none() {
            "未找到适用的调试暗屏工具"
        } else if failed {
            "供电监听未启动，请关闭后重新开启"
        } else {
            "重新接通 USB 电源时关闭主屏背光，按音量键唤醒"
        };
        base.toggle(self.enabled)
            .value(if failed {
                "监听失败，请重新开启"
            } else if self.config.is_none() {
                "工具不可用"
            } else if self.enabled {
                "已开启"
            } else {
                "已关闭"
            })
            .note(note)
            .unavailable_if(
                !self.enabled && self.config.is_none(),
                "未找到适用的调试暗屏工具",
            )
    }

    fn apply(&mut self, enabled: bool) {
        self.enabled = enabled;
        if self
            .watcher
            .as_ref()
            .is_some_and(|watcher| watcher.thread.is_finished())
        {
            self.watcher = None;
        }
        if let Some(watcher) = self.watcher.as_mut() {
            watcher.set(enabled);
        } else if enabled {
            if let Some(config) = &self.config {
                self.watcher = Watcher::start(config.clone()).ok();
            }
        }
    }
}

impl Core {
    pub(crate) fn debug_dark_field(&mut self, value: &str) -> Result<()> {
        if !self.managed || !self.control.debug_dark.supported {
            return Ok(());
        }
        let enabled = match value {
            "true" => true,
            "false" => false,
            _ => return Ok(()),
        };
        if enabled && self.control.debug_dark.config.is_none() {
            return Ok(());
        }
        if self.control.debug_dark.enabled != enabled {
            db::set(&self.db, PREFERENCE, &enabled)?;
            self.control.debug_dark.apply(enabled);
        }
        self.refresh_shared_settings()
    }
}

fn valid_owner(owner: &str) -> bool {
    let Some((pid, start)) = owner.split_once('-') else {
        return false;
    };
    let valid = |value: &str, limit: usize| {
        !value.is_empty()
            && value.len() <= limit
            && !value.starts_with('0')
            && value.bytes().all(|byte| byte.is_ascii_digit())
    };
    valid(pid, 10) && valid(start, 21)
}

fn usb_online() -> Option<bool> {
    let raw = fs::read(ONLINE).ok()?;
    online(raw.strip_suffix(b"\n").unwrap_or(&raw))
}

fn online(raw: &[u8]) -> Option<bool> {
    match raw {
        b"0" => Some(false),
        b"1" => Some(true),
        _ => None,
    }
}

#[derive(Default)]
struct Edge {
    stable: Option<bool>,
    pending: Option<(bool, Instant)>,
}

impl Edge {
    fn reset(&mut self, current: Option<bool>) {
        self.stable = current;
        self.pending = None;
    }

    fn observe(&mut self, current: Option<bool>, now: Instant) {
        match current {
            None => self.reset(None),
            Some(online) if self.stable == Some(online) => self.pending = None,
            Some(online) if self.pending.is_none_or(|(old, _)| old != online) => {
                self.pending = Some((online, now + SETTLE));
            }
            Some(_) => (),
        }
    }

    fn settle(&mut self, current: Option<bool>, now: Instant) -> bool {
        let Some((state, at)) = self.pending.filter(|(_, at)| *at <= now) else {
            return false;
        };
        self.pending = None;
        if current == Some(state) {
            return self.stable.replace(state) == Some(false) && state;
        }
        self.observe(current, at);
        false
    }

    fn poll_timeout(&self, now: Instant) -> i32 {
        self.pending.map_or(-1, |(_, at)| {
            (at.saturating_duration_since(now).as_millis() as i32 + 1)
                .min(SETTLE.as_millis() as i32)
        })
    }
}

struct Watcher {
    intent: Arc<AtomicU64>,
    wake: UnixStream,
    failed: Arc<AtomicBool>,
    thread: thread::JoinHandle<()>,
}

impl Watcher {
    fn start(config: Config) -> io::Result<Self> {
        let (wake, control) = UnixStream::pair()?;
        wake.set_nonblocking(true)?;
        let intent = Arc::new(AtomicU64::new(1));
        let failed = Arc::new(AtomicBool::new(false));
        let (worker_intent, worker_failed) = (intent.clone(), failed.clone());
        let thread = thread::Builder::new()
            .name("wdeck-debug-dark".into())
            .spawn(move || {
                if monitor(config, control, &worker_intent, &worker_failed).is_err() {
                    worker_failed.store(true, Ordering::Release);
                }
            })?;
        Ok(Self {
            intent,
            wake,
            failed,
            thread,
        })
    }

    fn set(&mut self, enabled: bool) {
        let old = self.intent.load(Ordering::Relaxed);
        if (old % 2 == 1) != enabled {
            self.intent.store(old.wrapping_add(1), Ordering::Release);
            let _ = self.wake.write(&[1]);
        }
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.set(false);
    }
}

fn monitor(
    config: Config,
    mut control: UnixStream,
    intent: &AtomicU64,
    failed: &AtomicBool,
) -> io::Result<()> {
    let device =
        wdeck_device::Device::for_session(config.seat.as_str()).map_err(io::Error::other)?;
    let mut epoch = 0;
    let mut events = None;
    let mut active = false;
    let mut edge = Edge::default();
    let mut data = [0; 8192];
    loop {
        let current = intent.load(Ordering::Acquire);
        if current != epoch {
            epoch = current;
            let enabled = epoch % 2 == 1;
            events = if enabled {
                subscribe()
                    .and_then(|power| watch_seat().map(|seat| (power, seat)))
                    .ok()
            } else {
                None
            };
            active = events.is_some() && active_seat(&config.seat);
            edge.reset(active.then(usb_online).flatten());
            failed.store(enabled && events.is_none(), Ordering::Release);
        }
        let (power, seat) = events.as_ref().map_or((-1, -1), |(power, seat)| {
            (power.as_raw_fd(), seat.as_raw_fd())
        });
        let mut fds = [
            poll_input(control.as_raw_fd()),
            poll_input(power),
            poll_input(seat),
        ];
        let result = unsafe {
            libc::poll(
                fds.as_mut_ptr(),
                fds.len() as libc::nfds_t,
                edge.poll_timeout(Instant::now()),
            )
        };
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if fds[0].revents != 0 {
            if control.read(&mut data)? == 0 {
                return Ok(());
            }
            continue;
        }
        if let Some((_, seat)) = events.as_mut().filter(|_| fds[2].revents != 0) {
            let (changed, overflow) = seat_changed(seat, &mut data)?;
            if changed || overflow {
                let current = active_seat(&config.seat);
                if overflow || active != current {
                    active = current;
                    edge.reset(active.then(usb_online).flatten());
                }
            }
        }
        if fds[1].revents != 0 {
            match receive(power, &mut data) {
                Ok(true) if active => edge.observe(usb_online(), Instant::now()),
                Ok(_) => (),
                Err(error) if error.raw_os_error() == Some(libc::ENOBUFS) => {
                    edge.reset(active.then(usb_online).flatten());
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => return Err(error),
            }
        }
        let now = Instant::now();
        if active && edge.pending.is_some_and(|(_, at)| at <= now) && edge.settle(usb_online(), now)
        {
            try_darken(&config, &device, intent, epoch);
        }
    }
}

fn try_darken(config: &Config, device: &wdeck_device::Device, intent: &AtomicU64, epoch: u64) {
    let _guard = backlight::main_transaction();
    let live = || {
        intent.load(Ordering::Acquire) == epoch
            && active_seat(&config.seat)
            && usb_online() == Some(true)
    };
    if !live()
        || config.runtime.join("main-idle.json").exists()
        || crate::idle::developer_dark(&config.runtime)
        || !device.active_for(live)
    {
        return;
    }
    let token = uuid::Uuid::new_v4().simple().to_string();
    let request = config
        .runtime
        .join(format!("debug-dark-{}-{token}.request", config.owner));
    if OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&request)
        .is_err()
    {
        eprintln!("wDeck debug dark: failed to authorize the request");
        return;
    }
    let ok = Command::new("/usr/bin/timeout")
        .args(["-k", "1s", "12s"])
        .arg(&config.helper)
        .args(["off", "ac", "--auto-owner", &config.owner, &token])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !ok || !live() {
        match fs::remove_file(request) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(_) => eprintln!("wDeck debug dark: request revocation is pending"),
        }
    }
    if !ok {
        eprintln!("wDeck debug dark: helper did not enter dark mode");
    }
}

fn active_seat(expected: &str) -> bool {
    fs::read_to_string(SEAT).is_ok_and(|contents| {
        contents
            .lines()
            .any(|line| line.strip_prefix("ACTIVE=") == Some(expected))
    })
}

fn poll_input(fd: RawFd) -> libc::pollfd {
    libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    }
}

fn watch_seat() -> io::Result<File> {
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let file = unsafe { File::from_raw_fd(fd) };
    let mask = libc::IN_ONLYDIR
        | libc::IN_DONT_FOLLOW
        | libc::IN_CLOSE_WRITE
        | libc::IN_CREATE
        | libc::IN_MOVED_TO
        | libc::IN_DELETE
        | libc::IN_MOVED_FROM
        | libc::IN_DELETE_SELF
        | libc::IN_MOVE_SELF;
    if unsafe { libc::inotify_add_watch(fd, c"/run/systemd/seats".as_ptr(), mask) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

fn seat_changed(file: &mut File, data: &mut [u8]) -> io::Result<(bool, bool)> {
    let count = file.read(data)?;
    let mut changed = false;
    let mut overflow = false;
    let header = std::mem::size_of::<libc::inotify_event>();
    let mut at = 0;
    while let Some(bytes) = data.get(at..count).filter(|bytes| bytes.len() >= header) {
        let event = unsafe {
            bytes
                .as_ptr()
                .cast::<libc::inotify_event>()
                .read_unaligned()
        };
        let len = event.len as usize;
        let name = bytes
            .get(header..header + len)
            .ok_or_else(|| io::Error::other("seat event length"))?;
        if event.mask & (libc::IN_IGNORED | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0 {
            return Err(io::Error::other("seat watch was retired"));
        }
        changed |= name.starts_with(b"seat0\0");
        overflow |= event.mask & libc::IN_Q_OVERFLOW != 0;
        at += header + len;
    }
    Ok((changed, overflow))
}

fn subscribe() -> io::Result<OwnedFd> {
    let fd = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            libc::NETLINK_KOBJECT_UEVENT,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut address: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    address.nl_family = libc::AF_NETLINK as libc::sa_family_t;
    address.nl_groups = 1;
    let result = unsafe {
        libc::bind(
            fd.as_raw_fd(),
            (&address as *const libc::sockaddr_nl).cast(),
            size_of_netlink(),
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

fn size_of_netlink() -> libc::socklen_t {
    std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t
}

fn receive(fd: RawFd, data: &mut [u8]) -> io::Result<bool> {
    let mut from: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    let mut length = size_of_netlink();
    let size = unsafe {
        libc::recvfrom(
            fd,
            data.as_mut_ptr().cast(),
            data.len(),
            libc::MSG_TRUNC,
            (&mut from as *mut libc::sockaddr_nl).cast(),
            &mut length,
        )
    };
    if size < 0 {
        return Err(io::Error::last_os_error());
    }
    if from.nl_pid != 0 || length != size_of_netlink() {
        return Ok(false);
    }
    Ok(data.get(..size as usize).is_some_and(usb_event))
}

fn usb_event(data: &[u8]) -> bool {
    let mut power = false;
    let mut usb = false;
    let mut change = false;
    for field in data.split(|byte| *byte == 0) {
        match field {
            b"ACTION=change" | b"ACTION=remove" | b"ACTION=add" => change = true,
            b"SUBSYSTEM=power_supply" => power = true,
            b"POWER_SUPPLY_NAME=qcom-battmgr-usb" => usb = true,
            _ => (),
        }
    }
    change && power && usb
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_watcher_is_visible_on_a_compact_card_and_can_be_disabled() {
        let state = State::missing_helper();
        let card = state.field(Field::new(SETTING, "插电调试暗屏"));
        assert!(card.value.contains("失败"));
        assert!(card.checked("false"));
    }

    #[test]
    fn only_the_named_usb_power_device_supplies_edges() {
        assert!(usb_event(b"change@/devices\0ACTION=change\0SUBSYSTEM=power_supply\0POWER_SUPPLY_NAME=qcom-battmgr-usb\0POWER_SUPPLY_ONLINE=1\0"));
        assert!(usb_event(
            b"ACTION=remove\0SUBSYSTEM=power_supply\0POWER_SUPPLY_NAME=qcom-battmgr-usb\0"
        ));
        assert!(!usb_event(b"ACTION=change\0SUBSYSTEM=power_supply\0POWER_SUPPLY_NAME=battery\0POWER_SUPPLY_ONLINE=1\0"));
        assert!(!usb_event(
            b"ACTION=bind\0SUBSYSTEM=power_supply\0POWER_SUPPLY_NAME=qcom-battmgr-usb\0"
        ));
    }

    #[test]
    fn enabling_on_ac_and_repeated_online_reports_do_not_trigger() {
        let mut edge = Edge::default();
        let start = Instant::now();
        edge.reset(Some(true));
        edge.observe(Some(true), start);
        assert!(edge.pending.is_none());
        edge.observe(Some(false), start);
        edge.observe(Some(true), start + SETTLE / 2);
        assert!(edge.pending.is_none());
        edge.observe(Some(false), start + SETTLE);
        assert!(!edge.settle(Some(false), start + SETTLE * 2));
        edge.observe(Some(true), start + SETTLE * 2);
        assert!(edge.settle(Some(true), start + SETTLE * 3));
        // After volume wake, the hardware can emit unrelated AC status updates.
        edge.observe(Some(true), start + SETTLE * 4);
        assert!(edge.pending.is_none());
    }

    #[test]
    fn unavailable_power_and_seat_loss_forget_previous_state() {
        let mut edge = Edge::default();
        let start = Instant::now();
        edge.reset(Some(false));
        edge.observe(Some(true), start);
        edge.observe(None, start + SETTLE / 2);
        assert!(!edge.settle(Some(true), start + SETTLE));
        edge.observe(Some(true), start + SETTLE);
        assert!(!edge.settle(Some(true), start + SETTLE * 2));
        edge.reset(Some(false));
        edge.observe(Some(true), start + SETTLE * 2);
        edge.reset(Some(true));
        assert!(!edge.settle(Some(true), start + SETTLE * 3));
    }
}
