//! Bounded I/O lanes. A busy network mount must not delay input, device
//! brightness changes or a separate local directory read.
use crate::catalog::CatalogScan;
use crate::pages::{proxy, SleepDialog};
use crate::scene::PowerSeat;
use crate::{audio, brightness, db::Paths};
use anyhow::{Context, Result};
use crossbeam_channel::{bounded, Receiver, Sender};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
use std::{fs, path::PathBuf, thread};
use wdeck_browse::DesktopApp;
use wdeck_device::{AudioStatus, AudioTarget, Device, LocalStatus, PairingScope, RadioStatus};
use wdeck_launcher::{
    RuntimeChoice, RuntimeDiagnostic, RuntimeFingerprint, SteamRoot, SteamRootDiscovery,
    SteamRootState,
};
use wdeck_protocol::*;
mod backlight;
pub(crate) mod debug_dark;
mod device;
pub(crate) mod directory;
pub(super) use device::DeviceLane;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SystemAction {
    Logout,
    Desktop,
    Shutdown,
    Restart,
    SwitchCore(u64),
}
impl SystemAction {
    pub fn parse(key: &str, desktop: bool) -> Option<Self> {
        match key {
            "return" => Some(Self::Logout),
            "desktop" if desktop => Some(Self::Desktop),
            "off" => Some(Self::Shutdown),
            "restart" => Some(Self::Restart),
            _ => None,
        }
    }
    // Only the ready, supervised core can return these statuses. A session
    // switch tears down the entire Gamescope service on Armada. The supervisor
    // must release its devices before it calls the OS (platform/armada/supervise).
    pub fn exit_code(self) -> u8 {
        match self {
            Self::Logout => 0,
            Self::Desktop => 90,
            Self::Shutdown => 91,
            Self::Restart => 92,
            Self::SwitchCore(_) => 93,
        }
    }
}

pub enum Work {
    VerifyFile(u64, Box<crate::file_requests::Check>),
    Memory(crate::memory::Mailbox),
    Startup(Option<bool>),
    QuickToggle {
        ticket: u64,
        target: QuickTarget,
        on: bool,
        scope: audio::Scope,
    },
    WifiScan {
        role: Role,
        scan: audio::Scope,
        automatic: bool,
    },
    HotspotLease(Sender<crate::share::hotspot::Grant>),
    WifiSubmit {
        role: Role,
        ticket: u64,
        revision: u64,
        key: String,
        value: String,
        scope: audio::Scope,
        operation: audio::Scope,
    },
    Devices {
        role: Role,
        section: String,
        ticket: u64,
        profile_uuid: Option<uuid::Uuid>,
        pairing: Option<PairingScope>,
        scope: audio::Scope,
    },
    Apply {
        role: Role,
        revision: u64,
        key: String,
        value: String,
        ticket: u64,
        lane: DeviceLane,
        scope: audio::Scope,
    },
    Volume(audio::Write),
    VolumeStep {
        target: AudioTarget,
        up: bool,
        permit: Option<audio::StepPermit>,
    },
    Sleep {
        lid: bool,
        menu: Option<SleepDialog>,
        seat: PowerSeat,
    },
    AutoSleep {
        claim: crate::idle::SleepClaim,
        seat: PowerSeat,
        generation: Arc<AtomicU64>,
        expected: u64,
        plugged: bool,
    },
    IdleProbe(PowerSeat),
    IdleSleepCheck {
        seat: PowerSeat,
        generation: Arc<AtomicU64>,
        expected: u64,
        plugged: bool,
    },
    SleepMain {
        seat: PowerSeat,
        generation: Arc<AtomicU64>,
        expected: u64,
        plugged: bool,
    },
    WakeMain,
    Brightness(brightness::Write),
    ReadMain,
    Scan,
    ManualScan,
    RuntimeCheck(Role, u64, RuntimeChoice, Option<SteamRoot>),
    Proxy(u64, proxy::Request),
    Legacy(u64),
    Apps,
    Status,
    Refresh(DeviceLane),
    ReadStatus,
    System(SystemAction, PowerSeat),
    SleepBottom,
    WakeBottom {
        request: u64,
    },
}

pub(super) enum QuickTarget {
    Wifi,
    Bluetooth(String),
    Mute(AudioTarget),
}

pub(super) enum QuickReadback {
    Radio(RadioStatus),
    Audio(AudioStatus),
}

pub enum Update {
    InputNetwork(Box<crate::remote_input::Scan>),
    InputActivity,
    VerifiedFile(u64, Option<PickedPath>),
    VerifiedLocal(u64, Option<PickedPath>),
    AudioReset(String),
    Memory(crate::memory::Reading),
    Startup(crate::startup::Readback),
    Listed {
        role: Role,
        page: Listing,
        epoch: u64,
        proof: Option<directory::PageProof>,
    },
    Catalog(CatalogScan, RuntimeDiagnostic, SteamRootDiscovery, bool),
    RuntimeChecked(Role, u64, Option<RuntimeFingerprint>),
    Applications(Vec<DesktopApp>, Option<String>),
    Proxy(u64, proxy::Reply),
    Legacy(u64, crate::legacy::Inventory),
    Nested(wdeck_performance::NestedCapabilities),
    Local(std::time::Instant, LocalStatus),
    Radio(RadioStatus),
    QuickToggle(u64, Result<QuickReadback, wdeck_device::DeviceError>),
    Audio(AudioStatus),
    Brightness(brightness::Readback),
    Main(Option<wdeck_device::Backlight>),
    MainIdle(crate::idle::MainReply),
    IdleProbe(PowerSeat, crate::idle::Probe),
    IdleSleepChecked(PowerSeat, u64, bool),
    AutoSleepRequested(PowerSeat, crate::idle::SleepReply),
    Volume(audio::Readback),
    SleepRequested {
        ok: bool,
        menu: Option<SleepDialog>,
        seat: PowerSeat,
    },
    System {
        seat: PowerSeat,
        result: Result<(), &'static str>,
        action: SystemAction,
    },
    WifiScanned {
        role: Role,
        scan: audio::Scope,
        result: Result<(), wdeck_device::DeviceError>,
    },
    WifiCompleted {
        role: Role,
        ticket: u64,
        result: Result<wdeck_device::WifiOutcome, wdeck_device::DeviceError>,
    },
    WifiProxy(
        u64,
        Box<(wdeck_proxy::network::Network, wdeck_proxy::Settings)>,
    ),
    Page {
        wifi_scan_due: bool,
        role: Role,
        ticket: u64,
        bottom_adjusted: bool,
        audio: Option<AudioStatus>,
        result: Result<Box<Page>, String>,
    },
    Pairing {
        role: Role,
        view: u64,
        page: Box<Page>,
    },
    Sleeping(bool),
    Awakened {
        request: u64,
        ok: bool,
    },
}
pub struct Workers {
    pub rx: Receiver<Update>,
    pub(super) reports: Sender<Update>,
    directories: directory::DirectoryWorkers,
    devices: device::DeviceWorkers,
    chassis: Sender<Work>,
    bottom: Sender<Work>,
    main: Sender<Work>,
    idle_probe: Sender<Work>,
    library: Sender<Work>,
    bottom_thread: Option<thread::JoinHandle<()>>,
    main_thread: Option<thread::JoinHandle<()>>,
}
impl Workers {
    #[cfg(test)]
    pub(super) fn fixture_chassis(&mut self) -> Receiver<Work> {
        let (tx, rx) = bounded(8);
        self.chassis = tx;
        rx
    }

    pub fn new(paths: &Paths, seat: Option<String>) -> Self {
        let (tx, rx) = bounded(100);
        let reports = tx.clone();
        let directories = directory::DirectoryWorkers::new(paths.home.clone(), tx.clone());
        let devices = device::DeviceWorkers::new(tx.clone(), seat.clone(), paths.runtime.clone());
        let (chassis, buttons) = bounded(8);
        let startup = paths.platform.join("startup");
        let (report, seat_buttons, runtime) = (tx.clone(), seat.clone(), paths.runtime.clone());
        thread::spawn(move || {
            let device = open_device(seat_buttons);
            for button in buttons {
                let result = match button {
                    Work::Startup(target) => {
                        Update::Startup(crate::startup::apply(&startup, target, device.active()))
                    }
                    Work::System(action, seat) => {
                        // Logout does not request a system transition and must work
                        // even on hosts that restrict access to /proc.
                        let result = if action == SystemAction::Logout {
                            Ok(())
                        } else {
                            crate::update_guard::check().map_err(crate::run::reason)
                        }
                        .and_then(|_| {
                            device
                                .active_for(|| seat.still_active())
                                .then_some(())
                                .ok_or("系统未接受请求")
                        });
                        Update::System {
                            result,
                            action,
                            seat,
                        }
                    }
                    Work::Sleep { lid, menu, seat } => Update::SleepRequested {
                        ok: device.active_for(|| {
                            seat.still_active() && !crate::STOP.load(Ordering::Acquire)
                        }) && suspend(&runtime, lid).unwrap_or(false),
                        menu,
                        seat,
                    },
                    Work::AutoSleep {
                        claim,
                        seat,
                        generation,
                        expected,
                        plugged,
                    } => {
                        use crate::idle::SleepReply;
                        let current = || {
                            !crate::STOP.load(Ordering::Acquire)
                                && seat.current()
                                && generation.load(Ordering::Acquire) == expected
                        };
                        let reply = if !current() {
                            SleepReply::Cancelled
                        } else if !crate::idle::sleep_allowed() {
                            SleepReply::Deferred(expected)
                        } else if current()
                            && device.active_for(|| seat.still_active() && current())
                            && device.local_status().power.plugged == Some(plugged)
                            && current()
                            && claim.take()
                            && current()
                        {
                            SleepReply::Requested(suspend(&runtime, false).unwrap_or(false))
                        } else {
                            SleepReply::Cancelled
                        };
                        Update::AutoSleepRequested(seat, reply)
                    }
                    _ => continue,
                };
                if report.send(result).is_err() {
                    break;
                }
            }
        });
        let (idle_probe, probes) = bounded(1);
        let (report, probe_seat) = (tx.clone(), seat.clone());
        thread::spawn(move || {
            let device = open_device(probe_seat);
            for work in probes {
                let result = match work {
                    Work::IdleProbe(seat) if seat.current() => {
                        let probe = crate::idle::probe(&device);
                        if !seat.still_active() {
                            continue;
                        }
                        Update::IdleProbe(seat, probe)
                    }
                    Work::IdleSleepCheck {
                        seat,
                        generation,
                        expected,
                        plugged,
                    } => {
                        let current = || {
                            !crate::STOP.load(Ordering::Acquire)
                                && seat.current()
                                && generation.load(Ordering::Acquire) == expected
                        };
                        let allowed = crate::idle::sleep_preflight(current, || {
                            crate::idle::probe(&device).allows_sleep(plugged)
                        });
                        Update::IdleSleepChecked(seat, expected, allowed)
                    }
                    _ => continue,
                };
                if report.send(result).is_err() {
                    break;
                }
            }
        });
        let (main, main_commands) = bounded(8);
        let (runtime, main_seat, report) = (paths.runtime.clone(), seat.clone(), tx.clone());
        let main_thread = crate::idle::controls_display().then(|| {
            thread::spawn(move || {
                use crate::idle::MainReply;
                let mut lease = backlight::Lease::with_journal(
                    backlight::MainPanel(open_device(main_seat)),
                    runtime.join("main-idle.json"),
                );
                {
                    let _guard = backlight::main_transaction();
                    let restored = lease.restore();
                    let _ = report.send(Update::MainIdle(MainReply::Recovery(
                        lease.owns_override() && !restored,
                    )));
                }
                for action in main_commands {
                    let _guard = backlight::main_transaction();
                    let reply = match action {
                        Work::SleepMain {
                            seat,
                            generation,
                            expected,
                            plugged,
                        } => {
                            let dark = if seat.current()
                                && lease.panel_active(plugged)
                                && !crate::idle::developer_dark(&runtime)
                                && seat.still_active()
                                && !crate::STOP.load(Ordering::Acquire)
                                && generation.load(Ordering::Acquire) == expected
                            {
                                lease.dimmed() && lease.owns_override()
                            } else {
                                let restored = lease.restore();
                                lease.owns_override() && !restored
                            };
                            MainReply::Blanked(dark)
                        }
                        Work::WakeMain => {
                            let restored = lease.restore();
                            MainReply::Woke(lease.owns_override() && !restored)
                        }
                        _ => continue,
                    };
                    if report.send(Update::MainIdle(reply)).is_err() {
                        break;
                    }
                }
                let _guard = backlight::main_transaction();
                lease.restore();
            })
        });
        let (bottom, commands) = bounded(8);
        let runtime = paths.runtime.clone();
        let report = tx.clone();
        let bottom_thread = wdeck_device::has_bottom_panel().then(|| {
            thread::spawn(move || {
                let mut lease = backlight::Lease::open(open_device(seat), &runtime);
                {
                    let _guard = backlight::transaction();
                    lease.restore();
                }
                for action in commands {
                    let _guard = backlight::transaction();
                    let event = match action {
                        Work::SleepBottom => Update::Sleeping(lease.dimmed()),
                        Work::WakeBottom { request } => Update::Awakened {
                            request,
                            ok: lease.restore(),
                        },
                        _ => continue,
                    };
                    if report.send(event).is_err() {
                        break;
                    }
                }
                let _guard = backlight::transaction();
                lease.restore();
            })
        });
        let (library, jobs) = bounded(3);
        let (prefixes, saves) = (paths.prefixes.clone(), paths.saves.clone());
        thread::spawn(move || {
            for job in jobs {
                let ev = match job {
                    Work::Memory(slot) => match slot.read() {
                        Some(reading) => Update::Memory(reading),
                        None => continue,
                    },
                    Work::VerifyFile(request, check) => {
                        Update::VerifiedFile(request, check.verify())
                    }
                    Work::Scan | Work::ManualScan => {
                        let user = matches!(job, Work::ManualScan);
                        let mut steam = wdeck_launcher::steam_root_discovery();
                        let root = steam.state.ready().map(|root| root.path());
                        let runtime = root
                            .map(wdeck_launcher::runtime_diagnostic)
                            .unwrap_or_default();
                        let catalog = CatalogScan::read(
                            root.and_then(|path| wdeck_launcher::discover_steam(path).ok()),
                        );
                        if wdeck_launcher::gamescope_x86()
                            && wdeck_launcher::steam_root_state() != steam.state
                        {
                            let latest = wdeck_launcher::steam_root_discovery();
                            steam.state = SteamRootState::Unavailable(
                                wdeck_launcher::SteamRootProblem::Unreadable,
                            );
                            steam.protection_complete = false;
                            steam.protected_roots.extend(latest.protected_roots);
                            Update::Catalog(
                                CatalogScan::default(),
                                RuntimeDiagnostic::default(),
                                steam,
                                user,
                            )
                        } else {
                            Update::Catalog(catalog, runtime, steam, user)
                        }
                    }
                    Work::RuntimeCheck(role, ticket, choice, expected_root) => {
                        let root = wdeck_launcher::steam_root_state();
                        let fingerprint = root
                            .ready()
                            .filter(|root| {
                                expected_root
                                    .as_ref()
                                    .is_none_or(|expected| *root == expected)
                            })
                            .and_then(|root| {
                                wdeck_launcher::resolve_runtime_choice(root.path(), choice)
                                    .ok()
                                    .filter(|_| {
                                        wdeck_launcher::steam_root_state().ready() == Some(root)
                                    })
                            });
                        Update::RuntimeChecked(role, ticket, fingerprint)
                    }
                    Work::Proxy(ticket, request) => Update::Proxy(ticket, request.run()),
                    Work::Legacy(ticket) => {
                        Update::Legacy(ticket, crate::legacy::Inventory::scan(&prefixes, &saves))
                    }
                    Work::Apps => {
                        let _ = tx.send(Update::Nested(wdeck_launcher::nested_capabilities()));
                        let (apps, steam) = wdeck_browse::scan_desktop();
                        let steam = wdeck_launcher::SteamSettings::for_current_session()
                            .and_then(wdeck_launcher::SteamClient::new)
                            .ok()
                            .map(|_| steam);
                        Update::Applications(apps, steam)
                    }
                    _ => continue,
                };
                if tx.send(ev).is_err() {
                    break;
                }
            }
        });
        Self {
            rx,
            reports,
            chassis,
            directories,
            devices,
            bottom,
            main,
            idle_probe,
            library,
            bottom_thread,
            main_thread,
        }
    }
    pub fn finish_audio_reset(&self) {
        self.devices.finish_audio_reset();
    }
    pub(super) fn library_full(&self) -> bool {
        self.library.is_full()
    }
    pub fn queue(&self, w: Work) -> bool {
        let tx = match &w {
            Work::Startup(_) | Work::Sleep { .. } | Work::System(..) | Work::AutoSleep { .. } => {
                &self.chassis
            }
            Work::IdleProbe(_) | Work::IdleSleepCheck { .. } => &self.idle_probe,
            Work::SleepMain { .. } | Work::WakeMain => &self.main,
            Work::SleepBottom | Work::WakeBottom { .. } => &self.bottom,
            Work::Memory(_)
            | Work::VerifyFile(..)
            | Work::Scan
            | Work::ManualScan
            | Work::RuntimeCheck(..)
            | Work::Proxy(_, _)
            | Work::Legacy(_)
            | Work::Apps => &self.library,
            _ => return self.devices.queue(w),
        };
        tx.try_send(w).is_ok()
    }

    pub(super) fn steam_locations(&self) -> std::sync::Arc<Vec<wdeck_launcher::SteamLibrary>> {
        self.directories.steam_locations()
    }

    pub(super) fn set_steam_locations(
        &mut self,
        locations: Vec<wdeck_launcher::SteamLibrary>,
    ) -> bool {
        self.directories.set_steam_locations(locations)
    }

    pub fn browse(
        &self,
        role: Role,
        epoch: u64,
        request: BrowseRequest,
        root: PathBuf,
        usage: directory::BrowseUse,
    ) -> bool {
        self.directories.visit(role, epoch, request, root, usage)
    }

    pub fn verify_local(&self, ticket: u64, check: crate::file_requests::Check) -> bool {
        self.directories.verify(ticket, check)
    }

    pub fn cancel_browse(&self, role: Role, epoch: u64, browser: u64, serial: u64) {
        self.directories.cancel(role, epoch, browser, serial);
    }

    pub fn retire_browser(&self, role: Role, epoch: u64) {
        self.directories.retire(role, epoch);
    }
}
impl Drop for Workers {
    fn drop(&mut self) {
        // The event loop has stopped draining replies. Disconnect both ends
        // before joining, even if a blocked settings write owns the panel lock
        // or both bounded queues are full. The lease restores on every exit.
        disconnect_panel(&mut self.rx, &mut self.bottom);
        self.main = bounded(0).0;
        if let Some(t) = self.bottom_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.main_thread.take() {
            let _ = t.join();
        }
    }
}
fn disconnect_panel(rx: &mut Receiver<Update>, tx: &mut Sender<Work>) {
    *rx = crossbeam_channel::never();
    *tx = bounded(0).0;
}

fn open_device(seat: Option<String>) -> Device {
    seat.and_then(|s| Device::for_session(s).ok())
        .unwrap_or_default()
}

fn suspend(runtime: &std::path::Path, lid: bool) -> Result<bool> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    use std::process::{Command, Stdio};
    let directory = runtime
        .parent()
        .context("no runtime directory")?
        .join("armada-powerbuttond");
    let marker = directory.join("lid-close-ms");
    if lid {
        if !directory.exists() {
            fs::DirBuilder::new().mode(0o700).create(&directory)?;
        }
        let m = fs::symlink_metadata(&directory)?;
        anyhow::ensure!(
            m.is_dir() && m.uid() == unsafe { libc::geteuid() },
            "lid marker directory"
        );
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_millis();
        let temp = runtime.join("lid-close.tmp");
        fs::write(&temp, format!("{now}\n"))?;
        fs::rename(temp, &marker)?;
    }
    let status = Command::new("/usr/bin/timeout")
        .args(["12", "/usr/bin/systemctl", "--no-ask-password", "suspend"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status();
    if lid {
        let _ = fs::remove_file(marker);
    }
    Ok(status?.success())
}

pub fn recover_backlight(paths: &Paths, seat: String) -> Result<()> {
    anyhow::ensure!(wdeck_device::has_bottom_panel(), "no secondary display");
    let device = wdeck_device::Device::for_session(seat)?;
    let mut lease = backlight::Lease::open(device, &paths.runtime);
    anyhow::ensure!(
        lease.restore() && !paths.runtime.join("bottom.json").exists(),
        "bottom backlight recovery not confirmed"
    );
    Ok(())
}

pub fn recover_main(paths: &Paths, seat: String) -> Result<()> {
    let mut lease = backlight::Lease::with_journal(
        backlight::MainPanel(Device::for_session(seat)?),
        paths.runtime.join("main-idle.json"),
    );
    anyhow::ensure!(
        lease.restore() && !paths.runtime.join("main-idle.json").exists(),
        "main idle backlight recovery not confirmed"
    );
    Ok(())
}

#[cfg(test)]
mod shutdown_tests {
    use super::*;
    #[test]
    fn exit_breaks_backpressure_in_both_directions_before_join() {
        use std::time::Duration;
        for stalled in [false, true] {
            let (response, mut rx) = bounded(1);
            let (mut tx, work) = bounded(1);
            tx.send(Work::SleepBottom).unwrap();
            response.send(Update::Sleeping(true)).unwrap();
            let (done, wait) = bounded(1);
            let (go, ready) = bounded(1);
            let worker = thread::spawn(move || {
                ready.recv().unwrap();
                for _ in work {
                    let _guard = backlight::transaction();
                    if stalled && response.send(Update::Sleeping(false)).is_err() {
                        break;
                    }
                }
                done.send(()).unwrap();
            });
            disconnect_panel(&mut rx, &mut tx);
            go.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(2)).unwrap();
            worker.join().unwrap();
        }
    }
}
