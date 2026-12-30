//! A group owns one slot and one active marker. Keep original per-item trash
//! tickets even during undo so recovery never has to reconstruct names.
use super::*;
use storage::MediaBatch;
use uuid::Uuid;
use wdeck_storage::media::{Entry, MAX_BATCH};

enum Work {
    Trash(Vec<Entry>),
    Recheck,
    Undo,
}

pub(crate) enum Update {
    Checkpoint(
        Uuid,
        ControlRequest,
        String,
        Option<String>,
        bool,
        Sender<bool>,
    ),
    Finished(Uuid, Box<Intent>, Vec<String>, Result<()>),
}

fn summary(batch: &MediaBatch) -> String {
    if batch.restoring {
        format!("已恢复 {} / {} 项", batch.restored, batch.done)
    } else {
        format!(
            "已回收 {} 项，失败 {} 项，未执行 {} 项，待核对 {} 项",
            batch.done,
            batch.failed,
            batch
                .total
                .saturating_sub(batch.done + batch.failed + batch.pending),
            batch.pending
        )
    }
}

impl FileTasks {
    pub(crate) fn media_retention(
        &self,
        db: &rusqlite::Connection,
    ) -> Result<Option<wdeck_storage::media::Retention>> {
        if self.busy() {
            return Ok(None);
        }
        let cutoff = db::now().saturating_sub(MAX_AGE);
        let mut keys = std::collections::HashSet::new();
        let mut stmt = db.prepare(
            "SELECT m.media FROM file_action_members m JOIN media_batches b ON m.owner=b.id
             WHERE (NOT b.settled OR b.updated>=?1) AND m.restore!=2",
        )?;
        for key in stmt.query_map([cutoff], |r| r.get::<_, String>(0))? {
            keys.insert(key?);
        }
        // A package may also have been moved from Files as one directory.
        for record in self
            .records
            .values()
            .filter(|r| !r.settled || (r.intent.admits_undo() && r.updated >= cutoff))
        {
            if let Some(id) = record
                .intent
                .source()
                .and_then(Path::file_name)
                .and_then(|n| n.to_str())
                .and_then(|name| name.strip_prefix("wDeck-"))
            {
                keys.insert(id.to_owned());
            }
        }
        Ok(Some(wdeck_storage::media::Retention::new(
            keys,
            self.media_epoch.clone(),
        )))
    }

    pub(super) fn media_details(
        &self,
        mut page: Page,
        record: &Record,
        batch: &MediaBatch,
    ) -> Page {
        let id = record.intent.id();
        page.title = intent_label(&record.intent).into();
        page.note = if record.note.is_empty() {
            summary(batch)
        } else {
            record.note.clone()
        };
        page.path("organize-source", "图库", &batch.root);
        if let Some(job) = self.running.as_ref().filter(|job| job.id == id) {
            if let Some(progress) = job.progress {
                page.progress = format!("已处理 {} 项", progress.entries);
            }
            page.push(action("organize-stop", "请求取消"));
        } else if !record.settled {
            page.push(action("organize-recheck", "重新核对"));
            if batch.restoring {
                page.push(action("organize-undo", "继续整体恢复"));
            } else if record.intent.phase == Phase::Prepared && batch.pending > 0 {
                page.push(action("organize-keep", "保留现状并结束核对"));
            }
        } else if record.intent.admits_undo() && db::now().saturating_sub(record.updated) <= MAX_AGE
        {
            page.push(action("organize-undo", "核对撤销"));
            page.push(action("organize-forget", "放弃从记录撤销"));
        }
        page.push(action("organize-history", "操作记录"));
        page.push(action("organize-close", "返回").cancel());
        page
    }

    fn media_job(&self) -> Option<(&Running, &MediaBatch)> {
        let job = self.running.as_ref()?;
        Some((job, self.records.get(&job.id)?.intent.batch.as_deref()?))
    }
}

fn header(entries: &[Entry], home: &Path) -> Result<Intent> {
    ensure!(
        (1..=MAX_BATCH).contains(&entries.len()),
        "一次最多回收 {MAX_BATCH} 项，请分批选择"
    );
    let root = entries[0].root().to_owned();
    let mut unique = std::collections::HashSet::new();
    let mut bytes = 0u64;
    for entry in entries {
        ensure!(
            entry.root() == root && unique.insert(&entry.id),
            "图库选择已变化，请重新选择"
        );
        bytes = bytes.checked_add(entry.bytes).context("总大小超出范围")?;
    }
    // Bounds include escaped source/trash names, percent-encoded trashinfo,
    // directory evidence and the complete undo receipt. No extra undo row.
    let reserved =
        (8192 + 8 * (home.as_os_str().len() + root.as_os_str().len() + 255)) * entries.len();
    ensure!(
        reserved < MAX_HISTORY_BYTES,
        "回收票据超过记录容量，请分批选择"
    );
    Ok(Intent::media_batch(
        MediaBatch {
            root,
            total: entries.len(),
            done: 0,
            failed: 0,
            pending: 0,
            restored: 0,
            restoring: false,
            reserved,
        },
        bytes,
    ))
}

impl Core {
    pub(crate) fn trash_media(&mut self, entries: Vec<Entry>) -> Result<()> {
        let intent = header(&entries, &self.paths.home)?;
        self.start_media(intent, Work::Trash(entries))
    }

    pub(crate) fn media_token(&self) -> Option<Uuid> {
        self.files_tasks.media_job().map(|(run, _)| run.run)
    }
    pub(crate) fn cancel_media_trash(&self) {
        if let Some((job, _)) = self.files_tasks.media_job() {
            job.cancel.cancel();
        }
    }

    pub(crate) fn media_trash_progress(&self) -> Option<String> {
        let (job, batch) = self.files_tasks.media_job()?;
        let phase = if job.cancel.is_cancelled() {
            "正在取消"
        } else if matches!(job.kind, RunKind::Recheck) {
            "正在核对"
        } else if batch.restoring {
            "正在恢复"
        } else {
            "正在回收"
        };
        let total = if batch.restoring {
            batch.done
        } else {
            batch.total
        };
        Some(format!(
            "{phase} {} / {total} 项",
            job.progress.map_or(0, |p| p.entries)
        ))
    }

    pub(super) fn resume_media(&mut self, intent: Intent, undo: bool) -> Result<()> {
        let id = intent.id();
        self.files_tasks.view = Some(View::Details(id));
        let work = if undo { Work::Undo } else { Work::Recheck };
        if let Err(error) = self.start_media(intent, work) {
            self.inform(error.to_string());
        }
        self.files_tasks.present(&self.ui);
        Ok(())
    }

    fn start_media(&mut self, mut intent: Intent, work: Work) -> Result<()> {
        let writes = !matches!(work, Work::Recheck);
        ensure!(
            !writes || self.steam_mutations_allowed(),
            "{}",
            crate::catalog::STEAM_PROTECTION_INCOMPLETE
        );
        ensure!(
            !self.files_tasks.busy()
                && !self.patch_jobs.busy()
                && !self.transfers.busy()
                && !self.updater.prevent_sleep()
                && self.admit_task(),
            "请先完成正在处理的系统或文件操作"
        );
        let id = intent.id();
        let mut rows = Vec::new();
        let batch = intent.batch.as_mut().context("缺少回收记录")?;
        if !matches!(work, Work::Trash(_)) {
            let record = self.files_tasks.records.get(&id).context("记录不可用")?;
            ensure!(
                !record.settled
                    || (matches!(work, Work::Undo)
                        && record.intent.admits_undo()
                        && db::now().saturating_sub(record.updated) <= MAX_AGE),
                "无法撤销该记录"
            );
            let mut sql = self.db.prepare(
                "SELECT media,data,restore FROM file_action_members WHERE owner=?1 LIMIT 257",
            )?;
            let mut found = sql.query([id.to_string()])?;
            let mut bytes = 0;
            while let Some(row) = found.next()? {
                let key: String = row.get(0)?;
                let data: String = row.get(1)?;
                bytes += key.len() + data.len();
                ensure!(
                    rows.len() < batch.total && bytes <= batch.reserved,
                    "回收票据超过限制"
                );
                rows.push((key, data, row.get::<_, u8>(2)?));
            }
            if matches!(work, Work::Undo) {
                ensure!(
                    batch.done > 0 && (record.settled || batch.restoring),
                    "请先核对中断的回收操作"
                );
                batch.restoring = true;
            }
        }
        intent.phase = Phase::Approved;
        intent.reversible = false;
        if self
            .files_tasks
            .record(&self.db, intent.clone(), false, String::new())
            .is_err()
        {
            self.update_file_claims()?;
            anyhow::bail!("无法预留回收和撤销记录，请分批选择或核对文件操作记录");
        }
        self.update_file_claims()?;
        let protected = self.file_protected(Some(id));
        let cancel = Cancellation::default();
        let token = Uuid::new_v4();
        self.files_tasks.running = Some(Running {
            id,
            run: token,
            protected: protected.clone(),
            kind: if writes {
                RunKind::Execute
            } else {
                RunKind::Recheck
            },
            last_control: 0,
            cancel: cancel.clone(),
            progress: None,
        });
        let home = self.paths.home.clone();
        let output = self.files_tasks.send.clone();
        std::thread::spawn(move || {
            let mut worker = Worker {
                token,
                output,
                sequence: 0,
                cancel,
                removed: Vec::new(),
            };
            let result = (|| -> Result<()> {
                let protected = if writes {
                    crate::catalog::live_steam_protection(protected)?
                } else {
                    protected
                };
                let batch = intent.batch.as_mut().context("missing media group")?;
                match work {
                    Work::Trash(entries) => worker.trash(entries, batch, &home, &protected),
                    Work::Undo | Work::Recheck => {
                        worker.reconcile(rows, batch, &home, &protected, writes)
                    }
                }
            })();
            let _ = worker.output.send(Report::Media(Box::new(Update::Finished(
                token,
                Box::new(intent),
                worker.removed,
                result,
            ))));
        });
        Ok(())
    }

    pub(super) fn media_report(&mut self, update: Update) -> Result<()> {
        match update {
            Update::Checkpoint(token, control, key, data, mutation, answer) => {
                let Some((run, batch)) =
                    self.files_tasks.media_job().filter(|(r, _)| r.run == token)
                else {
                    let _ = answer.send(false);
                    return Ok(());
                };
                let id = run.id;
                let valid = (!mutation
                    || (self.share.media_allowed(token)
                        && run.kind.writes()
                        && !run.cancel.is_cancelled()
                        && run.protected == self.file_protected(Some(id))
                        && self.steam_mutations_allowed()))
                    && data
                        .as_ref()
                        .is_none_or(|d| key.len() + d.len() <= batch.reserved / batch.total);
                let accepted = valid
                    && self
                        .files_tasks
                        .running
                        .as_mut()
                        .is_some_and(|run| control.claim(&mut run.last_control))
                    && save_member(&self.db, id, &key, data.as_deref(), mutation).is_ok();
                let _ = answer.send(accepted);
            }
            Update::Finished(token, intent, removed, result) => {
                let mut intent = *intent;
                let id = intent.id();
                let Some(run) = self.files_tasks.take_finished(token, id) else {
                    return Ok(());
                };
                let web = self.share.take_trash(token);
                let all_done = result.is_ok()
                    && !run.cancel.is_cancelled()
                    && intent
                        .batch
                        .as_ref()
                        .is_some_and(|b| b.done == b.total && b.pending == 0 && b.failed == 0);
                let (settled, mut note, path) = settle_group(
                    &self.db,
                    &mut intent,
                    result.is_ok(),
                    run.cancel.is_cancelled(),
                )?;
                let recorded = self
                    .files_tasks
                    .record(&self.db, intent, settled, note.clone())
                    .is_ok();
                if let Some(web) = web {
                    web.finish(recorded && settled && all_done, removed.len());
                }
                if !recorded {
                    note = "未能保存结果，请从文件操作记录重新核对".into();
                }
                self.update_file_claims()?;
                self.ui.emit(
                    Role::Files,
                    Event::FileAction(FileActionEvent::Refresh(vec![path])),
                );
                if matches!(self.files_tasks.view, Some(View::Details(view)) if view == id) {
                    self.files_tasks.present(&self.ui);
                }
                self.local_banner("截图库", &note);
                self.media_files_changed(removed)?;
            }
        }
        Ok(())
    }
}

fn settle_group(
    db: &rusqlite::Connection,
    intent: &mut Intent,
    success: bool,
    cancelled: bool,
) -> Result<(bool, String, PathBuf)> {
    let id = intent.id();
    let batch = intent.batch.as_mut().context("missing media group")?;
    // Restore is resumable from the durable per-member state. Once
    // the worker stops, even unreadable trash must not reserve
    // the whole gallery. Keep the remaining undo authorization.
    let restoring = batch.restoring;
    if restoring {
        let (attempted, completed): (i64,i64) = db.query_row(
                        "SELECT COUNT(*), COUNT(*) FILTER(WHERE restore=2) FROM file_action_members WHERE owner=?1 AND restore!=0",
                        [id.to_string()], |row| Ok((row.get(0)?, row.get(1)?)))?;
        batch.restored = usize::try_from(completed)?;
        batch.restoring = attempted > 0;
    }
    let settled = restoring || (success && batch.pending == 0);
    intent.phase = if settled {
        Phase::Done
    } else if success {
        Phase::Prepared
    } else {
        Phase::Approved
    };
    intent.reversible = settled && batch.done > batch.restored;
    if settled {
        let length: i64 = db.query_row(
                        "SELECT COALESCE(SUM(length(CAST(data AS BLOB))+length(media)),0) FROM file_action_members WHERE owner=?1",
                        [id.to_string()], |r| r.get(0))?;
        // Leave space for future updates to this same header.
        batch.reserved = usize::try_from(length)? + RECOVERY_RECORD_HEADROOM;
    }
    let mut note = summary(batch);
    if restoring && batch.restored < batch.done {
        note = format!(
            "已恢复 {} / {} 项。请核对回收站与原位置，可继续恢复或放弃撤销。",
            batch.restored, batch.done
        );
    } else if !settled {
        note += if cancelled {
            "。已取消，请核对操作记录"
        } else {
            "。请核对操作记录"
        };
    }
    let path = batch.root.clone();
    Ok((settled, note, path))
}

fn save_member(
    db: &rusqlite::Connection,
    id: Uuid,
    key: &str,
    data: Option<&str>,
    mutation: bool,
) -> Result<()> {
    let rows = if let Some(data) = data {
        db.execute(
            "INSERT INTO file_action_members(owner,media,data) VALUES (?1,?2,?3)
             ON CONFLICT(owner,media) DO UPDATE SET data=excluded.data WHERE restore=0",
            rusqlite::params![id.to_string(), key, data],
        )?
    } else {
        // The original ticket remains immutable. Resolve only an interrupted
        // attempt by inspecting the filesystem, never a completed member.
        let sql = if mutation {
            "UPDATE file_action_members SET restore=1 WHERE owner=?1 AND media=?2 AND restore IN (0,1)"
        } else {
            "UPDATE file_action_members SET restore=2 WHERE owner=?1 AND media=?2 AND restore=1"
        };
        db.execute(sql, rusqlite::params![id.to_string(), key])?
    };
    ensure!(rows == 1, "unexpected media checkpoint");
    Ok(())
}

struct Worker {
    token: Uuid,
    output: Sender<Report>,
    sequence: u64,
    cancel: Cancellation,
    removed: Vec<String>,
}

impl Worker {
    fn checkpoint(&mut self, key: &str, data: Option<String>, mutation: bool) -> Result<()> {
        self.sequence += 1;
        acknowledgement(
            &self.output,
            self.sequence,
            Duration::from_secs(4),
            |control, answer| {
                Report::Media(Box::new(Update::Checkpoint(
                    self.token,
                    control,
                    key.to_owned(),
                    data,
                    mutation,
                    answer,
                )))
            },
        )
    }

    fn progress(&self, entries: usize) {
        let _ = self.output.try_send(Report::Progress(
            self.token,
            wdeck_storage::Progress {
                phase: wdeck_storage::WorkPhase::Verify,
                entries,
                total: None,
                bytes: 0,
                download: None,
            },
        ));
    }

    fn trash(
        &mut self,
        entries: Vec<Entry>,
        batch: &mut MediaBatch,
        home: &Path,
        protected: &[PathBuf],
    ) -> Result<()> {
        // Review every member of the frozen selection before the first move.
        let mut plans = Vec::with_capacity(entries.len());
        for entry in entries {
            if self.cancel.is_cancelled() {
                return Ok(());
            }
            let intent = entry.review_trash(home, protected, &self.cancel).ok();
            plans.push((entry, intent));
        }
        for (entry, mut plan) in plans {
            if self.cancel.is_cancelled() {
                break;
            }
            if let Some(intent) = plan.as_mut() {
                // Respect cancellation between items. Once the durable ticket
                // is acknowledged, finish that rename and retain its receipt.
                let item = Cancellation::default();
                let run = storage::Execution {
                    home,
                    protected,
                    cancel: &item,
                    options: &Default::default(),
                    source_scope: None,
                };
                let mut interrupted = false;
                let result = intent.execute(&run, |state| {
                    if state.phase == Phase::Approved {
                        let gate = self
                            .checkpoint(&entry.id, Some(serde_json::to_string(state)?), true)
                            .and_then(|()| {
                                crate::catalog::recheck_steam_scope(protected, state.claims())
                            });
                        if gate.is_ok() {
                            entry.verify_selection()?;
                        }
                        interrupted = gate.is_err();
                        gate?;
                    }
                    Ok(())
                });
                if result.is_err() {
                    // Distinguish an unperformed move from a late fsync
                    // failure and from a ticket needing manual inspection.
                    let _ = intent.inspect_media_retirement(&item);
                }
                self.classify(batch, &entry.id, intent);
                if interrupted {
                    anyhow::bail!("media operation revoked");
                }
            } else {
                batch.failed += 1;
            }
            self.checkpoint(&entry.id, Some(serde_json::to_string(&plan)?), false)?;
            self.progress(batch.done + batch.failed + batch.pending);
        }
        Ok(())
    }

    fn classify(&mut self, batch: &mut MediaBatch, key: &str, intent: &Intent) {
        if intent.admits_undo() {
            batch.done += 1;
            self.removed.push(key.to_owned());
        } else if intent.phase == Phase::KeptBoth {
            batch.failed += 1;
        } else {
            batch.pending += 1;
        }
    }

    fn reconcile(
        &mut self,
        rows: Vec<(String, String, u8)>,
        batch: &mut MediaBatch,
        home: &Path,
        protected: &[PathBuf],
        writes: bool,
    ) -> Result<()> {
        if !batch.restoring {
            batch.done = 0;
            batch.failed = 0;
            batch.pending = 0;
        }
        let mut restored = 0;
        let mut undo = Vec::new();
        for (key, data, restore) in rows {
            self.cancel.check()?;
            let Some(mut intent) = serde_json::from_str::<Option<Intent>>(&data)? else {
                if !batch.restoring {
                    batch.failed += 1;
                }
                continue;
            };
            ensure!(
                intent.batch.is_none()
                    && intent.kind == Kind::Trash
                    && intent.source().and_then(Path::parent) == Some(batch.root.as_path()),
                "invalid media ticket"
            );
            if !batch.restoring {
                if !intent.complete() {
                    let _ = intent.inspect_media_retirement(&self.cancel);
                    self.checkpoint(&key, Some(serde_json::to_string(&intent)?), false)?;
                }
                self.classify(batch, &key, &intent);
                self.progress(batch.done + batch.failed + batch.pending);
            } else if intent.admits_undo() {
                if restore == 2 {
                    restored += 1;
                    continue;
                }
                let mut inverse = intent.reverse()?;
                if restore == 1 {
                    inverse.inspect(&self.cancel)?;
                    if inverse.complete() {
                        self.checkpoint(&key, None, false)?;
                        restored += 1;
                        continue;
                    }
                }
                undo.push((key, inverse));
            }
        }
        if !batch.restoring {
            return Ok(());
        }
        ensure!(restored + undo.len() == batch.done, "missing media tickets");
        batch.restored = restored;
        if !writes {
            return Ok(());
        }
        for (_, inverse) in &undo {
            self.cancel.check()?;
            inverse.review_trash_restore(protected, &self.cancel)?;
        }
        for (key, mut inverse) in undo {
            self.cancel.check()?;
            self.checkpoint(&key, None, true)?;
            crate::catalog::recheck_steam_scope(protected, inverse.claims())?;
            let run = storage::Execution {
                home,
                protected,
                cancel: &Cancellation::default(),
                options: &Default::default(),
                source_scope: None,
            };
            inverse.execute(&run, |_| Ok(()))?;
            self.checkpoint(&key, None, false)?;
            batch.restored += 1;
            self.progress(batch.restored);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use wdeck_storage::media::Library;

    #[test]
    fn batch_reserves_one_slot_across_restart_and_refuses_oversize() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;
        let root = tmp.path().join("media");
        fs::create_dir(&root)?;
        for i in 0..=MAX_BATCH {
            fs::write(root.join(format!("media-{i}.mp4")), [])?;
        }
        let library = Library::new(root.clone(), tmp.path().to_owned());
        let entries = library.scan(&Cancellation::default())?;
        assert_eq!(entries.len(), MAX_BATCH + 1);
        assert!(header(&entries, tmp.path()).is_err());
        let db = rusqlite::Connection::open_in_memory()?;
        install_schema(&db)?;
        let mut tasks = FileTasks::open(&db, tmp.path(), None)?;
        let intent = header(&entries[..MAX_BATCH], tmp.path())?;
        let id = intent.id();
        tasks.record(&db, intent, false, String::new())?;
        drop(tasks);
        let mut tasks = FileTasks::open(&db, tmp.path(), None)?;
        assert_eq!(tasks.claims(), [root]);
        assert_eq!(tasks.records.len(), 1);
        assert_eq!(
            tasks.records[&id].intent.batch.as_ref().unwrap().total,
            MAX_BATCH
        );
        let mut full = header(&entries[..MAX_BATCH], tmp.path())?;
        full.batch.as_mut().unwrap().reserved = MAX_HISTORY_BYTES;
        assert!(tasks.record(&db, full, false, String::new()).is_err());
        assert_eq!(tasks.records.len(), 1);
        Ok(())
    }

    #[test]
    fn media_batch_keeps_replacements_and_cancels_between_complete_items() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;
        let root = tmp.path().join("media");
        fs::create_dir(&root)?;
        for i in 0..131 {
            fs::write(root.join(format!("{i}.mp4")), b"fixture")?;
        }
        let library = Library::new(root.clone(), tmp.path().to_owned());
        let cancel = Cancellation::default();
        let entries = library.scan(&cancel)?;
        let stale = root.join(&entries[0].title);
        fs::rename(&stale, root.join("old"))?;
        fs::write(&stale, b"replacement")?;
        let mut batch = *header(&entries, tmp.path())?.batch.unwrap();
        let (output, rx) = bounded(8);
        let mut worker = Worker {
            token: Uuid::new_v4(),
            output,
            sequence: 0,
            cancel: cancel.clone(),
            removed: Vec::new(),
        };
        let approvals = std::thread::spawn(move || {
            let mut allowed = 0;
            let mut last = 0;
            while let Ok(report) = rx.recv() {
                if let Report::Media(update) = report {
                    if let Update::Checkpoint(_, request, _, _, mutation, reply) = *update {
                        if mutation {
                            allowed += 1;
                            if allowed == 129 {
                                cancel.cancel();
                            }
                        }
                        let _ = reply.send(request.claim(&mut last));
                    }
                }
            }
            allowed
        });
        worker.trash(entries, &mut batch, tmp.path(), &[])?;
        assert_eq!(worker.removed.len(), 129);
        drop(worker);
        assert_eq!(approvals.join().unwrap(), 129);
        assert_eq!((batch.done, batch.failed, batch.pending), (129, 1, 0));
        assert_eq!(fs::read(stale)?, b"replacement");
        assert_eq!(library.scan(&Cancellation::default())?.len(), 2);
        Ok(())
    }

    #[test]
    fn media_repair_and_group_restore_check_all_names_before_moving() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;
        let root = tmp.path().join("media");
        fs::create_dir(&root)?;
        for name in ["a.mp4", "b.mp4"] {
            fs::write(root.join(name), b"video")?;
        }
        let library = Library::new(root.clone(), tmp.path().to_owned());
        let cancel = Cancellation::default();
        let entries = library.scan(&cancel)?;
        let mut batch = *header(&entries, tmp.path())?.batch.unwrap();
        let mut rows = Vec::new();
        let run = storage::Execution {
            home: tmp.path(),
            protected: &[],
            cancel: &cancel,
            options: &Default::default(),
            source_scope: None,
        };
        for entry in entries {
            let mut intent = entry.review_trash(tmp.path(), &[], &cancel)?;
            let mut checkpoint = String::new();
            intent.execute(&run, |state| {
                if state.phase == Phase::Approved {
                    checkpoint = serde_json::to_string(state)?;
                }
                Ok(())
            })?;
            rows.push((entry.id, checkpoint, 0));
        }
        let (output, rx) = bounded(8);
        let mut worker = Worker {
            token: Uuid::new_v4(),
            output,
            sequence: 0,
            cancel,
            removed: Vec::new(),
        };
        let agent = std::thread::spawn(move || {
            let mut saved = Vec::new();
            let mut last = 0;
            while let Ok(report) = rx.recv() {
                if let Report::Media(update) = report {
                    if let Update::Checkpoint(_, request, key, data, _, reply) = *update {
                        if let Some(data) = data {
                            saved.push((key, data, 0));
                        }
                        let _ = reply.send(request.claim(&mut last));
                    }
                }
            }
            saved
        });
        worker.reconcile(rows, &mut batch, tmp.path(), &[], false)?;
        drop(worker);
        let saved = agent.join().unwrap();
        assert_eq!((batch.done, batch.pending), (2, 0));
        assert_eq!(saved.len(), 2);
        batch.restoring = true;
        let (output, rx) = bounded(8);
        let mut worker = Worker {
            token: Uuid::new_v4(),
            output,
            sequence: 0,
            cancel: Cancellation::default(),
            removed: Vec::new(),
        };
        let agent = std::thread::spawn(move || {
            let mut last = 0;
            while let Ok(report) = rx.recv() {
                if let Report::Media(update) = report {
                    if let Update::Checkpoint(_, request, _, _, _, reply) = *update {
                        let _ = reply.send(request.claim(&mut last));
                    }
                }
            }
        });
        let target = serde_json::from_str::<Intent>(&saved[1].1)?
            .source()
            .unwrap()
            .to_owned();
        fs::write(&target, b"occupied")?;
        assert!(worker
            .reconcile(saved.clone(), &mut batch, tmp.path(), &[], true)
            .is_err());
        assert_eq!(fs::read(&target)?, b"occupied");
        assert_eq!(library.scan(&Cancellation::default())?.len(), 1);
        fs::remove_file(&target)?;
        worker.reconcile(saved.clone(), &mut batch, tmp.path(), &[], true)?;
        assert_eq!(batch.restored, 2);
        // Rechecking after a crash does not reapply already restored members.
        let applied = saved.into_iter().map(|(k, d, _)| (k, d, 1)).collect();
        worker.reconcile(applied, &mut batch, tmp.path(), &[], false)?;
        assert_eq!(batch.restored, 2);
        drop(worker);
        agent.join().unwrap();
        Ok(())
    }
}

// Compatibility tests use the v8 reader's SQL and simulate writes on the
// same DB without giving the earlier reader any knowledge of media tables.
#[cfg(test)]
mod journal_tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};
    use wdeck_storage::media::Library;

    fn fixture() -> Result<(tempfile::TempDir, rusqlite::Connection, Library, FileTasks)> {
        let tmp = tempfile::tempdir()?;
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;
        let root = tmp.path().join("media");
        fs::create_dir(&root)?;
        for name in ["a.mp4", "b.mp4"] {
            fs::write(root.join(name), b"fixture")?;
        }
        let db = rusqlite::Connection::open(tmp.path().join("library.sqlite"))?;
        db.pragma_update(None, "user_version", 8)?;
        install_schema(&db)?;
        let tasks = FileTasks::open(&db, tmp.path(), None)?;
        let library = Library::new(root, tmp.path().to_owned());
        Ok((tmp, db, library, tasks))
    }

    #[test]
    fn v8_ledger_can_fill_without_losing_a_batch_or_blocking_reopen() -> Result<()> {
        let (tmp, db, library, mut tasks) = fixture()?;
        let cancel = Cancellation::default();
        let entries = library.scan(&cancel)?;
        let intent = header(&entries, tmp.path())?;
        let id = intent.id();
        tasks.record(&db, intent.clone(), false, String::new())?;
        let source = entries[0].review_trash(tmp.path(), &[], &cancel)?;
        save_member(
            &db,
            id,
            &entries[0].id,
            Some(&serde_json::to_string(&source)?),
            true,
        )?;
        drop(tasks);
        drop(db);
        let old = rusqlite::Connection::open(tmp.path().join("library.sqlite"))?;
        let version: i64 = old.pragma_query_value(None, "user_version", |r| r.get(0))?;
        assert_eq!(version, 8);
        assert_eq!(
            old.query_row("SELECT COUNT(*) FROM file_actions", [], |r| r
                .get::<_, i64>(0))?,
            0
        );
        assert!(
            fs::read_dir(tmp.path().join("filesystem-operations"))?.all(|e| !e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("file-"))
        );
        let mut legacy = serde_json::to_value(source)?;
        assert!(legacy.get("batch").is_none());
        for _ in 0..MAX_HISTORY {
            let key = Uuid::new_v4().to_string();
            legacy["id"] = key.clone().into();
            old.execute(
                "INSERT INTO file_actions(id,updated,settled,data) VALUES(?1,?2,0,?3)",
                rusqlite::params![key, db::now(), legacy.to_string()],
            )?;
        }
        let count = old
            .prepare(
                "SELECT data, updated, settled FROM file_actions ORDER BY updated DESC LIMIT 129",
            )?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(count.len(), MAX_HISTORY);
        assert!(count
            .iter()
            .all(|s| serde_json::from_str::<Intent>(s).unwrap().batch.is_none()));
        drop(old);
        let new = rusqlite::Connection::open(tmp.path().join("library.sqlite"))?;
        install_schema(&new)?;
        let mut reopened = FileTasks::open(&new, tmp.path(), None)?;
        assert_eq!(reopened.records.len(), MAX_HISTORY + 1);
        assert!(!reopened.records[&id].settled);
        assert!(reopened
            .record(&new, header(&entries, tmp.path())?, false, String::new())
            .is_err());
        let mut finished = intent;
        finished.phase = Phase::Done;
        reopened.record(&new, finished, true, "保留原件".into())?;
        assert_eq!(
            reopened.records[&id]
                .intent
                .batch
                .as_ref()
                .unwrap()
                .reserved,
            0
        );
        assert_eq!(
            new.query_row("SELECT COUNT(*) FROM file_action_members", [], |r| r
                .get::<_, i64>(0))?,
            0
        );
        assert_eq!(
            FileTasks::open(&new, tmp.path(), None)?.records.len(),
            MAX_HISTORY + 1
        );
        Ok(())
    }

    #[test]
    fn history_byte_pressure_evicts_completed_but_never_open_batches() -> Result<()> {
        let (tmp, db, library, mut tasks) = fixture()?;
        let entries = library.scan(&Cancellation::default())?;
        let mut previous = header(&entries, tmp.path())?;
        previous.phase = Phase::Done;
        let old = previous.id();
        tasks.record(&db, previous, true, String::new())?;
        let pending = header(&entries, tmp.path())?;
        let id = pending.id();
        tasks.record(&db, pending, false, String::new())?;
        let needed = MAX_HISTORY_BYTES - tasks.records[&id].cost;
        tasks.trim_history(&db, MAX_HISTORY, needed)?;
        assert!(!tasks.records.contains_key(&old));
        assert!(tasks.records.contains_key(&id));
        Ok(())
    }

    fn restore_rows(db: &rusqlite::Connection) -> Result<Vec<(String, String, u8)>> {
        let mut sql =
            db.prepare("SELECT media, data, restore FROM file_action_members ORDER BY media")?;
        let rows = sql.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn restore_some(
        db: rusqlite::Connection,
        home: &Path,
        batch: &mut MediaBatch,
        id: Uuid,
        stop: bool,
    ) -> Result<rusqlite::Connection> {
        let rows = restore_rows(&db)?;
        let (output, rx) = bounded(8);
        let cancel = Cancellation::default();
        let mut worker = Worker {
            token: Uuid::new_v4(),
            output,
            sequence: 0,
            cancel: cancel.clone(),
            removed: Vec::new(),
        };
        let agent = std::thread::spawn(move || {
            let mut last = 0;
            while let Ok(report) = rx.recv() {
                if let Report::Media(update) = report {
                    if let Update::Checkpoint(_, request, key, data, mutation, answer) = *update {
                        assert!(request.claim(&mut last));
                        save_member(&db, id, &key, data.as_deref(), mutation).unwrap();
                        if stop && !mutation {
                            cancel.cancel();
                        }
                        let _ = answer.send(true);
                    }
                }
            }
            db
        });
        let result = worker.reconcile(rows, batch, home, &[], true);
        assert_eq!(result.is_err(), stop);
        drop(worker);
        Ok(agent.join().unwrap())
    }

    #[test]
    fn cleared_trash_releases_claim_and_abandoning_undo_frees_members() -> Result<()> {
        let (tmp, db, library, mut tasks) = fixture()?;
        let cancel = Cancellation::default();
        let entries = library.scan(&cancel)?;
        let mut group = header(&entries[..1], tmp.path())?;
        let id = group.id();
        tasks.record(&db, group.clone(), false, String::new())?;
        let mut intent = entries[0].review_trash(tmp.path(), &[], &cancel)?;
        let run = storage::Execution {
            home: tmp.path(),
            protected: &[],
            cancel: &cancel,
            options: &Default::default(),
            source_scope: None,
        };
        intent.execute(&run, |_| Ok(()))?;
        save_member(
            &db,
            id,
            &entries[0].id,
            Some(&serde_json::to_string(&intent)?),
            false,
        )?;
        for item in fs::read_dir(tmp.path().join(".local/share/Trash/files"))? {
            fs::remove_file(item?.path())?;
        }
        let batch = group.batch.as_mut().unwrap();
        batch.done = 1;
        batch.restoring = true;
        let (output, _rx) = bounded(8);
        let mut worker = Worker {
            token: Uuid::new_v4(),
            output,
            sequence: 0,
            cancel,
            removed: vec![],
        };
        assert!(worker
            .reconcile(restore_rows(&db)?, batch, tmp.path(), &[], true)
            .is_err());
        let (settled, note, _) = settle_group(&db, &mut group, false, false)?;
        assert!(settled && group.admits_undo());
        tasks.record(&db, group.clone(), settled, note)?;
        assert!(tasks.claims().is_empty());
        assert_eq!(restore_rows(&db)?.len(), 1);
        group.reversible = false;
        tasks.record(&db, group, true, String::new())?;
        assert!(restore_rows(&db)?.is_empty());
        assert_eq!(
            tasks.records[&id].intent.batch.as_ref().unwrap().reserved,
            0
        );
        Ok(())
    }

    #[test]
    fn completed_restore_is_not_reopened_when_user_edits_it_before_resume() -> Result<()> {
        let (tmp, db, library, mut tasks) = fixture()?;
        let cancel = Cancellation::default();
        let entries = library.scan(&cancel)?;
        let mut group = header(&entries, tmp.path())?;
        let id = group.id();
        tasks.record(&db, group.clone(), false, String::new())?;
        for entry in entries {
            let mut intent = entry.review_trash(tmp.path(), &[], &cancel)?;
            let run = storage::Execution {
                home: tmp.path(),
                protected: &[],
                cancel: &cancel,
                options: &Default::default(),
                source_scope: None,
            };
            intent.execute(&run, |_| Ok(()))?;
            save_member(
                &db,
                id,
                &entry.id,
                Some(&serde_json::to_string(&intent)?),
                false,
            )?;
        }
        let batch = group.batch.as_mut().unwrap();
        batch.done = 2;
        batch.restoring = true;
        let db = restore_some(db, tmp.path(), batch, id, true)?;
        let saved = restore_rows(&db)?;
        assert_eq!((saved[0].2, saved[1].2), (2, 0));
        let edited = serde_json::from_str::<Intent>(&saved[0].1)?
            .source()
            .unwrap()
            .to_owned();
        fs::write(&edited, b"edited after restore")?;
        drop(db);
        let new = rusqlite::Connection::open(tmp.path().join("library.sqlite"))?;
        let db = restore_some(new, tmp.path(), batch, id, false)?;
        assert_eq!(batch.restored, 2);
        assert_eq!(fs::read(edited)?, b"edited after restore");
        assert_eq!(library.scan(&cancel)?.len(), 2);
        group.phase = Phase::Done;
        tasks.record(&db, group, true, String::new())?;
        assert!(restore_rows(&db)?.is_empty());
        assert_eq!(
            tasks.records[&id].intent.batch.as_ref().unwrap().reserved,
            0
        );
        Ok(())
    }
}
