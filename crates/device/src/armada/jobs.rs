//! Submit a short request. The root-owned service outlives both the submitting
//! process and the UI. A timeout never means that the service stopped.
use super::{command, digest, hex, tag, Candidate, Local, Route, OFFICIAL};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    fs::{self, OpenOptions},
    io::{ErrorKind, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    time::Duration,
};

const HELPER: &str = "/usr/local/libexec/wdeck-update";
const STATE: &str = "/run/wdeck-update";
const UNCONFIRMED: &str = "未能确认更新请求，请刷新状态后再试";
const INVALID_JOB: &str = "无法确认系统更新任务状态";
const CHANGED: &str = "系统状态或更新目标已变化，请重新检查";

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Action {
    Install(Candidate),
    Rollback,
    Channel(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Job {
    pub id: String,
    pub action: String,
    pub state: String,
    pub progress: Option<u8>,
    pub error: Option<String>,
}

fn trusted(meta: &fs::Metadata) -> bool {
    meta.uid() == 0 && meta.mode() & 0o022 == 0
}

pub(super) fn installed() -> bool {
    fs::symlink_metadata(HELPER).is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0 && trusted(&m))
}

fn request(local: &Local, action: &Action, route: &Route) -> Result<(&'static str, Value), String> {
    if !local.helper {
        return Err("未安装 Armada 系统更新服务".into());
    }
    if local.pending.is_some() || local.rollback {
        return Err("请先重启以应用待生效的系统版本".into());
    }
    if !OFFICIAL.contains(&local.repository.as_str())
        || !digest(&local.digest)
        || tag(&local.channel).is_none()
    {
        return Err(CHANGED.into());
    }
    let mut data = json!({
        "booted": local.digest,
        "repository": local.repository,
        "channel": local.channel,
    });
    let operation = match action {
        Action::Install(update) => {
            if !update.available
                || !digest(&update.digest)
                || update.digest == local.digest
                || update.channel != local.channel
                || update.repository != local.repository
                || update.booted != local.digest
            {
                return Err(CHANGED.into());
            }
            if update.enough_space == Some(false) {
                return Err(reason("storage").into());
            }
            data["target"] = json!(update.digest);
            data["proxy"] = json!(route.endpoint().map(|p| p.url()));
            data["no_proxy"] = json!(route.no_proxy());
            "install"
        }
        Action::Rollback => {
            let checksum = local
                .previous_checksum
                .as_deref()
                .filter(|s| hex(s, 64))
                .ok_or("当前没有可回退的系统版本")?;
            data["checksum"] = json!(checksum);
            "rollback"
        }
        Action::Channel(next) => {
            if tag(next).is_none() || *next == local.channel || !local.channels.contains(next) {
                return Err(CHANGED.into());
            }
            data["value"] = json!(next);
            "channel"
        }
    };
    Ok((operation, data))
}

fn reason(code: &str) -> &'static str {
    match code {
        "busy" => "系统更新正在进行，请稍后再试",
        "changed" => CHANGED,
        "power" => "请接入电源，并确保电量至少为 30%",
        "storage" => "系统分区可用空间不足",
        "network" => "无法获取系统更新，请检查网络和代理",
        "invalid" => "更新请求无效，请重新检查",
        "unsupported" => "当前系统暂不支持此操作",
        "interrupted" => "系统更新已中断，请重新检查",
        "denied" => "系统未授权此次更新操作",
        _ => "系统更新未完成，请重新检查",
    }
}

#[derive(Deserialize)]
struct Acknowledgement {
    accepted: Option<bool>,
    id: Option<String>,
    error: Option<String>,
}

fn receipt(raw: &[u8]) -> Result<String, String> {
    let ack: Acknowledgement = serde_json::from_slice(raw).map_err(|_| UNCONFIRMED)?;
    if let Some(code) = ack.error {
        return Err(reason(&code).into());
    }
    ack.id
        .filter(|id| ack.accepted == Some(true) && hex(id, 32))
        .ok_or_else(|| UNCONFIRMED.into())
}

/// Only the request handoff has a timeout. The helper rechecks the local
/// deployment, selected target, power and storage before starting work.
pub fn submit(local: &Local, action: &Action, route: &Route) -> Result<String, String> {
    if command::ally_platform() {
        return Err("Armada 系统更新服务不适用于当前平台".into());
    }
    let (operation, data) = request(local, action, route)?;
    if !installed() {
        return Err("Armada 系统更新服务不可用".into());
    }
    let cmd = command::command("pkexec", &["--disable-internal-agent", HELPER, operation]);
    let raw =
        command::run_command(cmd, Some(data), Duration::from_secs(25)).map_err(|_| UNCONFIRMED)?;
    receipt(&raw)
}

#[derive(Deserialize)]
struct Status {
    id: String,
    action: String,
    state: String,
    progress: Option<u8>,
    error: Option<String>,
}

fn parse_job(raw: &[u8]) -> Result<Job, String> {
    let status: Status = serde_json::from_slice(raw).map_err(|_| INVALID_JOB)?;
    if !hex(&status.id, 32)
        || !matches!(status.action.as_str(), "channel" | "install" | "rollback")
        || !matches!(status.state.as_str(), "running" | "done" | "failed")
        || status.progress.is_some_and(|n| n > 100)
        || (status.state != "failed" && status.error.is_some())
    {
        return Err(INVALID_JOB.into());
    }
    let error = (status.state == "failed")
        .then(|| reason(status.error.as_deref().unwrap_or("failed")).to_owned());
    Ok(Job {
        id: status.id,
        action: status.action,
        state: status.state,
        progress: status.progress,
        error,
    })
}

fn read_job(directory: &Path) -> Result<Option<Job>, String> {
    let meta = match fs::symlink_metadata(directory) {
        Ok(m) if m.is_dir() && trusted(&m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        _ => return Err(INVALID_JOB.into()),
    };
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(directory.join("status.json"))
    {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        _ => return Err(INVALID_JOB.into()),
    };
    let info = file.metadata().map_err(|_| INVALID_JOB)?;
    const LIMIT: u64 = 4096;
    if !trusted(&info) || info.dev() != meta.dev() || !info.is_file() || info.len() > LIMIT {
        return Err(INVALID_JOB.into());
    }
    let mut raw = Vec::with_capacity(info.len() as usize);
    file.take(LIMIT + 1)
        .read_to_end(&mut raw)
        .map_err(|_| INVALID_JOB)?;
    if raw.len() as u64 > LIMIT {
        return Err(INVALID_JOB.into());
    }
    parse_job(&raw).map(Some)
}

/// No helper or no operation since boot is a normal empty state.
pub fn job() -> Result<Option<Job>, String> {
    read_job(Path::new(STATE))
}

fn active_state(value: &[u8]) -> Result<bool, String> {
    match value.trim_ascii() {
        b"inactive" | b"failed" => Ok(false),
        b"active" | b"activating" | b"deactivating" | b"reloading" | b"refreshing"
        | b"maintenance" => Ok(true),
        _ => Err(INVALID_JOB.into()),
    }
}

/// Reconcile a missing or stale receipt. A stopped unit alone cannot
/// distinguish failure from completion. Read the deployment again to do so.
pub fn worker_active() -> Result<bool, String> {
    let value = command::run(
        "systemctl",
        &[
            "--system",
            "show",
            "wdeck-armada-update.service",
            "--property=ActiveState",
            "--value",
        ],
        Duration::from_secs(3),
    )
    .map_err(|_| INVALID_JOB)?;
    active_state(&value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local() -> Local {
        Local {
            current: "a".into(),
            digest: format!("sha256:{}", "a".repeat(64)),
            channel: "beta".into(),
            previous: Some("old".into()),
            previous_checksum: Some("1".repeat(64)),
            pending: None,
            pending_digest: None,
            rollback: false,
            channels: vec!["beta".into(), "preview".into()],
            repository: OFFICIAL[0].into(),
            helper: true,
        }
    }

    #[test]
    fn only_install_passes_the_route_and_only_for_the_reviewed_target() {
        let mut here = local();
        let target = Candidate {
            version: "b".into(),
            digest: format!("sha256:{}", "b".repeat(64)),
            channel: here.channel.clone(),
            repository: here.repository.clone(),
            booted: here.digest.clone(),
            download_bytes: None,
            free_bytes: None,
            enough_space: None,
            available: true,
        };
        let route = Route::Http {
            endpoint: "http://proxy.test:8080".parse().unwrap(),
            no_proxy: "localhost".into(),
        };
        let action = Action::Install(target);
        let (op, data) = request(&here, &action, &route).unwrap();
        assert_eq!(op, "install");
        assert_eq!(data["proxy"], "http://proxy.test:8080");
        assert_eq!(data["no_proxy"], "localhost");
        assert_eq!(data["target"], format!("sha256:{}", "b".repeat(64)));
        for action in [Action::Rollback, Action::Channel("preview".into())] {
            let (_, data) = request(&here, &action, &route).unwrap();
            assert!(data.get("proxy").is_none() && data.get("no_proxy").is_none());
        }
        assert!(request(&here, &Action::Channel("stable".into()), &route).is_err());
        here.channel = "preview".into();
        assert!(request(&here, &action, &route).is_err());
        here.pending = Some("other".into());
        assert!(request(&here, &Action::Rollback, &route).is_err());
    }

    #[test]
    fn only_bounded_job_values_are_published_and_unknown_errors_are_redacted() {
        let id = "f".repeat(32);
        assert_eq!(
            receipt(json!({"accepted":true,"id":id}).to_string().as_bytes()).unwrap(),
            id
        );
        assert!(receipt(br#"{"accepted":true,"id":"bad"}"#).is_err());
        let mut data =
            json!({"id":id,"action":"install","state":"running","progress":null,"error":null});
        let parse = |value: &Value| parse_job(value.to_string().as_bytes());
        assert_eq!(parse(&data).unwrap().progress, None);
        data["progress"] = json!(101);
        assert!(parse(&data).is_err());
        data["progress"] = json!(4);
        data["error"] = json!("untrusted text");
        assert!(parse(&data).is_err());
        data["state"] = json!("failed");
        assert_eq!(
            parse(&data).unwrap().error.as_deref(),
            Some(reason("failed"))
        );
        data["action"] = json!("unknown");
        assert!(parse(&data).is_err());
    }

    #[test]
    fn no_status_is_distinct_from_an_untrusted_path() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("job");
        assert_eq!(read_job(&path), Ok(None));
        symlink(tmp.path(), &path).unwrap();
        assert!(read_job(&path).is_err());
    }

    #[test]
    fn only_an_explicitly_stopped_service_is_inactive() {
        assert_eq!(active_state(b"inactive\n"), Ok(false));
        assert_eq!(active_state(b"failed"), Ok(false));
        assert_eq!(active_state(b"activating"), Ok(true));
        assert_eq!(active_state(b"deactivating"), Ok(true));
        assert!(active_state(b"").is_err());
        assert!(active_state(b"unknown").is_err());
    }
}
