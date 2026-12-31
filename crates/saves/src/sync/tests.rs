use super::*;
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::{symlink, PermissionsExt},
    path::PathBuf,
};

#[derive(Default, Clone)]
struct Memory {
    data: BTreeMap<Vec<String>, Vec<u8>>,
    puts: usize,
    downloads: usize,
    fail: Option<String>,
    lost: bool,
    proofs: Vec<CommitProof>,
    refuse: Option<usize>,
    competing_chunks: bool,
    race: Option<BTreeMap<Vec<String>, Vec<u8>>>,
}

impl Store for Memory {
    fn list(&mut self, path: &[String]) -> Result<Vec<String>> {
        let mut names = std::collections::BTreeSet::new();
        for key in self.data.keys() {
            if key.starts_with(path) && key.len() > path.len() {
                names.insert(key[path.len()].clone());
            }
        }
        Ok(names.into_iter().collect())
    }

    fn get(&mut self, path: &[String], max: usize) -> Result<Option<Vec<u8>>> {
        if path[2] == "chunks" {
            self.downloads += 1;
        }
        let data = self.data.get(path).cloned();
        if data.as_ref().is_some_and(|v| v.len() > max) {
            return Err(limit());
        }
        Ok(data)
    }

    fn authorize(&mut self, proof: &CommitProof) -> Result<()> {
        self.proofs
            .push(serde_json::from_slice(&serde_json::to_vec(proof)?)?);
        if self.refuse == Some(self.proofs.len()) {
            return Err(changed());
        }
        Ok(())
    }

    fn put(&mut self, path: &[String], data: &[u8]) -> Result<bool> {
        if self.fail.as_ref() == Some(&path[2]) {
            return Err(std::io::Error::from_raw_os_error(libc::ENOSPC).into());
        }
        if self.data.contains_key(path) {
            return Ok(false);
        }
        if path[2] == "chunks" {
            self.puts += 1;
            if self.competing_chunks && self.puts == 128 {
                fill(self, parse_id(&path[1])?, "chunks", APPEND_LIMIT - 128);
            }
        }
        self.replace(path, data)?;
        if path[2] == "versions" {
            if let Some(branch) = self.race.take() {
                self.data.extend(branch);
            }
            if std::mem::take(&mut self.lost) {
                return Err(changed());
            }
        }
        Ok(true)
    }

    fn replace(&mut self, path: &[String], data: &[u8]) -> Result<()> {
        assert!(path.len() <= 4 && data.len() <= BLOCK);
        for p in path {
            assert!(
                !p.is_empty()
                    && p.len() <= 64
                    && p.bytes().all(|b| b.is_ascii_lowercase()
                        || b.is_ascii_digit()
                        || b"._-".contains(&b))
            );
        }
        self.data.insert(path.to_vec(), data.to_vec());
        Ok(())
    }
}

struct Client {
    _root: tempfile::TempDir,
    game: Uuid,
    device: Device,
    local: Option<PathBuf>,
    base: Option<Baseline>,
    now: u64,
}
fn private(path: &Path) -> Result<()> {
    fs::create_dir(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

impl Client {
    fn new(game: Uuid) -> Result<Self> {
        let root = tempfile::tempdir()?;
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))?;
        Ok(Self {
            _root: root,
            game,
            device: Device {
                id: Uuid::new_v4(),
                name: "设备".into(),
            },
            local: None,
            base: None,
            now: 100,
        })
    }
    fn path(&self) -> &Path {
        self.local.as_deref().unwrap()
    }
    fn write(&mut self, value: &str) -> Result<()> {
        if self.local.is_none() {
            let path = self._root.path().join(Uuid::new_v4().to_string());
            private(&path)?;
            self.local = Some(path);
        }
        fs::write(self.path().join("slot"), value)?;
        Ok(())
    }
    fn launch(&mut self) -> Result<()> {
        self.base = Some(launch_base(
            self.game,
            self.local.as_deref(),
            self.base.as_ref(),
            &Cancellation::default(),
        )?);
        Ok(())
    }
    fn inspect_lost(&self, store: &mut Memory, proof: &CommitProof) -> Result<Outcome> {
        let output = self._root.path().join("must-not-download");
        let before = (store.data.len(), store.proofs.len(), store.downloads);
        let answer = inspect_commit(
            store,
            Request {
                game: self.game,
                device: &self.device,
                now_ms: self.now,
                local: self.local.as_deref(),
                output: &output,
                base: self.base.as_ref(),
                operation: Operation::Inspect,
            },
            proof,
            &Cancellation::default(),
        )?;
        assert_eq!(
            before,
            (store.data.len(), store.proofs.len(), store.downloads)
        );
        assert!(!output.exists());
        Ok(answer)
    }
    fn do_run(&mut self, store: &mut Memory, operation: Operation) -> Result<Outcome> {
        let output = self._root.path().join(Uuid::new_v4().to_string());
        let result = run(
            store,
            Request {
                game: self.game,
                device: &self.device,
                local: self.local.as_deref(),
                output: &output,
                base: self.base.as_ref(),
                operation,
                now_ms: self.now,
            },
            &Cancellation::default(),
            |_, _| {},
        )?;
        if result.status == Status::Downloaded {
            self.local = Some(output);
        }
        if result.status == Status::Deleted {
            self.local = None;
        }
        self.base = result.base.clone();
        Ok(result)
    }
}

#[test]
fn handoff_is_incremental_and_preserves_empty_directories_and_slot_removal() -> Result<()> {
    let game = Uuid::new_v4();
    let mut a = Client::new(game)?;
    let mut b = Client::new(game)?;
    let mut store = Memory::default();
    a.write("one")?;
    fs::create_dir(a.path().join("空"))?;
    fs::write(a.path().join("other"), "same")?;
    fs::write(a.path().join("copy"), "same")?;
    fs::write(a.path().join("blank"), "")?;
    assert_eq!(
        a.do_run(&mut store, Operation::Sync)?.status,
        Status::Uploaded
    );
    assert_eq!(store.puts, 2);
    assert_eq!(games(&mut store)?, vec![game]);
    store.downloads = 0;
    assert_eq!(
        b.do_run(&mut store, Operation::Sync)?.status,
        Status::Downloaded
    );
    assert_eq!(store.downloads, 2);
    assert!(b.path().join("空").is_dir());
    assert_eq!(fs::read(b.path().join("blank"))?, b"");
    b.write("two")?;
    fs::remove_file(b.path().join("other"))?;
    assert_eq!(
        b.do_run(&mut store, Operation::Upload)?.status,
        Status::Uploaded
    );
    assert_eq!(store.puts, 3);
    store.downloads = 0;
    assert_eq!(
        a.do_run(&mut store, Operation::Sync)?.status,
        Status::Downloaded
    );
    assert_eq!(store.downloads, 1);
    assert_eq!(fs::read(a.path().join("slot"))?, b"two");
    assert!(!a.path().join("other").exists());
    assert_eq!(
        a.do_run(&mut store, Operation::Sync)?.status,
        Status::Current
    );
    Ok(())
}

#[test]
fn offline_forks_third_writer_stale_choice_merge_and_undo() -> Result<()> {
    let mut store = Memory::default();
    let game = Uuid::new_v4();
    let mut a = Client::new(game)?;
    let mut b = Client::new(game)?;
    let mut c = Client::new(game)?;
    a.write("root")?;
    let root = a.do_run(&mut store, Operation::Sync)?.heads[0].id.clone();
    b.do_run(&mut store, Operation::Sync)?;
    c.do_run(&mut store, Operation::Sync)?;
    b.write("offline before launch")?;
    b.launch()?;
    let start = b.base.clone().unwrap().start;
    a.write("first")?;
    let selected = a.do_run(&mut store, Operation::Upload)?.heads[0].id.clone();
    b.write("second")?;
    let conflict = b.do_run(&mut store, Operation::Upload)?;
    assert_eq!(conflict.status, Status::Conflict);
    assert_eq!(conflict.heads.len(), 2);
    let second = conflict
        .heads
        .iter()
        .find(|v| v.device == b.device)
        .unwrap()
        .id
        .clone();
    let record: history::Commit =
        serde_json::from_slice(&store.data[key(game, "versions", &second).as_slice()])?;
    assert_eq!(record.parents, vec![root]);
    assert_eq!(record.start, Some(start));
    c.write("third")?;
    c.do_run(&mut store, Operation::Upload)?;
    let old = b.do_run(
        &mut store,
        Operation::Choose {
            ticket: conflict.ticket,
            version: Some(selected.clone()),
        },
    )?;
    assert_eq!(old.status, Status::Stale);
    assert_eq!(old.heads.len(), 3);
    let merged = b.do_run(
        &mut store,
        Operation::Choose {
            ticket: old.ticket,
            version: Some(selected),
        },
    )?;
    assert_eq!(merged.status, Status::Downloaded);
    assert_eq!(merged.heads[0].parents.len(), 3);
    assert_eq!(fs::read(b.path().join("slot"))?, b"first");
    assert_eq!(merged.undo.len(), 3);
    b.now += 24 * 60 * 60 * 1000;
    assert!(b.do_run(&mut store, Operation::Inspect)?.undo.is_empty());
    b.now = 101;
    let undone = b.do_run(
        &mut store,
        Operation::Undo {
            ticket: merged.ticket,
            version: second,
        },
    )?;
    assert_eq!(undone.status, Status::Downloaded);
    assert!(undone.undo.is_empty());
    assert_eq!(fs::read(b.path().join("slot"))?, b"second");
    assert_eq!(
        c.do_run(&mut store, Operation::Sync)?.status,
        Status::Downloaded
    );
    assert_eq!(fs::read(c.path().join("slot"))?, b"second");
    Ok(())
}

#[test]
fn first_association_requires_confirmation_and_protects_unpublished_choice() -> Result<()> {
    let game = Uuid::new_v4();
    let mut store = Memory::default();
    let mut a = Client::new(game)?;
    let mut b = Client::new(game)?;
    a.write("remote")?;
    a.do_run(&mut store, Operation::Sync)?;
    b.write("local")?;
    let conflict = b.do_run(&mut store, Operation::Sync)?;
    assert_eq!(conflict.status, Status::Conflict);
    assert_eq!(store.puts, 1);
    b.write("new local")?;
    let selected = Some(conflict.heads[0].id.clone());
    let stale = b.do_run(
        &mut store,
        Operation::Choose {
            ticket: conflict.ticket,
            version: selected.clone(),
        },
    )?;
    assert_eq!(stale.status, Status::Stale);
    let merged = b.do_run(
        &mut store,
        Operation::Choose {
            ticket: stale.ticket,
            version: selected,
        },
    )?;
    assert_eq!(merged.status, Status::Downloaded);
    let prior = merged
        .undo
        .iter()
        .find(|v| v.device == b.device)
        .unwrap()
        .id
        .clone();
    b.do_run(
        &mut store,
        Operation::Undo {
            ticket: merged.ticket,
            version: prior,
        },
    )?;
    assert_eq!(fs::read(b.path().join("slot"))?, b"new local");
    Ok(())
}

#[test]
fn global_tombstone_never_swallows_offline_changes() -> Result<()> {
    let game = Uuid::new_v4();
    let mut store = Memory::default();
    let mut a = Client::new(game)?;
    let mut b = Client::new(game)?;
    let mut c = Client::new(game)?;
    a.write("old")?;
    let published = a.do_run(&mut store, Operation::Sync)?;
    b.do_run(&mut store, Operation::Sync)?;
    c.do_run(&mut store, Operation::Sync)?;
    a.local = None;
    assert_eq!(
        a.do_run(&mut store, Operation::Upload)?.status,
        Status::Behind
    );
    assert_eq!(
        a.do_run(
            &mut store,
            Operation::Delete {
                ticket: published.ticket
            }
        )?
        .status,
        Status::Stale
    );
    let view = a.do_run(&mut store, Operation::Inspect)?;
    let deleted = a.do_run(
        &mut store,
        Operation::Delete {
            ticket: view.ticket,
        },
    )?;
    assert!(deleted.heads[0].deleted);
    assert_eq!(
        b.do_run(&mut store, Operation::Sync)?.status,
        Status::Deleted
    );
    c.write("offline")?;
    assert_eq!(
        c.do_run(&mut store, Operation::Sync)?.status,
        Status::Conflict
    );
    let own = c.do_run(&mut store, Operation::Upload)?;
    assert_eq!(own.heads.len(), 2);
    let resolved = c.do_run(
        &mut store,
        Operation::Choose {
            ticket: own.ticket,
            version: None,
        },
    )?;
    assert_eq!(resolved.status, Status::Uploaded);
    assert_eq!(
        b.do_run(&mut store, Operation::Sync)?.status,
        Status::Downloaded
    );
    assert_eq!(fs::read(b.path().join("slot"))?, b"offline");
    Ok(())
}

#[test]
fn interrupted_publication_retries_orphans_and_lost_receipt_without_extra_branch() -> Result<()> {
    let game = Uuid::new_v4();
    let mut a = Client::new(game)?;
    let mut store = Memory::default();
    a.write("started")?;
    store.fail = Some("trees".into());
    assert_eq!(
        crate::issue(&a.do_run(&mut store, Operation::Sync).unwrap_err()),
        SaveIssue::NoSpace
    );
    assert!(games(&mut store)?.is_empty());
    store.fail = Some("versions".into());
    assert!(a.do_run(&mut store, Operation::Sync).is_err());
    assert!(games(&mut store)?.is_empty());
    let unissued = store.proofs.last().unwrap().clone();
    assert_eq!(a.inspect_lost(&mut store, &unissued)?.status, Status::Ahead);
    store.fail = None;
    store.lost = true;
    assert!(a.do_run(&mut store, Operation::Sync).is_err());
    assert!(a.base.is_none());
    let issued = store.proofs.last().unwrap().clone();
    let checked = a.inspect_lost(&mut store, &issued)?;
    assert_eq!(checked.status, Status::Current);
    assert_eq!(
        checked.base.as_ref().unwrap().parent.as_ref(),
        Some(&issued.version)
    );
    let retry = a.do_run(&mut store, Operation::Sync)?;
    assert_eq!(retry.status, Status::Current);
    assert_eq!(store.puts, 1);
    assert_eq!(store.list(&namespace(game, "versions"))?.len(), 1);
    Ok(())
}

#[test]
fn concurrent_publish_never_overwrites_or_fast_forwards_an_unseen_head() -> Result<()> {
    let game = Uuid::new_v4();
    let mut a = Client::new(game)?;
    let mut b = Client::new(game)?;
    let mut store = Memory::default();
    a.write("root")?;
    a.do_run(&mut store, Operation::Sync)?;
    b.do_run(&mut store, Operation::Sync)?;
    a.write("left")?;
    b.write("right")?;
    let mut racing = store.clone();
    b.do_run(&mut racing, Operation::Upload)?;
    store.race = Some(racing.data);
    let result = a.do_run(&mut store, Operation::Upload)?;
    assert_eq!(result.status, Status::Conflict);
    assert_eq!(result.heads.len(), 2);
    assert_eq!(result.heads[0].parents, result.heads[1].parents);
    assert_eq!(fs::read(a.path().join("slot"))?, b"left");
    // A third device adds a branch during confirmation itself.
    let mut c = Client::new(game)?;
    c.launch()?;
    c.write("third")?;
    let mut other = store.clone();
    c.do_run(&mut other, Operation::Upload)?;
    store.race = Some(other.data);
    let conflict = a.do_run(
        &mut store,
        Operation::Choose {
            ticket: result.ticket,
            version: None,
        },
    )?;
    assert_eq!(conflict.status, Status::Conflict);
    assert_eq!(conflict.heads.len(), 2);
    assert_eq!(fs::read(a.path().join("slot"))?, b"left");
    Ok(())
}

#[test]
fn missing_ancestor_missing_content_and_corruption_do_not_advance_local_state() -> Result<()> {
    let game = Uuid::new_v4();
    let mut a = Client::new(game)?;
    let mut b = Client::new(game)?;
    let mut store = Memory::default();
    a.write("old")?;
    let root = a.do_run(&mut store, Operation::Sync)?.heads[0].id.clone();
    b.do_run(&mut store, Operation::Sync)?;
    let base = b.base.clone();
    a.write("new")?;
    a.do_run(&mut store, Operation::Upload)?;
    let chunk = key(game, "chunks", &digest(b"new")).to_vec();
    for i in 0..4 {
        let mut bad = store.clone();
        match i {
            0 => {
                bad.data.remove(key(game, "versions", &root).as_slice());
            }
            1 => {
                bad.data.remove(&chunk);
            }
            2 => {
                bad.data.insert(chunk.clone(), b"bad".to_vec());
            }
            _ => {
                bad.data.retain(|k, _| k[2] != "trees");
            }
        }
        assert!(b.do_run(&mut bad, Operation::Sync).is_err());
        assert_eq!(base, b.base);
        assert_eq!(fs::read(b.path().join("slot"))?, b"old");
        assert_eq!(b._root.path().read_dir()?.count(), 1);
    }
    Ok(())
}

#[test]
fn cancellation_during_transfer_and_occupied_output_are_safe() -> Result<()> {
    let game = Uuid::new_v4();
    let mut a = Client::new(game)?;
    let mut store = Memory::default();
    a.write("content")?;
    fs::write(a.path().join("later"), "other")?;
    let output = a._root.path().join("new");
    let request = |local| Request {
        game,
        device: &a.device,
        local,
        output: &output,
        base: None,
        operation: Operation::Sync,
        now_ms: 20,
    };
    let cancel = Cancellation::default();
    assert_eq!(
        crate::issue(
            &run(&mut store, request(a.local.as_deref()), &cancel, |_, _| {
                cancel.cancel()
            })
            .unwrap_err()
        ),
        SaveIssue::Cancelled
    );
    assert!(games(&mut store)?.is_empty());
    run(
        &mut store,
        request(a.local.as_deref()),
        &Cancellation::default(),
        |_, _| {},
    )?;
    let cancel = Cancellation::default();
    assert_eq!(
        crate::issue(&run(&mut store, request(None), &cancel, |_, _| cancel.cancel()).unwrap_err()),
        SaveIssue::Cancelled
    );
    assert!(!output.exists());
    assert_eq!(a._root.path().read_dir()?.count(), 1);
    fs::write(&output, b"occupied")?;
    assert!(run(
        &mut store,
        request(None),
        &Cancellation::default(),
        |_, _| {}
    )
    .is_err());
    assert_eq!(fs::read(&output)?, b"occupied");
    Ok(())
}

#[test]
fn empty_tree_and_missing_local_after_clear_are_distinct() -> Result<()> {
    let game = Uuid::new_v4();
    let mut a = Client::new(game)?;
    let mut b = Client::new(game)?;
    let mut store = Memory::default();
    a.write("")?;
    fs::remove_file(a.path().join("slot"))?;
    let empty = a.do_run(&mut store, Operation::Sync)?;
    assert!(!empty.heads[0].deleted);
    assert_eq!(
        b.do_run(&mut store, Operation::Sync)?.status,
        Status::Downloaded
    );
    assert_eq!(b.path().read_dir()?.count(), 0);
    b.local = None;
    b.launch()?;
    b.write("new start")?;
    let fork = b.do_run(&mut store, Operation::Upload)?;
    assert_eq!(fork.status, Status::Conflict);
    assert!(fork.heads.iter().all(|v| v.parents.is_empty()));
    Ok(())
}

#[test]
fn rejects_unsafe_trees_and_foreign_game_baselines() -> Result<()> {
    let game = Uuid::new_v4();
    let mut store = Memory::default();
    let mut a = Client::new(game)?;
    a.write("x")?;
    let path = a.path().join("link");
    symlink(a.path().join("slot"), &path)?;
    assert!(a.do_run(&mut store, Operation::Sync).is_err());
    fs::remove_file(&path)?;
    fs::hard_link(a.path().join("slot"), &path)?;
    assert!(a.do_run(&mut store, Operation::Sync).is_err());
    fs::remove_file(&path)?;
    fs::write(a.path().join("SLOT"), b"x")?;
    assert!(a.do_run(&mut store, Operation::Sync).is_err());
    assert!(store.data.is_empty());
    fs::remove_file(a.path().join("SLOT"))?;
    a.do_run(&mut store, Operation::Sync)?;
    a.game = Uuid::new_v4();
    assert!(a.do_run(&mut store, Operation::Sync).is_err());
    for path in [
        "../escape",
        "/outside",
        "sub/missing-parent",
        "a//b",
        "bad\\name",
    ] {
        let data = serde_json::to_vec(
            &serde_json::json!({"entries":[{"path":path,"size":0,"chunks":[]}]}),
        )?;
        let id = publish(&mut store, game, "trees", &data)?;
        assert!(payload::Tree::fetch(&mut store, game, &id, 0).is_err());
    }
    Ok(())
}

#[test]
fn activity_excludes_self_expired_stopped_and_future_hints() -> Result<()> {
    let game = Uuid::new_v4();
    let a = Client::new(game)?;
    let b = Client::new(game)?;
    let mut store = Memory::default();
    heartbeat(&mut store, game, &a.device, 100, true)?;
    heartbeat(&mut store, game, &b.device, 100, true)?;
    assert_eq!(
        active_devices(&mut store, game, a.device.id, 101)?,
        vec![b.device.clone()]
    );
    for now in [50, 90_100] {
        assert!(active_devices(&mut store, game, a.device.id, now)?.is_empty());
    }
    heartbeat(&mut store, game, &b.device, 105, false)?;
    assert!(active_devices(&mut store, game, a.device.id, 110)?.is_empty());
    assert!(games(&mut store)?.is_empty());
    Ok(())
}

#[test]
fn change_in_last_chunk_transfers_only_the_changed_range() -> Result<()> {
    let game = Uuid::new_v4();
    let mut a = Client::new(game)?;
    let mut b = Client::new(game)?;
    let mut store = Memory::default();
    a.write("")?;
    let mut file = vec![7; BLOCK + 1];
    fs::write(a.path().join("slot"), &file)?;
    a.do_run(&mut store, Operation::Sync)?;
    b.do_run(&mut store, Operation::Sync)?;
    assert_eq!(store.puts, 2);
    file[BLOCK] = 9;
    fs::write(a.path().join("slot"), &file)?;
    a.do_run(&mut store, Operation::Upload)?;
    assert_eq!(store.puts, 3);
    store.downloads = 0;
    b.do_run(&mut store, Operation::Sync)?;
    assert_eq!(store.downloads, 1);
    assert_eq!(fs::read(b.path().join("slot"))?, file);
    Ok(())
}

#[test]
fn local_change_during_upload_cannot_publish_a_stale_capture() -> Result<()> {
    let game = Uuid::new_v4();
    let mut a = Client::new(game)?;
    let mut store = Memory::default();
    a.write("before")?;
    let output = a._root.path().join("output");
    let error = run(
        &mut store,
        Request {
            game,
            device: &a.device,
            local: a.local.as_deref(),
            output: &output,
            base: None,
            operation: Operation::Sync,
            now_ms: 20,
        },
        &Cancellation::default(),
        |_, _| {
            fs::write(a.path().join("slot"), b"after").unwrap();
        },
    )
    .unwrap_err();
    assert_eq!(crate::issue(&error), SaveIssue::Changed);
    assert!(games(&mut store)?.is_empty());
    Ok(())
}

#[test]
fn long_offline_client_can_fast_forward_but_not_replace_newer_data() -> Result<()> {
    let game = Uuid::new_v4();
    let mut a = Client::new(game)?;
    let mut b = Client::new(game)?;
    let mut store = Memory::default();
    a.write("base")?;
    a.do_run(&mut store, Operation::Sync)?;
    b.do_run(&mut store, Operation::Sync)?;
    b.launch()?;
    let old = b.base.clone();
    for n in 1..=20 {
        a.now = 100 - n;
        a.write(&format!("save-{n}"))?;
        a.do_run(&mut store, Operation::Upload)?;
    }
    assert_eq!(
        b.do_run(&mut store, Operation::Sync)?.status,
        Status::Downloaded
    );
    assert_eq!(fs::read(b.path().join("slot"))?, b"save-20");
    b.base = old;
    b.write("offline progress")?;
    let fork = b.do_run(&mut store, Operation::Upload)?;
    assert_eq!(fork.status, Status::Conflict);
    assert_eq!(fork.heads.len(), 2);
    Ok(())
}

fn fill(store: &mut Memory, game: Uuid, kind: &str, count: usize) {
    for i in 0..count {
        store
            .data
            .insert(key(game, kind, &format!("{i:064x}")).to_vec(), Vec::new());
    }
}

#[test]
fn directory_capacity_is_checked_before_the_first_payload_write() -> Result<()> {
    let game = Uuid::new_v4();
    for (kind, extra) in [("chunks", 32_765), ("trees", 32_767)] {
        let mut store = Memory::default();
        let mut a = Client::new(game)?;
        a.write("old")?;
        a.do_run(&mut store, Operation::Sync)?;
        fill(&mut store, game, kind, extra);
        let before = store.data.len();
        a.write("new")?;
        fs::write(a.path().join("slot2"), "2")?;
        fs::write(a.path().join("slot3"), "3")?;
        let result = a.do_run(&mut store, Operation::Upload);
        assert!(result.is_err(), "{kind} must reject new objects");
        assert_eq!(crate::issue(&result.unwrap_err()), SaveIssue::Limit);
        assert_eq!(store.data.len(), before);
        let mut b = Client::new(game)?;
        assert_eq!(
            b.do_run(&mut store, Operation::Sync)?.status,
            Status::Downloaded
        );
        assert_eq!(fs::read(b.path().join("slot"))?, b"old");
    }
    Ok(())
}

#[test]
fn reserve_counts_unique_missing_objects_and_allows_reuse_at_capacity() -> Result<()> {
    let game = Uuid::new_v4();
    let mut store = Memory::default();
    let mut a = Client::new(game)?;
    a.write("first")?;
    a.do_run(&mut store, Operation::Sync)?;
    fill(&mut store, game, "chunks", APPEND_LIMIT - 2);
    fill(&mut store, game, "trees", APPEND_LIMIT - 2);
    a.write("second")?;
    fs::write(a.path().join("copy"), "second")?;
    assert_eq!(
        a.do_run(&mut store, Operation::Upload)?.status,
        Status::Uploaded
    );
    assert_eq!(store.puts, 2);
    // Return to an earlier complete set. Both namespaces are at their
    // append cutoff but the version directory still has room.
    a.write("first")?;
    fs::remove_file(a.path().join("copy"))?;
    assert_eq!(
        a.do_run(&mut store, Operation::Upload)?.status,
        Status::Uploaded
    );
    assert_eq!(store.puts, 2);
    a.write("third")?;
    assert_eq!(
        crate::issue(&a.do_run(&mut store, Operation::Upload).unwrap_err()),
        SaveIssue::Limit
    );
    Ok(())
}

#[test]
fn version_capacity_keeps_old_heads_readable_and_reserves_both_decision_records() -> Result<()> {
    let game = Uuid::new_v4();
    let mut store = Memory::default();
    let mut a = Client::new(game)?;
    a.write("remote")?;
    let original = a.do_run(&mut store, Operation::Sync)?;
    let mut id = original.heads[0].id.clone();
    let mut record: history::Commit =
        serde_json::from_slice(&store.data[key(game, "versions", &id).as_slice()])?;
    // A real hash-linked chain, one slot below the append cutoff.
    for _ in 1..APPEND_LIMIT - 1 {
        record.parents = vec![id];
        let data = serde_json::to_vec(&record)?;
        id = digest(&data);
        store.data.insert(key(game, "versions", &id).to_vec(), data);
    }
    let mut b = Client::new(game)?;
    b.write("local")?;
    let ticket = Ticket {
        game,
        device: b.device.id,
        heads: vec![id.clone()],
        base: None,
        local: launch_base(game, b.local.as_deref(), None, &Cancellation::default())?
            .start
            .tree,
    };
    let before = store.data.len();
    let result = b.do_run(
        &mut store,
        Operation::Choose {
            ticket,
            version: None,
        },
    );
    assert_eq!(crate::issue(&result.unwrap_err()), SaveIssue::Limit);
    assert_eq!(store.data.len(), before);
    record.parents = vec![id];
    let data = serde_json::to_vec(&record)?;
    store
        .data
        .insert(key(game, "versions", &digest(&data)).to_vec(), data);
    let mut c = Client::new(game)?;
    assert_eq!(
        c.do_run(&mut store, Operation::Sync)?.status,
        Status::Downloaded
    );
    assert_eq!(fs::read(c.path().join("slot"))?, b"remote");
    c.write("next")?;
    assert_eq!(
        crate::issue(&c.do_run(&mut store, Operation::Upload).unwrap_err()),
        SaveIssue::Limit
    );
    assert_eq!(store.puts, 1);
    Ok(())
}

#[test]
fn launch_baseline_tracks_the_actual_tree_and_empty_is_not_absent() -> Result<()> {
    let game = Uuid::new_v4();
    let mut a = Client::new(game)?;
    a.launch()?;
    assert_eq!(a.base.as_ref().unwrap().game(), game);
    assert!(!a.base.as_ref().unwrap().has_tree());
    a.write("")?;
    fs::remove_file(a.path().join("slot"))?;
    a.launch()?;
    assert!(a.base.as_ref().unwrap().has_tree());
    a.local = None;
    a.launch()?;
    assert!(!a.base.as_ref().unwrap().has_tree());
    Ok(())
}

#[test]
fn root_and_device_directories_stop_growing_while_existing_hints_can_refresh() -> Result<()> {
    let game = Uuid::new_v4();
    let mut a = Client::new(game)?;
    let mut store = Memory::default();
    for i in 1..=APPEND_LIMIT {
        store.data.insert(
            namespace(Uuid::from_u128(i as u128), "trees").to_vec(),
            Vec::new(),
        );
    }
    a.write("new")?;
    assert_eq!(
        crate::issue(&a.do_run(&mut store, Operation::Sync).unwrap_err()),
        SaveIssue::Limit
    );
    assert!(heartbeat(&mut store, game, &a.device, 42, true).is_err());
    let game = Uuid::from_u128(1);
    heartbeat(&mut store, game, &a.device, 42, true)?;
    assert!(store
        .data
        .contains_key(key(game, "leases", &a.device.id.simple().to_string()).as_slice()));
    fill(&mut store, game, LEASES, MAX_DEVICES - 1);
    heartbeat(&mut store, game, &a.device, 43, false)?;
    let other = Client::new(game)?;
    assert!(heartbeat(&mut store, game, &other.device, 44, true).is_err());
    Ok(())
}

#[test]
fn competing_writer_during_a_large_batch_stops_before_final_publication() -> Result<()> {
    let mut store = Memory {
        competing_chunks: true,
        ..Default::default()
    };
    let game = Uuid::new_v4();
    let mut a = Client::new(game)?;
    a.write("first")?;
    for i in 0..128 {
        fs::write(a.path().join(i.to_string()), format!("slot-{i}"))?;
    }
    assert_eq!(
        crate::issue(&a.do_run(&mut store, Operation::Upload).unwrap_err()),
        SaveIssue::Limit
    );
    assert_eq!(store.puts, 128);
    assert!(store.list(&namespace(game, "trees"))?.is_empty());
    assert!(store.list(&namespace(game, "versions"))?.is_empty());
    Ok(())
}

#[test]
fn invalid_resolution_cannot_invent_a_deletion_or_replace_a_parent() -> Result<()> {
    let game = Uuid::new_v4();
    let mut a = Client::new(game)?;
    let mut store = Memory::default();
    a.write("good")?;
    let root = a.do_run(&mut store, Operation::Sync)?;
    let fake = history::Commit {
        game,
        device: a.device.clone(),
        parents: vec![root.heads[0].id.clone()],
        tree: None,
        bytes: 0,
        start: None,
        time_ms: 101,
        kind: history::Kind::Resolve,
    };
    publish(&mut store, game, "versions", &serde_json::to_vec(&fake)?)?;
    assert!(a.do_run(&mut store, Operation::Sync).is_err());
    assert_eq!(fs::read(a.path().join("slot"))?, b"good");
    Ok(())
}

#[test]
fn uncertain_choice_rechecks_each_grant_and_never_replays_a_decision() -> Result<()> {
    let game = Uuid::new_v4();
    let mut store = Memory::default();
    let mut a = Client::new(game)?;
    let mut b = Client::new(game)?;
    a.write("remote")?;
    a.do_run(&mut store, Operation::Upload)?;
    b.write("local")?;
    let conflict = b.do_run(&mut store, Operation::Inspect)?;
    let choose = Operation::Choose {
        ticket: conflict.ticket,
        version: Some(conflict.heads[0].id.clone()),
    };
    // A protective save succeeds, then the second grant is withdrawn.
    let mut denied = store.clone();
    denied.refuse = Some(3);
    assert!(b.do_run(&mut denied, choose.clone()).is_err());
    assert_eq!(denied.proofs.len(), 3);
    assert_eq!(denied.list(&namespace(game, "versions"))?.len(), 2);
    for proof in std::mem::take(&mut denied.proofs).into_iter().skip(1) {
        assert_eq!(b.inspect_lost(&mut denied, &proof)?.status, Status::Stale);
    }
    let original = b.local.clone();
    let merged = b.do_run(&mut store, choose)?;
    assert_eq!(merged.status, Status::Downloaded);
    let applied = b.local.clone();
    let commit = store.proofs.last().unwrap().clone();
    let apply = CommitProof::apply(&merged, [1; 32], true)?;
    b.base = None;
    b.local = original;
    assert_eq!(b.inspect_lost(&mut store, &commit)?.status, Status::Stale);
    assert_eq!(b.inspect_lost(&mut store, &apply)?.status, Status::Stale);
    assert_eq!(fs::read(b.path().join("slot"))?, b"local");
    b.local = applied;
    let recovered = b.inspect_lost(&mut store, &apply)?;
    assert_eq!(recovered.status, Status::Current);
    assert_eq!(recovered.base, merged.base);
    b.base = recovered.base;
    let prior = merged.undo.iter().find(|v| v.device == b.device).unwrap();
    let undone = b.do_run(
        &mut store,
        Operation::Undo {
            ticket: merged.ticket,
            version: prior.id.clone(),
        },
    )?;
    let undo = CommitProof::apply(&undone, [1; 32], true)?;
    assert_eq!(b.inspect_lost(&mut store, &undo)?.status, Status::Current);
    b.write("new local")?;
    assert_eq!(b.inspect_lost(&mut store, &undo)?.status, Status::Stale);
    a.write("new remote")?;
    a.do_run(&mut store, Operation::Upload)?;
    assert_eq!(b.inspect_lost(&mut store, &undo)?.status, Status::Stale);
    assert_eq!(fs::read(b.path().join("slot"))?, b"new local");
    Ok(())
}

#[test]
fn tombstone_verification_requires_absence_not_a_valid_empty_tree() -> Result<()> {
    let mut store = Memory::default();
    let mut a = Client::new(Uuid::new_v4())?;
    a.write("old")?;
    let sync = a.do_run(&mut store, Operation::Upload)?;
    let old = a.local.clone();
    let deleted = a.do_run(
        &mut store,
        Operation::Delete {
            ticket: sync.ticket,
        },
    )?;
    let apply = CommitProof::apply(&deleted, [1; 32], true)?;
    assert!(apply.has_tree_at([1; 32]));
    assert!(!apply.has_tree_at([2; 32]));
    let publication = store.proofs.last().unwrap().clone();
    a.base = sync.base;
    for proof in [publication, apply] {
        a.local = None;
        assert_eq!(a.inspect_lost(&mut store, &proof)?.status, Status::Current);
        a.local = old.clone();
        if a.path().join("slot").exists() {
            fs::remove_file(a.path().join("slot"))?;
        }
        assert_eq!(a.inspect_lost(&mut store, &proof)?.status, Status::Stale);
    }
    Ok(())
}

#[test]
fn interrupted_choice_does_not_replace_its_only_remote_candidate() -> Result<()> {
    let mut peer = Client::new(Uuid::new_v4())?;
    let mut store = Memory::default();
    peer.write("remote")?;
    let initial = peer.do_run(&mut store, Operation::Upload)?;
    let old = initial.heads[0].id.clone();
    peer.write("local")?;
    let prior = peer.do_run(&mut store, Operation::Inspect)?;
    assert_eq!(prior.status, Status::Ahead);
    // Interrupted before the backup, after its put, or after the next grant
    // but before the resolution put. Proofs all round-trip via serde.
    for phase in 0..3 {
        let mut interrupted = store.clone();
        interrupted.fail = (phase == 0).then(|| "versions".into());
        interrupted.lost = phase == 1;
        interrupted.refuse = (phase == 2).then_some(3);
        let choice = Operation::Choose {
            ticket: prior.ticket.clone(),
            version: Some(old.clone()),
        };
        assert!(peer.do_run(&mut interrupted, choice).is_err());
        let proof = interrupted.proofs.last().unwrap().clone();
        assert_eq!(
            proof.protection.as_ref().unwrap().selected.as_ref(),
            Some(&old)
        );
        let check = peer.inspect_lost(&mut interrupted, &proof)?;
        assert_eq!(check.status, Status::Stale);
        assert!(check.heads.iter().any(|v| v.id == old));
        assert_eq!(check, peer.inspect_lost(&mut interrupted, &proof)?);
        assert_eq!(fs::read(peer.path().join("slot"))?, b"local");
        interrupted.fail = None;
        interrupted.refuse = None;
        let output = peer._root.path().join(format!("output-{phase}"));
        let choose = |ticket| Request {
            game: peer.game,
            device: &peer.device,
            now_ms: peer.now + 1,
            local: peer.local.as_deref(),
            output: &output,
            base: peer.base.as_ref(),
            operation: Operation::Choose {
                ticket,
                version: Some(old.clone()),
            },
        };
        let cancel = Cancellation::default();
        let before = interrupted.proofs.len();
        if phase != 0 {
            // The now-hidden ancestor is only available with the original proof.
            assert_eq!(
                run(
                    &mut interrupted,
                    choose(check.ticket.clone()),
                    &cancel,
                    |_, _| {}
                )?
                .status,
                Status::Stale
            );
            assert_eq!(
                confirm_choice(
                    &mut interrupted,
                    choose(prior.ticket.clone()),
                    &proof,
                    &cancel,
                    |_, _| {}
                )?
                .status,
                Status::Stale
            );
            assert_eq!(before, interrupted.proofs.len());
            assert!(!output.exists());
        }
        let resolved = confirm_choice(
            &mut interrupted,
            choose(check.ticket),
            &proof,
            &cancel,
            |_, _| {},
        )?;
        assert_eq!(resolved.status, Status::Downloaded);
        assert_eq!(fs::read(output.join("slot"))?, b"remote");
        assert_eq!(fs::read(peer.path().join("slot"))?, b"local");
        assert_eq!(
            interrupted.list(&namespace(peer.game, "versions"))?.len(),
            3
        );
        assert_eq!(resolved.undo.len(), 2);
    }
    Ok(())
}
