use crate::{
    catalogue::{self, Manifest},
    process::{self, ProcessEvidence, ProcessSnapshot, RunIdentity, GAME_TOKEN},
    read_bounded, regular_file, LauncherError, Result,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom},
    path::{Component, Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
};
use uuid::Uuid;

pub(crate) const INSTALL_TOKEN: &str = "WDECK_INSTALL_ID";
const PROTON: &str = "Proton 11.0 (ARM64)";
const SLR4: &str = "SteamLinuxRuntime_4-arm64";

#[cfg(target_os = "linux")]
pub mod banana;
#[cfg(target_os = "linux")]
mod projection;
mod runtime;
pub use runtime::{
    resolve_runtime_choice, runtime_diagnostic, RuntimeCandidate, RuntimeChoice, RuntimeDiagnostic,
    RuntimeProblem,
};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Runner {
    Native,
    #[cfg(target_os = "linux")]
    BananaNative(Box<banana::Game>),
    Java {
        executable: PathBuf,
    },
    ProtonArm64 {
        steam_root: PathBuf,
    },
    ProtonX86 {
        steam_root: PathBuf,
    },
}

impl Runner {
    pub fn proton_for_current_session(steam_root: PathBuf) -> Self {
        if crate::gamescope_x86() {
            Self::ProtonX86 { steam_root }
        } else {
            Self::ProtonArm64 { steam_root }
        }
    }
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
pub struct LaunchSpec {
    pub install_id: Uuid,
    pub install_root: PathBuf,
    pub working_dir: Option<PathBuf>,
    pub entry: PathBuf,
    #[serde(default)]
    pub args: Vec<String>,
    pub locale: Option<String>,
    pub prefix_root: PathBuf,
    pub runner: Runner,
    pub expected_runtime: Option<RuntimeFingerprint>,
    /// A previously created, writable, empty cgroup-v2 leaf under /sys/fs/cgroup.
    pub cgroup: Option<PathBuf>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RuntimeFingerprint {
    pub proton_build: String,
    pub runtime_build: String,
    pub digest: String,
}

#[cfg(target_os = "linux")]
mod pad;

pub struct LaunchedGame {
    #[cfg(target_os = "linux")]
    gamepad: Option<pad::LocalPad>,
    #[cfg(target_os = "linux")]
    input_wrapper: bool,
    #[cfg(target_os = "linux")]
    _input_mount: Option<tempfile::TempPath>,
    nested_host: Option<PathBuf>,
    identity: RunIdentity,
    child: Child,
    prefix: Option<PathBuf>,
    _lock: Option<File>,
    #[cfg(target_os = "linux")]
    scope: Option<std::sync::Arc<crate::cgroup::OwnedScope>>,
}

/// Signal delivery is distinct from observing the end of the process tree.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EndDelivery {
    Complete,
    Partial,
}

impl LaunchedGame {
    /// Take the exclusive freezer handle for a directly launched game.
    /// Perform freezer operations on a worker, where membership can be verified.
    #[cfg(target_os = "linux")]
    pub fn freezer(&self) -> Option<crate::GameFreezer> {
        if self.is_nested() {
            return None;
        }
        crate::GameFreezer::claim(self.resources()?.0, self.identity.clone())
    }

    #[cfg(target_os = "linux")]
    pub fn resources(&self) -> Option<crate::ResourceGroup> {
        let group = self.identity.dedicated_cgroup.as_ref()?;
        if self.identity.cgroup.as_ref() != Some(group) {
            return None;
        }
        self.scope.clone().map(crate::ResourceGroup)
    }

    pub fn is_nested(&self) -> bool {
        self.nested_host.is_some()
    }

    pub fn nested_windows(&self) -> Result<crate::nested::NestedWindows> {
        let host = self
            .nested_host
            .as_ref()
            .ok_or(LauncherError::GraphicsUnavailable)?;
        crate::nested::windows(&self.identity, host)
    }
    pub fn identity(&self) -> &RunIdentity {
        &self.identity
    }

    pub fn processes(&self) -> Result<Vec<ProcessEvidence>> {
        self.identity.processes()
    }

    pub fn processes_in(&self, snapshot: &ProcessSnapshot) -> Vec<ProcessEvidence> {
        snapshot.processes(&self.identity)
    }

    pub fn prefix(&self) -> Option<&Path> {
        self.prefix.as_deref()
    }

    /// Whether this launch currently has at least one revalidated, signalable
    /// process in its own delegated scope. Check again when acting.
    pub fn can_terminate(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.termination_targets(None)
                .is_ok_and(|(_, targets)| !targets.is_empty())
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    /// End only the verified game members through pinned pidfds. The host
    /// and compositor of a nested launch must be allowed to reap the game.
    /// An error means that authorization failed or no target was reached.
    pub fn terminate_owned(&self, deadline: std::time::Instant) -> Result<EndDelivery> {
        self.terminate_owned_checked(deadline, || true)
    }

    pub fn terminate_owned_checked(
        &self,
        deadline: std::time::Instant,
        authorize: impl FnOnce() -> bool,
    ) -> Result<EndDelivery> {
        #[cfg(target_os = "linux")]
        {
            if std::time::Instant::now() >= deadline {
                return Err(LauncherError::ProcessUnavailable);
            }
            let (group, targets) = self.termination_targets(Some(deadline))?;
            let scope = self
                .scope
                .as_ref()
                .ok_or(LauncherError::CgroupUnavailable)?;
            let _thawed = scope.lock_thawed()?;
            if !authorize() {
                return Err(LauncherError::ProcessUnavailable);
            }
            process::deliver_termination(&group, targets, deadline)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (deadline, authorize);
            Err(LauncherError::CgroupUnavailable)
        }
    }

    #[cfg(target_os = "linux")]
    fn termination_targets(
        &self,
        deadline: Option<std::time::Instant>,
    ) -> Result<(String, Vec<process::TerminationTarget>)> {
        let scope = self
            .scope
            .as_ref()
            .ok_or(LauncherError::CgroupUnavailable)?;
        stable_targets(
            deadline
                .filter(|_| !self.is_nested())
                .map(|end| (self.identity.root, end)),
            || scope.members(&self.identity),
            |group, members| {
                let nested = self
                    .is_nested()
                    .then(|| self.nested_windows())
                    .transpose()?;
                let targets = process::termination_targets(
                    &self.identity,
                    group,
                    members,
                    nested.as_ref().map(|n| n.owners.as_slice()),
                )?;
                if let Some(before) = nested {
                    if before != self.nested_windows()? {
                        return Err(LauncherError::ProcessUnavailable);
                    }
                }
                Ok(targets)
            },
        )
    }

    pub fn try_wait(&mut self) -> Result<Option<ExitStatus>> {
        self.child
            .try_wait()
            .map_err(|_| LauncherError::ProcessUnavailable)
    }

    pub fn wait(&mut self) -> Result<ExitStatus> {
        self.child
            .wait()
            .map_err(|_| LauncherError::ProcessUnavailable)
    }
}

// A timer that expired while frozen can replace several short-lived helpers
// on thaw. Only a direct stop may retry, once, before any signal is sent.
#[cfg(target_os = "linux")]
fn stable_targets<T>(
    mut retry: Option<(process::ProcessIdentity, std::time::Instant)>,
    mut members: impl FnMut() -> Result<(String, std::collections::BTreeSet<u32>)>,
    mut resolve: impl FnMut(&str, &std::collections::BTreeSet<u32>) -> Result<T>,
) -> Result<(String, T)> {
    use std::time::{Duration, Instant};
    const SETTLE: Duration = Duration::from_millis(25);
    let (group, mut before) = members()?;
    loop {
        // A helper may disappear during the census or pidfd_open itself.
        let targets = match resolve(&group, &before) {
            Err(err) if retry.is_none() => return Err(err),
            result => result,
        };
        let (path, after) = members()?;
        if path != group {
            return Err(LauncherError::ProcessUnavailable);
        }
        if before == after {
            return targets.map(|targets| (group, targets));
        }
        drop(targets);
        let (root, deadline) = retry.take().ok_or(LauncherError::ProcessUnavailable)?;
        if !before.contains(&root.pid)
            || !after.contains(&root.pid)
            || deadline.saturating_duration_since(Instant::now()) <= SETTLE
        {
            return Err(LauncherError::ProcessUnavailable);
        }
        // Only the launch worker waits. A fresh census must independently
        // prove every member, with the same live root in the pinned scope.
        std::thread::sleep(SETTLE);
        let (path, fresh) = members()?;
        if path != group
            || !fresh.contains(&root.pid)
            || !process::same_process(root)
            || Instant::now() >= deadline
        {
            return Err(LauncherError::ProcessUnavailable);
        }
        before = fresh;
    }
}

struct ToolPaths {
    steam_root: PathBuf,
    proton: PathBuf,
    slr: PathBuf,
    fingerprint: RuntimeFingerprint,
}

pub fn resolve_runtime(steam_root: &Path) -> Result<RuntimeFingerprint> {
    if crate::gamescope_x86() {
        runtime::recommended_x86(steam_root)
    } else {
        resolve_tools(steam_root).map(|paths| paths.fingerprint)
    }
}

fn resolve_tools(steam_root: &Path) -> Result<ToolPaths> {
    let snapshot =
        catalogue::scan_manifests(steam_root).map_err(|_| LauncherError::RuntimeUnavailable)?;
    let select = |tool| {
        let mut candidates = snapshot
            .entries
            .iter()
            .filter(|manifest| manifest.directory == tool);
        let first = candidates.next().ok_or(LauncherError::RuntimeUnavailable)?;
        if candidates.next().is_some() {
            return Err(LauncherError::RuntimeUnavailable);
        }
        tool_installation(first)
    };
    let (proton_install, proton_build) = select(PROTON)?;
    let (slr_install, runtime_build) = select(SLR4)?;
    let proton = executable(&proton_install.join("proton"))?;
    let slr = executable(&slr_install.join("_v2-entry-point"))?;
    if !proton.starts_with(&proton_install) || !slr.starts_with(&slr_install) {
        return Err(LauncherError::RuntimeUnavailable);
    }
    let mut digest = Sha256::new();
    digest.update(b"wdeck-proton11-arm64-slr4\0");
    for build in [&proton_build, &runtime_build] {
        digest.update((build.len() as u32).to_le_bytes());
        digest.update(build);
    }
    for path in [
        &proton,
        &slr,
        &proton_install.join("version"),
        &slr_install.join("VERSIONS.txt"),
    ] {
        match read_bounded(path, 1024 * 1024) {
            Ok(data) => {
                digest.update((data.len() as u32).to_le_bytes());
                digest.update(data);
            }
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && path != &proton
                    && path != &slr =>
            {
                digest.update(0u32.to_le_bytes());
            }
            Err(_) => return Err(LauncherError::RuntimeUnavailable),
        }
    }
    let fingerprint = RuntimeFingerprint {
        proton_build,
        runtime_build,
        digest: format!("{:x}", digest.finalize()),
    };
    Ok(ToolPaths {
        steam_root: snapshot.root,
        proton,
        slr,
        fingerprint,
    })
}

fn tool_installation(manifest: &Manifest) -> Result<(PathBuf, String)> {
    if manifest.update_activity() || manifest.update_required() {
        return Err(LauncherError::RuntimeUpdating);
    }
    let install = manifest.ready().ok_or(LauncherError::RuntimeUnavailable)?;
    let build = install
        .build_id
        .filter(|id| id != "0")
        .ok_or(LauncherError::RuntimeUnavailable)?;
    Ok((install.path, build))
}

pub fn launch(spec: &LaunchSpec) -> Result<LaunchedGame> {
    launch_with(spec, None, &[], || Ok(()))
}

pub fn launch_nested(
    spec: &LaunchSpec,
    graphics: &wdeck_performance::LaunchGraphics,
    width: u32,
    height: u32,
) -> Result<LaunchedGame> {
    launch_with(
        spec,
        Some(crate::nested::Nested::probe(graphics, width, height)?),
        &[],
        || Ok(()),
    )
}

/// Check the mount and launch lease again after slow runtime discovery
/// and prefix preparation, immediately before the process is created.
pub fn launch_checked(
    spec: &LaunchSpec,
    graphics: &wdeck_performance::LaunchGraphics,
    width: u32,
    height: u32,
    check: impl FnOnce() -> Result<()>,
) -> Result<LaunchedGame> {
    launch_with_saves(spec, graphics, width, height, &[], check)
}

/// A projection produced by the installation-locked player store.
pub struct SaveMount<'a> {
    pub source: &'a Path,
    pub target: &'a Path,
    pub directory: bool,
}

fn validate_mounts(root: &Path, prefix: Option<&Path>, mounts: &[SaveMount<'_>]) -> Result<()> {
    check_mounts(root, prefix, mounts, None)
}

/// Check a prospective installation without creating a private copy, a
/// Proton prefix or mount points in the game tree.
pub fn preview_save_mounts(
    id: Uuid,
    root: &Path,
    prefix: Option<&Path>,
    mounts: &[SaveMount<'_>],
    owned_game: bool,
) -> Result<()> {
    check_mounts(root, prefix, mounts, Some(owned_game))?;
    #[cfg(target_os = "linux")]
    projection::build(id, root, mounts, true)?;
    #[cfg(not(target_os = "linux"))]
    if !mounts.is_empty() {
        return Err(LauncherError::SaveIsolation);
    }
    Ok(())
}

fn check_mounts(
    root: &Path,
    prefix: Option<&Path>,
    mounts: &[SaveMount<'_>],
    preview: Option<bool>,
) -> Result<()> {
    let mut targets = std::collections::BTreeSet::new();
    for mount in mounts {
        let under = |base: &Path| mount.target != base && mount.target.starts_with(base);
        if !(under(root) || prefix.is_some_and(under))
            || mount.source.starts_with(root)
            || prefix.is_some_and(|p| mount.source.starts_with(p))
            || mount.target.starts_with(mount.source)
            || !targets.insert(mount.target)
        {
            return Err(LauncherError::InvalidInstall);
        }
        for path in [mount.source, mount.target] {
            if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
                return Err(LauncherError::InvalidInstall);
            }
            if let Some(owned) = preview {
                if !path
                    .try_exists()
                    .map_err(|_| LauncherError::InvalidInstall)?
                {
                    // Only a missing suffix is allowed. An existing ancestor
                    // must be a real directory, never a dangling redirect.
                    let mut ancestor = path;
                    while matches!(fs::symlink_metadata(ancestor), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
                    {
                        ancestor = ancestor.parent().ok_or(LauncherError::InvalidInstall)?;
                    }
                    if !ancestor.is_dir()
                        || ancestor.canonicalize().ok().as_deref() != Some(ancestor)
                    {
                        return Err(LauncherError::InvalidInstall);
                    }
                    // In-place registrations may already have a private-only
                    // slot or directory visible under a projected loose parent.
                    if path == mount.target
                        && under(root)
                        && !owned
                        && !mounts.iter().any(|m| {
                            !m.directory && m.target.parent() == path.parent() && m.target.is_file()
                        })
                    {
                        return Err(LauncherError::InvalidInstall);
                    }
                    continue;
                }
            }
            if path.canonicalize().ok().as_deref() != Some(path)
                || !(if mount.directory {
                    path.is_dir()
                } else {
                    path.is_file()
                })
            {
                return Err(LauncherError::InvalidInstall);
            }
        }
    }
    if targets
        .iter()
        .any(|path| path.ancestors().skip(1).any(|p| targets.contains(p)))
    {
        return Err(LauncherError::InvalidInstall);
    }
    Ok(())
}

pub fn launch_with_saves(
    spec: &LaunchSpec,
    graphics: &wdeck_performance::LaunchGraphics,
    width: u32,
    height: u32,
    mounts: &[SaveMount<'_>],
    check: impl FnOnce() -> Result<()>,
) -> Result<LaunchedGame> {
    let nested = if *graphics == Default::default() {
        None
    } else {
        Some(crate::nested::Nested::probe(graphics, width, height)?)
    };
    launch_with(spec, nested, mounts, check)
}

// Pin the file before entering a user namespace. A child inside the input
// sandbox may no longer open the session's /proc/<pid>/fd, and a nested
// compositor can close inherited FDs. Only fixed shell code runs here.
#[cfg(target_os = "linux")]
fn bwrap_command(path: &Path, mounts: &[&str], input: Option<(&File, &Path)>) -> Command {
    use std::os::fd::AsRawFd;
    if let Some((file, target)) = input {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-ec", r#"exec 8<"$1"; shift; exec "$@""#, "wdeck-input"])
            .arg(format!(
                "/proc/{}/fd/{}",
                std::process::id(),
                file.as_raw_fd()
            ))
            .arg(path)
            .args(mounts)
            .args(["--ro-bind-fd", "8"])
            .arg(target);
        cmd
    } else {
        let mut cmd = Command::new(path);
        cmd.args(mounts);
        cmd
    }
}

fn launch_with(
    spec: &LaunchSpec,
    nested: Option<crate::nested::Nested>,
    mounts: &[SaveMount<'_>],
    check: impl FnOnce() -> Result<()>,
) -> Result<LaunchedGame> {
    if spec.install_id.is_nil() || !spec.install_root.is_absolute() {
        return Err(LauncherError::InvalidInstall);
    }
    let run_id = Uuid::new_v4();
    let root = spec
        .install_root
        .canonicalize()
        .ok()
        .filter(|path| path.is_dir())
        .ok_or(LauncherError::InvalidInstall)?;
    let entry = inside_install(&root, &spec.entry, LauncherError::InvalidEntry)?;
    if !entry.is_file() {
        return Err(LauncherError::InvalidEntry);
    }
    let working_dir = match &spec.working_dir {
        Some(dir) => inside_install(&root, dir, LauncherError::InvalidWorkingDirectory)?,
        None => entry
            .parent()
            .ok_or(LauncherError::InvalidWorkingDirectory)?
            .to_owned(),
    };
    if !working_dir.is_dir() {
        return Err(LauncherError::InvalidWorkingDirectory);
    }
    if spec.args.len() > 256
        || spec
            .args
            .iter()
            .any(|arg| arg.contains('\0') || arg.len() > 8192)
        || spec.args.iter().map(String::len).sum::<usize>() > 64 * 1024
    {
        return Err(LauncherError::InvalidArguments);
    }
    if let Some(locale) = spec.locale.as_deref() {
        if locale.is_empty()
            || locale.len() > 32
            || !locale.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'@')
            })
        {
            return Err(LauncherError::InvalidLocale);
        }
    }
    #[cfg(target_os = "linux")]
    let input_wrapper =
        std::env::var_os("WDECK_MANAGED").as_deref() == Some(std::ffi::OsStr::new("1"));
    #[cfg(target_os = "linux")]
    let mut input_mount = None;
    let mut prefix = None;
    let mut lock = None;
    let mut runtime = None;
    let mut x86_tools = None;
    let mut command = match &spec.runner {
        #[cfg(target_os = "linux")]
        Runner::BananaNative(game) => {
            if !spec.args.is_empty() || spec.working_dir.is_some() || spec.locale.is_some() {
                return Err(LauncherError::InvalidArguments);
            }
            if input_wrapper {
                // Only the outer mount namespace sees the pinned file here.
                // Keep the empty mountpoint alive until the game exits.
                input_mount = Some(
                    tempfile::Builder::new()
                        .prefix(".wdeck-input-")
                        .tempfile_in("/tmp")
                        .map_err(|_| LauncherError::LaunchFailed)?
                        .into_temp_path(),
                );
            }
            let (command, file) = game.launch(&entry, input_mount.as_deref())?;
            lock = Some(file);
            command
        }
        Runner::Native => {
            let executable = executable(&entry).map_err(|_| LauncherError::InvalidEntry)?;
            Command::new(executable)
        }
        Runner::Java { executable: java } => {
            // The JAR's absolute path follows -jar as a single argument.
            if !entry
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("jar"))
            {
                return Err(LauncherError::InvalidEntry);
            }
            let mut command = Command::new(executable(java)?);
            command.arg("-jar").arg(&entry);
            command
        }
        Runner::ProtonArm64 { steam_root } | Runner::ProtonX86 { steam_root } => {
            let x86 = matches!(spec.runner, Runner::ProtonX86 { .. });
            if x86 {
                if !crate::gamescope_x86()
                    && !cfg!(all(test, target_os = "linux", target_arch = "x86_64"))
                {
                    return Err(LauncherError::RuntimeUnavailable);
                }
            } else if !cfg!(target_arch = "aarch64") && !cfg!(test) {
                return Err(LauncherError::RuntimeUnavailable);
            }
            if !regular_file(&entry).is_ok_and(|file| windows_executable(&file)) {
                return Err(LauncherError::InvalidEntry);
            }
            let tools = if x86 {
                let root = crate::SteamRoot::capture(steam_root)
                    .map_err(|_| LauncherError::RuntimeUnavailable)?;
                if crate::gamescope_x86() && crate::steam_root_state().ready() != Some(&root) {
                    return Err(LauncherError::RuntimeChanged);
                }
                let tools = runtime::x86_for_launch(steam_root, spec.expected_runtime.as_ref())?;
                x86_tools = Some((root, tools.proton.clone(), tools.slr.clone()));
                tools
            } else {
                resolve_tools(steam_root)?
            };
            if spec
                .expected_runtime
                .as_ref()
                .is_some_and(|expected| *expected != tools.fingerprint)
            {
                return Err(LauncherError::RuntimeChanged);
            }
            let (directory, prefix_lock) = prepare_prefix(&spec.prefix_root, spec.install_id)?;
            let tool_paths = std::env::join_paths([
                tools
                    .proton
                    .parent()
                    .ok_or(LauncherError::RuntimeUnavailable)?,
                tools
                    .slr
                    .parent()
                    .ok_or(LauncherError::RuntimeUnavailable)?,
            ])
            .map_err(|_| LauncherError::RuntimeUnavailable)?;
            let cache = private_subdirectory(&directory, ".cache")?;
            let mut command = Command::new(&tools.slr);
            if let Some(locale) = spec.locale.as_deref() {
                if let Some(path) =
                    crate::locale::prepare(&tools.slr, &cache, &tools.fingerprint.digest, locale)?
                {
                    command.env("LOCPATH", path);
                }
            }
            command
                .arg("--verb=waitforexitandrun")
                .arg("--")
                .arg(&tools.proton)
                .arg("waitforexitandrun")
                .arg(&entry)
                .env("STEAM_COMPAT_TOOL_PATHS", tool_paths)
                .env("STEAM_COMPAT_CLIENT_INSTALL_PATH", &tools.steam_root)
                .env("STEAM_COMPAT_INSTALL_PATH", &root)
                .env("STEAM_COMPAT_DATA_PATH", &directory)
                .env("XDG_CACHE_HOME", cache);
            prefix = Some(directory);
            lock = Some(prefix_lock);
            runtime = Some(tools.fingerprint);
            command
        }
    };
    command.args(&spec.args);
    let nested_host = if let Some(nested) = nested {
        let host = crate::nested::host_program()?;
        command = nested.wrap(&host, command);
        Some(host)
    } else {
        None
    };
    let pfx = prefix.as_ref().map(|p| p.join("pfx"));
    #[cfg(not(target_os = "linux"))]
    if !mounts.is_empty() {
        return Err(LauncherError::InvalidInstall);
    }
    #[cfg(target_os = "linux")]
    let gamepad = if input_wrapper || !mounts.is_empty() {
        let pad = input_wrapper.then(pad::LocalPad::create).flatten();
        command = pad::isolate(
            command,
            pad.as_ref().map(|p| p.device.node()),
            lock.as_ref().zip(input_mount.as_deref()),
            input_wrapper,
            projection::plan(spec.install_id, &root, mounts)
                .map_err(|_| LauncherError::SaveIsolation)?,
        )?;
        pad
    } else {
        None
    };
    sanitize_environment(&mut command);
    command
        .current_dir(working_dir)
        .env_remove(crate::process::STEAM_TOKEN)
        .env(GAME_TOKEN, run_id.to_string())
        .env(INSTALL_TOKEN, spec.install_id.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(locale) = &spec.locale {
        command
            .env("LANG", locale)
            .env("LC_ALL", locale)
            .env_remove("LANGUAGE");
    }
    #[cfg(target_os = "linux")]
    let scope = crate::cgroup::configure_scope(
        &mut command,
        spec.cgroup.as_deref(),
        std::env::var_os("WDECK_MANAGED").as_deref() == Some(std::ffi::OsStr::new("1")),
        run_id,
    )?;
    #[cfg(not(target_os = "linux"))]
    if spec.cgroup.is_some() {
        return Err(LauncherError::CgroupUnavailable);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    if let Some((root, proton, slr)) = &x86_tools {
        let tools = runtime::x86_for_launch(root.path(), runtime.as_ref())?;
        if tools.proton != *proton || tools.slr != *slr {
            return Err(LauncherError::RuntimeChanged);
        }
    }
    check()?;
    if let Some((root, _, _)) = x86_tools {
        if crate::SteamRoot::capture(root.path()).as_ref().ok() != Some(&root)
            || (crate::gamescope_x86() && crate::steam_root_state().ready() != Some(&root))
        {
            return Err(LauncherError::RuntimeChanged);
        }
    }
    validate_mounts(&root, pfx.as_deref(), mounts).map_err(|_| LauncherError::SaveIsolation)?;
    let mut child = command.spawn().map_err(|_| LauncherError::LaunchFailed)?;
    drop(command);
    #[cfg(target_os = "linux")]
    let (delegated, owned_scope) = scope.map_or((None, None), |scope| scope.finish());
    #[cfg(not(target_os = "linux"))]
    let delegated = None;
    let Some(initial) = process::info(child.id()) else {
        let _ = child.try_wait();
        return Err(LauncherError::ProcessUnavailable);
    };
    let identity = RunIdentity {
        run_id,
        install_id: spec.install_id,
        root: initial.identity,
        process_group: initial.pgrp,
        cgroup: initial.cgroup,
        dedicated_cgroup: delegated,
        runtime,
    };
    Ok(LaunchedGame {
        #[cfg(target_os = "linux")]
        gamepad,
        #[cfg(target_os = "linux")]
        input_wrapper,
        #[cfg(target_os = "linux")]
        _input_mount: input_mount,
        nested_host,
        identity,
        child,
        prefix,
        _lock: lock,
        #[cfg(target_os = "linux")]
        scope: owned_scope.map(std::sync::Arc::new),
    })
}

fn inside_install(root: &Path, relative: &Path, error: LauncherError) -> Result<PathBuf> {
    if relative
        .components()
        .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
    {
        return Err(error);
    }
    root.join(relative)
        .canonicalize()
        .ok()
        .filter(|path| path.starts_with(root))
        .ok_or(error)
}

pub(crate) fn executable(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute() {
        return Err(LauncherError::RuntimeUnavailable);
    }
    let path = path
        .canonicalize()
        .map_err(|_| LauncherError::RuntimeUnavailable)?;
    let metadata = path
        .metadata()
        .map_err(|_| LauncherError::RuntimeUnavailable)?;
    if !metadata.is_file() {
        return Err(LauncherError::RuntimeUnavailable);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return Err(LauncherError::RuntimeUnavailable);
        }
    }
    Ok(path)
}

/// Validate the image in an already opened file using the Proton launch rules.
pub fn windows_executable(mut file: &File) -> bool {
    let mut check = || -> Option<bool> {
        file.rewind().ok()?;
        let mut dos = [0; 64];
        file.read_exact(&mut dos).ok()?;
        if &dos[..2] != b"MZ" {
            return Some(false);
        }
        let pe = u32::from_le_bytes(dos[60..].try_into().ok()?);
        if !(64..=16 * 1024 * 1024).contains(&pe) {
            return Some(false);
        }
        file.seek(SeekFrom::Start(u64::from(pe))).ok()?;
        let mut header = [0; 24];
        file.read_exact(&mut header).ok()?;
        let machine = u16::from_le_bytes(header[4..6].try_into().ok()?);
        let flags = u16::from_le_bytes(header[22..24].try_into().ok()?);
        Some(
            &header[..4] == b"PE\0\0"
                && matches!(machine, 0x14c | 0x8664)
                && flags & 2 != 0
                && flags & 0x2000 == 0,
        )
    };
    check().unwrap_or(false)
}

fn prepare_prefix(root: &Path, id: Uuid) -> Result<(PathBuf, File)> {
    if !root.is_absolute() {
        return Err(LauncherError::PrefixUnavailable);
    }
    let mut create = fs::DirBuilder::new();
    create.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        create.mode(0o700);
    }
    create
        .create(root)
        .map_err(|_| LauncherError::PrefixUnavailable)?;
    let root = root
        .canonicalize()
        .map_err(|_| LauncherError::PrefixUnavailable)?;
    let id = id.to_string();
    let directory = private_subdirectory(&root, &id)?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let lock = options
        .open(directory.join(".wdeck-use"))
        .map_err(|_| LauncherError::PrefixUnavailable)?;
    if !lock.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return Err(LauncherError::PrefixUnavailable);
    }
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EWOULDBLOCK) {
                return Err(LauncherError::InstallBusy);
            }
            return Err(LauncherError::PrefixUnavailable);
        }
    }
    if process::snapshot()?.values().any(|process| {
        !process.dead()
            && process::environment(process).is_some_and(|env| env.matches(INSTALL_TOKEN, &id))
    }) {
        return Err(LauncherError::InstallBusy);
    }
    Ok((directory, lock))
}

fn private_subdirectory(root: &Path, name: &str) -> Result<PathBuf> {
    let directory = root.join(name);
    let mut create = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        create.mode(0o700);
    }
    if let Err(error) = create.create(&directory) {
        if error.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(LauncherError::PrefixUnavailable);
        }
    }
    if !fs::symlink_metadata(&directory).is_ok_and(|meta| meta.is_dir()) {
        return Err(LauncherError::PrefixUnavailable);
    }
    Ok(directory)
}

pub(crate) fn sanitize_environment(command: &mut Command) {
    let keys: Vec<_> = std::env::vars_os()
        .map(|(key, _)| key)
        .chain(command.get_envs().map(|(key, _)| key.to_owned()))
        .collect();
    for key in keys {
        let Some(name) = key.to_str() else {
            continue;
        };
        if name.starts_with("WAYLAND_")
            || name.starts_with("GAMESCOPE_")
            || name.starts_with("gamescope_")
            || matches!(
                name,
                "ENABLE_GAMESCOPE_WSI"
                    | "SWAYSOCK"
                    | "MIR_SOCKET"
                    | "HYPRLAND_INSTANCE_SIGNATURE"
                    | "I3SOCK"
                    | "GNOME_SHELL_SESSION_MODE"
            )
        {
            command.env_remove(key);
        } else if name.starts_with("STEAM")
            || name.starts_with("Steam")
            || name.starts_with("WDECK_")
            || name.starts_with("PROTON_")
            || name.starts_with("PRESSURE_VESSEL_")
            || matches!(
                name,
                "WINEPREFIX" | "WINESERVER" | "WINELOADER" | "LD_PRELOAD" | "LD_AUDIT" | "LOCPATH"
            )
        {
            // Preserve only the Proton paths explicitly set on this launch command.
            let explicitly_set = command
                .get_envs()
                .any(|(existing, value)| existing == key && value.is_some());
            if !explicitly_set {
                command.env_remove(key);
            }
        }
    }
    configure_x11(command);
}

/// Keep tracked windows on the session's X display. The Gamescope Wayland
/// socket belongs to the compositor and is not a full desktop endpoint.
pub fn configure_x11(command: &mut Command) {
    command
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("WAYLAND_SOCKET")
        .env_remove("GAMESCOPE_WAYLAND_DISPLAY")
        .env("SDL_VIDEODRIVER", "x11")
        .env("GDK_BACKEND", "x11")
        .env("QT_QPA_PLATFORM", "xcb")
        .env("CLUTTER_BACKEND", "x11")
        .env("MOZ_ENABLE_WAYLAND", "0")
        .env("ELECTRON_OZONE_PLATFORM_HINT", "x11")
        .env("XDG_SESSION_TYPE", "x11");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(target_os = "linux")]
    fn save_mounts_reject_links_wrong_types_and_overlapping_targets() -> std::io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("game");
        let dir = root.join("save");
        let file = dir.join("one.sav");
        let link = root.join("redirect");
        let player = tmp.path().join("player");
        fs::create_dir_all(&dir)?;
        fs::create_dir(&player)?;
        fs::write(&file, b"")?;
        let single = player.join("single");
        fs::write(&single, b"")?;
        std::os::unix::fs::symlink(&dir, &link)?;
        let folder = |target| SaveMount {
            source: &player,
            target,
            directory: true,
        };
        let slot = || SaveMount {
            source: &single,
            target: &file,
            directory: false,
        };
        validate_mounts(&root, None, &[folder(&dir)]).unwrap();
        validate_mounts(&root, None, &[slot()]).unwrap();
        for target in [&file, &root, &link, &player] {
            assert!(validate_mounts(&root, None, &[folder(target)]).is_err());
        }
        assert!(validate_mounts(&root, None, &[slot(), folder(&dir)]).is_err());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires /usr/bin/bwrap and enabled unprivileged user namespaces"]
    fn native_private_saves_survive_relaunch_without_changing_imported_files() -> std::io::Result<()>
    {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("game");
        let id = Uuid::new_v4();
        let player_root = tmp.path().join(id.to_string()).join("player/game");
        let player = player_root.join("save data");
        let loose = player_root.join("Save01.dat");
        let original = root.join("Save01.dat");
        let dest = root.join("save data");
        fs::create_dir_all(&dest)?;
        fs::create_dir_all(&player)?;
        fs::write(&loose, b"local")?;
        fs::write(&original, b"seed")?;
        for i in 0..513 {
            fs::write(root.join(format!("asset-{i}")), b"game")?;
        }
        fs::write(root.join("resource"), b"asset")?;
        fs::write(root.join("excluded.sav"), b"untouched")?;
        fs::write(dest.join("slot"), b"seed")?;
        fs::write(player.join("slot"), b"local")?;
        let script = root.join("play");
        fs::write(
            &script,
            r#"#!/bin/sh
set -e
cd "$(dirname "$0")"
test "$(cat resource)" = asset
test "$(cat asset-512)" = game
test "$(cat excluded.sav)" = untouched
test "$(cat Save01.dat)" = "$1"
printf '%s' "$2" > save.tmp
mv save.tmp Save01.dat
cd "save data"
test "$(cat slot)" = "$1"
printf '%s' "$2" > new
mv new slot
"#,
        )?;
        fs::set_permissions(script, fs::Permissions::from_mode(0o700))?;
        let mut spec = LaunchSpec {
            install_id: id,
            install_root: root,
            working_dir: None,
            entry: "play".into(),
            args: vec![],
            locale: None,
            prefix_root: tmp.path().join("prefixes"),
            runner: Runner::Native,
            expected_runtime: None,
            cgroup: None,
        };
        for (before, after) in [("local", "play1"), ("play1", "play2")] {
            spec.args = vec![before.into(), after.into()];
            let mounts = [
                SaveMount {
                    source: &loose,
                    target: &original,
                    directory: false,
                },
                SaveMount {
                    source: &player,
                    target: &dest,
                    directory: true,
                },
            ];
            preview_save_mounts(id, &spec.install_root, None, &mounts, true).unwrap();
            let mut child = launch_with(&spec, None, &mounts, || Ok(())).unwrap();
            assert!(child.wait().unwrap().success());
            assert_eq!(fs::read_to_string(player.join("slot"))?, after);
            assert_eq!(fs::read(dest.join("slot"))?, b"seed");
            assert_eq!(fs::read_to_string(&loose)?, after);
            assert_eq!(fs::read(&original)?, b"seed");
            assert_eq!(fs::read(spec.install_root.join("resource"))?, b"asset");
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stop_rebuilds_the_entire_target_set_after_helper_turnover() {
        use std::time::{Duration, Instant};
        let root = process::inspect_process(std::process::id()).unwrap();
        for first_fails in [true, false] {
            let mut helpers = [2, 3, 4, 4].into_iter();
            let mut probes = 0;
            let (_, selected) = stable_targets(
                Some((root, Instant::now() + Duration::from_secs(3))),
                || {
                    Ok((
                        "game".into(),
                        [root.pid, root.pid + helpers.next().unwrap()].into(),
                    ))
                },
                |_, ids| {
                    probes += 1;
                    if probes == 1 && first_fails {
                        return Err(LauncherError::ProcessUnavailable);
                    }
                    Ok(ids.clone())
                },
            )
            .unwrap();
            assert_eq!(probes, 2);
            assert_eq!(selected, [root.pid, root.pid + 4].into());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stop_retry_is_bounded_to_a_live_root_in_the_original_scope() {
        use std::time::{Duration, Instant};
        let root = process::inspect_process(std::process::id()).unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        let live = Some((root, end));
        let mut reused = root;
        reused.start_ticks += 1;
        let a = ("game", [root.pid, root.pid + 1]);
        let b = ("game", [root.pid, root.pid + 2]);
        let foreign = ("other", b.1);
        let lost = ("game", [root.pid + 1, root.pid + 2]);
        for (retry, snapshots, expected_probes) in [
            (None, vec![a, b], 1),
            (Some((root, Instant::now())), vec![a, b], 1),
            (Some((reused, end)), vec![a, b, b], 1),
            (live, vec![a, foreign], 1),
            (live, vec![lost, a], 1),
            (live, vec![a, lost], 1),
            (live, vec![a, b, lost], 1),
            (live, vec![a, b, foreign], 1),
            (live, vec![a, b, b, a], 2),
        ] {
            let mut snapshots = snapshots.into_iter();
            let mut probes = 0;
            let result = stable_targets(
                retry,
                || {
                    let (name, ids) = snapshots.next().unwrap();
                    Ok((name.into(), ids.into()))
                },
                |_, _| {
                    probes += 1;
                    Ok(())
                },
            );
            assert_eq!(result, Err(LauncherError::ProcessUnavailable));
            assert_eq!(probes, expected_probes);
        }
        let mut denied = 0;
        let result = stable_targets(
            live,
            || Ok(("game".into(), a.1.into())),
            |_, _| {
                denied += 1;
                Err::<(), _>(LauncherError::ProcessUnavailable)
            },
        );
        assert_eq!(result, Err(LauncherError::ProcessUnavailable));
        assert_eq!(denied, 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires an isolated delegated unit, DISPLAY and WDECK_TEST_GAME_HOST"]
    fn closing_detached_inner_helper_spares_the_compositor_and_foreign_process() {
        use std::{
            os::unix::fs::PermissionsExt,
            time::{Duration, Instant},
        };
        let host = PathBuf::from(std::env::var_os("WDECK_TEST_GAME_HOST").unwrap())
            .canonicalize()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let script = root.join("compositor");
        fs::write(
            &script,
            r#"#!/bin/sh
DISPLAY=:92 "$1" /bin/sh -c 'setsid /bin/sleep 12 & echo $! > helper; exit 0'
printf 'host %s' "$?" > orderly
"#,
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        let mut game = launch(&LaunchSpec {
            install_id: Uuid::new_v4(),
            install_root: root.to_owned(),
            working_dir: None,
            entry: "compositor".into(),
            args: vec![host.display().to_string()],
            locale: None,
            prefix_root: root.join("prefix"),
            runner: Runner::Native,
            expected_runtime: None,
            cgroup: None,
        })
        .unwrap();
        game.nested_host = Some(host);
        let deadline = Instant::now() + Duration::from_secs(6);
        let wait = || {
            assert!(Instant::now() < deadline, "helper or root did not settle");
            std::thread::sleep(Duration::from_millis(20));
        };
        let helper = loop {
            if let Some(pid) = fs::read_to_string(root.join("helper"))
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok())
            {
                if process::info(pid).is_some_and(|p| p.pgrp == pid) && game.can_terminate() {
                    break pid;
                }
            }
            wait();
        };
        let windows = game.nested_windows().unwrap();
        assert_eq!(windows.display, ":92");
        assert_eq!(windows.owners, [process::inspect_process(helper).unwrap()]);
        let scope = Path::new("/sys/fs/cgroup").join(
            game.identity
                .dedicated_cgroup
                .as_ref()
                .unwrap()
                .trim_start_matches('/'),
        );
        let mut other = Command::new("/bin/sleep").arg("3").spawn().unwrap();
        fs::write(scope.join("cgroup.procs"), other.id().to_string()).unwrap();
        assert!(!game.can_terminate());
        assert_eq!(
            game.terminate_owned(std::time::Instant::now() + std::time::Duration::from_secs(3)),
            Err(LauncherError::ProcessUnavailable)
        );
        assert!(other.try_wait().unwrap().is_none());
        assert!(game.try_wait().unwrap().is_none());
        fs::write(
            scope.parent().unwrap().join("cgroup.procs"),
            other.id().to_string(),
        )
        .unwrap();
        assert_eq!(
            game.terminate_owned(std::time::Instant::now() + std::time::Duration::from_secs(3))
                .unwrap(),
            EndDelivery::Complete
        );
        while game.try_wait().unwrap().is_none() {
            wait();
        }
        assert_eq!(fs::read_to_string(root.join("orderly")).unwrap(), "host 1");
        assert!(!process::same_process(windows.owners[0]));
        assert!(other.try_wait().unwrap().is_none());
        assert!(other.wait().unwrap().success());
    }

    #[test]
    fn x11_overrides_explicit_backends_without_game_environment_cleanup() {
        let mut command = Command::new("/bin/true");
        let expected = [
            ("SDL_VIDEODRIVER", "x11"),
            ("GDK_BACKEND", "x11"),
            ("QT_QPA_PLATFORM", "xcb"),
            ("CLUTTER_BACKEND", "x11"),
            ("MOZ_ENABLE_WAYLAND", "0"),
            ("ELECTRON_OZONE_PLATFORM_HINT", "x11"),
            ("XDG_SESSION_TYPE", "x11"),
        ];
        let sockets = [
            "WAYLAND_DISPLAY",
            "WAYLAND_SOCKET",
            "GAMESCOPE_WAYLAND_DISPLAY",
        ];
        for key in sockets.into_iter().chain(expected.map(|(key, _)| key)) {
            command.env(key, "conflict");
        }
        command
            .env("GAMESCOPE_TEST", "keep")
            .env("WAYLAND_DEBUG", "1");
        configure_x11(&mut command);
        let vars = command
            .get_envs()
            .collect::<std::collections::BTreeMap<_, _>>();
        for key in sockets {
            assert_eq!(vars[std::ffi::OsStr::new(key)], None);
        }
        for (key, value) in expected
            .into_iter()
            .chain([("GAMESCOPE_TEST", "keep"), ("WAYLAND_DEBUG", "1")])
        {
            assert_eq!(
                vars[std::ffi::OsStr::new(key)],
                Some(value.as_ref()),
                "{key}"
            );
        }
    }

    #[test]
    fn tracked_children_keep_x11_and_drop_other_display_sockets() {
        let mut command = Command::new("/bin/true");
        command
            .env("DISPLAY", ":19")
            .env("XAUTHORITY", "/run/xauth")
            .env("WAYLAND_DISPLAY", "wayland-4")
            .env("WAYLAND_SOCKET", "12")
            .env("GAMESCOPE_WAYLAND_DISPLAY", "gamescope-primary")
            .env("QT_QPA_PLATFORM", "wayland")
            .env("STEAM_COMPAT_DATA_PATH", "/prefix");
        sanitize_environment(&mut command);
        let env = |key: &str| {
            command
                .get_envs()
                .find(|(value, _)| *value == key)
                .map(|(_, value)| value)
        };
        assert_eq!(env("WAYLAND_DISPLAY"), Some(None));
        assert_eq!(env("WAYLAND_SOCKET"), Some(None));
        assert_eq!(env("GAMESCOPE_WAYLAND_DISPLAY"), Some(None));
        assert_eq!(
            env("QT_QPA_PLATFORM").flatten(),
            Some(std::ffi::OsStr::new("xcb"))
        );
        assert_eq!(env("DISPLAY").flatten(), Some(std::ffi::OsStr::new(":19")));
        assert_eq!(
            env("XAUTHORITY").flatten(),
            Some(std::ffi::OsStr::new("/run/xauth"))
        );
        assert_eq!(
            env("STEAM_COMPAT_DATA_PATH").flatten(),
            Some(std::ffi::OsStr::new("/prefix"))
        );
    }

    #[test]
    fn proton_uses_the_slr_entry_with_an_install_scoped_prefix_and_preserves_it() {
        if !crate::isolated_test() {
            return;
        }
        let fixture = tempfile::tempdir().unwrap();
        let steam = fixture.path().join("Steam");
        for (id, name) in [(700, PROTON), (800, SLR4)] {
            fs::create_dir_all(steam.join("steamapps/common").join(name)).unwrap();
            fs::write(steam.join(format!("steamapps/appmanifest_{id}.acf")), format!(
                "\"AppState\" {{ \"appid\" \"{id}\" \"installdir\" \"{name}\" \"StateFlags\" \"4\" \"buildid\" \"99\" }}"
            )).unwrap();
        }
        let proton = steam.join("steamapps/common").join(PROTON).join("proton");
        let entrypoint = steam
            .join("steamapps/common")
            .join(SLR4)
            .join("_v2-entry-point");
        for (path, script) in [
            (&proton, "#!/bin/sh\nexit 1\n"),
            (&entrypoint, "#!/bin/sh\nprintf '%s\\n' \"$@\" \"$STEAM_COMPAT_DATA_PATH\" \"$STEAM_COMPAT_TOOL_PATHS\" > report\nif [ ! -e \"$STEAM_COMPAT_DATA_PATH/保存.sav\" ]; then echo save > \"$STEAM_COMPAT_DATA_PATH/保存.sav\"; fi\n"),
        ] {
            fs::write(path, script).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
            }
        }
        let root = fixture.path().join("日本語 directory");
        fs::create_dir(&root).unwrap();
        let mut exe = [0; 88];
        exe[..2].copy_from_slice(b"MZ");
        exe[60] = 64;
        exe[64..68].copy_from_slice(b"PE\0\0");
        exe[68..70].copy_from_slice(&0x14c_u16.to_le_bytes());
        exe[86] = 2;
        let game = root.join("Entry Game.exe");
        fs::write(&game, exe).unwrap();
        let mut spec = LaunchSpec {
            install_id: Uuid::new_v4(),
            install_root: root.clone(),
            working_dir: None,
            entry: "Entry Game.exe".into(),
            args: vec!["two words".into()],
            locale: Some("ja_JP.UTF-8".into()),
            prefix_root: fixture.path().join("prefixes"),
            runner: Runner::ProtonArm64 {
                steam_root: steam.clone(),
            },
            expected_runtime: Some(resolve_runtime(&steam).unwrap()),
            cgroup: None,
        };
        let prefix = {
            let mut first = launch(&spec).unwrap();
            assert!(first.wait().unwrap().success());
            assert!(matches!(launch(&spec), Err(LauncherError::InstallBusy)));
            first.prefix().unwrap().to_owned()
        };
        let report = fs::read_to_string(root.join("report")).unwrap();
        let argv = report.lines().collect::<Vec<_>>();
        assert_eq!(&argv[..2], &["--verb=waitforexitandrun", "--"]);
        assert_eq!(argv[2], proton.to_str().unwrap());
        assert_eq!(argv[3], "waitforexitandrun");
        assert_eq!(argv[4], game.to_str().unwrap());
        assert_eq!(argv[5], "two words");
        assert_eq!(argv[6], prefix.to_str().unwrap());
        assert!(argv[7].contains(":"));
        assert_eq!(
            fs::read_to_string(prefix.join("保存.sav")).unwrap(),
            "save\n"
        );
        assert!(launch(&spec).unwrap().wait().unwrap().success());
        spec.install_id = Uuid::new_v4();
        assert_ne!(launch(&spec).unwrap().prefix(), Some(prefix.as_path()));
    }
}
