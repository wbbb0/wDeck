use crate::snapshot::{
    blob_name, current_content, ensure_content, open_file, open_snapshot, publish_file,
    read_record, transfer, write_record, Builder, Content, DirectoryIdentity, Entry, Manifest,
    Roots, RootsIdentity,
};
use crate::{
    check_cancel, check_clearance, fail, Cancellation, ClearReview, Failure, InstallGuard,
    RestoreOutcome, Result, SaveBase, SaveIssue, SaveRoots, SaveStore, Snapshot, SnapshotId,
    SnapshotKind,
};
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::io;
use std::io::Read;
use uuid::Uuid;
use wdeck_storage::fs::{remove_child, Dir};

const ACTIVE: &str = "restore-active";
const INTENT: &str = "intent.json";
const DONE: &str = "done.json";
const SCRATCH_OWNER: &str = "owner.json";
const SWAP: &str = "swap";
const FALLBACK: &str = "fallback";
const INTENT_VERSION: u32 = 2;

#[derive(Serialize, Deserialize)]
struct Intent {
    version: u32,
    operation: Uuid,
    installation: Uuid,
    next: SnapshotId,
    before: SnapshotId,
    roots: RootsIdentity,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    clear: bool,
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
enum Done {
    Restored,
    RolledBack,
}

#[derive(Eq, PartialEq, Serialize, Deserialize)]
struct Owner {
    operation: Uuid,
    directory: DirectoryIdentity,
}

#[derive(Eq, PartialEq, Serialize, Deserialize)]
struct Cleanup {
    operation: Uuid,
    parent: DirectoryIdentity,
    directory: DirectoryIdentity,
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

pub(crate) struct RestoreEvidence<'a> {
    pub roots: (
        Option<wdeck_storage::fs::Identity>,
        Option<wdeck_storage::fs::Identity>,
    ),
    pub before: &'a [Option<Content>],
    pub verify: &'a dyn Fn() -> Result<()>,
}

fn begin(
    store: &SaveStore,
    lock: &InstallGuard,
    paths: &SaveRoots,
    next_id: SnapshotId,
    reviewed: Option<&Manifest>,
    cancel: &Cancellation,
) -> Result<Operation> {
    begin_checked(store, lock, paths, next_id, reviewed, None, cancel)
}

fn begin_checked(
    store: &SaveStore,
    lock: &InstallGuard,
    paths: &SaveRoots,
    next_id: SnapshotId,
    reviewed: Option<&Manifest>,
    evidence: Option<RestoreEvidence<'_>>,
    cancel: &Cancellation,
) -> Result<Operation> {
    require_clean(lock)?;
    let (next_dir, next) = open_snapshot(store, lock, next_id)?;
    if (next.summary.kind == SnapshotKind::Received) != evidence.is_some() {
        return Err(fail(
            SaveIssue::UnsafePath,
            "received saves require a current exchange review",
        ));
    }
    if reviewed.is_some_and(|reviewed| reviewed != &next) {
        return Err(fail(
            SaveIssue::Changed,
            "reviewed snapshot manifest changed",
        ));
    }
    let roots = Roots::open(paths, next.entries.iter().map(|entry| &entry.target), lock)?;
    let identities = roots.identity()?;
    let durable_roots = roots.durable_identity()?;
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
    if Roots::open(paths, next.entries.iter().map(|entry| &entry.target), lock)?.identity()?
        != identities
    {
        return Err(fail(SaveIssue::Changed, "save root changed before restore"));
    }
    check_cancel(cancel)?;
    if let Some(proof) = evidence {
        if proof.roots != identities || !entries.iter().map(|entry| &entry.content).eq(proof.before)
        {
            return Err(fail(
                SaveIssue::Changed,
                "local saves changed since the exchange review",
            ));
        }
        (proof.verify)()?;
    }
    let before = before_builder.commit(lock, SnapshotKind::BeforeRestore, entries, 0)?;
    let (before_dir, before) = open_snapshot(store, lock, before.id)?;
    let intent = Intent {
        version: INTENT_VERSION,
        operation: Uuid::new_v4(),
        installation: lock.install,
        next: next_id,
        before: before.summary.id,
        roots: durable_roots,
        clear: false,
    };
    let journal = publish_intent(lock, &intent)?;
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

fn publish_intent(lock: &InstallGuard, intent: &Intent) -> Result<Dir> {
    let temporary = format!(".intent-{}", intent.operation);
    let journal = lock.room.mkdir(OsStr::new(&temporary), 0o700)?;
    write_record(&journal, INTENT, intent)?;
    lock.room
        .rename_noreplace(OsStr::new(&temporary), &lock.room, OsStr::new(ACTIVE))?;
    lock.room.sync()?;
    Ok(journal)
}

fn clear_manifest(before: &Manifest) -> Manifest {
    let mut target = before.clone();
    target.summary.files = 0;
    target.summary.bytes = 0;
    for entry in &mut target.entries {
        entry.content = None;
    }
    target
}

fn begin_clear(
    store: &SaveStore,
    lock: &InstallGuard,
    paths: &SaveRoots,
    review: &ClearReview,
    cancel: &Cancellation,
) -> Result<Operation> {
    require_clean(lock)?;
    let selected = &review.selected;
    let reviewed_roots = review.roots.identity()?;
    if Roots::open(paths, selected, lock)?.identity()? != reviewed_roots {
        return Err(fail(SaveIssue::Changed, "save roots changed since review"));
    }
    check_clearance(paths, selected, review.clearance.as_ref(), cancel)?;
    let snapshot = crate::snapshot::capture_clear(store, lock, paths, review, cancel)?;
    let (before_dir, before, roots) = crate::snapshot::verify_complete(
        store,
        lock,
        paths,
        (selected, Some(&review.inventory)),
        snapshot.id,
        cancel,
    )?;
    let (next_dir, manifest) = open_snapshot(store, lock, snapshot.id)?;
    if roots.identity()? != reviewed_roots || manifest != before || before.summary != snapshot {
        return Err(fail(
            SaveIssue::Changed,
            "backup changed before clearing saves",
        ));
    }
    check_clearance(paths, selected, review.clearance.as_ref(), cancel)?;
    let intent = Intent {
        version: INTENT_VERSION,
        operation: Uuid::new_v4(),
        installation: lock.install,
        next: snapshot.id,
        before: snapshot.id,
        roots: roots.durable_identity()?,
        clear: true,
    };
    check_cancel(cancel)?;
    let journal = publish_intent(lock, &intent)?;
    Ok(Operation {
        journal,
        intent,
        roots,
        next_dir,
        next: clear_manifest(&before),
        before_dir,
        before,
    })
}

fn load_operation(store: &SaveStore, lock: &InstallGuard, paths: &SaveRoots) -> Result<Operation> {
    let journal = lock.room.child(OsStr::new(ACTIVE))?;
    journal.check_private()?;
    let intent: Intent = read_record(&journal, INTENT)?;
    if !matches!(intent.version, 1 | INTENT_VERSION)
        || intent.installation != lock.install
        || (intent.before == intent.next) != intent.clear
        || (intent.clear && intent.version != INTENT_VERSION)
    {
        return Err(fail(
            SaveIssue::InvalidSnapshot,
            "restore journal identity or version mismatch",
        ));
    }
    let (next_dir, mut next) = open_snapshot(store, lock, intent.next)?;
    let (before_dir, before) = open_snapshot(store, lock, intent.before)?;
    let required = if intent.clear {
        if before != next || before.summary.skipped_entries != 0 || before.entries.is_empty() {
            return Err(fail(SaveIssue::InvalidSnapshot, "invalid pre-clear backup"));
        }
        next = clear_manifest(&before);
        SnapshotKind::BeforeClear
    } else {
        SnapshotKind::BeforeRestore
    };
    if before.summary.kind != required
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
    let roots = Roots::open(paths, next.entries.iter().map(|entry| &entry.target), lock)?;
    let uses_game = next
        .entries
        .iter()
        .any(|entry| entry.target.base == SaveBase::Game);
    if !intent
        .roots
        .matches(&roots, intent.version == 1, uses_game)?
    {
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

fn scratch_name(operation: Uuid, index: usize, modern: bool) -> String {
    let version = if modern { "v2-" } else { "" };
    format!(".wdeck-save-{version}{operation}-{index}")
}

fn small_file(directory: &Dir, name: &str) -> Result<Option<Vec<u8>>> {
    let file = match directory.read(OsStr::new(name)) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !file.metadata()?.is_file() {
        return Err(fail(SaveIssue::RecoveryNeeded, "unexpected restore marker"));
    }
    let mut bytes = Vec::new();
    file.take(4097).read_to_end(&mut bytes)?;
    if bytes.len() > 4096 {
        return Err(fail(SaveIssue::RecoveryNeeded, "oversized restore marker"));
    }
    Ok(Some(bytes))
}

fn existing_scratch(parent: &Dir, name: &str) -> Result<Option<Dir>> {
    match parent.child(OsStr::new(name)) {
        Ok(dir) => {
            dir.check_private()?;
            Ok(Some(dir))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn owned_scratch(dir: &Dir, operation: Uuid, legacy: bool) -> Result<bool> {
    let marker = small_file(dir, SCRATCH_OWNER)?;
    if let Some(owner) = marker
        .as_deref()
        .and_then(|data| serde_json::from_slice::<Owner>(data).ok())
    {
        if owner.operation == operation && owner.directory.matches(dir)? {
            return Ok(true);
        }
    } else if legacy {
        let expected = serde_json::to_vec(&Owner {
            operation,
            directory: DirectoryIdentity::Legacy(dir.identity()?),
        })?;
        let entries = dir.entries(3)?;
        // Old writers created the directory and owner in separate steps. An
        // unproven directory without payload is left untouched; recover elsewhere.
        if match marker {
            None => entries.is_empty(),
            Some(marker) => {
                marker.len() < expected.len()
                    && expected.starts_with(&marker)
                    && entries == [OsStr::new(SCRATCH_OWNER)]
            }
        } {
            return Ok(false);
        }
    }
    Err(fail(
        SaveIssue::RecoveryNeeded,
        "restore scratch directory ownership changed",
    ))
}

fn open_scratch(parent: &Dir, operation: Uuid, index: usize) -> Result<Dir> {
    let modern = scratch_name(operation, index, true);
    if let Some(dir) = existing_scratch(parent, &modern)? {
        owned_scratch(&dir, operation, false)?;
        return Ok(dir);
    }
    let legacy = scratch_name(operation, index, false);
    if let Some(dir) = existing_scratch(parent, &legacy)? {
        if owned_scratch(&dir, operation, true)? {
            return Ok(dir);
        }
    }
    let temporary = format!(
        ".wdeck-save-preparing-{operation}-{index}-{}",
        Uuid::new_v4()
    );
    let dir = parent.mkdir(OsStr::new(&temporary), 0o700)?;
    let owner = Owner {
        operation,
        directory: DirectoryIdentity::capture(&dir)?,
    };
    if let Err(error) = write_record(&dir, SCRATCH_OWNER, &owner) {
        let _ = parent.unlink(OsStr::new(&temporary), true);
        return Err(error);
    }
    parent.rename_noreplace(OsStr::new(&temporary), parent, OsStr::new(&modern))?;
    parent.sync()?;
    Ok(dir)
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
    let scratch = open_scratch(&parent, operation.intent.operation, index)?;
    let staged = if forward { SWAP } else { FALLBACK };
    let mut staged = OsStr::new(staged);
    if let Some(desired) = desired {
        if !forward && at(&scratch, OsStr::new(SWAP), limit, cancel)? == Some(desired) {
            staged = OsStr::new(SWAP);
        } else {
            if scratch.has_name(staged)? {
                let present = at(&scratch, staged, limit, cancel)?;
                if present != before.content && present != next.content {
                    return Err(fail(
                        SaveIssue::RecoveryNeeded,
                        "unrecognized staged save retained",
                    ));
                }
                scratch.unlink(staged, false)?;
            }
            if parent.available()? < desired.bytes {
                return Err(fail(
                    SaveIssue::NoSpace,
                    "insufficient space on the save volume",
                ));
            }
            let input = blob.read(OsStr::new(&blob_name(index)))?;
            publish_file(&scratch, if forward { SWAP } else { FALLBACK }, |output| {
                if transfer(input, Some(output), desired.bytes, cancel)? != desired {
                    return Err(fail(
                        SaveIssue::InvalidSnapshot,
                        "restore input no longer matches its manifest",
                    ));
                }
                Ok(())
            })?;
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

enum DoneRecord {
    Missing,
    Truncated,
    Complete(Done),
}

fn done_record(dir: &Dir) -> Result<DoneRecord> {
    let Some(bytes) = small_file(dir, DONE)? else {
        return Ok(DoneRecord::Missing);
    };
    if let Ok(done) = serde_json::from_slice(&bytes) {
        return Ok(DoneRecord::Complete(done));
    }
    if [b"\"Restored\"".as_slice(), b"\"RolledBack\"".as_slice()]
        .into_iter()
        .any(|complete| bytes.len() < complete.len() && complete.starts_with(&bytes))
    {
        return Ok(DoneRecord::Truncated);
    }
    Err(fail(
        SaveIssue::RecoveryNeeded,
        "unrecognized restore completion record",
    ))
}

fn temporary_payload(name: &OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    [".swap.tmp-", ".fallback.tmp-", ".owner.json.tmp-"]
        .into_iter()
        .any(|prefix| {
            name.strip_prefix(prefix)
                .and_then(|suffix| Uuid::parse_str(suffix).ok())
                .is_some()
        })
}

fn cleanup_scratch(
    parent: &Dir,
    operation: &Operation,
    index: usize,
    modern: bool,
    limit: u64,
) -> Result<()> {
    let name = scratch_name(operation.intent.operation, index, modern);
    let Some(dir) = existing_scratch(parent, &name)? else {
        return Ok(());
    };
    let tag = format!("scratch-cleanup-{index}-{}.json", u8::from(modern));
    let directory = dir.identity()?;
    let has_receipt = operation.journal.has_name(OsStr::new(&tag))?;
    let has_owner = dir.has_name(OsStr::new(SCRATCH_OWNER))?;
    if has_receipt {
        let receipt: Cleanup = read_record(&operation.journal, &tag)?;
        if receipt.operation != operation.intent.operation
            || !receipt.parent.matches(parent)?
            || !receipt.directory.matches(&dir)?
        {
            return Err(fail(
                SaveIssue::RecoveryNeeded,
                "restore cleanup identity changed",
            ));
        }
        if !has_owner && !dir.entries(1)?.is_empty() {
            return Err(fail(
                SaveIssue::RecoveryNeeded,
                "unowned restore cleanup payload retained",
            ));
        }
    } else if !owned_scratch(&dir, operation.intent.operation, !modern)? {
        return Ok(());
    }
    if has_owner {
        owned_scratch(&dir, operation.intent.operation, false)?;
        let mut payload = Vec::new();
        for entry in dir.entries(32)? {
            if entry == SCRATCH_OWNER {
                continue;
            }
            if entry == SWAP || entry == FALLBACK {
                let contents = at(&dir, &entry, limit, &Cancellation::default())?;
                if contents != operation.before.entries[index].content
                    && contents != operation.next.entries[index].content
                {
                    return Err(fail(
                        SaveIssue::RecoveryNeeded,
                        "unrecognized restore payload retained",
                    ));
                }
            } else if !temporary_payload(&entry) || !dir.read(&entry)?.metadata()?.is_file() {
                return Err(fail(
                    SaveIssue::RecoveryNeeded,
                    "unrecognized restore scratch contents retained",
                ));
            }
            payload.push(entry);
        }
        if !has_receipt {
            write_record(
                &operation.journal,
                &tag,
                &Cleanup {
                    operation: operation.intent.operation,
                    parent: DirectoryIdentity::capture(parent)?,
                    directory: DirectoryIdentity::capture(&dir)?,
                },
            )?;
        }
        for entry in payload {
            dir.unlink(&entry, false)?;
        }
        // The receipt authorizes resuming the final rmdir if owner.json is
        // already gone. Persist payload removal before unlinking the owner.
        dir.sync()?;
        dir.unlink(OsStr::new(SCRATCH_OWNER), false)?;
        dir.sync()?;
    }
    if parent.child(OsStr::new(&name))?.identity()? != directory {
        return Err(fail(
            SaveIssue::RecoveryNeeded,
            "restore cleanup identity changed",
        ));
    }
    parent.unlink(OsStr::new(&name), true)?;
    parent.sync()?;
    Ok(())
}

fn finish(
    lock: &InstallGuard,
    operation: &Operation,
    done: Done,
    limit: u64,
) -> Result<RestoreOutcome> {
    match done_record(&operation.journal)? {
        DoneRecord::Missing => write_record(&operation.journal, DONE, &done)?,
        DoneRecord::Truncated => {
            let partial = format!(".incomplete-done-{}", Uuid::new_v4());
            operation.journal.rename_noreplace(
                OsStr::new(DONE),
                &operation.journal,
                OsStr::new(&partial),
            )?;
            operation.journal.sync()?;
            write_record(&operation.journal, DONE, &done)?;
        }
        DoneRecord::Complete(recorded) if recorded != done => {
            return Err(fail(
                SaveIssue::RecoveryNeeded,
                "restore completion record disagrees",
            ));
        }
        DoneRecord::Complete(_) => {}
    }
    for (index, entry) in operation.next.entries.iter().enumerate() {
        let root = operation.roots.dir(entry.target.base)?;
        let parent = match root.path_parent(&entry.target.relative, false) {
            Ok((parent, _)) => parent,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        cleanup_scratch(&parent, operation, index, true, limit)?;
        cleanup_scratch(&parent, operation, index, false, limit)?;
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
    reviewed: Option<&Manifest>,
    cancel: &Cancellation,
) -> Result<RestoreOutcome> {
    let operation = begin(store, lock, paths, next, reviewed, cancel)?;
    apply(store, lock, paths, &operation, cancel)
}

pub(crate) fn restore_received(
    store: &SaveStore,
    lock: &InstallGuard,
    paths: &SaveRoots,
    reviewed: &Manifest,
    evidence: RestoreEvidence<'_>,
    cancel: &Cancellation,
) -> Result<RestoreOutcome> {
    let operation = begin_checked(
        store,
        lock,
        paths,
        reviewed.summary.id,
        Some(reviewed),
        Some(evidence),
        cancel,
    )?;
    apply(store, lock, paths, &operation, cancel)
}

pub(crate) fn clear_reviewed(
    store: &SaveStore,
    lock: &InstallGuard,
    paths: &SaveRoots,
    review: &ClearReview,
    cancel: &Cancellation,
) -> Result<Snapshot> {
    let operation = begin_clear(store, lock, paths, review, cancel)?;
    apply(store, lock, paths, &operation, cancel)?;
    Ok(operation.before.summary)
}

fn apply(
    store: &SaveStore,
    lock: &InstallGuard,
    paths: &SaveRoots,
    operation: &Operation,
    cancel: &Cancellation,
) -> Result<RestoreOutcome> {
    let result = (|| -> Result<()> {
        for index in 0..operation.next.entries.len() {
            install(operation, index, true, store.limits.max_bytes, cancel)?;
        }
        verify_targets(operation, Done::Restored, store.limits.max_bytes, cancel)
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
    finish(lock, operation, Done::Restored, store.limits.max_bytes)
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
    if let DoneRecord::Complete(done) = done_record(&operation.journal)? {
        verify_targets(&operation, done, store.limits.max_bytes, &cancel)?;
        return finish(lock, &operation, done, store.limits.max_bytes);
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
    finish(lock, &operation, Done::RolledBack, store.limits.max_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{issue, Clearance, SaveSelection};
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use wdeck_storage::{fs::Identity, RootIdentity};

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

        fn clearance(&self) -> Clearance {
            Clearance {
                protected: Vec::new(),
                entry: self.paths.game.join("play.exe"),
            }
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
            entry_dir: None,
            prefix: Some(root.join("pfx")),
        }
    }

    #[test]
    fn replaced_manifest_after_review_cannot_write_live_saves() -> Result<()> {
        let fixture = Fixture::new()?;
        let id = fixture.old_snapshot()?;
        fixture.change_live()?;
        let lock = fixture.store.lock(fixture.id)?;
        let preview = fixture.store.review_snapshot(&lock, id)?;
        let (dir, mut changed) = open_snapshot(&fixture.store, &lock, id)?;
        changed.summary.created_unix_millis += 1;
        let original = fixture
            .directory
            .path()
            .join("store")
            .join(fixture.id.to_string())
            .join("snapshots")
            .join(id.to_string())
            .join("manifest.json");
        fs::write(original, serde_json::to_vec(&changed)?)?;
        drop(dir);
        let error = fixture
            .store
            .restore_reviewed(&lock, &fixture.paths, &preview, &Cancellation::default())
            .unwrap_err();
        assert_eq!(issue(&error), SaveIssue::Changed);
        assert_eq!(fs::read(fixture.prefix_file())?, b"new prefix");
        assert!(!fixture.paths.game.join("savedata/第一章").exists());
        assert_eq!(fixture.store.list(&lock)?.len(), 1);
        Ok(())
    }

    #[test]
    fn clear_review_rejects_a_replaced_prefix_before_backing_up_or_removing_files() -> Result<()> {
        let fixture = Fixture::new()?;
        let lock = fixture.store.lock_for(fixture.id, &fixture.paths, None)?;
        let review = fixture.store.review_clear(
            &lock,
            &fixture.paths,
            &selections(),
            Some(&fixture.clearance()),
            &Cancellation::default(),
        )?;
        let prefix = fixture.paths.prefix.as_ref().unwrap();
        fs::rename(prefix, prefix.with_file_name("old-pfx"))?;
        let replacement = fixture.prefix_file();
        fs::create_dir_all(replacement.parent().unwrap())?;
        fs::write(&replacement, b"replacement")?;
        let error = fixture
            .store
            .clear_reviewed(&lock, &fixture.paths, &review, &Cancellation::default())
            .unwrap_err();
        assert_eq!(issue(&error), SaveIssue::Changed);
        assert!(fixture.store.list(&lock)?.is_empty());
        assert_eq!(fs::read(replacement)?, b"replacement");
        assert_eq!(
            fs::read(fixture.paths.game.join("savedata/第一章"))?,
            b"old portable"
        );
        Ok(())
    }

    #[test]
    fn interrupted_clear_restores_removed_files_and_keeps_the_backup() -> Result<()> {
        let fixture = Fixture::new()?;
        let portable = fixture.paths.game.join("savedata/第一章");
        let lock = fixture.store.lock_for(fixture.id, &fixture.paths, None)?;
        let review = fixture.store.review_clear(
            &lock,
            &fixture.paths,
            &selections(),
            Some(&fixture.clearance()),
            &Cancellation::default(),
        )?;
        let cancel = Cancellation::default();
        let operation = begin_clear(&fixture.store, &lock, &fixture.paths, &review, &cancel)?;
        let before = operation.before.summary.id;
        install(&operation, 0, true, fixture.store.limits.max_bytes, &cancel)?;
        assert!(!portable.exists());
        assert_eq!(fs::read(fixture.prefix_file())?, b"old prefix");
        drop(operation);
        drop(lock);

        let lock = fixture.store.lock_for(fixture.id, &fixture.paths, None)?;
        assert_eq!(
            fixture.store.recover(&lock, &fixture.paths)?,
            RestoreOutcome::RolledBack { before }
        );
        assert_eq!(fs::read(portable)?, b"old portable");
        assert_eq!(fs::read(fixture.prefix_file())?, b"old prefix");
        assert_eq!(
            fixture.store.list(&lock)?[0].kind,
            SnapshotKind::BeforeClear
        );
        assert!(!fixture.store.needs_recovery(&lock)?);
        Ok(())
    }

    #[test]
    fn clear_rejects_an_added_file_or_replaced_subdirectory_after_review() -> Result<()> {
        let fixture = Fixture::new()?;
        let lock = fixture.store.lock_for(fixture.id, &fixture.paths, None)?;
        let cancel = Cancellation::default();
        let selected = selections();
        let review = || {
            fixture.store.review_clear(
                &lock,
                &fixture.paths,
                &selected,
                Some(&fixture.clearance()),
                &cancel,
            )
        };
        let stale = |review| -> Result<()> {
            let error = fixture
                .store
                .clear_reviewed(&lock, &fixture.paths, review, &cancel)
                .unwrap_err();
            assert_eq!(issue(&error), SaveIssue::Changed);
            assert!(fixture.store.list(&lock)?.is_empty());
            assert!(!fixture.store.needs_recovery(&lock)?);
            Ok(())
        };
        let reviewed = review()?;
        let directory = fixture.paths.game.join("savedata");
        fs::write(directory.join("new.sav"), b"new save")?;
        stale(&reviewed)?;
        assert_eq!(fs::read(directory.join("new.sav"))?, b"new save");
        let reviewed = review()?;
        fs::rename(&directory, fixture.paths.game.join("former-savedata"))?;
        fs::create_dir(&directory)?;
        fs::write(directory.join("第一章"), b"old portable")?;
        fs::write(directory.join("new.sav"), b"new save")?;
        stale(&reviewed)?;
        assert_eq!(fs::read(directory.join("第一章"))?, b"old portable");
        Ok(())
    }

    #[test]
    fn clear_rejects_the_entry_and_other_protected_paths() -> Result<()> {
        let fixture = Fixture::new()?;
        let lock = fixture.store.lock_for(fixture.id, &fixture.paths, None)?;
        let cancel = Cancellation::default();
        let mut clearance = fixture.clearance();
        let path = fixture.paths.game.join("savedata/第一章");
        for protected in [false, true] {
            if protected {
                clearance.protected.push(path.clone());
            } else {
                clearance.entry.clone_from(&path);
            }
            let result = fixture.store.review_clear(
                &lock,
                &fixture.paths,
                &selections(),
                Some(&clearance),
                &cancel,
            );
            assert!(matches!(result, Err(error) if issue(&error) == SaveIssue::UnsafePath));
            clearance.entry = fixture.clearance().entry;
        }
        Ok(())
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
        let operation = begin(&store, &lock, &paths(&directory), snapshot, None, &cancel)?;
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
    fn portable_discovery_checks_only_the_selected_executable_directory() -> Result<()> {
        let mut f = Fixture::new()?;
        let deep = PathBuf::from("games/検証 VN/x64");
        f.paths.entry_dir = Some(deep.clone());
        fs::create_dir_all(f.paths.game.join(&deep).join("SAVE"))?;
        fs::create_dir_all(f.paths.game.join("games/検証 VN/x86/save"))?;
        let local = f
            .store
            .discover(&f.paths)?
            .into_iter()
            .filter(|c| c.recommended)
            .map(|c| c.selection.relative)
            .collect::<Vec<_>>();
        assert!(local.contains(&deep.join("SAVE")));
        assert_eq!(local.len(), 2);
        f.paths.entry_dir = Some("../bad".into());
        assert!(f.store.discover(&f.paths).is_err());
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
    fn partial_done_marker_rolls_back_instead_of_blocking_recovery() -> Result<()> {
        use std::io::Write;
        let fixture = Fixture::new()?;
        let snapshot = fixture.old_snapshot()?;
        fixture.change_live()?;
        let lock = fixture.store.lock(fixture.id)?;
        let cancel = Cancellation::default();
        let operation = begin(
            &fixture.store,
            &lock,
            &fixture.paths,
            snapshot,
            None,
            &cancel,
        )?;
        for index in 0..operation.next.entries.len() {
            install(
                &operation,
                index,
                true,
                fixture.store.limits.max_bytes,
                &cancel,
            )?;
        }
        let mut partial = operation.journal.create_file(OsStr::new(DONE), 0o600)?;
        partial.write_all(b"\"Resto")?;
        partial.sync_all()?;
        assert!(matches!(
            fixture.store.recover(&lock, &fixture.paths)?,
            RestoreOutcome::RolledBack { .. }
        ));
        assert_eq!(fs::read(fixture.prefix_file())?, b"new prefix");
        assert!(!fixture.paths.game.join("savedata/第一章").exists());
        assert!(!fixture.store.needs_recovery(&lock)?);
        Ok(())
    }

    #[test]
    fn cleanup_receipt_resumes_after_owner_marker_has_been_unlinked() -> Result<()> {
        let fixture = Fixture::new()?;
        let snapshot = fixture.old_snapshot()?;
        fixture.change_live()?;
        let lock = fixture.store.lock(fixture.id)?;
        let cancel = Cancellation::default();
        let operation = begin(
            &fixture.store,
            &lock,
            &fixture.paths,
            snapshot,
            None,
            &cancel,
        )?;
        for index in 0..operation.next.entries.len() {
            install(
                &operation,
                index,
                true,
                fixture.store.limits.max_bytes,
                &cancel,
            )?;
        }
        write_record(&operation.journal, DONE, &Done::Restored)?;
        let parent = Dir::open(&fixture.paths.game.join("savedata"))?;
        let name = scratch_name(operation.intent.operation, 0, true);
        let scratch = parent.child(OsStr::new(&name))?;
        write_record(
            &operation.journal,
            "scratch-cleanup-0-1.json",
            &Cleanup {
                operation: operation.intent.operation,
                parent: DirectoryIdentity::Legacy(parent.identity()?),
                directory: DirectoryIdentity::Legacy(scratch.identity()?),
            },
        )?;
        scratch.unlink(OsStr::new(SCRATCH_OWNER), false)?;
        scratch.sync()?;
        assert!(matches!(
            fixture.store.recover(&lock, &fixture.paths)?,
            RestoreOutcome::Restored { .. }
        ));
        assert!(!parent.has_name(OsStr::new(&name))?);
        assert_eq!(fs::read(fixture.prefix_file())?, b"old prefix");
        Ok(())
    }

    #[test]
    fn legacy_restore_requires_the_original_device_and_recovers_when_it_still_matches() -> Result<()>
    {
        let fixture = Fixture::new()?;
        let snapshot = fixture.old_snapshot()?;
        fixture.change_live()?;
        let lock = fixture.store.lock(fixture.id)?;
        let cancel = Cancellation::default();
        let operation = begin(
            &fixture.store,
            &lock,
            &fixture.paths,
            snapshot,
            None,
            &cancel,
        )?;
        install(&operation, 0, true, fixture.store.limits.max_bytes, &cancel)?;
        let parent = Dir::open(&fixture.paths.game.join("savedata"))?;
        let scratch = parent.child(OsStr::new(&scratch_name(
            operation.intent.operation,
            0,
            true,
        )))?;
        scratch.unlink(OsStr::new(SCRATCH_OWNER), false)?;
        write_record(
            &scratch,
            SCRATCH_OWNER,
            &Owner {
                operation: operation.intent.operation,
                directory: DirectoryIdentity::Legacy(scratch.identity()?),
            },
        )?;
        let mut legacy = serde_json::to_value(&operation.intent)?;
        legacy["version"] = 1.into();
        let game = serde_json::to_value(operation.roots.dir(SaveBase::Game)?.identity()?)?;
        let prefix = serde_json::to_value(operation.roots.dir(SaveBase::Prefix)?.identity()?)?;
        legacy["roots"] = serde_json::json!({"game": game, "prefix": prefix});
        let mut stale = legacy.clone();
        let device = stale["roots"]["game"]["device"].as_u64().unwrap();
        stale["roots"]["game"]["device"] = (device ^ 1).into();
        operation.journal.unlink(OsStr::new(INTENT), false)?;
        write_record(&operation.journal, INTENT, &stale)?;
        let error = fixture.store.recover(&lock, &fixture.paths).unwrap_err();
        assert_eq!(issue(&error), SaveIssue::RecoveryNeeded);
        assert_eq!(
            fs::read(fixture.paths.game.join("savedata/第一章"))?,
            b"old portable"
        );
        assert!(fixture.store.needs_recovery(&lock)?);
        operation.journal.unlink(OsStr::new(INTENT), false)?;
        write_record(&operation.journal, INTENT, &legacy)?;
        assert!(matches!(
            fixture.store.recover(&lock, &fixture.paths)?,
            RestoreOutcome::RolledBack { .. }
        ));
        assert!(!fixture.paths.game.join("savedata/第一章").exists());
        assert!(!parent.has_name(OsStr::new(&scratch_name(
            operation.intent.operation,
            0,
            true
        )))?);
        Ok(())
    }

    #[test]
    #[ignore = "requires Linux loop devices, mkfs.ext4 and a private mount namespace"]
    fn ext4_remount_with_another_device_number_recovers_owned_restore() -> Result<()> {
        if let Some(phase) = std::env::var_os("WD_SAVE_REMOUNT_PHASE") {
            let root = PathBuf::from(std::env::var_os("WD_SAVE_REMOUNT_FIXTURE").unwrap());
            assert!(root
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("wdeck-remount-fixture-"));
            return remount_phase(&root, phase.to_str().unwrap());
        }
        let fixture = tempfile::Builder::new()
            .prefix("wdeck-remount-fixture-")
            .tempdir()?;
        let status = Command::new("unshare")
            .args(["--mount", "--propagation", "private", "sh", "-ec", r#"
                fixture=$1; test_binary=$2
                original=; replacement=; reattached=
                clean() {
                    if mountpoint -q "$fixture/game"; then umount "$fixture/game"; fi
                    for device in "$original" "$replacement" "$reattached"; do
                        if [ -n "$device" ]; then losetup -d "$device"; fi
                    done
                }
                trap clean EXIT
                mkdir "$fixture/game"
                for image in "$fixture/original.ext4" "$fixture/replacement.ext4"; do
                    truncate -s 32M "$image"
                    mkfs.ext4 -q -F "$image"
                done
                run_phase() {
                    WD_SAVE_REMOUNT_FIXTURE="$fixture" WD_SAVE_REMOUNT_PHASE="$1" \
                        "$test_binary" --exact restore::tests::ext4_remount_with_another_device_number_recovers_owned_restore --ignored --nocapture
                }
                original=$(losetup --find --show "$fixture/original.ext4")
                mount -t ext4 "$original" "$fixture/game"
                run_phase prepare
                umount "$fixture/game"
                replacement=$(losetup --find --show "$fixture/replacement.ext4")
                mount -t ext4 "$replacement" "$fixture/game"
                run_phase wrong-volume
                umount "$fixture/game"
                reattached=$(losetup --find --show "$fixture/original.ext4")
                test "$original" != "$reattached"
                mount -t ext4 "$reattached" "$fixture/game"
                run_phase recover
            "#, "wdeck-save-remount"])
            .arg(fixture.path())
            .arg(std::env::current_exe()?)
            .status()?;
        assert!(
            status.success(),
            "loop-mounted restore fixture failed: {status}"
        );
        Ok(())
    }

    fn remount_phase(root: &Path, phase: &str) -> Result<()> {
        let paths = paths(root);
        let store = SaveStore::open(&root.join("store"))?;
        let evidence = root.join("identities.json");
        let directory = Dir::open(&paths.game)?;
        let origin = RootIdentity::from_dir(&directory)?;
        let save_dir = paths.game.join("savedata");
        if phase == "prepare" {
            let id = Uuid::new_v4();
            let lock = store.lock_for(id, &paths, Some(&origin))?;
            fs::create_dir(&save_dir)?;
            for name in ["first.dat", "second.dat"] {
                fs::write(save_dir.join(name), b"snapshot save")?;
            }
            let cancel = Cancellation::default();
            let snapshot = store
                .snapshot(
                    &lock,
                    &paths,
                    &selections()[..1],
                    SnapshotKind::Manual,
                    3,
                    &cancel,
                )?
                .id;
            for name in ["first.dat", "second.dat"] {
                fs::write(save_dir.join(name), b"before restore")?;
            }
            let operation = begin(&store, &lock, &paths, snapshot, None, &cancel)?;
            for index in 0..operation.next.entries.len() {
                install(&operation, index, true, store.limits.max_bytes, &cancel)?;
            }
            write_record(&operation.journal, DONE, &Done::Restored)?;
            // Stop after removing one owner, while the other still needs its
            // owner marker verified after the remount.
            let parent = Dir::open(&save_dir)?;
            let operation_id = operation.intent.operation;
            let scratch = parent.child(OsStr::new(&scratch_name(operation_id, 0, true)))?;
            write_record(
                &operation.journal,
                "scratch-cleanup-0-1.json",
                &Cleanup {
                    operation: operation_id,
                    parent: DirectoryIdentity::capture(&parent)?,
                    directory: DirectoryIdentity::capture(&scratch)?,
                },
            )?;
            scratch.unlink(OsStr::new(SWAP), false)?;
            scratch.sync()?;
            scratch.unlink(OsStr::new(SCRATCH_OWNER), false)?;
            scratch.sync()?;
            fs::write(
                evidence,
                serde_json::to_vec(&(id, operation_id, origin, directory.identity()?))?,
            )?;
        } else {
            let (id, operation, original, prior_session): (Uuid, Uuid, RootIdentity, Identity) =
                serde_json::from_slice(&fs::read(evidence)?)?;
            assert_ne!(prior_session, directory.identity()?);
            if phase == "wrong-volume" {
                assert_ne!(original, origin);
                // Even without the caller's origin guard, the intent independently
                // refuses to touch saves or same-named scratch on another volume.
                let lock = store.lock(id)?;
                let foreign = save_dir.join(scratch_name(operation, 0, true));
                fs::create_dir_all(&foreign)?;
                fs::write(foreign.join("unrelated"), b"leave on replacement volume")?;
                let error = store.recover(&lock, &paths).unwrap_err();
                assert_eq!(issue(&error), SaveIssue::RecoveryNeeded);
                assert_eq!(
                    fs::read(foreign.join("unrelated"))?,
                    b"leave on replacement volume"
                );
                assert!(store.needs_recovery(&lock)?);
            } else {
                assert_eq!(phase, "recover");
                assert_eq!(original, origin);
                let lock = store.lock_for(id, &paths, Some(&original))?;
                assert!(matches!(
                    store.recover(&lock, &paths)?,
                    RestoreOutcome::Restored { .. }
                ));
                assert_eq!(fs::read(save_dir.join("first.dat"))?, b"snapshot save");
                assert_eq!(fs::read(save_dir.join("second.dat"))?, b"snapshot save");
                for index in 0..2 {
                    assert!(!save_dir.join(scratch_name(operation, index, true)).exists());
                }
                assert!(!store.needs_recovery(&lock)?);
            }
        }
        Ok(())
    }

    #[test]
    fn preserves_unproven_scratch_during_recovery() -> Result<()> {
        use std::io::Write;
        let fixture = Fixture::new()?;
        let snapshot = fixture.old_snapshot()?;
        fixture.change_live()?;
        let lock = fixture.store.lock(fixture.id)?;
        let cancel = Cancellation::default();
        let operation = begin(
            &fixture.store,
            &lock,
            &fixture.paths,
            snapshot,
            None,
            &cancel,
        )?;
        let parent = Dir::open(&fixture.paths.game.join("savedata"))?;
        let legacy = scratch_name(operation.intent.operation, 0, false);
        let scratch = parent.mkdir(OsStr::new(&legacy), 0o700)?;
        scratch
            .create_file(OsStr::new(SCRATCH_OWNER), 0o600)?
            .write_all(b"{")?;
        install(&operation, 0, true, fixture.store.limits.max_bytes, &cancel)?;
        scratch
            .create_file(OsStr::new(SWAP), 0o600)?
            .write_all(b"unknown displaced data")?;
        let rejected = fixture.store.recover(&lock, &fixture.paths).unwrap_err();
        assert_eq!(issue(&rejected), SaveIssue::RecoveryNeeded);
        assert_eq!(
            small_file(&scratch, SWAP)?.as_deref(),
            Some(b"unknown displaced data".as_slice())
        );
        assert!(fixture.store.needs_recovery(&lock)?);
        Ok(())
    }

    #[test]
    fn incomplete_legacy_owner_does_not_block_recovery_or_get_deleted() -> Result<()> {
        use std::io::Write;
        let fixture = Fixture::new()?;
        let snapshot = fixture.old_snapshot()?;
        fixture.change_live()?;
        let lock = fixture.store.lock(fixture.id)?;
        let cancel = Cancellation::default();
        let operation = begin(
            &fixture.store,
            &lock,
            &fixture.paths,
            snapshot,
            None,
            &cancel,
        )?;
        let parent = Dir::open(&fixture.paths.game.join("savedata"))?;
        let legacy = scratch_name(operation.intent.operation, 0, false);
        let scratch = parent.mkdir(OsStr::new(&legacy), 0o700)?;
        scratch
            .create_file(OsStr::new(SCRATCH_OWNER), 0o600)?
            .write_all(b"{")?;
        install(&operation, 0, true, fixture.store.limits.max_bytes, &cancel)?;
        assert!(parent.has_name(OsStr::new(&scratch_name(
            operation.intent.operation,
            0,
            true
        )))?);
        assert!(matches!(
            fixture.store.recover(&lock, &fixture.paths)?,
            RestoreOutcome::RolledBack { .. }
        ));
        assert_eq!(
            small_file(&scratch, SCRATCH_OWNER)?.as_deref(),
            Some(b"{".as_slice())
        );
        assert!(!fixture.store.needs_recovery(&lock)?);
        Ok(())
    }

    #[test]
    fn failed_record_write_never_publishes_partial_json() -> Result<()> {
        use std::io::Write;
        let fixture = Fixture::new()?;
        let dir = Dir::open(fixture.directory.path())?;
        let error = publish_file(&dir, DONE, |out| {
            out.write_all(b"\"Rest")?;
            Err(io::Error::from_raw_os_error(libc::ENOSPC).into())
        })
        .unwrap_err();
        assert_eq!(issue(&error), SaveIssue::NoSpace);
        assert!(!dir.has_name(OsStr::new(DONE))?);
        write_record(&dir, DONE, &Done::Restored)?;
        assert!(write_record(&dir, DONE, &Done::RolledBack).is_err());
        assert!(matches!(
            done_record(&dir)?,
            DoneRecord::Complete(Done::Restored)
        ));
        Ok(())
    }

    #[test]
    fn physical_root_lock_is_shared_across_ids_and_rejects_replaced_directories() -> Result<()> {
        let fixture = Fixture::new()?;
        let expected = crate::RootIdentity::capture(&fixture.paths.game)?;
        let guard = fixture
            .store
            .lock_for(fixture.id, &fixture.paths, Some(&expected))?;
        assert!(
            matches!(fixture.store.lock_for(Uuid::new_v4(), &fixture.paths, Some(&expected)),
            Err(error) if issue(&error) == SaveIssue::Busy)
        );
        fs::rename(
            &fixture.paths.game,
            fixture.directory.path().join("disconnected"),
        )?;
        fs::create_dir_all(fixture.paths.game.join("save"))?;
        assert!(
            matches!(fixture.store.discover_guarded(&guard, &fixture.paths),
            Err(error) if issue(&error) == SaveIssue::Changed)
        );
        assert!(
            matches!(fixture.store.discover_with_origin(&fixture.paths, Some(&expected)),
            Err(error) if issue(&error) == SaveIssue::Changed)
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
