//! A submitted task keeps its chosen values in the same SQLite row as its
//! file-job reference. No UI state, provider response or credential is needed
//! to resume it. The file operation journal always takes precedence.
use super::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::os::unix::fs::MetadataExt;
use storage::fs::{Dir, Stamp};
use wdeck_protocol::Artwork;

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Submission {
    pub(super) revision: u64,
    selection: [u8; 32],
    target: Option<storage::RootIdentity>,
    makers: Vec<String>,
    local: Option<storage::SourceProof>,
    archive_entry: Option<Stamp>,
    package_entry: Option<Stamp>,
    #[serde(default)]
    pub(super) executable: Option<wdeck_metadata::PeBinding>,
    images: Vec<Stamp>,
    generation: u64,
    pub(super) remote_plan: Option<[u8; 32]>,
    // Replacing a directory, retrying a rejected publication, and editing a
    // submitted selection each require a fresh decision after a restart.
    pub(super) review: Option<Issue>,
}

// Stamps refer to the selected durable files, never the temporary previews.
// The worker reopens them under the configured cache root before authorizing
// a publication, including on restart and after a conflict.
fn image_stamps(root: &Path, art: &Artwork) -> Result<Vec<Stamp>> {
    ensure!(staged(root, art).next().is_none(), "所选图片仍待提交");
    selected_stamps(root, art)
}

fn selected_stamps(root: &Path, art: &Artwork) -> Result<Vec<Stamp>> {
    let mut stamps = Vec::new();
    for value in [&art.cover, &art.hero, &art.logo, &art.icon] {
        if value.is_empty() {
            continue;
        }
        let path = Path::new(value);
        ensure!(
            path.parent() == Some(root) || local_worker::stage_id(root, path).is_some(),
            "图片目录已变化"
        );
        let dir = Dir::open(path.parent().ok_or_else(|| anyhow!(SAVE_IMAGES_FAILED))?)?;
        dir.check_private()?;
        let meta = dir
            .read(
                path.file_name()
                    .ok_or_else(|| anyhow!(SAVE_IMAGES_FAILED))?,
            )?
            .metadata()?;
        ensure!(
            meta.is_file() && meta.nlink() == 1 && meta.len() > 0,
            "图片已失效"
        );
        stamps.push(Stamp::of(&meta));
    }
    Ok(stamps)
}

pub(super) struct SelectionFiles {
    root: PathBuf,
    art: Artwork,
    images: Vec<Stamp>,
    package: Option<(PathBuf, Stamp)>,
    executable: Option<(PathBuf, wdeck_metadata::PeBinding)>,
}

#[derive(Debug)]
pub(super) struct PackageChanged;

impl SelectionFiles {
    pub(super) fn check(&self, job: &Job) -> Result<()> {
        ensure!(
            image_stamps(&self.root, &self.art)? == self.images,
            "已选图片发生变化"
        );
        if let Some((path, binding)) = &self.executable {
            let file = storage::open_preview(job, path)?;
            if !binding.matches_file(&file) {
                return Err(anyhow::Error::msg(PackageChanged));
            }
        }
        if let Some((path, expected)) = &self.package {
            let same = storage::open_preview(job, path)
                .and_then(|file| Ok(Stamp::of(&file.metadata()?)))
                .is_ok_and(|actual| actual == *expected);
            if !same {
                return Err(anyhow::Error::msg(PackageChanged));
            }
        }
        Ok(())
    }
}

impl std::fmt::Display for PackageChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("请重新核对游戏本体")
    }
}

pub(crate) struct Saved {
    approval: Submission,
    art: Artwork,
    protection_epoch: u64,
}

impl Submission {
    pub(super) fn matches_makers(&self, db: &Connection, task: &Task) -> Result<bool> {
        Ok(makers::bindings(db, &task.maker, &task.details)? == self.makers)
    }
}

impl Task {
    pub(super) fn selection_files(&self, root: &Path) -> Option<SelectionFiles> {
        let approved = self.submission.as_ref()?;
        Some(SelectionFiles {
            root: root.into(),
            art: self.art.clone(),
            images: approved.images.clone(),
            package: self.entry.clone().zip(approved.package_entry),
            executable: self.entry.clone().zip(approved.executable.clone()),
        })
    }

    pub(crate) fn submitted(&self) -> bool {
        self.new_import() && self.submission.is_some()
    }

    /// The selected values have one owner. Hash only stable, ordered fields,
    /// so an edited draft can never inherit the previous publication grant.
    fn selection(&self, art: &Artwork) -> Result<[u8; 32]> {
        let values = (
            self.id,
            &self.source,
            self.source_directory,
            &self.remote,
            self.mode,
            &self.root,
            &self.category,
            &self.destination_name,
            &self.entry,
            self.runner,
            self.native_id,
            &self.name,
            &self.maker,
            &self.details,
            art,
        );
        Ok(Sha256::digest(serde_json::to_vec(&values)?).into())
    }

    pub(super) fn approved_selection(&self) -> bool {
        self.submission.as_ref().is_some_and(|approval| {
            approval.revision <= self.revision
                && self.selection(&self.art).ok() == Some(approval.selection)
        })
    }

    pub(super) fn require_review(&mut self, reason: Issue) {
        if let Some(approval) = self.submission.as_mut() {
            approval.review = Some(reason);
        }
    }

    pub(super) fn check_job<'a>(&self, job: &'a Job) -> Result<&'a storage::RootIdentity> {
        let plan = initial_plan(self)?;
        let source_matches = if let Some(remote) = &self.remote {
            let name = remote
                .location
                .parts
                .last()
                .ok_or_else(|| anyhow!(RESELECT_SOURCE))?;
            storage::download::matches_input(job, &self.root, remote.directory, name)?
        } else {
            job.plan.source == plan.source
        };
        let origin = job
            .target_root
            .as_ref()
            .filter(|origin| **origin != storage::RootIdentity::default())
            .ok_or_else(|| anyhow!("缺少目标库身份"))?;
        ensure!(
            job.id == self.id
                && job.plan.mode == plan.mode
                && source_matches
                && job.plan.library_root == plan.library_root
                && job.source_kind == selected_source_kind(self)
                && plan
                    .destination
                    .as_ref()
                    .is_none_or(|dest| job.plan.destination.as_ref() == Some(dest))
                && self
                    .relocation
                    .as_ref()
                    .and_then(|game| game.managed.as_ref())
                    .is_none_or(
                        |library| library.root == plan.library_root && library.origin == *origin
                    ),
            "导入位置或来源已变化"
        );
        Ok(origin)
    }

    pub(super) fn check_destination<'a>(&self, job: &'a Job) -> Result<&'a storage::RootIdentity> {
        let origin = self.check_job(job)?;
        ensure!(
            job.plan.destination.as_ref() == Some(&pages::destination(self)?)
                && self
                    .submission
                    .as_ref()
                    .is_none_or(|approval| approval.target.as_ref() == Some(origin)),
            "已确认的目标已变化"
        );
        Ok(origin)
    }

    fn matches_manifest(&self, job: &Job, approval: &Submission) -> bool {
        let Some(p) = job.prepared.as_ref() else {
            return false;
        };
        let Some(entry) = self.entry.as_deref() else {
            return false;
        };
        p.job_id == job.id
            && p.generation == job.generation
            && self.matches_entry(p)
            && approval
                .local
                .as_ref()
                .is_none_or(|proof| proof.matches(p, entry))
            && approval
                .archive_entry
                .is_none_or(|stamp| p.entry_stamp(entry) == Some(stamp))
            && (self.runner.platform().is_none()
                || self.native_id.is_some() && approval.generation == job.generation)
    }
}

impl Workflow {
    pub fn submitted(&self, key: &str) -> bool {
        self.tasks.get(key).is_some_and(Task::submitted)
    }

    pub fn submitting(&self, key: &str) -> bool {
        self.tasks
            .get(key)
            .is_some_and(|t| t.new_import() && t.editor.frozen)
    }

    pub fn open_details(&mut self, key: &str) {
        if let Some(task) = self.tasks.get_mut(key).filter(|t| {
            t.import_failed()
                && !t.editor.frozen
                && !self.operations.contains_key(key)
                && !matches!(t.step, Step::Confirm | Step::Review)
        }) {
            task.failure_presentation = FailurePresentation::Open;
            task.bump();
        }
    }

    fn network_allowed(&self, task: &Task) -> bool {
        task.remote.as_ref().is_none_or(|source| {
            self.network
                .connections
                .iter()
                .any(|info| info.can_import(&source.location))
        })
    }

    /// Called by the session after live protections and connection revisions
    /// have been installed. A second call cannot enqueue another verification.
    pub fn resume_submissions(&mut self, db: &Connection) -> Result<Vec<Outcome>> {
        let keys: Vec<_> = self
            .tasks
            .iter()
            .filter(|(key, t)| t.recovering && t.submitted() && !self.operations.contains_key(*key))
            .map(|(key, _)| key.clone())
            .collect();
        let mut outcomes = Vec::new();
        for key in keys {
            let t = self.task(&key)?;
            t.recovering = false;
            if t.step == Step::Entry {
                outcomes.push(self.notice(&key, "来源或启动文件已变化，请重新选择并确认"));
            } else if let Some(issue) = t.issue {
                let body = pages::task_issue(t, issue);
                outcomes.push(self.failure_notice(&key, body));
            } else if let Some(job) = t
                .prepared
                .as_deref()
                .filter(|j| j.state == JobState::Pending)
            {
                let job = job.clone();
                self.queue(&key, Work::Prepare(job, vec![]));
            } else {
                outcomes.extend(self.advance_submission(db, &key, false)?);
            }
        }
        Ok(outcomes)
    }

    pub(super) fn submit(
        &mut self,
        db: &Connection,
        key: &str,
        selected: [String; 4],
    ) -> Result<Vec<Outcome>> {
        if self.tasks[key].entry_needs_review() {
            if !self.tasks[key].in_editor() {
                self.transition(db, key, Step::Metadata)?;
            }
            let task = self.task(key)?;
            task.editor.overlay = editor::Overlay::Entry;
            task.bump();
            return Ok(vec![Outcome::Inform("启动文件已变化，请重新选择")]);
        }
        let task = &self.tasks[key];
        let job = task
            .prepared
            .as_ref()
            .ok_or_else(|| anyhow!("请等待核对来源"))?;
        task.check_job(job)?;
        ensure!(
            matches!(job.state, JobState::Pending | JobState::Ready)
                && (job.state == JobState::Ready || task.issue.is_none())
                && !task.name.trim().is_empty()
                && !editor::blocked(task)
                && (task.mode != Some(ImportMode::Move) || task.step == Step::MoveConfirm)
                && self.source_protection_complete
                && self.network_allowed(task)
                && !self.operations.contains_key(key),
            "请重新核对导入条件"
        );
        let entry = task
            .entry
            .clone()
            .ok_or_else(|| anyhow!("请选择启动文件"))?;
        if let Some(p) = &job.prepared {
            task.check_entry(p)?;
        } else {
            ensure!(
                task.entry_options().any(|(path, kind)| path == entry
                    && kind.is_some_and(|k| runner_for(k) == task.runner))
                    || storage::EntryKind::from_name(&entry)
                        .is_some_and(|k| runner_for(k) == task.runner),
                "启动文件或运行器已变化"
            );
            task.check_platform()?;
        }
        let mut approval = Submission {
            revision: task.revision,
            selection: task.selection(&task.art)?,
            target: job.target_root.clone(),
            makers: makers::bindings(db, &task.maker, &task.details)?,
            local: None,
            archive_entry: None,
            package_entry: None,
            // The preview may still refer to an early read when the files
            // finish. Never rely on the name alone to carry it across.
            // A second confirmation (for example after a maker change) has
            // no live editor. Keep the evidence until an explicit entry pick.
            executable: task
                .submission
                .as_ref()
                .and_then(|prior| prior.executable.clone())
                .or_else(|| match task.retained_entry_check() {
                    Some(model::EntryCheck::Verify(binding)) => Some(binding.clone()),
                    _ => None,
                })
                .or_else(|| task.pe.as_ref().map(|pe| pe.evidence.binding.clone())),
            images: vec![],
            generation: job.generation,
            remote_plan: task.transfer_plan,
            review: None,
        };
        let pending = job.state == JobState::Pending;
        if pending && task.mode == Some(ImportMode::ExtractRar) {
            approval.archive_entry = Some(
                task.copied_entry()
                    .ok_or_else(|| anyhow!("请等待入口解包"))?
                    .stamp(),
            );
        }
        if pending && task.runner.platform().is_some() {
            approval.package_entry = Some(
                task.copied_entry()
                    .ok_or_else(|| anyhow!("请重新核对游戏本体"))?
                    .stamp(),
            );
        }
        let local = (pending && task.remote.is_none()).then(|| job.clone());
        let cache = task.editor.cache.clone().filter(|cache| {
            selected
                .iter()
                .any(|s| Path::new(s).starts_with(cache.path()))
        });
        let batch = cache.as_ref().map(|_| Uuid::new_v4());
        let destination = self.art_dir.clone();
        let needs_io = local.is_some() || selected.iter().any(|s| !s.is_empty());
        let protection_epoch = self.protection_epoch;
        let materialize = move || -> Result<Box<Saved>> {
            if let Some(job) = local {
                approval.local = Some(storage::SourceProof::capture(&job, &entry)?);
            }
            let [cover, hero, logo, icon] = if let Some(cache) = cache {
                cache
                    .stage(
                        &destination,
                        batch.expect("draft has an artwork batch"),
                        &selected,
                    )?
                    .try_into()
                    .map_err(|_| anyhow!(SAVE_IMAGES_FAILED))?
            } else {
                selected
            };
            let art = Artwork {
                cover,
                hero,
                logo,
                icon,
            };
            approval.images = selected_stamps(&destination, &art)?;
            Ok(Box::new(Saved {
                approval,
                art,
                protection_epoch,
            }))
        };
        if !needs_io {
            return self.record_submission(db, key, *materialize()?);
        }
        ensure!(self.saving.len() < MAX_METADATA_WORKERS, "保存队列已满");
        if let Some(id) = batch {
            db.execute(
                "INSERT INTO workflow_art_stages(id,owner) VALUES(?,?)",
                params![id.to_string(), key],
            )?;
        }
        self.token += 1;
        let token = self.token;
        let send = self.send.clone();
        let task_key = key.to_owned();
        std::thread::Builder::new()
            .name("save-import".into())
            .spawn(move || {
                let _ = send.send(WorkerEvent {
                    key: task_key,
                    completion: Completion::Submission(token, materialize()),
                });
            })?;
        self.saving.insert(key.into(), (token, batch));
        let task = self.task(key)?;
        task.pending_meta = None;
        task.editor.frozen = true;
        task.bump();
        Ok(vec![])
    }

    pub(super) fn saved_submission(
        &mut self,
        db: &Connection,
        key: &str,
        token: u64,
        result: Result<Box<Saved>>,
    ) -> Result<Vec<Outcome>> {
        let Some((_, batch)) = self
            .saving
            .get(key)
            .copied()
            .filter(|(active, _)| *active == token)
        else {
            return Ok(vec![]);
        };
        self.saving.remove(key);
        let result = if self.submitting(key) {
            self.task(key)?.editor.frozen = false;
            result
                .and_then(|saved| self.record_submission(db, key, *saved))
                .or_else(|_| self.submission_failed(key))
        } else {
            Ok(vec![])
        };
        if let Some(id) = batch {
            self.release_stage(db, id);
        }
        result
    }

    pub(super) fn submission_failed(&mut self, key: &str) -> Result<Vec<Outcome>> {
        let task = self.task(key)?;
        task.editor.frozen = false;
        if task.step == Step::Preparing
            && !task.submitted()
            && task
                .prepared
                .as_ref()
                .is_some_and(|j| j.state == JobState::Ready)
        {
            let job = task.prepared.clone().unwrap();
            advance_prepared(task, &job)?;
        }
        task.message = "未能保存导入资料，请核对来源、图片和可用空间后重试".into();
        task.bump();
        Ok(vec![Outcome::Inform("未能保存导入资料，已保留选择")])
    }

    fn record_submission(
        &mut self,
        db: &Connection,
        key: &str,
        mut saved: Saved,
    ) -> Result<Vec<Outcome>> {
        let mut next = self.tasks[key].clone();
        let job = next
            .prepared
            .as_ref()
            .ok_or_else(|| anyhow!("缺少文件任务"))?;
        next.check_job(job)?;
        ensure!(
            matches!(
                job.state,
                JobState::Pending | JobState::Ready | JobState::Waiting
            ) && saved.approval.selection == next.selection(&next.art)?
                && saved.approval.generation == job.generation
                && saved.approval.target == job.target_root
                && !self.operations.contains_key(key),
            "文件任务已变化"
        );
        let moving =
            next.step == Step::MoveConfirm && self.protection_epoch == saved.protection_epoch;
        if job.state == JobState::Ready {
            next.clear_issue();
        }
        saved.approval.selection = next.selection(&saved.art)?;
        if let Some(observed) = next.transfer_plan {
            if saved
                .approval
                .remote_plan
                .is_some_and(|prior| prior != observed)
            {
                saved.approval.review = Some(Issue::SourceChanged);
            }
            saved.approval.remote_plan = Some(observed);
        }
        next.submission = Some(saved.approval);
        next.retained_metadata = None;
        next.art = saved.art;
        next.step = Step::Preparing;
        next.confirm_cancel = false;
        let numbered_from = next.editor.numbered_from.take();
        next.finish_editor();
        next.editor.numbered_from = numbered_from;
        next.early_entries.clear();
        if next.runner.platform().is_none() {
            next.probe = entry::Probe::Idle;
        } else if let Some(package) = &mut next.nup {
            package.icon = None;
        }
        next.bump();
        let previous = self.previous_art(db, key);
        save(db, key, &next)?;
        self.stop_discovery(key);
        // Any outstanding optional icon read loses its editor at this point.
        self.pickers.remove(key);
        self.tasks.insert(key.into(), next);
        if let Some(art) = previous {
            self.release_art(db, &art);
        }
        let mut out = vec![Outcome::Submitted(key.into())];
        if let Some(issue) = self.tasks[key].issue {
            let body = pages::task_issue(&self.tasks[key], issue);
            out.push(self.failure_notice(key, body));
        } else {
            // The confirmation is durable. A downstream storage failure
            // must not reopen the dismissed editor or withdraw Submitted.
            match self.advance_submission(db, key, moving) {
                Ok(items) => out.extend(items),
                Err(error) => out.extend(self.storage_retry_needed(
                    key,
                    &error,
                    Some("资料已保存，请核对入库状态"),
                )),
            }
        }
        Ok(out)
    }

    pub(super) fn check_submission(&self, db: &Connection, key: &str, job: &Job) -> Result<()> {
        let t = &self.tasks[key];
        let approval = t
            .submission
            .as_ref()
            .ok_or_else(|| anyhow!("缺少确认记录"))?;
        t.check_job(job)?;
        ensure!(
            approval
                .review
                .is_none_or(|issue| issue == Issue::Conflict && t.replacement.is_some())
                && t.approved_selection()
                && t.matches_manifest(job, approval)
                && approval.target == job.target_root
                && self.source_protection_complete
                && self.network_allowed(t)
                && self.check_makers(db, key)?
                && approval.matches_makers(db, t)?,
            "来源、入口、目标或制作组授权已变化"
        );
        Ok(())
    }

    pub(super) fn reselect_entry(&mut self, db: &Connection, key: &str) -> Result<Vec<Outcome>> {
        let t = self.task(key)?;
        t.require_review(Issue::SourceChanged);
        t.entry = None;
        t.native_id = None;
        t.nup = None;
        t.reset_probe();
        t.step = Step::Entry;
        t.message = "来源或启动文件已变化，请重新选择并确认".into();
        t.bump();
        save(db, key, t)?;
        Ok(vec![
            self.notice(key, "来源或启动文件已变化，请重新选择并确认")
        ])
    }

    pub(super) fn advance_submission(
        &mut self,
        db: &Connection,
        key: &str,
        moving: bool,
    ) -> Result<Vec<Outcome>> {
        let t = &self.tasks[key];
        let Some(approval) = t.submission.as_ref() else {
            return Ok(vec![]);
        };
        if t.recovering
            || t.step != Step::Preparing
            || t.issue.is_some()
            || self.operations.contains_key(key)
            || t.editor.frozen
            || t.confirm_cancel
        {
            return Ok(vec![]);
        }
        let Some(job) = t.prepared.as_deref().filter(|j| j.state == JobState::Ready) else {
            return Ok(vec![]);
        };
        if approval.review == Some(Issue::SourceChanged) || !t.matches_manifest(job, approval) {
            return self.reselect_entry(db, key);
        }
        if let Some(issue) = approval.review.or_else(|| {
            ((t.mode == Some(ImportMode::Move) && !moving)
                || self.check_submission(db, key, job).is_err())
            .then_some(Issue::Review)
        }) {
            return self.publication_failed(db, key, issue);
        }
        if staged(&self.art_dir, &t.art).next().is_some() {
            if !self.pending.iter().any(|(k, _)| k == key)
                && self.active.as_ref().is_none_or(|a| a.key != key)
            {
                let work = Promotion {
                    root: self.art_dir.clone(),
                    art: t.art.clone(),
                    stamps: approval.images.clone(),
                    revision: approval.revision,
                    move_epoch: moving.then_some(self.protection_epoch),
                };
                self.queue(key, Work::Promote(Box::new(work)));
            }
            return Ok(vec![]);
        }
        self.publish_ready(db, key)
            .or_else(|error| self.publication_start_failed(db, key, error, None))
    }
}

mod artwork;
use artwork::staged;
pub(crate) use artwork::Promotion;

#[cfg(test)]
mod tests;
