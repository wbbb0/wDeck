pub(super) mod counters;
pub(super) mod cpu;
pub(super) mod observe;
mod wayland;

use crate::{Capabilities, FrameSample, GameTarget, Options, Profile};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs,
    os::{
        fd::AsRawFd,
        unix::{
            fs::{FileTypeExt, MetadataExt},
            net::UnixStream,
        },
    },
    process::Command,
    thread,
    time::{Duration, Instant},
};
use x11rb::{
    connection::Connection,
    protocol::xproto::{AtomEnum, ConnectionExt as _},
};

const DBUS: &str = "org.freedesktop.DBus";
const MANAGER: &str = "com.steampowered.SteamOSManager1";
const MANAGER_PATH: &str = "/com/steampowered/SteamOSManager1";
const PROFILE_INTERFACE: &str = "com.steampowered.SteamOSManager1.PerformanceProfile1";
const LIMITS: &[u32] = &[30, 40, 60];

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct PowerAuthority {
    pub bus: String,
    pub owner: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct FrameAuthority {
    pub boot: String,
    pub device: u64,
    pub inode: u64,
    pub uid: u32,
    pub pid: u32,
    pub start_time: u64,
}

pub(crate) trait Backend {
    fn capabilities(&mut self) -> Capabilities;
    fn power(&mut self) -> Result<(PowerAuthority, Profile), String>;
    fn set_profile(&mut self, authority: &PowerAuthority, profile: Profile) -> Result<(), String>;
    fn frames(&mut self) -> Result<(FrameAuthority, bool), String>;
    fn focus(&mut self, target: GameTarget) -> Result<(), String>;
    fn set_fps(&mut self, authority: &FrameAuthority, value: u32) -> Result<(), String>;
    fn sample(&mut self, _target: GameTarget, _samples: u8) -> Result<FrameSample, String> {
        Err("Gamescope performance sampling is unavailable".into())
    }
}

pub(crate) struct System {
    options: Options,
}

impl System {
    pub fn new(options: Options) -> Self {
        Self { options }
    }

    fn authority(&self) -> Result<FrameAuthority, String> {
        if !self.options.exclusive_fps {
            return Err("frame control requires a dedicated, uncapped compositor".into());
        }
        let path = self
            .options
            .wayland_socket
            .as_deref()
            .ok_or("main Gamescope socket is missing")?;
        let info = compositor_socket(path)?;
        let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .map_err(|error| error.to_string())?
            .trim()
            .to_owned();
        let stream = UnixStream::connect(path)
            .map_err(|error| format!("open compositor identity socket: {error}"))?;
        let (uid, pid, start_time) = compositor_peer(path, &info, &stream)?;
        Ok(FrameAuthority {
            boot,
            device: info.dev(),
            inode: info.ino(),
            uid,
            pid,
            start_time,
        })
    }

    fn profiles(&self) -> Result<Vec<Profile>, String> {
        let reply = bus(&[
            "get-property",
            MANAGER,
            MANAGER_PATH,
            PROFILE_INTERFACE,
            "AvailablePerformanceProfiles",
        ])?;
        let mut data = reply
            .as_array()
            .ok_or("unexpected AvailablePerformanceProfiles D-Bus signature")?;
        if data.len() == 1 && data[0].is_array() {
            data = data[0].as_array().expect("array shape was checked");
        }
        Ok(Profile::ALL
            .iter()
            .copied()
            .filter(|profile| {
                data.iter()
                    .any(|value| value.as_str() == Some(profile.service_name()))
            })
            .collect())
    }

    fn x_property(&self, name: &[u8]) -> Result<u32, String> {
        let display = self
            .options
            .display
            .as_deref()
            .ok_or("main Xwayland display is missing")?;
        let (connection, index) =
            x11rb::connect(Some(display)).map_err(|error| error.to_string())?;
        let root = connection
            .setup()
            .roots
            .get(index)
            .ok_or("invalid main Xwayland screen")?
            .root;
        let atom = connection
            .intern_atom(true, name)
            .map_err(|error| error.to_string())?
            .reply()
            .map_err(|error| error.to_string())?
            .atom;
        if atom == 0 {
            return Err(format!("{} is unavailable", String::from_utf8_lossy(name)));
        }
        let property = connection
            .get_property(false, root, atom, AtomEnum::CARDINAL, 0, 1)
            .map_err(|error| error.to_string())?
            .reply()
            .map_err(|error| error.to_string())?;
        property
            .value32()
            .and_then(|mut value| value.next())
            .ok_or_else(|| format!("{} has no current value", String::from_utf8_lossy(name)))
    }
}

impl Backend for System {
    fn capabilities(&mut self) -> Capabilities {
        let profiles = if self.power().is_ok() {
            self.profiles().unwrap_or_default()
        } else {
            Vec::new()
        };
        let frame_limits = if self.frames().is_ok()
            && self
                .options
                .wayland_socket
                .as_ref()
                .is_some_and(|path| wayland::Limiter::connect(path).is_ok())
        {
            LIMITS.to_vec()
        } else {
            Vec::new()
        };
        Capabilities {
            frame_limits,
            profiles,
            ..Default::default()
        }
    }

    fn power(&mut self) -> Result<(PowerAuthority, Profile), String> {
        let bus_id = string(bus(&[
            "call",
            DBUS,
            "/org/freedesktop/DBus",
            DBUS,
            "GetId",
        ])?)?;
        let owner = string(bus(&[
            "call",
            DBUS,
            "/org/freedesktop/DBus",
            DBUS,
            "GetNameOwner",
            "s",
            MANAGER,
        ])?)?;
        let profile = string(bus(&[
            "get-property",
            &owner,
            MANAGER_PATH,
            PROFILE_INTERFACE,
            "PerformanceProfile",
        ])?)?;
        let profile =
            Profile::from_service(&profile).ok_or("system performance profile is unknown")?;
        Ok((PowerAuthority { bus: bus_id, owner }, profile))
    }

    fn set_profile(&mut self, authority: &PowerAuthority, profile: Profile) -> Result<(), String> {
        if self.power()?.0 != *authority {
            return Err("performance profile authority changed".into());
        }
        run_bus(&[
            "set-property",
            &authority.owner,
            MANAGER_PATH,
            PROFILE_INTERFACE,
            "PerformanceProfile",
            "s",
            profile.service_name(),
        ])?;
        let (current_authority, actual) = self.power()?;
        if current_authority != *authority || actual != profile {
            return Err("system performance profile readback differs".into());
        }
        Ok(())
    }

    fn frames(&mut self) -> Result<(FrameAuthority, bool), String> {
        let authority = self.authority()?;
        match self.x_property(b"GAMESCOPE_LIMITER_FEEDBACK")? {
            0 => Ok((authority, false)),
            1 => Ok((authority, true)),
            _ => Err("Gamescope limiter feedback did not report a known state".into()),
        }
    }

    fn focus(&mut self, target: GameTarget) -> Result<(), String> {
        // The session separately confirms the actual keyboard and foreground window generations.
        if target.app_id == 0 || self.x_property(b"GAMESCOPE_FOCUSED_APP_GFX")? != target.app_id {
            return Err("target game does not own the Gamescope base layer".into());
        }
        Ok(())
    }

    fn set_fps(&mut self, authority: &FrameAuthority, value: u32) -> Result<(), String> {
        if self.authority()? != *authority {
            return Err("main compositor authority changed".into());
        }
        let path = self
            .options
            .wayland_socket
            .as_deref()
            .ok_or("main Gamescope socket is missing")?;
        let mut limiter = wayland::Limiter::connect(path)?;
        let (uid, pid) = socket_peer(limiter.stream())?;
        if uid != authority.uid
            || pid != authority.pid
            || process_start(pid) != Some(authority.start_time)
            || self.authority()? != *authority
        {
            return Err("main compositor changed while opening control connection".into());
        }
        limiter.set(value)?;
        let deadline = Instant::now() + Duration::from_millis(700);
        loop {
            let (active_authority, active) = self.frames()?;
            if active_authority != *authority {
                return Err("compositor changed before frame limit confirmation".into());
            }
            if active == (value != 0) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err("compositor did not confirm frame limiter state".into());
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn sample(&mut self, target: GameTarget, samples: u8) -> Result<FrameSample, String> {
        self.focus(target)?;
        let authority = self.authority()?;
        let path = self
            .options
            .wayland_socket
            .as_deref()
            .ok_or("main Gamescope socket is missing")?;
        let mut limiter = wayland::Limiter::connect(path)?;
        let (uid, pid) = socket_peer(limiter.stream())?;
        if uid != authority.uid
            || pid != authority.pid
            || process_start(pid) != Some(authority.start_time)
        {
            return Err("main compositor changed before sampling".into());
        }
        let sample = limiter.sample(target.app_id, samples)?;
        self.focus(target)?;
        Ok(sample)
    }
}

fn compositor_socket(path: &std::path::Path) -> Result<fs::Metadata, String> {
    let info = fs::metadata(path).map_err(|error| format!("Gamescope socket: {error}"))?;
    if !path.is_absolute() || !info.file_type().is_socket() {
        return Err("Gamescope endpoint is not an absolute Unix socket".into());
    }
    Ok(info)
}

fn compositor_peer(
    path: &std::path::Path,
    info: &fs::Metadata,
    stream: &UnixStream,
) -> Result<(u32, u32, u64), String> {
    let (uid, pid) = socket_peer(stream)?;
    let start_time =
        process_start(pid).ok_or("cannot identify the Gamescope socket owner process")?;
    let current =
        fs::metadata(path).map_err(|error| format!("read Gamescope socket identity: {error}"))?;
    if current.dev() != info.dev() || current.ino() != info.ino() || uid != info.uid() {
        return Err("Gamescope socket changed during ownership check".into());
    }
    Ok((uid, pid, start_time))
}

fn socket_peer(socket: &UnixStream) -> Result<(u32, u32), String> {
    let mut peer = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut size = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // getsockopt fills a fixed-size structure while the UnixStream owns the descriptor.
    let result = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut peer as *mut libc::ucred).cast(),
            &mut size,
        )
    };
    if result != 0 || peer.pid <= 0 || size as usize != std::mem::size_of::<libc::ucred>() {
        return Err("cannot identify socket peer".into());
    }
    Ok((peer.uid, peer.pid as u32))
}

fn process_start(pid: u32) -> Option<u64> {
    start_ticks(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

fn start_ticks(stat: &str) -> Option<u64> {
    stat.rsplit_once(')')?
        .1
        .split_ascii_whitespace()
        .nth(19)?
        .parse()
        .ok()
}

fn run_bus(args: &[&str]) -> Result<Vec<u8>, String> {
    let output = Command::new("busctl")
        .args(["--user", "--timeout=2s", "--json=short"])
        .args(args)
        .output()
        .map_err(|error| format!("run SteamOS session power service client: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "SteamOS session power service: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(output.stdout)
}

fn bus(args: &[&str]) -> Result<Value, String> {
    let output = run_bus(args)?;
    let value: Value = serde_json::from_slice(&output)
        .map_err(|error| format!("parse session D-Bus reply: {error}"))?;
    value
        .get("data")
        .cloned()
        .ok_or("session D-Bus reply has no data".into())
}

fn string(mut value: Value) -> Result<String, String> {
    if let Some(array) = value.as_array_mut() {
        if array.len() == 1 {
            value = array.pop().expect("array length was checked");
        }
    }
    value
        .as_str()
        .map(str::to_owned)
        .ok_or("session D-Bus reply is not a string".into())
}
