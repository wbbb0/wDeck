use anyhow::Result;
use rusqlite::Connection;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;
use tempfile::TempDir;
use uuid::Uuid;
use wdeck_archive_ui::{
    after_exit, after_uncertain_exit, backup_for_uninstall, before_launch, policy, record_backup,
    report_after_exit, revoke_uninstall_review, Archives, Clearance, ExitReason, Outcome, Policy,
    RootIdentity, SaveBase, SaveRoots, SaveSelection, UNINSTALL_REVIEW_REQUIRED,
};
use wdeck_protocol::Page;
use wdeck_saves::{SaveStore, SnapshotKind};

#[test]
fn exchange_picker_rejects_stale_tickets_and_receiving_needs_a_separate_restore_confirmation(
) -> Result<()> {
    use wdeck_protocol::{Pick, PickedPath};

    let from = Fixture::new()?;
    let to = Fixture::new()?;
    let destination = from._temp.path().join("transfer");
    fs::create_dir(&destination)?;
    fs::write(from.roots.game.join("save/記録"), b"progress from source")?;
    fs::write(to.roots.game.join("save/current-only"), b"local only")?;
    for number in 0..12 {
        fs::write(
            from.roots.game.join(format!("save/slot-{number}")),
            b"transfer fixture",
        )?;
    }

    let open = |fixture: &Fixture, title: &str| -> Result<Archives> {
        let mut archives = fixture.open()?.with_exchange_device(title);
        archives.view_with_clearance(
            &fixture.db,
            fixture.install,
            fixture.roots.clone(),
            Some(RootIdentity::capture(&fixture.roots.game)?),
            Some(Clearance {
                entry: fixture.roots.game.join("start.exe"),
                protected: Vec::new(),
            }),
            0,
        )?;
        archives.exchange_context(fixture.install, title.into(), Vec::new());
        finish(&mut archives, fixture)?;
        edit(&mut archives, fixture, "manual-path", "save")?;
        edit(&mut archives, fixture, "manual-add", "")?;
        edit(&mut archives, fixture, "exchange-open", "")?;
        Ok(archives)
    };
    let mut export = open(&from, "来源游戏")?;
    let pick = edit(&mut export, &from, "exchange-export", "")?
        .into_iter()
        .find_map(|outcome| match outcome {
            Outcome::Pick(_, pick) => Some(pick),
            _ => None,
        })
        .unwrap();
    let Pick::LocalDirectory(ticket) = pick else {
        panic!("expected local directory picker");
    };
    assert!(export
        .exchange_picked(Pick::LocalDirectory(ticket + 1), None)
        .is_empty());
    let owner = export.view_ref(from.install).unwrap();
    assert_eq!(export.picker_owner(pick), Some(owner));
    let second = Uuid::new_v4();
    export.view(&from.db, second, from.roots.clone())?;
    finish(&mut export, &from)?;
    let other = export.view_ref(second).unwrap();
    assert_eq!(export.picker_owner(pick), Some(owner));
    assert!(
        matches!(export.exchange_picked(pick, None).as_slice(), [Outcome::Page(id, _)] if *id == owner)
    );
    assert_eq!(export.view_ref(second).unwrap(), other);
    assert!(export.exchange_picked(pick, None).is_empty());
    assert!(export.picker_owner(pick).is_none());
    export.view_with_clearance(
        &from.db,
        from.install,
        from.roots.clone(),
        Some(RootIdentity::capture(&from.roots.game)?),
        Some(Clearance {
            entry: from.roots.game.join("start.exe"),
            protected: Vec::new(),
        }),
        0,
    )?;
    assert_eq!(export.view_ref(from.install), Some(owner));
    export.back(owner);
    edit(&mut export, &from, "exchange-open", "")?;
    let pick = edit(&mut export, &from, "exchange-export", "")?
        .into_iter()
        .find_map(|outcome| match outcome {
            Outcome::Pick(_, pick) => Some(pick),
            _ => None,
        })
        .unwrap();
    export.exchange_picked(
        pick,
        Some(PickedPath {
            entry_hint: None,
            path: destination.clone(),
            directory: true,
        }),
    );
    finish(&mut export, &from)?;
    assert_eq!(export.page(from.install).unwrap().title, "确认导出存档包");
    edit(&mut export, &from, "exchange-confirm", "")?;
    finish(&mut export, &from)?;
    assert_eq!(export.page(from.install).unwrap().note, "存档包已发布");
    let package = fs::read_dir(&destination)?.next().unwrap()?.path();

    let mut import = open(&to, "本机游戏")?;
    let pick = edit(&mut import, &to, "exchange-import", "")?
        .into_iter()
        .find_map(|outcome| match outcome {
            Outcome::Pick(_, pick) => Some(pick),
            _ => None,
        })
        .unwrap();
    assert!(matches!(pick, Pick::LocalFile(_)));
    import.exchange_picked(
        pick,
        Some(PickedPath {
            entry_hint: None,
            path: package,
            directory: false,
        }),
    );
    finish(&mut import, &to)?;
    let preview = import.page(to.install).unwrap();
    let output = std::env::var_os("WD_SAVE_EXCHANGE_FIXTURE").map(PathBuf::from);
    if let Some(path) = &output {
        fs::create_dir_all(path)?;
        fs::write(path.join("review.json"), serde_json::to_vec(&preview)?)?;
    }
    assert!(preview.note.contains("未经认证"));
    assert_eq!(preview.cursor, "exchange-back");
    assert_eq!(preview.field("exchange-game").unwrap().value, "本机游戏");
    edit(&mut import, &to, "exchange-confirm", "")?;
    finish(&mut import, &to)?;
    assert_eq!(
        fs::read(to.roots.game.join("save/記録"))?,
        b"portable before"
    );
    edit(&mut import, &to, "exchange-restore", "")?;
    finish(&mut import, &to)?;
    assert_eq!(import.page(to.install).unwrap().title, "核对并恢复对端备份");
    assert!(import
        .page(to.install)
        .unwrap()
        .field("exchange-count")
        .unwrap()
        .value
        .contains("保留 1"));
    edit(&mut import, &to, "exchange-next", "")?;
    assert!(import
        .page(to.install)
        .unwrap()
        .field("exchange-path-13-0")
        .unwrap()
        .label
        .contains("会保留"));
    edit(&mut import, &to, "exchange-previous", "")?;
    if let Some(path) = &output {
        fs::write(
            path.join("restore.json"),
            serde_json::to_vec(&import.page(to.install).unwrap())?,
        )?;
    }
    assert_eq!(import.page(to.install).unwrap().cursor, "exchange-back");
    edit(&mut import, &to, "exchange-confirm", "")?;
    finish(&mut import, &to)?;
    assert_eq!(
        fs::read(to.roots.game.join("save/記録"))?,
        b"progress from source"
    );
    Ok(())
}

struct Fixture {
    _temp: TempDir,
    store: PathBuf,
    roots: SaveRoots,
    install: Uuid,
    db: Connection,
}

impl Fixture {
    fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let base = temp.path();
        let game = base.join("game");
        let prefix = base.join("pfx");
        fs::create_dir_all(game.join("save"))?;
        fs::create_dir_all(prefix.join("drive_c/users/steamuser/AppData/Roaming/作品"))?;
        fs::write(game.join("save/記録"), b"portable before")?;
        fs::write(
            prefix.join("drive_c/users/steamuser/AppData/Roaming/作品/config.dat"),
            b"prefix before",
        )?;
        let store = base.join("backups");
        let db = Connection::open(base.join("core.sqlite"))?;
        Ok(Self {
            _temp: temp,
            store,
            roots: SaveRoots {
                emulator: None,
                game,
                entry_dir: None,
                prefix: Some(prefix),
            },
            install: Uuid::new_v4(),
            db,
        })
    }

    fn open(&self) -> Result<Archives> {
        Archives::open(self.store.clone())
    }
}

fn finish(archives: &mut Archives, fixture: &Fixture) -> Result<Vec<Outcome>> {
    let event = archives.events().recv_timeout(Duration::from_secs(5))?;
    archives.handle(&fixture.db, event)
}

fn edit(
    archives: &mut Archives,
    fixture: &Fixture,
    field: &str,
    value: &str,
) -> Result<Vec<Outcome>> {
    let revision = archives.page(fixture.install).unwrap().revision;
    let owner = archives.view_ref(fixture.install).unwrap();
    archives.edit(&fixture.db, owner, revision, field, value.into())
}

#[test]
fn emulated_game_backs_up_private_saves_and_retains_them_on_uninstall() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new()?;
    let data = fixture._temp.path();
    fs::set_permissions(data, fs::Permissions::from_mode(0o700))?;
    let private = data
        .join("emulation")
        .join(fixture.install.to_string())
        .join("banana");
    let roots = SaveRoots {
        emulator: Some(private.clone()),
        prefix: None,
        ..fixture.roots.clone()
    };
    let guard = before_launch(&fixture.store, fixture.install, &roots)?;
    for name in ["save", "save.work"] {
        fs::create_dir(private.join(name))?;
        fs::write(private.join(name).join("slot"), name)?;
    }
    let snapshot = after_exit(&fixture.store, guard, &roots, Policy::default())?.unwrap();
    assert_eq!(snapshot.files, 1);
    let store = SaveStore::open(&fixture.store)?;
    let guard = store.lock(fixture.install)?;
    let review = store.review_snapshot(&guard, snapshot.id)?;
    assert_eq!(
        review.targets().collect::<Vec<_>>(),
        [(
            &SaveSelection {
                base: SaveBase::Emulator,
                relative: "save/slot".into(),
            },
            true
        )]
    );
    drop(guard);
    let mut archives = fixture.open()?.with_exchange_device("test");
    archives.view(&fixture.db, fixture.install, roots.clone())?;
    finish(&mut archives, &fixture)?;
    let page = archives.page(fixture.install).unwrap();
    assert!(page
        .fields
        .iter()
        .any(|f| f.key == "candidate-0" && f.label.contains("模拟器存档")));
    assert!(!page.fields.iter().any(|f| matches!(
        f.key.as_str(),
        "candidate-1" | "manual-add" | "exchange-open" | "clear-saves" | "review-unselected"
    )));
    let origin = RootIdentity::capture(&roots.game)?;
    drop(backup_for_uninstall(
        &fixture.store,
        fixture.install,
        &roots,
        origin,
        &Policy::default(),
    )?);
    assert_eq!(fs::read(private.join("save/slot"))?, b"save");
    Ok(())
}

#[test]
fn uninstall_requires_review_and_only_captures_explicit_paths_without_a_prefix() -> Result<()> {
    let fixture = Fixture::new()?;
    let roots = SaveRoots {
        prefix: None,
        ..fixture.roots.clone()
    };
    let origin = RootIdentity::capture(&roots.game)?;
    let backup = |policy: &Policy| {
        backup_for_uninstall(
            &fixture.store,
            fixture.install,
            &roots,
            origin.clone(),
            policy,
        )
    };
    let mut archives = fixture.open()?;
    assert!(
        matches!(backup(&Policy::default()), Err(error) if error.to_string() == UNINSTALL_REVIEW_REQUIRED)
    );
    archives.view_with_origin(
        &fixture.db,
        fixture.install,
        roots.clone(),
        Some(origin.clone()),
    )?;
    finish(&mut archives, &fixture)?;
    edit(&mut archives, &fixture, "review-unselected", "")?;
    let reviewed = policy(&fixture.db, fixture.install)?;
    assert!(!reviewed.reviewed_unselected.is_empty());
    drop(backup(&reviewed)?);
    let store = SaveStore::open(&fixture.store)?;
    assert!(store.list(&store.lock(fixture.install)?)?.is_empty());
    let mut old = reviewed.clone();
    old.reviewed_unselected_proofs.clear();
    assert!(matches!(backup(&old), Err(error) if error.to_string() == UNINSTALL_REVIEW_REQUIRED));
    fs::write(roots.game.join("save/記録"), b"updated content")?;
    assert!(
        matches!(backup(&reviewed), Err(error) if error.to_string() == UNINSTALL_REVIEW_REQUIRED)
    );
    revoke_uninstall_review(&fixture.db, fixture.install)?;
    let revoked = policy(&fixture.db, fixture.install)?;
    assert_eq!(revoked, Policy::default());
    assert!(
        matches!(backup(&revoked), Err(error) if error.to_string() == UNINSTALL_REVIEW_REQUIRED)
    );

    edit(&mut archives, &fixture, "candidate-0", "true")?;
    let selected = policy(&fixture.db, fixture.install)?;
    let unexpected = roots.game.join("second.sav");
    fs::write(&unexpected, b"unselected portable file")?;
    assert!(
        matches!(backup(&selected), Err(error) if error.to_string() == UNINSTALL_REVIEW_REQUIRED)
    );
    fs::remove_file(&unexpected)?;
    let guard = backup(&selected)?;
    let snapshots = store.list(&guard)?;
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].kind, SnapshotKind::BeforeUninstall);
    assert_eq!(snapshots[0].files, 1);
    assert!(store.lock(fixture.install).is_err());
    drop(guard);

    fs::remove_dir_all(roots.game.join("save"))?;
    let unused_install = Uuid::new_v4();
    let guard = backup_for_uninstall(
        &fixture.store,
        unused_install,
        &roots,
        origin,
        &Policy::default(),
    )?;
    assert!(store.list(&guard)?.is_empty());
    Ok(())
}

#[test]
fn uninstall_does_not_require_approval_for_retained_prefix_candidates() -> Result<()> {
    let fixture = Fixture::new()?;
    let roots = &fixture.roots;
    let origin = RootIdentity::capture(&roots.game)?;
    let prefix = roots.prefix.as_ref().unwrap();
    let app = prefix.join("drive_c/users/steamuser/AppData/Local/Publisher");
    let cached = app.join("Cache/shader.bin");
    fs::create_dir_all(cached.parent().unwrap())?;
    fs::write(&cached, b"prefix cache")?;
    fs::write(app.join("progress.dat"), b"prefix progress")?;
    let backup = |policy: &Policy| {
        backup_for_uninstall(
            &fixture.store,
            fixture.install,
            roots,
            origin.clone(),
            policy,
        )
    };

    let game_save = roots.game.join("save");
    let parked = roots.game.join("renamed");
    fs::rename(&game_save, &parked)?;
    drop(backup(&Policy::default())?);
    fs::rename(&parked, &game_save)?;

    let mut archives = fixture.open()?;
    archives.view_with_origin(
        &fixture.db,
        fixture.install,
        roots.clone(),
        Some(origin.clone()),
    )?;
    finish(&mut archives, &fixture)?;
    let review = archives.page(fixture.install).unwrap();
    assert!(review.accepts(review.revision, "review-unselected", ""));
    edit(&mut archives, &fixture, "manual-base", "1")?;
    edit(
        &mut archives,
        &fixture,
        "manual-path",
        "drive_c/users/steamuser/AppData/Local/Publisher/progress.dat",
    )?;
    edit(&mut archives, &fixture, "manual-add", "")?;
    edit(&mut archives, &fixture, "review-unselected", "")?;
    let approved = policy(&fixture.db, fixture.install)?;
    assert_eq!(approved.reviewed_unselected.len(), 1);
    assert_eq!(approved.reviewed_unselected[0].base, SaveBase::Game);
    assert_eq!(approved.selected[0].base, SaveBase::Prefix);

    let guard = backup(&approved)?;
    let store = SaveStore::open(&fixture.store)?;
    let snapshots = store.list(&guard)?;
    assert_eq!(snapshots.len(), 1);
    let snapshot = store.review_snapshot(&guard, snapshots[0].id)?;
    assert_eq!(
        snapshot.targets().collect::<Vec<_>>(),
        [(&approved.selected[0], true)]
    );
    assert_eq!(fs::read(cached)?, b"prefix cache");
    Ok(())
}

#[test]
fn clear_confirmation_is_safe_and_clear_preserves_unselected_files() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut archives = fixture.open()?;
    let unselected = fixture.roots.game.join("unselected.txt");
    let selected = fixture.roots.game.join("save/記録");
    let linked = fixture.roots.game.join("save/link");
    fs::write(&unselected, b"unselected")?;
    let clearance = Clearance {
        protected: Vec::new(),
        entry: fixture.roots.game.join("play.exe"),
    };
    archives.view_with_clearance(
        &fixture.db,
        fixture.install,
        fixture.roots.clone(),
        None,
        Some(clearance.clone()),
        0,
    )?;
    finish(&mut archives, &fixture)?;
    edit(&mut archives, &fixture, "candidate-0", "true")?;
    edit(&mut archives, &fixture, "clear-saves", "")?;
    finish(&mut archives, &fixture)?;
    let canceled = archives.page(fixture.install).unwrap();
    assert_eq!(canceled.cursor, "change-cancel");
    assert_eq!(canceled.primary, "change-confirm");
    assert!(archives.clearance_matches(fixture.install, Some(&clearance)));
    assert!(!archives.clearance_matches(fixture.install, None));
    edit(&mut archives, &fixture, "change-cancel", "")?;
    assert!(archives
        .edit(
            &fixture.db,
            archives.view_ref(fixture.install).unwrap(),
            canceled.revision,
            "change-confirm",
            String::new()
        )?
        .is_empty());
    assert!(selected.is_file());

    std::os::unix::fs::symlink(&unselected, &linked)?;
    edit(&mut archives, &fixture, "clear-saves", "")?;
    finish(&mut archives, &fixture)?;
    assert!(archives
        .page(fixture.install)
        .unwrap()
        .error
        .contains("不能安全处理"));
    assert!(selected.is_file());
    fs::remove_file(linked)?;

    edit(&mut archives, &fixture, "clear-saves", "")?;
    finish(&mut archives, &fixture)?;
    edit(&mut archives, &fixture, "change-confirm", "")?;
    let outcomes = finish(&mut archives, &fixture)?;
    assert_eq!(
        outcomes
            .iter()
            .filter(
                |outcome| matches!(outcome, Outcome::SummaryChanged(id) if *id == fixture.install)
            )
            .count(),
        1
    );
    assert!(!selected.exists());
    assert_eq!(fs::read(unselected)?, b"unselected");
    let store = SaveStore::open(&fixture.store)?;
    let guard = store.lock(fixture.install)?;
    let protected = store.list(&guard)?.pop().unwrap();
    assert_eq!(protected.kind, SnapshotKind::BeforeClear);
    assert_eq!(protected.files, 1);
    store.restore(&guard, &fixture.roots, protected.id, &Default::default())?;
    assert_eq!(fs::read(selected)?, b"portable before");
    Ok(())
}

#[test]
fn clearing_without_directory_proof_only_offers_independent_prefix_targets() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut archives = fixture.open()?;
    archives.view(&fixture.db, fixture.install, fixture.roots.clone())?;
    finish(&mut archives, &fixture)?;
    edit(&mut archives, &fixture, "candidate-0", "true")?;
    assert!(
        archives
            .page(fixture.install)
            .unwrap()
            .field("clear-saves")
            .unwrap()
            .disabled
    );
    edit(&mut archives, &fixture, "candidate-1", "true")?;
    edit(&mut archives, &fixture, "clear-saves", "")?;
    finish(&mut archives, &fixture)?;
    let confirm = archives.page(fixture.install).unwrap();
    assert!(confirm.note.contains("1 个文件"));
    assert!(confirm
        .fields
        .iter()
        .any(|field| field.value.contains("config.dat")));
    edit(&mut archives, &fixture, "change-confirm", "")?;
    finish(&mut archives, &fixture)?;
    assert!(fixture.roots.game.join("save/記録").is_file());
    assert!(!fixture
        .roots
        .prefix
        .as_ref()
        .unwrap()
        .join("drive_c/users/steamuser/AppData/Roaming/作品/config.dat")
        .exists());
    Ok(())
}

#[test]
fn detached_view_retires_old_backups_and_invalidates_pending_summary() -> Result<()> {
    let fixture = Fixture::new()?;
    let guard = || before_launch(&fixture.store, fixture.install, &fixture.roots);
    let configured = Policy::default();
    let old = after_exit(&fixture.store, guard()?, &fixture.roots, configured.clone())?.unwrap();
    let normal = after_exit(&fixture.store, guard()?, &fixture.roots, configured.clone())?.unwrap();
    let newest =
        after_uncertain_exit(&fixture.store, guard()?, &fixture.roots, configured.clone())?
            .unwrap();
    let mut archives = fixture.open()?;
    let opened = archives.detached_view(&fixture.db, fixture.install)?;
    assert!(opened.fields.iter().all(|field| {
        field.key != "snapshot" && field.key != "clear-saves" && !field.key.starts_with("restore-")
    }));
    finish(&mut archives, &fixture)?;
    edit(
        &mut archives,
        &fixture,
        &format!("delete-{}", normal.id),
        "",
    )?;
    finish(&mut archives, &fixture)?;
    assert!(archives
        .page(fixture.install)
        .unwrap()
        .error
        .contains("最近一次正常退出"));
    edit(&mut archives, &fixture, "clean-backups", "")?;
    finish(&mut archives, &fixture)?;
    let confirm = archives.page(fixture.install).unwrap();
    assert!(confirm.field(&format!("retire-{}", old.id)).is_some());
    assert!(confirm.field(&format!("retire-{}", normal.id)).is_none());
    assert!(confirm.field(&format!("retire-{}", newest.id)).is_none());
    edit(&mut archives, &fixture, "change-confirm", "")?;
    finish(&mut archives, &fixture)?;
    let store = SaveStore::open(&fixture.store)?;
    let lock = store.lock(fixture.install)?;
    let left = store.list(&lock)?;
    assert_eq!(left.len(), 2);
    assert!(left.contains(&normal) && left.contains(&newest));
    drop(lock);

    // Put a manual success in the SQLite summary and capture its unlocked
    // history response before deleting the corresponding snapshot.
    archives.view(&fixture.db, fixture.install, fixture.roots.clone())?;
    finish(&mut archives, &fixture)?;
    edit(&mut archives, &fixture, "snapshot", "")?;
    finish(&mut archives, &fixture)?;
    let manual = store
        .list(&store.lock(fixture.install)?)?
        .into_iter()
        .find(|snapshot| snapshot.kind == SnapshotKind::Manual)
        .unwrap();
    archives.details(
        &fixture.db,
        fixture.install,
        &mut Page::new("details", "details"),
    )?;
    let old_response = archives.events().recv_timeout(Duration::from_secs(5))?;
    archives.detached_view(&fixture.db, fixture.install)?;
    finish(&mut archives, &fixture)?;
    edit(
        &mut archives,
        &fixture,
        &format!("delete-{}", manual.id),
        "",
    )?;
    finish(&mut archives, &fixture)?;
    edit(&mut archives, &fixture, "change-confirm", "")?;
    finish(&mut archives, &fixture)?;
    assert!(archives.handle(&fixture.db, old_response)?.is_empty());
    let mut details = Page::new("details", "details");
    archives.details(&fixture.db, fixture.install, &mut details)?;
    assert!(details.field("save-attempt").is_none());
    finish(&mut archives, &fixture)?;
    let mut details = Page::new("details", "details");
    archives.details(&fixture.db, fixture.install, &mut details)?;
    assert!(details
        .field("last-save")
        .unwrap()
        .value
        .starts_with("自动备份"));
    Ok(())
}

#[test]
fn launch_guard_and_default_exit_capture_only_portable_save_data() -> Result<()> {
    let fixture = Fixture::new()?;
    let guard = before_launch(&fixture.store, fixture.install, &fixture.roots)?;
    assert!(before_launch(&fixture.store, fixture.install, &fixture.roots).is_err());
    let snapshot = after_exit(
        &fixture.store,
        guard,
        &fixture.roots,
        policy(&fixture.db, fixture.install)?,
    )?
    .unwrap();
    assert_eq!(snapshot.kind, SnapshotKind::Automatic);
    assert_eq!(snapshot.files, 1);
    assert_eq!(snapshot.bytes, "portable before".len() as u64);
    let guard = before_launch(&fixture.store, fixture.install, &fixture.roots)?;
    let disabled = Policy {
        automatic: false,
        ..Policy::default()
    };
    assert!(after_exit(&fixture.store, guard, &fixture.roots, disabled)?.is_none());
    let store = SaveStore::open(&fixture.store)?;
    assert_eq!(store.list(&store.lock(fixture.install)?)?.len(), 1);
    Ok(())
}

#[test]
fn automatic_retention_shares_one_slot_and_preserves_the_latest_normal_backup() -> Result<()> {
    let fixture = Fixture::new()?;
    let configured = Policy {
        retain: 1,
        ..Policy::default()
    };
    let guard = || before_launch(&fixture.store, fixture.install, &fixture.roots);
    let store = SaveStore::open(&fixture.store)?;
    let lock = guard()?;
    let manual = store.snapshot(
        &lock,
        &fixture.roots,
        &[SaveSelection {
            base: SaveBase::Game,
            relative: "save".into(),
        }],
        SnapshotKind::Manual,
        1,
        &Default::default(),
    )?;
    store.restore(&lock, &fixture.roots, manual.id, &Default::default())?;
    drop(lock);
    let normal = after_exit(&fixture.store, guard()?, &fixture.roots, configured.clone())?.unwrap();
    let first = after_uncertain_exit(&fixture.store, guard()?, &fixture.roots, configured.clone())?
        .unwrap();
    let second =
        after_uncertain_exit(&fixture.store, guard()?, &fixture.roots, configured.clone())?
            .unwrap();
    assert_eq!(second.kind, SnapshotKind::UncertainExit);
    let disabled = Policy {
        automatic: false,
        ..configured.clone()
    };
    assert!(after_uncertain_exit(&fixture.store, guard()?, &fixture.roots, disabled)?.is_none());
    let lock = guard()?;
    let list = store.list(&lock)?;
    assert_eq!(list.len(), 4);
    assert!(list.iter().any(|snapshot| snapshot.id == manual.id));
    assert!(list
        .iter()
        .any(|snapshot| snapshot.kind == SnapshotKind::BeforeRestore));
    assert!(list.iter().any(|snapshot| snapshot.id == normal.id));
    assert!(list.iter().any(|snapshot| snapshot.id == second.id));
    assert!(!list.iter().any(|snapshot| snapshot.id == first.id));
    drop(lock);

    let mut archives = fixture.open()?;
    archives.view(&fixture.db, fixture.install, fixture.roots.clone())?;
    finish(&mut archives, &fixture)?;
    let page = archives.page(fixture.install).unwrap();
    assert!(page
        .fields
        .iter()
        .any(|field| field.key == "retain" && field.label == "自动备份保留份数"));
    for id in [normal.id, second.id] {
        assert!(page.fields.iter().any(|field| {
            field.key == format!("restore-{id}") && field.label.starts_with("自动备份 · ")
        }));
    }

    let newer = after_exit(&fixture.store, guard()?, &fixture.roots, configured)?.unwrap();
    let list = store.list(&guard()?)?;
    assert_eq!(list.len(), 3);
    assert!(!list.iter().any(|snapshot| snapshot.id == normal.id));
    assert!(list.iter().any(|snapshot| snapshot.id == newer.id));
    assert!(!list.iter().any(|snapshot| snapshot.id == second.id));
    Ok(())
}

#[test]
fn unavailable_snapshot_is_reported_beside_the_usable_one() -> Result<()> {
    let fixture = Fixture::new()?;
    let capture = || {
        let guard = before_launch(&fixture.store, fixture.install, &fixture.roots)?;
        after_uncertain_exit(&fixture.store, guard, &fixture.roots, Policy::default())
    };
    let damaged = capture()?.unwrap();
    let good = capture()?.unwrap();
    fs::remove_file(
        fixture
            .store
            .join(fixture.install.to_string())
            .join("snapshots")
            .join(damaged.id.to_string())
            .join("manifest.json"),
    )?;
    let mut archives = fixture.open()?;
    archives.view(&fixture.db, fixture.install, fixture.roots.clone())?;
    finish(&mut archives, &fixture)?;
    let page = archives.page(fixture.install).unwrap();
    assert!(page.error.is_empty());
    assert!(page
        .fields
        .iter()
        .any(|field| field.key == format!("unavailable-{}", damaged.id) && field.disabled));
    assert!(page
        .fields
        .iter()
        .any(|field| field.key == format!("restore-{}", good.id)
            && field.label.starts_with("自动备份 · ")));
    assert!(!page
        .fields
        .iter()
        .any(|field| field.key == format!("restore-{}", damaged.id)));
    edit(&mut archives, &fixture, &format!("restore-{}", good.id), "")?;
    finish(&mut archives, &fixture)?;
    edit(&mut archives, &fixture, "restore-confirm", "")?;
    finish(&mut archives, &fixture)?;
    assert!(archives.page(fixture.install).unwrap().error.is_empty());
    Ok(())
}

#[test]
fn policy_is_per_install_and_validates_manual_prefix_paths() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut archives = fixture.open()?;
    archives.view(&fixture.db, fixture.install, fixture.roots.clone())?;
    finish(&mut archives, &fixture)?;
    edit(&mut archives, &fixture, "portable", "false")?;
    edit(&mut archives, &fixture, "retain", "2")?;
    edit(&mut archives, &fixture, "manual-base", "1")?;
    edit(&mut archives, &fixture, "manual-path", "../outside")?;
    edit(&mut archives, &fixture, "manual-add", "")?;
    assert!(policy(&fixture.db, fixture.install)?.selected.is_empty());
    edit(
        &mut archives,
        &fixture,
        "manual-path",
        "drive_c/users/steamuser/AppData/Roaming/作品",
    )?;
    edit(&mut archives, &fixture, "manual-add", "")?;
    let configured = policy(&fixture.db, fixture.install)?;
    assert_eq!(configured.selected.len(), 1);
    assert!(!configured.discover_portable);
    assert_eq!(configured.retain, 2);
    assert_eq!(policy(&fixture.db, Uuid::new_v4())?, Policy::default());
    let guard = before_launch(&fixture.store, fixture.install, &fixture.roots)?;
    let snapshot = after_exit(&fixture.store, guard, &fixture.roots, configured)?.unwrap();
    assert_eq!(snapshot.bytes, "prefix before".len() as u64);
    Ok(())
}

#[test]
fn restore_requires_selection_and_confirmation_and_keeps_current_backup() -> Result<()> {
    let fixture = Fixture::new()?;
    let guard = before_launch(&fixture.store, fixture.install, &fixture.roots)?;
    let snapshot = after_exit(&fixture.store, guard, &fixture.roots, Policy::default())?.unwrap();
    let path = fixture.roots.game.join("save/記録");
    fs::write(&path, b"portable after")?;
    let mut archives = fixture.open()?;
    archives.view(&fixture.db, fixture.install, fixture.roots.clone())?;
    finish(&mut archives, &fixture)?;
    assert!(edit(&mut archives, &fixture, "restore-confirm", "")?.is_empty());
    edit(
        &mut archives,
        &fixture,
        &format!("restore-{}", snapshot.id),
        "",
    )?;
    assert_eq!(fs::read(&path)?, b"portable after");
    finish(&mut archives, &fixture)?;
    edit(&mut archives, &fixture, "restore-confirm", "")?;
    let outcomes = finish(&mut archives, &fixture)?;
    assert!(outcomes
        .iter()
        .any(|outcome| matches!(outcome, Outcome::Notify(_))));
    assert_eq!(fs::read(&path)?, b"portable before");
    let store = SaveStore::open(&fixture.store)?;
    let snapshots = store.list(&store.lock(fixture.install)?)?;
    assert!(snapshots
        .iter()
        .any(|snapshot| snapshot.kind == SnapshotKind::BeforeRestore));
    Ok(())
}

#[test]
fn later_history_can_restore_an_older_snapshot_and_revokes_previous_page_actions() -> Result<()> {
    let fixture = Fixture::new()?;
    let store = SaveStore::open(&fixture.store)?;
    let lock = store.lock(fixture.install)?;
    let game_file = fixture.roots.game.join("save/記録");
    let selected = [SaveSelection {
        base: SaveBase::Game,
        relative: "save".into(),
    }];
    let mut by_id = std::collections::HashMap::new();
    for number in 0..22 {
        let data = format!("save version {number}").into_bytes();
        fs::write(&game_file, &data)?;
        let snapshot = store.snapshot(
            &lock,
            &fixture.roots,
            &selected,
            SnapshotKind::Manual,
            1,
            &Default::default(),
        )?;
        by_id.insert(snapshot.id, data);
    }
    let newest_state = fs::read(&game_file)?;
    let listing = store.list(&lock)?;
    let current_key = format!("restore-{}", listing[0].id);
    let older = listing
        .iter()
        .skip(20)
        .find(|entry| by_id[&entry.id] != newest_state)
        .unwrap()
        .id;
    let older_key = format!("restore-{older}");
    drop(lock);

    let mut archives = fixture.open()?;
    archives.view(&fixture.db, fixture.install, fixture.roots.clone())?;
    finish(&mut archives, &fixture)?;
    let first = archives.page(fixture.install).unwrap();
    assert_eq!(
        first
            .fields
            .iter()
            .filter(|f| f.key.starts_with("restore-"))
            .count(),
        20
    );
    assert!(first
        .fields
        .iter()
        .any(|f| f.key == "snapshots-page" && f.value == "第 1 页，共 2 页"));
    assert!(first.accepts(first.revision, &current_key, ""));
    assert!(!first.accepts(first.revision, &older_key, ""));
    edit(&mut archives, &fixture, "snapshots-next", "")?;
    let second = archives.page(fixture.install).unwrap();
    assert_eq!(
        second
            .fields
            .iter()
            .filter(|f| f.key.starts_with("restore-"))
            .count(),
        2
    );
    assert!(second
        .fields
        .iter()
        .any(|f| f.key == "snapshots-page" && f.value == "第 2 页，共 2 页"));
    assert!(second.accepts(second.revision, &older_key, ""));
    assert!(!second.accepts(second.revision, "snapshots-next", ""));
    let owner = archives.view_ref(fixture.install).unwrap();
    assert!(archives
        .edit(
            &fixture.db,
            owner,
            first.revision,
            &older_key,
            String::new()
        )?
        .is_empty());
    assert!(archives
        .edit(
            &fixture.db,
            owner,
            second.revision,
            &current_key,
            String::new()
        )?
        .is_empty());

    edit(&mut archives, &fixture, "snapshots-previous", "")?;
    let back_to_first = archives.page(fixture.install).unwrap();
    assert!(back_to_first.accepts(back_to_first.revision, &current_key, ""));
    assert!(!back_to_first.accepts(back_to_first.revision, "snapshots-previous", ""));
    edit(&mut archives, &fixture, "snapshots-next", "")?;

    edit(&mut archives, &fixture, &older_key, "")?;
    finish(&mut archives, &fixture)?;
    let confirm = archives.page(fixture.install).unwrap();
    assert!(confirm.accepts(confirm.revision, "restore-confirm", ""));
    edit(&mut archives, &fixture, "restore-cancel", "")?;
    assert!(archives
        .page(fixture.install)
        .unwrap()
        .fields
        .iter()
        .any(|f| f.key == older_key));
    assert!(archives
        .edit(
            &fixture.db,
            archives.view_ref(fixture.install).unwrap(),
            confirm.revision,
            "restore-confirm",
            String::new()
        )?
        .is_empty());
    assert_eq!(fs::read(&game_file)?, newest_state);

    edit(&mut archives, &fixture, "refresh", "")?;
    finish(&mut archives, &fixture)?;
    let refreshed = archives.page(fixture.install).unwrap();
    assert!(refreshed
        .fields
        .iter()
        .any(|f| f.key == "snapshots-page" && f.value.starts_with("第 1 页")));
    assert!(!refreshed.accepts(refreshed.revision, &older_key, ""));
    edit(&mut archives, &fixture, "snapshots-next", "")?;
    edit(&mut archives, &fixture, &older_key, "")?;
    finish(&mut archives, &fixture)?;
    edit(&mut archives, &fixture, "restore-confirm", "")?;
    finish(&mut archives, &fixture)?;
    assert_eq!(fs::read(&game_file)?, by_id[&older]);
    assert!(archives
        .page(fixture.install)
        .unwrap()
        .fields
        .iter()
        .any(|f| f.key == "snapshots-page" && f.value.starts_with("第 1 页")));
    Ok(())
}

#[test]
fn backup_report_and_restore_show_only_manifest_paths_and_keep_unselected_files() -> Result<()> {
    let fixture = Fixture::new()?;
    let game = fixture.roots.game.join("save/記録");
    let prefix_relative = "drive_c/users/steamuser/AppData/Roaming/作品/config.dat";
    let prefix = fixture.roots.prefix.as_ref().unwrap().join(prefix_relative);
    let unselected = fixture.roots.game.join("unselected.dat");
    fs::write(&unselected, b"outside")?;
    std::os::unix::fs::symlink(&unselected, fixture.roots.game.join("save/unselected-link"))?;
    let mut configured = Policy::default();
    configured.selected.push(SaveSelection {
        base: SaveBase::Prefix,
        relative: prefix_relative.into(),
    });
    let report = report_after_exit(
        &fixture.store,
        before_launch(&fixture.store, fixture.install, &fixture.roots)?,
        &fixture.roots,
        configured.clone(),
        ExitReason::Stopped,
    );
    assert!(!report.failed());
    record_backup(&fixture.db, fixture.install, &report)?;
    let mut archives = fixture.open()?;
    let mut detail = Page::new("details", "details");
    archives.details(&fixture.db, fixture.install, &mut detail)?;
    assert!(detail
        .fields
        .iter()
        .any(|f| f.key == "last-save" && f.value.starts_with("自动备份 · ")));
    assert!(detail
        .fields
        .iter()
        .any(|f| f.key == "save-skipped" && f.value == "1 项"));
    assert!(detail.fields.iter().any(|f| f.label == "Proton 前缀"));
    assert!(!detail.fields.iter().any(|f| f.value.contains("unselected")));
    finish(&mut archives, &fixture)?;
    let store = SaveStore::open(&fixture.store)?;
    let snapshot = store.list(&store.lock(fixture.install)?)?[0].id;
    fs::write(&game, b"game changed")?;
    fs::write(&prefix, b"prefix changed")?;
    fs::write(&unselected, b"outside changed")?;
    archives.view(&fixture.db, fixture.install, fixture.roots.clone())?;
    finish(&mut archives, &fixture)?;
    edit(&mut archives, &fixture, &format!("restore-{snapshot}"), "")?;
    let loading = archives.page(fixture.install).unwrap();
    assert!(!loading.accepts(loading.revision, "restore-confirm", ""));
    finish(&mut archives, &fixture)?;
    let confirm = archives.page(fixture.install).unwrap();
    assert!(confirm
        .fields
        .iter()
        .any(|f| f.label == "写入 · Proton 前缀"));
    assert!(confirm.fields.iter().any(|f| f.label == "写入 · 游戏目录"));
    assert!(confirm
        .fields
        .iter()
        .any(|f| f.key == "restore-size" && f.value.contains("28 字节")));
    assert!(!confirm
        .fields
        .iter()
        .any(|f| f.detail.contains("unselected") || f.value.contains("unselected")));
    edit(&mut archives, &fixture, "restore-confirm", "")?;
    finish(&mut archives, &fixture)?;
    assert_eq!(fs::read(&game)?, b"portable before");
    assert_eq!(fs::read(&prefix)?, b"prefix before");

    let rollback = store
        .list(&store.lock(fixture.install)?)?
        .into_iter()
        .find(|snapshot| snapshot.kind == SnapshotKind::BeforeRestore)
        .unwrap();
    edit(
        &mut archives,
        &fixture,
        &format!("restore-{}", rollback.id),
        "",
    )?;
    finish(&mut archives, &fixture)?;
    edit(&mut archives, &fixture, "restore-confirm", "")?;
    finish(&mut archives, &fixture)?;
    assert_eq!(fs::read(&game)?, b"game changed");
    assert_eq!(fs::read(&prefix)?, b"prefix changed");
    assert_eq!(fs::read(&unselected)?, b"outside changed");

    let guard = before_launch(&fixture.store, fixture.install, &fixture.roots)?;
    fs::remove_file(&prefix)?;
    let failure = report_after_exit(
        &fixture.store,
        guard,
        &fixture.roots,
        configured,
        ExitReason::Normal,
    );
    assert!(failure.failed());
    record_backup(&fixture.db, fixture.install, &failure)?;
    let mut detail = Page::new("details", "details");
    archives.details(&fixture.db, fixture.install, &mut detail)?;
    assert!(detail
        .fields
        .iter()
        .any(|f| f.key == "save-attempt" && f.value == failure.message()));
    assert!(detail
        .fields
        .iter()
        .any(|f| f.key == "last-save" && f.value.contains("2 项")));
    Ok(())
}

#[test]
fn older_snapshot_summary_is_loaded_in_the_background() -> Result<()> {
    let fixture = Fixture::new()?;
    let guard = before_launch(&fixture.store, fixture.install, &fixture.roots)?;
    after_exit(&fixture.store, guard, &fixture.roots, Policy::default())?.unwrap();
    wdeck_archive_ui::install_schema(&fixture.db)?;
    let running = before_launch(&fixture.store, fixture.install, &fixture.roots)?;
    let mut archives = fixture.open()?;
    let mut pending = Page::new("details", "details");
    archives.details(&fixture.db, fixture.install, &mut pending)?;
    assert!(!archives.busy_for_repair(fixture.install));
    assert!(pending
        .fields
        .iter()
        .any(|f| f.key == "last-save" && f.value == "正在核对历史"));
    assert!(
        matches!(finish(&mut archives, &fixture)?.as_slice(), [Outcome::SummaryChanged(id)] if *id == fixture.install)
    );
    let mut detail = Page::new("details", "details");
    let mut reopened = fixture.open()?;
    reopened.details(&fixture.db, fixture.install, &mut detail)?;
    assert!(detail
        .fields
        .iter()
        .any(|f| f.key == "last-save" && f.value.contains("1 项")));
    assert!(detail
        .fields
        .iter()
        .any(|f| f.label == "游戏目录" && f.detail == "save"));
    finish(&mut reopened, &fixture)?;
    drop(running);
    Ok(())
}

#[test]
fn history_does_not_create_archive_directories_or_install_locks() -> Result<()> {
    let fixture = Fixture::new()?;
    assert!(SaveStore::latest_backup(&fixture.store, fixture.install)?.is_none());
    assert!(!fixture.store.exists());

    let store = SaveStore::open(&fixture.store)?;
    let room = fixture.store.join(fixture.install.to_string());
    assert!(SaveStore::latest_backup(&fixture.store, fixture.install)?.is_none());
    assert!(!room.exists());

    drop(store.lock(fixture.install)?);
    let lock = room.join("install-lock");
    fs::remove_file(&lock)?;
    assert!(SaveStore::latest_backup(&fixture.store, fixture.install)?.is_none());
    assert!(!room.join("snapshots").exists());
    assert!(!lock.exists());
    Ok(())
}

#[test]
fn exchange_requests_finish_in_reverse_order_and_keep_their_own_drafts() -> Result<()> {
    use wdeck_archive_ui::ViewRef;
    use wdeck_protocol::{Pick, PickedPath};

    let a = Fixture::new()?;
    let b = Fixture::new()?;
    let mut archives = a.open()?.with_exchange_device("test");
    for fixture in [&a, &b] {
        archives.view_with_clearance(
            &fixture.db,
            fixture.install,
            fixture.roots.clone(),
            Some(RootIdentity::capture(&fixture.roots.game)?),
            Some(Clearance {
                entry: fixture.roots.game.join("start.exe"),
                protected: Vec::new(),
            }),
            0,
        )?;
        finish(&mut archives, fixture)?;
        archives.exchange_context(fixture.install, fixture.install.to_string(), Vec::new());
    }
    let mut choose = |fixture: &Fixture| -> Result<(ViewRef, Pick)> {
        edit(&mut archives, fixture, "manual-path", "save")?;
        edit(&mut archives, fixture, "manual-add", "")?;
        edit(&mut archives, fixture, "exchange-open", "")?;
        let output = edit(&mut archives, fixture, "exchange-export", "")?;
        let Some(Outcome::Pick(owner, ticket)) = output.last() else {
            panic!("missing picker for {}", fixture.install);
        };
        assert_eq!(owner.install, fixture.install);
        Ok((*owner, *ticket))
    };
    let (first, first_pick) = choose(&a)?;
    let (second, second_pick) = choose(&b)?;
    assert_ne!(first_pick, second_pick);
    assert!(!archives.busy_for_repair(a.install));
    assert!(!archives.busy_for_repair(b.install));

    // Defer both worker receipts. One instance must not consume the other's
    // selection just because a review is still pending in the service.
    let select = |fixture: &Fixture| -> Result<PickedPath> {
        let path = fixture._temp.path().join("transfer");
        fs::create_dir(&path)?;
        Ok(PickedPath {
            path,
            directory: true,
            entry_hint: None,
        })
    };
    archives.exchange_picked(second_pick, Some(select(&b)?));
    let receipt_b = archives.events().recv_timeout(Duration::from_secs(5))?;
    archives.exchange_picked(first_pick, Some(select(&a)?));
    let receipt_a = archives.events().recv_timeout(Duration::from_secs(5))?;
    for (owner, receipt, db) in [(second, receipt_b, &b.db), (first, receipt_a, &a.db)] {
        let result = archives.handle(db, receipt)?;
        assert!(matches!(result.as_slice(), [Outcome::Page(target, page)]
            if *target == owner && page.field("exchange-confirm").is_some()));
        assert!(archives.busy_for_repair(owner.install));
    }
    assert!(archives.exchange_picked(first_pick, None).is_empty());
    assert!(archives.exchange_picked(second_pick, None).is_empty());
    archives.back(first);
    assert!(!archives.busy_for_repair(a.install));
    assert!(archives.busy_for_repair(b.install));
    edit(&mut archives, &b, "exchange-confirm", "")?;
    assert!(archives.busy_for(b.install));
    let writing = archives.page(b.install).unwrap();
    assert_eq!(writing.field("exchange-back").unwrap().label, "返回");
    let leaving = archives.back(second);
    assert!(matches!(leaving.as_slice(), [Outcome::Close(target)] if *target == second));
    archives.close_view(b.install);
    assert!(archives.busy_for(b.install));
    let published = finish(&mut archives, &b)?;
    assert!(published
        .iter()
        .all(|out| !matches!(out, Outcome::Page(..))));
    assert_eq!(fs::read_dir(b._temp.path().join("transfer"))?.count(), 1);
    assert!(!archives.busy_for_repair(b.install));
    assert_eq!(archives.view_ref(a.install), Some(first));
    Ok(())
}

#[test]
fn returning_from_the_root_preserves_the_draft_but_closing_revokes_its_owner() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut archives = fixture.open()?;
    let id = fixture.install;
    archives.view(&fixture.db, id, fixture.roots.clone())?;
    finish(&mut archives, &fixture)?;
    let owner = archives.view_ref(id).unwrap();
    let original = archives.page(id).unwrap();
    let replay = archives.view(&fixture.db, id, fixture.roots.clone())?;
    assert!(original.preserves_edit(&replay, "manual-path"));
    assert!(replay.accepts(replay.revision, "manual-path", &"a".repeat(1024)));
    assert!(!replay.accepts(replay.revision, "manual-path", &"a".repeat(1025)));
    edit(&mut archives, &fixture, "manual-path", "save")?;
    assert!(matches!(archives.back(owner).as_slice(), [Outcome::Close(old)] if *old == owner));
    assert_eq!(
        archives
            .page(id)
            .unwrap()
            .field("manual-path")
            .unwrap()
            .value,
        "save"
    );
    archives.close_view(id);
    archives.view(&fixture.db, id, fixture.roots.clone())?;
    finish(&mut archives, &fixture)?;
    let page = archives.page(id).unwrap();
    assert!(page.field("manual-path").unwrap().value.is_empty());
    assert!(archives.back(owner).is_empty());
    assert!(archives
        .edit(
            &fixture.db,
            owner,
            page.revision,
            "automatic",
            "false".into()
        )?
        .is_empty());
    assert!(policy(&fixture.db, id)?.automatic);
    Ok(())
}

#[test]
fn other_install_browsing_preserves_the_first_change_review() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut archives = fixture.open()?;
    let first = fixture.install;
    let other = Uuid::new_v4();
    let clearance = Clearance {
        protected: Vec::new(),
        entry: fixture.roots.game.join("play.exe"),
    };
    archives.view_with_clearance(
        &fixture.db,
        first,
        fixture.roots.clone(),
        None,
        Some(clearance.clone()),
        0,
    )?;
    finish(&mut archives, &fixture)?;
    edit(&mut archives, &fixture, "candidate-0", "true")?;
    edit(&mut archives, &fixture, "clear-saves", "")?;
    finish(&mut archives, &fixture)?;
    let review = archives.page(fixture.install).unwrap();
    assert_eq!(review.primary, "change-confirm");
    assert!(archives.busy_for_repair(first));
    archives.view(&fixture.db, other, fixture.roots.clone())?;
    finish(&mut archives, &fixture)?;
    assert!(!archives.busy_for_repair(other));
    assert!(archives.busy_for_repair(first));
    assert!(archives
        .edit(
            &fixture.db,
            archives.view_ref(other).unwrap(),
            review.revision,
            "change-confirm",
            String::new()
        )?
        .is_empty());
    let resumed = archives.view_with_clearance(
        &fixture.db,
        first,
        fixture.roots.clone(),
        None,
        Some(clearance),
        0,
    )?;
    assert_eq!(resumed.primary, "change-confirm");
    edit(&mut archives, &fixture, "change-cancel", "")?;
    assert!(!archives.busy_for_repair(first));
    Ok(())
}

#[test]
fn reopening_an_install_rejects_the_closed_generations_result_and_binding() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut archives = fixture.open()?;
    let id = fixture.install;
    let roots = &fixture.roots;
    archives.view(&fixture.db, id, roots.clone())?;
    let owner = archives.view_ref(fixture.install).unwrap();
    let stale = archives.events().recv_timeout(Duration::from_secs(5))?;
    assert!(matches!(archives.back(owner).as_slice(), [Outcome::Close(old)] if *old == owner));
    archives.close_view(id);
    archives.view_with_clearance(&fixture.db, id, roots.clone(), None, None, 1)?;
    let current = archives.view_ref(fixture.install).unwrap();
    assert_ne!(owner, current);
    finish(&mut archives, &fixture)?;
    let revision = archives.page(fixture.install).unwrap().revision;
    assert!(archives.handle(&fixture.db, stale)?.is_empty());
    assert!(archives.current_revision(current, revision));
    assert!(!archives.current_revision(owner, revision));
    assert!(archives.binding_matches(&fixture.db, id, Some(roots), None, 1)?);
    assert!(!archives.binding_matches(&fixture.db, id, Some(roots), None, 0)?);
    assert!(!archives.busy_for_repair(id));
    Ok(())
}

#[test]
fn stale_page_worker_never_replaces_another_install_page() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut archives = fixture.open()?;
    let first = archives.view(&fixture.db, fixture.install, fixture.roots.clone())?;
    let other = Uuid::new_v4();
    archives.view(&fixture.db, other, fixture.roots.clone())?;
    assert!(archives.busy_for_repair(fixture.install));
    assert!(archives.busy_for_repair(other));
    let owner = archives.view_ref(other).unwrap();
    assert!(archives
        .edit(
            &fixture.db,
            owner,
            first.revision,
            "automatic",
            "false".into()
        )?
        .is_empty());
    finish(&mut archives, &fixture)?;
    finish(&mut archives, &fixture)?;
    assert!(!archives.busy_for_repair(fixture.install));
    assert!(!archives.busy_for_repair(other));
    assert_eq!(archives.page(other).unwrap().id, format!("saves:{other}"));
    assert!(policy(&fixture.db, other)?.automatic);
    Ok(())
}

#[test]
fn snapshot_remains_busy_after_closing_the_view_while_inspection_is_idle() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut archives = fixture.open()?;
    archives.view(&fixture.db, fixture.install, fixture.roots.clone())?;
    assert!(!archives.busy());
    finish(&mut archives, &fixture)?;
    edit(&mut archives, &fixture, "snapshot", "")?;
    assert!(archives.busy());
    let owner = archives.view_ref(fixture.install).unwrap();
    assert!(matches!(
        archives.back(owner).as_slice(),
        [Outcome::Close(_)]
    ));
    archives.close_view(fixture.install);
    assert!(archives.busy());
    assert!(archives.busy_for(fixture.install));
    assert!(archives.removal_guard(fixture.install).is_err());
    assert!(!archives.busy_for(Uuid::new_v4()));
    let notices = finish(&mut archives, &fixture)?;
    assert!(notices
        .iter()
        .any(|notice| matches!(notice, Outcome::Notify(_))));
    assert!(!archives.busy());
    assert!(archives.removal_guard(fixture.install).is_ok());
    Ok(())
}

#[test]
fn reusing_an_install_cannot_submit_another_snapshot_before_the_first_receipt() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut archives = fixture.open()?;
    let id = fixture.install;
    archives.view(&fixture.db, id, fixture.roots.clone())?;
    finish(&mut archives, &fixture)?;
    edit(&mut archives, &fixture, "snapshot", "")?;
    let pending = archives.events().recv_timeout(Duration::from_secs(5))?;
    archives.close_view(id);
    archives.view(&fixture.db, id, fixture.roots.clone())?;
    finish(&mut archives, &fixture)?;
    let replacement = archives.view_ref(id).unwrap();
    let page = archives.page(id).unwrap();
    assert!(page.accepts(page.revision, "snapshot", ""));
    assert!(archives.busy_for(id));
    assert!(edit(&mut archives, &fixture, "snapshot", "")?.is_empty());
    let outcomes = archives.handle(&fixture.db, pending)?;
    assert!(outcomes
        .iter()
        .all(|out| !matches!(out, Outcome::Page(..) | Outcome::Close(_))));
    assert!(outcomes
        .iter()
        .any(|out| matches!(out, Outcome::SummaryChanged(i) if *i == id)));
    assert!(archives.current_revision(replacement, page.revision));
    assert!(!archives.busy_for(id));
    edit(&mut archives, &fixture, "snapshot", "")?;
    assert!(archives.busy_for(id));
    finish(&mut archives, &fixture)?;
    Ok(())
}

#[test]
fn removal_checks_exclusive_original_id_and_interrupted_restore() -> Result<()> {
    let fixture = Fixture::new()?;
    let archives = fixture.open()?;
    let store = SaveStore::open(&fixture.store)?;
    let guard = archives.removal_guard(fixture.install)?;
    assert!(store.lock(fixture.install).is_err());
    drop(guard);
    let active = fixture
        .store
        .join(fixture.install.to_string())
        .join("restore-active");
    fs::create_dir(&active)?;
    assert!(archives.removal_guard(fixture.install).is_err());
    assert!(active.is_dir());
    Ok(())
}

#[test]
fn verified_browsing_and_post_exit_backup_reject_a_replacement_directory() -> Result<()> {
    let fixture = Fixture::new()?;
    let origin = wdeck_archive_ui::RootIdentity::capture(&fixture.roots.game)?;
    let guard = wdeck_archive_ui::before_launch_with_origin(
        &fixture.store,
        fixture.install,
        &fixture.roots,
        Some(&origin),
    )?;
    fs::rename(&fixture.roots.game, fixture._temp.path().join("offline"))?;
    fs::create_dir_all(fixture.roots.game.join("save"))?;
    fs::write(
        fixture.roots.game.join("save/unrelated"),
        b"must remain untouched",
    )?;
    assert!(after_exit(&fixture.store, guard, &fixture.roots, Policy::default()).is_err());
    let mut archives = fixture.open()?;
    archives.view_with_origin(
        &fixture.db,
        fixture.install,
        fixture.roots.clone(),
        Some(origin),
    )?;
    finish(&mut archives, &fixture)?;
    let page = archives.page(fixture.install).unwrap();
    assert!(page
        .fields
        .iter()
        .all(|field| !field.key.starts_with("candidate-")));
    assert!(page
        .fields
        .iter()
        .any(|field| field.key == "snapshot" && field.disabled));
    assert_eq!(
        fs::read(fixture.roots.game.join("save/unrelated"))?,
        b"must remain untouched"
    );
    Ok(())
}
