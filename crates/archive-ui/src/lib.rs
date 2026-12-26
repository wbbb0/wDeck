//! Actor-facing local save settings, snapshot browser, and restore actions.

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
    issue, Cancellation, InstallGuard, RestoreOutcome, SaveCandidate, SaveIssue, SaveStore,
    Snapshot, SnapshotId, SnapshotKind, SnapshotReview,
};
pub use wdeck_saves::{RootIdentity, SaveBase, SaveRoots, SaveSelection};

const SNAPSHOTS_PER_PAGE: usize = 40;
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
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            automatic: true,
            discover_portable: true,
            retain: 5,
            selected: Vec::new(),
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

pub fn after_exit(
    save_root: &Path,
    guard: InstallGuard,
    roots: &SaveRoots,
    policy: Policy,
) -> Result<Option<Snapshot>> {
    Ok(
        after_run(save_root, guard, roots, policy, SnapshotKind::Automatic)?
            .map(|saved| saved.snapshot),
    )
}

pub fn after_uncertain_exit(
    save_root: &Path,
    guard: InstallGuard,
    roots: &SaveRoots,
    policy: Policy,
) -> Result<Option<Snapshot>> {
    Ok(
        after_run(save_root, guard, roots, policy, SnapshotKind::UncertainExit)?
            .map(|saved| saved.snapshot),
    )
}

pub fn report_after_exit(
    save_root: &Path,
    guard: InstallGuard,
    roots: &SaveRoots,
    policy: Policy,
    successful_exit: bool,
) -> BackupReport {
    let kind = if successful_exit {
        SnapshotKind::Automatic
    } else {
        SnapshotKind::UncertainExit
    };
    let disabled = !policy.automatic;
    BackupReport::new(after_run(save_root, guard, roots, policy, kind), disabled)
}

fn after_run(
    save_root: &Path,
    guard: InstallGuard,
    roots: &SaveRoots,
    policy: Policy,
    kind: SnapshotKind,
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
        // Default unattended discovery is limited to the game directory.
        let portable = SaveRoots {
            game: roots.game.clone(),
            entry_dir: roots.entry_dir.clone(),
            prefix: None,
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

#[derive(Clone, Debug)]
pub enum Outcome {
    Page(Box<Page>),
    Notify(Toast),
    Close,
    SummaryChanged(Uuid),
}

pub struct Archives {
    root: PathBuf,
    active: Option<View>,
    send: Sender<WorkerEvent>,
    receive: Receiver<WorkerEvent>,
    workers: BTreeMap<u64, (Uuid, bool)>,
    revision: u64,
    serial: u64,
    history_pending: BTreeSet<Uuid>,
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
    roots: SaveRoots,
    origin: Option<RootIdentity>,
    policy: Policy,
    revision: u64,
    running: Option<u64>,
    candidates: Vec<SaveCandidate>,
    snapshots: Vec<Snapshot>,
    snapshot_page: usize,
    unavailable: Vec<SnapshotId>,
    confirm: Option<Arc<SnapshotReview>>,
    checking_restore: bool,
    restore_page: usize,
    manual_base: SaveBase,
    manual_path: String,
    status: String,
    locked: bool,
    recover_pending: bool,
}

impl View {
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
    backup: Option<BackupReport>,
}

#[derive(Clone)]
enum Operation {
    Inspect,
    History {
        attempt: usize,
        previous: Option<SnapshotId>,
    },
    ReviewRestore(SnapshotId),
    Snapshot,
    Restore(Arc<SnapshotReview>),
    Recover,
}

#[derive(Default)]
struct WorkResult {
    candidates: Vec<SaveCandidate>,
    snapshots: Vec<Snapshot>,
    unavailable: Vec<SnapshotId>,
    locked: bool,
    recover_pending: bool,
    status: Option<&'static str>,
    notice: Option<&'static str>,
    review: Option<Arc<SnapshotReview>>,
    history: Option<status::Success>,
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
            active: None,
            send,
            receive,
            workers: BTreeMap::new(),
            revision: 0,
            serial: 0,
            history_pending: BTreeSet::new(),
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
            .filter(|_| self.history_pending.len() < 2 && !self.history_pending.contains(&id))
        {
            self.history_pending.insert(id);
            self.serial = self.serial.saturating_add(1);
            let serial = self.serial;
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
                    backup: None,
                });
            });
        }
        let checking = self.history_pending.contains(&id);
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
            || self
                .active
                .as_ref()
                .is_some_and(|view| view.install == id && view.confirm.is_some())
    }

    /// Keep this guard until the original installation row has been removed.
    pub fn removal_guard(&self, id: Uuid) -> Result<InstallGuard> {
        ensure!(
            !self.busy_for(id),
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
        self.active = Some(View {
            install: id,
            roots,
            origin,
            policy: policy(db, id)?,
            revision: 0,
            running: None,
            candidates: Vec::new(),
            snapshots: Vec::new(),
            snapshot_page: 0,
            unavailable: Vec::new(),
            confirm: None,
            checking_restore: false,
            restore_page: 0,
            manual_base: SaveBase::Game,
            manual_path: String::new(),
            status: String::new(),
            locked: false,
            recover_pending: false,
        });
        self.start(Operation::Inspect);
        Ok(self.page().unwrap())
    }

    pub fn page(&self) -> Option<Page> {
        self.active.as_ref().map(render)
    }

    pub fn edit(
        &mut self,
        db: &Connection,
        revision: u64,
        key: &str,
        value: String,
    ) -> Result<Vec<Outcome>> {
        if !self
            .page()
            .is_some_and(|page| page.accepts(revision, key, &value))
        {
            return Ok(Vec::new());
        }
        let current = self.active.as_mut().unwrap();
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
            "snapshot" => {
                self.start(Operation::Snapshot);
                return Ok(self.updated());
            }
            "refresh" => {
                self.start(Operation::Inspect);
                return Ok(self.updated());
            }
            "recover" => {
                self.start(Operation::Recover);
                return Ok(self.updated());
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
                        self.start(Operation::Restore(review));
                    }
                }
                return Ok(self.updated());
            }
            "restore-cancel" => return Ok(self.back()),
            "back" => return Ok(self.back()),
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
                    .strip_prefix("restore-")
                    .and_then(|id| Uuid::parse_str(id).ok())
                {
                    if current
                        .visible_snapshots()
                        .iter()
                        .any(|snapshot| snapshot.id == id)
                    {
                        self.start(Operation::ReviewRestore(id));
                        return Ok(self.updated());
                    }
                }
            }
        }
        if save {
            if let Err(error) = save_policy(db, current.install, &current.policy) {
                current.policy = previous_policy;
                return Err(error);
            }
        }
        Ok(self.updated())
    }

    /// Drop the view and any unsent confirmations. A worker already doing
    /// a backup or restore remains owned by the archive service.
    pub fn leave_view(&mut self) {
        self.active = None;
    }

    pub fn back(&mut self) -> Vec<Outcome> {
        if let Some(view) = &mut self.active {
            if view.checking_restore {
                view.running = None;
                view.checking_restore = false;
                return self.updated();
            }
            if view.confirm.take().is_some() {
                return self.updated();
            }
        }
        self.leave_view();
        vec![Outcome::Close]
    }

    pub fn handle(&mut self, db: &Connection, event: WorkerEvent) -> Result<Vec<Outcome>> {
        self.workers.remove(&event.serial);
        if let Operation::History { attempt, previous } = event.operation {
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
        let matching_view = self.active.as_ref().is_some_and(|view| {
            view.install == event.install && view.running == Some(event.serial)
        });
        let review_only = matches!(event.operation, Operation::ReviewRestore(_));
        let notify = !matches!(
            event.operation,
            Operation::Inspect | Operation::ReviewRestore(_)
        );
        let mut outputs = Vec::new();
        if let Some(report) = event.backup {
            if record_backup(db, event.install, &report).is_ok() {
                outputs.push(Outcome::SummaryChanged(event.install));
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
                    let view = self.active.as_mut().unwrap();
                    if review_only {
                        view.confirm = loaded.review;
                        view.checking_restore = false;
                    } else {
                        view.candidates = loaded.candidates;
                        view.snapshots = loaded.snapshots;
                        view.unavailable = loaded.unavailable;
                        view.locked = loaded.locked;
                        view.recover_pending = loaded.recover_pending;
                    }
                    view.status = loaded.status.unwrap_or_default().into();
                    view.running = None;
                    outputs.extend(self.updated());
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
                    let view = self.active.as_mut().unwrap();
                    view.status = message.into();
                    view.recover_pending |= issue(&error) == SaveIssue::RecoveryNeeded;
                    view.running = None;
                    view.checking_restore = false;
                    outputs.extend(self.updated());
                }
                if notify {
                    outputs.push(notice_for(event.install, event.serial, message));
                }
            }
        }
        Ok(outputs)
    }

    fn updated(&mut self) -> Vec<Outcome> {
        self.revision = self.revision.saturating_add(1);
        if let Some(view) = &mut self.active {
            view.revision = self.revision;
            vec![Outcome::Page(Box::new(render(view)))]
        } else {
            Vec::new()
        }
    }

    fn start(&mut self, operation: Operation) {
        let Some(view) = self.active.as_mut() else {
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
        view.checking_restore = matches!(operation, Operation::ReviewRestore(_));
        if !view.checking_restore {
            view.snapshot_page = 0;
        }
        view.restore_page = 0;
        view.confirm = None;
        view.status = String::new();
        self.workers.insert(
            serial,
            (
                view.install,
                matches!(
                    operation,
                    Operation::Snapshot | Operation::Restore(_) | Operation::Recover
                ),
            ),
        );
        let id = view.install;
        let root = self.root.clone();
        let roots = view.roots.clone();
        let origin = view.origin.clone();
        let policy = view.policy.clone();
        let send = self.send.clone();
        std::thread::spawn(move || {
            let mut backup = None;
            let result = run(
                &root,
                id,
                &roots,
                origin.as_ref(),
                &policy,
                &operation,
                &mut backup,
            );
            if matches!(operation, Operation::Snapshot) && backup.is_none() {
                backup = result.as_ref().err().map(BackupReport::failure);
            }
            let _ = send.send(WorkerEvent {
                install: id,
                serial,
                result,
                operation,
                backup,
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
    roots: &SaveRoots,
    origin: Option<&RootIdentity>,
    policy: &Policy,
    operation: &Operation,
    backup: &mut Option<BackupReport>,
) -> Result<WorkResult> {
    let store = SaveStore::open(root)?;
    if let Operation::ReviewRestore(snapshot) = operation {
        let lock = store.lock_for(id, roots, origin)?;
        let review = store.review_snapshot(&lock, *snapshot)?;
        return Ok(WorkResult {
            review: Some(Arc::new(review)),
            ..Default::default()
        });
    }
    let mutating_guard = (!matches!(operation, Operation::Inspect))
        .then(|| store.lock_for(id, roots, origin))
        .transpose()?;
    let discovery = match &mutating_guard {
        Some(guard) => store.discover_guarded(guard, roots),
        None => store.discover_with_origin(roots, origin),
    };
    let wrong_origin = origin.is_some()
        && discovery.as_ref().is_err_and(|error| {
            matches!(
                issue(error),
                SaveIssue::Changed | SaveIssue::Unavailable | SaveIssue::UnsafePath
            )
        });
    let discovery_status = discovery.as_ref().err().map(|error| problem(issue(error)));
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
                ..Default::default()
            });
        }
        Err(error) => return Err(error),
    };
    let notice = match operation {
        Operation::Inspect | Operation::History { .. } | Operation::ReviewRestore(_) => None,
        Operation::Recover => match store.recover(&guard, roots)? {
            RestoreOutcome::Clean => None,
            RestoreOutcome::Restored { .. } => Some("存档恢复已完成"),
            RestoreOutcome::RolledBack { .. } => Some("已回滚中断的存档恢复"),
        },
        Operation::Snapshot => {
            let selected = effective(&store, &guard, roots, policy)?;
            if selected.is_empty() {
                *backup = Some(BackupReport::new(Ok(None), false));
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
                *backup = Some(BackupReport::new(
                    Ok(Some(status::Success::new(snapshot, review.as_ref()))),
                    false,
                ));
                Some("存档快照已创建")
            }
        }
        Operation::Restore(review) => {
            store.restore_reviewed(&guard, roots, review, &Cancellation::default())?;
            Some("已恢复所选快照，恢复前存档已备份")
        }
    };
    let recover_pending = store.needs_recovery(&guard)?;
    let status = if recover_pending {
        Some(problem(SaveIssue::RecoveryNeeded))
    } else {
        discovery_status
    };
    let listing = store.list_with_issues(&guard)?;
    Ok(WorkResult {
        candidates,
        snapshots: listing.snapshots,
        unavailable: listing.unavailable,
        locked: wrong_origin,
        notice,
        recover_pending,
        status,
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
    let mut page = Page::new(format!("saves:{}", view.install), "存档").style(Style::List);
    page.revision = view.revision;
    page.error = view.status.clone();
    if busy {
        page.note = "正在处理存档".into();
    }
    if view.checking_restore {
        page.style = Style::Confirm;
        page.note = "正在核对所选快照的写入范围".into();
        page.push(button("restore-cancel", "取消").cancel());
        page.secondary = "restore-cancel".into();
        return page;
    }
    if let Some(review) = &view.confirm {
        const TARGETS_PER_PAGE: usize = 16;
        let snapshot = review.snapshot();
        page.style = Style::Confirm;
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
        page.push(
            button("restore-confirm", "确认恢复")
                .confirm(Emphasis::Warning)
                .off(busy || view.locked || view.recover_pending),
        );
        page.push(button("restore-cancel", "取消").cancel());
        page.primary = "restore-confirm".into();
        page.secondary = "restore-cancel".into();
        return page;
    }
    page.push(
        Field::new("automatic", "游戏退出后自动备份")
            .note("更改从下次启动游戏起生效")
            .toggle(view.policy.automatic),
    );
    page.push(
        Field::new("portable", "自动发现便携存档")
            .note("自动备份使用游戏启动时的设置")
            .toggle(view.policy.discover_portable),
    );
    page.push(
        Field::new("retain", "每类自动备份的保留份数")
            .note("正常退出与退出状态未确认的备份分别保留")
            .range(1, 20, 1, view.policy.retain as i32),
    );
    for (index, candidate) in view.candidates.iter().take(60).enumerate() {
        let automatic = view.policy.discover_portable && candidate.recommended;
        let selected = view.policy.selected.contains(&candidate.selection);
        page.push(
            Field::new(format!("candidate-{index}"), label(&candidate.selection))
                .note(if automatic || selected {
                    "参与下次备份核对"
                } else {
                    "尚未选择备份"
                })
                .toggle(automatic || selected)
                .off(automatic),
        );
    }
    for (index, selected) in view.policy.selected.iter().enumerate() {
        page.push(button(format!("remove-{index}"), "移除此路径").note(label(selected)));
    }
    page.push(
        Field::new("manual-base", "相对路径的根目录")
            .choice(
                ["游戏目录", "Proton 前缀"],
                usize::from(view.manual_base == SaveBase::Prefix),
            )
            .off(view.roots.prefix.is_none()),
    );
    page.push(
        Field::new("manual-path", "手动存档路径")
            .edit(1024)
            .value(&view.manual_path),
    );
    page.push(button("manual-add", "添加路径").off(view.manual_path.trim().is_empty()));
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
    page.push(button("refresh", "刷新").off(busy));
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
        page.push(
            button(format!("restore-{}", snapshot.id), summary(snapshot))
                .off(busy || view.locked || view.recover_pending),
        );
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
    page.primary = if view.recover_pending {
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
        SnapshotKind::Automatic => "自动快照",
        SnapshotKind::BeforeRestore => "恢复前副本",
        SnapshotKind::UncertainExit => "退出状态未确认",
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
        assert!(!archives.history_pending.contains(&id));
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
        assert!(archives.history_pending.contains(&id));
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
            roots: SaveRoots {
                game: "/library/game".into(),
                entry_dir: None,
                prefix: None,
            },
            origin: None,
            policy: Policy {
                selected: selected.clone(),
                ..Policy::default()
            },
            revision: 1,
            running: None,
            candidates: selected
                .into_iter()
                .map(|selection| SaveCandidate {
                    selection,
                    recommended: false,
                })
                .collect(),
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
            checking_restore: false,
            restore_page: 0,
            manual_base: SaveBase::Game,
            manual_path: String::new(),
            status: String::new(),
            locked: false,
            recover_pending: true,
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
