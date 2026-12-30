use super::*;
use std::{fs, time::Duration};
use wdeck_storage::{SourceKind, WorkOptions};

// Hold the file lane at a real Pending row. The test can deliver the immutable
// storage result on either side of the asynchronous selection receipt.
struct Import {
    _tmp: tempfile::TempDir,
    db: Connection,
    w: Workflow,
    key: String,
    job: Job,
}

impl Import {
    fn new() -> Result<Self> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("Games");
        let source = tmp.path().join("source");
        fs::create_dir(&root)?;
        fs::create_dir(&source)?;
        fs::write(source.join("one.exe"), b"one")?;
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE registered(id TEXT PRIMARY KEY, data TEXT)")?;
        let mut w = Workflow::open(&db, root.clone(), tmp.path().join("art"))?;
        w.set_local_backend(None);
        let mut t = Task::new(root);
        t.mode = Some(ImportMode::Copy);
        t.source = Some(source);
        t.source_directory = Some(true);
        t.step = Step::Preparing;
        t.entry = Some("one.exe".into());
        t.name = "保留标题".into();
        t.maker = "保留作者".into();
        t.details.aliases.push("别名".into());
        t.query = "private query".into();
        t.category = "RPG".into();
        t.sync_folder();
        let key = task_key(t.id);
        let creation = storage::prepare_job_creation_with_source_kind(
            initial_plan(&t)?,
            None,
            Some(SourceKind::Directory),
        )?;
        let job = storage::create_prepared_idempotent(&db, t.id, creation)?;
        t.prepared = Some(Arc::new(job.clone()));
        save(&db, &key, &t)?;
        w.tasks.insert(key.clone(), t);
        w.active = Some(Active::new(
            key.clone(),
            &Work::Prepare(job.clone(), vec![]),
            w.protection_epoch,
        ));
        Ok(Self {
            _tmp: tmp,
            db,
            w,
            key,
            job,
        })
    }

    fn field(&mut self, action: &str) -> Result<Vec<Outcome>> {
        let page = self.w.page(&self.key).unwrap();
        assert!(
            page.accepts(page.revision, action, ""),
            "{action}: {page:?}"
        );
        self.w.field(
            &self.db,
            &self.key,
            page.revision,
            action,
            String::new(),
            register,
        )
    }

    fn complete(&mut self, files: Result<storage::Prepared>) -> Result<Vec<Outcome>> {
        self.w.handle(
            &self.db,
            WorkerEvent {
                key: self.key.clone(),
                completion: Completion::Prepare(
                    Box::new(self.job.clone()),
                    vec![],
                    files.map(Box::new),
                ),
            },
            register,
        )
    }

    fn event(&mut self) -> Result<Vec<Outcome>> {
        loop {
            let event = self.w.events().recv_timeout(Duration::from_secs(5))?;
            let cleanup = matches!(event.completion, Completion::DiscardedArt(..));
            let result = self.w.handle(&self.db, event, register)?;
            if !cleanup {
                return Ok(result);
            }
        }
    }

    fn submit(&mut self) -> Result<Vec<Outcome>> {
        let mut result = self.field("confirm")?;
        if self.w.submitting(&self.key) {
            result.extend(self.event()?);
        }
        assert!(self.w.submitted(&self.key));
        let data: String = self.db.query_row(
            "SELECT data FROM workflow_tasks WHERE task_key=?",
            [&self.key],
            |r| r.get(0),
        )?;
        assert!(
            data.contains("保留标题")
                && data.contains("别名")
                && !data.contains("private query")
                && !data.contains("/dev/shm/")
        );
        Ok(result)
    }

    fn prepared(&self) -> Result<storage::Prepared> {
        storage::prepare(&self.job, &WorkOptions::default(), &Cancellation::default())
    }

    fn restart(&mut self) -> Result<()> {
        self.w = Workflow::open(&self.db, self.w.root.clone(), self.w.art_dir.clone())?;
        Ok(())
    }

    fn drain(&mut self) -> Result<Vec<Outcome>> {
        let mut out = vec![];
        while self.w.busy() {
            out.extend(self.event()?);
        }
        Ok(out)
    }

    fn wait_for_reap(&mut self) -> Result<()> {
        while self
            .db
            .query_row("SELECT count(*) FROM workflow_art_stages", [], |r| {
                r.get::<_, i64>(0)
            })?
            > 0
        {
            let event = self.w.events().recv_timeout(Duration::from_secs(5))?;
            assert!(matches!(event.completion, Completion::DiscardedArt(..)));
            self.w.handle(&self.db, event, register)?;
        }
        Ok(())
    }

    fn count(&self) -> Result<i64> {
        Ok(self
            .db
            .query_row("SELECT count(*) FROM registered", [], |r| r.get(0))?)
    }
}

fn register(
    db: &Transaction<'_>,
    install: &Installation,
    before: Option<&Installation>,
) -> Result<()> {
    assert!(before.is_none());
    assert!(install.managed_location());
    assert_eq!(install.name, "保留标题");
    assert_eq!(install.developer, "保留作者");
    assert_eq!(install.details.aliases, ["别名"]);
    assert_eq!(install.category, "RPG");
    db.execute(
        "INSERT INTO registered VALUES (?,?)",
        params![install.id.to_string(), serde_json::to_string(install)?],
    )?;
    Ok(())
}

#[test]
fn entry_selection_after_retry_restores_the_visible_editor_tab() -> Result<()> {
    for multiple in [false, true] {
        for tab in 0..4 {
            let mut f = Import::new()?;
            let task = f.w.task(&f.key)?;
            task.switch(tab);
            assert_eq!(task.step, Step::Preparing);
            // A failed RAR attempt drops its provisional entry but keeps the editor.
            task.entry = None;
            if multiple {
                fs::write(f.job.plan.source.join("two.exe"), b"two")?;
            }
            f.complete(f.prepared())?;
            if multiple {
                assert_eq!(f.w.tasks[&f.key].step, Step::Entry);
                f.field("entry-file-0")?;
            }
            let task = &f.w.tasks[&f.key];
            assert!(task.entry.is_some());
            assert_eq!(task.editor.tab, tab);
            assert_eq!(task.in_gallery(), tab == 2);
            assert_eq!(task.step == Step::Artwork, tab == 2);
        }
    }
    Ok(())
}

#[test]
fn both_orders_including_transfer_during_save_publish_and_notify_once() -> Result<()> {
    for order in ["files", "submission", "simultaneous"] {
        let mut f = Import::new()?;
        let files = f.prepared()?;
        let stale = f.w.page(&f.key).unwrap().revision;
        let mut out = vec![];
        match order {
            "files" => {
                out.extend(f.complete(Ok(files))?);
                assert!(!f.w.submitted(&f.key));
                out.extend(f.submit()?);
            }
            "submission" => {
                out.extend(f.submit()?);
                assert!(!f.w.page(&f.key).unwrap().tabs);
                out.extend(f.complete(Ok(files))?);
            }
            _ => {
                out.extend(f.field("confirm")?);
                assert!(f.w.submitting(&f.key));
                out.extend(f.complete(Ok(files))?);
                assert!(!f.w.submitted(&f.key));
                out.extend(f.event()?);
            }
        }
        assert!(f
            .w
            .field(&f.db, &f.key, stale, "confirm", String::new(), register)?
            .is_empty());
        assert!(f.w.resume_submissions(&f.db)?.is_empty());
        out.extend(f.drain()?);
        assert_eq!(
            out.iter()
                .filter(|e| matches!(e, Outcome::Submitted(_)))
                .count(),
            1
        );
        assert_eq!(
            out.iter()
                .filter(|e| matches!(e, Outcome::Published(_)))
                .count(),
            1
        );
        assert_eq!(out.iter().filter(|e| matches!(e, Outcome::Notify(t) if t.id == f.key && t.title.contains("保留标题"))).count(),1);
        assert_eq!(f.count()?, 1);
        assert!(!f.w.has_card(&f.key));
        assert!(f.job.plan.source.join("one.exe").exists());
    }
    Ok(())
}

#[test]
fn cold_start_waits_for_activation_and_requires_a_durable_submission() -> Result<()> {
    for stage in ["draft", "pending", "ready"] {
        let mut f = Import::new()?;
        if stage != "draft" {
            f.submit()?;
        }
        if stage == "ready" {
            storage::record_prepared(&f.db, f.job.id, &f.prepared()?)?;
        }
        f.restart()?;
        if stage != "draft" {
            assert!(!f.w.busy());
        }
        f.w.resume_submissions(&f.db)?;
        assert!(f.w.resume_submissions(&f.db)?.is_empty());
        f.drain()?;
        assert_eq!(f.count()?, i64::from(stage != "draft"));
        if stage == "draft" {
            assert!(!f.w.submitted(&f.key));
        }
    }
    Ok(())
}

#[test]
fn changed_entry_never_selects_the_only_remaining_program_even_after_restart() -> Result<()> {
    for replacement in ["other.exe", "one.exe"] {
        let mut f = Import::new()?;
        f.submit()?;
        fs::remove_file(f.job.plan.source.join("one.exe"))?;
        fs::write(f.job.plan.source.join(replacement), b"another executable")?;
        f.complete(f.prepared())?;
        assert_eq!(f.w.tasks[&f.key].step, Step::Entry);
        f.restart()?;
        f.w.resume_submissions(&f.db)?;
        assert_eq!(f.count()?, 0);
        let t = &f.w.tasks[&f.key];
        assert_eq!(t.step, Step::Entry);
        assert_eq!(t.name, "保留标题");
        assert!(t.entry.is_none());
        f.field("entry-file-0")?;
        f.submit()?;
        f.drain()?;
        assert_eq!(f.count()?, 1);
    }
    Ok(())
}

#[test]
fn reopened_changed_entry_requires_an_explicit_pick_even_for_one_candidate() -> Result<()> {
    for early in [false, true] {
        let mut f = Import::new()?;
        f.submit()?;
        fs::write(f.job.plan.source.join("one.exe"), b"changed")?;
        f.complete(f.prepared())?;
        assert_eq!(f.w.tasks[&f.key].step, Step::Entry);
        let out = f.field("reopen-plan")?;
        let [Outcome::Dismiss(_), Outcome::Show(key)] = out.as_slice() else {
            panic!("expected a new draft");
        };
        f.key = key.clone();
        f.drain()?;
        f.restart()?;
        assert!(!f.w.submitted(&f.key));
        if early {
            f.field("pick-source")?;
            f.w.select(
                &f.db,
                &f.key,
                Pick::Source,
                PickedPath {
                    path: f.job.plan.source.clone(),
                    directory: true,
                    entry_hint: Some("one.exe".into()),
                },
            )?;
            assert!(f.w.tasks[&f.key].entry.is_none());
        }
        f.field("start")?;
        if early {
            let task = f.w.task(&f.key)?;
            task.add_early_entries(
                [storage::EntryCandidate {
                    path: "one.exe".into(),
                    kind: storage::EntryKind::WindowsExe,
                }],
                1,
            );
            assert!(!task.in_editor());
            f.field("entry-file-0")?;
        }
        f.drain()?;
        f.restart()?;
        f.w.resume_submissions(&f.db)?;
        f.drain()?;
        assert_eq!(f.count()?, 0);
        if !early {
            assert_eq!(f.w.tasks[&f.key].step, Step::Entry);
            assert!(f.w.tasks[&f.key].entry.is_none());
            f.field("entry-file-0")?;
        }
        assert!(f.w.tasks[&f.key].in_editor());
        f.submit()?;
        f.drain()?;
        assert_eq!(f.count()?, 1);
    }
    Ok(())
}

#[test]
fn reopen_transfers_confirmed_art_without_publication_authority() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    for action in ["keep", "replace", "cancel"] {
        let mut f = Import::new()?;
        fs::create_dir(&f.w.art_dir)?;
        fs::set_permissions(&f.w.art_dir, fs::Permissions::from_mode(0o700))?;
        let t = f.w.task(&f.key)?;
        t.cache_path()?;
        let selected = local_worker::tests::sample(t.editor.cache.as_ref().unwrap(), b"selected")?;
        t.art.cover = t.remember_image(&selected);
        t.art.icon.clone_from(&t.art.cover);
        f.field("confirm")?;
        f.event()?;
        assert!(f.w.submitted(&f.key));
        let original = PathBuf::from(&f.w.tasks[&f.key].art.cover);
        let thumb = original.with_file_name(selected.thumbnail.file_name().unwrap());
        let batch = local_worker::stage_id(&f.w.art_dir, &original)
            .unwrap()
            .to_string();
        fs::write(f.job.plan.source.join("one.exe"), b"changed")?;
        f.complete(f.prepared())?;
        assert_eq!(f.w.tasks[&f.key].step, Step::Entry);
        let t = f.w.task(&f.key)?;
        t.name = "未确认".into();
        t.art = Artwork::default();
        let old = f.key.clone();
        // Reject retirement after the new row and ownership update. Neither
        // may escape, and the old selection must remain recoverable.
        f.db.execute_batch(
            "CREATE TRIGGER reject_retirement BEFORE UPDATE ON storage_jobs BEGIN
             SELECT RAISE(ABORT, 'fixture'); END;",
        )?;
        assert!(f.field("reopen-plan").is_err());
        assert_eq!(
            f.db.query_row("SELECT count(*) FROM workflow_tasks", [], |r| r
                .get::<_, i64>(0))?,
            1
        );
        assert!(stored_task(&f.db, &old)?.submitted());
        assert_eq!(
            f.db.query_row(
                "SELECT owner FROM workflow_art_stages WHERE id=?",
                [&batch],
                |r| r.get::<_, String>(0)
            )?,
            old
        );
        f.db.execute_batch("DROP TRIGGER reject_retirement")?;
        let out = f.field("reopen-plan")?;
        let [Outcome::Dismiss(_), Outcome::Show(key)] = out.as_slice() else {
            panic!("expected to reopen the source picker");
        };
        f.key = key.clone();
        assert_ne!(old, f.key);
        assert!(!f.w.submitted(&f.key));
        assert!(!stored_task(&f.db, &old)?.submitted());
        assert!(stored_task(&f.db, &old)?.art.cover.is_empty());
        assert_eq!(f.w.tasks[&f.key].name, "保留标题");
        assert_eq!(
            f.db.query_row(
                "SELECT owner FROM workflow_art_stages WHERE id=?",
                [&batch],
                |row| row.get::<_, String>(0)
            )?,
            f.key
        );
        f.drain()?;
        assert!(!f.w.tasks.contains_key(&old));
        f.restart()?;
        let other = f._tmp.path().join("replacement");
        fs::create_dir(&other)?;
        fs::write(other.join("two.exe"), b"two")?;
        f.field("pick-source")?;
        f.w.select(
            &f.db,
            &f.key,
            Pick::Source,
            PickedPath {
                path: other,
                directory: true,
                entry_hint: None,
            },
        )?;
        f.restart()?;
        f.field("start")?;
        f.drain()?;
        f.restart()?;
        f.w.resume_submissions(&f.db)?;
        f.drain()?;
        assert_eq!(f.count()?, 0);
        let t = &f.w.tasks[&f.key];
        assert!(!t.submitted());
        assert_eq!(t.name, "保留标题");
        assert_eq!(t.maker, "保留作者");
        assert_eq!(t.details.aliases, ["别名"]);
        assert_eq!(t.category, "RPG");
        assert_eq!(t.art.cover, original.to_string_lossy());
        assert_eq!(t.art.icon, thumb.to_string_lossy());
        assert_eq!(fs::read(&original)?, b"selected");
        assert_eq!(fs::read(&thumb)?, b"selected");
        if t.step == Step::Entry {
            f.field("entry-file-0")?;
        }
        let t = f.w.task(&f.key)?;
        if action != "keep" {
            t.art = Artwork::default();
        }
        if action == "cancel" {
            f.w.cancel(&f.db, &f.key)?;
        } else {
            if action == "replace" {
                t.cache_path()?;
                let other =
                    local_worker::tests::sample(t.editor.cache.as_ref().unwrap(), b"replacement")?;
                t.art.cover = t.remember_image(&other);
            }
            t.switch(2);
            f.field("confirm")?;
        }
        f.drain()?;
        f.wait_for_reap()?;
        assert_eq!(f.count()?, i64::from(action != "cancel"));
        assert!(!original.exists() && !thumb.exists());
        if action != "cancel" {
            let data: String =
                f.db.query_row("SELECT data FROM registered", [], |row| row.get(0))?;
            let game: Installation = serde_json::from_str(&data)?;
            if action == "keep" {
                assert_eq!(fs::read(game.art.cover)?, b"selected");
                assert_eq!(fs::read(game.art.icon)?, b"selected");
            } else {
                assert_eq!(fs::read(game.art.cover)?, b"replacement");
            }
            assert_eq!(game.entry, PathBuf::from("two.exe"));
        }
    }
    Ok(())
}

#[test]
fn transfer_error_during_save_stays_actionable_and_retry_reuses_confirmation() -> Result<()> {
    let mut f = Import::new()?;
    f.field("confirm")?;
    f.complete(Err(std::io::Error::from_raw_os_error(libc::ENOSPC).into()))?;
    f.event()?;
    assert!(f.w.submitted(&f.key));
    assert_eq!(f.count()?, 0);
    f.restart()?;
    f.w.resume_submissions(&f.db)?;
    for _ in 0..2 {
        f.w.open_details(&f.key);
        assert!(f.w.page(&f.key).unwrap().field("failure-dismiss").is_some());
        assert!(matches!(
            f.field("failure-dismiss")?.as_slice(),
            [Outcome::Dismiss(_)]
        ));
    }
    assert!(matches!(
        f.field("retry")?.as_slice(),
        [Outcome::Resumed(_)]
    ));
    f.drain()?;
    assert_eq!(f.count()?, 1);
    Ok(())
}

#[test]
fn failed_submission_can_be_reopened_and_cancelled_without_retrying() -> Result<()> {
    let mut f = Import::new()?;
    f.submit()?;
    f.complete(Err(std::io::Error::from_raw_os_error(libc::ENOSPC).into()))?;
    f.w.open_details(&f.key);
    f.field("failure-dismiss")?;
    f.w.open_details(&f.key);
    let page = f.w.page(&f.key).unwrap();
    assert!(page.field("retry").is_some());
    assert!(page.field("confirm-cancel").is_none());
    f.field("cancel-import")?;
    f.field("continue-import")?;
    assert_eq!(f.count()?, 0);
    f.field("cancel-import")?;
    f.field("confirm-cancel")?;
    f.drain()?;
    assert!(!f.w.has_card(&f.key));
    assert_eq!(f.count()?, 0);
    assert_eq!(fs::read(f.job.plan.source.join("one.exe"))?, b"one");
    Ok(())
}

#[test]
fn cancel_before_authorization_discards_late_verification() -> Result<()> {
    let mut f = Import::new()?;
    f.submit()?;
    f.complete(f.prepared())?;
    assert_eq!(f.w.tasks[&f.key].step, Step::Publishing);
    f.field("cancel-import")?;
    f.field("confirm-cancel")?;
    f.drain()?;
    assert_eq!(f.count()?, 0);
    assert_eq!(
        storage::load(&f.db, f.job.id)?.unwrap().state,
        JobState::Cancelled
    );
    assert!(!f.w.has_card(&f.key));
    Ok(())
}

#[test]
fn simultaneous_maker_binding_requires_manual_review() -> Result<()> {
    let mut f = Import::new()?;
    f.submit()?;
    makers::save(&f.db, "保留作者", &mut Default::default())?;
    f.complete(f.prepared())?;
    assert_eq!(f.count()?, 0);
    assert_eq!(f.w.tasks[&f.key].step, Step::Confirm);
    f.restart()?;
    f.w.resume_submissions(&f.db)?;
    assert!(!f.w.busy());
    f.submit()?;
    f.drain()?;
    assert_eq!(f.count()?, 1);
    Ok(())
}

#[test]
fn authorized_operation_reserves_bare_names_and_recovers_a_changed_binding() -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let mut f = Import::new()?;
    f.submit()?;
    f.complete(f.prepared())?;
    let report = loop {
        let event = f.w.events().recv_timeout(Duration::from_secs(5))?;
        if matches!(event.completion, Completion::Operation(_)) {
            break event;
        }
        f.w.handle(&f.db, event, register)?;
    };
    let path = f.w.root.join("RPG/保留标题/one.exe");
    let ino = fs::metadata(&path)?.ino();
    let mut other = Task::new(f.w.root.clone());
    other.maker = " 保留作者 ".into();
    f.w.tasks.insert("other".into(), other);
    let reserved = !f.w.check_makers(&f.db, "other")?;
    // Simulate a writer which passed the old check between rename and handle.
    makers::save(&f.db, "保留作者", &mut Default::default())?;
    f.w.handle(&f.db, report, register)?;
    assert_eq!(f.count()?, 0);
    f.restart()?;
    f.drain()?;
    let page = f.w.page(&f.key).unwrap();
    assert!(
        page.accepts(page.revision, "operation-accept-makers", ""),
        "{page:?}"
    );
    assert!(reserved);
    f.field("operation-accept-makers")?;
    // Another change before the fresh inspection arrives revokes this grant.
    f.db.execute("DELETE FROM library_makers", [])?;
    makers::save(&f.db, "保留作者", &mut Default::default())?;
    f.drain()?;
    assert_eq!(f.count()?, 0);
    assert!(f
        .w
        .field(
            &f.db,
            &f.key,
            page.revision,
            "operation-accept-makers",
            String::new(),
            register
        )?
        .is_empty());
    assert!(!f.w.busy());
    f.field("operation-accept-makers")?;
    f.drain()?;
    assert_eq!(f.count()?, 1);
    assert_eq!(fs::metadata(path)?.ino(), ino);
    assert!(storage::pending_operations(&f.db)?.is_empty());
    Ok(())
}

#[test]
fn selected_art_survives_restart_and_a_failed_save_stays_in_the_editor() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut f = Import::new()?;
    let art = f.w.art_dir.clone();
    fs::create_dir(&art)?;
    // Simulate an unusable artwork destination before the first attempt.
    fs::set_permissions(&art, fs::Permissions::from_mode(0o755))?;
    let t = f.w.task(&f.key)?;
    t.cache_path()?;
    let cache = t.editor.cache.as_ref().unwrap();
    let kept = local_worker::tests::sample(cache, b"kept")?;
    let ignored = local_worker::tests::sample(cache, b"preview only")?;
    t.art.cover = t.remember_image(&kept);
    t.art.icon.clone_from(&t.art.cover);
    t.switch(2);
    let before = f.w.page(&f.key).unwrap().id;
    f.field("confirm")?;
    f.complete(f.prepared())?;
    assert!(matches!(f.event()?.as_slice(), [Outcome::Inform(_)]));
    assert_eq!(f.w.page(&f.key).unwrap().id, before);
    assert!(!f.w.submitted(&f.key) && kept.original.exists());
    fs::set_permissions(&art, fs::Permissions::from_mode(0o700))?;
    f.db.execute_batch(
        "CREATE TRIGGER reject_submission BEFORE UPDATE ON workflow_tasks
       WHEN json_type(NEW.data,'$.submission')='object' BEGIN SELECT RAISE(ABORT,'fixture'); END;",
    )?;
    f.field("confirm")?;
    assert!(matches!(f.event()?.as_slice(), [Outcome::Inform(_)]));
    assert!(!f.w.submitted(&f.key) && kept.original.is_file());
    assert!(f.db.query_row("SELECT json_type(data,'$.submission') IS NOT 'object' FROM workflow_tasks WHERE task_key=?", [&f.key], |row| row.get::<_,bool>(0))?);
    f.wait_for_reap()?;
    assert_eq!(fs::read_dir(art.join(".import-staging"))?.count(), 0);
    assert!(!art.join(kept.original.file_name().unwrap()).exists());
    f.db.execute_batch("DROP TRIGGER reject_submission")?;
    f.submit()?;
    let installed_art = f.w.tasks[&f.key].art.clone();
    assert_eq!(fs::read(&installed_art.cover)?, b"kept");
    assert_eq!(fs::read(&installed_art.icon)?, b"kept");
    assert!(!ignored.original.exists());
    assert!(!art.join(ignored.original.file_name().unwrap()).exists());
    // Lose the cache promotion receipt. Recovery must validate and reuse
    // both the durable selection and the shared copies without overwriting.
    loop {
        let event = f.w.events().recv_timeout(Duration::from_secs(5))?;
        if matches!(event.completion, Completion::Promoted(_, _, Ok(_))) {
            break;
        }
        assert!(matches!(event.completion, Completion::DiscardedArt(..)));
        f.w.handle(&f.db, event, register)?;
    }
    f.restart()?;
    assert_eq!(f.w.tasks[&f.key].art, installed_art);
    f.w.resume_submissions(&f.db)?;
    f.drain()?;
    assert_eq!(f.count()?, 1);
    let data: String =
        f.db.query_row("SELECT data FROM registered", [], |r| r.get(0))?;
    let game: Installation = serde_json::from_str(&data)?;
    assert_eq!(Path::new(&game.art.cover).parent(), Some(art.as_path()));
    assert_eq!(fs::read(&game.art.cover)?, b"kept");
    f.wait_for_reap()?;
    assert!(!Path::new(&installed_art.cover).exists());
    Ok(())
}

#[test]
fn interrupted_artwork_batch_reaps_only_recorded_files_and_retries_after_restart() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    for interrupted in [false, true] {
        let mut f = Import::new()?;
        f.complete(f.prepared())?;
        fs::create_dir(&f.w.art_dir)?;
        fs::set_permissions(&f.w.art_dir, fs::Permissions::from_mode(0o700))?;
        let t = f.w.task(&f.key)?;
        t.cache_path()?;
        let sample = local_worker::tests::sample(t.editor.cache.as_ref().unwrap(), b"original")?;
        t.art.cover = t.remember_image(&sample);
        // The original finishes before copying the corrupt second file fails.
        fs::write(&sample.thumbnail, b"corrupt")?;
        f.field("confirm")?;
        let event = f.w.events().recv_timeout(Duration::from_secs(5))?;
        assert!(matches!(
            event.completion,
            Completion::Submission(_, Err(_))
        ));
        let id: String =
            f.db.query_row("SELECT id FROM workflow_art_stages", [], |r| r.get(0))?;
        let dir = f.w.art_dir.join(".import-staging").join(id);
        assert!(!dir.join(".selected").exists());
        assert_eq!(
            fs::read(dir.join(sample.original.file_name().unwrap()))?,
            b"original"
        );
        if interrupted {
            drop(event);
            let other = dir.join("other-owner");
            fs::write(&other, b"unrelated")?;
            f.restart()?;
            let event = f.w.events().recv_timeout(Duration::from_secs(5))?;
            assert!(matches!(
                event.completion,
                Completion::DiscardedArt(_, false)
            ));
            f.w.handle(&f.db, event, register)?;
            assert!(!f.w.busy());
            assert_eq!(fs::read(&other)?, b"unrelated");
            assert_eq!(
                f.db.query_row("SELECT count(*) FROM workflow_art_stages", [], |r| r
                    .get::<_, i64>(0))?,
                1
            );
            fs::remove_file(other)?;
            f.restart()?;
        } else {
            f.w.handle(&f.db, event, register)?;
        }
        f.wait_for_reap()?;
        assert!(!dir.exists());
    }
    Ok(())
}

#[test]
fn missing_selected_thumbnail_does_not_publish_its_original() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut f = Import::new()?;
    fs::create_dir(&f.w.art_dir)?;
    fs::set_permissions(&f.w.art_dir, fs::Permissions::from_mode(0o700))?;
    let t = f.w.task(&f.key)?;
    t.cache_path()?;
    let sample = local_worker::tests::sample(t.editor.cache.as_ref().unwrap(), b"pair")?;
    t.art.cover = t.remember_image(&sample);
    f.submit()?;
    let path = Path::new(&f.w.tasks[&f.key].art.cover);
    fs::remove_file(path.with_file_name(sample.thumbnail.file_name().unwrap()))?;
    f.complete(f.prepared())?;
    f.drain()?;
    assert_eq!(f.count()?, 0);
    assert!(!f
        .w
        .art_dir
        .join(sample.original.file_name().unwrap())
        .exists());
    Ok(())
}

#[test]
fn crash_or_cancel_cleans_only_private_selected_pairs_and_preserves_shared_files() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    for case in ["lost", "replaced", "cancel", "edited"] {
        let mut f = Import::new()?;
        f.complete(f.prepared())?;
        let art = f.w.art_dir.clone();
        fs::create_dir(&art)?;
        fs::set_permissions(&art, fs::Permissions::from_mode(0o700))?;
        let task = f.w.task(&f.key)?;
        task.cache_path()?;
        let cache = task.editor.cache.clone().unwrap();
        let sample = local_worker::tests::sample(&cache, b"same digest")?;
        let shared = cache.publish(&art, &[sample.original.to_string_lossy().into_owned()])?;
        task.art.cover = task.remember_image(&sample);
        f.field("confirm")?;
        let event = f.w.events().recv_timeout(Duration::from_secs(5))?;
        let Completion::Submission(_, Ok(saved)) = &event.completion else {
            panic!("missing selected artwork")
        };
        let private = PathBuf::from(&saved.art.cover);
        assert!(private.exists() && private != Path::new(&shared[0]));
        if case == "cancel" || case == "edited" {
            f.w.set_source_protection_complete(false);
            f.w.handle(&f.db, event, register)?;
            assert!(f.w.submitted(&f.key));
            if case == "edited" {
                f.field("edit-submission")?;
                f.w.task(&f.key)?.art.cover.clear();
                f.w.set_source_protection_complete(true);
                f.submit()?;
            } else {
                f.w.cancel(&f.db, &f.key)?;
            }
            f.drain()?;
        } else {
            if case == "replaced" {
                fs::remove_file(&private)?;
                fs::write(&private, b"other owner")?;
            }
            drop(event);
            f.restart()?;
        }
        if case == "replaced" {
            let event = f.w.events().recv_timeout(Duration::from_secs(5))?;
            assert!(matches!(
                event.completion,
                Completion::DiscardedArt(_, false)
            ));
            f.w.handle(&f.db, event, register)?;
            assert_eq!(
                f.db.query_row("SELECT count(*) FROM workflow_art_stages", [], |r| r
                    .get::<_, i64>(0))?,
                1
            );
            assert!(!f.w.busy());
        } else {
            f.wait_for_reap()?;
        }
        assert_eq!(fs::read(&shared[0])?, b"same digest");
        if case == "replaced" {
            assert_eq!(fs::read(&private)?, b"other owner");
        } else {
            assert!(!private.parent().unwrap().exists(), "{case}");
        }
    }
    Ok(())
}

#[test]
fn package_review_requires_the_same_platform_and_base() -> Result<()> {
    for replaced in [false, true] {
        let mut f = Import::new()?;
        fs::write(f.job.plan.source.join("base.nup"), b"package")?;
        let (send, recv) = unbounded();
        let files = storage::prepare(
            &f.job,
            &WorkOptions {
                on_entry: Some(Arc::new(move |preview| {
                    if preview.candidate.kind == storage::EntryKind::Nup {
                        send.send(preview).unwrap();
                    }
                })),
                ..Default::default()
            },
            &Cancellation::default(),
        )?;
        let task = f.w.task(&f.key)?;
        let preview = recv.try_recv()?;
        task.select_entry(preview.candidate.path.clone(), Some(preview.candidate.kind));
        task.copied.push(Arc::new(preview));
        task.probe = entry::Probe::Ready;
        assert!(
            f.w.page(&f.key)
                .unwrap()
                .field("art-next")
                .unwrap()
                .disabled
        );
        let t = f.w.task(&f.key)?;
        t.native_id = Some(42);
        t.nup = Some(wdeck_metadata::NupEvidence {
            native_id: 42,
            title: None,
            aliases: vec![],
            publisher: None,
            icon: None,
        });
        f.field("art-next")?;
        let review = f.w.page(&f.key).unwrap();
        assert!(!review.accepts(review.revision, "confirm", ""));
        assert_eq!(f.w.pending_identity(&f.key).unwrap().1, 42);
        f.w.field(
            &f.db,
            &f.key,
            review.revision,
            "platform-confirm",
            "true".into(),
            register,
        )?;
        f.submit()?;
        if replaced {
            let job = storage::record_prepared(&f.db, f.job.id, &files)?;
            let file = storage::open_preview(&job, Path::new("base.nup"))?;
            let path = fs::read_link(format!(
                "/proc/self/fd/{}",
                std::os::fd::AsRawFd::as_raw_fd(&file)
            ))?;
            assert!(path.starts_with(f._tmp.path()));
            fs::write(path, b"changed")?;
            f.restart()?;
            f.w.resume_submissions(&f.db)?;
        } else {
            f.complete(Ok(files))?;
        }
        f.drain()?;
        assert_eq!(f.count()?, i64::from(!replaced));
        if replaced {
            assert_eq!(f.w.tasks[&f.key].step, Step::Entry);
            assert_eq!(f.w.tasks[&f.key].native_id, None);
        }
    }
    Ok(())
}

#[test]
fn missing_submitted_picture_stops_publication_and_keeps_editor_accessible() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut f = Import::new()?;
    fs::create_dir(&f.w.art_dir)?;
    fs::set_permissions(&f.w.art_dir, fs::Permissions::from_mode(0o700))?;
    let t = f.w.task(&f.key)?;
    t.cache_path()?;
    let kept = local_worker::tests::sample(t.editor.cache.as_ref().unwrap(), b"cover")?;
    let retained = local_worker::tests::sample(t.editor.cache.as_ref().unwrap(), b"retained")?;
    t.art.cover = t.remember_image(&kept);
    t.art.hero = t.remember_image(&retained);
    f.submit()?;
    fs::remove_file(&f.w.tasks[&f.key].art.cover)?;
    storage::record_prepared(&f.db, f.job.id, &f.prepared()?)?;
    f.restart()?;
    f.w.resume_submissions(&f.db)?;
    f.drain()?;
    assert_eq!(f.count()?, 0);
    f.field("edit-submission")?;
    let t = f.w.task(&f.key)?;
    assert!(t.in_editor());
    t.art.cover.clear();
    f.submit()?;
    f.drain()?;
    assert_eq!(f.count()?, 1);
    assert_eq!(
        fs::read(f.w.art_dir.join(retained.original.file_name().unwrap()))?,
        b"retained"
    );
    assert_eq!(
        fs::read(f.w.art_dir.join(retained.thumbnail.file_name().unwrap()))?,
        b"retained"
    );
    f.wait_for_reap()?;
    Ok(())
}

#[test]
fn restarting_with_incomplete_protection_cannot_publish_verified_bytes() -> Result<()> {
    let mut f = Import::new()?;
    f.submit()?;
    storage::record_prepared(&f.db, f.job.id, &f.prepared()?)?;
    f.restart()?;
    f.w.set_source_protection_complete(false);
    f.w.resume_submissions(&f.db)?;
    assert_eq!(f.count()?, 0);
    assert!(!f.w.busy() && f.w.tasks[&f.key].step == Step::Confirm);
    f.w.set_source_protection_complete(true);
    f.w.resume_submissions(&f.db)?;
    assert!(!f.w.busy());
    f.submit()?;
    f.drain()?;
    assert_eq!(f.count()?, 1);
    Ok(())
}

#[test]
fn changed_preview_redirects_confirmation_to_entry_selection() -> Result<()> {
    let mut import = Import::new()?;
    import.complete(import.prepared())?;
    import.w.task(&import.key)?.icons.review = true;
    let result = import.field("confirm")?;
    assert!(matches!(result.as_slice(), [Outcome::Inform(_)]));
    assert!(!import.w.submitted(&import.key));
    let page = import.w.page(&import.key).unwrap();
    assert_eq!(page.title, "选择启动文件");
    assert_eq!(import.w.tasks[&import.key].name, "保留标题");
    import.field("entry-file-0")?;
    assert!(!import.w.tasks[&import.key].entry_needs_review());
    Ok(())
}

#[test]
fn a_preview_of_different_bytes_requires_review_before_registration() -> Result<()> {
    for (seen, reconfirm, reopen) in [
        (b"old", false, false),
        (b"one", false, false),
        (b"old", true, false),
        (b"one", true, false),
        (b"old", true, true),
        (b"one", true, true),
    ] {
        let mut f = Import::new()?;
        let binding = serde_json::from_value(serde_json::json!({
            "length": 3, "ranges": [[0, 3]], "digest": <[u8;32]>::from(Sha256::digest(seen)),
        }))?;
        let stamp = Stamp::of(&fs::metadata(f.job.plan.source.join("one.exe"))?);
        f.w.tasks.get_mut(&f.key).unwrap().pe = Some(model::PeInspection {
            evidence: Arc::new(wdeck_metadata::PeEvidence {
                binding,
                ..Default::default()
            }),
            stamp,
        });
        f.submit()?;
        if reconfirm {
            makers::save(&f.db, "保留作者", &mut Default::default())?;
        }
        f.complete(f.prepared())?;
        if reconfirm {
            assert_eq!(f.w.tasks[&f.key].step, Step::Confirm);
            f.restart()?;
            f.w.resume_submissions(&f.db)?;
            if reopen {
                let out = f.field("reopen-plan")?;
                let [Outcome::Dismiss(_), Outcome::Show(key)] = out.as_slice() else {
                    panic!("expected a new draft");
                };
                f.key = key.clone();
                f.drain()?;
                f.restart()?;
                f.field("start")?;
                f.drain()?;
                f.restart()?;
                assert!(!f.w.submitted(&f.key) && f.w.tasks[&f.key].in_editor());
            }
            f.submit()?;
        }
        f.drain()?;
        if seen == b"one" {
            assert_eq!(f.count()?, 1);
        } else {
            assert_eq!(f.count()?, 0);
            let t = &f.w.tasks[&f.key];
            assert_eq!(t.step, Step::Entry);
            assert!(t.entry.is_none());
            assert_eq!(t.name, "保留标题");
            f.field("entry-file-0")?;
            f.submit()?;
            f.drain()?;
            assert_eq!(f.count()?, 1);
        }
    }
    Ok(())
}

#[test]
fn publication_requires_the_exact_library_destination_and_sealed_entry() -> Result<()> {
    let f = Import::new()?;
    let mut task = f.w.tasks[&f.key].clone();
    let files = f.prepared()?;
    let destination = pages::destination(&task)?;
    let receipt = storage::Published {
        job_id: task.id,
        path: task.root.join(&destination),
        source_retained: true,
        entries: files.entries.clone(),
        origin: files.origin.clone(),
    };
    let mut job = f.job.clone();
    job.state = JobState::Ready;
    job.prepared = Some(files);
    job.plan.destination = Some(destination);
    task.prepared = Some(Arc::new(job.clone()));
    assert!(task.installation(Some(&receipt))?.managed_location());

    for index in 0..10 {
        let mut invalid = task.clone();
        let mut changed = job.clone();
        let mut result = receipt.clone();
        match index {
            0 => changed.target_root = None,
            1 => changed.target_root = Some(storage::RootIdentity::default()),
            2 => changed.plan.destination = None,
            3 => changed.plan.library_root = f.job.plan.source.clone(),
            4 => invalid.destination_name = "another".into(),
            5 => invalid.category = "OTHER".into(),
            6 => result.path = f.job.plan.source.clone(),
            7 => result.job_id = Uuid::new_v4(),
            8 => result.origin = storage::RootIdentity::capture(&f.job.plan.source)?,
            _ => invalid.entry = Some("absent.exe".into()),
        }
        invalid.prepared = Some(Arc::new(changed));
        assert!(invalid.installation(Some(&result)).is_err(), "{index}");
    }
    assert_eq!(f.count()?, 0);
    Ok(())
}
