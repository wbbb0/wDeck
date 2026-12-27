use super::*;
use crate::{issue, Clearance, SaveBase, SaveRoots};
use std::fs;
use tempfile::TempDir;

struct Game {
    store_path: PathBuf,
    roots: SaveRoots,
    choice: Vec<SaveSelection>,
    clearance: Clearance,
    origin: RootIdentity,
    id: Uuid,
}

impl Game {
    fn new(parent: &Path, label: &str) -> Result<Self> {
        let game = parent.join(label);
        fs::create_dir_all(game.join("save"))?;
        fs::write(game.join("start.exe"), b"test executable")?;
        Ok(Self {
            origin: RootIdentity::capture(&game)?,
            roots: SaveRoots {
                emulator: None,
                game: game.clone(),
                entry_dir: None,
                prefix: None,
            },
            store_path: parent.join(format!("{label}-vault")),
            choice: vec![SaveSelection {
                base: SaveBase::Game,
                relative: "save".into(),
            }],
            clearance: Clearance {
                entry: game.join("start.exe"),
                protected: Vec::new(),
            },
            id: Uuid::new_v4(),
        })
    }

    fn store(&self) -> Result<SaveStore> {
        SaveStore::open(&self.store_path)
    }

    fn scope(&self) -> Scope<'_> {
        Scope {
            roots: &self.roots,
            selected: &self.choice,
            clearance: Some(&self.clearance),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.roots.game.join("save").join(name)
    }

    fn export(&self, destination: &Path, sync: Option<Uuid>) -> Result<PathBuf> {
        let store = self.store()?;
        let cancel = Cancellation::default();
        let mut directory = if sync.is_some() {
            Directory::sync(destination, &[], &cancel)?
        } else {
            Directory::export(destination, &[], &cancel)?
        };
        if let Some(marker) = sync {
            directory.initialize(marker, &cancel)?;
        }
        let review =
            store.review_export(self.id, &self.scope(), Some(&self.origin), sync, &cancel)?;
        let outgoing = store.prepare_export(
            &self.scope(),
            Some(&self.origin),
            &review,
            ("示例游戏", "来源设备"),
            sync,
            &cancel,
        )?;
        let name = store.publish_exchange(directory, outgoing, &[], &cancel)?;
        Ok(destination.join(name))
    }

    fn review(&self, package: &Path) -> Result<ImportReview> {
        let store = self.store()?;
        let cancel = Cancellation::default();
        let incoming = store.read_save_package(package, &[], &cancel)?;
        store.review_import(
            self.id,
            &self.scope(),
            Some(&self.origin),
            incoming,
            &cancel,
        )
    }
}

#[test]
fn separate_install_ids_receive_without_writing_live_files_and_restore_with_current_proof(
) -> Result<()> {
    let tmp = TempDir::new()?;
    let a = Game::new(tmp.path(), "a")?;
    let b = Game::new(tmp.path(), "b")?;
    let export = tmp.path().join("export");
    fs::create_dir(&export)?;
    fs::write(a.path("slot.sav"), b"source")?;
    fs::write(a.path("new.sav"), b"source additional")?;
    fs::write(b.path("slot.sav"), b"local")?;
    fs::write(b.path("local.sav"), b"local additional")?;
    let path = a.export(&export, None)?;
    let reviewed = b.review(&path)?;
    assert_eq!(reviewed.package().source().install, a.id);
    assert_ne!(a.id, b.id);
    let store = b.store()?;
    let cancel = Cancellation::default();
    let result = store.confirm_import(b.id, &b.scope(), Some(&b.origin), &reviewed, &cancel)?;
    let receipt = result.snapshot.unwrap();
    assert_eq!(receipt.install, b.id);
    assert_eq!(fs::read(b.path("slot.sav"))?, b"local");
    assert!(!b.path("new.sav").exists());
    assert!(SaveStore::latest_backup(&b.store_path, b.id)?.is_none());
    {
        let lock = store.lock_for(b.id, &b.roots, Some(&b.origin))?;
        let error = store
            .restore(&lock, &b.roots, receipt.id, &cancel)
            .unwrap_err();
        assert_eq!(issue(&error), SaveIssue::UnsafePath);
        let ordinary = store.review_snapshot(&lock, receipt.id)?;
        let error = store
            .restore_reviewed(&lock, &b.roots, &ordinary, &cancel)
            .unwrap_err();
        assert_eq!(issue(&error), SaveIssue::UnsafePath);
    }

    let review = store.review_received(b.id, &b.scope(), Some(&b.origin), receipt.id, &cancel)?;
    fs::write(b.path("slot.sav"), b"external")?;
    let error = store
        .restore_received(b.id, &b.scope(), Some(&b.origin), &review, &cancel)
        .unwrap_err();
    assert_eq!(issue(&error), SaveIssue::Changed);
    assert_eq!(fs::read(b.path("slot.sav"))?, b"external");
    assert!(!b.path("new.sav").exists());
    let review = store.review_received(b.id, &b.scope(), Some(&b.origin), receipt.id, &cancel)?;
    store.restore_received(b.id, &b.scope(), Some(&b.origin), &review, &cancel)?;
    assert_eq!(fs::read(b.path("slot.sav"))?, b"source");
    assert_eq!(fs::read(b.path("new.sav"))?, b"source additional");
    assert_eq!(fs::read(b.path("local.sav"))?, b"local additional");
    let lock = store.lock_for(b.id, &b.roots, Some(&b.origin))?;
    let back = store
        .list(&lock)?
        .into_iter()
        .find(|s| s.kind == SnapshotKind::BeforeRestore)
        .unwrap();
    store.restore(&lock, &b.roots, back.id, &cancel)?;
    assert_eq!(fs::read(b.path("slot.sav"))?, b"external");
    assert!(!b.path("new.sav").exists());
    Ok(())
}

#[test]
fn divergent_versions_exchange_both_directions_and_manual_file_cannot_replay_old_generation(
) -> Result<()> {
    let tmp = TempDir::new()?;
    let a = Game::new(tmp.path(), "alpha")?;
    let b = Game::new(tmp.path(), "beta")?;
    let shared = tmp.path().join("directory");
    fs::create_dir(&shared)?;
    fs::write(a.path("slot.sav"), b"initial")?;
    fs::write(b.path("slot.sav"), b"initial")?;
    let cancel = Cancellation::default();
    let sa = a.store()?;
    let sb = b.store()?;
    let initial = sa.sync_directory(a.id, &shared, &[], &cancel)?;
    let old = a.export(&shared, Some(initial.id))?;
    let receive_from = |target: &Game, store: &SaveStore| -> Result<(ImportReview, Uuid)> {
        let dir = store.sync_directory(target.id, &shared, &[], &cancel)?;
        let package = store.read_sync_package(&dir, 0, &[], &cancel)?;
        Ok((
            store.review_import(
                target.id,
                &target.scope(),
                Some(&target.origin),
                package,
                &cancel,
            )?,
            dir.id,
        ))
    };
    let (first, channel) = receive_from(&b, &sb)?;
    assert_eq!(first.comparison, Some(Comparison::Equal));
    assert!(first.needs_pairing());
    sb.confirm_import(b.id, &b.scope(), Some(&b.origin), &first, &cancel)?;
    b.export(&shared, Some(channel))?;
    let (first, _) = receive_from(&a, &sa)?;
    assert_eq!(first.comparison, Some(Comparison::Equal));
    sa.confirm_import(a.id, &a.scope(), Some(&a.origin), &first, &cancel)?;

    fs::write(a.path("slot.sav"), b"progress A")?;
    fs::write(b.path("slot.sav"), b"progress B")?;
    a.export(&shared, Some(channel))?;
    b.export(&shared, Some(channel))?;
    let (review, _) = receive_from(&b, &sb)?;
    assert_eq!(review.comparison, Some(Comparison::BothChanged));
    let accepted = sb.confirm_import(b.id, &b.scope(), Some(&b.origin), &review, &cancel)?;
    assert!(accepted.snapshot.is_some());
    let (review, _) = receive_from(&a, &sa)?;
    assert_eq!(review.comparison, Some(Comparison::BothChanged));
    assert!(sa
        .confirm_import(a.id, &a.scope(), Some(&a.origin), &review, &cancel)?
        .snapshot
        .is_some());
    assert_eq!(fs::read(a.path("slot.sav"))?, b"progress A");
    assert_eq!(fs::read(b.path("slot.sav"))?, b"progress B");
    assert!(matches!(b.review(&old), Err(error) if issue(&error) == SaveIssue::Changed));

    let (review, _) = receive_from(&b, &sb)?;
    assert_eq!(review.existing_snapshot(), accepted.snapshot.map(|s| s.id));
    assert!(
        sb.confirm_import(b.id, &b.scope(), Some(&b.origin), &review, &cancel)?
            .already_received
    );
    Ok(())
}

#[test]
fn paths_reject_symlinks_and_exec_files_and_map_prefix_user_from_local_selection() -> Result<()> {
    let tmp = TempDir::new()?;
    let mut a = Game::new(tmp.path(), "alpha")?;
    let mut b = Game::new(tmp.path(), "beta")?;
    let export = tmp.path().join("export");
    fs::create_dir(&export)?;
    fs::write(a.path("loader.exe"), b"unsafe")?;
    assert!(
        matches!(a.export(&export, None), Err(error) if issue(&error) == SaveIssue::UnsafePath)
    );
    fs::remove_file(a.path("loader.exe"))?;
    std::os::unix::fs::symlink(b.roots.game.join("start.exe"), a.path("foreign.sav"))?;
    assert!(
        matches!(a.export(&export, None), Err(error) if issue(&error) == SaveIssue::UnsafePath)
    );
    for (game, user) in [(&mut a, "vendorA"), (&mut b, "vendorB")] {
        let prefix = game.store_path.with_extension("pfx");
        let selected = PathBuf::from(format!("drive_c/users/{user}/Documents/Title"));
        fs::create_dir_all(prefix.join(&selected))?;
        fs::write(
            prefix.join(&selected).join("slot.sav"),
            b"selected progress",
        )?;
        game.choice = vec![SaveSelection {
            base: SaveBase::Prefix,
            relative: selected,
        }];
        game.roots.prefix = Some(prefix);
    }
    let path = a.export(&export, None)?;
    let review = b.review(&path)?;
    assert!(!fs::read(&path)?
        .windows(7)
        .any(|window| window == b"vendorA"));
    assert_eq!(
        review.targets()[0].relative,
        PathBuf::from("drive_c/users/vendorB/Documents/Title/slot.sav")
    );
    let local = b.roots.prefix.as_ref().unwrap().join(&b.choice[0].relative);
    fs::remove_file(local.join("slot.sav"))?;
    fs::remove_dir(local)?;
    assert!(matches!(b.review(&path), Err(error) if issue(&error) == SaveIssue::UnsafePath));
    Ok(())
}

#[test]
fn published_version_reuse_refuses_changed_local_data() -> Result<()> {
    let tmp = TempDir::new()?;
    let game = Game::new(tmp.path(), "sample")?;
    let shared = tmp.path().join("shared");
    fs::create_dir(&shared)?;
    fs::write(game.path("slot.sav"), b"reviewed")?;
    let cancel = Cancellation::default();
    let store = game.store()?;
    let dir = store.sync_directory(game.id, &shared, &[], &cancel)?;
    let path = game.export(&shared, Some(dir.id))?;
    let directory = Directory::sync(&shared, &[], &cancel)?;
    let review = store.review_export(
        game.id,
        &game.scope(),
        Some(&game.origin),
        Some(dir.id),
        &cancel,
    )?;
    let reusable = store.reuse_publication(
        &directory,
        &review,
        &game.scope(),
        Some(&game.origin),
        &cancel,
    )?;
    assert_eq!(
        path.file_name().and_then(std::ffi::OsStr::to_str),
        reusable.as_deref()
    );
    fs::write(game.path("slot.sav"), b"became a different save")?;
    let stale = store.reuse_publication(
        &directory,
        &review,
        &game.scope(),
        Some(&game.origin),
        &cancel,
    );
    assert!(matches!(stale, Err(error) if issue(&error) == SaveIssue::Changed));
    assert_eq!(directory.list(&cancel)?.len(), 1);
    Ok(())
}

#[test]
fn proton_wire_depth_is_checked_after_mapping_and_custom_store_limits_apply_before_commit(
) -> Result<()> {
    let tmp = TempDir::new()?;
    let mut game = Game::new(tmp.path(), "local")?;
    let prefix = tmp.path().join("prefix");
    let selected = PathBuf::from("drive_c/users/localuser/Documents/Game");
    fs::create_dir_all(prefix.join(&selected))?;
    game.roots.prefix = Some(prefix);
    game.choice = vec![SaveSelection {
        base: SaveBase::Prefix,
        relative: selected,
    }];
    let source = tmp.path().join("data");
    fs::write(&source, b"x")?;
    let cancel = Cancellation::default();
    let plain = game.store()?;
    let restricted = SaveStore::open_with_limits(
        &game.store_path,
        crate::SaveLimits {
            max_depth: 47,
            ..Default::default()
        },
    )?;
    let byte_limited = SaveStore::open_with_limits(
        &game.store_path,
        crate::SaveLimits {
            max_bytes: 1,
            ..Default::default()
        },
    )?;
    let wire = |depth: usize, output: &Path| -> Result<()> {
        let target = Target {
            area: Area::Documents,
            path: std::iter::once("Game")
                .chain(std::iter::repeat_n("d", depth - 2))
                .chain(std::iter::once("slot.sav"))
                .collect(),
        };
        let content =
            snapshot::transfer(fs::File::open(&source)?, None, format::MAX_BYTES, &cancel)?;
        let mut file = fs::File::create(output)?;
        format::write(
            &mut file,
            &Header {
                id: Uuid::new_v4(),
                source: Source {
                    origin: Uuid::new_v4(),
                    install: Uuid::new_v4(),
                    device: "源".into(),
                    game: "游戏".into(),
                },
                time: 0,
                generation: None,
                selections: vec![Target {
                    area: Area::Documents,
                    path: "Game".into(),
                }],
                entries: vec![format::Entry { target, content }],
            },
            |_| Ok(fs::File::open(&source)?),
            &cancel,
        )?;
        Ok(())
    };
    let package = tmp.path().join("safe.wdsave");
    wire(44, &package)?;
    let staged = plain.read_save_package(&package, &[], &cancel)?;
    let review =
        plain.review_import(game.id, &game.scope(), Some(&game.origin), staged, &cancel)?;
    assert_eq!(review.targets()[0].relative.components().count(), 48);
    let rejected =
        restricted.confirm_import(game.id, &game.scope(), Some(&game.origin), &review, &cancel);
    assert!(matches!(rejected, Err(error) if issue(&error) == SaveIssue::Limit));

    wire(45, &package)?;
    let rejected = game.review(&package);
    assert!(matches!(rejected, Err(error) if issue(&error) == SaveIssue::Limit));

    fs::write(&source, b"xy")?;
    wire(44, &package)?;
    let staged = byte_limited.read_save_package(&package, &[], &cancel)?;
    let rejected =
        byte_limited.review_import(game.id, &game.scope(), Some(&game.origin), staged, &cancel);
    assert!(matches!(rejected, Err(error) if issue(&error) == SaveIssue::Limit));
    assert!(plain.list(&plain.lock(game.id)?)?.is_empty());
    Ok(())
}

#[test]
fn unlink_repairs_interrupted_sync_receipt_without_restoring_pair_or_accepting_replays(
) -> Result<()> {
    let tmp = TempDir::new()?;
    let from = Game::new(tmp.path(), "source")?;
    let to = Game::new(tmp.path(), "receiver")?;
    let location = tmp.path().join("transfer");
    fs::create_dir(&location)?;
    fs::write(from.path("slot.sav"), b"older version")?;
    let cancel = Cancellation::default();
    let source = from.store()?;
    let local = to.store()?;
    let directory = source.sync_directory(from.id, &location, &[], &cancel)?;
    let old = from.export(&location, Some(directory.id))?;
    fs::write(from.path("slot.sav"), b"newer version")?;
    from.export(&location, Some(directory.id))?;

    let dir = local.sync_directory(to.id, &location, &[], &cancel)?;
    let package = local.read_sync_package(&dir, 0, &[], &cancel)?;
    let review = local.review_import(to.id, &to.scope(), Some(&to.origin), package, &cancel)?;
    let (_, pair) = review.association_change().unwrap();
    assert_eq!(pair.directory, directory.id);
    assert_eq!(pair.install, from.id);
    let old_state = {
        let lock = local.lock(to.id)?;
        State::open(&local, &lock)?
    };
    let snapshot = local
        .confirm_import(to.id, &to.scope(), Some(&to.origin), &review, &cancel)?
        .snapshot
        .unwrap();
    {
        let lock = local.lock(to.id)?;
        let state = State::open(&local, &lock)?;
        let receipt = state
            .check(
                &review.incoming.package.header,
                review.incoming.package.fingerprint,
            )?
            .unwrap()
            .clone();
        let mut interrupted = old_state;
        interrupted.pending = Some(receipt);
        interrupted.pending_pair = review.paired.clone();
        interrupted.save(&lock)?;
    }
    assert!(local.unlink_sync_source(to.id)?);
    {
        let lock = local.lock(to.id)?;
        let state = State::open(&local, &lock)?;
        assert!(state.pending.is_none() && state.pair.is_none());
        assert_eq!(local.list(&lock)?[0].id, snapshot.id);
    }
    assert!(matches!(to.review(&old), Err(error) if issue(&error) == SaveIssue::Changed));

    let mut alternate = review.incoming.package.header.clone();
    // Use a distinct receipt so only the generation high-water mark can reject it.
    alternate.id = Uuid::new_v4();
    alternate.source.device = "修改了标签的同代包".into();
    let modified = tmp.path().join("alternate.wdsave");
    format::write(
        &mut fs::File::create(&modified)?,
        &alternate,
        |_| Ok(fs::File::open(from.path("slot.sav"))?),
        &cancel,
    )?;
    assert!(matches!(to.review(&modified), Err(error) if issue(&error) == SaveIssue::Changed));
    Ok(())
}

#[test]
fn published_receive_recovers_before_new_receipt_and_tampering_leaves_live_saves() -> Result<()> {
    let tmp = TempDir::new()?;
    let a = Game::new(tmp.path(), "a")?;
    let b = Game::new(tmp.path(), "b")?;
    let directory = tmp.path().join("transfer");
    fs::create_dir(&directory)?;
    fs::write(a.path("progress"), b"clean")?;
    let path = a.export(&directory, None)?;
    let cancel = Cancellation::default();
    let store = b.store()?;
    let old_state = {
        let lock = store.lock(b.id)?;
        State::open(&store, &lock)?
    };
    let review = b.review(&path)?;
    let committed = store
        .confirm_import(b.id, &b.scope(), Some(&b.origin), &review, &cancel)?
        .snapshot
        .unwrap();
    {
        let lock = store.lock(b.id)?;
        let state = State::open(&store, &lock)?;
        let receipt = state
            .check(
                &review.incoming.package.header,
                review.incoming.package.fingerprint,
            )?
            .unwrap()
            .clone();
        let mut interrupted = old_state;
        interrupted.pending = Some(receipt);
        interrupted.save(&lock)?;
    }
    let lock = store.lock(b.id)?;
    assert!(store
        .list(&lock)?
        .iter()
        .any(|snapshot| snapshot.id == committed.id));
    assert!(State::open(&store, &lock)?.pending.is_none());
    drop(lock);
    fs::write(a.path("progress"), b"updated")?;
    let next = a.export(&directory, None)?;
    let new_review = b.review(&next)?;
    store.confirm_import(b.id, &b.scope(), Some(&b.origin), &new_review, &cancel)?;
    assert_eq!(b.review(&path)?.existing_snapshot(), Some(committed.id));
    let lock = store.lock(b.id)?;
    let retirement = store.review_retirement(&lock, Some(committed.id))?;
    let mut retired = Vec::new();
    store.retire_reviewed(&lock, &retirement, &mut retired, &cancel)?;
    assert_eq!(retired, vec![committed.id]);
    drop(lock);
    assert_eq!(b.review(&path)?.already_saved, Some(false));
    let mut damaged = fs::read(&path)?;
    let last = damaged.len() - 1;
    damaged[last] ^= 1;
    fs::write(&path, damaged)?;
    assert!(matches!(b.review(&path), Err(error) if issue(&error) == SaveIssue::InvalidSnapshot));
    assert!(!b.path("progress").exists());
    Ok(())
}
