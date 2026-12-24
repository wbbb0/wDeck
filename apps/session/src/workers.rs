//! Bounded I/O lanes. A busy network mount must not delay input, device
//! brightness changes or a separate local directory read.
use crate::{audio, brightness, db::Paths};
use anyhow::{Context, Result};
use crossbeam_channel::{bounded, Receiver, Sender};
use std::{fs, path::PathBuf, thread};
use wdeck_browse::DesktopApp;
use wdeck_device::{AudioStatus, AudioTarget, Device, LocalStatus, PairingScope, RadioStatus};
use wdeck_launcher::{RuntimeFingerprint, SteamCatalog};
use wdeck_protocol::*;
mod backlight;
mod device;
mod directory;
pub(super) use device::DeviceLane;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SystemAction {
    Desktop,
    Shutdown,
    Restart,
}
impl SystemAction {
    pub fn parse(key: &str) -> Option<Self> {
        match key {
            "desktop" => Some(Self::Desktop),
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
            Self::Desktop => 90,
            Self::Shutdown => 91,
            Self::Restart => 92,
        }
    }
}

pub enum Work {
    Devices {
        role: Role,
        section: String,
        ticket: u64,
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
    },
    Sleep {
        lid: bool,
        menu: bool,
    },
    Brightness(brightness::Write),
    ReadMain,
    Scan,
    ManualScan,
    RuntimeCheck(Role, u64),
    Legacy(u64),
    Apps,
    Status,
    Refresh(DeviceLane),
    ReadStatus,
    System(SystemAction),
    SleepBottom,
    WakeBottom {
        request: u64,
    },
}
pub enum Update {
    Listed {
        role: Role,
        page: Listing,
        epoch: u64,
    },
    Catalog(Option<SteamCatalog>, Option<RuntimeFingerprint>, bool),
    RuntimeChecked(Role, u64, Option<RuntimeFingerprint>),
    Applications(Vec<DesktopApp>),
    Legacy(u64, crate::legacy::Inventory),
    Nested(wdeck_performance::NestedCapabilities),
    Local(LocalStatus),
    Radio(RadioStatus),
    Audio(AudioStatus),
    Brightness(brightness::Readback),
    Main(Option<wdeck_device::Backlight>),
    Volume(audio::Readback),
    Resumed {
        ok: bool,
        menu: bool,
    },
    System {
        result: Result<(), &'static str>,
        action: SystemAction,
    },
    Page {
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
    directories: directory::DirectoryWorkers,
    devices: device::DeviceWorkers,
    chassis: Sender<Work>,
    bottom: Sender<Work>,
    library: Sender<Work>,
    bottom_thread: Option<thread::JoinHandle<()>>,
}
impl Workers {
    pub fn new(paths: &Paths, seat: Option<String>) -> Self {
        let (tx, rx) = bounded(100);
        let directories = directory::DirectoryWorkers::new(paths.home.clone(), tx.clone());
        let devices = device::DeviceWorkers::new(tx.clone(), seat.clone());
        let (chassis, buttons) = bounded(8);
        let (report, seat_buttons, runtime) = (tx.clone(), seat.clone(), paths.runtime.clone());
        thread::spawn(move || {
            let device = open_device(seat_buttons);
            for button in buttons {
                let result = match button {
                    Work::System(action) => Update::System {
                        result: if device.active() {
                            crate::update_guard::check().map_err(crate::run::reason)
                        } else {
                            Err("系统未接受请求")
                        },
                        action,
                    },
                    Work::Sleep { lid, menu } => Update::Resumed {
                        ok: device.active() && suspend(&runtime, lid).unwrap_or(false),
                        menu,
                    },
                    _ => continue,
                };
                if report.send(result).is_err() {
                    break;
                }
            }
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
                    Work::Scan | Work::ManualScan => {
                        let user = matches!(job, Work::ManualScan);
                        let steam = wdeck_launcher::default_steam_root();
                        let rt = steam
                            .as_deref()
                            .and_then(|p| wdeck_launcher::resolve_runtime(p).ok());
                        let catalog = steam
                            .as_deref()
                            .and_then(|p| wdeck_launcher::discover_steam(p).ok());
                        Update::Catalog(catalog, rt, user)
                    }
                    Work::RuntimeCheck(role, ticket) => {
                        let fingerprint = wdeck_launcher::default_steam_root()
                            .as_deref()
                            .and_then(|root| wdeck_launcher::resolve_runtime(root).ok());
                        Update::RuntimeChecked(role, ticket, fingerprint)
                    }
                    Work::Legacy(ticket) => {
                        Update::Legacy(ticket, crate::legacy::Inventory::scan(&prefixes, &saves))
                    }
                    Work::Apps => {
                        let _ = tx.send(Update::Nested(wdeck_launcher::nested_capabilities()));
                        Update::Applications(wdeck_browse::scan_apps())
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
            chassis,
            directories,
            devices,
            bottom,
            library,
            bottom_thread,
        }
    }
    pub fn queue(&self, w: Work) -> bool {
        let tx = match &w {
            Work::Sleep { .. } | Work::System(_) => &self.chassis,
            Work::SleepBottom | Work::WakeBottom { .. } => &self.bottom,
            Work::Scan
            | Work::ManualScan
            | Work::RuntimeCheck(_, _)
            | Work::Legacy(_)
            | Work::Apps => &self.library,
            _ => return self.devices.queue(w),
        };
        tx.try_send(w).is_ok()
    }

    pub fn browse(&self, role: Role, epoch: u64, request: BrowseRequest, root: PathBuf) -> bool {
        self.directories.visit(role, epoch, request, root)
    }

    pub fn cancel_browse(&self, role: Role, epoch: u64, browser: u64, serial: u64) {
        self.directories.cancel(role, epoch, browser, serial);
    }
}
impl Drop for Workers {
    fn drop(&mut self) {
        // The event loop has stopped draining replies. Disconnect both ends
        // before joining, even if a blocked settings write owns the panel lock
        // or both bounded queues are full. The lease restores on every exit.
        disconnect_panel(&mut self.rx, &mut self.bottom);
        if let Some(t) = self.bottom_thread.take() {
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
