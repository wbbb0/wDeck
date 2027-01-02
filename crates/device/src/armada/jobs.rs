//! Submit a short request. The root-owned service outlives both the submitting
//! process and the UI. A timeout never means that the service stopped.
use super::{command, digest, hex, tag, Candidate, Local, Route, OFFICIAL};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs::{self, OpenOptions},
    io::{ErrorKind, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    time::Duration,
};

pub(super) const HELPER: &str = "/usr/local/libexec/wdeck-update";
const STATE: &str = "/run/wdeck-update";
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
    pub target: String,
    pub state: String,
    pub progress: Option<u8>,
    pub error: Option<String>,
}

fn trusted(meta: &fs::Metadata) -> bool {
    meta.uid() == 0 && meta.mode() & 0o022 == 0
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub struct Operation {
    pub id: String,
    pub action: String,
    pub target: String,
}

fn valid_target(action: &str, target: &str) -> bool {
    match action {
        "install" => digest(target),
        "rollback" => hex(target, 64),
        "channel" => tag(target).is_some(),
        _ => false,
    }
}

impl Operation {
    pub fn new(id: String, local: &Local, action: &Action) -> Result<Self, String> {
        let (name, data) = request(local, action, &Route::default())?;
        let field = match action {
            Action::Install(_) => "target",
            Action::Rollback => "checksum",
            Action::Channel(_) => "value",
        };
        let target = data[field].as_str().ok_or(CHANGED)?.to_owned();
        let result = Self {
            id,
            action: name.into(),
            target,
        };
        if !result.valid() {
            return Err(CHANGED.into());
        }
        Ok(result)
    }

    pub fn valid(&self) -> bool {
        hex(&self.id, 32) && valid_target(&self.action, &self.target)
    }

    pub fn matches(&self, job: &Job) -> bool {
        self.id == job.id && self.action == job.action && self.target == job.target
    }
}

fn request(local: &Local, action: &Action, route: &Route) -> Result<(&'static str, Value), String> {
    if !local.helper.ready() {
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
        "limit" => "本次启动的更新记录已满",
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

#[derive(Debug, Eq, PartialEq)]
pub enum Receipt {
    Accepted,
    Unconfirmed,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Acknowledgement {
    accepted: Option<bool>,
    id: Option<String>,
    action: Option<String>,
    target: Option<String>,
    error: Option<String>,
}

fn receipt(raw: &[u8], expected: &Operation) -> Result<Receipt, String> {
    let Ok(ack) = serde_json::from_slice::<Acknowledgement>(raw) else {
        return Ok(Receipt::Unconfirmed);
    };
    if let Some(code) = ack.error {
        if ack.accepted.is_none()
            && ack.id.is_none()
            && ack.action.is_none()
            && ack.target.is_none()
            && matches!(
                code.as_str(),
                "invalid" | "denied" | "busy" | "power" | "unsupported" | "failed" | "limit"
            )
        {
            return Err(reason(&code).into());
        }
    } else if ack.accepted == Some(true)
        && ack.id.as_ref() == Some(&expected.id)
        && ack.action.as_ref() == Some(&expected.action)
        && ack.target.as_ref() == Some(&expected.target)
    {
        return Ok(Receipt::Accepted);
    }
    Ok(Receipt::Unconfirmed)
}

/// Errors mean no handoff. Timeout, transport failure or an unrecognized
/// response always leave the durable operation pending reconciliation.
pub fn submit(
    local: &Local,
    action: &Action,
    route: &Route,
    expected: &Operation,
) -> Result<Receipt, String> {
    if command::ally_platform() {
        return Err("Armada 系统更新服务不适用于当前平台".into());
    }
    if Operation::new(expected.id.clone(), local, action)? != *expected {
        return Err(CHANGED.into());
    }
    let (operation, mut data) = request(local, action, route)?;
    data["id"] = json!(expected.id);
    let cmd = command::command("pkexec", &["--disable-internal-agent", HELPER, operation]);
    delivery(
        command::dispatch(cmd, Some(data), Duration::from_secs(25)),
        expected,
    )
}

fn delivery(
    result: Result<Vec<u8>, command::DispatchError>,
    expected: &Operation,
) -> Result<Receipt, String> {
    match result {
        Ok(raw) => receipt(&raw, expected),
        Err(command::DispatchError::NotStarted(error)) => Err(error.to_string()),
        Err(command::DispatchError::Unconfirmed(_)) => Ok(Receipt::Unconfirmed),
    }
}

#[derive(Deserialize)]
struct Status {
    target: Option<String>,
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
        || status
            .target
            .as_ref()
            .is_some_and(|t| !valid_target(&status.action, t))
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
        // Old status files may guard a running worker but never identify our operation.
        target: status.target.unwrap_or_default(),
        state: status.state,
        progress: status.progress,
        error,
    })
}

fn read_job(directory: &Path, name: &str) -> Result<Option<Job>, String> {
    let meta = match fs::symlink_metadata(directory) {
        Ok(m) if m.is_dir() && trusted(&m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        _ => return Err(INVALID_JOB.into()),
    };
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(directory.join(name))
    {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        _ => return Err(INVALID_JOB.into()),
    };
    let info = file.metadata().map_err(|_| INVALID_JOB)?;
    const LIMIT: u64 = 4096;
    if info.nlink() != 1
        || !trusted(&info)
        || info.dev() != meta.dev()
        || !info.is_file()
        || info.len() > LIMIT
    {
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
    read_job(Path::new(STATE), "status.json")
}

/// A newer operation can replace status.json before the session returns.
pub fn terminal(expected: &Operation) -> Result<Option<Job>, String> {
    if !expected.valid() {
        return Err(INVALID_JOB.into());
    }
    let value = read_job(Path::new(STATE), &format!("{}.json", expected.id))?;
    if value
        .as_ref()
        .is_some_and(|j| !expected.matches(j) || j.state == "running")
    {
        return Err(INVALID_JOB.into());
    }
    Ok(value)
}

fn active_state(value: &[u8]) -> Result<bool, String> {
    let text = std::str::from_utf8(value).map_err(|_| INVALID_JOB)?;
    let field = |name: &str| {
        let mut matches = text.lines().filter_map(|line| line.strip_prefix(name));
        let result = matches.next().ok_or(INVALID_JOB)?;
        if matches.next().is_some() {
            return Err(INVALID_JOB);
        }
        Ok(result)
    };
    let state = field("ActiveState=")?;
    match state {
        "active" | "activating" | "deactivating" | "reloading" | "refreshing" | "maintenance" => {
            Ok(true)
        }
        "inactive" | "failed" => Ok(!(matches!(
            (state, field("SubState=")?),
            ("inactive", "dead") | ("failed", "failed")
        ) && matches!(field("Job=")?, "" | "0")
            && field("ControlPID=")? == "0"
            && field("MainPID=")? == "0")),
        _ => Err(INVALID_JOB.into()),
    }
}

/// The root-only request precedes both unit activation and the first receipt.
/// Never read its contents, which include network settings.
pub fn handoff_pending() -> Result<bool, String> {
    let dir = Path::new(STATE);
    match fs::symlink_metadata(dir) {
        Ok(m) if m.is_dir() && trusted(&m) => (),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        _ => return Err(INVALID_JOB.into()),
    }
    match fs::symlink_metadata(dir.join("request")) {
        Ok(m) if m.is_file() && trusted(&m) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        _ => Err(INVALID_JOB.into()),
    }
}

// pkexec disables its own agent but can still consult an external one.
// Check the same subject and program without allowing user interaction.
fn already_authorized() -> bool {
    let Ok(stat) = fs::read_to_string("/proc/self/stat") else {
        return false;
    };
    let Some(start) = stat
        .rsplit_once(')')
        .and_then(|(_, tail)| tail.split_whitespace().nth(19))
        .and_then(|word| word.parse::<u64>().ok())
    else {
        return false;
    };
    // SAFETY: getuid has no preconditions or output pointers.
    let uid = unsafe { libc::getuid() };
    let subject = format!("{},{start},{uid}", std::process::id());
    command::run(
        "pkcheck",
        &[
            "--process",
            &subject,
            "--action-id",
            "org.freedesktop.policykit.exec",
            "--detail",
            "program",
            HELPER,
        ],
        Duration::from_secs(3),
    )
    .is_ok()
}

/// Only settle our own expired, unclaimed handoff. The helper takes its
/// exclusion lock and checks the owner, ID and monotonic deadline. No job
/// start is possible. The caller always rereads the independent receipt.
pub fn reconcile(operation: &Operation, boot: &str) {
    if command::ally_platform()
        || !operation.valid()
        || super::boot_id().as_deref() != Some(boot)
        || handoff_pending() != Ok(true)
        || worker_active() != Ok(false)
        || !super::service().ready()
        || !already_authorized()
    {
        return;
    }
    let command = command::command(
        "pkexec",
        &["--disable-internal-agent", HELPER, "--reconcile"],
    );
    let _ = command::run_command(
        command,
        Some(json!({"id":operation.id})),
        Duration::from_secs(25),
    );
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
            "--all",
            "--property=ActiveState,SubState,Job,ControlPID,MainPID",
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
            helper: super::super::Service {
                registration: super::super::Registration::Enabled,
                health: super::super::Health::Ready,
                desktop_available: false,
            },
            checksum: "a".repeat(64),
            boot_id: Some("1".repeat(32)),
            pending_checksum: None,
        }
    }

    #[test]
    fn only_proven_local_rejections_are_safe_to_release_without_a_receipt() {
        use crate::{command::DispatchError::*, DeviceError};
        let op = Operation::new("1".repeat(32), &local(), &Action::Rollback).unwrap();
        for error in [DeviceError::Busy, DeviceError::Unavailable] {
            assert_eq!(
                delivery(Err(NotStarted(error)), &op),
                Err(error.to_string())
            );
        }
        for error in [DeviceError::Unavailable, DeviceError::Timeout] {
            assert_eq!(
                delivery(Err(Unconfirmed(error)), &op),
                Ok(Receipt::Unconfirmed)
            );
        }
        assert_eq!(delivery(Ok(Vec::new()), &op), Ok(Receipt::Unconfirmed));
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
        let op = Operation::new(id.clone(), &local(), &Action::Rollback).unwrap();
        let accepted = json!({"accepted":true,"id":id,"action":"rollback","target":op.target});
        let parse_ack = |raw: Value| receipt(raw.to_string().as_bytes(), &op);
        assert_eq!(parse_ack(accepted.clone()), Ok(Receipt::Accepted));
        for field in ["id", "action", "target"] {
            let mut wrong = accepted.clone();
            wrong[field] = json!("wrong");
            assert_eq!(parse_ack(wrong), Ok(Receipt::Unconfirmed));
        }
        for error in ["unconfirmed", "other"] {
            assert_eq!(parse_ack(json!({"error":error})), Ok(Receipt::Unconfirmed));
        }
        assert!(parse_ack(json!({"error":"busy"})).is_err());
        assert_eq!(receipt(b"", &op), Ok(Receipt::Unconfirmed));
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
        assert_eq!(read_job(&path, "status.json"), Ok(None));
        symlink(tmp.path(), &path).unwrap();
        assert!(read_job(&path, "status.json").is_err());
    }

    #[test]
    fn only_an_explicitly_stopped_service_is_inactive() {
        let stopped = "ActiveState=failed\nSubState=failed\nControlPID=0\nMainPID=0\nJob=\n";
        assert_eq!(active_state(stopped.as_bytes()), Ok(false));
        assert_eq!(
            active_state(
                stopped
                    .replace("ActiveState=failed", "ActiveState=inactive")
                    .replace("SubState=failed", "SubState=dead")
                    .as_bytes()
            ),
            Ok(false)
        );
        for change in [
            "Job=2",
            "ControlPID=4",
            "MainPID=3",
            "SubState=stop",
            "ActiveState=activating",
            "ActiveState=deactivating",
        ] {
            let field = change.split_once('=').unwrap().0;
            let sample = stopped
                .lines()
                .map(|s| if s.starts_with(field) { change } else { s })
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(active_state(sample.as_bytes()), Ok(true), "{change}");
        }
        assert!(active_state(b"ActiveState=failed").is_err());
        assert!(active_state(b"ActiveState=unknown").is_err());
    }
}
