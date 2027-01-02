//! Read-only Armada queries. Run these on the session's update worker.
//! Only jobs::submit can request a change, through a separately installed helper.
use crate::{clean, command, DeviceError};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, time::Duration};
use wdeck_proxy::Route;

mod service;
pub use service::{Health, Registration, Service};
mod jobs;
pub use jobs::{
    handoff_pending, job, reconcile, submit, terminal, worker_active, Action, Job, Operation,
    Receipt,
};

const LOCAL_TIMEOUT: Duration = Duration::from_secs(8);
const OFFICIAL: [&str; 2] = ["ghcr.io/armada-os/armada", "ghcr.io/virtudude/armada"];
const INVALID: &str = "无法确认 Armada 部署信息，请刷新后重试";
const UNSUPPORTED: &str = "当前 Armada 镜像或更新通道暂不支持";
const INVALID_IMAGE: &str = "无法确认 Armada 更新镜像";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Local {
    pub current: String,
    pub checksum: String,
    pub boot_id: Option<String>,
    pub pending_checksum: Option<String>,
    pub digest: String,
    pub channel: String,
    pub previous: Option<String>,
    pub previous_checksum: Option<String>,
    pub pending: Option<String>,
    pub pending_digest: Option<String>,
    /// The next boot is a rollback. Not a general rollback capability flag.
    pub rollback: bool,
    pub channels: Vec<String>,
    pub repository: String,
    pub helper: Service,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Candidate {
    pub version: String,
    pub digest: String,
    pub channel: String,
    pub repository: String,
    pub booted: String,
    pub download_bytes: Option<u64>,
    /// After reserving the space required by OSTree.
    pub free_bytes: Option<u64>,
    pub enough_space: Option<bool>,
    pub available: bool,
}

fn hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn digest(s: &str) -> bool {
    s.strip_prefix("sha256:").is_some_and(|hash| hex(hash, 64))
}

fn tag(channel: &str) -> Option<&'static str> {
    match channel {
        "stable" => Some("stable"),
        "beta" => Some("beta"),
        "preview" => Some("testing"),
        _ => None,
    }
}

fn version(value: &str, fallback: &str) -> String {
    let text = clean(value.trim(), 96);
    if text.is_empty() || text == "Unknown version" {
        fallback.chars().take(19).collect()
    } else {
        text
    }
}

#[derive(Deserialize)]
struct Deployment {
    version: String,
    checksum: Option<String>,
    incompatible: Option<bool>,
    image: Option<String>,
}

#[derive(Deserialize)]
struct Snapshot {
    booted: Deployment,
    staged: Option<Deployment>,
    rollback: Option<Deployment>,
    rollback_queued: bool,
    reboot_ready: bool,
    repository: String,
    channel: String,
    channels: Vec<String>,
}

#[derive(Deserialize)]
struct RpmStatus {
    deployments: Vec<RpmDeployment>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct RpmDeployment {
    #[serde(default)]
    booted: bool,
    checksum: Option<String>,
    container_image_reference: Option<String>,
    container_image_reference_digest: Option<String>,
}

impl RpmDeployment {
    fn digest(&self) -> Option<&str> {
        self.container_image_reference_digest
            .as_deref()
            .filter(|s| digest(s))
    }

    fn signed_repository(&self, deployment: &Deployment) -> Option<&str> {
        let image = self
            .container_image_reference
            .as_deref()?
            .strip_prefix("ostree-image-signed:docker://")?;
        let (repo, tag) = image.rsplit_once(':')?;
        (deployment.incompatible == Some(false)
            && deployment.image.as_deref() == Some(image)
            && OFFICIAL.contains(&repo)
            && matches!(tag, "stable" | "beta" | "testing"))
        .then_some(repo)
    }
}

impl RpmStatus {
    // A checksum identifies the previous deployment only if both sources
    // agree on exactly one non-booted entry. Never infer it by list order.
    fn other(&self, deployment: &Deployment) -> Option<&RpmDeployment> {
        let checksum = deployment.checksum.as_deref().filter(|s| hex(s, 64))?;
        let mut found = self
            .deployments
            .iter()
            .filter(|d| d.checksum.as_deref() == Some(checksum));
        let entry = found.next()?;
        (!entry.booted && found.next().is_none()).then_some(entry)
    }
}

fn parse_local(os: &[u8], rpm: &[u8], helper: Service) -> Result<Local, String> {
    let os: Snapshot = serde_json::from_slice(os).map_err(|_| INVALID)?;
    let rpm: RpmStatus = serde_json::from_slice(rpm).map_err(|_| INVALID)?;
    let mut active = rpm.deployments.iter().filter(|d| d.booted);
    let current = active.next().ok_or(INVALID)?;
    if active.next().is_some()
        || !os.booted.checksum.as_deref().is_some_and(|s| hex(s, 64))
        || current.checksum != os.booted.checksum
        || (os.rollback_queued && os.staged.is_some())
        || os.reboot_ready != (os.staged.is_some() || os.rollback_queued)
    {
        return Err(INVALID.into());
    }
    let digest = current.digest().ok_or(INVALID)?;
    // The selected channel can already differ from the currently booted tag.
    if current.signed_repository(&os.booted) != Some(os.repository.as_str())
        || tag(&os.channel).is_none()
        || !os.channels.contains(&os.channel)
    {
        return Err(UNSUPPORTED.into());
    }
    let previous = os.rollback.as_ref();
    let pending = if os.rollback_queued {
        Some(previous.ok_or(INVALID)?)
    } else {
        os.staged.as_ref()
    };
    let verified = pending.and_then(|next| {
        let entry = rpm.other(next)?;
        entry.signed_repository(next)?;
        Some((next.checksum.clone()?, entry.digest()?.to_owned()))
    });
    let label = |item: &Deployment| {
        version(
            &item.version,
            item.checksum.as_deref().unwrap_or("版本未知"),
        )
    };
    Ok(Local {
        current: version(&os.booted.version, digest),
        checksum: os.booted.checksum.ok_or(INVALID)?,
        boot_id: None,
        digest: digest.into(),
        previous: previous.map(label),
        previous_checksum: previous.and_then(|d| {
            let entry = rpm.other(d)?;
            entry.signed_repository(d)?;
            entry.digest()?;
            d.checksum.clone()
        }),
        pending: pending.map(label),
        pending_checksum: verified.as_ref().map(|p| p.0.clone()),
        pending_digest: verified.map(|p| p.1),
        rollback: os.rollback_queued,
        channel: os.channel,
        channels: os
            .channels
            .into_iter()
            .filter(|s| tag(s).is_some())
            .collect(),
        repository: os.repository,
        helper,
    })
}

impl Local {
    pub fn reboot_target(&self) -> Option<&str> {
        self.pending.as_ref()?;
        let checksum = self.pending_checksum.as_deref()?;
        let digest = self.pending_digest.as_deref()?;
        if self.rollback {
            (self.previous_checksum.as_deref() == Some(checksum)).then_some(checksum)
        } else {
            Some(digest)
        }
    }
}

pub fn service() -> Service {
    service::inspect()
}

/// Read the vendor's bootc view and match its checksum to rpm-ostree's image digest.
/// This neither contacts a registry nor requires the wDeck update helper.
pub fn deployment() -> Result<Local, String> {
    if !std::path::Path::new("/usr/libexec/armada/armada-tools-priv").is_file() {
        return Err("此系统未提供 Armada Tools".into());
    }
    let os = command::run(
        "pkexec",
        &[
            "--disable-internal-agent",
            "/usr/libexec/armada/armada-tools-priv",
            "get-os",
        ],
        Duration::from_secs(20),
    )
    .map_err(|e| match e {
        DeviceError::Timeout => "读取 Armada 状态超时",
        _ => "无法通过 Armada Tools 读取系统状态",
    })?;
    let rpm = command::run("rpm-ostree", &["status", "--json"], LOCAL_TIMEOUT)
        .map_err(|_| "无法读取 rpm-ostree 部署信息")?;
    let mut local = parse_local(&os, &rpm, Service::default())?;
    local.boot_id = boot_id();
    Ok(local)
}

fn boot_id() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()
        .map(|v| v.trim().replace('-', ""))
        .filter(|id| hex(id, 32))
}

pub fn local() -> Result<Local, String> {
    let mut local = deployment()?;
    local.helper = service();
    Ok(local)
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Image {
    digest: String,
    labels: Option<Labels>,
    layers_data: Option<Vec<Layer>>,
}

#[derive(Deserialize)]
struct Labels {
    #[serde(rename = "org.opencontainers.image.version")]
    version: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Layer {
    digest: String,
    size: u64,
}

fn missing_bytes(layers: &[Layer], refs: &[u8]) -> Option<u64> {
    let cached: HashSet<_> = std::str::from_utf8(refs)
        .ok()?
        .lines()
        .filter_map(|line| line.strip_prefix("ostree/container/blob/sha256_3A_"))
        .collect();
    let mut bytes = 0u64;
    for layer in layers {
        if !digest(&layer.digest) {
            return None;
        }
        if !cached.contains(&layer.digest["sha256:".len()..]) {
            bytes = bytes.checked_add(layer.size)?;
        }
    }
    Some(bytes)
}

fn usable_bytes(total: u64, free: u64, fixed_reserve: bool) -> Option<u64> {
    if total == 0 || free > total {
        return None;
    }
    let mut reserve = 2 * 1024 * 1024 * 1024;
    if !fixed_reserve {
        reserve = reserve.max(total.checked_mul(3)?.div_ceil(100));
    }
    Some(free.saturating_sub(reserve))
}

fn free_space() -> Option<u64> {
    // Like the vendor's update-lib, use f_bfree (including privileged blocks).
    let mut status = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: the constant C string is terminated, and statvfs initializes
    // the whole output on success. Never read it if the call fails.
    let status = unsafe {
        if libc::statvfs(c"/ostree/repo".as_ptr(), status.as_mut_ptr()) != 0 {
            return None;
        }
        status.assume_init()
    };
    let fixed = command::run(
        "ostree",
        &[
            "config",
            "--repo=/ostree/repo",
            "get",
            "core.min-free-space-size",
        ],
        LOCAL_TIMEOUT,
    )
    .is_ok_and(|raw| raw.trim_ascii() == b"2GB");
    usable_bytes(
        status.f_blocks.checked_mul(status.f_frsize)?,
        status.f_bfree.checked_mul(status.f_frsize)?,
        fixed,
    )
}

fn candidate(
    local: &Local,
    raw: &[u8],
    refs: Option<&[u8]>,
    free_bytes: Option<u64>,
) -> Result<Candidate, String> {
    let image: Image = serde_json::from_slice(raw).map_err(|_| INVALID_IMAGE)?;
    if !digest(&image.digest) {
        return Err(INVALID_IMAGE.into());
    }
    let available = local.digest != image.digest;
    let download_bytes = if available {
        image
            .layers_data
            .as_deref()
            .and_then(|layers| missing_bytes(layers, refs?))
    } else {
        Some(0)
    };
    Ok(Candidate {
        version: version(
            image
                .labels
                .and_then(|l| l.version)
                .as_deref()
                .unwrap_or_default(),
            &image.digest,
        ),
        digest: image.digest,
        channel: local.channel.clone(),
        repository: local.repository.clone(),
        booted: local.digest.clone(),
        download_bytes,
        free_bytes,
        enough_space: download_bytes
            .zip(free_bytes)
            .map(|(need, free)| need <= free),
        available,
    })
}

fn inspect(local: &Local, route: &Route) -> Result<std::process::Command, String> {
    if !OFFICIAL.contains(&local.repository.as_str()) || !digest(&local.digest) {
        return Err(UNSUPPORTED.into());
    }
    let tag = tag(&local.channel).ok_or(UNSUPPORTED)?;
    let image = format!("docker://{}:{tag}", local.repository);
    let mut cmd = command::command("skopeo", &["inspect", "--no-tags", &image]);
    route.apply(&mut cmd);
    Ok(cmd)
}

pub fn check(local: &Local, route: &Route) -> Result<Candidate, String> {
    let cmd = inspect(local, route)?;
    let image =
        command::run_command(cmd, None, Duration::from_secs(45)).map_err(|err| match err {
            DeviceError::Timeout => "检查 Armada 更新超时，请检查网络和代理",
            _ => "无法检查 Armada 更新，请检查网络和代理",
        })?;
    let refs = command::run("ostree", &["--repo=/ostree/repo", "refs"], LOCAL_TIMEOUT).ok();
    candidate(local, &image, refs.as_deref(), free_space())
}

#[cfg(test)]
mod tests;
