use super::*;
use crate::patch_jobs::Outcome;
use wdeck_storage::patch::ConflictAt;

pub(super) fn message(error: &anyhow::Error) -> String {
    if let Some(ConflictAt(path)) = error.downcast_ref::<ConflictAt>() {
        return format!("目标冲突，请检查 {}", path.display());
    }
    match wdeck_storage::issue(error) {
        Issue::Cancelled => "已取消",
        Issue::Busy => "任务正忙，请稍后重试",
        Issue::Conflict => "目录、文件或同名条目发生冲突",
        Issue::NoSpace => "可用空间不足",
        Issue::NeedPassword => "请输入压缩包密码",
        Issue::BadPassword => "密码有误，请重新输入",
        Issue::MissingVolume => "请补齐同组分卷后重试",
        Issue::SourceUnavailable => "来源或游戏目录暂时不可用",
        Issue::SourceChanged => "文件已变化，请重新选择来源",
        Issue::UnsafePath => "目录、链接或文件名无法安全处理",
        Issue::Limit => "补丁内容超出处理上限",
        Issue::BackendUnavailable => "解压工具不可用，请先解压再选择文件夹",
        Issue::InvalidArchive => "压缩包未通过完整性检查",
        Issue::Unsupported => "不支持此格式或文件系统，请先解压到本机",
        Issue::Review => "请先核实游戏目录和上次安装结果",
        Issue::Io => {
            let text = error.to_string();
            if text.len() <= 256 && text.chars().any(|c| ('一'..='鿿').contains(&c)) {
                return text;
            }
            "无法核实文件或 Steam 状态，请检查后重试"
        }
    }
    .to_owned()
}

impl Draft {
    pub(super) fn start_check(&mut self, core: &mut Core) -> Result<()> {
        self.step(Screen::Finished);
        self.step(Screen::Checking(core.patch_check(self.install)?));
        Ok(())
    }

    pub(super) fn scan(
        &mut self,
        core: &mut Core,
        password: Option<Arc<SessionPassword>>,
    ) -> Result<()> {
        let check = self.check.clone().context("missing source check")?;
        let encrypted = password.is_some();
        let job = core.patch_scan(check, password)?;
        self.encrypted = encrypted;
        self.step(Screen::Scanning(job));
        Ok(())
    }

    fn plan(&self) -> Result<Plan> {
        let source = self.source.clone().context("missing patch source")?;
        Ok(Plan {
            target: self.target.clone().context("missing patch target")?,
            parent: self.members.parent(),
            ids: self.members.ids(source.index())?,
            source,
            subdirectory: self.subdirectory.clone(),
        })
    }

    pub(super) fn preview(&mut self, core: &mut Core) -> Result<Next> {
        self.approved = None;
        let plan = self.plan()?;
        self.step(Screen::Previewing(core.patch_preview(plan)?));
        Ok(Next::Show)
    }

    pub(super) fn install(&mut self, core: &mut Core) -> Result<Next> {
        // Consume the approval before admission. Retry always needs a fresh
        // preview, even if queueing or a late eligibility check failed.
        let Some(approved) = self.approved.take() else {
            return Ok(Next::Ignore);
        };
        self.step(Screen::Members);
        let job = core.patch_submit(self.plan()?, approved)?;
        self.clear_source();
        self.check = None;
        self.step(Screen::Installing(job));
        Ok(Next::Show)
    }

    fn checked(&mut self, core: &mut Core, result: Result<Arc<Checked>>) -> Result<Next> {
        self.step(Screen::Finished);
        let target = result?;
        ensure!(target.install() == self.install, "游戏已变化，请重新选择");
        self.target = Some(target);
        if self.caller.is_some() {
            self.scan(core, None)?;
            Ok(Next::Show)
        } else {
            self.step(Screen::Source);
            self.list(core, Location::default(), 0)
        }
    }

    fn needs_password(&mut self, error: &anyhow::Error) -> bool {
        if !matches!(
            wdeck_storage::issue(error),
            Issue::NeedPassword | Issue::BadPassword
        ) {
            return false;
        }
        // A readable archive catalog can still have encrypted payloads.
        // A new password starts a new scan, invalidating every old member.
        self.clear_source();
        self.step(Screen::Password);
        self.error = message(error);
        true
    }

    fn scanned(&mut self, core: &mut Core, result: Result<Arc<Source>>) -> Result<Next> {
        match result {
            Ok(source) => {
                self.source = Some(source);
                self.step(Screen::Members);
            }
            Err(e) => {
                if !self.needs_password(&e) {
                    self.encrypted = false;
                    if self.caller.is_none() {
                        self.check = None;
                        self.step(Screen::Source);
                        return self.relist(core, &e);
                    }
                    self.step(Screen::Finished);
                    self.error = message(&e);
                }
            }
        }
        Ok(Next::Show)
    }
}

fn report(outcome: &Outcome) -> String {
    let counts = outcome.done.map_or_else(
        || "已写入的目录和文件数量未知".to_owned(),
        |n| {
            format!(
                "已确认创建 {} 个目录，新增 {} 个文件，替换 {} 个文件",
                n.directories, n.added, n.replaced
            )
        },
    );
    if outcome.review {
        format!("{counts}。最后一步的结果或临时文件清理尚待核实，请使用 Steam 验证游戏文件。")
    } else if let Err(e) = &outcome.result {
        format!("{}。{counts}。已完成的改动会保留。", message(e))
    } else {
        counts
    }
}

impl Core {
    pub(crate) fn patch_job_event(&mut self, event: JobEvent) -> Result<()> {
        let id = match &event {
            JobEvent::Checked(id, _) | JobEvent::Scanned(id, _) | JobEvent::Previewed(id, _) => *id,
            JobEvent::Finished(id, outcome) => {
                let text = report(outcome);
                let success = outcome.result.is_ok() && !outcome.review;
                self.local_banner(
                    if success {
                        "补丁安装完成"
                    } else {
                        "补丁安装未完成"
                    },
                    &text,
                );
                return self.with_patch(outcome.install, |core, d| {
                    if !matches!(d.screen, Screen::Installing(running) if running == *id) {
                        return Ok(Next::Ignore);
                    }
                    if success {
                        d.step(Screen::Success(text));
                        return Ok(if core.patch_active(d) {
                            Next::Leave
                        } else {
                            Next::Show
                        });
                    }
                    d.step(
                        if outcome.review && core.patch_jobs.review(d.install) == Some(*id) {
                            Screen::Review(*id)
                        } else {
                            Screen::Finished
                        },
                    );
                    d.error = text;
                    Ok(Next::Show)
                });
            }
        };
        let Some(install) = self
            .patches
            .drafts
            .values()
            .find(|d| d.read() == Some(id))
            .map(|d| d.install)
        else {
            return Ok(());
        };
        self.with_patch(install, |core, d| match event {
            JobEvent::Checked(_, result) if matches!(d.screen, Screen::Checking(_)) => {
                d.checked(core, result)
            }
            JobEvent::Scanned(_, result) if matches!(d.screen, Screen::Scanning(_)) => {
                d.scanned(core, result)
            }
            JobEvent::Previewed(_, result) if matches!(d.screen, Screen::Previewing(_)) => {
                if result.as_ref().is_err_and(|error| d.needs_password(error)) {
                    return Ok(Next::Show);
                }
                d.step(Screen::Preview);
                // A collision at the default root must not prevent choosing
                // a different T. An unapproved preview has no install action.
                d.approved = Some(result?);
                Ok(Next::Show)
            }
            _ => Ok(Next::Ignore),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_uncertain_write_does_not_claim_the_game_was_unchanged() {
        let mut outcome = Outcome {
            install: Uuid::new_v4(),
            review: true,
            done: None,
            result: Err(anyhow::anyhow!("未结算")),
        };
        let unknown = report(&outcome);
        assert!(unknown.contains("数量未知") && !unknown.contains("0 个"));
        outcome.done = Some(Default::default());
        let uncertain = report(&outcome);
        assert!(uncertain.contains("已确认创建 0 个目录"));
        assert!(uncertain.contains("最后一步的结果或临时文件清理尚待核实"));
    }
}
