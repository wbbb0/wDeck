use crate::snapshot::{
    blob_name, current_content, ensure_content, open_file, open_snapshot, read_record, transfer,
    write_record, Builder, Content, Entry, Manifest, Roots, RootsIdentity,
};
use crate::{
    check_cancel, fail, Cancellation, Failure, InstallGuard, RestoreOutcome, Result, SaveIssue,
    SaveRoots, SaveStore, SnapshotId, SnapshotKind,
};
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::io;
use uuid::Uuid;
use wdeck_storage::fs::{remove_child, Dir, Identity};

const ACTIVE: &str = "restore-active";
const INTENT: &str = "intent.json";
const DONE: &str = "done.json";
const SCRATCH_OWNER: &str = "owner.json";
const SWAP: &str = "swap";
const FALLBACK: &str = "fallback";

#[derive(Serialize, Deserialize)]
struct Intent {
    version: u32,
    operation: Uuid,
    installation: Uuid,
    next: SnapshotId,
    before: SnapshotId,
    roots: RootsIdentity,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
enum Done {
    Restored,
    RolledBack,
}

#[derive(Eq, PartialEq, Serialize, Deserialize)]
struct Owner {
    operation: Uuid,
    directory: Identity,
}

struct Operation {
    journal: Dir,
    intent: Intent,
    roots: Roots,
    next_dir: Dir,
    next: Manifest,
    before_dir: Dir,
    before: Manifest,
}

pub(crate) fn require_clean(lock: &InstallGuard) -> Result<()> {
    if needs_recovery(lock)? {
        return Err(fail(
            SaveIssue::RecoveryNeeded,
            "an interrupted save restore must be recovered first",
        ));
    }
    Ok(())
}

pub(crate) fn needs_recovery(lock: &InstallGuard) -> Result<bool> {
    Ok(lock.room.has_name(OsStr::new(ACTIVE))?)
}

fn begin(
    store: &SaveStore,
    lock: &InstallGuard,
    paths: &SaveRoots,
    next_id: SnapshotId,
    cancel: &Cancellation,
) -> Result<Operation> {
    require_clean(lock)?;
    let (next_dir, next) = open_snapshot(store, lock, next_id)?;
    let roots = Roots::open(paths, next.entries.iter().map(|entry| &entry.target))?;
    let identities = roots.identity()?;
    for (index, entry) in next.entries.iter().enumerate() {
        check_cancel(cancel)?;
        if let Some(content) = entry.content {
            ensure_content(&next_dir, index, content, cancel)?;
        }
    }
    let before_builder = Builder::open(lock)?;
    let mut remaining = store.limits.max_bytes;
    let mut entries = Vec::with_capacity(next.entries.len());
    for (index, entry) in next.entries.iter().enumerate() {
        check_cancel(cancel)?;
        let content = if let Some(file) = open_file(&roots, &entry.target)? {
            let content = before_builder.add(index, file, remaining, cancel)?;
            remaining -= content.bytes;
            Some(content)
        } else {
            None
        };
        entries.push(Entry {
            target: entry.target.clone(),
            content,
        });
    }
    for entry in &entries {
        if current_content(&roots, &entry.target, store.limits.max_bytes, cancel)? != entry.content
        {
            return Err(fail(
                SaveIssue::Changed,
                "current saves changed before restore",
            ));
        }
    }
    if Roots::open(paths, next.entries.iter().map(|entry| &entry.target))?.identity()? != identities
    {
        return Err(fail(SaveIssue::Changed, "save root changed before restore"));
    }
    check_cancel(cancel)?;
    let before = before_builder.commit(lock, SnapshotKind::BeforeRestore, entries, 0)?;
    let (before_dir, before) = open_snapshot(store, lock, before.id)?;
    let intent = Intent {
        version: 1,
        operation: Uuid::new_v4(),
        installation: lock.install,
        next: next_id,
        before: before.summary.id,
        roots: identities,
    };
    let temporary = format!(".intent-{}", intent.operation);
    let journal = lock.room.mkdir(OsStr::new(&temporary), 0o700)?;
    write_record(&journal, INTENT, &intent)?;
    lock.room
        .rename_noreplace(OsStr::new(&temporary), &lock.room, OsStr::new(ACTIVE))?;
    lock.room.sync()?;
    Ok(Operation {
        journal,
        intent,
        roots,
        next_dir,
        next,
        before_dir,
        before,
    })
}

fn load_operation(store: &SaveStore, lock: &InstallGuard, paths: &SaveRoots) -> Result<Operation> {
    let journal = lock.room.child(OsStr::new(ACTIVE))?;
    journal.check_private()?;
    let intent: Intent = read_record(&journal, INTENT)?;
    if intent.version != 1 || intent.installation != lock.install || intent.before == intent.next {
        return Err(fail(
            SaveIssue::InvalidSnapshot,
            "restore journal identity or version mismatch",
        ));
    }
    let (next_dir, next) = open_snapshot(store, lock, intent.next)?;
    let (before_dir, before) = open_snapshot(store, lock, intent.before)?;
    if before.summary.kind != SnapshotKind::BeforeRestore
        || next.entries.len() != before.entries.len()
        || next
            .entries
            .iter()
            .zip(&before.entries)
            .any(|(next, before)| next.target != before.target)
    {
        return Err(fail(
            SaveIssue::InvalidSnapshot,
            "restore journal targets do not match",
        ));
    }
    let roots = Roots::open(paths, next.entries.iter().map(|entry| &entry.target))?;
    if roots.identity()? != intent.roots {
        return Err(fail(
            SaveIssue::RecoveryNeeded,
            "restore roots are unavailable or have changed",
        ));
    }
    Ok(Operation {
        journal,
        intent,
        roots,
        next_dir,
        next,
        before_dir,
        before,
    })
}

fn scratch_name(operation: Uuid, index: usize) -> String {
    format!(".wdeck-save-{operation}-{index}")
}

fn open_scratch(parent: &Dir, operation: Uuid, index: usize, create: bool) -> Result<Option<Dir>> {
    let name = scratch_name(operation, index);
    let name = OsStr::new(&name);
    let directory = match parent.child(name) {
        Ok(directory) => directory,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if !create {
                return Ok(None);
            }
            let directory = parent.mkdir(name, 0o700)?;
            let owner = Owner {
                operation,
                directory: directory.identity()?,
            };
            write_record(&directory, SCRATCH_OWNER, &owner)?;
            parent.sync()?;
            return Ok(Some(directory));
        }
        Err(error) => return Err(error.into()),
    };
    directory.check_private()?;
    let owner = Owner {
        operation,
        directory: directory.identity()?,
    };
    if read_record::<Owner>(&directory, SCRATCH_OWNER)? != owner {
        return Err(fail(
            SaveIssue::RecoveryNeeded,
            "restore scratch directory ownership changed",
        ));
    }
    Ok(Some(directory))
}

fn at(directory: &Dir, name: &OsStr, limit: u64, cancel: &Cancellation) -> Result<Option<Content>> {
    match directory.read(name) {
        Ok(file) => Ok(Some(transfer(file, None, limit, cancel)?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn return_swapped(scratch: &Dir, name: &OsStr, parent: &Dir, destination: &OsStr) -> Result<()> {
    scratch.rename_exchange(name, parent, destination)?;
    parent.sync()?;
    scratch.sync()?;
    Ok(())
}

/// Install an owned staged file. The exchange keeps the previous bytes until
/// the entire operation is committed and lets us inspect the displaced file.
fn swap(
    scratch: &Dir,
    staged: &OsStr,
    parent: &Dir,
    destination: &OsStr,
    currents: (Option<Content>, Option<Content>),
    limit: u64,
    cancel: &Cancellation,
) -> Result<()> {
    let (expected, desired) = currents;
    if at(parent, destination, limit, cancel)? != expected {
        return Err(fail(
            SaveIssue::Changed,
            "save changed immediately before restore",
        ));
    }
    match (expected, desired) {
        (None, Some(_)) => scratch.rename_noreplace(staged, parent, destination)?,
        (Some(_), None) => {
            parent.rename_noreplace(destination, scratch, staged)?;
            let previous = at(scratch, staged, limit, &Cancellation::default());
            if !matches!(previous, Ok(content) if content == expected) {
                scratch.rename_noreplace(staged, parent, destination)?;
                parent.sync()?;
                scratch.sync()?;
                return Err(fail(
                    SaveIssue::Changed,
                    "displaced save changed before removal",
                ));
            }
        }
        (Some(_), Some(_)) => {
            scratch.rename_exchange(staged, parent, destination)?;
            let previous = at(scratch, staged, limit, &Cancellation::default());
            if !matches!(previous, Ok(content) if content == expected) {
                if at(parent, destination, limit, &Cancellation::default())? == desired {
                    return_swapped(scratch, staged, parent, destination)?;
                }
                return Err(fail(
                    SaveIssue::RecoveryNeeded,
                    "save changed during atomic exchange",
                ));
            }
        }
        (None, None) => {}
    }
    scratch.sync()?;
    parent.sync()?;
    Ok(())
}

fn install(
    operation: &Operation,
    index: usize,
    forward: bool,
    limit: u64,
    cancel: &Cancellation,
) -> Result<()> {
    let before = &operation.before.entries[index];
    let next = &operation.next.entries[index];
    let (expected, desired, blob) = if forward {
        (before.content, next.content, &operation.next_dir)
    } else {
        (next.content, before.content, &operation.before_dir)
    };
    let root = operation.roots.dir(next.target.base)?;
    let current = current_content(&operation.roots, &next.target, limit, cancel)?;
    if current == desired {
        return Ok(());
    }
    if current != expected {
        return Err(fail(
            SaveIssue::Changed,
            "existing save diverged from the restore journal",
        ));
    }
    let (parent, destination) = root.path_parent(&next.target.relative, desired.is_some())?;
    let scratch = open_scratch(&parent, operation.intent.operation, index, true)?.unwrap();
    let staged = if forward { SWAP } else { FALLBACK };
    let mut staged = OsStr::new(staged);
    if let Some(desired) = desired {
        if !forward && at(&scratch, OsStr::new(SWAP), limit, cancel)? == Some(desired) {
            staged = OsStr::new(SWAP);
        } else {
            if scratch.has_name(staged)? {
                // A previous attempt may have stopped part-way through a
                // write. This file is in the verified operation scratch.
                scratch.unlink(staged, false)?;
            }
            if parent.available()? < desired.bytes {
                return Err(fail(
                    SaveIssue::NoSpace,
                    "insufficient space on the save volume",
                ));
            }
            let input = blob.read(OsStr::new(&blob_name(index)))?;
            let mut output = scratch.create_file(staged, 0o600)?;
            if transfer(input, Some(&mut output), desired.bytes, cancel)? != desired {
                return Err(fail(
                    SaveIssue::InvalidSnapshot,
                    "restore input no longer matches its manifest",
                ));
            }
            scratch.sync()?;
        }
    }
    check_cancel(cancel)?;
    swap(
        &scratch,
        staged,
        &parent,
        &destination,
        (expected, desired),
        limit,
        cancel,
    )
}

fn verify_targets(
    operation: &Operation,
    done: Done,
    limit: u64,
    cancel: &Cancellation,
) -> Result<()> {
    let manifest = match done {
        Done::Restored => &operation.next,
        Done::RolledBack => &operation.before,
    };
    for entry in &manifest.entries {
        if current_content(&operation.roots, &entry.target, limit, cancel)? != entry.content {
            return Err(fail(
                SaveIssue::Changed,
                "restored save contents failed verification",
            ));
        }
    }
    Ok(())
}

fn finish(lock: &InstallGuard, operation: &Operation, done: Done) -> Result<RestoreOutcome> {
    let tag = OsStr::new(DONE);
    if !operation.journal.has_name(tag)? {
        write_record(&operation.journal, DONE, &done)?;
    }
    for (index, entry) in operation.next.entries.iter().enumerate() {
        let root = operation.roots.dir(entry.target.base)?;
        let parent = match root.path_parent(&entry.target.relative, false) {
            Ok((parent, _)) => parent,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if open_scratch(&parent, operation.intent.operation, index, false)?.is_some() {
            let name = scratch_name(operation.intent.operation, index);
            remove_child(&parent, OsStr::new(&name), 3)?;
            parent.sync()?;
        }
    }
    let retired = format!(".retired-{}", operation.intent.operation);
    lock.room
        .rename_noreplace(OsStr::new(ACTIVE), &lock.room, OsStr::new(&retired))?;
    lock.room.sync()?;
    // A crash here leaves an inactive receipt, with no effect on live saves.
    remove_child(&lock.room, OsStr::new(&retired), 3)?;
    lock.room.sync()?;
    Ok(match done {
        Done::Restored => RestoreOutcome::Restored {
            snapshot: operation.intent.next,
            before: operation.intent.before,
        },
        Done::RolledBack => RestoreOutcome::RolledBack {
            before: operation.intent.before,
        },
    })
}

pub(crate) fn restore(
    store: &SaveStore,
    lock: &InstallGuard,
    paths: &SaveRoots,
    next: SnapshotId,
    cancel: &Cancellation,
) -> Result<RestoreOutcome> {
    let operation = begin(store, lock, paths, next, cancel)?;
    let result = (|| -> Result<()> {
        for index in 0..operation.next.entries.len() {
            install(&operation, index, true, store.limits.max_bytes, cancel)?;
        }
        verify_targets(&operation, Done::Restored, store.limits.max_bytes, cancel)
    })();
    if let Err(error) = result {
        recover(store, lock, paths).map_err(|cause| {
            cause.context(Failure(
                SaveIssue::RecoveryNeeded,
                "save restore stopped and needs recovery",
            ))
        })?;
        return Err(error);
    }
    finish(lock, &operation, Done::Restored)
}

pub(crate) fn recover(
    store: &SaveStore,
    lock: &InstallGuard,
    paths: &SaveRoots,
) -> Result<RestoreOutcome> {
    if !lock.room.has_name(OsStr::new(ACTIVE))? {
        return Ok(RestoreOutcome::Clean);
    }
    let operation = load_operation(store, lock, paths)?;
    let cancel = Cancellation::default();
    if operation.journal.has_name(OsStr::new(DONE))? {
        let done = read_record(&operation.journal, DONE)?;
        verify_targets(&operation, done, store.limits.max_bytes, &cancel)?;
        return finish(lock, &operation, done);
    }
    // Validate the entire before-image before writing anything. Preserve any
    // post-interruption files that no longer match either known version.
    for (index, (before, next)) in operation
        .before
        .entries
        .iter()
        .zip(&operation.next.entries)
        .enumerate()
    {
        if let Some(content) = before.content {
            ensure_content(&operation.before_dir, index, content, &cancel)?;
        }
        let current = current_content(
            &operation.roots,
            &before.target,
            store.limits.max_bytes,
            &cancel,
        )?;
        if current != before.content && current != next.content {
            return Err(fail(
                SaveIssue::RecoveryNeeded,
                "save changed outside the interrupted operation",
            ));
        }
    }
    for index in (0..operation.next.entries.len()).rev() {
        install(&operation, index, false, store.limits.max_bytes, &cancel)?;
    }
    verify_targets(
        &operation,
        Done::RolledBack,
        store.limits.max_bytes,
        &cancel,
    )?;
    finish(lock, &operation, Done::RolledBack)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{issue, SaveBase, SaveSelection};
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    struct Fixture {
        directory: tempfile::TempDir,
        paths: SaveRoots,
        store: SaveStore,
        id: Uuid,
    }

    impl Fixture {
        fn new() -> Result<Self> {
            let directory = tempfile::Builder::new()
                .prefix("wdeck-save-fixture-")
                .tempdir()?;
            let root = directory.path();
            let paths = paths(root);
            fs::create_dir_all(paths.game.join("savedata"))?;
            let appdata = paths
                .prefix
                .as_ref()
                .unwrap()
                .join("drive_c/users/steamuser/AppData/Roaming");
            fs::create_dir_all(appdata.join("Game"))?;
            fs::create_dir_all(appdata.join("Microsoft"))?;
            fs::write(paths.game.join("savedata/第一章"), b"old portable")?;
            fs::write(appdata.join("Game/記録"), b"old prefix")?;
            let id = Uuid::new_v4();
            fs::write(root.join("fixture-id"), id.to_string())?;
            let store = SaveStore::open(&root.join("store"))?;
            Ok(Self {
                directory,
                paths,
                store,
                id,
            })
        }

        fn old_snapshot(&self) -> Result<SnapshotId> {
            let lock = self.store.lock(self.id)?;
            Ok(self
                .store
                .snapshot(
                    &lock,
                    &self.paths,
                    &selections(),
                    SnapshotKind::Manual,
                    3,
                    &Cancellation::default(),
                )?
                .id)
        }

        fn change_live(&self) -> Result<()> {
            fs::remove_file(self.paths.game.join("savedata/第一章"))?;
            fs::write(self.prefix_file(), b"new prefix")?;
            Ok(())
        }

        fn prefix_file(&self) -> PathBuf {
            self.paths
                .prefix
                .as_ref()
                .unwrap()
                .join("drive_c/users/steamuser/AppData/Roaming/Game/記録")
        }

        fn stop_worker(&self, snapshot: SnapshotId, checkpoint: &str) -> Result<()> {
            let status = Command::new(std::env::current_exe()?)
                .args(["--exact", "restore::tests::restore_crash_child"])
                .env("WD_SAVE_TEST_FIXTURE", self.directory.path())
                .env("WD_SAVE_TEST_SNAPSHOT", snapshot.to_string())
                .env("WD_SAVE_TEST_CHECKPOINT", checkpoint)
                .status()?;
            assert_eq!(status.code(), Some(73));
            Ok(())
        }
    }

    fn paths(root: &Path) -> SaveRoots {
        SaveRoots {
            game: root.join("game"),
            prefix: Some(root.join("pfx")),
        }
    }

    fn selections() -> [SaveSelection; 2] {
        [
            SaveSelection {
                base: SaveBase::Game,
                relative: PathBuf::from("savedata"),
            },
            SaveSelection {
                base: SaveBase::Prefix,
                relative: PathBuf::from("drive_c/users/steamuser/AppData/Roaming/Game"),
            },
        ]
    }

    #[test]
    fn restore_crash_child() -> Result<()> {
        let Some(directory) = std::env::var_os("WD_SAVE_TEST_FIXTURE") else {
            return Ok(());
        };
        let directory = PathBuf::from(directory);
        assert!(directory
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("wdeck-save-fixture-"));
        let id = Uuid::parse_str(&fs::read_to_string(directory.join("fixture-id"))?)?;
        let snapshot = Uuid::parse_str(&std::env::var("WD_SAVE_TEST_SNAPSHOT")?)?;
        let point = std::env::var("WD_SAVE_TEST_CHECKPOINT")?;
        let store = SaveStore::open(&directory.join("store"))?;
        let lock = store.lock(id)?;
        let cancel = Cancellation::default();
        let operation = begin(&store, &lock, &paths(&directory), snapshot, &cancel)?;
        for index in 0..operation.next.entries.len() {
            install(&operation, index, true, store.limits.max_bytes, &cancel)?;
            if point == "partial-first" {
                std::process::exit(73);
            }
        }
        assert_eq!(point, "committed");
        verify_targets(&operation, Done::Restored, store.limits.max_bytes, &cancel)?;
        write_record(&operation.journal, DONE, &Done::Restored)?;
        std::process::exit(73);
    }

    #[test]
    fn discovers_portable_and_real_proton_dirs_without_following_documents_link() -> Result<()> {
        let fixture = Fixture::new()?;
        let outsider = fixture.directory.path().join("unrelated-home");
        fs::create_dir_all(outsider.join("Private"))?;
        symlink(
            &outsider,
            fixture
                .paths
                .prefix
                .as_ref()
                .unwrap()
                .join("drive_c/users/steamuser/Documents"),
        )?;
        let candidates = fixture.store.discover(&fixture.paths)?;
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].selection, selections()[0]);
        assert!(candidates[0].recommended);
        assert_eq!(candidates[1].selection, selections()[1]);
        assert!(!candidates[1].recommended);
        let lock = fixture.store.lock(fixture.id)?;
        let linked = SaveSelection {
            base: SaveBase::Prefix,
            relative: PathBuf::from("drive_c/users/steamuser/Documents/Private"),
        };
        assert!(fixture
            .store
            .snapshot(
                &lock,
                &fixture.paths,
                &[linked],
                SnapshotKind::Manual,
                3,
                &Cancellation::default(),
            )
            .is_err());
        Ok(())
    }

    #[test]
    fn lock_inhibits_restore_until_game_releases_it() -> Result<()> {
        let fixture = Fixture::new()?;
        let lock = fixture.store.lock(fixture.id)?;
        let error = match fixture.store.lock(fixture.id) {
            Ok(_) => panic!("duplicate lock acquired"),
            Err(error) => error,
        };
        assert_eq!(issue(&error), SaveIssue::Busy);
        assert!(fixture.store.lock(Uuid::new_v4()).is_ok());
        drop(lock);
        assert!(fixture.store.lock(fixture.id).is_ok());
        Ok(())
    }

    #[test]
    fn manual_snapshot_and_successful_restore_leave_an_independent_before_image() -> Result<()> {
        let fixture = Fixture::new()?;
        let snapshot = fixture.old_snapshot()?;
        fixture.change_live()?;
        let neighbor = fixture.paths.game.join("savedata/.wdeck-save-unrelated");
        fs::write(&neighbor, b"do not replace")?;
        let lock = fixture.store.lock(fixture.id)?;
        let cancel = Cancellation::default();
        let RestoreOutcome::Restored { before, .. } =
            fixture
                .store
                .restore(&lock, &fixture.paths, snapshot, &cancel)?
        else {
            panic!("expected successful restore");
        };
        assert_eq!(
            fs::read(fixture.paths.game.join("savedata/第一章"))?,
            b"old portable"
        );
        assert_eq!(fs::read(fixture.prefix_file())?, b"old prefix");
        assert_eq!(fs::read(&neighbor)?, b"do not replace");
        assert_eq!(fixture.store.list(&lock)?.len(), 2);
        fixture
            .store
            .restore(&lock, &fixture.paths, before, &cancel)?;
        assert!(!fixture.paths.game.join("savedata/第一章").exists());
        assert_eq!(fs::read(fixture.prefix_file())?, b"new prefix");
        assert_eq!(fs::read(neighbor)?, b"do not replace");
        Ok(())
    }

    #[test]
    fn keeps_the_last_automatic_versions_per_install_and_preserves_manual() -> Result<()> {
        let fixture = Fixture::new()?;
        let manual = fixture.old_snapshot()?;
        let lock = fixture.store.lock(fixture.id)?;
        let mut automatic = Vec::new();
        for value in 0..3 {
            fs::write(fixture.prefix_file(), [value])?;
            automatic.push(
                fixture
                    .store
                    .snapshot(
                        &lock,
                        &fixture.paths,
                        &selections(),
                        SnapshotKind::Automatic,
                        2,
                        &Cancellation::default(),
                    )?
                    .id,
            );
        }
        let snapshots = fixture.store.list(&lock)?;
        assert_eq!(snapshots.len(), 3);
        assert!(snapshots.iter().any(|entry| entry.id == manual));
        assert!(snapshots.iter().any(|entry| entry.id == automatic[1]));
        assert!(snapshots.iter().any(|entry| entry.id == automatic[2]));
        assert!(fixture
            .store
            .list(&fixture.store.lock(Uuid::new_v4())?)?
            .is_empty());
        Ok(())
    }

    #[test]
    fn actual_process_exit_after_first_write_rolls_back_new_file() -> Result<()> {
        let fixture = Fixture::new()?;
        let snapshot = fixture.old_snapshot()?;
        fixture.change_live()?;
        fixture.stop_worker(snapshot, "partial-first")?;
        assert_eq!(
            fs::read(fixture.paths.game.join("savedata/第一章"))?,
            b"old portable"
        );
        assert_eq!(fs::read(fixture.prefix_file())?, b"new prefix");
        let lock = fixture.store.lock(fixture.id)?;
        assert!(matches!(
            fixture.store.recover(&lock, &fixture.paths)?,
            RestoreOutcome::RolledBack { .. }
        ));
        assert!(!fixture.paths.game.join("savedata/第一章").exists());
        assert_eq!(fs::read(fixture.prefix_file())?, b"new prefix");
        assert_eq!(
            fixture.store.recover(&lock, &fixture.paths)?,
            RestoreOutcome::Clean
        );
        Ok(())
    }

    #[test]
    fn actual_process_exit_after_commit_keeps_all_restored_files() -> Result<()> {
        let fixture = Fixture::new()?;
        let snapshot = fixture.old_snapshot()?;
        fixture.change_live()?;
        fixture.stop_worker(snapshot, "committed")?;
        let lock = fixture.store.lock(fixture.id)?;
        assert!(matches!(
            fixture.store.recover(&lock, &fixture.paths)?,
            RestoreOutcome::Restored { .. }
        ));
        assert_eq!(
            fs::read(fixture.paths.game.join("savedata/第一章"))?,
            b"old portable"
        );
        assert_eq!(fs::read(fixture.prefix_file())?, b"old prefix");
        assert_eq!(
            fixture.store.recover(&lock, &fixture.paths)?,
            RestoreOutcome::Clean
        );
        Ok(())
    }

    #[test]
    fn recovery_detects_post_crash_external_writes_before_touching_other_files() -> Result<()> {
        let fixture = Fixture::new()?;
        let snapshot = fixture.old_snapshot()?;
        fixture.change_live()?;
        fixture.stop_worker(snapshot, "partial-first")?;
        fs::write(fixture.prefix_file(), b"external new data")?;
        let lock = fixture.store.lock(fixture.id)?;
        let outcome = fixture.store.recover(&lock, &fixture.paths).unwrap_err();
        assert_eq!(issue(&outcome), SaveIssue::RecoveryNeeded);
        assert_eq!(fs::read(fixture.prefix_file())?, b"external new data");
        assert_eq!(
            fs::read(fixture.paths.game.join("savedata/第一章"))?,
            b"old portable"
        );
        Ok(())
    }

    #[test]
    fn corrupt_or_cancelled_restore_leaves_the_live_files_alone() -> Result<()> {
        let fixture = Fixture::new()?;
        let id = fixture.old_snapshot()?;
        fixture.change_live()?;
        let lock = fixture.store.lock(fixture.id)?;
        let cancel = Cancellation::default();
        cancel.cancel();
        assert_eq!(
            issue(
                &fixture
                    .store
                    .restore(&lock, &fixture.paths, id, &cancel)
                    .unwrap_err()
            ),
            SaveIssue::Cancelled
        );
        let blob = fixture
            .directory
            .path()
            .join("store")
            .join(fixture.id.to_string())
            .join("snapshots")
            .join(id.to_string())
            .join("blob-000001");
        fs::write(blob, b"wrong data")?;
        assert!(fixture
            .store
            .restore(&lock, &fixture.paths, id, &Cancellation::default())
            .is_err());
        assert!(!fixture.paths.game.join("savedata/第一章").exists());
        assert_eq!(fs::read(fixture.prefix_file())?, b"new prefix");
        assert_eq!(
            fixture.store.recover(&lock, &fixture.paths)?,
            RestoreOutcome::Clean
        );
        Ok(())
    }
}
