use super::*;
use crate::file_requests::PickPage;
use rusqlite::Connection;
use std::{fs, process::Command};
use wdeck_protocol::{BrowseRequest, FileChoice};

fn db() -> Result<Connection> {
    let db = Connection::open_in_memory()?;
    db.execute_batch("CREATE TABLE preferences (name TEXT PRIMARY KEY, value TEXT NOT NULL)")?;
    Ok(db)
}

fn choice(path: &Path) -> Check {
    let parent = if path.is_file() {
        path.parent().unwrap()
    } else {
        path
    };
    let request = BrowseRequest {
        path: parent.into(),
        browser: 1,
        serial: 1,
        ..Default::default()
    };
    let snapshot = wdeck_browse::scan(&request, parent, parent, None, || true).unwrap();
    let page = snapshot.page(&request);
    let choice = if path == parent {
        FileChoice::Current
    } else {
        FileChoice::Row(
            page.entries
                .iter()
                .position(|item| Some(item.path.as_os_str()) == path.file_name())
                .unwrap(),
        )
    };
    PickPage::from_snapshot(&page, &snapshot)
        .unwrap()
        .choice(choice)
        .unwrap()
}

pub(crate) fn patch_fixture(home: &Path) -> Result<(PathBuf, PathBuf)> {
    let steam = home.join(".local/share/Steam");
    let apps = steam.join("steamapps");
    let path = apps.join("common/Example");
    ensure!(home.is_absolute(), "expected an isolated home");
    fs::create_dir_all(home.join(".local/share"))?;
    fs::create_dir(&steam)?;
    if crate::enabled("WD_PATCH_SUBVOLUME") {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            Command::new("btrfs")
                .args(["subvolume", "create"])
                .arg(&apps)
                .status()?
                .success(),
            "could not create test subvolume"
        );
        ensure!(fs::metadata(&steam)?.dev() != fs::metadata(&apps)?.dev());
    }
    fs::create_dir_all(&path)?;
    fs::create_dir(steam.join("appcache"))?;
    fs::write(
        apps.join("libraryfolders.vdf"),
        format!(
            r#""libraryfolders" {{ "0" {{ "path" "{}" "apps" {{ "42" "1" }} }} }}"#,
            steam.display()
        ),
    )?;
    fs::write(
        apps.join("appmanifest_42.acf"),
        r#""AppState" { "appid" "42" "StateFlags" "4" "name" "Example" "installdir" "Example" "buildid" "123" }"#,
    )?;
    // A version 40 appinfo record with inline keys.
    let mut entry = vec![0; 60];
    entry
        .extend_from_slice(b"\0appinfo\0\0common\0\x01name\0Example\0\x01type\0Game\0\x08\x08\x08");
    let mut info = vec![0x28, 0x44, 0x56, 7, 1, 0, 0, 0, 42, 0, 0, 0];
    info.extend_from_slice(&(entry.len() as u32).to_le_bytes());
    info.extend(entry);
    fs::write(steam.join("appcache/appinfo.vdf"), info)?;
    fs::write(path.join("old"), b"old")?;
    let patch = home.join("patch");
    fs::create_dir(&patch)?;
    fs::create_dir(patch.join("Data"))?;
    fs::write(patch.join("Data/new"), b"new")?;
    fs::write(patch.join("old"), b"replacement")?;
    Ok((path, patch))
}

fn fixture(home: &Path) -> Result<(Game, Scope, PathBuf)> {
    let (path, patch) = super::patch_fixture(home)?;
    let steam = home.join(".local/share/Steam");
    let data = home.join("private");
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().mode(0o700).create(&data)?;
    let scope = Scope {
        saves: data.join("saves"),
        source: vec![steam, path.clone()],
        common: vec![data.clone()],
        data,
    };
    let game = Game {
        install: crate::db::steam_id("42").unwrap(),
        app: "42".into(),
        path,
        steam: wdeck_launcher::steam_root_state().ready().unwrap().clone(),
        client: None,
    };
    Ok((game, scope, patch))
}

impl Jobs {
    fn receive(&mut self, db: &Connection, id: Uuid) -> Result<Event> {
        let Reply::Complete(ticket, event) = self.rx.recv_timeout(Duration::from_secs(10))? else {
            panic!("unexpected write")
        };
        assert_eq!(ticket, id);
        Ok(self.settle(db, id, event).unwrap())
    }

    fn result(&mut self, db: &Connection, id: Uuid) -> Result<Outcome> {
        let Event::Finished(ticket, outcome) = self.receive(db, id)? else {
            panic!()
        };
        assert_eq!(ticket, id);
        assert!(!self.busy());
        Ok(outcome)
    }

    fn preview(&mut self, db: &Connection, plan: &Plan, scope: &Scope) -> Result<Arc<Preview>> {
        let id = self.send(Work::Preview(plan.clone()), scope.clone())?;
        let Event::Previewed(ticket, preview) = self.receive(db, id)? else {
            panic!()
        };
        assert_eq!(ticket, id);
        preview
    }

    fn ready(
        &mut self,
        db: &Connection,
        plan: &Plan,
        scope: &Scope,
    ) -> Result<(Uuid, StageIdentity, Sender<bool>)> {
        let approved = self.preview(db, plan, scope)?;
        assert_eq!(
            (approved.directories, approved.added, approved.replaced),
            (1, 1, 1)
        );
        let id = self.send(Work::Install(plan.clone(), approved), scope.clone())?;
        assert!(self.busy());
        assert!(self.conflicts("42", Path::new("/elsewhere")));
        assert!(self.conflicts("7", &plan.target.path().join("Data")));
        assert!(self
            .send(Work::Preview(plan.clone()), scope.clone())
            .is_err());
        match self.rx.recv_timeout(Duration::from_secs(10))? {
            Reply::Ready(ticket, stage, permit) => {
                assert_eq!(id, ticket);
                assert!(stage.path.exists());
                assert!(!plan.target.path().join("Data").exists());
                Ok((id, stage, permit))
            }
            Reply::Complete(_, Event::Finished(_, outcome)) => {
                outcome.result?;
                panic!()
            }
            _ => panic!(),
        }
    }
}

#[test]
fn guarded_publication() -> Result<()> {
    if let Some(directory) = std::env::var_os("WDECK_PATCH_FIXTURE") {
        let home = PathBuf::from(directory);
        assert_eq!(Some(home.as_os_str()), std::env::var_os("HOME").as_deref());
        return isolated_worker(&home);
    }
    // Discovery takes HOME from the process. Never change it for sibling tests.
    let temp = tempfile::tempdir()?;
    let status = crate::test_process::with_private_proc(std::env::current_exe()?)
        .args([
            "--exact",
            "patch_jobs::tests::guarded_publication",
            "--nocapture",
        ])
        .env("HOME", temp.path())
        .env_remove("WDECK_PLATFORM")
        .env_remove("XDG_DATA_HOME")
        .env("WDECK_PATCH_FIXTURE", temp.path())
        .status()?;
    assert!(status.success() && temp.path().join("verified").is_file());
    Ok(())
}

fn isolated_worker(home: &Path) -> Result<()> {
    ensure!(
        home.read_dir()?.next().is_none(),
        "expected an empty test HOME"
    );
    let (game, scope, patch) = fixture(home)?;
    let archive = crate::enabled("WD_PATCH_ZIP");
    let source_path = if archive {
        let path = home.join("patch.zip");
        ensure!(
            Command::new("python3")
                .args(["-I", "-B", "-m", "zipfile", "-c"])
                .arg(&path)
                .args(["Data", "old"])
                .current_dir(&patch)
                .status()?
                .success(),
            "could not create test archive"
        );
        path
    } else {
        patch.clone()
    };
    let db = db()?;
    let mut jobs = Jobs::open(&db)?;
    let mut denied = scope.clone();
    denied.common.push(game.path.join("another-install"));
    let id = jobs.send(Work::Check(game.clone()), denied)?;
    assert!(matches!(jobs.receive(&db, id)?, Event::Checked(_, Err(_))));
    let id = jobs.send(Work::Check(game.clone()), scope.clone())?;
    let Event::Checked(ticket, target) = jobs.receive(&db, id)? else {
        panic!()
    };
    assert_eq!(id, ticket);
    let target = target?;
    let id = jobs.send(Work::Scan(choice(&game.path), None), scope.clone())?;
    assert!(matches!(jobs.receive(&db, id)?, Event::Scanned(_, Err(_))));
    let id = jobs.send(Work::Scan(choice(&source_path), None), scope.clone())?;
    let Event::Scanned(ticket, source) = jobs.receive(&db, id)? else {
        panic!()
    };
    assert_eq!(ticket, id);
    let source = source?;
    assert_eq!(source.path(), source_path);
    assert_eq!(source.input_bytes() > 0, archive);
    let ids = source
        .index()
        .children(None)?
        .iter()
        .map(|m| m.id)
        .collect();
    let plan = Plan {
        target,
        source,
        ids,
        parent: None,
        subdirectory: None,
    };

    let approved = jobs.preview(&db, &plan, &scope)?;
    let mut changed = plan.clone();
    changed.ids.pop();
    for proposal in [changed, plan.clone()] {
        let id = jobs.send(Work::Install(proposal, approved.clone()), scope.clone())?;
        assert!(jobs.result(&db, id)?.result.is_err());
    }

    let (id, stage, permit) = jobs.ready(&db, &plan, &scope)?;
    db.execute_batch("BEGIN")?;
    assert!(!jobs.authorize(&db, id, stage.clone()));
    db.execute_batch("ROLLBACK")?;
    permit.send(false).unwrap();
    assert!(jobs.result(&db, id)?.result.is_err());
    assert!(!stage.path.exists());

    let (id, stage, permit) = jobs.ready(&db, &plan, &scope)?;
    jobs.cancel(id);
    assert!(!jobs.authorize(&db, id, stage));
    permit.send(false).unwrap();
    let stopped = jobs.result(&db, id)?;
    assert_eq!(stopped.done, Some(Counts::default()));
    assert!(stopped.result.is_err());

    let (id, stage, permit) = jobs.ready(&db, &plan, &scope)?;
    assert!(jobs.authorize(&db, id, stage.clone()));
    assert_eq!(jobs.reviews().count(), 0);
    let mut recovered = Jobs::open(&db)?;
    assert!(!recovered.has_work() && !recovered.busy());
    assert_eq!(recovered.review(game.install), Some(id));
    assert_eq!(
        recovered.reviews().collect::<Vec<_>>(),
        [(id, "42", game.path.as_path())]
    );
    assert_eq!(recovered.journal.recovered(), Some((id, game.install)));
    assert_eq!(recovered.journal.recovered(), None);
    assert!(recovered.journal.admit(&plan.target).is_err() && stage.path.is_dir());
    drop(recovered);
    permit.send(true).unwrap();
    let outcome = jobs.result(&db, id)?;
    outcome.result?;
    assert_eq!(outcome.install, game.install);
    assert_eq!(
        outcome.done,
        Some(Counts {
            directories: 1,
            added: 1,
            replaced: 1
        })
    );
    assert!(!outcome.review && !stage.path.exists());
    assert!(journal::Journal::load(&db)?.recovered().is_none());
    assert_eq!(fs::read(game.path.join("Data/new"))?, b"new");
    assert_eq!(fs::read(game.path.join("old"))?, b"replacement");
    assert_eq!(fs::read(patch.join("old"))?, b"replacement");
    // The actor has persisted the receipt, but the game starts before
    // the worker consumes the grant. A late Ready+running manifest wins.
    let approved = jobs.preview(&db, &plan, &scope)?;
    let id = jobs.send(Work::Install(plan.clone(), approved), scope.clone())?;
    let Reply::Ready(ticket, stage, permit) = jobs.rx.recv_timeout(Duration::from_secs(10))? else {
        panic!()
    };
    assert_eq!(id, ticket);
    assert!(jobs.authorize(&db, id, stage));
    let manifest = game.steam.path().join("steamapps/appmanifest_42.acf");
    let original = fs::read_to_string(&manifest)?;
    fs::write(&manifest, original.replace(r#""4""#, r#""8196""#))?;
    permit.send(true).unwrap();
    let stopped = jobs.result(&db, id)?;
    assert_eq!(stopped.done, Some(Counts::default()));
    assert!(stopped.result.is_err() && !stopped.review);
    fs::write(manifest, original)?;
    let id = jobs.send(Work::Check(game.clone()), scope.clone())?;
    let Event::Checked(_, target) = jobs.receive(&db, id)? else {
        panic!()
    };
    let plan = Plan {
        target: target?,
        ..plan
    };
    fs::write(
        if archive {
            source_path
        } else {
            patch.join("old")
        },
        b"changed",
    )?;
    assert!(jobs.preview(&db, &plan, &scope).is_err());
    fs::write(home.join("verified"), [])?;
    Ok(())
}

#[test]
#[ignore = "explicit read-only access to the user's local Steam catalogue"]
fn read_only_steam_targets() -> Result<()> {
    use wdeck_launcher::{
        discover_steam, steam_root_state, verify_switch_steam, SteamInstallState,
    };
    ensure!(
        crate::enabled("WD_INSPECT_STEAM"),
        "read-only check not requested"
    );
    let state = steam_root_state();
    let steam = state.ready().context("Steam root unavailable")?;
    let catalogue = discover_steam(steam.path())?;
    let client = verify_switch_steam(None, &[], &[]);
    eprintln!("client without lease: {client:?}");
    let mut checked = 0;
    let mut total = 0;
    let cancel = Cancellation::default();
    for game in &catalogue.games {
        for install in &game.installations {
            if install.state != SteamInstallState::Ready {
                continue;
            }
            total += 1;
            let result = SteamPatchTarget::capture(steam.path(), &game.app_id, &install.path)
                .map_err(anyhow::Error::from)
                .and_then(|target| worker::current_origin(steam, &target, &cancel));
            match result {
                Ok(_) => checked += 1,
                Err(e) => eprintln!("target {total}: {e}"),
            }
        }
    }
    eprintln!("checked {checked}/{total} ready Steam targets");
    ensure!(total > 0 && checked == total);
    Ok(())
}

#[test]
fn outstanding_requests_are_bounded_and_cancelled_replies_do_not_escape() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path();
    let scope = Scope {
        data: path.into(),
        saves: path.into(),
        source: vec![path.into()],
        common: vec![],
    };
    let db = db()?;
    let mut jobs = Jobs::open(&db)?;
    let mut tickets = vec![];
    for _ in 0..CAPACITY {
        let id = jobs.send(Work::Scan(choice(path), None), scope.clone())?;
        jobs.cancel(id);
        tickets.push(id);
    }
    assert!(jobs.send(Work::Scan(choice(path), None), scope).is_err());
    for id in tickets {
        assert!(matches!(jobs.receive(&db,id)?,Event::Scanned(ticket,Err(_)) if ticket == id));
    }
    assert!(!jobs.has_work());
    Ok(())
}
