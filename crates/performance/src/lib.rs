//! Session-owned device profiles and frame limits for the verified foreground game.

#[cfg(target_os = "linux")]
pub mod fan;
mod graphics;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::counters::{CounterDelta, CounterSelection, Reading};
#[cfg(target_os = "linux")]
pub use linux::observe::{FrameReader, Screenshot, ScreenshotCancel, ScreenshotMode};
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
    fn main_socket() -> Option<PathBuf> {
        std::env::var_os("WAYLAND_DISPLAY").and_then(|name| {
            let path = PathBuf::from(name);
            if path.is_absolute() {
                Some(path)
            } else {
                std::env::var_os("XDG_RUNTIME_DIR")
                    .map(PathBuf::from)
                    .map(|dir| dir.join(path))
            }
        })
    }

    pub fn from_environment(journal: PathBuf, exclusive_fps: bool) -> Self {
        Self {
            journal,
            display: std::env::var("DISPLAY").ok(),
            wayland_socket: Self::main_socket(),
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

/// Session-only big-cluster ceiling, independent of the saved game settings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CpuAcceleration {
    Off,
    Auto,
    Sustained,
}

impl CpuAcceleration {
    pub const ALL: [Self; 3] = [Self::Off, Self::Auto, Self::Sustained];
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Capabilities {
    pub frame_limits: Vec<u32>,
    pub profiles: Vec<Profile>,
    pub cpu_acceleration: Option<CpuAcceleration>,
}

impl Capabilities {
    /// Resolve the override, application preference, or device-supported default in that order.
    pub fn effective_profile(
        &self,
        application: Option<Profile>,
        session_override: Option<Profile>,
    ) -> Option<Profile> {
        [
            session_override,
            application,
            Some(Profile::Balanced),
            Some(Profile::Eco),
            Some(Profile::Performance),
        ]
        .into_iter()
        .flatten()
        .find(|profile| self.profiles.contains(profile))
    }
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

/// Availability of the fixed system profile endpoint.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProfileStatus {
    Unsupported,
    Unavailable,
    Ready {
        profiles: Vec<Profile>,
        current: Profile,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Command {
    #[cfg(target_os = "linux")]
    Fan(fan::Request),
    Probe,
    CpuAcceleration(CpuAcceleration),
    Apply {
        generation: u64,
        /// A current profile capability generation. None leaves profiles untouched.
        profile_generation: Option<u64>,
        target: Option<GameTarget>,
        settings: Settings,
    },
    Measure {
        generation: u64,
        target: GameTarget,
        samples: u8,
    },
    RestoreFrames,
    Restore,
    Shutdown,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Event {
    #[cfg(target_os = "linux")]
    Fan(fan::Reply),
    #[cfg(target_os = "linux")]
    FanClosed(u64),
    Capabilities(Capabilities),
    Profiles {
        generation: u64,
        status: ProfileStatus,
        /// Whether Session should reapply its effective policy for this generation.
        reapply: bool,
    },
    CpuAcceleration(Option<CpuAcceleration>),
    Applied {
        generation: u64,
        state: State,
    },
    Measured {
        generation: u64,
        sample: FrameSample,
    },
    FramesRestored(Result<(), String>),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_overrides_precede_applications_and_default_to_a_probed_profile() {
        let mut caps = Capabilities {
            profiles: Profile::ALL.to_vec(),
            ..Default::default()
        };
        assert_eq!(caps.effective_profile(None, None), Some(Profile::Balanced));
        assert_eq!(
            caps.effective_profile(Some(Profile::Eco), None),
            Some(Profile::Eco)
        );
        for application in Profile::ALL {
            assert_eq!(
                caps.effective_profile(Some(*application), Some(Profile::Performance)),
                Some(Profile::Performance)
            );
        }
        caps.profiles = vec![Profile::Performance, Profile::Eco];
        assert_eq!(caps.effective_profile(None, None), Some(Profile::Eco));
        assert_eq!(
            caps.effective_profile(Some(Profile::Performance), Some(Profile::Balanced)),
            Some(Profile::Performance)
        );
        caps.profiles.clear();
        assert_eq!(caps.effective_profile(Some(Profile::Eco), None), None);
    }
}
