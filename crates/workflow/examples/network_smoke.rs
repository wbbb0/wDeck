//! Disposable loopback-only integration check. No user database or saved credentials.
use anyhow::{ensure, Context, Result};
use rusqlite::{Connection, Transaction};
use std::{
    fs,
    path::Path,
    time::{Duration, Instant},
};
use wdeck_protocol::*;
use wdeck_remote::Pool;
use wdeck_workflow::{Installation, Outcome, Workflow};

fn register(tx: &Transaction<'_>, game: &Installation, _: Option<&Installation>) -> Result<()> {
    ensure!(
        game.root.join(game.relative_entry()?).is_file(),
        "missing published file"
    );
    tx.execute(
        "INSERT INTO result VALUES(?1)",
        [game.root.to_string_lossy()],
    )?;
    Ok(())
}
fn run(
    db: &Connection,
    w: &mut Workflow,
    key: &str,
    field: &str,
    value: &str,
) -> Result<Vec<Outcome>> {
    let page = w.page(key).context("missing page")?;
    ensure!(
        page.accepts(page.revision, field, value),
        "field {field} unavailable: {} {}",
        page.primary,
        page.error
    );
    w.field(db, key, page.revision, field, value.into(), register)
}
fn drain(db: &Connection, w: &mut Workflow) -> Result<()> {
    while w.busy() {
        let e = w.events().recv_timeout(Duration::from_secs(15))?;
        w.handle(db, e, register)?;
    }
    Ok(())
}
fn main() -> Result<()> {
    if std::env::args().nth(1).as_deref() == Some("--network-reader") {
        let _ = wdeck_remote::reader_main();
        return Ok(());
    }
    let temp = tempfile::tempdir_in(std::env::current_dir()?)?;
    let db = Connection::open(temp.path().join("test.db"))?;
    db.execute_batch("CREATE TABLE result(path TEXT)")?;
    let library = temp.path().join("games");
    fs::create_dir(&library)?;
    let mut w = Workflow::open(&db, library.clone(), temp.path().join("art"))?;
    let pool = Pool::default();
    let mut items = Vec::new();
    let mut ep = Endpoint {
        host: "127.0.0.1".into(),
        port: std::env::var("WD_SMB_PORT")?.parse()?,
        protocol: NetworkProtocol::Smb {
            share: "fixture".into(),
            domain: String::new(),
        },
        user: "armada".into(),
        remember_session: true,
        ..Default::default()
    };
    let password = std::io::stdin().lines().next().context("no secret")??;
    if std::env::var_os("WD_CREATE_ONLY").is_some() {
        return creation_smoke(ep, &password);
    }
    let resume_share = std::env::var_os("WD_RESUME_SHARE");
    if resume_share.is_some() {
        ep.user.clear();
    }
    let started = Instant::now();
    let mut info = wdeck_remote::save(
        &mut items,
        ConnectionInfo {
            endpoint: ep.clone(),
            ..Default::default()
        },
    )?;
    if let Some(share) = resume_share {
        w.set_connections(pool.clone(), items.clone());
        if let Some(fixture) = std::env::var_os("WD_TEST_RAR_NETWORK") {
            return recovery_smoke(&db, &mut w, &info, &library, Path::new(&fixture));
        }
        return resume_smoke(&db, &mut w, &library, &pool, &info, Path::new(&share));
    }
    if let Ok(stage) = std::env::var("WD_VAULT_PHASE") {
        info.key = "a73df0b8-92b2-406b-9df2-476aa1b8cf68".into();
        return vault_smoke(&stage, info, &password);
    }
    let bad = Pool::probe(ep.clone(), Some("fixture-wrong".into()), &|| false);
    ensure!(
        matches!(bad, Err(NetworkError::Denied)),
        "wrong password: {bad:?}"
    );
    let list = Pool::probe(ep.clone(), Some(password.clone()), &|| false)?;
    ensure!(
        list.items.iter().any(|i| i.name == "目录 #1%"),
        "listing {list:?}"
    );
    println!("probe {:?} {} entries", started.elapsed(), list.items.len());
    let mut server = ep.clone();
    let NetworkProtocol::Smb { share, .. } = &mut server.protocol else {
        anyhow::bail!("SMB fixture protocol changed")
    };
    share.clear();
    let names = Pool::probe(server, Some(password.clone()), &|| false)?;
    ensure!(
        names.items.iter().any(|i| i.name == "fixture"),
        "share names {names:?}"
    );
    let first = pool.access(&info);
    let second = pool.access(&info);
    let now = Instant::now();
    // The session uses a fresh thread for each directory request. A cached
    // process must survive the thread which performed its first query.
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                first.use_reader(Some(password.clone()), &|| false, |reader| reader.list(&[]))
            })
            .join()
            .unwrap()
    })?;
    println!("first {:?}", now.elapsed());
    std::thread::sleep(Duration::from_millis(150));
    let now = Instant::now();
    second.use_reader(None, &|| false, |reader| reader.list(&[]))?;
    println!("shared {:?}", now.elapsed());
    second.use_reader(None, &|| false, |reader| reader.list(&["目录 #1%".into()]))?;
    let now = Instant::now();
    let mut bytes = 0;
    first.transfer(None, &|| false, |reader| {
        reader.stream(
            &["目录 #1%".into(), "nested".into(), "data.bin".into()],
            |data| {
                bytes += data.len();
                Ok(())
            },
        )
    })?;
    ensure!(bytes == 32 * 1024 * 1024);
    println!("32 MiB to sink {:?}", now.elapsed());
    drop((first, second));
    if let Ok(port) = std::env::var("WD_STALL_PORT") {
        let mut stalled = ep.clone();
        stalled.port = port.parse()?;
        for cancel in [true, false] {
            let now = Instant::now();
            let result = Pool::probe(stalled.clone(), Some(password.clone()), &|| {
                cancel && now.elapsed() > Duration::from_millis(150)
            });
            println!("stalled {result:?} {:?}", now.elapsed());
            ensure!(
                result.is_err()
                    && now.elapsed() < Duration::from_millis(if cancel { 800 } else { 6600 })
            );
        }
    }
    ep.user.clear();
    let mut guest = ep.clone();
    let NetworkProtocol::Smb { share, .. } = &mut guest.protocol else {
        anyhow::bail!("SMB fixture protocol changed")
    };
    *share = "public".into();
    Pool::probe(guest, None, &|| false)?;
    for (name, dir, abort) in [
        ("目录 #1%", true, true),
        ("目录 #1%", true, false),
        ("wdeck-synthetic.part2.rar", false, false),
        ("single.exe", false, false),
    ] {
        let started = Instant::now();
        w.set_connections(pool.clone(), items.clone());
        pool.access(&info)
            .use_reader(Some(password.clone()), &|| false, |r| r.list(&[]))?;
        let mut path = info.root();
        path.parts.push(name.into());
        let created = w.network_source(
            &db,
            None,
            RemoteSource {
                location: path,
                directory: dir,
            },
            None,
        )?;
        let [Outcome::Show(draft)] = created.as_slice() else {
            anyhow::bail!("expected source draft")
        };
        ensure!(!w
            .page(draft)
            .unwrap()
            .accepts(w.page(draft).unwrap().revision, "mode", "0"));
        if name == "single.exe" {
            pool.disconnect(&info.key);
        }
        let out = run(&db, &mut w, draft, "start", "")?;
        let [Outcome::Show(key)] = out.as_slice() else {
            anyhow::bail!("no task")
        };
        if abort {
            for _ in 0..2 {
                let ev = w.events().recv_timeout(Duration::from_secs(8))?;
                w.handle(&db, ev, register)?;
            }
            let page = w.page(key).unwrap();
            ensure!(
                page.tabs && !page.accepts(page.revision, "art-next", ""),
                "expected editable transfer: {} {} {}",
                page.id,
                page.note,
                page.error
            );
            run(&db, &mut w, key, "step-3", "")?;
            run(&db, &mut w, key, "destination", "cancelled-draft")?;
            w.cancel(&db, key)?;
            drain(&db, &mut w)?;
            ensure!(fs::read_dir(library.join(".wdeck-staging"))?
                .next()
                .is_none());
            println!("cancelled, clean");
            continue;
        }
        if dir {
            loop {
                let ev = w.events().recv_timeout(Duration::from_secs(8))?;
                w.handle(&db, ev, register)?;
                let page = w.page(key).unwrap();
                ensure!(
                    w.busy() && !page.accepts(page.revision, "art-next", ""),
                    "expected early executable: {} {} {}",
                    page.id,
                    page.note,
                    page.error
                );
                if page.field("inspect-pe").is_some() {
                    println!("SMB executable available before transfer completion");
                    break;
                }
            }
        }
        drain(&db, &mut w)?;
        if name == "single.exe" {
            for connection_pass in ["wrong-fixture", &password] {
                run(&db, &mut w, key, "network-password", connection_pass)?;
                drain(&db, &mut w)?;
            }
        }
        println!(
            "received {name} {:?} {}",
            started.elapsed(),
            w.page(key).unwrap().error
        );
        // Sever access before password entry, local verification and publish.
        pool.disconnect(&info.key);
        w.set_connections(pool.clone(), Vec::new());
        if name.ends_with(".rar") {
            for pass in ["wrong-fixture", "synthetic-wdeck-fixture"] {
                run(&db, &mut w, key, "password", pass)?;
                drain(&db, &mut w)?;
            }
        }
        if w.page(key).unwrap().primary == "choose-entry" {
            run(&db, &mut w, key, "choose-entry", "")?;
        }
        if w.page(key).unwrap().primary == "entry-next" {
            run(&db, &mut w, key, "entry", "1")?;
            run(&db, &mut w, key, "entry-next", "")?;
        }
        for field in ["art-next", "confirm"] {
            run(&db, &mut w, key, field, "")?;
        }
        drain(&db, &mut w)?;
        let dest: String = db.query_row(
            "SELECT path FROM result ORDER BY rowid DESC LIMIT 1",
            [],
            |row| row.get(0),
        )?;
        ensure!(Path::new(&dest).starts_with(&library) && !dest.contains(".wdeck-staging"));
        if dir {
            ensure!(Path::new(&dest).join("nested/data.bin").metadata()?.len() == 32 * 1024 * 1024);
        }
        if let Some(page) = w.page(key) {
            ensure!(page.field("review-trash").is_none());
            w.cancel(&db, key)?;
        }
        println!("published {name} {:?}", started.elapsed());
    }
    ensure!(db.query_row("SELECT COUNT(*) FROM result", [], |r| r.get::<_, i64>(0))? == 3);
    ensure!(fs::read_dir(library.join(".wdeck-staging"))?
        .next()
        .is_none());
    if std::env::var_os("WD_IDLE").is_some() {
        let mut guest = info;
        guest.key.clear();
        guest.endpoint.user.clear();
        let NetworkProtocol::Smb { share, .. } = &mut guest.endpoint.protocol else {
            anyhow::bail!("SMB fixture protocol changed")
        };
        *share = "public".into();
        let guest = wdeck_remote::save(&mut items, guest)?;
        pool.access(&guest)
            .use_reader(None, &|| false, |r| r.list(&[]))?;
        std::thread::sleep(Duration::from_secs(61));
        pool.expire();
        ensure!(!pool.summary(guest).connected);
        println!("idle release ok");
    }
    Ok(())
}

/// Loopback-only smoke entry. The launcher supplies its freshly generated
/// read-only share path so the test can compare the disk and network results.
fn recovery_smoke(
    db: &Connection,
    workflow: &mut Workflow,
    info: &ConnectionInfo,
    library: &Path,
    fixture: &Path,
) -> Result<()> {
    let mut location = info.root();
    location.parts.push("network.part2.rar".into());
    let created = workflow.network_source(
        db,
        None,
        RemoteSource {
            location,
            directory: false,
        },
        None,
    )?;
    let [Outcome::Show(draft)] = created.as_slice() else {
        anyhow::bail!("expected source draft")
    };
    let result = run(db, workflow, draft, "start", "")?;
    let [Outcome::Show(key)] = result.as_slice() else {
        anyhow::bail!("no recovery task")
    };
    drain(db, workflow)?;
    let (_, id) = key.split_once(':').context("expected job")?;
    let stage = library.join(".wdeck-staging").join(id);
    let page = workflow.page(key).context("lost page")?;
    ensure!(
        page.error.is_empty(),
        "recovery failed {} {}",
        page.primary,
        page.error
    );
    ensure!(stage.join("archive.proof").is_file());
    ensure!(stage.join("received/archive.part2.rar").is_file());
    ensure!(!stage.join("received/archive.part1.rar").exists());
    ensure!(!stage.join("received/archive.part1.rev").exists());
    ensure!(!stage.join("rar-repair").exists());
    ensure!(fs::read(stage.join("payload/fixture.bin"))? == fs::read(fixture.join("fixture.bin"))?);
    if workflow.page(key).unwrap().primary == "choose-entry" {
        run(db, workflow, key, "choose-entry", "")?;
    }
    if workflow.page(key).unwrap().primary == "entry-next" {
        run(db, workflow, key, "entry", "1")?;
        run(db, workflow, key, "entry-next", "")?;
    }
    for field in ["art-next", "confirm"] {
        run(db, workflow, key, field, "")?;
    }
    drain(db, workflow)?;
    let dest: String = db.query_row("SELECT path FROM result", [], |row| row.get(0))?;
    ensure!(
        fs::read(Path::new(&dest).join("fixture.bin"))? == fs::read(fixture.join("fixture.bin"))?
    );
    ensure!(workflow
        .page(key)
        .is_none_or(|p| p.field("review-trash").is_none()));
    println!("SMB: recovered the missing first volume, rechecked and published; sealed download unchanged");
    Ok(())
}

fn resume_smoke(
    db: &Connection,
    workflow: &mut Workflow,
    library: &Path,
    pool: &Pool,
    info: &ConnectionInfo,
    share: &Path,
) -> Result<()> {
    use sha2::{Digest, Sha256};
    use std::io::{Read, Seek, SeekFrom, Write};

    fn digest(path: &Path) -> Result<[u8; 32]> {
        let mut input = fs::File::open(path)?;
        let mut bytes = vec![0; 256 * 1024];
        let mut hash = Sha256::new();
        loop {
            let read = input.read(&mut bytes)?;
            if read == 0 {
                return Ok(hash.finalize().into());
            }
            hash.update(&bytes[..read]);
        }
    }

    let client = pool.access(info);
    let large = vec!["probe.bin".into()];
    let tiny = vec!["recovery".into(), "game.exe".into()];
    let mut delivered = false;
    let mismatch: Result<()> = client.transfer(None, &|| false, |reader| {
        reader.read_fresh(
            &tiny,
            1024,
            |_| false,
            |_| {
                delivered = true;
                Ok(())
            },
        )?;
        Ok(())
    });
    ensure!(mismatch.is_err() && !delivered);
    client.transfer(None, &|| false, |reader| {
        let mut received = Vec::new();
        ensure!(reader.read_fresh(
            &tiny,
            1024,
            |opened| opened.size == Some(19),
            |data| {
                received.extend_from_slice(data);
                Ok(())
            }
        )?);
        ensure!(received == b"MZsynthetic fixture");
        let stamp = reader.stat(&large)?;
        let offset = 5 * 1024 * 1024 * 1024;
        let mut suffix = Vec::new();
        let probes = vec![(0, b"head".to_vec())];
        ensure!(!reader.read(
            &large,
            Some(stamp.clone()),
            offset,
            &[(0, b"bad!".to_vec())],
            i64::MAX as u64,
            |_| { anyhow::bail!("unexpected body after negative probe") }
        )?);
        ensure!(reader.read(
            &large,
            Some(stamp),
            offset,
            &probes,
            i64::MAX as u64,
            |data| {
                suffix.extend_from_slice(data);
                Ok(())
            }
        )?);
        ensure!(suffix == b">>");
        Ok(())
    })?;
    println!("5 GiB offset and rejected probe passed on the same SMB pipe");

    for sample in [false, true] {
        pool.access(info)
            .use_reader(None, &|| false, |reader| reader.list(&[]))?;
        let mut location = info.root();
        location.parts.push("recovery".into());
        let created = workflow.network_source(
            db,
            None,
            RemoteSource {
                location,
                directory: true,
            },
            None,
        )?;
        let [Outcome::Show(draft)] = created.as_slice() else {
            anyhow::bail!("expected source draft")
        };
        let actions = run(db, workflow, draft, "start", "")?;
        let [Outcome::Show(key)] = actions.as_slice() else {
            anyhow::bail!("expected standalone import task");
        };
        let (_, id) = key.split_once(':').context("missing task identifier")?;
        let local = library.join(".wdeck-staging").join(id).join("payload");
        let partial = local.join("part4.bin");
        let deadline = Instant::now() + Duration::from_secs(12);
        while partial.metadata().map_or(0, |meta| meta.len()) < 32 * 1024 * 1024 {
            ensure!(
                workflow.busy() && Instant::now() < deadline,
                "did not reach the first checkpoint"
            );
            if let Ok(event) = workflow.events().recv_timeout(Duration::from_millis(2)) {
                workflow.handle(db, event, register)?;
            }
        }
        pool.disconnect(&info.key);
        drain(db, workflow)?;
        let failed = workflow.page(key).context("missing retry page")?;
        ensure!(!failed.error.is_empty() || failed.field("failure-phase").is_some());
        ensure!(
            !local.parent().unwrap().join("received.complete").exists(),
            "test must interrupt before seal"
        );
        // Use the existing connection management lane before returning to the
        // task. The failed worker's authenticated generation stays revoked.
        pool.access(info)
            .use_reader(None, &|| false, |reader| reader.list(&[]))?;

        let stale_confirm = run(db, workflow, key, "sample-retry", "")?;
        ensure!(stale_confirm.is_empty());
        let prompt = workflow.page(key).unwrap();
        ensure!(prompt.field("sample-confirm").is_some() && prompt.note.contains("混在一起"));
        workflow.back(db, key)?;
        ensure!(workflow
            .field(
                db,
                key,
                prompt.revision,
                "sample-confirm",
                String::new(),
                register
            )?
            .is_empty());
        ensure!(!workflow.busy(), "a dismissed preview authorized a retry");

        let mut edited = None;
        if !sample {
            // This edit is inside a completed file but outside the sample
            // windows. Samba 4.19 maps change to mtime. Only a full read on the
            // default route should detect it, and its final bytes must match.
            let file = share.join("recovery/part1.bin");
            let mut output = fs::OpenOptions::new().write(true).open(file)?;
            let modified = output.metadata()?.modified()?;
            output.seek(SeekFrom::Start(128 * 1024))?;
            output.write_all(b"fresh")?;
            output.sync_all()?;
            output.set_times(fs::FileTimes::new().set_modified(modified))?;
            edited = Some(128 * 1024);
            run(db, workflow, key, "retry", "")?;
        } else {
            run(db, workflow, key, "sample-retry", "")?;
            run(db, workflow, key, "sample-confirm", "")?;
        }
        let mut reported_retention = false;
        while workflow.busy() {
            let event = workflow.events().recv_timeout(Duration::from_secs(15))?;
            workflow.handle(db, event, register)?;
            let page = workflow.page(key).context("retry page disappeared")?;
            reported_retention |= matches!(
                page.import.and_then(|h| h.download),
                Some(ImportDownload::Active { retained: 1.., .. })
            );
        }
        ensure!(
            local.parent().unwrap().join("received.complete").exists(),
            "retry never sealed"
        );
        if let Some(at) = edited {
            ensure!(
                !reported_retention,
                "ordinary SMB retry reported unverified reuse"
            );
            let mut file = fs::File::open(local.join("part1.bin"))?;
            file.seek(SeekFrom::Start(at))?;
            let mut bytes = [0; 5];
            file.read_exact(&mut bytes)?;
            ensure!(bytes == *b"fresh");
        } else {
            ensure!(reported_retention, "sampled retry did not report retention");
        }
        let full = fs::read(local.join("part1.bin"))?;
        ensure!(full == fs::read(share.join("recovery/part1.bin"))?);
        ensure!(digest(&local.join("part4.bin"))? == digest(&share.join("recovery/part4.bin"))?);
        workflow.cancel(db, key)?;
        drain(db, workflow)?;
        ensure!(!local.exists(), "cancel left task data behind");
        println!(
            "fixture retry sample={sample} retained={reported_retention}; local cleanup passed"
        );
    }
    Ok(())
}

/// Each phase runs in a fresh process against the fixture's throwaway passdb.
fn creation_smoke(ep: Endpoint, secret: &str) -> Result<()> {
    let directory = std::env::var_os("WD_VAULT_DIR").context("missing test vault")?;
    let root = Path::new(&directory);
    let mut server = ep.clone();
    let NetworkProtocol::Smb { share, .. } = &mut server.protocol else {
        anyhow::bail!("SMB fixture protocol changed")
    };
    share.clear();
    let mut guest = server.clone();
    guest.user.clear();
    ensure!(!Pool::probe(guest, None, &|| false)
        .is_ok_and(|names| names.items.iter().any(|i| i.name == "fixture")));
    let list = Pool::probe(server.clone(), Some(secret.to_owned()), &|| false)?;
    ensure!(list.items.iter().any(|i| i.name == "fixture"));
    let pool = Pool::with_vault(root.to_owned());
    let mut draft = ConnectionInfo {
        endpoint: server,
        save_password: true,
        ..Default::default()
    };
    ensure!(matches!(
        pool.prepare_new(draft.clone(), "invalid-fixture".into(), &|| false),
        Err(NetworkError::Denied)
    ));
    ensure!(matches!(
        pool.prepare_new(draft.clone(), secret.into(), &|| true),
        Err(NetworkError::Cancelled)
    ));
    drop(pool.prepare_new(draft.clone(), secret.into(), &|| false)?);
    ensure!(fs::read_dir(root)?.next().is_none());
    for remember in [false, true] {
        draft.save_password = remember;
        let prepared = pool.prepare_new(draft.clone(), secret.into(), &|| false)?;
        let info = prepared.info().clone();
        pool.publish_new(prepared)?;
        ensure!(pool.summary(info.clone()).saved == remember);
        let browse = |p: &Pool| p.access(&info).use_reader(None, &|| false, |r| r.list(&[]));
        let shares = browse(&pool)?;
        for name in ["fixture", "archive"] {
            ensure!(shares.items.iter().any(|i| i.directory && i.name == name));
            let files = pool
                .access(&info)
                .use_reader(None, &|| false, |r| r.list(&[name.into()]))?;
            ensure!(files.items.iter().any(|i| i.name == "single.exe"));
        }
        let cold = Pool::with_vault(root.to_owned());
        if remember {
            ensure!(browse(&cold)?.items.iter().any(|i| i.name == "archive"));
            let mut bytes = Vec::new();
            cold.access(&info).transfer(None, &|| false, |r| {
                let path = ["archive".into(), "single.exe".into()];
                r.selected_parent(&path, false)?;
                r.stream(&path, |data| {
                    bytes.extend_from_slice(data);
                    Ok(())
                })
            })?;
            ensure!(bytes == b"archive only");
        } else {
            ensure!(matches!(browse(&cold), Err(NetworkError::Password)));
        }
        pool.remove(&info)?;
        ensure!(fs::read_dir(root)?.next().is_none());
    }
    println!(
        "Restricted SMB shares, retry, cancel, session and cold transfer from second share passed"
    );
    Ok(())
}

fn vault_smoke(phase: &str, info: ConnectionInfo, secret: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let directory = std::env::var_os("WD_VAULT_DIR").context("missing test vault")?;
    let root = Path::new(&directory);
    let pool = Pool::with_vault(root.to_owned());
    let client = pool.access(&info);
    let browse = || client.use_reader(None, &|| false, |r| r.list(&[]));
    let download = || client.transfer(None, &|| false, |r| r.list(&[]));
    let state = || pool.summary(info.clone());
    let record = || -> Result<Vec<u8>> {
        let files = fs::read_dir(root)?.collect::<std::io::Result<Vec<_>>>()?;
        ensure!(files.len() == 1);
        let path = files[0].path();
        ensure!(fs::metadata(&path)?.permissions().mode() & 0o077 == 0);
        let bytes = fs::read(path)?;
        ensure!(!bytes.windows(secret.len()).any(|v| v == secret.as_bytes()));
        Ok(bytes)
    };
    match phase {
        "save" => {
            ensure!(matches!(browse(), Err(NetworkError::Password)));
            client.authenticate(secret.to_owned(), false, &|| false)?;
            ensure!(state().remembered && !state().saved);
            download()?;
            client.authenticate(secret.to_owned(), true, &|| false)?;
            ensure!(state().saved && !state().blocked);
            let before = record()?;
            ensure!(matches!(
                client.authenticate("wrong-fixture".into(), true, &|| false),
                Err(NetworkError::Denied)
            ));
            ensure!(matches!(
                client.authenticate(secret.to_owned(), true, &|| true),
                Err(NetworkError::Cancelled)
            ));
            ensure!(matches!(
                client.authenticate_list(secret.to_owned(), true, &["missing".into()], &|| false),
                Err(NetworkError::Missing)
            ));
            ensure!(before == record()?);
            browse()?;
        }
        "cold" => {
            ensure!(state().saved && !state().remembered);
            std::thread::scope(|scope| -> Result<()> {
                let transfer = scope.spawn(download);
                browse()?;
                transfer.join().unwrap()?;
                Ok(())
            })?;
            ensure!(!state().blocked);
        }
        "stale" => {
            ensure!(state().saved && !state().blocked);
            ensure!(matches!(browse(), Err(NetworkError::Denied)));
            ensure!(state().saved && state().blocked);
            ensure!(matches!(download(), Err(NetworkError::Denied)));
        }
        "change" => {
            ensure!(state().saved && state().blocked);
            let previous = record()?;
            client.authenticate(secret.to_owned(), false, &|| false)?;
            ensure!(record()? == previous);
            download()?;
            client.authenticate(secret.to_owned(), true, &|| false)?;
            ensure!(record()? != previous);
            ensure!(state().saved && !state().blocked);
        }
        "forget" => {
            browse()?;
            pool.forget(&info)?;
            ensure!(!client.matches(&info.root()));
            ensure!(!state().saved && !state().remembered);
            ensure!(fs::read_dir(root)?.next().is_none());
            ensure!(matches!(
                pool.access(&info)
                    .use_reader(None, &|| false, |r| r.list(&[])),
                Err(NetworkError::Password)
            ));
        }
        _ => anyhow::bail!("unexpected phase"),
    }
    println!("credential {phase} ok");
    Ok(())
}
