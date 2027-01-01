mod appinfo;
mod catalogue;
#[cfg(target_os = "linux")]
mod steam_patch;
#[cfg(target_os = "linux")]
pub use steam_patch::SteamPatchTarget;
mod steam_presence;
pub use steam_presence::{SteamPresence, SteamPresenceKind, SteamProduct};
#[cfg(target_os = "linux")]
mod cgroup;
#[cfg(target_os = "linux")]
pub use cgroup::freezer::{guard_freeze, GameFreezer};
#[cfg(target_os = "linux")]
pub use cgroup::resources::{ResourceGroup, SessionGroups};
mod game;
#[cfg(target_os = "linux")]
pub use game::banana;
mod kv;
mod locale;
mod nested;
mod process;
mod steam;
#[cfg(target_os = "linux")]
mod steam_game;
mod steam_paths;
pub mod steam_update;
#[cfg(target_os = "linux")]
pub use steam_game::{game_bwrap, SteamRun};

use serde::{Deserialize, Serialize};
use std::{
    fmt,
    fs::{File, OpenOptions},
    io::{self, Read},
    path::Path,
};

pub use catalogue::{
    default_steam_root, discover_steam, steam_root, SteamArtwork, SteamCatalog, SteamGame,
    SteamInstallState, SteamInstallation, SteamLibrary,
};
pub use game::{
    configure_x11, launch, launch_checked, launch_nested, launch_with_saves, preview_save_mounts,
    resolve_runtime, resolve_runtime_choice, runtime_diagnostic, windows_executable, EndDelivery,
    LaunchSpec, LaunchedGame, Runner, RuntimeCandidate, RuntimeChoice, RuntimeDiagnostic,
    RuntimeFingerprint, RuntimeProblem, SaveMount,
};
pub use nested::{nested_capabilities, NestedWindows};
#[cfg(target_os = "linux")]
pub use process::process_memory;
pub use process::{
    inspect_process, process_exited, verify_switch_local_games, ProcessEvidence, ProcessIdentity,
    ProcessMatch, ProcessSnapshot, RunIdentity,
};
pub use steam::{
    verify_idle as verify_steam_idle, SteamAppRun, SteamClient, SteamClientLease, SteamProcess,
    SteamSettings, SteamShutdown, SteamStatus, STEAM_SHUTDOWN_TIMEOUT,
};

#[cfg(target_os = "linux")]
pub use steam::SteamObservation;

pub use steam_paths::{
    gamescope_x86, steam_root_discovery, steam_root_state, verify_login_steam_stopped,
    verify_session_steam_idle, verify_switch_steam, SteamRoot, SteamRootDiscovery,
    SteamRootProblem, SteamRootState,
};

pub type Result<T> = std::result::Result<T, LauncherError>;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LauncherError {
    InvalidInstall,
    InvalidEntry,
    InvalidWorkingDirectory,
    InvalidArguments,
    InvalidLocale,
    RuntimeUnavailable,
    RuntimeUpdating,
    RuntimeApprovalRequired,
    RuntimeChanged,
    GraphicsUnavailable,
    InvalidGraphics,
    PrefixUnavailable,
    InstallBusy,
    ControllerIsolation,
    SaveIsolation,
    CgroupUnavailable,
    LaunchFailed,
    ProcessUnavailable,
    SteamUnavailable,
    SteamProxyInvalid,
    SteamExternalClient,
    SteamNotReady,
    SteamActiveGame,
    SteamBusy,
    SteamActivityUnknown,
    SteamLibraryChanged,
    SteamMountUnavailable,
    SystemUpdating,
    SystemActivityUnknown,
    InvalidAppId,
}

impl fmt::Display for LauncherError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::InvalidInstall => "The game installation folder is unavailable",
            Self::InvalidEntry => "The launch entry is unavailable or outside the installation",
            Self::InvalidWorkingDirectory => {
                "The working directory is unavailable or outside the installation"
            }
            Self::InvalidArguments => "The launch arguments are invalid or too long",
            Self::InvalidLocale => "The requested game locale is invalid",
            Self::RuntimeUnavailable => "The selected runtime is unavailable",
            Self::RuntimeUpdating => "Steam is updating the Proton or Steam Linux Runtime files",
            Self::RuntimeApprovalRequired => "Confirm the runtime for this game before launching",
            Self::RuntimeChanged => "The Proton or Steam Linux Runtime version changed",
            Self::GraphicsUnavailable => "A dedicated X11 Gamescope backend is unavailable",
            Self::InvalidGraphics => {
                "The nested Gamescope does not support the requested graphics settings"
            }
            Self::PrefixUnavailable => {
                "The installation's independent Proton prefix is unavailable"
            }
            Self::InstallBusy => "This installation is already using its Proton prefix",
            Self::SaveIsolation => "The local save directory cannot be isolated safely",
            Self::ControllerIsolation => "The game controller isolation tool is unavailable",
            Self::CgroupUnavailable => "The requested game process scope is unavailable",
            Self::LaunchFailed => "The game launch process could not start",
            Self::ProcessUnavailable => "The process identity could not be verified",
            Self::SteamLibraryChanged => "The Steam library or app installation has changed",
            Self::SteamMountUnavailable => "The Steam library mount could not be verified",
            Self::SteamUnavailable => "The Steam installation or client wrapper is unavailable",
            Self::SteamProxyInvalid => "Steam proxy settings could not be loaded",
            Self::SteamExternalClient => "A Steam client outside this wDeck session is active",
            Self::SteamNotReady => "The wDeck Steam client is still starting or shutting down",
            Self::SteamActiveGame => "A Steam game is still running",
            Self::SystemUpdating => "The operating system is checking or installing updates",
            Self::SystemActivityUnknown => "Cannot verify the system update state",
            Self::SteamBusy => "Steam is downloading, updating, or syncing",
            Self::SteamActivityUnknown => {
                "Steam activity could not be verified. Use Steam's exit menu"
            }
            Self::InvalidAppId => "Invalid Steam AppID",
        };
        f.write_str(message)
    }
}

impl std::error::Error for LauncherError {}

fn regular_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(io::ErrorKind::InvalidInput.into())
    }
}

fn read_bounded(path: &Path, max: usize) -> io::Result<Vec<u8>> {
    read_file_bounded(regular_file(path)?, max)
}

fn read_file_bounded(file: File, max: usize) -> io::Result<Vec<u8>> {
    if file.metadata()?.len() > max as u64 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = Vec::new();
    file.take(max as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > max {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(bytes)
}

pub fn app_id(input: &str) -> Result<u32> {
    if input.is_empty()
        || input.starts_with('0')
        || !input.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(LauncherError::InvalidAppId);
    }
    input
        .parse::<u32>()
        .map_err(|_| LauncherError::InvalidAppId)
}

// Forking in another test can keep a CLOEXEC writer, lock or socket alive
// until that child execs. Give FD-sensitive fixtures their own test process.
#[cfg(test)]
fn isolated_test() -> bool {
    const CHILD: &str = "WDECK_LAUNCHER_TEST_CHILD";
    let thread = std::thread::current();
    let test = thread.name().expect("named test thread");
    if let Some(expected) = std::env::var_os(CHILD) {
        assert_eq!(expected, test);
        // An exact filter matching zero cases would also exit successfully.
        eprintln!("{test}");
        return true;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env(CHILD, test)
        .output()
        .unwrap();
    assert!(
        output.status.success()
            && String::from_utf8_lossy(&output.stderr)
                .lines()
                .any(|line| line == test),
        "{output:?}"
    );
    false
}
