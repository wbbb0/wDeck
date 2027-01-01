use super::*;

fn desktop(id: &str, title: &str) -> DesktopApp {
    DesktopApp {
        id: id.into(),
        title: title.into(),
        icon: String::new(),
        comment: String::new(),
        path: Default::default(),
    }
}

#[test]
fn defaults_and_legacy_choices_survive_rescan_until_explicitly_cleared() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("library.sqlite");
    let db = Connection::open(&path)?;
    db::configure(&db)?;
    let defaults = Preferences::load(&db)?;
    assert_eq!(defaults.frequent, HashSet::from(DEFAULTS.map(String::from)));
    db::set(&db, "pins", &["editor.desktop", DEFAULTS[1]])?;
    let mut prefs = Preferences::load(&db)?;
    assert_eq!(prefs.frequent.len(), 4);
    let tasks = Tasks::default();
    assert!(prefs.project(&[], None, &tasks).is_empty());
    let apps = [
        desktop("editor.desktop", "Editor"),
        desktop(DEFAULTS[1], "Navigator"),
        desktop("different.desktop", "Steam"),
        desktop(DEFAULTS[2], "System"),
    ];
    let rows = prefs.project(&apps, Some("vendor"), &tasks);
    assert_eq!(
        rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        [
            "editor.desktop",
            DEFAULTS[1],
            STEAM_APP_ID,
            DEFAULTS[2],
            "different.desktop"
        ]
    );
    assert_eq!(rows[2].icon, "vendor");
    assert!(!rows[4].frequent);
    for id in DEFAULTS.into_iter().chain(["editor.desktop"]) {
        assert!(prefs.set(&db, id, false)?);
    }
    drop(db);
    let db = Connection::open(path)?;
    db::configure(&db)?;
    let prefs = Preferences::load(&db)?;
    assert!(prefs.frequent.is_empty());
    assert!(prefs
        .project(&apps, Some("icon"), &tasks)
        .iter()
        .all(|r| !r.frequent));
    assert_eq!(
        db::preference::<Vec<String>>(&db, "pins")?.unwrap(),
        ["editor.desktop", DEFAULTS[1]]
    );
    Ok(())
}

#[test]
fn visits_include_non_frequent_and_never_reorder_the_full_list() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db::configure(&db)?;
    let mut prefs = Preferences::load(&db)?;
    let a = "alpha.desktop";
    let b = "beta.desktop";
    let apps = [desktop(a, "Editor"), desktop(b, "editor")];
    let tasks = Tasks::default();
    assert!(prefs.set(&db, a, true)?);
    let steam = prefs.visit(&db, STEAM_APP_ID);
    let first = prefs.visit(&db, b);
    let last = prefs.visit(&db, b);
    assert!(last > first && first > steam);
    let mut prefs = Preferences::load(&db)?;
    assert_eq!(prefs.visits.len(), 2);
    let list = prefs.project(&apps, Some("client"), &tasks);
    assert_eq!(list[0].id, a);
    assert_eq!(list[0].last_access, 0);
    assert_eq!(list[1].last_access, steam);
    assert!(!list[2].frequent);
    assert_eq!(list[2].last_access, last);
    assert!(prefs.set(&db, b, true)?);
    assert!(prefs.project(&[], None, &tasks).is_empty());
    let list = prefs.project(&apps, Some("client"), &tasks);
    assert_eq!(
        list.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        [a, b, STEAM_APP_ID]
    );
    assert_eq!(list[1].last_access, last);
    Ok(())
}

#[test]
fn contention_keeps_preferences_durable_and_coalesces_pending_visits() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("visits.sqlite");
    let db = Connection::open(&path)?;
    db::configure(&db)?;
    let mut prefs = Preferences::load(&db)?;
    let lock = Connection::open(&path)?;
    lock.execute_batch("BEGIN IMMEDIATE")?;
    assert!(!prefs.set(&db, STEAM_APP_ID, false)?);
    assert!(prefs.frequent.contains(STEAM_APP_ID));
    prefs.visit(&db, STEAM_APP_ID);
    let last = prefs.visit(&db, STEAM_APP_ID);
    assert_eq!(prefs.pending.len(), 1);
    for i in 0..WRITE_BATCH {
        prefs.visit(&db, &format!("app-{i}"));
    }
    prefs.finish(&db);
    assert_eq!(prefs.pending.len(), WRITE_BATCH + 1);
    lock.execute_batch("ROLLBACK")?;
    prefs.flush(&db);
    assert_eq!(prefs.pending.len(), 1);
    prefs.finish(&db);
    assert!(prefs.pending.is_empty());
    assert_eq!(Preferences::load(&db)?.visits.len(), WRITE_BATCH + 1);
    assert_eq!(Preferences::load(&db)?.visits[STEAM_APP_ID], last);
    Ok(())
}

#[test]
fn bounded_history_evicts_the_same_oldest_row_in_memory_and_on_disk() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db::configure(&db)?;
    db.execute(
        "WITH RECURSIVE row(n) AS (VALUES (1) UNION ALL SELECT n+1 FROM row WHERE n<?1)
         INSERT INTO application_visits SELECT printf('old-%05d', n), 10 FROM row",
        [HISTORY as i64],
    )?;
    let mut prefs = Preferences::load(&db)?;
    prefs.visit(&db, "old-00001");
    prefs.visit(&db, "new");
    assert_eq!(prefs.visits.len(), HISTORY);
    assert!(!prefs.visits.contains_key("old-00002"));
    assert_eq!(prefs.visits, Preferences::load(&db)?.visits);
    assert_eq!(
        db.query_row("SELECT count(*) FROM application_visits", [], |r| r
            .get::<_, i64>(0))?,
        HISTORY as i64
    );
    Ok(())
}
