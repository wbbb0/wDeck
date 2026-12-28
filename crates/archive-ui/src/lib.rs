//! Actor-facing local save settings, snapshot browser, and restore actions.

mod exchange;
mod status;

use anyhow::{ensure, Result};
use crossbeam_channel::{unbounded, Receiver, Sender};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
pub use status::{record_backup, BackupReport};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;
use wdeck_protocol::{Emphasis, Field, Page, Style, Toast};
use wdeck_saves::{
    issue, Cancellation, ClearReview, InstallGuard, RestoreOutcome, SaveCandidate, SaveIssue,
    SaveStore, Snapshot, SnapshotId, SnapshotKind, SnapshotRetirement, SnapshotReview,
};
pub use wdeck_saves::{Clearance, RootIdentity, SaveBase, SaveRoots, SaveSelection};

const SNAPSHOTS_PER_PAGE: usize = 20;
const CHANGES_PER_PAGE: usize = 12;
const VISIBLE_CANDIDATES: usize = 60;
pub const UNINSTALL_REVIEW_REQUIRED: &str =
    "请在存档页选择备份路径，或确认未选项无需备份。Proton 前缀会保留。";
const HISTORY_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_millis(250),
    Duration::from_secs(1),
    Duration::from_secs(30),
];

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct Policy {
    pub automatic: bool,
    pub discover_portable: bool,
    pub retain: usize,
    pub selected: Vec<SaveSelection>,
    pub reviewed_unselected: Vec<SaveSelection>,
    pub reviewed_unselected_proofs: Vec<[u8; 32]>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            automatic: true,
            discover_portable: true,
            retain: 5,
            selected: Vec::new(),
            reviewed_unselected: Vec::new(),
            reviewed_unselected_proofs: Vec::new(),
        }
    }
}

pub fn install_schema(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS archive_policy (
        installation TEXT PRIMARY KEY NOT NULL,
        policy       TEXT NOT NULL
    );",
    )?;
    status::install_schema(db)
}

pub fn policy(db: &Connection, install: Uuid) -> Result<Policy> {
    install_schema(db)?;
    let value: Option<String> = db
        .query_row(
            "SELECT policy FROM archive_policy WHERE installation = ?1",
            [install.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    let policy: Policy = value
        .map(|value| serde_json::from_str(&value))
        .transpose()?
        .unwrap_or_default();
    validate_policy(&policy)?;
    Ok(policy)
}

fn validate_policy(policy: &Policy) -> Result<()> {
    ensure!(
        (1..=20).contains(&policy.retain),
        "invalid save retention count"
    );
    ensure!(policy.selected.len() <= 128, "too many selected save paths");
    for selection in &policy.selected {
        selection.validate()?;
    }
    ensure!(
        policy.reviewed_unselected.len() <= VISIBLE_CANDIDATES
            && policy.reviewed_unselected_proofs.len() <= VISIBLE_CANDIDATES,
        "too many reviewed save paths"
    );
    for selection in &policy.reviewed_unselected {
        selection.validate()?;
    }
    Ok(())
}

fn save_policy(db: &Connection, install: Uuid, policy: &Policy) -> Result<()> {
    validate_policy(policy)?;
    db.execute(
        "INSERT INTO archive_policy VALUES(?1,?2) ON CONFLICT(installation) DO UPDATE SET policy=excluded.policy",
        params![install.to_string(), serde_json::to_string(policy)?],
    )?;
    Ok(())
}

/// Relinking carries save selections forward but requires a new candidate review.
pub fn revoke_uninstall_review(db: &Connection, install: Uuid) -> Result<()> {
    let mut current = policy(db, install)?;
    if !current.reviewed_unselected.is_empty() || !current.reviewed_unselected_proofs.is_empty() {
        current.reviewed_unselected.clear();
        current.reviewed_unselected_proofs.clear();
        save_policy(db, install, &current)?;
    }
    Ok(())
}

pub fn before_launch(save_root: &Path, id: Uuid, roots: &SaveRoots) -> Result<InstallGuard> {
    before_launch_with_origin(save_root, id, roots, None)
}

pub fn before_launch_with_origin(
    save_root: &Path,
    id: Uuid,
    roots: &SaveRoots,
    origin: Option<&RootIdentity>,
) -> Result<InstallGuard> {
    let store = SaveStore::open(save_root)?;
    let lock = store.lock_for(id, roots, origin)?;
    store.recover(&lock, roots)?;
    Ok(lock)
}

/// Retain the returned lock until the uninstall's file and database actions finish.
pub fn backup_for_uninstall(
    save_root: &Path,
    id: Uuid,
    roots: &SaveRoots,
    origin: RootIdentity,
    policy: &Policy,
) -> Result<InstallGuard> {
    validate_policy(policy)?;
    let store = SaveStore::open(save_root)?;
    let guard = store.lock_for(id, roots, Some(&origin))?;
    ensure!(
        !store.needs_recovery(&guard)?,
        "上次存档恢复中断，请先在存档页处理"
    );
    let game_roots = SaveRoots {
        prefix: None,
        ..roots.clone()
    };
    let candidates = store.discover_guarded(&guard, &game_roots)?;
    let unselected: Vec<_> = unselected_game_candidates(&candidates, policy)
        .map(|candidate| candidate.selection.clone())
        .collect();
    let cancel = Cancellation::default();
    if !unselected.is_empty() {
        ensure!(
            unselected
                .iter()
                .all(|selection| exclusion_proof(policy, selection).is_some()),
            UNINSTALL_REVIEW_REQUIRED
        );
        let current = store
            .candidate_proofs(&guard, &game_roots, &unselected, &cancel)
            .map_err(|_| anyhow::anyhow!(UNINSTALL_REVIEW_REQUIRED))?;
        ensure!(
            current
                .iter()
                .all(|(selection, proof)| exclusion_proof(policy, selection) == Some(proof)),
            UNINSTALL_REVIEW_REQUIRED
        );
    }
    store.backup_before_uninstall(&guard, roots, &policy.selected, &cancel)?;
    Ok(guard)
}

fn exclusion_proof<'a>(policy: &'a Policy, selection: &SaveSelection) -> Option<&'a [u8; 32]> {
    policy
        .reviewed_unselected
        .iter()
        .zip(&policy.reviewed_unselected_proofs)
        .find_map(|(reviewed, proof)| (reviewed == selection).then_some(proof))
}

fn game_candidates(candidates: &[SaveCandidate]) -> impl Iterator<Item = &SaveCandidate> {
    candidates
        .iter()
        .filter(|candidate| candidate.selection.base == SaveBase::Game)
}

fn unselected_game_candidates<'a>(
    candidates: &'a [SaveCandidate],
    policy: &'a Policy,
) -> impl Iterator<Item = &'a SaveCandidate> {
    game_candidates(candidates).filter(|candidate| {
        !policy.selected.iter().any(|selection| {
            selection.base == candidate.selection.base
                && candidate
                    .selection
                    .relative
                    .starts_with(&selection.relative)
        })
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExitReason {
    Normal,
    Stopped,
    Uncertain,
}

pub fn after_exit(
    save_root: &Path,
    guard: InstallGuard,
    roots: &SaveRoots,
    policy: Policy,
) -> Result<Option<Snapshot>> {
    Ok(after_run(save_root, guard, roots, policy, ExitReason::Normal)?.map(|saved| saved.snapshot))
}

pub fn after_uncertain_exit(
    save_root: &Path,
    guard: InstallGuard,
    roots: &SaveRoots,
    policy: Policy,
) -> Result<Option<Snapshot>> {
    Ok(
        after_run(save_root, guard, roots, policy, ExitReason::Uncertain)?
            .map(|saved| saved.snapshot),
    )
}

pub fn report_after_exit(
    save_root: &Path,
    guard: InstallGuard,
    roots: &SaveRoots,
    policy: Policy,
    reason: ExitReason,
) -> BackupReport {
    let disabled = !policy.automatic;
    BackupReport::new(after_run(save_root, guard, roots, policy, reason), disabled)
}

fn after_run(
    save_root: &Path,
    guard: InstallGuard,
    roots: &SaveRoots,
    policy: Policy,
    reason: ExitReason,
) -> Result<Option<status::Success>> {
    if !policy.automatic {
        return Ok(None);
    }
    validate_policy(&policy)?;
    let store = SaveStore::open(save_root)?;
    let selected = effective(&store, &guard, roots, &policy)?;
    if selected.is_empty() {
        return Ok(None);
    }
    let kind = match reason {
        ExitReason::Normal => SnapshotKind::Automatic,
        // A deliberate stop can still interrupt the game's own saves. Keep
        // that copy in the ordinary rotation, alongside the last normal one.
        ExitReason::Stopped | ExitReason::Uncertain => SnapshotKind::UncertainExit,
    };
    let snapshot = store.snapshot(
        &guard,
        roots,
        &selected,
        kind,
        policy.retain,
        &Cancellation::default(),
    )?;
    let review = store.review_snapshot(&guard, snapshot.id).ok();
    Ok(Some(status::Success::new(snapshot, review.as_ref())))
}

fn effective(
    store: &SaveStore,
    guard: &InstallGuard,
    roots: &SaveRoots,
    policy: &Policy,
) -> Result<Vec<SaveSelection>> {
    let mut selected: BTreeSet<_> = policy.selected.iter().cloned().collect();
    if policy.discover_portable {
        // Only the installation's own portable or private saves. Never
        // expand unattended discovery to unrelated Proton user folders.
        let portable = SaveRoots {
            prefix: None,
            ..roots.clone()
        };
        selected.extend(
            store
                .discover_guarded(guard, &portable)?
                .into_iter()
                .filter(|candidate| candidate.recommended)
                .map(|candidate| candidate.selection),
        );
    }
    Ok(selected.into_iter().collect())
}

/// A new generation is issued when an installation is closed or rebound.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ViewRef {
    pub install: Uuid,
    generation: u64,
}

#[derive(Clone, Debug)]
pub enum Outcome {
    Page(ViewRef, Box<Page>),
    Notify(Toast),
    Close(ViewRef),
    SummaryChanged(Uuid),
    Pick(ViewRef, wdeck_protocol::Pick),
}

pub struct Archives {
    root: PathBuf,
    views: BTreeMap<Uuid, View>,
    send: Sender<WorkerEvent>,
    receive: Receiver<WorkerEvent>,
    workers: BTreeMap<u64, (Uuid, bool)>,
    revision: u64,
    serial: u64,
    history_pending: BTreeMap<Uuid, u64>,
    exchange_workers: BTreeMap<Uuid, u64>,
    exchange_device: String,
    history_checked: BTreeMap<Uuid, HistoryCheck>,
}

enum HistoryCheck {
    Complete,
    Failed { retry: Option<(Instant, usize)> },
}

impl HistoryCheck {
    fn after_error(error: SaveIssue, attempt: usize, now: Instant) -> Self {
        let retry = matches!(
            error,
            SaveIssue::Busy | SaveIssue::Changed | SaveIssue::Unavailable | SaveIssue::Io
        )
        .then(|| {
            (
                now + HISTORY_RETRY_DELAYS[attempt],
                (attempt + 1) % HISTORY_RETRY_DELAYS.len(),
            )
        });
        Self::Failed { retry }
    }
}

struct View {
    install: Uuid,
    generation: u64,
    position_version: u64,
    roots: Option<SaveRoots>,
    origin: Option<RootIdentity>,
    clearance: Option<Arc<Clearance>>,
    policy: Policy,
    revision: u64,
    running: Option<u64>,
    read_cancel: Option<Cancellation>,
    candidates: Vec<SaveCandidate>,
    candidate_proofs: BTreeMap<SaveSelection, [u8; 32]>,
    snapshots: Vec<Snapshot>,
    snapshot_page: usize,
    unavailable: Vec<SnapshotId>,
    confirm: Option<Arc<SnapshotReview>>,
    confirm_change: Option<Change>,
    checking: Option<ReviewKind>,
    restore_page: usize,
    change_page: usize,
    manual_base: SaveBase,
    manual_path: String,
    status: String,
    locked: bool,
    recover_pending: bool,
    paths_checked: bool,
    exchange: exchange::Form,
}

#[derive(Clone)]
enum Change {
    Retire(Arc<SnapshotRetirement>),
    Clear(Arc<ClearReview>),
}

#[derive(Clone, Copy)]
enum ReviewKind {
    Restore,
    Retirement,
    Clear,
}

impl View {
    fn reference(&self) -> ViewRef {
        ViewRef {
            install: self.install,
            generation: self.generation,
        }
    }

    fn snapshot_pages(&self) -> usize {
        self.snapshots.len().div_ceil(SNAPSHOTS_PER_PAGE).max(1)
    }

    fn visible_snapshots(&self) -> &[Snapshot] {
        let start = self.snapshot_page * SNAPSHOTS_PER_PAGE;
        let end = (start + SNAPSHOTS_PER_PAGE).min(self.snapshots.len());
        &self.snapshots[start..end]
    }
}

pub struct WorkerEvent {
    install: Uuid,
    serial: u64,
    result: Result<WorkResult>,
    operation: Operation,
    effects: WorkerEffects,
}

#[derive(Default)]
struct WorkerEffects {
    backup: Option<BackupReport>,
    retired: Vec<SnapshotId>,
    disk_changed: bool,
}

#[derive(Clone)]
enum Operation {
    Inspect,
    History {
        attempt: usize,
        previous: Option<SnapshotId>,
    },
    ReviewRestore(SnapshotId),
    ReviewRetirement(Option<SnapshotId>),
    ReviewClear,
    Retire(Arc<SnapshotRetirement>),
    Clear(Arc<ClearReview>),
    Snapshot,
    Restore(Arc<SnapshotReview>),
    Recover,
    Exchange,
}

#[derive(Default)]
struct WorkResult {
    candidates: Vec<SaveCandidate>,
    candidate_proofs: Option<BTreeMap<SaveSelection, [u8; 32]>>,
    snapshots: Vec<Snapshot>,
    unavailable: Vec<SnapshotId>,
    locked: bool,
    recover_pending: bool,
    status: Option<&'static str>,
    notice: Option<&'static str>,
    review: Option<Arc<SnapshotReview>>,
    change: Option<Change>,
    history: Option<status::Success>,
    paths_checked: bool,
    exchange: Option<exchange::Complete>,
}

impl Archives {
    pub fn open(save_root: PathBuf) -> Result<Self> {
        ensure!(
            save_root.is_absolute(),
            "expected an absolute save store directory"
        );
        let (send, receive) = unbounded();
        Ok(Self {
            root: save_root,
            views: BTreeMap::new(),
            send,
            receive,
            workers: BTreeMap::new(),
            revision: 0,
            serial: 0,
            history_pending: BTreeMap::new(),
            exchange_workers: BTreeMap::new(),
            exchange_device: String::new(),
            history_checked: BTreeMap::new(),
        })
    }

    pub fn events(&self) -> &Receiver<WorkerEvent> {
        &self.receive
    }

    pub fn details(&mut self, db: &Connection, id: Uuid, page: &mut Page) -> Result<()> {
        let history = status::read(db, id)?;
        let attempt = match self.history_checked.get(&id) {
            None => Some(0),
            Some(HistoryCheck::Failed {
                retry: Some((when, attempt)),
            }) if *when <= Instant::now() => Some(*attempt),
            Some(_) => None,
        };
        if let Some(attempt) = attempt
            .filter(|_| self.history_pending.len() < 2 && !self.history_pending.contains_key(&id))
        {
            self.serial = self.serial.saturating_add(1);
            let serial = self.serial;
            self.history_pending.insert(id, serial);
            let root = self.root.clone();
            let send = self.send.clone();
            let previous = history.success.as_ref().map(|saved| saved.snapshot.id);
            std::thread::spawn(move || {
                let result = SaveStore::latest_backup(&root, id).map(|review| WorkResult {
                    history: review.as_ref().map(|review| {
                        status::Success::new(review.snapshot().clone(), Some(review))
                    }),
                    ..Default::default()
                });
                let _ = send.send(WorkerEvent {
                    install: id,
                    serial,
                    result,
                    operation: Operation::History { attempt, previous },
                    effects: WorkerEffects::default(),
                });
            });
        }
        let checking = self.history_pending.contains_key(&id);
        status::render(page, &history, checking);
        if !checking
            && matches!(
                self.history_checked.get(&id),
                Some(HistoryCheck::Failed { .. })
            )
        {
            page.push(Field::new("save-history-unavailable", "暂时无法核对备份历史").readonly());
        }
        Ok(())
    }

    pub fn blocks_switch(&self) -> bool {
        !self.workers.is_empty()
            || !self.history_pending.is_empty()
            || self
                .views
                .values()
                .any(|view| !view.manual_path.is_empty() || view.exchange.is_open())
    }

    pub fn busy(&self) -> bool {
        self.workers.values().any(|(_, mutates)| *mutates)
    }

    pub fn busy_for(&self, id: Uuid) -> bool {
        self.workers
            .values()
            .any(|&(install, mutates)| install == id && mutates)
    }

    pub fn busy_for_repair(&self, id: Uuid) -> bool {
        self.workers.values().any(|&(install, _)| install == id)
            || self.views.get(&id).is_some_and(|view| {
                view.confirm.is_some()
                    || view.confirm_change.is_some()
                    || view.exchange.has_review()
            })
    }

    /// Keep this guard until the original installation row has been removed.
    pub fn removal_guard(&self, id: Uuid) -> Result<InstallGuard> {
        ensure!(
            !self.busy_for_repair(id),
            "installation has a pending save operation"
        );
        let store = SaveStore::open(&self.root)?;
        let guard = store.lock(id)?;
        ensure!(
            !store.needs_recovery(&guard)?,
            "interrupted save restore requires recovery before removal"
        );
        Ok(guard)
    }

    pub fn view(&mut self, db: &Connection, id: Uuid, roots: SaveRoots) -> Result<Page> {
        self.view_with_origin(db, id, roots, None)
    }

    pub fn view_with_origin(
        &mut self,
        db: &Connection,
        id: Uuid,
        roots: SaveRoots,
        origin: Option<RootIdentity>,
    ) -> Result<Page> {
        self.view_with_clearance(db, id, roots, origin, None, 0)
    }

    pub fn view_with_clearance(
        &mut self,
        db: &Connection,
        id: Uuid,
        roots: SaveRoots,
        origin: Option<RootIdentity>,
        clearance: Option<Clearance>,
        position_version: u64,
    ) -> Result<Page> {
        self.open_view(db, id, Some(roots), origin, clearance, position_version)
    }

    pub fn detached_view(&mut self, db: &Connection, id: Uuid) -> Result<Page> {
        self.open_view(db, id, None, None, None, 0)
    }

    fn open_view(
        &mut self,
        db: &Connection,
        id: Uuid,
        roots: Option<SaveRoots>,
        origin: Option<RootIdentity>,
        clearance: Option<Clearance>,
        position_version: u64,
    ) -> Result<Page> {
        let policy = policy(db, id)?;
        if let Some(view) = self.views.get_mut(&id) {
            if view.position_version == position_version
                && view.roots == roots
                && view.origin == origin
                && view.clearance.as_deref() == clearance.as_ref()
                && view.policy == policy
            {
                self.revision = self.revision.saturating_add(1);
                view.revision = self.revision;
                return Ok(render(view));
            }
        }
        // A changed binding invalidates only this installation's evidence.
        self.close_view(id);
        self.views.insert(
            id,
            View {
                install: id,
                generation: self.revision.saturating_add(1),
                position_version,
                roots,
                origin,
                clearance: clearance.map(Arc::new),
                policy,
                revision: 0,
                running: None,
                read_cancel: None,
                candidates: Vec::new(),
                candidate_proofs: BTreeMap::new(),
                snapshots: Vec::new(),
                snapshot_page: 0,
                unavailable: Vec::new(),
                confirm: None,
                confirm_change: None,
                checking: None,
                restore_page: 0,
                change_page: 0,
                manual_base: SaveBase::Game,
                manual_path: String::new(),
                status: String::new(),
                locked: false,
                recover_pending: false,
                paths_checked: false,
                exchange: exchange::Form::default(),
            },
        );
        self.start(id, Operation::Inspect);
        Ok(self.page(id).unwrap())
    }

    pub fn view_ref(&self, id: Uuid) -> Option<ViewRef> {
        self.views.get(&id).map(View::reference)
    }

    pub fn current_revision(&self, owner: ViewRef, revision: u64) -> bool {
        self.views
            .get(&owner.install)
            .is_some_and(|view| view.reference() == owner && view.revision == revision)
    }

    pub fn page(&self, id: Uuid) -> Option<Page> {
        self.views.get(&id).map(render)
    }

    pub fn binding_matches(
        &self,
        db: &Connection,
        id: Uuid,
        roots: Option<&SaveRoots>,
        origin: Option<&RootIdentity>,
        position_version: u64,
    ) -> Result<bool> {
        let Some(view) = self.views.get(&id) else {
            return Ok(false);
        };
        Ok(view.position_version == position_version
            && view.roots.as_ref() == roots
            && view.origin.as_ref() == origin
            && view.policy == policy(db, id)?)
    }

    pub fn clearance_matches(&self, id: Uuid, clearance: Option<&Clearance>) -> bool {
        self.views.get(&id).is_none_or(|view| {
            !matches!(view.confirm_change, Some(Change::Clear(_)))
                || (view.install == id && view.clearance.as_deref() == clearance)
        })
    }

    pub fn edit(
        &mut self,
        db: &Connection,
        owner: ViewRef,
        revision: u64,
        key: &str,
        value: String,
    ) -> Result<Vec<Outcome>> {
        let install = owner.install;
        if !self.current_revision(owner, revision)
            || !self
                .page(install)
                .is_some_and(|page| page.accepts(revision, key, &value))
        {
            return Ok(Vec::new());
        }
        if matches!(
            key,
            "back" | "exchange-back" | "restore-cancel" | "change-cancel"
        ) {
            return Ok(self.back(owner));
        }
        // A committed write can outlive a closed view. Its replacement
        // cannot submit another write until the original worker settles.
        if self.busy_for(install) {
            return Ok(Vec::new());
        }
        if key.starts_with("exchange-") {
            return Ok(self.exchange_field(install, key));
        }
        let current = self.views.get_mut(&install).unwrap();
        let previous_policy = current.policy.clone();
        let mut save = false;
        match key {
            "automatic" => {
                current.policy.automatic = value == "true";
                save = true;
            }
            "portable" => {
                current.policy.discover_portable = value == "true";
                save = true;
            }
            "retain" => {
                current.policy.retain = value.parse()?;
                save = true;
            }
            "manual-base" => {
                current.manual_base = if value == "0" {
                    SaveBase::Game
                } else {
                    SaveBase::Prefix
                }
            }
            "manual-path" => current.manual_path = value,
            "manual-add" => {
                let selected = SaveSelection {
                    base: current.manual_base,
                    relative: PathBuf::from(current.manual_path.trim()),
                };
                if selected.validate().is_err() {
                    current.status = "请输入游戏或 Proton 前缀下的有效相对路径".into();
                } else if current.policy.selected.len() >= 128 {
                    current.status = "已选路径数量达到上限".into();
                } else {
                    if !current.policy.selected.contains(&selected) {
                        current.policy.selected.push(selected);
                        save = true;
                    }
                    current.manual_path.clear();
                    current.status.clear();
                }
            }
            "review-unselected" => {
                let selected: Option<Vec<_>> =
                    unselected_game_candidates(&current.candidates, &current.policy)
                        .map(|candidate| {
                            current
                                .candidate_proofs
                                .get(&candidate.selection)
                                .map(|proof| (candidate.selection.clone(), *proof))
                        })
                        .collect();
                let Some(selected) = selected else {
                    return Ok(Vec::new());
                };
                (
                    current.policy.reviewed_unselected,
                    current.policy.reviewed_unselected_proofs,
                ) = selected.into_iter().unzip();
                save = true;
            }
            "clear-saves" => {
                self.start(install, Operation::ReviewClear);
                return Ok(self.updated_for(install));
            }
            "clean-backups" => {
                self.start(install, Operation::ReviewRetirement(None));
                return Ok(self.updated_for(install));
            }
            "change-confirm" => {
                if let Some(action) = current.confirm_change.take() {
                    let operation = match action {
                        Change::Clear(review) => Operation::Clear(review),
                        Change::Retire(review) => Operation::Retire(review),
                    };
                    self.start(install, operation);
                }
                return Ok(self.updated_for(install));
            }
            "change-previous" => current.change_page -= 1,
            "change-next" => current.change_page += 1,
            "snapshot" => {
                self.start(install, Operation::Snapshot);
                return Ok(self.updated_for(install));
            }
            "refresh" => {
                self.start(install, Operation::Inspect);
                return Ok(self.updated_for(install));
            }
            "recover" => {
                self.start(install, Operation::Recover);
                return Ok(self.updated_for(install));
            }
            "snapshots-previous" => current.snapshot_page -= 1,
            "snapshots-next" => current.snapshot_page += 1,
            "restore-previous" => current.restore_page -= 1,
            "restore-next" => current.restore_page += 1,
            "restore-confirm" => {
                if let Some(review) = current.confirm.take() {
                    if current
                        .visible_snapshots()
                        .iter()
                        .any(|snapshot| snapshot.id == review.snapshot().id)
                    {
                        self.start(install, Operation::Restore(review));
                    }
                }
                return Ok(self.updated_for(install));
            }
            _ => {
                if let Some(index) = index(key, "candidate-") {
                    if let Some(candidate) = current.candidates.get(index) {
                        if value == "true"
                            && !current.policy.selected.contains(&candidate.selection)
                            && current.policy.selected.len() < 128
                        {
                            current.policy.selected.push(candidate.selection.clone());
                            save = true;
                        } else if value == "false" {
                            current
                                .policy
                                .selected
                                .retain(|entry| entry != &candidate.selection);
                            save = true;
                        }
                    }
                } else if let Some(index) = index(key, "remove-") {
                    if index < current.policy.selected.len() {
                        current.policy.selected.remove(index);
                        save = true;
                    }
                } else if let Some(id) = key
                    .strip_prefix("delete-")
                    .and_then(|id| Uuid::parse_str(id).ok())
                {
                    if current
                        .visible_snapshots()
                        .iter()
                        .any(|snapshot| snapshot.id == id)
                    {
                        self.start(install, Operation::ReviewRetirement(Some(id)));
                        return Ok(self.updated_for(install));
                    }
                } else if let Some(id) = key
                    .strip_prefix("restore-")
                    .and_then(|id| Uuid::parse_str(id).ok())
                {
                    if let Some(snapshot) = current.visible_snapshots().iter().find(|s| s.id == id)
                    {
                        if snapshot.kind == SnapshotKind::Received {
                            self.start_exchange(install, exchange::Job::ReviewRestore(id));
                        } else {
                            self.start(install, Operation::ReviewRestore(id));
                        }
                        return Ok(self.updated_for(install));
                    }
                }
            }
        }
        if save {
            if current.policy.selected != previous_policy.selected {
                current.policy.reviewed_unselected.clear();
                current.policy.reviewed_unselected_proofs.clear();
            }
            if let Err(error) = save_policy(db, current.install, &current.policy) {
                current.policy = previous_policy;
                return Err(error);
            }
        }
        Ok(self.updated_for(install))
    }

    /// Drop the view and any unsent confirmations. A worker already doing
    /// a backup or restore remains owned by the archive service.
    pub fn close_view(&mut self, id: Uuid) {
        if let Some(view) = self.views.remove(&id) {
            let committed = view
                .running
                .and_then(|serial| self.workers.get(&serial))
                .is_some_and(|(_, writes)| *writes);
            if let Some(cancel) = view.read_cancel.filter(|_| !committed) {
                cancel.cancel();
            }
        }
    }

    /// Root Back asks the host to return to its caller. Only closing the
    /// instance destroys the draft and withdraws pending confirmations.
    pub fn back(&mut self, owner: ViewRef) -> Vec<Outcome> {
        let Some(view) = self
            .views
            .get_mut(&owner.install)
            .filter(|v| v.reference() == owner)
        else {
            return Vec::new();
        };
        if view
            .running
            .and_then(|serial| self.workers.get(&serial))
            .is_some_and(|(_, writes)| *writes)
        {
            return vec![Outcome::Close(owner)];
        }
        if exchange::go_back(view) {
            return self.updated_for(owner.install);
        }
        if view.checking.is_some() {
            if let Some(cancel) = view.read_cancel.take() {
                cancel.cancel();
            }
            view.running = None;
            view.checking = None;
            return self.updated_for(owner.install);
        }
        if view.confirm.take().is_some() || view.confirm_change.take().is_some() {
            return self.updated_for(owner.install);
        }
        vec![Outcome::Close(owner)]
    }

    pub fn handle(&mut self, db: &Connection, event: WorkerEvent) -> Result<Vec<Outcome>> {
        self.workers.remove(&event.serial);
        if matches!(event.operation, Operation::Exchange) {
            return Ok(self.exchange_done(event));
        }
        if let Operation::History { attempt, previous } = event.operation {
            if self.history_pending.get(&event.install) != Some(&event.serial) {
                return Ok(Vec::new());
            }
            self.history_pending.remove(&event.install);
            if self.history_checked.len() >= 256
                && !self.history_checked.contains_key(&event.install)
            {
                self.history_checked.clear();
            }
            let saved = event.result.and_then(|loaded| {
                if let Some(history) = loaded.history {
                    status::record_history(db, event.install, previous, history)?;
                }
                Ok(())
            });
            let result = match saved {
                Ok(()) => HistoryCheck::Complete,
                Err(error) => HistoryCheck::after_error(issue(&error), attempt, Instant::now()),
            };
            self.history_checked.insert(event.install, result);
            return Ok(vec![Outcome::SummaryChanged(event.install)]);
        }
        let matching_view = self
            .views
            .get(&event.install)
            .is_some_and(|view| view.running == Some(event.serial));
        let review_only = matches!(
            event.operation,
            Operation::ReviewRestore(_) | Operation::ReviewRetirement(_) | Operation::ReviewClear
        );
        let notify = !review_only && !matches!(event.operation, Operation::Inspect);
        let mut outputs = Vec::new();
        let WorkerEffects {
            backup,
            retired,
            disk_changed,
        } = event.effects;
        let mut summary_changed = disk_changed || !retired.is_empty();
        if !retired.is_empty() {
            self.history_pending.remove(&event.install);
            self.history_checked.remove(&event.install);
            if status::forget_retired(db, event.install, &retired).is_err() {
                outputs.push(notice_for(
                    event.install,
                    event.serial,
                    "无法刷新备份结果摘要",
                ));
            }
            if matching_view {
                let view = self.views.get_mut(&event.install).unwrap();
                view.snapshots
                    .retain(|snapshot| !retired.contains(&snapshot.id));
                view.snapshot_page = view.snapshot_page.min(view.snapshot_pages() - 1);
            }
        }
        if let Some(report) = backup {
            if record_backup(db, event.install, &report).is_ok() {
                summary_changed = true;
            } else {
                outputs.push(notice_for(
                    event.install,
                    event.serial,
                    "无法保存备份结果摘要",
                ));
            }
        }
        match event.result {
            Ok(loaded) => {
                if matching_view {
                    let view = self.views.get_mut(&event.install).unwrap();
                    if review_only {
                        view.confirm = loaded.review;
                        view.confirm_change = loaded.change;
                        view.checking = None;
                    } else {
                        view.candidates = loaded.candidates;
                        if let Some(proofs) = loaded.candidate_proofs {
                            view.candidate_proofs = proofs;
                        }
                        view.snapshots = loaded.snapshots;
                        view.unavailable = loaded.unavailable;
                        view.locked = loaded.locked;
                        view.recover_pending = loaded.recover_pending;
                        view.paths_checked = loaded.paths_checked;
                    }
                    view.status = loaded.status.unwrap_or_default().into();
                    view.running = None;
                    view.read_cancel = None;
                    outputs.extend(self.updated_for(event.install));
                }
                if let Some(notice) = loaded.notice {
                    if notify {
                        outputs.push(notice_for(event.install, event.serial, notice));
                    }
                }
            }
            Err(error) => {
                let message = problem(issue(&error));
                if matching_view {
                    let view = self.views.get_mut(&event.install).unwrap();
                    view.status = message.into();
                    view.recover_pending |= issue(&error) == SaveIssue::RecoveryNeeded;
                    view.running = None;
                    view.read_cancel = None;
                    view.checking = None;
                    outputs.extend(self.updated_for(event.install));
                }
                if notify {
                    outputs.push(notice_for(event.install, event.serial, message));
                }
            }
        }
        if summary_changed {
            outputs.push(Outcome::SummaryChanged(event.install));
        }
        Ok(outputs)
    }

    fn updated_for(&mut self, id: Uuid) -> Vec<Outcome> {
        self.revision = self.revision.saturating_add(1);
        if let Some(view) = self.views.get_mut(&id) {
            view.revision = self.revision;
            vec![Outcome::Page(view.reference(), Box::new(render(view)))]
        } else {
            Vec::new()
        }
    }

    fn start(&mut self, id: Uuid, operation: Operation) {
        let Some(view) = self.views.get_mut(&id) else {
            return;
        };
        if view.running.is_some() {
            return;
        }
        self.serial = self.serial.saturating_add(1);
        self.revision = self.revision.saturating_add(1);
        let serial = self.serial;
        view.revision = self.revision;
        view.running = Some(serial);
        view.checking = match operation {
            Operation::ReviewRestore(_) => Some(ReviewKind::Restore),
            Operation::ReviewRetirement(_) => Some(ReviewKind::Retirement),
            Operation::ReviewClear => Some(ReviewKind::Clear),
            _ => None,
        };
        if view.checking.is_none() {
            view.snapshot_page = 0;
        }
        view.restore_page = 0;
        view.change_page = 0;
        view.confirm = None;
        view.confirm_change = None;
        view.status = String::new();
        self.workers.insert(
            serial,
            (
                view.install,
                matches!(
                    operation,
                    Operation::Snapshot
                        | Operation::Restore(_)
                        | Operation::Recover
                        | Operation::Clear(_)
                        | Operation::Retire(_)
                ),
            ),
        );
        let root = self.root.clone();
        let roots = view.roots.clone();
        let origin = view.origin.clone();
        let clearance = view.clearance.clone();
        let policy = view.policy.clone();
        let send = self.send.clone();
        let cancel = Cancellation::default();
        if matches!(operation, Operation::Inspect | Operation::ReviewClear) {
            view.read_cancel = Some(cancel.clone());
        }
        std::thread::spawn(move || {
            let mut effects = WorkerEffects::default();
            let result = run(
                &root,
                id,
                (roots.as_ref(), origin.as_ref(), clearance.as_deref()),
                &policy,
                &operation,
                &mut effects,
                &cancel,
            );
            if matches!(operation, Operation::Snapshot) && effects.backup.is_none() {
                effects.backup = result.as_ref().err().map(BackupReport::failure);
            }
            let _ = send.send(WorkerEvent {
                install: id,
                serial,
                result,
                operation,
                effects,
            });
        });
    }
}

fn index(key: &str, prefix: &str) -> Option<usize> {
    key.strip_prefix(prefix)?.parse().ok()
}

fn run(
    root: &Path,
    id: Uuid,
    (roots, origin, clearance): (
        Option<&SaveRoots>,
        Option<&RootIdentity>,
        Option<&Clearance>,
    ),
    policy: &Policy,
    operation: &Operation,
    effects: &mut WorkerEffects,
    cancel: &Cancellation,
) -> Result<WorkResult> {
    let store = SaveStore::open(root)?;
    let lock_for_view = || match roots {
        Some(roots) => store.lock_for(id, roots, origin),
        None => store.lock(id),
    };
    let installed_roots = || roots.ok_or_else(|| anyhow::anyhow!("installation is detached"));
    if let Operation::ReviewRestore(snapshot) = operation {
        installed_roots()?;
        let lock = lock_for_view()?;
        let review = store.review_snapshot(&lock, *snapshot)?;
        return Ok(WorkResult {
            review: Some(Arc::new(review)),
            ..Default::default()
        });
    }
    if let Operation::ReviewRetirement(snapshot) = operation {
        let lock = lock_for_view()?;
        let review = store.review_retirement(&lock, *snapshot)?;
        let empty = review.snapshots().len() == 0;
        return Ok(WorkResult {
            change: (!empty).then(|| Change::Retire(Arc::new(review))),
            status: empty.then_some("没有可以清理的旧自动备份"),
            ..Default::default()
        });
    }
    if matches!(operation, Operation::ReviewClear) {
        let roots = installed_roots()?;
        let lock = lock_for_view()?;
        let selected: Vec<_> = policy
            .selected
            .iter()
            .filter(|selection| clearance.is_some() || selection.base == SaveBase::Prefix)
            .cloned()
            .collect();
        let review = store.review_clear(&lock, roots, &selected, clearance, cancel)?;
        return Ok(WorkResult {
            change: Some(Change::Clear(Arc::new(review))),
            ..Default::default()
        });
    }
    let mutating_guard = (!matches!(operation, Operation::Inspect))
        .then(lock_for_view)
        .transpose()?;
    let discovery = match (roots, &mutating_guard) {
        (None, _) => Ok(Vec::new()),
        (Some(roots), Some(guard)) => store.discover_guarded(guard, roots),
        (Some(roots), None) => store.discover_with_origin(roots, origin),
    };
    let wrong_origin = origin.is_some()
        && discovery.as_ref().is_err_and(|error| {
            matches!(
                issue(error),
                SaveIssue::Changed | SaveIssue::Unavailable | SaveIssue::UnsafePath
            )
        });
    let discovery_status = discovery.as_ref().err().map(|error| problem(issue(error)));
    let paths_checked = roots.is_some() && discovery.is_ok();
    let candidates = discovery.unwrap_or_default();
    let guard = match mutating_guard.map_or_else(|| store.lock(id), Ok) {
        Ok(guard) => guard,
        Err(error)
            if matches!(operation, Operation::Inspect) && issue(&error) == SaveIssue::Busy =>
        {
            return Ok(WorkResult {
                candidates,
                snapshots: Vec::new(),
                unavailable: Vec::new(),
                locked: true,
                notice: None,
                recover_pending: false,
                status: Some(problem(SaveIssue::Busy)),
                paths_checked: false,
                ..Default::default()
            });
        }
        Err(error) => return Err(error),
    };
    let notice = match operation {
        Operation::Exchange => unreachable!("exchange uses its own worker"),
        Operation::Inspect
        | Operation::History { .. }
        | Operation::ReviewRestore(_)
        | Operation::ReviewRetirement(_)
        | Operation::ReviewClear => None,
        Operation::Recover => {
            let outcome = store.recover(&guard, installed_roots()?)?;
            effects.disk_changed = outcome != RestoreOutcome::Clean;
            match outcome {
                RestoreOutcome::Clean => None,
                RestoreOutcome::Restored { .. } => Some("存档恢复已完成"),
                RestoreOutcome::RolledBack { .. } => Some("已回滚中断的存档恢复"),
            }
        }
        Operation::Snapshot => {
            let roots = installed_roots()?;
            let selected = effective(&store, &guard, roots, policy)?;
            if selected.is_empty() {
                effects.backup = Some(BackupReport::new(Ok(None), false));
                Some("先选择要备份的存档路径")
            } else {
                let snapshot = store.snapshot(
                    &guard,
                    roots,
                    &selected,
                    SnapshotKind::Manual,
                    policy.retain,
                    &Cancellation::default(),
                )?;
                let review = store.review_snapshot(&guard, snapshot.id).ok();
                effects.disk_changed = true;
                effects.backup = Some(BackupReport::new(
                    Ok(Some(status::Success::new(snapshot, review.as_ref()))),
                    false,
                ));
                Some("存档快照已创建")
            }
        }
        Operation::Restore(review) => {
            store.restore_reviewed(&guard, installed_roots()?, review, &Cancellation::default())?;
            effects.disk_changed = true;
            Some("已恢复所选快照，恢复前存档已备份")
        }
        Operation::Clear(review) => {
            let snapshot = store.clear_reviewed(
                &guard,
                installed_roots()?,
                review,
                &Cancellation::default(),
            )?;
            let review = store.review_snapshot(&guard, snapshot.id).ok();
            effects.disk_changed = true;
            effects.backup = Some(BackupReport::new(
                Ok(Some(status::Success::new(snapshot, review.as_ref()))),
                false,
            ));
            Some("已清除所选路径中的存档，清除前的快照已保留")
        }
        Operation::Retire(review) => {
            store.retire_reviewed(
                &guard,
                review,
                &mut effects.retired,
                &Cancellation::default(),
            )?;
            Some("已删除所选存档快照")
        }
    };
    let recover_pending = store.needs_recovery(&guard)?;
    let status = if recover_pending {
        Some(problem(SaveIssue::RecoveryNeeded))
    } else {
        discovery_status
    };
    let listing = store.list_with_issues(&guard)?;
    let candidate_proofs = matches!(operation, Operation::Inspect).then(|| {
        if game_candidates(&candidates).count() > VISIBLE_CANDIDATES {
            return BTreeMap::new();
        }
        roots
            .and_then(|roots| {
                let selected: Vec<_> = game_candidates(&candidates)
                    .map(|candidate| candidate.selection.clone())
                    .collect();
                store
                    .candidate_proofs(&guard, roots, &selected, cancel)
                    .ok()
            })
            .unwrap_or_default()
    });
    Ok(WorkResult {
        candidates,
        candidate_proofs,
        snapshots: listing.snapshots,
        unavailable: listing.unavailable,
        locked: wrong_origin,
        notice,
        recover_pending,
        status,
        paths_checked,
        ..Default::default()
    })
}

fn notice_for(id: Uuid, generation: u64, body: &str) -> Outcome {
    Outcome::Notify(Toast {
        id: format!("saves:{id}"),
        title: "存档".into(),
        body: body.into(),
        generation,
    })
}

fn problem(issue: SaveIssue) -> &'static str {
    match issue {
        SaveIssue::Busy => "安装正在运行或存档正在处理，稍后刷新",
        SaveIssue::UnsafePath => "存档路径或文件类型不能安全处理",
        SaveIssue::Unavailable => "找不到存档或存储位置离线",
        SaveIssue::Changed => "存档或游戏存储位置发生变化，已停止操作",
        SaveIssue::InvalidSnapshot => "快照校验失败",
        SaveIssue::Limit => "存档数或大小超出处理上限",
        SaveIssue::NoSpace => "保存快照的空间不足",
        SaveIssue::Cancelled => "存档操作已取消",
        SaveIssue::RecoveryNeeded => "上次恢复中断，请先恢复原存储位置并核对存档",
        SaveIssue::ProtectedSnapshot => "需保留最近一次正常退出的快照和至少一份可用备份",
        SaveIssue::Io => "读取或写入存档失败",
    }
}

fn button(key: impl Into<String>, label: impl Into<String>) -> Field {
    Field::new(key, label).action()
}

fn label(selection: &SaveSelection) -> String {
    let base = status::base_name(selection.base);
    format!("{base} / {}", selection.relative.to_string_lossy())
}

fn render(view: &View) -> Page {
    let busy = view.running.is_some();
    let blocked = busy || view.locked || view.recover_pending;
    let mut page = Page::new(format!("saves:{}", view.install), "存档").style(Style::List);
    page.revision = view.revision;
    page.error = view.status.clone();
    if view.exchange.is_open() {
        return exchange::render(view, page);
    }
    if busy {
        page.note = "正在处理存档".into();
    }
    if let Some(check) = view.checking {
        let (message, cancel) = match check {
            ReviewKind::Restore => ("正在核对所选快照的写入范围", "restore-cancel"),
            ReviewKind::Retirement => ("正在核对可删除的快照", "change-cancel"),
            ReviewKind::Clear => ("正在核对待清除的存档路径", "change-cancel"),
        };
        page.style = Style::Confirm;
        page.note = message.into();
        page.push(button(cancel, "取消").cancel());
        page.cursor = cancel.into();
        page.secondary = cancel.into();
        return page;
    }
    if let Some(action) = &view.confirm_change {
        let start = view.change_page * CHANGES_PER_PAGE;
        let (label, count) = match action {
            Change::Clear(review) => {
                page.title = "清除当前存档".into();
                let count = review.targets().len();
                page.note = format!("将先创建并核验清除前快照，再清除下列 {count} 个文件。");
                for (index, selected) in review
                    .targets()
                    .enumerate()
                    .skip(start)
                    .take(CHANGES_PER_PAGE)
                {
                    page.path(
                        &format!("clear-path-{index}"),
                        status::base_name(selected.base),
                        &selected.relative,
                    );
                }
                ("确认清除", count)
            }
            Change::Retire(review) => {
                page.title = "删除存档快照".into();
                let count = review.snapshots().len();
                page.note = format!("将永久删除 {count} 份快照。");
                for snapshot in review.snapshots().skip(start).take(CHANGES_PER_PAGE) {
                    page.push(
                        Field::new(format!("retire-{}", snapshot.id), summary(snapshot))
                            .value(status::size_text(snapshot.bytes))
                            .readonly(),
                    );
                }
                ("确认删除", count)
            }
        };
        let pages = count.div_ceil(CHANGES_PER_PAGE);
        if pages > 1 {
            page.push(
                Field::new("change-page", "确认范围")
                    .value(format!("第 {} 页，共 {pages} 页", view.change_page + 1))
                    .readonly(),
            );
            page.push(button("change-previous", "上一页").off(view.change_page == 0));
            page.push(button("change-next", "下一页").off(view.change_page + 1 >= pages));
        }
        page.primary = "change-confirm".into();
        page.secondary = "change-cancel".into();
        return page.confirmation(
            Field::new("change-cancel", "取消"),
            Field::new("change-confirm", label).off(blocked),
            Emphasis::Warning,
        );
    }
    if let Some(review) = &view.confirm {
        const TARGETS_PER_PAGE: usize = 16;
        let snapshot = review.snapshot();
        page.note = "恢复前会保留现用版本。清单外的文件会原样保留。".into();
        page.push(
            Field::new("selected", "已选快照")
                .value(summary(snapshot))
                .readonly(),
        );
        let target_count = review.targets().len();
        page.push(
            Field::new("restore-size", "写入范围")
                .value(format!(
                    "{} 个文件，{}，{} 项恢复为不存在",
                    snapshot.files,
                    status::size_text(snapshot.bytes),
                    target_count - snapshot.files,
                ))
                .readonly(),
        );
        for (index, (location, present)) in review
            .targets()
            .skip(view.restore_page * TARGETS_PER_PAGE)
            .take(TARGETS_PER_PAGE)
            .enumerate()
        {
            let action = if present { "写入" } else { "移除" };
            page.path(
                &format!("restore-target-{index}"),
                &format!("{action} · {}", status::base_name(location.base)),
                &location.relative,
            );
        }
        let pages = target_count.div_ceil(TARGETS_PER_PAGE).max(1);
        if pages > 1 {
            page.push(
                Field::new("restore-page", "目标文件")
                    .value(format!("第 {} 页，共 {pages} 页", view.restore_page + 1))
                    .readonly(),
            );
            page.push(button("restore-previous", "上一页").off(view.restore_page == 0));
            page.push(button("restore-next", "下一页").off(view.restore_page + 1 >= pages));
        }
        page.primary = "restore-confirm".into();
        page.secondary = "restore-cancel".into();
        return page.confirmation(
            Field::new("restore-cancel", "取消"),
            Field::new("restore-confirm", "确认恢复")
                .off(busy || view.locked || view.recover_pending),
            Emphasis::Warning,
        );
    }
    if let Some(roots) = &view.roots {
        page.push(
            Field::new("automatic", "游戏退出后自动备份")
                .note("更改从下次启动游戏起生效")
                .toggle(view.policy.automatic),
        );
        page.push(
            Field::new(
                "portable",
                if roots.emulator.is_some() {
                    "自动发现模拟器存档"
                } else {
                    "自动发现便携存档"
                },
            )
            .note("自动备份使用游戏启动时的设置")
            .toggle(view.policy.discover_portable),
        );
        page.push(
            Field::new("retain", "自动备份保留份数")
                .note("最近一次正常退出的自动备份可额外保留一份")
                .range(1, 20, 1, view.policy.retain as i32),
        );
        for (index, candidate) in view.candidates.iter().take(VISIBLE_CANDIDATES).enumerate() {
            let automatic = view.policy.discover_portable && candidate.recommended;
            let selected = view.policy.selected.contains(&candidate.selection);
            page.push(
                Field::new(format!("candidate-{index}"), label(&candidate.selection))
                    .note(if selected {
                        "已选为备份路径"
                    } else if candidate.selection.base == SaveBase::Prefix {
                        "卸载会保留此前缀，可选中另做快照"
                    } else if automatic {
                        "会自动备份，可明确选中以供卸载前备份"
                    } else {
                        "尚未选择备份"
                    })
                    .toggle(selected),
            );
        }
        for (index, selected) in view.policy.selected.iter().enumerate() {
            page.push(button(format!("remove-{index}"), "移除此路径").note(label(selected)));
        }
        if roots.emulator.is_none() {
            page.push(
                Field::new("manual-base", "相对路径的根目录")
                    .choice(
                        ["游戏目录", "Proton 前缀"],
                        usize::from(view.manual_base == SaveBase::Prefix),
                    )
                    .off(roots.prefix.is_none()),
            );
            page.push(
                Field::new("manual-path", "手动存档路径")
                    .edit(1024)
                    .keep_edit()
                    .value(&view.manual_path),
            );
            page.push(button("manual-add", "添加路径").off(view.manual_path.trim().is_empty()));
        } else {
            page.push(
                Field::new("private-saves", "存档按游戏独立保存")
                    .note("仅备份已提交的存档。卸载游戏和更新运行器都会保留存档。")
                    .readonly(),
            );
        }
        let unselected = || unselected_game_candidates(&view.candidates, &view.policy);
        if game_candidates(&view.candidates).count() > VISIBLE_CANDIDATES {
            page.push(
                Field::new(
                    "too-many-candidates",
                    "游戏目录存档候选超过 60 个，不能在此确认排除",
                )
                .readonly(),
            );
        } else if unselected().any(|candidate| {
            let proof = view.candidate_proofs.get(&candidate.selection);
            proof.is_none() || proof != exclusion_proof(&view.policy, &candidate.selection)
        }) {
            let unverified = unselected()
                .any(|candidate| !view.candidate_proofs.contains_key(&candidate.selection));
            let mut review = button("review-unselected", "确认未选的游戏目录无需备份");
            if unverified && !blocked {
                review = review.note("部分目录无法核对，请检查路径后刷新");
            }
            page.push(review.off(blocked || !view.paths_checked || unverified));
        }
        if view.recover_pending {
            page.push(
                button("recover", "处理上次中断")
                    .confirm(Emphasis::Warning)
                    .off(busy || view.locked),
            );
        }
        if !view.recover_pending {
            page.push(
                button("snapshot", "立即备份")
                    .confirm(Emphasis::Primary)
                    .off(busy || view.locked),
            );
        }
        if roots.emulator.is_none() {
            let mut clear = button("clear-saves", "清除当前已选存档");
            if view.clearance.is_none() {
                clear = clear.note("当前仅允许清除已选的独立前缀存档");
            }
            let clear_available = view.policy.selected.iter().any(|selection| {
                view.clearance.is_some()
                    || (selection.base == SaveBase::Prefix && roots.prefix.is_some())
            });
            page.push(clear.off(blocked || !clear_available));
            if view.exchange.available() {
                page.push(button("exchange-open", "跨设备存档").off(blocked));
            }
        }
    }
    page.push(button("refresh", "刷新").off(busy));
    if view
        .snapshots
        .iter()
        .filter(|snapshot| {
            matches!(
                snapshot.kind,
                SnapshotKind::Automatic | SnapshotKind::UncertainExit
            )
        })
        .count()
        > 1
    {
        page.push(button("clean-backups", "清理旧自动备份").off(blocked));
    }
    let pages = view.snapshot_pages();
    if pages > 1 {
        page.push(
            Field::new("snapshots-page", "快照历史")
                .value(format!("第 {} 页，共 {pages} 页", view.snapshot_page + 1))
                .readonly(),
        );
        page.push(button("snapshots-previous", "上一页").off(busy || view.snapshot_page == 0));
        page.push(button("snapshots-next", "下一页").off(busy || view.snapshot_page + 1 == pages));
    }
    for snapshot in view.visible_snapshots() {
        let restore = if view.roots.is_some() {
            button(format!("restore-{}", snapshot.id), summary(snapshot)).off(blocked)
        } else {
            Field::new(format!("snapshot-{}", snapshot.id), summary(snapshot)).readonly()
        };
        page.row([
            restore,
            button(format!("delete-{}", snapshot.id), "删除快照").off(blocked),
        ]);
    }
    for id in view.unavailable.iter().take(10) {
        page.push(
            Field::new(format!("unavailable-{id}"), "快照校验失败")
                .value(id.to_string())
                .readonly(),
        );
    }
    if view.unavailable.len() > 10 {
        page.push(
            Field::new("more-unavailable", "其他无法读取的快照")
                .value((view.unavailable.len() - 10).to_string())
                .readonly(),
        );
    }
    page.push(button("back", "返回").cancel());
    page.primary = if view.roots.is_none() {
        "refresh"
    } else if view.recover_pending {
        "recover"
    } else {
        "snapshot"
    }
    .into();
    page.secondary = "back".into();
    page
}

fn summary(snapshot: &Snapshot) -> String {
    let kind = match snapshot.kind {
        SnapshotKind::Manual => "手动快照",
        SnapshotKind::Automatic | SnapshotKind::UncertainExit => "自动备份",
        SnapshotKind::BeforeRestore => "恢复前副本",
        SnapshotKind::BeforeClear => "清除前快照",
        SnapshotKind::BeforeUninstall => "卸载前快照",
        SnapshotKind::Received => "对端存档备份",
    };
    format!(
        "{kind} · {} · {} 项",
        date_time(snapshot.created_unix_millis),
        snapshot.files
    )
}

fn date_time(millis: u64) -> String {
    let timestamp = millis / 1000;
    let day = timestamp / 86_400;
    let seconds = timestamp % 86_400;
    let minute = seconds % 3600 / 60;
    let hour = seconds / 3600;
    let date = unix_day(day);
    format!("{date} {hour:02}:{minute:02} UTC")
}

fn unix_day(day: u64) -> String {
    // Gregorian civil date from days since the UNIX epoch. No local timezone
    // is guessed in a portable snapshot's manifest display.
    let day = day + 719_468;
    let era = day / 146_097;
    let day_of_era = day % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day_of_month = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year + u64::from(month <= 2);
    format!("{year:04}-{month:02}-{day_of_month:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaving_the_view_cancels_candidate_inspection() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = Connection::open_in_memory()?;
        let mut archives = Archives::open(temp.path().join("saves"))?;
        let id = Uuid::new_v4();
        archives.view(
            &db,
            id,
            SaveRoots {
                emulator: None,
                game: temp.path().to_owned(),
                entry_dir: None,
                prefix: None,
            },
        )?;
        let cancel = archives.views[&id].read_cancel.clone().unwrap();
        assert!(!cancel.is_cancelled());
        archives.close_view(id);
        assert!(cancel.is_cancelled());
        let event = archives.events().recv_timeout(Duration::from_secs(5))?;
        assert!(archives.handle(&db, event)?.is_empty());
        Ok(())
    }

    #[test]
    fn history_io_failure_retries_after_cooldown_without_refresh_loop() -> Result<()> {
        use std::{fs, os::unix::fs::PermissionsExt};

        let temp = tempfile::tempdir()?;
        let root = temp.path().join("saves");
        fs::create_dir(&root)?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755))?;
        let db = Connection::open_in_memory()?;
        install_schema(&db)?;
        let id = Uuid::new_v4();
        let mut archives = Archives::open(root.clone())?;
        let mut page = Page::new("test", "test");
        archives.details(&db, id, &mut page)?;
        let first = archives.events().recv_timeout(Duration::from_secs(5))?;
        archives.handle(&db, first)?;
        if let Some(HistoryCheck::Failed {
            retry: Some((when, next)),
        }) = archives.history_checked.get_mut(&id)
        {
            assert_eq!(*next, 1);
            *when = Instant::now() + Duration::from_secs(60);
        } else {
            panic!("failed history lookup should be retryable");
        }
        archives.details(&db, id, &mut page)?;
        assert!(!archives.history_pending.contains_key(&id));
        assert!(page
            .fields
            .iter()
            .any(|field| field.key == "save-history-unavailable"));

        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        archives.history_checked.insert(
            id,
            HistoryCheck::Failed {
                retry: Some((Instant::now(), 1)),
            },
        );
        archives.details(&db, id, &mut page)?;
        assert!(archives.history_pending.contains_key(&id));
        let second = archives.events().recv_timeout(Duration::from_secs(5))?;
        archives.handle(&db, second)?;
        assert!(matches!(
            archives.history_checked.get(&id),
            Some(HistoryCheck::Complete)
        ));
        assert!(!root.join(id.to_string()).exists());
        Ok(())
    }

    #[test]
    fn snapshot_pagination_fits_the_page_with_other_controls_at_capacity() -> Result<()> {
        let install = Uuid::new_v4();
        let path_tail = vec!["a".repeat(250); 15].join("/");
        let selected: Vec<_> = (0..128)
            .map(|index| SaveSelection {
                base: SaveBase::Game,
                relative: format!("slot-{index}/{path_tail}").into(),
            })
            .collect();
        let view = View {
            install,
            generation: 1,
            position_version: 0,
            roots: Some(SaveRoots {
                emulator: None,
                game: "/library/game".into(),
                entry_dir: None,
                prefix: None,
            }),
            origin: None,
            clearance: None,
            policy: Policy {
                selected: selected.clone(),
                ..Policy::default()
            },
            revision: 1,
            running: None,
            read_cancel: None,
            candidates: selected
                .into_iter()
                .map(|selection| SaveCandidate {
                    selection,
                    recommended: false,
                })
                .collect(),
            candidate_proofs: BTreeMap::new(),
            snapshots: (0..41)
                .map(|index| Snapshot {
                    id: Uuid::new_v4(),
                    install,
                    created_unix_millis: index,
                    kind: SnapshotKind::Manual,
                    files: 1,
                    bytes: 100,
                    skipped_entries: 0,
                })
                .collect(),
            snapshot_page: 0,
            unavailable: (0..11).map(|_| Uuid::new_v4()).collect(),
            confirm: None,
            confirm_change: None,
            checking: None,
            restore_page: 0,
            change_page: 0,
            manual_base: SaveBase::Game,
            manual_path: String::new(),
            status: String::new(),
            locked: false,
            recover_pending: true,
            paths_checked: false,
            exchange: exchange::Form::default(),
        };
        let page = render(&view);
        assert!(page.fields.len() <= 256);
        assert!(page
            .fields
            .iter()
            .any(|field| field.key == "snapshots-next"));
        assert!(page
            .fields
            .iter()
            .any(|field| field.key == "more-unavailable"));
        wdeck_protocol::send(Vec::new(), &page, wdeck_protocol::EVENT_LIMIT)?;
        Ok(())
    }
}
