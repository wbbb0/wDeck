//! Actor-facing local save settings, snapshot browser, and restore actions.

use anyhow::{ensure, Result};
use crossbeam_channel::{unbounded, Receiver, Sender};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use uuid::Uuid;
use wdeck_protocol::{Emphasis, Field, Page, Style, Toast};
use wdeck_saves::{
    issue, Cancellation, InstallGuard, RestoreOutcome, SaveCandidate, SaveIssue, SaveStore,
    Snapshot, SnapshotId, SnapshotKind,
};
pub use wdeck_saves::{RootIdentity, SaveBase, SaveRoots, SaveSelection};

const SNAPSHOTS_PER_PAGE: usize = 40;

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

fn install_schema(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS archive_policy (
        installation TEXT PRIMARY KEY NOT NULL,
        policy       TEXT NOT NULL
    );",
    )?;
    Ok(())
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
    after_run(save_root, guard, roots, policy, SnapshotKind::Automatic)
}

pub fn after_uncertain_exit(
    save_root: &Path,
    guard: InstallGuard,
    roots: &SaveRoots,
    policy: Policy,
) -> Result<Option<Snapshot>> {
    after_run(save_root, guard, roots, policy, SnapshotKind::UncertainExit)
}

fn after_run(
    save_root: &Path,
    guard: InstallGuard,
    roots: &SaveRoots,
    policy: Policy,
    kind: SnapshotKind,
) -> Result<Option<Snapshot>> {
    if !policy.automatic {
        return Ok(None);
    }
    validate_policy(&policy)?;
    let store = SaveStore::open(save_root)?;
    let selected = effective(&store, &guard, roots, &policy)?;
    if selected.is_empty() {
        return Ok(None);
    }
    Ok(Some(store.snapshot(
        &guard,
        roots,
        &selected,
        kind,
        policy.retain,
        &Cancellation::default(),
    )?))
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
}

pub struct Archives {
    root: PathBuf,
    active: Option<View>,
    send: Sender<WorkerEvent>,
    receive: Receiver<WorkerEvent>,
    mutating_workers: BTreeMap<u64, Uuid>,
    revision: u64,
    serial: u64,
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
    confirm: Option<SnapshotId>,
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
}

#[derive(Clone, Copy)]
enum Operation {
    Inspect,
    Snapshot,
    Restore(SnapshotId),
    Recover,
}

struct WorkResult {
    candidates: Vec<SaveCandidate>,
    snapshots: Vec<Snapshot>,
    unavailable: Vec<SnapshotId>,
    locked: bool,
    recover_pending: bool,
    status: Option<&'static str>,
    notice: Option<&'static str>,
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
            mutating_workers: BTreeMap::new(),
            revision: 0,
            serial: 0,
        })
    }

    pub fn events(&self) -> &Receiver<WorkerEvent> {
        &self.receive
    }

    pub fn busy(&self) -> bool {
        !self.mutating_workers.is_empty()
    }

    pub fn busy_for(&self, id: Uuid) -> bool {
        self.mutating_workers.values().any(|install| *install == id)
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
            "restore-confirm" => {
                if let Some(id) = current.confirm.take() {
                    if current
                        .visible_snapshots()
                        .iter()
                        .any(|snapshot| snapshot.id == id)
                    {
                        self.start(Operation::Restore(id));
                    }
                }
                return Ok(self.updated());
            }
            "restore-cancel" => current.confirm = None,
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
                        current.confirm = Some(id);
                        current.status.clear();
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

    pub fn back(&mut self) -> Vec<Outcome> {
        if self
            .active
            .as_mut()
            .is_some_and(|view| view.confirm.take().is_some())
        {
            return self.updated();
        }
        self.active = None;
        vec![Outcome::Close]
    }

    pub fn handle(&mut self, _db: &Connection, event: WorkerEvent) -> Result<Vec<Outcome>> {
        self.mutating_workers.remove(&event.serial);
        let matching_view = self.active.as_ref().is_some_and(|view| {
            view.install == event.install && view.running == Some(event.serial)
        });
        let notify = !matches!(event.operation, Operation::Inspect);
        let mut outputs = Vec::new();
        match event.result {
            Ok(loaded) => {
                if matching_view {
                    let view = self.active.as_mut().unwrap();
                    view.candidates = loaded.candidates;
                    view.snapshots = loaded.snapshots;
                    view.unavailable = loaded.unavailable;
                    view.status = loaded.status.unwrap_or_default().into();
                    view.locked = loaded.locked;
                    view.recover_pending = loaded.recover_pending;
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
        view.snapshot_page = 0;
        view.confirm = None;
        view.status = String::new();
        if !matches!(operation, Operation::Inspect) {
            self.mutating_workers.insert(serial, view.install);
        }
        let id = view.install;
        let root = self.root.clone();
        let roots = view.roots.clone();
        let origin = view.origin.clone();
        let policy = view.policy.clone();
        let send = self.send.clone();
        std::thread::spawn(move || {
            let result = run(&root, id, &roots, origin.as_ref(), &policy, operation);
            let _ = send.send(WorkerEvent {
                install: id,
                serial,
                result,
                operation,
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
    operation: Operation,
) -> Result<WorkResult> {
    let store = SaveStore::open(root)?;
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
            });
        }
        Err(error) => return Err(error),
    };
    let notice = match operation {
        Operation::Inspect => None,
        Operation::Recover => match store.recover(&guard, roots)? {
            RestoreOutcome::Clean => None,
            RestoreOutcome::Restored { .. } => Some("存档恢复已完成"),
            RestoreOutcome::RolledBack { .. } => Some("已回滚中断的存档恢复"),
        },
        Operation::Snapshot => {
            let selected = effective(&store, &guard, roots, policy)?;
            if selected.is_empty() {
                Some("先选择要备份的存档路径")
            } else {
                store.snapshot(
                    &guard,
                    roots,
                    &selected,
                    SnapshotKind::Manual,
                    policy.retain,
                    &Cancellation::default(),
                )?;
                Some("存档快照已创建")
            }
        }
        Operation::Restore(id) => {
            store.restore(&guard, roots, id, &Cancellation::default())?;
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
    let base = match selection.base {
        SaveBase::Game => "游戏目录",
        SaveBase::Prefix => "Proton 前缀",
    };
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
    if let Some(snapshot) = view.confirm.and_then(|id| {
        view.visible_snapshots()
            .iter()
            .find(|snapshot| snapshot.id == id)
    }) {
        page.style = Style::Confirm;
        page.note = "应用所选快照前会保存一份现用存档。".into();
        page.push(
            Field::new("selected", "已选快照")
                .value(summary(snapshot))
                .readonly(),
        );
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
        page.push(
            Field::new(format!("candidate-{index}"), label(&candidate.selection))
                .toggle(automatic || view.policy.selected.contains(&candidate.selection))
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
    let timestamp = snapshot.created_unix_millis / 1000;
    let day = timestamp / 86_400;
    let seconds = timestamp % 86_400;
    let minute = seconds % 3600 / 60;
    let hour = seconds / 3600;
    let date = unix_day(day);
    format!(
        "{kind} · {date} {hour:02}:{minute:02} UTC · {} 项",
        snapshot.files
    )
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
