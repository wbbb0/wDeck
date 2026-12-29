use super::*;
use anyhow::Context as _;
use wdeck_protocol::{Emphasis, Field, Style};
use wdeck_storage::{
    LocationState, OperationIntent, OperationKind, OperationOutcome, OperationReport,
};

struct MakerReview {
    credits: Vec<wdeck_protocol::Maker>,
    accepted: bool,
}

pub(super) struct OperationView {
    makers: Option<MakerReview>,
    pub intent: OperationIntent,
    report: Option<OperationReport>,
    issue: Option<Issue>,
    working: Option<&'static str>,
    confirm: bool,
    current_protection: bool,
    revision: u64,
    page: usize,
}

impl OperationView {
    fn title(&self) -> &'static str {
        match self.intent.kind() {
            OperationKind::Publish => "入库核对",
            OperationKind::Replace => "替换目录核对",
            OperationKind::Retire => "原件回收核对",
        }
    }

    pub(super) fn subtitle(&self) -> &'static str {
        self.working.unwrap_or("等待文件核对")
    }

    pub(super) fn is_reviewing(&self) -> bool {
        self.working.is_none()
    }

    fn can_restore(&self) -> bool {
        self.current_protection
            && self
                .report
                .as_ref()
                .is_some_and(OperationReport::can_restore)
    }

    pub(super) fn card(&self, key: &str, task: Option<&Task>) -> Card {
        Card {
            id: key.into(),
            title: task.map_or_else(|| self.title().into(), Task::title),
            subtitle: self.subtitle().into(),
            art: task.map_or_else(String::new, |task| task.art.icon.clone()),
            attention: self.working.is_none(),
            ..Default::default()
        }
    }

    pub(super) fn page(&self, key: &str) -> Page {
        const ROWS: usize = 24;
        let mut page = Page::new(key, self.title()).style(if self.confirm {
            Style::Confirm
        } else {
            Style::Detail
        });
        page.revision = self.revision;
        page.note = if self.confirm {
            "仅将身份吻合的原件从回收站还原到空出的原位置。".into()
        } else if let Some(message) = self.working {
            message.into()
        } else {
            "重新核对会检查各位置和入库状态。".into()
        };
        if let Some(issue) = self.issue {
            page.error = pages::issue(issue).into();
        }
        if !self.current_protection && self.working.is_none() {
            page.note = "请重新核对文件位置和保护范围。".into();
        }
        let paths = self.intent.paths();
        let locations = self
            .report
            .as_ref()
            .map_or(&[][..], OperationReport::locations);
        let total = if locations.is_empty() {
            paths.len()
        } else {
            locations.len()
        };
        let count = total.div_ceil(ROWS).max(1);
        let start = self.page.min(count - 1) * ROWS;
        if locations.is_empty() {
            for (i, path) in paths.iter().enumerate().skip(start).take(ROWS) {
                page.path(&format!("location-{i}"), "待核对", path);
            }
        } else {
            for (i, location) in locations.iter().enumerate().skip(start).take(ROWS) {
                let label = match location.state {
                    LocationState::Expected => "文件吻合",
                    LocationState::Missing => "位置为空",
                    LocationState::Conflict => "内容冲突",
                    LocationState::Unavailable => "无法访问",
                };
                page.path(&format!("location-{i}"), label, &location.path);
            }
        }
        if count > 1 {
            page.push(
                Field::new("operation-pages", "文件位置")
                    .value(format!("第 {} 页，共 {count} 页", self.page + 1))
                    .readonly(),
            );
            page.push(
                Field::new("operation-prev", "上一页")
                    .action()
                    .off(self.page == 0),
            );
            page.push(
                Field::new("operation-next", "下一页")
                    .action()
                    .off(self.page + 1 >= count),
            );
        }
        if self.confirm {
            page.push(Field::new("operation-back", "取消").cancel());
            page.push(Field::new("operation-restore", "确认还原").confirm(Emphasis::Danger));
            page.primary = "operation-restore".into();
        } else {
            if self.working.is_none() {
                page.push(Field::new("operation-check", "重新核对").action());
                if let Some(review) = &self.makers {
                    page.note="文件已就位，制作组关联有变化。确认下列关联后再核对文件并登记，不会再次移动文件。".into();
                    for (index, maker) in review.credits.iter().enumerate() {
                        let binding = if maker.id.is_empty() {
                            "新建制作组"
                        } else {
                            &maker.id
                        };
                        page.push(
                            Field::new(format!("current-maker-{index}"), &maker.name)
                                .value(binding)
                                .readonly(),
                        );
                    }
                    page.push(
                        Field::new("operation-accept-makers", "确认制作组关联并登记").action(),
                    );
                }
                if self.can_restore() {
                    page.push(Field::new("operation-review-restore", "还原回收的原件…").action());
                }
            }
            page.push(Field::new("operation-back", "关闭").cancel());
        }
        page.secondary = "operation-back".into();
        page
    }
}

impl Workflow {
    // The session owns live processes, backup workers and installation records.
    // An operation can outlive its wizard and even the underlying job row.
    pub fn cleanup_target(&self, key: &str, field: &str) -> Result<Option<&storage::Published>> {
        match field {
            "trash" => self
                .tasks
                .get(key)
                .filter(|task| task.step == Step::TrashConfirm)
                .and_then(|task| task.prepared.as_ref())
                .and_then(|job| job.published.as_ref())
                .map(Some)
                .context("unconfirmed publication"),
            "operation-restore" => match self.operations.get(key) {
                Some(view) if view.intent.kind() == OperationKind::Retire => view
                    .intent
                    .previous_publication()
                    .map(Some)
                    .context("missing publication"),
                _ => Ok(None),
            },
            _ => Ok(None),
        }
    }

    pub fn reserves_install(&self, install: &Installation) -> bool {
        self.relocating(&install.id)
            || self.operations.values().any(|view| {
                view.intent.job_id() == install.id
                    || view
                        .intent
                        .paths()
                        .iter()
                        .any(|path| storage::lexical_overlap(path, &install.root))
            })
            || self
                .tasks
                .values()
                .any(|task| task.step == Step::Trashing && task.id == install.id)
    }

    pub(super) fn remember_operation(
        &mut self,
        intent: OperationIntent,
        working: &'static str,
    ) -> String {
        let key = task_key(intent.job_id());
        self.token += 1;
        self.operations.insert(
            key.clone(),
            OperationView {
                intent,
                makers: None,
                report: None,
                issue: None,
                working: Some(working),
                confirm: false,
                current_protection: true,
                revision: self.token,
                page: 0,
            },
        );
        self.parked.remove(&key);
        key
    }

    pub(super) fn operation_back(&mut self, key: &str) -> Vec<Outcome> {
        let view = self.operations.get_mut(key).unwrap();
        if view.confirm {
            view.confirm = false;
            self.token += 1;
            view.revision = self.token;
            Vec::new()
        } else {
            vec![Outcome::Dismiss(key.into())]
        }
    }

    pub(super) fn operation_field(&mut self, key: &str, field: &str) -> Vec<Outcome> {
        let view = self.operations.get_mut(key).unwrap();
        self.token += 1;
        view.revision = self.token;
        match field {
            "operation-back" => return self.operation_back(key),
            "operation-review-restore" if view.can_restore() => view.confirm = true,
            "operation-prev" => view.page = view.page.saturating_sub(1),
            "operation-next" => view.page += 1,
            "operation-check" | "operation-accept-makers" if view.working.is_none() => {
                if let Some(review) = &mut view.makers {
                    review.accepted = field == "operation-accept-makers";
                }
                view.working = Some("正在核对文件位置");
                let work = Work::Inspect(view.intent.clone());
                if let Some(task) = self.tasks.get_mut(key) {
                    task.clear_issue();
                }
                self.queue(key, work);
            }
            "operation-restore" if view.confirm && view.can_restore() && view.working.is_none() => {
                view.confirm = false;
                view.working = Some("正在核对可以还原的文件");
                let work = Work::PrepareRestore(view.intent.clone());
                self.queue(key, work);
            }
            _ => {}
        }
        Vec::new()
    }

    pub(super) fn invalidate_operation_protection(&mut self) {
        for view in self.operations.values_mut() {
            self.token += 1;
            view.revision = self.token;
            view.current_protection = false;
            view.confirm = false;
            view.makers = None;
        }
    }

    pub(super) fn authorize_operation(
        &mut self,
        db: &Connection,
        key: &str,
        value: storage::PreparedOperation,
    ) -> Result<Vec<Outcome>> {
        let task = &self.tasks[key];
        let job = task
            .prepared
            .as_ref()
            .ok_or_else(|| anyhow!("missing prepared job"))?;
        anyhow::ensure!(
            self.source_protection_complete,
            "source protection is incomplete"
        );
        let intent = value.intent().clone();
        let retire = intent.kind() == OperationKind::Retire;
        ensure!(
            job.id == intent.job_id() && job.generation == intent.generation(),
            "storage operation changed"
        );
        ensure!(
            if retire {
                task.step == Step::Trashing
            } else {
                task.step == Step::Publishing
            },
            "storage operation no longer confirmed"
        );
        if retire {
            let protected = self.protected_for(key);
            let sources = storage::cleanup_sources(job, &self.move_roots);
            ensure!(
                !sources.is_empty()
                    && sources.iter().all(|source| protected
                        .iter()
                        .all(|root| !storage::lexical_overlap(source, root))),
                "retirement source overlaps an installation or task"
            );
        } else {
            if task.submitted() {
                self.check_submission(db, key, job)?;
                ensure!(
                    job.plan.mode == ImportMode::Reference
                        || job.plan.destination.as_ref() == Some(&pages::destination(task)?),
                    "已确认的目标已变化"
                );
            }
            self.check_reservation(key, &job.plan)?;
        }
        ensure!(
            self.operations.iter().all(|(other, view)| {
                other != key
                    && view.intent.paths().iter().all(|held| {
                        intent
                            .paths()
                            .iter()
                            .all(|path| !storage::lexical_overlap(path, held))
                    })
            }),
            "storage operation overlaps a pending recovery"
        );
        intent.check_path_reservations(&self.protected_for(key))?;
        let paths = intent.paths().to_vec();
        let authorization = storage::begin_operation(db, value)?;
        self.remember_operation(
            intent,
            if retire {
                "正在回收原件"
            } else {
                "正在提交入库"
            },
        );
        self.pending.push_front((
            key.into(),
            Work::Commit(Box::new(authorization), paths, retire),
        ));
        Ok(Vec::new())
    }

    pub(super) fn authorize_restore(
        &mut self,
        db: &Connection,
        key: &str,
        result: Result<Box<storage::PreparedRestore>>,
        stale: bool,
    ) -> Vec<Outcome> {
        let authorization = result.and_then(|value| {
            ensure!(
                !stale && self.operations.contains_key(key),
                "restore authorization expired"
            );
            storage::begin_restore(db, *value)
        });
        let view = self.operations.get_mut(key).unwrap();
        self.token += 1;
        view.revision = self.token;
        match authorization {
            Ok(value) => {
                view.working = Some("正在还原原件");
                self.pending.push_front((
                    key.into(),
                    Work::Restore(Box::new(value), view.intent.paths().to_vec()),
                ));
                Vec::new()
            }
            Err(error) => {
                view.working = None;
                view.issue = Some(storage::issue(&error));
                view.current_protection = false;
                vec![self.operation_notice(key, "无法确认可以安全还原，请重新核对")]
            }
        }
    }

    pub(super) fn operation_report<F>(
        &mut self,
        db: &Connection,
        key: &str,
        report: OperationReport,
        stale: bool,
        register: F,
    ) -> Result<Vec<Outcome>>
    where
        F: FnOnce(&Transaction<'_>, &Installation, Option<&Installation>) -> Result<()>,
    {
        let Some(view) = self.operations.get_mut(key) else {
            return Ok(Vec::new());
        };
        if view.intent.id() != report.intent().id() {
            return Ok(Vec::new());
        }
        view.intent = report.intent().clone();
        view.issue = report.issue();
        view.report = Some(report.clone());
        view.working = None;
        let accepted = view.makers.take().filter(|r| r.accepted);
        view.current_protection = !stale;
        view.confirm = false;
        view.page = 0;
        self.token += 1;
        view.revision = self.token;
        if stale {
            return Ok(vec![
                self.operation_notice(key, "保护范围已变化，已保留文件核对结果")
            ]);
        }
        let task = self.tasks.get(key).cloned();
        let mut review = None;
        let result = storage::finish_operation(db, &report, |tx, published| {
            let task = task
                .as_ref()
                .ok_or_else(|| anyhow!("missing task for storage operation"))?;
            let job = task
                .prepared
                .as_ref()
                .ok_or_else(|| anyhow!("missing job for storage operation"))?;
            ensure!(
                job.id == published.job_id && job.generation == report.intent().generation(),
                "job changed during publication"
            );
            self.check_reservation(key, &job.plan)?;
            if let Some(approval) = &task.submission {
                ensure!(task.approved_selection(), "已确认的资料已变化");
                if accepted.is_some() || !approval.matches_makers(tx, task)? {
                    let credits = makers::resolved_credits(tx, &task.maker, &task.details)?;
                    if accepted
                        .as_ref()
                        .is_none_or(|grant| grant.credits != credits)
                    {
                        review = Some(MakerReview {
                            credits,
                            accepted: false,
                        });
                        anyhow::bail!("制作组关联已变化");
                    }
                }
            }
            register(
                tx,
                &task.installation(Some(published))?,
                task.relocation.as_ref(),
            )
        });
        match result {
            Ok(OperationOutcome::Review) => Ok(self.operation_failure(
                key,
                report.issue().unwrap_or(Issue::Review),
                None,
                "需要核对原位置与处理结果",
            )),
            Err(_) if review.is_some() => {
                let view = self.operations.get_mut(key).unwrap();
                view.makers = review;
                view.issue = None;
                Ok(vec![self.operation_notice(
                    key,
                    "文件已就位，请核对制作组关联后登记",
                )])
            }
            Err(error) => {
                let issue = storage::issue(&error);
                self.operations.get_mut(key).unwrap().issue = Some(issue);
                Ok(self.operation_failure(
                    key,
                    issue,
                    crate::diagnostics::detail(&error),
                    "未能保存处理结果，请重新核对",
                ))
            }
            Ok(OperationOutcome::Published(published)) => {
                self.operations.remove(key);
                self.published(db, key, &published)
            }
            Ok(outcome) => {
                self.operations.remove(key);
                let job = storage::load(db, report.intent().job_id())?;
                let retired = matches!(outcome, OperationOutcome::Retired(_));
                let interrupted = matches!(outcome, OperationOutcome::Unchanged)
                    && report.intent().kind() != OperationKind::Retire;
                let issue = report.issue();
                let message = match outcome {
                    OperationOutcome::Retired(_) => "原件已移至回收站",
                    OperationOutcome::Restored => "已还原回收的原件",
                    _ => "已核对，文件仍在原位置",
                };
                if let Some(task) = self.tasks.get_mut(key) {
                    let missing_job = job.is_none();
                    task.step = if job
                        .as_ref()
                        .is_none_or(|job| job.state == JobState::Published)
                    {
                        Step::Done
                    } else {
                        Step::Confirm
                    };
                    task.prepared = job.map(std::sync::Arc::new);
                    if interrupted {
                        task.require_review(issue.unwrap_or(Issue::Review));
                    }
                    task.replacement = None;
                    task.clear_issue();
                    task.issue = if task.step == Step::Done {
                        None
                    } else {
                        issue.filter(|issue| *issue != Issue::Cancelled)
                    };
                    task.message = if retired || interrupted && issue.is_some() {
                        String::new()
                    } else {
                        message.into()
                    };
                    task.cleanup_message = (retired || missing_job).then(|| message.into());
                    self.changed(db, key)?;
                    if interrupted && issue == Some(Issue::Cancelled) {
                        return Ok(Vec::new());
                    }
                    if interrupted && self.tasks[key].import_failed() {
                        return Ok(vec![
                            self.failure_notice(key, "文件仍在原位置，请重新确认后重试")
                        ]);
                    }
                    Ok(vec![self.notice(key, message)])
                } else {
                    Ok(vec![Outcome::Dismiss(key.into()), Outcome::Inform(message)])
                }
            }
        }
    }

    fn operation_failure(
        &mut self,
        key: &str,
        issue: Issue,
        detail: Option<String>,
        message: &'static str,
    ) -> Vec<Outcome> {
        if issue == Issue::Cancelled {
            return Vec::new();
        }
        if self.operations[key].intent.kind() != OperationKind::Retire {
            if let Some(task) = self.tasks.get_mut(key) {
                task.issue = Some(issue);
                task.failure_detail = detail;
                task.bump();
                return vec![self.failure_notice(key, message)];
            }
        }
        vec![self.operation_notice(key, message)]
    }

    fn operation_notice(&self, key: &str, message: &'static str) -> Outcome {
        if self.tasks.contains_key(key) {
            self.notice(key, message)
        } else {
            Outcome::Notify(Toast {
                id: key.into(),
                title: self.operations[key].title().into(),
                body: message.into(),
                ..Default::default()
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn an_interrupted_publication_reports_failure_only_for_a_real_error() -> Result<()> {
        for expected in [Issue::Conflict, Issue::Cancelled] {
            let temp = tempfile::tempdir()?;
            let root = temp.path().join("library");
            let source = temp.path().join("source");
            fs::create_dir(&root)?;
            fs::create_dir(&source)?;
            fs::write(source.join("game.exe"), b"original game")?;
            let db = Connection::open_in_memory()?;
            let mut workflow = Workflow::open(&db, root.clone(), temp.path().join("art"))?;
            let plan = ImportPlan {
                source: source.clone(),
                library_root: Some(root.clone()),
                destination: Some("OTHER/Game".into()),
                mode: ImportMode::Copy,
            };
            let mut task = Task::new(root.clone());
            task.source = Some(source.clone());
            task.source_directory = Some(true);
            task.mode = ImportMode::Copy;
            task.step = Step::Publishing;
            task.name = "Game".into();
            task.destination_name = "Game".into();
            task.entry = Some("game.exe".into());
            let key = task_key(task.id);
            let cancel = Cancellation::default();
            let job = storage::create_idempotent(&db, task.id, &plan)?;
            let payload = storage::prepare(&job, &storage::WorkOptions::default(), &cancel)?;
            let job = storage::record_prepared(&db, job.id, &payload)?;
            let verified = storage::verify_for_publish(&job, &cancel)?;
            let prepared = storage::prepare_publication(&job, verified, &cancel)?;
            let intent = prepared.intent().clone();
            let authorized = storage::begin_operation(&db, prepared)?;
            task.prepared = Some(std::sync::Arc::new(job));
            workflow.tasks.insert(key.clone(), task);
            workflow.remember_operation(intent, "正在发布");
            let report = storage::execute_operation(authorized, || {
                if expected == Issue::Cancelled {
                    cancel.cancel();
                    cancel.check()
                } else {
                    Err(std::io::Error::from_raw_os_error(libc::EEXIST).into())
                }
            });
            assert_eq!(report.issue(), Some(expected));
            let result = workflow.operation_report(&db, &key, report, false, |_, _, _| {
                panic!("interrupted publication registered a game")
            })?;
            assert!(storage::pending_operations(&db)?.is_empty());
            assert!(!root.join("OTHER/Game").exists());
            assert_eq!(fs::read(source.join("game.exe"))?, b"original game");
            let page = workflow.page(&key).unwrap();
            assert!(page.accepts(page.revision, "confirm", ""));
            if expected == Issue::Cancelled {
                assert!(result.is_empty());
                assert!(page.field("failure-details").is_none());
            } else {
                assert!(matches!(result.as_slice(), [Outcome::ImportFailed(_)]));
                workflow.show_pending_failure(&key);
                assert_eq!(workflow.page(&key).unwrap().title, "导入未完成");
            }
        }
        Ok(())
    }
}
