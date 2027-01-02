//! The journal is written before the first handoff. A lost reply is never
//! retried. Only a matching, trusted terminal record and the live deployment
//! can prove success. A fresh boot ends the lifetime of the root worker.
use super::*;

pub(super) const JOURNAL: &str = "armada_operation";
pub(super) const UNKNOWN: &str = "暂时无法确认上次系统操作，请刷新状态，勿重复提交";

#[derive(Debug, Eq, PartialEq)]
pub(super) enum Change {
    None,
    Progress,
    Finished { message: String, refresh: Request },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Pending {
    pub operation: os::Operation,
    #[serde(default)]
    pub acknowledged: bool,
    boot: String,
    checksum: String,
    digest: String,
    repository: String,
    channel: String,
}

impl Pending {
    pub(super) fn new(proposal: &Proposal) -> Result<Self, String> {
        let local = &proposal.local;
        let operation = os::Operation::new(
            uuid::Uuid::new_v4().simple().to_string(),
            local,
            &proposal.action,
        )?;
        let boot = local.boot_id.clone().ok_or(UNKNOWN)?;
        Ok(Self {
            operation,
            acknowledged: false,
            boot,
            checksum: local.checksum.clone(),
            digest: local.digest.clone(),
            repository: local.repository.clone(),
            channel: local.channel.clone(),
        })
    }

    fn verified(&self, local: &os::Local) -> bool {
        if local.boot_id.as_ref() != Some(&self.boot)
            || self.checksum != local.checksum
            || self.digest != local.digest
            || self.repository != local.repository
        {
            return false;
        }
        let target = &self.operation.target;
        match self.operation.action.as_str() {
            "channel" => !local.rollback && local.pending.is_none() && local.channel == *target,
            "rollback" | "install" => {
                local.channel == self.channel
                    && local.rollback == (self.operation.action == "rollback")
                    && local.reboot_target() == Some(target.as_str())
            }
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Activity {
    Idle,
    Busy,
    Vendor,
    Unclaimed,
    Unknown,
}

#[derive(Default)]
pub(super) enum Handoff {
    #[default]
    None,
    Waiting(Instant),
    Refresh,
    Checked,
}

impl Handoff {
    pub(super) fn due(&mut self, now: Instant) -> bool {
        if matches!(self, Self::Refresh)
            || matches!(self, Self::Waiting(since) if now.duration_since(*since) >= Duration::from_secs(26))
        {
            *self = Self::Checked;
            return true;
        }
        false
    }
}

pub(super) fn observe(
    pending: Option<&Pending>,
    verify: bool,
    reconcile: bool,
) -> (Result<Option<os::Job>, String>, Activity) {
    if let Some(pending) = pending.filter(|_| reconcile) {
        os::reconcile(&pending.operation, &pending.boot);
    }
    let expected = pending.map(|p| &p.operation);
    let current = os::job();
    let job = match expected {
        Some(op) if !matches!(&current,Ok(Some(j)) if op.matches(j) && j.state!="running") => {
            match os::terminal(op) {
                Ok(None) => current,
                history => history,
            }
        }
        _ => current,
    };
    if !verify && matches!(&job,Ok(Some(j)) if j.state=="running") {
        return (job, Activity::Busy);
    }
    let activity = match os::handoff_pending() {
        Ok(true) if os::worker_active() == Ok(false) => Activity::Unclaimed,
        Ok(true) => Activity::Busy,
        Err(_) => Activity::Unknown,
        Ok(false) => {
            let unit = if expected.is_some() || matches!(&job,Ok(Some(j)) if j.state=="running") {
                os::worker_active()
            } else {
                Ok(false)
            };
            match unit {
                Ok(true) => Activity::Busy,
                Err(_) => Activity::Unknown,
                Ok(false) => match update_guard::vendor_idle() {
                    Ok(()) => Activity::Idle,
                    Err(wdeck_launcher::LauncherError::SystemUpdating) => Activity::Vendor,
                    Err(_) => Activity::Unknown,
                },
            }
        }
    };
    (job, activity)
}

impl Center {
    /// Recheck an expired request only on an explicit local refresh. The
    /// journal and its ID remain unchanged. Concurrent presses coalesce.
    pub(super) fn refresh_handoff(&mut self) {
        if self.writable
            && self.armada
            && self.expected.is_some()
            && self.unresolved
            && !self.polling
            && !self.active()
            && matches!(self.handoff, Handoff::Checked)
        {
            self.handoff = Handoff::Refresh;
            self.next_job = Some(Instant::now());
        }
    }

    pub(super) fn record(&mut self, db: &rusqlite::Connection, next: Option<Pending>) -> bool {
        let saved = serde_json::to_string(&self.prefs)
            .ok()
            .is_some_and(|prefs| {
                db::save_preference_with(db, JOURNAL, &next, &[("update_center".into(), prefs)])
                    .unwrap_or(false)
            });
        if saved {
            self.handoff = Handoff::None;
            self.expected = next;
            self.unresolved = false;
        } else {
            self.job_error = "无法保存操作记录，请检查存储空间后重新核实".into();
            self.unresolved = true;
        }
        saved
    }

    pub(super) fn review_deployment(&mut self, notice: &mut Option<(bool, String)>) -> bool {
        if self.active() {
            return false;
        }
        let Some(local) = self.system.local.as_ref() else {
            return false;
        };
        if let Some(pending) = &self.expected {
            let operation = &pending.operation;
            let done = self
                .job
                .as_ref()
                .is_some_and(|j| operation.matches(j) && j.state == "done");
            if done && pending.verified(local) {
                let message = if operation.action == "channel" {
                    "已核实更新通道切换"
                } else {
                    self.prefs.deployment = Some(operation.target.clone());
                    if local.rollback {
                        "已核实回退部署，请重启以生效"
                    } else {
                        "已核实系统部署，请重启以生效"
                    }
                };
                self.job_error.clear();
                *notice = Some((true, message.into()));
            } else if local.boot_id.as_ref().is_some_and(|id| id != &pending.boot) {
                // /run was lost. Even identical deployments do not establish
                // who changed them. Only report the independent observation.
                self.job_error = "设备已重新启动，上次系统操作的结果无法确认".into();
                *notice = Some((true, self.job_error.clone()));
            } else {
                self.job_error = if done {
                    "系统部署与操作目标不符，请重新核实"
                } else {
                    UNKNOWN
                }
                .into();
                return false;
            }
            self.expected = None;
            self.unresolved = false;
            self.job = None;
            return true;
        }
        let Some(target) = self.prefs.deployment.as_ref().or(self.missed_boot.as_ref()) else {
            return false;
        };
        let first = self.prefs.deployment.is_some();
        if first && (local.pending.is_some() || local.rollback) {
            if local.reboot_target() != Some(target.as_str()) {
                self.job_error = "待重启版本与预期不符，请核对系统部署".into();
            } else {
                self.job_error.clear();
            }
            return false;
        }
        if &local.digest == target || &local.checksum == target {
            if first {
                *notice = Some((true, format!("已启动 Armada {}", local.current)));
            }
            self.missed_boot = None;
            self.job_error.clear();
        } else {
            self.missed_boot = Some(target.clone());
            self.job_error = "未启动预期的更新版本，请核对系统部署".into();
        }
        self.prefs.deployment = None;
        first
    }

    pub(super) fn observe_job(
        &mut self,
        epoch: u64,
        result: Result<Option<os::Job>, String>,
        activity: Activity,
    ) -> Change {
        self.polling = false;
        if self.submitting || epoch != self.work_epoch {
            return Change::None;
        }
        let previous = self.active();
        self.next_job = None;
        let own = self.expected.as_ref().map(|p| &p.operation);
        let activity = if activity == Activity::Unclaimed {
            match self.handoff {
                Handoff::None => {
                    self.handoff = Handoff::Waiting(Instant::now());
                    Activity::Busy
                }
                Handoff::Waiting(_) => Activity::Busy,
                Handoff::Refresh | Handoff::Checked => Activity::Idle,
            }
        } else {
            if own.is_none() || matches!(self.handoff, Handoff::Waiting(_)) {
                self.handoff = Handoff::None;
            }
            activity
        };
        let job = match result {
            Ok(Some(j)) if own.is_none_or(|op| op.matches(&j)) => Some(j),
            Err(error) if !previous && own.is_none() => {
                self.job_error = error;
                return Change::Progress;
            }
            _ => None,
        };
        if let Some(j) = job.as_ref().filter(|j| j.state != "running") {
            if own.is_some() {
                if self.unresolved && self.job.as_ref() == Some(j) {
                    return Change::None;
                }
                let failed = j.state == "failed";
                self.prefs.system = None;
                self.system.invalidate();
                self.job = job;
                self.job_error.clear();
                self.unresolved = !failed;
                if failed {
                    self.expected = None;
                    self.job_error = self
                        .job
                        .as_ref()
                        .and_then(|j| j.error.clone())
                        .unwrap_or_else(|| "系统更新未完成，请重新检查".into());
                }
                // A successful receipt only starts the readback. Never
                // announce a deployment or channel before that read completes.
                return Change::Finished {
                    message: self.job_error.clone(),
                    refresh: Request::Local,
                };
            }
            if previous
                && self.job.as_ref().is_some_and(|old| {
                    old.id == j.id && old.action == j.action && old.target == j.target
                })
            {
                self.job = job;
                self.prefs.system = None;
                self.job_error.clear();
                return Change::Finished {
                    message: "外部系统操作已结束，正在核实部署".into(),
                    refresh: Request::Local,
                };
            }
        }
        if own.is_none()
            && !self.job.as_ref().is_some_and(|j| j.state == "running")
            && (activity == Activity::Vendor
                || (activity == Activity::Busy
                    && job.as_ref().is_none_or(|j| j.state != "running")))
        {
            self.next_job = Some(Instant::now() + Duration::from_secs(3));
            if self.external {
                return Change::None;
            }
            self.external = true;
            self.job = None;
            self.work_epoch = self.work_epoch.wrapping_add(1);
            self.system.invalidate();
            return Change::Progress;
        }
        if self.external && activity == Activity::Idle {
            self.external = false;
            self.prefs.system = None;
            return Change::Finished {
                message: "外部系统操作已结束，正在核实部署".into(),
                refresh: Request::Local,
            };
        }
        // An unavailable unit manager must not strand a recovered intent
        // before we can even read the current boot. Never release a known
        // live worker on this evidence, or allow another submission.
        let unknown_handoff = activity == Activity::Unknown
            && own.is_some()
            && job.is_none()
            && !self.job.as_ref().is_some_and(|j| j.state == "running");
        if activity == Activity::Idle || unknown_handoff {
            if own.is_some() {
                if self.unresolved {
                    return Change::None;
                }
                self.unresolved = true;
                self.job = None;
                self.job_error = UNKNOWN.into();
                self.prefs.system = None;
                return Change::Finished {
                    message: UNKNOWN.into(),
                    refresh: Request::Local,
                };
            }
            if !previous && job.as_ref().is_none_or(|j| j.state != "running") {
                return Change::None;
            }
            self.job = None;
            self.job_error = "外部更新服务已停止，未收到完成结果，请核对系统版本".into();
            if !previous {
                return Change::Progress;
            }
            return Change::Finished {
                message: self.job_error.clone(),
                refresh: Request::Local,
            };
        }
        let Some(job) = job.filter(|j| j.state == "running") else {
            if !previous && own.is_none() {
                return Change::None;
            }
            self.next_job = Some(Instant::now() + Duration::from_secs(5));
            if !self.job_error.is_empty() {
                return Change::None;
            }
            self.job_error = UNKNOWN.into();
            return Change::Progress;
        };
        self.next_job = Some(Instant::now() + Duration::from_secs(1));
        if self.job.as_ref() == Some(&job) && self.job_error.is_empty() {
            return Change::None;
        }
        if own.is_none() && self.job.as_ref().is_none_or(|old| old.id != job.id) {
            self.system.invalidate();
            self.work_epoch = self.work_epoch.wrapping_add(1);
        }
        self.last_receipt = Instant::now();
        self.external = false;
        if own.is_some() {
            self.unresolved = false;
        }
        self.job = Some(job);
        self.job_error.clear();
        Change::Progress
    }
}
