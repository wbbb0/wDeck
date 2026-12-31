//! Run only through tools/check-save-transport, with disposable loopback shares.
use super::{private_dir, test_remote, Cache, Job, Message, Reply};
use crate::save_sync::{Kind, Pair};
use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::{
    cell::Cell,
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use uuid::Uuid;
use wdeck_protocol::{ConnectionInfo, Endpoint, NetworkError, NetworkProtocol};
use wdeck_remote::{Pool, SaveRemote};
use wdeck_saves::{
    sync::{self, Baseline, Device, Operation, Outcome, Request, Status, Store},
    Cancellation, SaveIssue, SaveRoots, SaveStore,
};

fn connect(pool: &Pool, info: &ConnectionInfo, password: &str) -> Result<SaveRemote> {
    let client = pool.access(info);
    if !info.endpoint.protocol.is_smb() {
        client.authenticate(password.to_owned(), false, &|| false)?;
    }
    assert!(matches!(
        client.save_remote(&["..".into()]),
        Err(NetworkError::Invalid)
    ));
    assert_eq!(
        client.save_remote(&["denied".into()])?.test(&|| false),
        Err(NetworkError::Denied)
    );
    client.save_remote(&["test #1".into()]).map_err(Into::into)
}

struct Peer<'a> {
    game: Uuid,
    device: Device,
    store: &'a mut dyn Store,
    stop: &'a Cancellation,
}

impl Peer<'_> {
    fn run(
        &mut self,
        operation: Operation,
        local: Option<&Path>,
        base: Option<&Baseline>,
        output: &Path,
    ) -> Result<Outcome> {
        sync::run(
            self.store,
            Request {
                game: self.game,
                device: &self.device,
                now_ms: 1000,
                local,
                output,
                base,
                operation,
            },
            self.stop,
            |_, _| {},
        )
    }
}

fn relay(a: &mut Peer<'_>, b: &mut Peer<'_>, wire: &SaveRemote) -> Result<()> {
    let root = tempfile::tempdir()?;
    let left = root.path().join("left");
    let right = root.path().join("right");
    let resolved = root.path().join("resolved");
    let unused = root.path().join("no-download");
    private_dir(&left)?;
    fs::write(left.join("slot"), b"initial")?;
    fs::write(left.join("settings"), b"shared")?;
    let first = a.run(Operation::Upload, Some(&left), None, &unused)?;
    assert_eq!(first.status, Status::Uploaded);
    assert_eq!(sync::games(b.store)?, [a.game]);
    let copy = b.run(Operation::Sync, None, None, &right)?;
    assert_eq!(copy.status, Status::Downloaded);
    assert_eq!(copy.base, first.base);
    assert_eq!(fs::read(right.join("slot"))?, b"initial");
    assert_eq!(fs::read(right.join("settings"))?, b"shared");

    // Both sessions used the same version. Neither observed the other's edit.
    let base_a = sync::launch_base(a.game, Some(&left), first.base.as_ref(), a.stop)?;
    let base_b = sync::launch_base(b.game, Some(&right), copy.base.as_ref(), b.stop)?;
    fs::write(left.join("slot"), b"left")?;
    fs::write(right.join("slot"), b"right")?;
    fs::write(right.join("right-only"), b"only here")?;
    let advance = a.run(Operation::Upload, Some(&left), Some(&base_a), &unused)?;
    assert_eq!(advance.status, Status::Uploaded);
    let fork = b.run(Operation::Upload, Some(&right), Some(&base_b), &unused)?;
    assert_eq!(fork.status, Status::Conflict);
    assert_eq!(fork.heads.len(), 2);
    for head in &fork.heads {
        assert_eq!(head.parents, [first.heads[0].id.clone()]);
    }
    assert_eq!(fs::read(right.join("slot"))?, b"right");
    let choice = Operation::Choose {
        ticket: fork.ticket.clone(),
        version: Some(advance.heads[0].id.clone()),
    };
    let merged = b.run(choice.clone(), Some(&right), fork.base.as_ref(), &resolved)?;
    assert_eq!(merged.status, Status::Downloaded);
    assert_eq!(merged.heads.len(), 1);
    let parents: Vec<_> = fork.heads.iter().map(|v| v.id.clone()).collect();
    assert_eq!(merged.heads[0].parents, parents);
    assert_eq!(fs::read(resolved.join("slot"))?, b"left");
    assert_eq!(fs::read(resolved.join("settings"))?, b"shared");
    assert!(!resolved.join("right-only").exists());
    assert_eq!(fs::read(right.join("right-only"))?, b"only here");
    // Replaying the old ticket cannot publish a second resolution.
    let replay = b.run(choice, Some(&right), fork.base.as_ref(), &unused)?;
    assert_eq!(replay.status, Status::Stale);
    assert_eq!(replay.heads, merged.heads);
    let current = a.run(Operation::Sync, Some(&left), advance.base.as_ref(), &unused)?;
    assert_eq!(current.status, Status::Current);
    assert_eq!(current.base, merged.base);
    assert!(!unused.exists());

    let game = a.game.simple().to_string();
    // Five unique payloads, even though the settings file occurs on every device.
    // Inspect the wire objects directly so the session cache cannot mask damage.
    for (kind, count) in [("chunks", 5), ("trees", 3), ("versions", 4)] {
        let mut key = vec!["sync-v1".into(), game.clone(), kind.into()];
        let entries = wire.list(&key, &|| false)?;
        assert_eq!(entries.len(), count, "{kind}");
        for entry in entries {
            key.push(entry.name.clone());
            let data = wire
                .read(&key, 4096, &|| false)?
                .context("missing object")?;
            assert_eq!(format!("{:x}", Sha256::digest(&data)), entry.name);
            assert!(!wire.put(&key, b"overwrite", &|| false)?);
            assert_eq!(wire.read(&key, 4096, &|| false)?, Some(data));
            key.pop();
        }
    }

    // An invalid immutable object must not be accepted as a new tip or cause
    // fallback to the previous head. Only this temporary share is contaminated.
    let bogus = ["sync-v1".into(), game, "versions".into(), "0".repeat(64)];
    assert!(wire.put(&bogus, b"{}", &|| false)?);
    let error = a
        .run(Operation::Sync, Some(&left), current.base.as_ref(), &unused)
        .unwrap_err();
    assert_eq!(wdeck_saves::issue(&error), SaveIssue::InvalidSnapshot);
    assert_eq!(fs::read(left.join("slot"))?, b"left");
    assert!(!unused.exists());
    Ok(())
}

struct Installation {
    game: crate::db::Record,
    roots: SaveRoots,
    saves: PathBuf,
    wire: SaveRemote,
    device: Device,
    cache: Cache,
    pair: Pair,
}

impl Installation {
    fn new(home: &Path, device: &Device, wire: &SaveRemote) -> Result<Self> {
        private_dir(home)?;
        let mut game = crate::tasks::tests::steam_record();
        let root = home.join("install");
        private_dir(&root)?;
        private_dir(&root.join("save"))?;
        fs::write(root.join("game"), b"fixture")?;
        game.steam = None;
        game.install.runner = wdeck_protocol::Runner::Native;
        game.install.entry = "game".into();
        game.install.root = root.clone();
        game.install.origin = Some(wdeck_storage::RootIdentity::capture(&root)?);
        // Same verified edition on two unrelated installation IDs.
        game.install.vndb_work = Some("v100".into());
        game.install.vndb_release = Some("r100".into());
        Ok(Self {
            game,
            roots: SaveRoots {
                game: root,
                prefix: None,
                entry_dir: None,
                emulator: None,
            },
            saves: home.join("saves"),
            wire: wire.clone(),
            device: device.clone(),
            cache: Cache::default(),
            pair: Pair::default(),
        })
    }

    fn slot(&self) -> Result<PathBuf> {
        let store = SaveStore::open(&self.saves)?;
        let install = &self.game.install;
        let lock = store.lock_for(install.id, &self.roots, install.origin.as_ref())?;
        let report = store
            .player(&lock, &self.roots)?
            .prepare_launch(false, &Cancellation::default())?;
        ensure!(!report.local_clear && report.conflicts.is_empty());
        let target = self.roots.game.join("save");
        let bind = report
            .binds
            .iter()
            .find(|bind| bind.directory && bind.target == target)
            .context("missing private save bind")?;
        ensure!(bind.source.starts_with(&self.saves));
        assert!(fs::read_dir(target)?.next().is_none());
        Ok(bind.source.join("slot.sav"))
    }

    fn step(&mut self, kind: Kind, expected: Status) -> Result<Outcome> {
        let (tx, rx) = crossbeam_channel::bounded(8);
        let job = Job {
            serial: 1,
            kind: kind.clone(),
            game: Some(Box::new(self.game.clone())),
            roots: Some(self.roots.clone()),
            saves: self.saves.clone(),
            device: self.device.clone(),
            remote: Ok(self.wire.clone()),
            pair: self.pair.clone(),
            cache: self.cache.clone(),
            stop: Cancellation::default(),
            tx,
        };
        let mut grants = 0;
        let reply = std::thread::scope(|scope| {
            // Only loopback is required. Exercise the online branch even in
            // a network namespace with no external interface.
            let worker = scope.spawn(move || job.execute(&Cell::new(None), false));
            for event in rx {
                match event {
                    Message::Commit(1, _, grant) => {
                        grants += 1;
                        grant.send(true).expect("live commit request");
                    }
                    Message::Progress(1, _) => {}
                    _ => panic!("unexpected worker message"),
                }
            }
            worker.join().expect("save worker")
        })
        .with_context(|| format!("{kind:?} on {}", self.device.name))?;
        let Reply::Checked {
            group,
            registered,
            result,
            ..
        } = reply
        else {
            anyhow::bail!("unexpected association or offline response for {kind:?}")
        };
        assert_eq!(result.status, expected);
        assert_eq!(
            grants,
            usize::from(matches!(expected, Status::Uploaded | Status::Downloaded))
        );
        if registered {
            self.pair.group = Some(group);
        }
        self.pair.base.clone_from(&result.base);
        Ok(*result)
    }
}

fn player_relay(a: &Peer<'_>, b: &Peer<'_>, left: &SaveRemote, right: &SaveRemote) -> Result<()> {
    let home = tempfile::tempdir()?;
    let mut a = Installation::new(&home.path().join("a"), &a.device, left)?;
    let mut b = Installation::new(&home.path().join("b"), &b.device, right)?;
    assert_ne!(a.game.install.id, b.game.install.id);
    for peer in [&mut a, &mut b] {
        let fresh = peer.step(Kind::Prefetch, Status::Current)?;
        assert!(fresh.heads.is_empty() && peer.pair.group.is_none() && peer.pair.base.is_none());
    }
    assert!(right.list(&["catalog".into()], &|| false)?.is_empty());
    a.step(Kind::Play, Status::Current)?;
    assert!(a.pair.group.is_none());
    fs::write(a.slot()?, b"only slot")?;
    let initial = a.step(Kind::Upload, Status::Uploaded)?;
    assert!(a.pair.group.is_some());
    assert!(!b.slot()?.exists());
    b.step(Kind::Play, Status::Downloaded)?;
    assert_eq!(a.pair.group, b.pair.group);
    assert_eq!(a.pair.base, b.pair.base);
    let slot = b.slot()?;
    assert_eq!(fs::read(&slot)?, b"only slot");

    // A game deleting its last slot must publish an empty set, not a
    // global tombstone and not a local-only clear followed by restoration.
    fs::remove_file(slot)?;
    let empty = b.step(Kind::Upload, Status::Uploaded)?;
    assert_eq!(empty.heads.len(), 1);
    let head = &empty.heads[0];
    assert!(!head.deleted && head.bytes == 0);
    assert_eq!(head.parents, [initial.heads[0].id.clone()]);
    assert!(empty.base.as_ref().is_some_and(Baseline::has_tree));
    assert_eq!(fs::read(a.slot()?)?, b"only slot");
    a.step(Kind::Play, Status::Downloaded)?;
    assert!(!a.slot()?.exists());
    assert_eq!(a.pair.base, empty.base);
    b.step(Kind::Play, Status::Current)?;
    assert!(!b.slot()?.exists());
    Ok(())
}

fn exercise(port: u16, protocol: NetworkProtocol, password: &str) -> Result<()> {
    ensure!(port > 1024);
    let info = wdeck_remote::save(
        &mut vec![],
        ConnectionInfo {
            endpoint: Endpoint {
                host: "127.0.0.1".into(),
                port,
                user: if protocol.is_smb() { "" } else { "fixture" }.into(),
                protocol,
                ..Default::default()
            },
            ..Default::default()
        },
    )?;
    let game = Uuid::new_v4();
    let (pool_a, pool_b) = (Pool::default(), Pool::default());
    let wire_a = connect(&pool_a, &info, password)?;
    let wire_b = connect(&pool_b, &info, password)?;
    let deadline = Cell::new(Instant::now() + Duration::from_secs(45));
    let (stop_a, stop_b) = (Cancellation::default(), Cancellation::default());
    let (cache_a, cache_b) = (Cache::default(), Cache::default());
    let mut a = Peer {
        game,
        device: Device {
            id: Uuid::new_v4(),
            name: "A".into(),
        },
        store: &mut test_remote(&wire_a, &stop_a, &deadline, &cache_a),
        stop: &stop_a,
    };
    let mut b = Peer {
        game,
        device: Device {
            id: Uuid::new_v4(),
            name: "B".into(),
        },
        store: &mut test_remote(&wire_b, &stop_b, &deadline, &cache_b),
        stop: &stop_b,
    };
    sync::heartbeat(a.store, game, &a.device, 100, true)?;
    assert_eq!(
        sync::active_devices(b.store, game, b.device.id, 101)?,
        [a.device.clone()]
    );
    let group = game.simple().to_string();
    let lease = [
        "sync-v1".into(),
        group.clone(),
        "leases".into(),
        a.device.id.simple().to_string(),
    ];
    assert!(wire_b.read(&lease, 1024, &|| false)?.is_some());
    assert_eq!(
        wire_b.put(&lease, b"x", &|| false),
        Err(NetworkError::Invalid)
    );
    let active = ["sync-v1".into(), group, "active".into()];
    assert!(wire_b.list(&active, &|| false)?.is_empty());
    assert_eq!(
        wire_b.heartbeat(&active, b"x", &|| false),
        Err(NetworkError::Invalid)
    );
    sync::heartbeat(a.store, game, &a.device, 102, false)?;
    assert!(sync::active_devices(b.store, game, b.device.id, 103)?.is_empty());
    relay(&mut a, &mut b, &wire_b)?;
    player_relay(&a, &b, &wire_a, &wire_b)?;
    pool_a.disconnect(&info.key);
    assert_eq!(wire_a.test(&|| false), Err(NetworkError::Cancelled));
    Ok(())
}

#[test]
#[ignore = "requires tools/check-save-transport loopback fixture"]
fn relay_over_smb_and_webdav() -> Result<()> {
    ensure!(std::env::var("WD_SAVE_TRANSPORT").as_deref() == Ok("loopback"));
    let mut lines = std::io::stdin().lines();
    let smb = lines.next().context("missing SMB port")??.parse()?;
    let dav = lines.next().context("missing WebDAV port")??.parse()?;
    let password = lines.next().context("missing disposable password")??;
    exercise(
        smb,
        NetworkProtocol::Smb {
            share: "fixture".into(),
            domain: String::new(),
        },
        "",
    )
    .context("SMB relay")?;
    exercise(dav, NetworkProtocol::WebDav, &password).context("WebDAV relay")
}
