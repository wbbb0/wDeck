//! Disposable protocol integration. Endpoints are always loopback and
//! every file/count is supplied by the synthetic test server.
use anyhow::{ensure, Context, Result};
use rusqlite::{Connection, Transaction};
use std::{
    fs,
    io::Read,
    time::{Duration, Instant},
};
use wdeck_protocol::{
    ConnectionInfo, Endpoint, ImportDownload, NetworkError, NetworkProtocol, RemoteSource,
};
use wdeck_remote::{FileVersion, Pool};
use wdeck_workflow::{Installation, Outcome, Workflow};

fn endpoint(variable: &str, protocol: NetworkProtocol) -> Result<Endpoint> {
    Ok(Endpoint {
        host: "127.0.0.1".into(),
        port: std::env::var(variable)?.parse()?,
        base: vec!["source".into()],
        protocol,
        ..Endpoint::default()
    })
}

fn connection(endpoint: Endpoint) -> Result<ConnectionInfo> {
    Ok(wdeck_remote::save(
        &mut vec![],
        ConnectionInfo {
            endpoint,
            ..ConnectionInfo::default()
        },
    )?)
}

fn dav() -> Result<()> {
    let ep = endpoint("WD_DAV_PORT", NetworkProtocol::WebDav)?;
    let mut wrong_host = ep.clone();
    wrong_host.host = "localhost".into();
    ensure!(matches!(
        Pool::probe(wrong_host, None, &|| false),
        Err(NetworkError::Certificate)
    ));
    let client = Pool::default().access(&connection(ep.clone())?);
    client.transfer(None, &|| false, |reader| {
        let view = reader.list(&[])?;
        view.require("game.exe", false)?;
        view.require("weak.bin", false)?;
        let path = vec!["game.exe".into()];
        let expected = reader.stat(&path)?;
        ensure!(expected.is_webdav_strong() && expected.modified.is_none());
        ensure!(expected.size == Some(128 * 1024));
        let offset = 64 * 1024;
        let sample = vec![(offset - 4, vec![b'W'; 4])];
        let mut suffix = Vec::new();
        ensure!(reader.read(
            &path,
            Some(expected.clone()),
            offset,
            &sample,
            200_000,
            |bytes| {
                suffix.extend_from_slice(bytes);
                Ok(())
            }
        )?);
        ensure!(suffix.len() == 64 * 1024 && suffix.iter().all(|&b| b == b'W'));
        let mut read_again = 0;
        let ignored = vec!["ignore.bin".into()];
        let stamp = reader.stat(&ignored)?;
        ensure!(!reader.read(
            &ignored,
            Some(stamp.clone()),
            offset,
            &sample,
            200_000,
            |_| { anyhow::bail!("range-ignored body was allowed through") }
        )?);
        ensure!(reader.read(&ignored, Some(stamp), 0, &[], 200_000, |data| {
            read_again += data.len();
            Ok(())
        })?);
        ensure!(read_again == 128 * 1024);
        for (name, known) in [("weak.bin", None), ("empty.bin", Some(0))] {
            let path = vec![name.into()];
            let stamp = reader.stat(&path)?;
            ensure!(stamp.size == known && !stamp.is_webdav_strong());
            let mut body = Vec::new();
            reader.read(&path, Some(stamp), 0, &[], 1024, |bytes| {
                body.extend_from_slice(bytes);
                Ok(())
            })?;
            ensure!(body.len() == known.unwrap_or(11) as usize);
        }
        Ok::<_, anyhow::Error>(())
    })?;
    for name in ["changed.bin", "changed-header.bin"] {
        let now = Instant::now();
        let report = client.transfer(None, &|| false, |reader| {
            let path = vec![name.into()];
            let stamp = reader.stat(&path)?;
            reader.read(
                &path,
                Some(stamp),
                8,
                &[(4, b"WWWW".to_vec())],
                1024,
                |_| anyhow::bail!("failed conditional request delivered data"),
            )
        });
        ensure!(report.unwrap_err().downcast_ref::<NetworkError>() == Some(&NetworkError::Changed));
        ensure!(
            now.elapsed() < Duration::from_secs(4),
            "condition evaluation waited for an error body"
        );
    }
    let report = client.transfer(None, &|| false, |reader| {
        let path = vec!["short.bin".into()];
        let stamp = reader.stat(&path)?;
        reader.read(&path, Some(stamp), 0, &[], 1024, |_| Ok(()))
    });
    ensure!(report.unwrap_err().downcast_ref::<NetworkError>() == Some(&NetworkError::Changed));
    let view = client.use_reader(None, &|| false, |reader| reader.list(&["unsafe".into()]));
    ensure!(matches!(view, Err(NetworkError::Invalid)));
    println!(
        "HTTPS WebDAV: strong Range, fallback, unknown size, zero length, TLS and scope passed"
    );
    workflow_recovery(ep.clone())?;
    workflow_listed_lengths(ep)
}

fn no_publish(_: &Transaction<'_>, _: &Installation, _: Option<&Installation>) -> Result<()> {
    anyhow::bail!("recovery fixture must not publish")
}

fn action(db: &Connection, w: &mut Workflow, key: &str, field: &str) -> Result<Vec<Outcome>> {
    let page = w.page(key).context("missing import page")?;
    ensure!(
        page.accepts(page.revision, field, ""),
        "unavailable action {field}: {} {} {}",
        page.primary,
        page.progress,
        page.error
    );
    w.field(db, key, page.revision, field, String::new(), no_publish)
}

fn settle(db: &Connection, w: &mut Workflow, key: &str) -> Result<bool> {
    let mut retained = false;
    while w.busy() {
        let event = w.events().recv_timeout(Duration::from_secs(15))?;
        w.handle(db, event, no_publish)?;
        retained |= matches!(
            w.import_header(key).and_then(|h| h.download),
            Some(ImportDownload::Active { retained: 1.., .. })
        );
    }
    Ok(retained)
}

fn workflow_recovery(ep: Endpoint) -> Result<()> {
    let temp = tempfile::tempdir_in(std::env::current_dir()?)?;
    let db = Connection::open(temp.path().join("fixture.db"))?;
    let library = temp.path().join("library");
    fs::create_dir(&library)?;
    let mut w = Workflow::open(&db, library.clone(), temp.path().join("art"))?;
    let pool = Pool::default();
    let info = connection(ep)?;
    w.set_connections(pool.clone(), vec![info.clone()]);
    for folder in ["recovery", "changed-recovery", "missing-recovery"] {
        pool.access(&info)
            .use_reader(None, &|| false, |reader| reader.list(&[]))?;
        let mut location = info.root();
        location.parts.push(folder.into());
        let created = w.network_source(
            &db,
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
        let started = action(&db, &mut w, draft, "start")?;
        let [Outcome::Show(key)] = started.as_slice() else {
            anyhow::bail!("fixture did not open the task");
        };
        let (_, id) = key.split_once(':').context("missing task key")?;
        let staging = library.join(".wdeck-staging").join(id);
        let marker = staging.join("received.complete");
        let index = staging.join("received.index");
        settle(&db, &mut w, key)?;
        ensure!(!marker.exists());
        ensure!(index.exists(), "interrupted transfer did not save an index");
        ensure!(
            matches!(
                w.import_header(key).and_then(|h| h.download),
                Some(ImportDownload::PendingCheck { durable }) if durable >= 32 * 1024 * 1024
            ),
            "recheckable checkpoint not reported"
        );
        ensure!(staging.join("payload/payload.bin").metadata()?.len() >= 32 * 1024 * 1024);
        ensure!(w.page(key).unwrap().field("sample-retry").is_none());
        pool.access(&info)
            .use_reader(None, &|| false, |reader| reader.list(&[]))?;
        action(&db, &mut w, key, "retry")?;
        let retained = settle(&db, &mut w, key)?;
        if folder != "recovery" {
            ensure!(!marker.exists(), "{folder} unexpectedly sealed");
            ensure!(
                !index.exists(),
                "{folder} left the old versions recoverable"
            );
            ensure!(
                w.import_header(key).unwrap().download.is_none(),
                "{folder} left a stale checkpoint in the UI"
            );
            w.show_pending_failure(key);
            let failure = w.page(key).unwrap();
            ensure!(
                failure.dialog() && failure.field("download-retained").is_none(),
                "{folder} left a stale checkpoint in the retry dialog"
            );
            if folder == "missing-recovery" {
                ensure!(!retained, "missing source reported reuse");
                w.cancel(&db, key)?;
                settle(&db, &mut w, key)?;
                ensure!(!staging.exists(), "cancel left stale data");
                continue;
            }
            pool.access(&info)
                .use_reader(None, &|| false, |reader| reader.list(&[]))?;
            action(&db, &mut w, key, "retry")?;
            ensure!(
                !settle(&db, &mut w, key)?,
                "old bytes reused after a failed condition"
            );
        } else {
            ensure!(retained, "ordinary WebDAV retry did not report reuse");
        }
        ensure!(
            marker.exists(),
            "transfer did not seal: {:?}",
            w.page(key).map(|p| p.error)
        );
        pool.disconnect(&info.key);
        let expected = if folder == "recovery" { b'W' } else { b'Z' };
        let mut data = fs::File::open(staging.join("payload/payload.bin"))?;
        let mut buf = vec![0; 256 * 1024];
        let mut total = 0;
        loop {
            let size = data.read(&mut buf)?;
            if size == 0 {
                break;
            }
            ensure!(buf[..size].iter().all(|&byte| byte == expected));
            total += size;
        }
        ensure!(total == 64 * 1024 * 1024);
        w.cancel(&db, key)?;
        settle(&db, &mut w, key)?;
        ensure!(!staging.exists(), "cancel left the fixture's files behind");
    }
    println!("Workflow WebDAV: validated automatic reuse, 412 and preflight 404 invalidation, fresh bytes, seal and cancellation");
    Ok(())
}

fn workflow_listed_lengths(ep: Endpoint) -> Result<()> {
    let temp = tempfile::tempdir_in(std::env::current_dir()?)?;
    let db = Connection::open(temp.path().join("fixture.db"))?;
    let library = temp.path().join("library");
    fs::create_dir(&library)?;
    let mut w = Workflow::open(&db, library.clone(), temp.path().join("art"))?;
    let pool = Pool::default();
    let info = connection(ep)?;
    w.set_connections(pool, vec![info.clone()]);
    for (folder, bytes) in [
        ("empty-known", Some(b"".as_slice())),
        ("size-unknown", Some(b"fixture".as_slice())),
        ("exact", Some(b"fixture".as_slice())),
        ("truncated", None),
        ("overlong", None),
    ] {
        let mut location = info.root();
        location.parts.push(folder.into());
        let created = w.network_source(
            &db,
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
        let started = action(&db, &mut w, draft, "start")?;
        let [Outcome::Show(key)] = started.as_slice() else {
            anyhow::bail!("fixture did not open the task");
        };
        let (_, id) = key.split_once(':').context("missing task key")?;
        let staging = library.join(".wdeck-staging").join(id);
        settle(&db, &mut w, key)?;
        ensure!(
            staging.join("received.complete").exists() == bytes.is_some(),
            "listed download {folder} had the wrong result: {:?}",
            w.page(key).map(|p| p.error)
        );
        if let Some(bytes) = bytes {
            ensure!(fs::read(staging.join("payload/check.exe"))? == bytes);
        } else {
            ensure!(!staging.join("received.index").exists());
        }
        w.cancel(&db, key)?;
        settle(&db, &mut w, key)?;
    }
    println!(
        "Workflow WebDAV: exact listing lengths, zero, unknown size, short and overlong streams"
    );
    Ok(())
}

fn ftp() -> Result<()> {
    let mut ep = endpoint("WD_FTP_PORT", NetworkProtocol::Ftp { confirmed: None })?;
    ensure!(matches!(
        Pool::probe(ep.clone(), None, &|| false),
        Err(NetworkError::ConfirmPlainFtp)
    ));
    ep.confirm_plain_ftp();
    let mut edited = ep.clone();
    edited.base.push("another".into());
    ensure!(matches!(
        Pool::probe(edited, None, &|| false),
        Err(NetworkError::ConfirmPlainFtp)
    ));
    for ep in [ep, endpoint("WD_FTPS_PORT", NetworkProtocol::Ftps)?] {
        let info = connection(ep)?;
        let client = Pool::default().access(&info);
        client.transfer(None, &|| false, |reader| {
            let list = reader.list(&[])?;
            list.require("game.exe", false)?;
            let name = "遊 戯;type=i.bin";
            list.require(name, false)?;
            let path = vec![name.into()];
            let known = reader.stat(&path)?;
            ensure!(matches!(known.version, FileVersion::Ftp { .. }));
            let mut body = Vec::new();
            reader.read(&path, Some(known), 0, &[], 1024, |bytes| {
                body.extend_from_slice(bytes);
                Ok(())
            })?;
            ensure!(body == b"binary bytes");
            Ok::<_, anyhow::Error>(())
        })?;
        ftp_workflow(info)?;
    }
    let mut plain = endpoint("WD_FTP_PORT", NetworkProtocol::Ftp { confirmed: None })?;
    plain.confirm_plain_ftp();
    let client = Pool::default().access(&connection(plain)?);
    let mut partial = 0;
    let aborted = client.transfer(None, &|| false, |reader| {
        reader.stream(&["broken.bin".into()], |body| {
            partial += body.len();
            Ok(())
        })
    });
    ensure!(
        partial > 0 && aborted.is_err(),
        "FTP 426 failed to invalidate the body"
    );
    ensure!(matches!(
        client.use_reader(None, &|| false, |reader| reader
            .list(&["unsupported".into()])),
        Err(NetworkError::UnsupportedListing)
    ));
    let upgrade_missing = endpoint("WD_FTP_PORT", NetworkProtocol::Ftps)?;
    let result = Pool::probe(upgrade_missing, None, &|| false);
    ensure!(
        matches!(result, Err(NetworkError::TlsRequired)),
        "unexpected AUTH rejection category: {result:?}"
    );
    let rejected_data = endpoint("WD_BAD_FTPS_PORT", NetworkProtocol::Ftps)?;
    let result = Pool::probe(rejected_data, None, &|| false);
    ensure!(
        matches!(result, Err(NetworkError::TlsRequired)),
        "unexpected data TLS rejection category: {result:?}"
    );
    println!(
        "FTP/FTPS: scoped consent, MLSD, exact binary names/data, and TLS downgrade refusal passed"
    );
    Ok(())
}

fn ftp_workflow(info: ConnectionInfo) -> Result<()> {
    let temp = tempfile::tempdir_in(std::env::current_dir()?)?;
    let db = Connection::open(temp.path().join("fixture.db"))?;
    let library = temp.path().join("library");
    fs::create_dir(&library)?;
    let mut w = Workflow::open(&db, library.clone(), temp.path().join("art"))?;
    let pool = Pool::default();
    w.set_connections(pool.clone(), vec![info.clone()]);
    let mut location = info.root();
    location.parts.push("batch".into());
    let created = w.network_source(
        &db,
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
    let started = action(&db, &mut w, draft, "start")?;
    let [Outcome::Show(key)] = started.as_slice() else {
        anyhow::bail!("fixture did not open the task");
    };
    let (_, id) = key.split_once(':').context("missing task key")?;
    let staging = library.join(".wdeck-staging").join(id);
    settle(&db, &mut w, key)?;
    ensure!(
        staging.join("received.complete").exists(),
        "FTP fixture did not seal: {:?}",
        w.page(key).map(|p| p.error)
    );
    pool.disconnect(&info.key);
    for number in 0..24 {
        let file = fs::read(staging.join(format!("payload/file{number}.bin")))?;
        ensure!(file == vec![number; 31]);
    }
    w.cancel(&db, key)?;
    settle(&db, &mut w, key)?;
    ensure!(!staging.exists());
    Ok(())
}

fn main() -> Result<()> {
    if std::env::args().nth(1).as_deref() == Some("--network-reader") {
        let _ = wdeck_remote::reader_main();
        return Ok(());
    }
    dav().context("WebDAV fixture")?;
    ftp().context("FTP and FTPS fixture")
}
