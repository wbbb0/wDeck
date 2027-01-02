//! Reconcile the last root-owned receipt against the accepted operation.
//! Leaving the page revokes UI actions but must never stop a deployment.
use super::*;

#[derive(Debug, Eq, PartialEq)]
pub(super) enum Change {
    None,
    Progress,
    Finished { message: String, refresh: Request },
}

impl Center {
    // A failed boot consumes the persistent expectation once. Keep its target
    // in this session so an unrelated manual check cannot dismiss a mismatch.
    pub(super) fn review_deployment(&mut self, notice: &mut Option<(bool, String)>) -> bool {
        if self.active() {
            return false;
        }
        let Some(local) = self.system.local.as_ref() else {
            return false;
        };
        let Some(target) = self.prefs.deployment.as_ref().or(self.missed_boot.as_ref()) else {
            return false;
        };
        let first = self.prefs.deployment.is_some();
        if first && local.pending.is_some() {
            if local.pending_digest.as_ref() != Some(target) {
                self.job_error = "待重启版本与预期不符，请在 Armada 工具中核对".into();
            } else {
                self.job_error.clear();
            }
            return false;
        }
        if &local.digest == target {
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
        stopped: bool,
    ) -> Change {
        self.polling = false;
        if self.submitting || epoch != self.work_epoch {
            return Change::None;
        }
        // No periodic work while idle. Startup, a manual visit and submission
        // each request a fresh snapshot, even when a prior page was destroyed.
        let previous = self.active();
        self.next_job = previous.then(|| Instant::now() + Duration::from_secs(1));
        let wanted = self.expected.as_ref().or_else(|| {
            self.job
                .as_ref()
                .filter(|j| j.state == "running")
                .map(|j| &j.id)
        });
        let job = match result {
            Ok(Some(j)) if wanted.is_none_or(|id| id == &j.id) => Some(j),
            Ok(_) if !previous => return Change::None,
            Err(error) if !previous => {
                self.job_error = error;
                return Change::Progress;
            }
            _ => None,
        };
        // "stopped" requires both a stopped service and an idle vendor
        // updater. A single stale or missing status file is inconclusive.
        if !previous && stopped {
            if self.job_error.is_empty() {
                self.job_error = "更新服务已结束，请重新检查系统版本".into();
            }
            return Change::Progress;
        }
        if previous && stopped && job.as_ref().is_none_or(|j| j.state == "running") {
            self.expected = None;
            self.job = None;
            self.next_job = None;
            self.job_error = "更新服务已结束，未收到完成结果，请核对系统版本".into();
            self.prefs.system = None;
            return Change::Finished {
                message: self.job_error.clone(),
                refresh: Request::Local,
            };
        }
        let Some(job) = job else {
            if !self.job_error.is_empty() {
                return Change::None;
            }
            self.job_error = "暂时无法确认更新任务，请稍后重试".into();
            return Change::Progress;
        };
        if self.job.as_ref() == Some(&job) {
            if job.state == "running" && !self.job_error.is_empty() {
                self.job_error.clear();
                return Change::Progress;
            }
            return Change::None;
        }
        self.last_receipt = Instant::now();
        let change = if job.state == "running" {
            if !previous {
                // The supervisor recovered an existing job without a local submit.
                self.system.invalidate();
                self.work_epoch += 1;
            }
            self.next_job = Some(Instant::now() + Duration::from_secs(1));
            self.job_error.clear();
            Change::Progress
        } else if previous {
            // Keep the accepted ID through progress reports. Only a matching
            // failure can retire our expected boot, never a recovered foreign job.
            let accepted = self.expected.take().is_some();
            self.next_job = None;
            self.prefs.system = None;
            self.job_error.clear();
            if job.state == "failed" {
                if accepted && job.action == "install" {
                    self.prefs.deployment = None;
                }
                self.job_error = job
                    .error
                    .clone()
                    .unwrap_or_else(|| "更新未完成，请重新检查".into());
                Change::Finished {
                    message: self.job_error.clone(),
                    refresh: if job.action == "install" {
                        Request::Check
                    } else {
                        Request::Local
                    },
                }
            } else if job.action == "channel" {
                Change::Finished {
                    message: "已切换更新通道".into(),
                    refresh: Request::Check,
                }
            } else {
                Change::Finished {
                    message: "部署已完成，请重启以生效".into(),
                    refresh: Request::Local,
                }
            }
        } else {
            Change::None
        };
        self.job = Some(job);
        change
    }
}
