//! Match the current bootstrap request to an inventory. A Deck file may
//! merely be a mirror written for compatibility by a newer launcher.
use super::*;
use std::{fs, io::ErrorKind};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Status {
    #[default]
    Unread,
    Absent,
    Managed,
    Incomplete,
    Verified,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Channel {
    Deck,
    DeckBeta,
    Arm,
    ArmBeta,
    Native,
    NativeBeta,
}

impl Channel {
    pub(super) fn manifest(self) -> &'static str {
        match self {
            Self::Deck => "steam_client_steamdeck_stable_linuxarm64",
            Self::DeckBeta => "steam_client_steamdeck_publicbeta_linuxarm64",
            Self::Arm => "steam_client_linux_arm64_stable_linuxarm64",
            Self::ArmBeta => "steam_client_linux_arm64_publicbeta_linuxarm64",
            Self::Native => "steam_client_ubuntu12",
            Self::NativeBeta => "steam_client_publicbeta_ubuntu12",
        }
    }
    pub(super) fn from_manifest(name: &str) -> Option<Self> {
        [
            Self::Deck,
            Self::DeckBeta,
            Self::Arm,
            Self::ArmBeta,
            Self::Native,
            Self::NativeBeta,
        ]
        .into_iter()
        .find(|c| c.manifest() == name)
    }
    fn arm(name: &[u8]) -> Result<Self, Status> {
        match name {
            b"steamdeck_stable" => Ok(Self::Deck),
            b"steamdeck_publicbeta" => Ok(Self::DeckBeta),
            b"linux_arm64_stable" => Ok(Self::Arm),
            b"linux_arm64_publicbeta" => Ok(Self::ArmBeta),
            _ => Err(Status::Managed),
        }
    }
    fn native(self) -> bool {
        matches!(self, Self::Native | Self::NativeBeta)
    }
    fn beta(self) -> bool {
        matches!(self, Self::DeckBeta | Self::ArmBeta | Self::NativeBeta)
    }
}

fn marker(package: &Path) -> Result<Option<Vec<u8>>, Status> {
    let path = package.join("beta");
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Ok(m) if m.is_file() => read_bounded(&path, 128)
            .map(Some)
            .map_err(|_| Status::Managed),
        _ => Err(Status::Managed),
    }
}

pub(super) fn native_channel(package: &Path) -> Result<Channel, Status> {
    match marker(package)?.as_deref().map(<[u8]>::trim_ascii) {
        None => Ok(Channel::Native),
        Some(b"publicbeta") => Ok(Channel::NativeBeta),
        _ => Err(Status::Managed),
    }
}

pub(super) fn launch_channel(data: &[u8]) -> Result<Option<Channel>, Status> {
    let mut command = data.split(|b| *b == 0);
    let mut found = None;
    while let Some(arg) = command.next() {
        if arg == b"-clientbeta" {
            if found.is_some() {
                return Err(Status::Managed);
            }
            found = Some(Channel::arm(command.next().ok_or(Status::Managed)?)?);
        } else if arg.starts_with(b"-clientbeta=") {
            return Err(Status::Managed);
        }
    }
    Ok(found)
}

pub(super) fn selected(
    package: &Path,
    request: Channel,
    explicit: Option<Channel>,
    installed: Option<u64>,
) -> Result<Channel, Status> {
    if request.native() || explicit.is_some_and(|c| c != request) {
        return Err(Status::Managed);
    }
    // An old wrapper need not specify -clientbeta. Match its request with
    // the installed version reported by this boot or its active marker.
    let mark = marker(package)?;
    let marker = match mark.as_deref().map(<[u8]>::trim_ascii) {
        Some(b"steamdeck_beta") if request == Channel::ArmBeta => Some(Channel::DeckBeta),
        Some(name) => Some(Channel::arm(name)?),
        None => None,
    };
    if marker.is_some_and(|m| {
        m != request
            && !matches!(
                (request, m),
                (Channel::Arm, Channel::Deck) | (Channel::ArmBeta, Channel::DeckBeta)
            )
    }) || (explicit.is_none() && installed.is_none() && marker != Some(request))
    {
        return Err(Status::Managed);
    }
    Ok(request)
}

pub(super) fn read_local(
    root: &SteamRoot,
    channel: Channel,
    installed: Option<u64>,
) -> Result<Local, Status> {
    let package = root.path().join("package");
    if !fs::symlink_metadata(&package).is_ok_and(|m| m.is_dir()) {
        return Err(Status::Incomplete);
    }
    let manifest = channel.manifest();
    let file = |suffix: &str| {
        let path = package.join(format!("{manifest}.{suffix}"));
        if fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
            Ok(path)
        } else {
            Err(Status::Incomplete)
        }
    };
    // VERSION in .installed describes the inventory format, never the build.
    if !regular_file(&file("installed")?)
        .and_then(|f| f.metadata())
        .is_ok_and(|m| m.len() > 0)
    {
        return Err(Status::Incomplete);
    }
    let data = read_bounded(&file("manifest")?, LIMIT).map_err(|_| Status::Incomplete)?;
    let build = version(&data, channel.native()).ok_or(Status::Incomplete)?;
    if installed.is_some_and(|n| n != build) {
        return Err(Status::Managed);
    }
    Ok(Local {
        version: build,
        channel: if channel.beta() {
            "公开测试版"
        } else {
            "稳定版"
        }
        .into(),
        manifest,
        root: root.clone(),
        native: channel.native(),
    })
}

fn live_channel(lease: &SteamClientLease, watch: &Watch) -> Result<Channel, Status> {
    let root = &lease.root;
    if !watch.matches(lease) || !crate::process::same_process(lease.client) {
        return Err(Status::Managed);
    }
    let channel = watch.request.ok_or(Status::Managed)?;
    if gamescope_x86() {
        if native_channel(&root.path().join("package"))? != channel {
            return Err(Status::Managed);
        }
    } else {
        let cmd = read_bounded(
            Path::new(&format!("/proc/{}/cmdline", lease.client.pid)),
            32 * 1024,
        )
        .map_err(|_| Status::Managed)?;
        selected(
            &root.path().join("package"),
            channel,
            launch_channel(&cmd)?,
            watch.installed,
        )?;
    }
    if !crate::process::same_process(lease.client) {
        return Err(Status::Managed);
    }
    Ok(channel)
}

/// Only a verified build can be passed to the network adapter. No active
/// Armada client means there is no authority for choosing between mirrors.
pub fn inspect(
    home: &Path,
    lease: Option<&SteamClientLease>,
    watch: Option<&Watch>,
) -> Result<Local, Status> {
    let root = match state_at(home) {
        SteamRootState::Ready(root) => root,
        SteamRootState::Absent => {
            if !gamescope_x86()
                && [".steam/steam", ".local/share/Steam"].iter().any(|path| {
                    !fs::symlink_metadata(home.join(path))
                        .is_err_and(|e| e.kind() == ErrorKind::NotFound)
                })
            {
                return Err(Status::Managed);
            }
            return Err(Status::Absent);
        }
        SteamRootState::Unavailable(_) => return Err(Status::Managed),
    };
    let package = root.path().join("package");
    let native = gamescope_x86();
    let current = || {
        if native && !watch.is_some_and(Watch::has_request) {
            return native_channel(&package);
        }
        let lease = lease.filter(|l| l.root == root).ok_or(Status::Managed)?;
        live_channel(lease, watch.ok_or(Status::Managed)?)
    };
    let channel = current()?;
    let local = read_local(&root, channel, watch.and_then(|w| w.installed))?;
    if current()? != channel || state_at(home).ready() != Some(&root) {
        return Err(Status::Managed);
    }
    Ok(local)
}

/// Non-persistent evidence. Recheck the same boot, pending target, files
/// and activity both for the offer and immediately before normal shutdown.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Pending {
    pub lease: SteamClientLease,
    watch: Watch,
    local: Local,
}
impl Pending {
    pub fn offer(lease: &SteamClientLease, watch: &Watch, local: &Local) -> Option<Self> {
        if !watch.pending.is_some_and(|n| n > local.version)
            || watch.installed != Some(local.version)
            || live_channel(lease, watch).ok()?.manifest() != local.manifest
            || lease.root != local.root
            || crate::verify_steam_idle(lease.root.path()).is_err()
        {
            return None;
        }
        Some(Self {
            lease: lease.clone(),
            watch: watch.clone(),
            local: local.clone(),
        })
    }
    /// Require a new managed boot to report this precise installed target.
    /// A ready client or a changed build number alone is inconclusive.
    pub fn completed(&self, lease: &SteamClientLease, watch: &Watch, local: &Local) -> bool {
        self.lease.client != lease.client
            && self.lease.root == lease.root
            && self.local.root == local.root
            && self.local.manifest == local.manifest
            && self.watch.pending == Some(local.version)
            && watch.installed == Some(local.version)
            && watch.pending.is_none()
            && watch.request == self.watch.request
            && live_channel(lease, watch).is_ok_and(|c| c.manifest() == local.manifest)
    }

    pub fn current(&self) -> bool {
        let root = &self.lease.root;
        SteamRoot::capture(root.path()).as_ref().ok() == Some(root)
            && crate::verify_steam_idle(root.path()).is_ok()
            && live_channel(&self.lease, &self.watch).is_ok_and(|channel| {
                read_local(root, channel, self.watch.installed).as_ref() == Ok(&self.local)
            })
    }
}
