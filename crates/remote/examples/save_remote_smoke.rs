//! Driven only by tests/save_remote_smoke.py with disposable loopback servers.
use std::{process::ExitCode, sync::Barrier};
use wdeck_protocol::{ConnectionInfo, Endpoint, NetworkError as Error, NetworkProtocol};
use wdeck_remote::{save, Pool, Result};

fn main() -> ExitCode {
    if std::env::args().nth(1).as_deref() == Some("--network-reader") {
        return wdeck_remote::reader_main();
    }
    let mut lines = std::io::stdin().lines().map(|line| line.unwrap());
    let smb = lines.next().unwrap().parse().unwrap();
    let dav = lines.next().unwrap().parse().unwrap();
    let password = lines.next().unwrap();
    run(
        smb,
        NetworkProtocol::Smb {
            share: "fixture".into(),
            domain: String::new(),
        },
        "",
    )
    .expect("SMB");
    run(dav, NetworkProtocol::WebDav, &password).expect("WebDAV");
    ExitCode::SUCCESS
}

fn run(port: u16, protocol: NetworkProtocol, password: &str) -> Result<()> {
    let smb = protocol.is_smb();
    let info = save(
        &mut vec![],
        ConnectionInfo {
            endpoint: Endpoint {
                host: "127.0.0.1".into(),
                port,
                protocol,
                user: if smb { String::new() } else { "fixture".into() },
                ..Default::default()
            },
            ..Default::default()
        },
    )?;
    let stop = || false;
    let pool = Pool::default();
    let client = pool.access(&info);
    if !smb {
        client.authenticate(password.to_owned(), false, &stop)?;
    }
    check_history(&client, smb)?;
    let base = ["test #1".to_string()];
    let remote = client.save_remote(&base)?;
    let file = ["games".into(), "a".into(), "objects".into(), "ab".into()];
    let dir = &file[..3];
    assert!(remote.list(&[], &stop)?.is_empty());
    assert_eq!(remote.read(&file, 50, &stop)?, None);
    assert_eq!(
        client.save_remote(&["missing".into()])?.test(&stop),
        Err(Error::Missing)
    );
    assert_eq!(
        client.save_remote(&["denied".into()])?.test(&stop),
        Err(Error::Denied)
    );
    remote.test(&stop)?;
    assert!(remote.list(&[], &stop)?.is_empty());
    let data = vec![0x91; 300_001];
    assert!(remote.put(&file, &data, &stop)?);
    assert!(!remote.put(&file, b"unrelated", &stop)?);
    assert_eq!(remote.read(&file, data.len() - 1, &stop), Err(Error::Limit));
    assert_eq!(remote.read(&file, data.len(), &stop)?, Some(data));
    let listed = remote.list(dir, &stop)?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, "ab");
    assert_eq!(remote.read(dir, 1, &stop), Err(Error::Changed));
    assert_eq!(
        remote.read(&["GAMES".into(), "x".into()], 10, &stop),
        Err(Error::Changed)
    );
    let empty = ["empty".into()];
    assert!(remote.put(&empty, b"", &stop)?);
    assert_eq!(remote.read(&empty, 0, &stop)?, Some(Vec::new()));
    let lease = [
        "games".into(),
        "a".into(),
        "leases".into(),
        "device.json".into(),
    ];
    for beat in [b"first".as_slice(), b"second"] {
        remote.heartbeat(&lease, beat, &stop)?;
        assert_eq!(remote.read(&lease, 20, &stop)?.as_deref(), Some(beat));
    }

    let other_pool = Pool::default();
    let other = other_pool.access(&info);
    if !smb {
        other.authenticate(password.to_owned(), false, &stop)?;
    }
    let second = other.save_remote(&base)?;
    let start = Barrier::new(2);
    for i in 0..4 {
        let race = [
            "games".into(),
            "a".into(),
            "objects".into(),
            format!("race-{i}"),
        ];
        let write = |handle: &wdeck_remote::SaveRemote, byte| {
            let bytes = vec![byte; 256 * 1024];
            start.wait();
            handle.put(&race, &bytes, &stop)
        };
        let (a, b) = std::thread::scope(|s| {
            let a = s.spawn(|| write(&remote, 1));
            let b = write(&second, 2);
            (a.join().unwrap(), b)
        });
        let (a, b) = (a?, b?);
        assert_ne!(a, b);
        assert_eq!(
            remote.read(&race, 256 * 1024, &stop)?,
            Some(vec![if a { 1 } else { 2 }; 256 * 1024])
        );
    }
    if !smb {
        let stalled = ["stalled".into()];
        assert!(remote.put(&stalled, b"timeout", &stop)?);
        let start = std::time::Instant::now();
        assert_eq!(remote.read(&stalled, 20, &stop), Err(Error::Timeout));
        assert!(start.elapsed() < std::time::Duration::from_secs(4));
        let refused = ["refused".into(), "immutable".into()];
        assert_eq!(remote.put(&refused, b"denied", &stop), Err(Error::Denied));
        assert_eq!(remote.read(&refused, 10, &stop)?, None);
        let broken = client.save_remote(&["corrupt".into()])?;
        assert_eq!(broken.test(&stop), Err(Error::Changed));
        // A previously successful PUT must not turn a later MOVE failure
        // into success, and the connection must still recover.
        remote.test(&stop)?;
        // Fixture signals only after receiving all the temporary bytes and
        // stalls before its response. No MOVE may follow this cancellation.
        let signal = std::path::PathBuf::from(std::env::var_os("WD_SAVE_STOP").unwrap());
        let path = ["pause".into(), "cancelled".into()];
        let start = std::time::Instant::now();
        assert_eq!(
            remote.put(&path, b"cancel", &|| signal.exists()),
            Err(Error::Cancelled)
        );
        assert!(start.elapsed().as_secs() < 3);
        assert_eq!(remote.read(&path, 100, &stop)?, None);
        let proof = remote.login_revision();
        client.authenticate(password.to_owned(), false, &stop)?;
        assert!(!proof.current());
        assert!(!remote.login_revision().current());
        assert_eq!(remote.put(&file, b"old", &stop), Err(Error::Cancelled));
    }
    pool.disconnect(&info.key);
    assert_eq!(remote.test(&stop), Err(Error::Cancelled));
    assert!(second.read(&file, 400_000, &stop)?.is_some());
    println!("{} save transport passed", info.endpoint.protocol.label());
    Ok(())
}

fn check_history(client: &wdeck_remote::Client, smb: bool) -> Result<()> {
    let remote = client.save_remote(&["batch".into()])?;
    let stop = || false;
    let mut dir = ["sync-v1".into(), "a".repeat(32), "versions".into()];
    let mut object = dir.to_vec();
    object.push(format!("{:064x}", 0));
    let started = std::time::Instant::now();
    assert_eq!(remote.list(&dir, &stop)?.len(), 129);
    for i in 0..129 {
        object[3] = format!("{i:064x}");
        assert_eq!(
            remote.read(&object, 64, &stop)?,
            Some(format!("versions-{i}").into_bytes())
        );
    }
    println!(
        "{} list and 129 reads in {:?}",
        if smb { "SMB" } else { "WebDAV" },
        started.elapsed()
    );
    // The DAV fixture appends another version after serving the last GET.
    assert_eq!(remote.list(&dir, &stop)?.len(), if smb { 129 } else { 130 });
    if !smb {
        // Its first object was replaced after the final listing. The strong
        // validator must now fail instead of supplying different bytes.
        object[3] = format!("{:064x}", 0);
        assert_eq!(remote.read(&object, 64, &stop), Err(Error::Changed));
    }
    dir[2] = "chunks".into();
    assert_eq!(remote.list(&dir, &stop)?.len(), 2);
    for i in 0..2 {
        for kind in ["trees", "chunks"] {
            object[2] = kind.into();
            object[3] = format!("{i:064x}");
            assert_eq!(
                remote.read(&object, 64, &stop)?,
                Some(format!("{kind}-{i}").into_bytes())
            );
        }
    }
    assert_eq!(remote.read(&object, 64, &|| true), Err(Error::Cancelled));
    Ok(())
}
