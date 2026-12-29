use super::*;
use serde_json::json;
use wdeck_workflow::ManagedRoot;

fn request() -> Request {
    Request {
        filesystem: Uuid::new_v4(),
        subvolume: Uuid::new_v4(),
        tree: 400,
        devices: vec![(8, 3)],
        approval: None,
    }
}

// Only the volume observation is simulated. Authorizations, entries,
// transactions, backup integrity and all other filesystem operations are real.
fn prior(origin: &RootIdentity) -> Result<RootIdentity> {
    let mut prior = serde_json::to_value(origin)?;
    prior["filesystem_id"] = json!([4, 4, 4, 4, 4, 4, 4, 4]);
    Ok(serde_json::from_value(prior)?)
}
fn observe(root: &Path, old: &RootIdentity) -> Result<RootIdentity> {
    let current = RootIdentity::capture(root)?;
    ensure!(
        old == &current || old == &prior(&current)?,
        "changed directory"
    );
    Ok(current)
}

fn library(root: &Path) -> Result<Connection> {
    private(root)?;
    let db = Connection::open(root.join("library.sqlite"))?;
    configure(&db)?;
    db.execute_batch("CREATE TABLE workflow_tasks(task_key TEXT PRIMARY KEY,data TEXT);")?;
    Ok(db)
}

fn register(db: &Connection, root: &Path, directory: bool) -> Result<Record> {
    let id = Uuid::new_v4();
    let game = root.join("OTHER").join(id.to_string());
    fs::create_dir_all(&game)?;
    fs::write(game.join("play.exe"), b"original")?;
    fs::write(game.join("save"), b"progress")?;
    let origin = prior(&RootIdentity::capture(&game)?)?;
    let scope = ManagedRoot {
        root: root.to_owned(),
        origin: prior(&RootIdentity::capture(root)?)?,
    };
    let install: Installation = serde_json::from_value(json!({
        "id":id,"name":"Example","developer":"Fixture","root":game,"entry":"play.exe",
        "runner":"proton","art":{},"origin":origin,"managed":directory.then_some(&scope),
        "position_version":u64::from(!directory),
    }))?;
    let tx = db.unchecked_transaction()?;
    register_workflow(&tx, &install, None)?;
    tx.execute(
        "INSERT INTO storage_jobs(id,generation,state,plan,prepared,published,target_root)
       VALUES(?1,1,?2,?3,?4,?5,?6)",
        params![
            id.to_string(),
            serde_json::to_string(&wdeck_storage::JobState::Published)?,
            json!({"mode":if directory{"copy"}else{"reference"}}).to_string(),
            json!({"source":{"directory":directory}}).to_string(),
            json!({"job_id":id,"origin":origin}).to_string(),
            directory
                .then(|| serde_json::to_string(&scope.origin))
                .transpose()?
        ],
    )?;
    tx.commit()?;
    Ok(get(db, &id.to_string())?.unwrap())
}

#[test]
fn scoped_repair_is_reentrant_keeps_original_jobs_and_file_only_scope() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let db = library(temp.path())?;
    let managed = register(&db, temp.path(), true)?;
    let single = register(&db, temp.path(), false)?;
    let mut req = request();
    let read = Connection::open_with_flags(
        temp.path().join("library.sqlite"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let check = reconcile(&read, false, &req, &observe)?;
    assert_eq!((check.checked, check.changes), (2, 2));
    assert!(check.backup.is_none());
    assert!(!managed.install.verify_origin());
    assert!(reconcile(&db, true, &req, &observe).is_err());
    req.approval = Some(check.approval);
    let receipt = reconcile(&db, true, &req, &observe)?;
    let (copy, digest) = receipt.backup.unwrap();
    let snapshot = temp.path().join(copy);
    assert_eq!(
        format!("{:x}", Sha256::digest(fs::read(&snapshot)?)),
        digest
    );
    let old = Connection::open(snapshot)?;
    for (before, directory) in [(&managed, true), (&single, false)] {
        let next = get(&db, &before.id())?.unwrap();
        assert_eq!(get(&old, &before.id())?.as_ref(), Some(before));
        assert_eq!(next.install, verify(&before.install, &observe)?);
        assert!(next.install.verify_origin());
        assert_eq!(fs::read(next.install.root.join("save"))?, b"progress");
        assert_eq!(
            directory_registration(&db, next.install.id, next.install.origin.as_ref().unwrap())?,
            directory
        );
        assert_eq!(
            wdeck_storage::directory_registration(
                &db,
                before.install.id,
                before.install.origin.as_ref().unwrap()
            )?,
            directory
        );
        assert_eq!(
            wdeck_storage::current_directory_proof(&db, next.install.id)?.is_some(),
            directory
        );
        assert_eq!(pristine(&db, &next)?, directory);
    }
    let repeated = reconcile(&db, true, &req, &observe)?;
    assert!(repeated.backup.is_none() && repeated.changes == 0);

    let candidate = get(&db, &managed.id())?.unwrap();
    let mut detached = managed.clone();
    detached.install.id = Uuid::new_v4();
    detached.install.position_version = 3;
    db.execute(
        "INSERT INTO detached_games VALUES (?1,?2)",
        params![detached.id(), serde_json::to_string(&detached)?],
    )?;
    let restored = reattach(&db, &detached, &candidate, || Ok(()))?;
    let origin = restored.install.origin.as_ref().unwrap();
    assert!(directory_registration(&db, restored.install.id, origin)?);
    assert_eq!(
        wdeck_storage::current_directory_proof(&db, restored.install.id)?,
        Some((4, origin.clone()))
    );
    assert!(wdeck_storage::current_directory_proof(&db, candidate.install.id)?.is_none());
    Ok(())
}

#[test]
fn missing_or_stale_evidence_and_replacement_during_commit_leave_library_unchanged() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let db = library(temp.path())?;
    let before = register(&db, temp.path(), true)?;
    let mut req = request();
    req.approval = Some(reconcile(&db, false, &req, &observe)?.approval);
    req.devices.push((8, 4));
    assert!(reconcile(&db, true, &req, &observe).is_err());
    req.devices.pop();
    db.execute_batch("INSERT INTO workflow_tasks VALUES('pending','{}')")?;
    assert!(reconcile(&db, true, &req, &observe).is_err());
    db.execute_batch("DELETE FROM workflow_tasks")?;
    let game = &before.install.root;
    let first = std::cell::Cell::new(true);
    let replace = |path: &Path, old: &RootIdentity| {
        if path == game && !first.replace(false) {
            fs::rename(game, temp.path().join("kept"))?;
            fs::create_dir(game)?;
            fs::write(game.join("play.exe"), b"replacement")?;
        }
        observe(path, old)
    };
    assert!(reconcile(&db, true, &req, &replace).is_err());
    assert_eq!(get(&db, &before.id())?.as_ref(), Some(&before));
    assert!(wdeck_storage::current_directory_proof(&db, before.install.id)?.is_none());
    assert_eq!(fs::read(temp.path().join("kept/save"))?, b"progress");
    fs::rename(game, temp.path().join("replacement"))?;
    fs::rename(temp.path().join("kept"), game)?;
    db.execute("UPDATE storage_jobs SET target_root=NULL", [])?;
    assert!(reconcile(&db, true, &req, &observe).is_err());
    assert_eq!(get(&db, &before.id())?.as_ref(), Some(&before));
    Ok(())
}
