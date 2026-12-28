use crate::{catalogue, read_bounded, LauncherError, Result};
use std::{
    collections::BTreeSet,
    fs, io,
    path::{Component, Path, PathBuf},
};

pub(crate) const NATIVE_STEAM_ENTRIES: [&str; 2] = ["/usr/bin/steam", "/usr/games/steam"];

/// This selects the x86 launcher profile. It never enables managed permissions.
pub fn gamescope_x86() -> bool {
    cfg!(all(target_os = "linux", target_arch = "x86_64"))
        && std::env::var_os("WDECK_PLATFORM").as_deref()
            == Some(std::ffi::OsStr::new("gamescope-x86_64"))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SteamRoot {
    path: PathBuf,
    device: u64,
    inode: u64,
    mount: Option<u64>,
}

impl SteamRoot {
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn mount_device(&self) -> Option<(u64, u64)> {
        self.mount.map(|id| (id, self.device))
    }

    pub(crate) fn capture(path: &Path) -> io::Result<Self> {
        let path = path.canonicalize()?;
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let dir = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&path)?;
            Self::from_directory(path, &dir)
        }
        #[cfg(not(target_os = "linux"))]
        {
            if !path.is_dir() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(Self {
                path,
                device: 0,
                inode: 0,
                mount: None,
            })
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn verify_path(path: &Path, dir: &fs::File) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        if fs::read_link(format!("/proc/self/fd/{}", dir.as_raw_fd()))? != path {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn from_directory(path: PathBuf, dir: &fs::File) -> io::Result<Self> {
        use std::os::{fd::AsRawFd, unix::fs::MetadataExt};
        let fd = dir.as_raw_fd();
        let metadata = dir.metadata()?;
        Self::verify_path(&path, dir)?;
        let bytes = read_bounded(Path::new(&format!("/proc/self/fdinfo/{fd}")), 4096)?;
        let mount = std::str::from_utf8(&bytes)
            .ok()
            .and_then(|text| {
                text.lines()
                    .find_map(|line| line.strip_prefix("mnt_id:")?.trim().parse::<u64>().ok())
            })
            .filter(|mount| *mount != 0)
            .ok_or(io::ErrorKind::InvalidData)?;
        Ok(Self {
            path,
            device: metadata.dev(),
            inode: metadata.ino(),
            mount: Some(mount),
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SteamRootProblem {
    Uninitialized,
    Unreadable,
    Ambiguous,
    UnsupportedPackage,
}

impl SteamRootProblem {
    pub fn message(self) -> &'static str {
        match self {
            Self::Uninitialized => "请先通过系统 Steam 完成初始化",
            Self::Unreadable => "无法确认 Steam 数据位置，请检查路径、链接和存储卷",
            Self::Ambiguous => "检测到不同的 Steam 数据位置，请在系统 Steam 中核对当前入口",
            Self::UnsupportedPackage => "此入口需要发行版安装的普通 Steam 客户端",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SteamRootState {
    Absent,
    Ready(SteamRoot),
    Unavailable(SteamRootProblem),
}

impl SteamRootState {
    pub fn ready(&self) -> Option<&SteamRoot> {
        match self {
            Self::Ready(root) => Some(root),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SteamRootDiscovery {
    pub state: SteamRootState,
    pub protected_roots: Vec<PathBuf>,
    pub protection_complete: bool,
}

fn absolute(path: &Path) -> bool {
    path.is_absolute() && !path.components().any(|part| part == Component::ParentDir)
}

fn sandboxed(path: &Path) -> bool {
    let mut parts = path.components();
    while let Some(part) = parts.next() {
        if part.as_os_str() == ".var"
            && parts.next().is_some_and(|part| part.as_os_str() == "app")
            && parts
                .next()
                .is_some_and(|part| part.as_os_str() == "com.valvesoftware.Steam")
        {
            return true;
        }
        if part.as_os_str() == "snap"
            && parts
                .clone()
                .next()
                .is_some_and(|part| part.as_os_str() == "steam")
        {
            return true;
        }
    }
    false
}

fn native_discovery(
    home: &Path,
    data: Option<&Path>,
    launcher_present: bool,
    protection: bool,
) -> SteamRootDiscovery {
    let mut candidates = vec![home.join(".steam/root"), home.join(".steam/steam")];
    let mut problem = None;
    if let Some(data) = data.filter(|p| !p.as_os_str().is_empty()) {
        if absolute(data) {
            candidates.push(data.join("Steam"));
        } else {
            problem = Some(SteamRootProblem::Unreadable);
        }
    }
    candidates.push(home.join(".local/share/Steam"));

    let mut paths = BTreeSet::new();
    let mut roots = Vec::<SteamRoot>::new();
    let mut complete = problem.is_none();
    for candidate in candidates {
        paths.insert(candidate.clone());
        match fs::symlink_metadata(&candidate) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => {
                problem = Some(SteamRootProblem::Unreadable);
                complete = false;
                continue;
            }
            Ok(_) => {}
        }
        let Ok(path) = candidate.canonicalize() else {
            problem = Some(SteamRootProblem::Unreadable);
            complete = false;
            continue;
        };
        paths.insert(path.clone());
        if sandboxed(&path) {
            problem.get_or_insert(SteamRootProblem::UnsupportedPackage);
            // Its current library roots still need protection.
        }
        if !path.join("steamapps").is_dir() {
            problem.get_or_insert(SteamRootProblem::Uninitialized);
            complete = false;
            continue;
        }
        match SteamRoot::capture(&path) {
            Ok(root)
                if !roots
                    .iter()
                    .any(|known| known.device == root.device && known.inode == root.inode) =>
            {
                if protection {
                    let (libraries, indexed) = catalogue::library_protection(&path);
                    complete &= indexed;
                    paths.extend(libraries);
                }
                roots.push(root);
            }
            Ok(_) => {}
            Err(_) => {
                problem = Some(SteamRootProblem::Unreadable);
                complete = false;
            }
        }
    }
    let state = match (roots.len(), problem) {
        (n, _) if n > 1 => SteamRootState::Unavailable(SteamRootProblem::Ambiguous),
        (_, Some(problem)) => SteamRootState::Unavailable(problem),
        (1, None) => SteamRootState::Ready(roots.pop().unwrap()),
        (0, None) if launcher_present => {
            SteamRootState::Unavailable(SteamRootProblem::Uninitialized)
        }
        _ => SteamRootState::Absent,
    };
    SteamRootDiscovery {
        state,
        protected_roots: paths.into_iter().collect(),
        protection_complete: complete,
    }
}

pub(crate) fn discover_at(home: &Path) -> SteamRootDiscovery {
    discover(home, true)
}

pub(crate) fn state_at(home: &Path) -> SteamRootState {
    discover(home, false).state
}

fn discover(home: &Path, protection: bool) -> SteamRootDiscovery {
    if !absolute(home) {
        return SteamRootDiscovery {
            state: SteamRootState::Unavailable(SteamRootProblem::Unreadable),
            protected_roots: Vec::new(),
            protection_complete: false,
        };
    }
    if gamescope_x86() {
        let data = std::env::var_os("XDG_DATA_HOME");
        let launcher_present = NATIVE_STEAM_ENTRIES.iter().any(|path| {
            !fs::symlink_metadata(path).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        });
        return native_discovery(
            home,
            data.as_deref().map(Path::new),
            launcher_present,
            protection,
        );
    }
    if let Some(path) = catalogue::armada_steam_root(home) {
        let (libraries, complete) = if protection {
            catalogue::library_roots(&path)
        } else {
            (Vec::new(), true)
        };
        let state = SteamRoot::capture(&path).map_or(
            SteamRootState::Unavailable(SteamRootProblem::Unreadable),
            SteamRootState::Ready,
        );
        return SteamRootDiscovery {
            state,
            protected_roots: libraries.into_iter().map(|library| library.root).collect(),
            protection_complete: complete,
        };
    }
    SteamRootDiscovery {
        state: SteamRootState::Absent,
        protected_roots: Vec::new(),
        protection_complete: true,
    }
}

pub fn steam_root_discovery() -> SteamRootDiscovery {
    discover_for_session(true)
}

pub fn steam_root_state() -> SteamRootState {
    discover_for_session(false).state
}

fn discover_for_session(protection: bool) -> SteamRootDiscovery {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map_or_else(
            || SteamRootDiscovery {
                state: SteamRootState::Unavailable(SteamRootProblem::Unreadable),
                protected_roots: Vec::new(),
                protection_complete: false,
            },
            |home| discover(Path::new(&home), protection),
        )
}

/// A new login needs exclusive ownership of the client, not an up-to-date
/// content library. With no client, stale manifests and an uninitialized
/// distribution launcher do not prevent opening unrelated local games.
pub fn verify_login_steam_stopped() -> Result<()> {
    if !gamescope_x86() {
        return Err(LauncherError::SteamActivityUnknown);
    }
    login_allowed(&discover_for_session(false), &crate::process::snapshot()?)
}

fn login_allowed(
    discovery: &SteamRootDiscovery,
    processes: &std::collections::BTreeMap<u32, crate::process::Process>,
) -> Result<()> {
    let usable = match discovery.state {
        SteamRootState::Absent | SteamRootState::Ready(_) => true,
        SteamRootState::Unavailable(SteamRootProblem::Uninitialized) => {
            discovery.protection_complete
        }
        SteamRootState::Unavailable(_) => false,
    };
    if !usable {
        return Err(LauncherError::SteamActivityUnknown);
    }
    if processes.values().any(|process| {
        !process.dead()
            && (crate::steam::main_candidate(process) || crate::steam::steam_helper(process))
    }) {
        return Err(LauncherError::SteamBusy);
    }
    verify_native_game_activity(processes, None)
}

pub fn verify_session_steam_idle() -> Result<()> {
    let state = steam_root_state();
    if !gamescope_x86() {
        return match state {
            SteamRootState::Absent => Ok(()),
            SteamRootState::Ready(root) => crate::steam::verify_idle(root.path()),
            SteamRootState::Unavailable(_) => Err(LauncherError::SteamActivityUnknown),
        };
    }
    let processes = crate::process::snapshot()?;
    let mut clients = processes
        .values()
        .filter(|process| crate::steam::main_candidate(process));
    let main = clients.next();
    if clients.next().is_some()
        || (main.is_none() && processes.values().any(crate::steam::steam_helper))
    {
        return Err(LauncherError::SteamActivityUnknown);
    }
    match state {
        SteamRootState::Ready(root) => {
            if let Some(main) = main {
                #[cfg(target_os = "linux")]
                if !crate::steam::native_client_running(&root, main) {
                    return Err(LauncherError::SteamActivityUnknown);
                }
                #[cfg(not(target_os = "linux"))]
                return Err(LauncherError::SteamActivityUnknown);
            }
            verify_native_game_activity(&processes, main.map(|process| process.identity))?;
            crate::steam::verify_idle(root.path())
        }
        SteamRootState::Absent if main.is_none() => verify_native_game_activity(&processes, None),
        _ => Err(LauncherError::SteamActivityUnknown),
    }
}

/// Activity can block a maintenance action even when process ownership cannot
/// be proved. A game in the SteamRT3 host service's tree need not descend from
/// the client, and a non-store shortcut may expose only a 64-bit SteamGameId.
pub(crate) fn verify_native_game_activity(
    processes: &std::collections::BTreeMap<u32, crate::process::Process>,
    client: Option<crate::ProcessIdentity>,
) -> Result<()> {
    verify_native_game_activity_except(processes, client, &[])
}

fn verify_native_game_activity_except(
    processes: &std::collections::BTreeMap<u32, crate::process::Process>,
    client: Option<crate::ProcessIdentity>,
    planned_members: &[crate::ProcessIdentity],
) -> Result<()> {
    let game = processes.values().any(|process| {
        !process.dead()
            && Some(process.identity) != client
            && !planned_members.contains(&process.identity)
            && crate::process::environment(process).is_some_and(|env| {
                let is_uuid = |key| {
                    env.get(key)
                        .is_some_and(|value| uuid::Uuid::parse_str(value).is_ok())
                };
                let run = is_uuid(crate::process::GAME_TOKEN);
                let local = run
                    && is_uuid(crate::game::INSTALL_TOKEN)
                    && env.get(crate::process::STEAM_TOKEN).is_none();
                let managed_steam = run && env.get(crate::process::STEAM_TOKEN).is_some();
                !local
                    && (managed_steam
                        || env
                            .get("SteamAppId")
                            .is_some_and(|id| crate::app_id(id).is_ok())
                        || env
                            .get("SteamGameId")
                            .and_then(|id| id.parse::<u64>().ok())
                            .is_some_and(|id| id != 0)
                        || env
                            .get("STEAM_COMPAT_APP_ID")
                            .is_some_and(|id| crate::app_id(id).is_ok()))
            })
    });
    if game {
        Err(LauncherError::SteamActiveGame)
    } else {
        Ok(())
    }
}

/// Read-only switch preflight. Exemptions describe exact game members and
/// manifest IDs already covered by a plan. They confer no lifetime authority.
pub fn verify_switch_steam(
    lease: Option<&crate::SteamClientLease>,
    planned_apps: &[u32],
    planned_members: &[crate::ProcessIdentity],
) -> Result<()> {
    let processes = crate::process::snapshot()?;
    let Some(lease) = lease else {
        return login_allowed(&discover_for_session(false), &processes);
    };
    let mut clients = processes
        .values()
        .filter(|p| crate::steam::main_candidate(p));
    if clients.next().is_none_or(|p| p.identity != lease.client)
        || clients.next().is_some()
        || steam_root_state().ready() != Some(&lease.root)
    {
        return Err(LauncherError::SteamExternalClient);
    }
    verify_native_game_activity_except(&processes, Some(lease.client), planned_members)?;
    crate::steam::verify_idle_except(lease.root.path(), planned_apps)
}

pub(crate) fn native_client_binary(root: &SteamRoot, executable: Option<&Path>) -> bool {
    executable
        .and_then(|path| path.strip_prefix(root.path()).ok())
        .is_some_and(|relative| {
            relative == Path::new("steamrt64/steam") || relative == Path::new("ubuntu12_32/steam")
        })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn protection_retains_offline_library_and_alias_without_proving_game_absence() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".local/share/Steam");
        let local = home.path().join("other");
        let alias = home.path().join("other-alias");
        let offline = home.path().join("offline-volume");
        fs::create_dir_all(root.join("steamapps")).unwrap();
        fs::create_dir_all(local.join("steamapps")).unwrap();
        std::os::unix::fs::symlink(&local, &alias).unwrap();
        fs::write(
            root.join("steamapps/libraryfolders.vdf"),
            format!(
                "\"libraryfolders\" {{ \"0\" \"{}\" \"1\" \"{}\" \"2\" \"{}\" }}",
                root.display(),
                alias.display(),
                offline.display(),
            ),
        )
        .unwrap();
        let found = native_discovery(home.path(), None, true, true);
        assert!(found.protection_complete);
        assert!(found.protected_roots.contains(&alias));
        assert!(found.protected_roots.contains(&local));
        assert!(found.protected_roots.contains(&offline));
        assert!(!catalogue::library_roots(&root).1);
    }

    #[test]
    fn steam_activity_covers_non_store_games_outside_the_main_tree() {
        use std::{
            io::{BufRead, BufReader},
            process::{Command, Stdio},
        };
        for (local, steam_session, expected) in [
            (false, false, Err(LauncherError::SteamActiveGame)),
            (true, false, Ok(())),
            (false, true, Err(LauncherError::SteamActiveGame)),
        ] {
            let mut command = Command::new("/bin/bash");
            command
                .args(["-c", "echo ready; read -r quit"])
                .env_remove("SteamAppId")
                .env_remove("STEAM_COMPAT_APP_ID")
                .env("SteamGameId", "13851014806852771840")
                .env_remove(crate::process::GAME_TOKEN)
                .env_remove(crate::process::STEAM_TOKEN)
                .env_remove(crate::game::INSTALL_TOKEN)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped());
            if local || steam_session {
                command.env(crate::process::GAME_TOKEN, uuid::Uuid::new_v4().to_string());
            }
            if local {
                command.env(crate::game::INSTALL_TOKEN, uuid::Uuid::new_v4().to_string());
            }
            if steam_session {
                command
                    .env(
                        crate::process::STEAM_TOKEN,
                        uuid::Uuid::new_v4().to_string(),
                    )
                    .env_remove("SteamGameId");
            }
            let mut child = command.spawn().unwrap();
            let mut output = BufReader::new(child.stdout.take().unwrap());
            let mut line = String::new();
            output.read_line(&mut line).unwrap();
            assert_eq!(line, "ready\n");
            let process = crate::process::info(child.id()).unwrap();
            let census = std::collections::BTreeMap::from([(child.id(), process)]);
            assert_eq!(verify_native_game_activity(&census, None), expected);
            drop(child.stdin.take());
            child.wait().unwrap();
        }
    }

    use std::os::unix::fs::symlink;

    fn setup(root: &Path) {
        fs::create_dir_all(root.join("steamapps")).unwrap();
        fs::write(
            root.join("steamapps/libraryfolders.vdf"),
            format!(
                "\"libraryfolders\" {{ \"0\" {{ \"path\" \"{}\" }} }}",
                root.display()
            ),
        )
        .unwrap();
    }

    #[test]
    fn native_discovery_retains_both_roots_during_conflict_and_follows_the_verified_alias() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let xdg = home.join("xdg data");
        let previous = home.join(".local/share/Steam");
        let current = xdg.join("Steam");
        let config = home.join(".steam");
        fs::create_dir(&config).unwrap();
        assert_eq!(
            native_discovery(home, Some(&xdg), false, true).state,
            SteamRootState::Absent
        );
        setup(&current);
        symlink(&current, config.join("root")).unwrap();
        symlink(&current, config.join("steam")).unwrap();
        let root = native_discovery(home, Some(&xdg), true, true)
            .state
            .ready()
            .unwrap()
            .clone();
        assert_eq!(root.path(), current);
        setup(&previous);
        let result = native_discovery(home, Some(&xdg), true, true);
        assert_eq!(
            result.state,
            SteamRootState::Unavailable(SteamRootProblem::Ambiguous)
        );
        assert!(result.protected_roots.contains(&previous));
        assert!(result.protected_roots.contains(&current));
        assert!(result.protected_roots.contains(&config.join("root")));
        fs::remove_file(config.join("root")).unwrap();
        symlink(home.join("unmounted"), config.join("root")).unwrap();
        fs::rename(&previous, home.join("inactive")).unwrap();
        let failed = native_discovery(home, Some(&xdg), true, true);
        assert_eq!(
            failed.state,
            SteamRootState::Unavailable(SteamRootProblem::Unreadable)
        );
        assert!(!failed.protection_complete);
        assert!(failed.protected_roots.contains(&current));
    }

    #[test]
    fn a_launcher_alone_does_not_block_login_but_broken_data_and_clients_do() {
        let home = tempfile::tempdir().unwrap();
        let check = |processes: &_| {
            login_allowed(&native_discovery(home.path(), None, true, false), processes)
        };
        let empty = std::collections::BTreeMap::new();
        assert_eq!(check(&empty), Ok(()));
        let mut running = crate::process::info(std::process::id()).unwrap();
        for name in ["steam", "steamwebhelper"] {
            running.comm = name.into();
            assert_eq!(
                check(&std::collections::BTreeMap::from([(
                    running.identity.pid,
                    running.clone()
                )])),
                Err(LauncherError::SteamBusy)
            );
        }
        let root = home.path().join(".local/share/Steam");
        std::fs::create_dir_all(&root).unwrap();
        assert_eq!(check(&empty), Err(LauncherError::SteamActivityUnknown));
        std::fs::create_dir(root.join("steamapps")).unwrap();
        assert_eq!(check(&empty), Ok(()));
        std::fs::create_dir(home.path().join(".steam")).unwrap();
        std::os::unix::fs::symlink("missing", home.path().join(".steam/root")).unwrap();
        assert_eq!(check(&empty), Err(LauncherError::SteamActivityUnknown));
    }

    #[test]
    fn native_discovery_does_not_treat_inaccessible_or_replaced_data_as_absent() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let data = home.join(".local/share/Steam");
        assert_eq!(
            native_discovery(home, None, true, true).state,
            SteamRootState::Unavailable(SteamRootProblem::Uninitialized)
        );
        setup(&data);
        let original = SteamRoot::capture(&data).unwrap();
        fs::rename(&data, home.join("old")).unwrap();
        setup(&data);
        assert_ne!(SteamRoot::capture(&data).unwrap(), original);
        assert_eq!(
            native_discovery(home, Some(Path::new("relative")), true, true).state,
            SteamRootState::Unavailable(SteamRootProblem::Unreadable)
        );
    }
}
