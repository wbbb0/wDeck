//! Bounded I/O lanes. A busy network mount must not delay input, device
//! brightness changes or a separate local directory read.
use crate::db::Paths;
use anyhow::{Context, Result};
use crossbeam_channel::{bounded, Receiver, Sender};
use std::{fs, path::PathBuf, thread, time::Duration};
use wdeck_browse::DesktopApp;
use wdeck_device::{Device, DeviceSnapshot};
use wdeck_launcher::{RuntimeFingerprint, SteamCatalog};
use wdeck_protocol::*;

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
    fn execute(self, device: &Device) -> bool {
        let (program, arg) = match self {
            Self::Desktop => ("/usr/bin/steamos-session-select", "desktop"),
            Self::Shutdown => ("/usr/bin/systemctl", "poweroff"),
            Self::Restart => ("/usr/bin/systemctl", "reboot"),
        };
        device.active()
            && std::process::Command::new("/usr/bin/timeout")
                .args(["--kill-after=2", "12", program, arg])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
    }
}

pub enum Work {
    Directory {
        role: Role,
        serial: u64,
        path: PathBuf,
        hidden: bool,
        epoch: u64,
    },
    Devices {
        role: Role,
        section: String,
        ticket: u64,
    },
    Apply {
        role: Role,
        revision: u64,
        key: String,
        value: String,
        ticket: u64,
    },
    Volume(u8),
    VolumeStep(bool),
    Sleep {
        lid: bool,
        menu: bool,
    },
    Brightness {
        main: bool,
        level: u8,
    },
    Scan,
    Apps,
    Status,
    System(SystemAction),
    SleepBottom,
    WakeBottom {
        request: u64,
    },
    Shutdown,
}
pub enum Update {
    Listed {
        role: Role,
        page: Listing,
        epoch: u64,
    },
    Catalog(Option<SteamCatalog>, Option<RuntimeFingerprint>),
    Applications(Vec<DesktopApp>),
    Nested(wdeck_performance::NestedCapabilities),
    Status(DeviceSnapshot),
    Volume(wdeck_device::AudioLevel),
    Resumed {
        ok: bool,
        menu: bool,
    },
    System {
        ok: bool,
    },
    Page {
        role: Role,
        ticket: u64,
        bottom_adjusted: bool,
        result: Result<Page, String>,
    },
    Error(String),
    Sleeping(bool),
    Awakened {
        request: u64,
        ok: bool,
    },
}
pub struct Workers {
    pub rx: Receiver<Update>,
    files: Sender<Work>,
    devices: Sender<Work>,
    chassis: Sender<Work>,
    bottom: Sender<Work>,
    library: Sender<Work>,
    bottom_thread: Option<thread::JoinHandle<()>>,
}
impl Workers {
    pub fn new(paths: &Paths, seat: Option<String>) -> Self {
        let (tx, rx) = bounded(100);
        let (files, dirs) = bounded(16);
        for _ in 0..3 {
            let (dirs, tx) = (dirs.clone(), tx.clone());
            let diagnostic = crate::enabled("WDECK_TRIAL")
                .then(|| paths.home.join(".local/share/wdeck-diagnostics/Games"));
            thread::spawn(move || {
                while let Ok(Work::Directory {
                    role,
                    serial,
                    path,
                    hidden,
                    epoch,
                }) = dirs.recv()
                {
                    let mut page = if path == std::path::Path::new(":nas") {
                        let locations = wdeck_browse::list(serial, std::path::Path::new(""), false);
                        let actual = locations
                            .entries
                            .iter()
                            .find(|i| i.name == "NAS")
                            .map(|e| e.path.clone());
                        if let Some(dir) = actual {
                            wdeck_browse::list(serial, &dir, hidden)
                        } else {
                            locations
                        }
                    } else {
                        wdeck_browse::list(serial, &path, hidden)
                    };
                    if path.as_os_str().is_empty() {
                        if let Some(test_dir) = &diagnostic {
                            page.entries.insert(
                                0,
                                Item {
                                    name: "测试游戏目录".into(),
                                    path: test_dir.clone(),
                                    directory: true,
                                    detail: "仅诊断会话".into(),
                                    icon: "folder".into(),
                                    ..Default::default()
                                },
                            );
                        }
                    }
                    if tx.send(Update::Listed { role, page, epoch }).is_err() {
                        break;
                    }
                }
            });
        }
        let (devices, actions) = bounded(24);
        let (chassis, buttons) = bounded(8);
        let (report, seat_buttons, runtime) = (tx.clone(), seat.clone(), paths.runtime.clone());
        thread::spawn(move || {
            let device = open_device(seat_buttons);
            for button in buttons {
                let result = match button {
                    Work::System(action) => Update::System {
                        ok: action.execute(&device),
                    },
                    Work::VolumeStep(up) => match device.adjust_output(up) {
                        Ok(level) => Update::Volume(level),
                        Err(e) => Update::Error(e.to_string()),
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
        let (report, device_seat) = (tx.clone(), seat.clone());
        thread::spawn(move || {
            let mut device = open_device(device_seat.clone());
            let mut home = open_device(device_seat.clone());
            let mut shell = open_device(device_seat);
            while let Ok(action) = actions.recv() {
                let result = match action {
                    Work::Status => Update::Status(device.snapshot()),
                    Work::Devices {
                        role,
                        ticket,
                        section,
                    } => Update::Page {
                        role,
                        ticket,
                        bottom_adjusted: false,
                        result: Ok(if role == Role::Shell {
                            shell.load(&section)
                        } else {
                            home.load(&section)
                        }),
                    },
                    Work::Apply {
                        role,
                        ticket,
                        revision,
                        key,
                        value,
                    } => {
                        let panel = if role == Role::Shell {
                            &mut shell
                        } else {
                            &mut home
                        };
                        let result = panel
                            .apply(revision, &key, &value)
                            .map_err(|e| e.to_string());
                        Update::Page {
                            role,
                            ticket,
                            bottom_adjusted: key == "device.display.bottom" && result.is_ok(),
                            result,
                        }
                    }
                    Work::Volume(v) => match device.set_output_volume(v) {
                        Ok(()) => Update::Status(device.snapshot()),
                        Err(e) => Update::Error(e.to_string()),
                    },
                    Work::Brightness { main, level } => {
                        let page = device.load("display");
                        let Some(f) = page.fields.iter().find(|f| {
                            f.key
                                == if main {
                                    "device.display.main"
                                } else {
                                    "device.display.bottom"
                                }
                        }) else {
                            let _ = report.send(Update::Error("屏幕调光不可用".into()));
                            continue;
                        };
                        match device.apply(page.revision, &f.key, &level.clamp(1, 100).to_string())
                        {
                            Ok(_) => Update::Status(device.snapshot()),
                            Err(e) => Update::Error(e.to_string()),
                        }
                    }
                    _ => continue,
                };
                if report.send(result).is_err() {
                    break;
                }
            }
        });
        let (bottom, commands) = bounded(8);
        let journal = paths.runtime.join("bottom.json");
        let report = tx.clone();
        let bottom_thread = thread::spawn(move || {
            let device = open_device(seat);
            let mut prior = fs::read_to_string(&journal)
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok());
            let restore = |prior: &mut Option<u32>| -> bool {
                if let Some(saved) = *prior {
                    if let Some(now) = device.bottom_backlight() {
                        if now.requested != 0
                            || device.set_bottom_backlight(0, saved.min(now.max)).is_ok()
                        {
                            *prior = None;
                            let _ = fs::remove_file(&journal);
                            return true;
                        }
                    }
                    return false;
                }
                true
            };
            restore(&mut prior);
            for action in commands {
                match action {
                    Work::SleepBottom => {
                        let attempt = (|| -> Result<bool> {
                            let before = device.bottom_backlight().context("bottom unavailable")?;
                            if before.requested == 0 || before.write_blocked {
                                return Ok(false);
                            }
                            let tmp = journal.with_extension("tmp");
                            fs::write(&tmp, before.requested.to_string())?;
                            fs::rename(tmp, &journal)?;
                            prior = Some(before.requested);
                            Ok(device.set_bottom_backlight(before.requested, 0)?.actual == 0)
                        })()
                        .unwrap_or(false);
                        if !attempt {
                            restore(&mut prior);
                        }
                        let _ = report.send(Update::Sleeping(attempt));
                    }
                    Work::WakeBottom { request } => {
                        let ok = restore(&mut prior);
                        let _ = report.send(Update::Awakened { request, ok });
                    }
                    Work::Shutdown => break,
                    _ => {}
                }
            }
            restore(&mut prior);
        });
        let (library, jobs) = bounded(3);
        thread::spawn(move || {
            for job in jobs {
                let ev = match job {
                    Work::Scan => {
                        let steam = wdeck_launcher::default_steam_root();
                        let rt = steam
                            .as_deref()
                            .and_then(|p| wdeck_launcher::resolve_runtime(p).ok());
                        let catalog = steam
                            .as_deref()
                            .and_then(|p| wdeck_launcher::discover_steam(p).ok());
                        Update::Catalog(catalog, rt)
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
            files,
            devices,
            bottom,
            library,
            bottom_thread: Some(bottom_thread),
        }
    }
    pub fn queue(&self, w: Work) -> bool {
        let tx = match &w {
            Work::VolumeStep(_) | Work::Sleep { .. } | Work::System(_) => &self.chassis,
            Work::Directory { .. } => &self.files,
            Work::SleepBottom | Work::WakeBottom { .. } | Work::Shutdown => &self.bottom,
            Work::Scan | Work::Apps => &self.library,
            _ => &self.devices,
        };
        tx.try_send(w).is_ok()
    }
}
impl Drop for Workers {
    fn drop(&mut self) {
        let _ = self
            .bottom
            .send_timeout(Work::Shutdown, Duration::from_millis(300));
        if let Some(t) = self.bottom_thread.take() {
            let _ = t.join();
        }
    }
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
    let device = wdeck_device::Device::for_session(seat)?;
    let journal = paths.runtime.join("bottom.json");
    let saved = fs::read_to_string(&journal)?.trim().parse::<u32>()?;
    let current = device
        .bottom_backlight()
        .context("backlight not available")?;
    if current.requested == 0 {
        device.set_bottom_backlight(0, saved.min(current.max))?;
    }
    fs::remove_file(journal)?;
    Ok(())
}
