//! On-demand performance settings owned by the frontmost verified game session.

mod graphics;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod worker;

pub use graphics::{Filter, LaunchGraphics, NestedCapabilities, Scaler};
use serde::{Deserialize, Serialize};
use std::{
    io,
    path::PathBuf,
    sync::mpsc::{Receiver, Sender},
    thread::JoinHandle,
};

/// Capability of the selected wDeck platform, before service and display probing.
pub fn system_controls_supported() -> bool {
    cfg!(target_os = "linux")
        && std::env::var_os("WDECK_PLATFORM").is_none_or(|value| value != "gamescope-x86_64")
}

#[derive(Clone, Debug)]
pub struct Options {
    /// Absolute private path. The supervisor and session use the same journal and lock.
    pub journal: PathBuf,
    pub display: Option<String>,
    pub wayland_socket: Option<PathBuf>,
    /// The launcher guarantees a fresh compositor with no initial FPS override and one writer.
    pub exclusive_fps: bool,
}

impl Options {
    pub fn from_environment(journal: PathBuf, exclusive_fps: bool) -> Self {
        let wayland_socket = std::env::var_os("WAYLAND_DISPLAY").and_then(|name| {
            let path = PathBuf::from(name);
            if path.is_absolute() {
                Some(path)
            } else {
                std::env::var_os("XDG_RUNTIME_DIR")
                    .map(PathBuf::from)
                    .map(|dir| dir.join(path))
            }
        });
        Self {
            journal,
            display: std::env::var("DISPLAY").ok(),
            wayland_socket,
            exclusive_fps: exclusive_fps && system_controls_supported(),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Profile {
    Eco,
    Balanced,
    Performance,
}

impl Profile {
    pub const ALL: &[Self] = &[Self::Eco, Self::Balanced, Self::Performance];

    pub fn service_name(self) -> &'static str {
        match self {
            Self::Eco => "Eco",
            Self::Balanced => "Balanced",
            Self::Performance => "Performance",
        }
    }

    pub(crate) fn from_service(value: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|profile| profile.service_name() == value)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct GameTarget {
    pub app_id: u32,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct Settings {
    pub frame_limit: Option<u32>,
    pub profile: Option<Profile>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Capabilities {
    pub frame_limits: Vec<u32>,
    pub profiles: Vec<Profile>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct State {
    /// Last FPS written through the controlled connection and confirmed by the limiter flag.
    pub requested_fps: Option<u32>,
    /// Actual compositor flag. v6 does not read back the precise limit value.
    pub limiter_active: Option<bool>,
    pub profile: Option<Profile>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameSample {
    pub frames: u8,
    pub median_micros: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Command {
    Probe,
    Apply {
        generation: u64,
        target: Option<GameTarget>,
        settings: Settings,
    },
    Measure {
        generation: u64,
        target: GameTarget,
        samples: u8,
    },
    Restore,
    Shutdown,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Event {
    Capabilities(Capabilities),
    Applied {
        generation: u64,
        state: State,
    },
    Measured {
        generation: u64,
        sample: FrameSample,
    },
    Restored,
    Error {
        generation: Option<u64>,
        message: String,
    },
}

pub struct Performance {
    pub commands: Sender<Command>,
    pub events: Receiver<Event>,
    pub thread: JoinHandle<()>,
}

pub fn spawn(options: Options) -> io::Result<Performance> {
    #[cfg(target_os = "linux")]
    {
        worker::spawn(options, system_controls_supported())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = options;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "performance controls require Linux",
        ))
    }
}

pub fn recover(options: Options) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        if !system_controls_supported() {
            return Ok(());
        }
        worker::recover(options)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = options;
        Err("performance recovery requires Linux".into())
    }
}
