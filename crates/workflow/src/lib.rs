//! Actor-owned import wizard and worker dispatch. Only the caller's actor
//! accesses SQLite; file and metadata work report results over the event channel.

mod diagnostics;
mod discovery;
#[cfg(test)]
mod draft_tests;
mod editor;
mod entry;
mod failure_log;
mod icons;
mod lifecycle;
mod local_worker;
mod maintenance;
pub mod makers;
#[cfg(test)]
mod metadata_tests;
mod model;
mod network;
mod operations;
mod pages;
mod previews;
mod progress;
mod submission;
mod tiles;
mod worker;

pub use lifecycle::ClosePolicy;
#[doc(hidden)]
pub use local_worker::metadata_worker_main;
pub use local_worker::LocalBackend;
pub use model::{task_key, Installation, ManagedRoot};
pub use network::remote_volume_family;
pub use worker::WorkerEvent;

use anyhow::{anyhow, ensure, Result};
use crossbeam_channel::{unbounded, Receiver, Sender};
use model::{
    ArtworkRequest, FailurePresentation, PendingMetadata, Slot, Step, Task, IMAGE_PAGE_SIZE,
};
use operations::OperationView;
use rusqlite::{params, Connection, Transaction};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use uuid::Uuid;
use wdeck_metadata::{ApprovedQuery, ImageSource, Visibility};
use wdeck_protocol::{Card, Page, Pick, PickedPath, Runner, Toast};
use wdeck_storage::{
    self as storage, Cancellation, ImportMode, ImportPlan, Issue, Job, JobState, RarBackend,
    SessionPassword,
};
use worker::{Action, Active, Completion, EntrySource, Metadata, Work};

const MAX_STAGING_RECHECKS: u8 = 3;

const MAX_METADATA_WORKERS: usize = 4;
const SAVE_IMAGES_FAILED: &str = "保存图片失败，已保留选择，请检查空间后重试";

#[derive(Clone, Debug)]
pub enum Outcome {
    Progress(String),
    ProxyEvidence(String, bool),
    Inform(&'static str),
    Show(String),
    Dismiss(String),
    /// The actor durably saved this wizard's selection.
    Submitted(String),
    /// The current detail action resumed a background import.
    Resumed(String),
    Notify(Toast),
    ImportFailed(Toast),
    OpenPicker(Pick, PathBuf),
    Published(Box<Installation>),
}

#[cfg(test)]
fn shown_task(outcomes: Vec<Outcome>) -> String {
    let [Outcome::Show(key)] = outcomes.as_slice() else {
        panic!("expected a single task route, got {outcomes:?}");
    };
    key.clone()
}

// Another test's fork can retain a staging lock or an executable writer
// until exec, even with CLOEXEC. Keep fake worker launches in their own process.
#[cfg(test)]
fn isolated_worker_test() -> Result<bool> {
    const CHILD: &str = "WDECK_WORKFLOW_TEST_CHILD";
    let thread = std::thread::current();
    let test = thread.name().expect("named test thread");
    if let Some(expected) = std::env::var_os(CHILD) {
        assert_eq!(expected, test);
        eprintln!("{test}");
        return Ok(true);
    }
    let output = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", test, "--nocapture"])
        .env(CHILD, test)
        .output()?;
    // A filter matching zero tests also exits successfully.
    ensure!(
        output.status.success()
            && String::from_utf8_lossy(&output.stderr)
                .lines()
                .any(|line| line == test),
        "{output:?}"
    );
    Ok(false)
}

/// Decryption passwords are scoped to the selected archive, not to the
/// temporary copy's random path or to a filename shared across servers.
#[derive(Eq, PartialEq)]
enum ArchiveKey {
    Local(PathBuf),
    Remote(wdeck_protocol::RemotePath),
}
impl ArchiveKey {
    fn of(task: &Task) -> Option<Self> {
        if let Some(remote) = &task.remote {
            Some(Self::Remote(remote.location.clone()))
        } else {
            task.source.clone().map(Self::Local)
        }
    }
}
pub struct Workflow {
    root: PathBuf,
    art_dir: PathBuf,
    network: network::Network,
    tasks: BTreeMap<String, Task>,
    operations: BTreeMap<String, OperationView>,
    send: Sender<WorkerEvent>,
    receive: Receiver<WorkerEvent>,
    pending: VecDeque<(String, Work)>,
    active: Option<Active>,
    metadata_workers: BTreeMap<String, u64>,
    network_epoch: std::sync::Arc<std::sync::atomic::AtomicU64>,
    saving: BTreeMap<String, (u64, Option<Uuid>)>,
    inspection: Option<u64>,
    foreground_import: Option<String>,
    discovery: discovery::Discovery,
    previews: previews::Previews,
    #[cfg(test)]
    test_metadata_requests: Option<Sender<(String, u64, Action)>>,
    parked: BTreeSet<String>,
    pickers: HashMap<String, Pick>,
    passwords: VecDeque<(ArchiveKey, Arc<SessionPassword>)>,
    rar: Option<RarBackend>,
    local_backend: Option<LocalBackend>,
    token: u64,
    protected_roots: Vec<PathBuf>,
    file_action_roots: Vec<PathBuf>,
    move_roots: storage::MoveRoots,
    protection_epoch: u64,
    source_protection_complete: bool,
    source_protection_probe: Option<worker::ProtectionProbe>,
    approved_moves: BTreeSet<Uuid>,
}

impl Workflow {
    pub fn open(db: &Connection, root: PathBuf, art_dir: PathBuf) -> Result<Self> {
        Self::open_protected(db, root, art_dir, Vec::new())
    }

    /// Inject the session's protection list before any persisted work can run.
    pub fn open_protected(
        db: &Connection,
        root: PathBuf,
        art_dir: PathBuf,
        roots: Vec<PathBuf>,
    ) -> Result<Self> {
        Self::open_with_roots(db, root, art_dir, roots, storage::MoveRoots::default())
    }

    pub fn open_with_roots(
        db: &Connection,
        root: PathBuf,
        art_dir: PathBuf,
        mut roots: Vec<PathBuf>,
        move_roots: storage::MoveRoots,
    ) -> Result<Self> {
        ensure!(
            root.is_absolute() && art_dir.is_absolute(),
            "library and artwork roots must be absolute"
        );
        normalize_protected(&mut roots)?;
        storage::install_schema(db)?;
        makers::init(db)?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS workflow_tasks(
            task_key TEXT PRIMARY KEY NOT NULL, data TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS workflow_art_stages(id TEXT PRIMARY KEY NOT NULL, owner TEXT NOT NULL);
        CREATE VIEW IF NOT EXISTS network_transfers AS
        SELECT task_key, json_extract(data,'$.id') AS job_id,
          json_extract(data,'$.remote.location.key') AS connection_id,
          json_extract(data,'$.remote.location.revision') AS endpoint_revision,
          json_extract(data,'$.remote.location.parts') AS components,
          json_extract(data,'$.step') AS step
        FROM workflow_tasks WHERE json_type(data,'$.remote')='object';",
        )?;
        let mut statement = db.prepare("SELECT task_key, data FROM workflow_tasks")?;
        const LEGACY_DRAFT: &str = "import:draft";
        let mut tasks = BTreeMap::new();
        let mut legacy_draft_key = None;
        for row in statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })? {
            let (key, data) = row?;
            let mut task: Task = serde_json::from_str(&data)?;
            if task.existing.is_some() && task.relocation.is_none() {
                // Pre-v4 editor rows were never confirmed file operations.
                continue;
            }
            if let Some(previous) = &mut task.relocation {
                if let Ok(entry) = previous.relative_entry() {
                    previous.entry = entry.to_path_buf();
                }
            }
            task.restore_metadata();
            if task.is_draft() && task.mode == Some(ImportMode::Move) {
                task.reset_source_mode();
                task.message = "重启后已取消移动选择，请核对处理方式。".into();
            }
            if matches!(
                task.step,
                Step::Source
                    | Step::Creating
                    | Step::Preparing
                    | Step::Artwork
                    | Step::Metadata
                    | Step::Entry
                    | Step::Confirm
            ) && task.relocation.is_none()
            {
                if task.step == Step::Artwork {
                    task.step = Step::Metadata;
                }
                task.query = task
                    .source
                    .as_deref()
                    .filter(|_| task.single_package())
                    .map(|path| source_query(path, false).to_owned())
                    .unwrap_or_else(|| task.name.clone());
                task.editor.provider = task
                    .runner
                    .platform()
                    .is_none()
                    .then_some(wdeck_metadata::Provider::Vndb);
                task.editor.auto_title = task.retained_metadata.is_none()
                    && task.source.as_ref().is_some_and(|s| {
                        task.name == source_title(s, task.source_directory == Some(true))
                    });
                task.init_folder();
            }
            task.bump();
            let key = if key == LEGACY_DRAFT {
                let key = task_key(task.id);
                legacy_draft_key = Some(key.clone());
                key
            } else {
                key
            };
            ensure!(
                tasks.insert(key, task).is_none(),
                "duplicate workflow task key"
            );
        }
        drop(statement);
        if let Some(key) = legacy_draft_key {
            db.execute(
                "UPDATE workflow_tasks SET task_key = ?1 WHERE task_key = ?2",
                params![key, LEGACY_DRAFT],
            )?;
        }
        let (send, receive) = unbounded();
        let mut result = Self {
            root,
            art_dir,
            tasks,
            operations: BTreeMap::new(),
            send,
            receive,
            pending: VecDeque::new(),
            active: None,
            network: Default::default(),
            metadata_workers: BTreeMap::new(),
            network_epoch: Default::default(),
            saving: BTreeMap::new(),
            inspection: None,
            foreground_import: None,
            discovery: Default::default(),
            previews: Default::default(),
            #[cfg(test)]
            test_metadata_requests: None,
            parked: BTreeSet::new(),
            pickers: HashMap::new(),
            passwords: VecDeque::new(),
            rar: RarBackend::discover(),
            local_backend: LocalBackend::discover(),
            token: 0,
            protected_roots: roots,
            file_action_roots: Vec::new(),
            move_roots,
            protection_epoch: 0,
            source_protection_complete: true,
            source_protection_probe: None,
            approved_moves: BTreeSet::new(),
        };
        for intent in storage::pending_operations(db)? {
            let key = result.remember_operation(intent.clone(), "正在核对中断的文件操作");
            result.pending.push_back((key, Work::Inspect(intent)));
        }
        let keys: Vec<_> = result
            .tasks
            .iter()
            .filter(|(_, task)| !task.is_draft())
            .map(|(key, _)| key.clone())
            .collect();
        for key in keys {
            let id = result.tasks[&key].id;
            let Some(job) = storage::load(db, id)? else {
                if let Some(task) = result
                    .tasks
                    .get_mut(&key)
                    .filter(|task| task.step == Step::Creating)
                {
                    task.issue = Some(Issue::Review);
                }
                continue;
            };
            if result.operations.contains_key(&key) {
                let task = result.task(&key)?;
                task.prepared = Some(std::sync::Arc::new(job));
                task.step = Step::Review;
            } else {
                result.restore_task(db, &key, job)?;
                result.request_discovery(&key);
            }
        }
        result.reap_interrupted_stages(db)?;
        result.dispatch();
        result.inspect_next();
        Ok(result)
    }

    pub fn events(&self) -> &Receiver<WorkerEvent> {
        &self.receive
    }

    pub fn busy(&self) -> bool {
        self.active.is_some()
            || self.network.active.is_some()
            || !self.pending.is_empty()
            || self.inspection.is_some()
            || !self.metadata_workers.is_empty()
            || !self.saving.is_empty()
    }

    /// The shared importer also hosts idle drafts, pickers and recovery views.
    /// Completed storage history does not require a live client.
    pub fn can_release_ui(&self) -> bool {
        self.tasks.is_empty()
            && self.operations.is_empty()
            && self.pickers.is_empty()
            && !self.busy()
    }

    pub fn editing(&self, install: &Uuid) -> bool {
        self.editing_key(install).is_some()
    }

    fn editing_key(&self, install: &Uuid) -> Option<&str> {
        self.tasks.iter().find_map(|(key, task)| {
            (task.step != Step::Done
                && task
                    .existing
                    .as_ref()
                    .or(task.relocation.as_ref())
                    .is_some_and(|existing| existing.id == *install))
            .then_some(key.as_str())
        })
    }

    fn invalidate_protection(&mut self) {
        self.protection_epoch = self.protection_epoch.saturating_add(1);
        self.invalidate_discovery();
        self.revoke_early_icons(None);
        self.invalidate_operation_protection();
        for task in self.tasks.values_mut() {
            if task.submitted()
                && task.step == Step::Publishing
                && (task.mode == Some(ImportMode::Move) || task.replacement.is_some())
            {
                task.require_review(Issue::Review);
            }
        }
        for active in self.active.iter().chain(&self.network.active) {
            if active.staging_pass.is_none() {
                active.cancel.cancel();
            }
        }
    }

    /// Refresh protected installs, runtime prefixes and externally-managed
    /// roots. A writable library container is not an installed game root.
    pub fn set_protected_roots(&mut self, mut roots: Vec<PathBuf>) -> Result<()> {
        normalize_protected(&mut roots)?;
        if self.protected_roots != roots {
            self.protected_roots = roots;
            self.invalidate_protection();
        }
        Ok(())
    }

    /// An incomplete library index can revoke work even when no previously
    /// known protected path changed. Previously authorized cleanup retains
    /// its journal and continues through the normal recovery checks.
    pub fn set_source_protection_complete(&mut self, complete: bool) {
        if self.source_protection_complete != complete {
            self.source_protection_complete = complete;
            self.invalidate_protection();
        }
    }

    pub fn set_source_protection_probe(&mut self, probe: fn() -> Result<Vec<PathBuf>>) {
        self.source_protection_probe = Some(probe);
    }

    pub fn source_protection_allows(&self, key: &str, action: &str) -> bool {
        self.source_protection_complete
            || match action {
                "trash" | "operation-restore" | "replace" | "recheck-move" | "confirm-move" => {
                    false
                }
                "confirm" => self.tasks.get(key).is_some_and(|task| {
                    task.existing.is_some()
                        && task.relocation.is_none()
                        && task.replacement.is_none()
                }),
                _ => true,
            }
    }

    /// Opt in only to trusted Downloads and Games roots of the current user.
    pub fn set_move_roots(&mut self, roots: Vec<PathBuf>) -> Result<()> {
        let roots = storage::MoveRoots::new(roots)?;
        if self.move_roots != roots {
            self.move_roots = roots;
            self.previews.invalidate_all();
            self.invalidate_protection();
            for task in self.tasks.values_mut() {
                if task.is_draft() && task.mode == Some(ImportMode::Move) {
                    task.reset_source_mode();
                    task.message = "移动范围已变化，请核对处理方式。".into();
                }
                task.preview_plan = None;
                task.plan_check = None;
                task.bump();
            }
        }
        Ok(())
    }

    pub fn set_rar_backend(&mut self, backend: Option<RarBackend>) {
        self.rar = backend;
    }

    pub fn set_local_backend(&mut self, backend: Option<LocalBackend>) {
        self.local_backend = backend;
        self.inspect_next();
    }

    /// Whether this route still points to an unsubmitted import.
    pub fn is_draft(&self, key: &str) -> bool {
        self.tasks.get(key).is_some_and(Task::is_draft)
    }

    pub fn draft_id(&self, key: &str) -> Option<Uuid> {
        self.tasks
            .get(key)
            .filter(|task| task.is_draft())
            .map(|task| task.id)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// A new default applies only to tasks created after this change.
    pub fn set_root(&mut self, root: PathBuf) -> Result<()> {
        self.save_root(root, |_| Ok(()))
    }

    /// Publish a validated default only after its durable preference succeeds.
    pub fn save_root(
        &mut self,
        root: PathBuf,
        persist: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<()> {
        ensure!(
            root.is_absolute() && root.file_name().is_some(),
            "library root must be an absolute directory path"
        );
        persist(&root)?;
        self.root = root;
        Ok(())
    }

    pub fn cards(&self) -> Vec<Card> {
        self.tasks
            .iter()
            .filter(|(key, task)| {
                !task.hidden
                    && !self.parked.contains(key.as_str())
                    && !self.operations.contains_key(*key)
            })
            .map(|(key, task)| Card {
                id: key.clone(),
                title: if task.is_draft() && task.source.is_none() {
                    "添加游戏".into()
                } else {
                    task.title()
                },
                subtitle: if let Some(parent) = task
                    .source
                    .as_deref()
                    .filter(|_| task.is_draft())
                    .and_then(Path::parent)
                    .filter(|path| !path.as_os_str().is_empty())
                {
                    format!("{} · {}", pages::status(task), parent.display())
                } else {
                    self.storage_status(key, task)
                        .unwrap_or_else(|| pages::status(task))
                        .into()
                },
                art: task.art.icon.clone(),
                attention: task.issue.is_some()
                    || matches!(
                        task.step,
                        Step::Confirm | Step::ReplaceConfirm | Step::TrashConfirm
                    ),
                ..Default::default()
            })
            .chain(
                self.operations
                    .iter()
                    .filter(|(key, _)| !self.parked.contains(key.as_str()))
                    .map(|(key, view)| {
                        let mut card = view.card(key, self.tasks.get(key));
                        if self.pending.iter().any(|(pending, _)| pending == key) {
                            card.subtitle = "等待存储任务".into();
                        }
                        card
                    }),
            )
            .collect()
    }

    pub fn has_card(&self, key: &str) -> bool {
        !self.parked.contains(key)
            && (self.operations.contains_key(key)
                || self.tasks.get(key).is_some_and(|task| !task.hidden))
    }

    /// The session can offer an existing library entry without opening the file.
    /// This is for navigation only. Storage validates ownership separately.
    pub fn local_draft_source(&self, key: &str) -> Option<&Path> {
        let task = self.tasks.get(key)?;
        if task.is_draft() && task.remote.is_none() {
            task.source.as_deref()
        } else {
            None
        }
    }

    /// Identity is advisory for duplicate detection. Publication still checks
    /// the full path, worker manifest, user confirmation and active generation.
    pub fn pending_identity(&self, key: &str) -> Option<(wdeck_protocol::PlatformId, u64)> {
        let task = self.tasks.get(key)?;
        if !task.new_import() || task.page_step() != Step::Confirm {
            return None;
        }
        Some((task.runner.platform()?, task.nup.as_ref()?.native_id))
    }

    pub fn import_header(&self, key: &str) -> Option<wdeck_protocol::ImportHeader> {
        let task = self.tasks.get(key).filter(|t| t.new_import())?;
        Some(task.header(self.storage_status(key, task)))
    }

    pub fn page(&self, task_key: &str) -> Option<Page> {
        let mut page = self.task_page(task_key)?;
        if let Some(task) = self.tasks.get(task_key).filter(|t| t.new_import()) {
            if !self.operations.contains_key(task_key) {
                if task.confirm_cancel && task.can_cancel_import() {
                    page = pages::cancel_confirmation(task);
                } else if task.can_cancel_import()
                    && !page.dialog()
                    && task.editor.overlay == editor::Overlay::None
                    && task.preview.is_none()
                    && task.reveal.is_none()
                {
                    page.push(
                        wdeck_protocol::Field::new("cancel-import", "取消导入")
                            .action()
                            .footer(
                                wdeck_protocol::Nav::Select,
                                wdeck_protocol::Emphasis::Warning,
                            ),
                    );
                }
                if !page.tabs {
                    page.steps.clear();
                }
                if matches!(task.step, Step::Preparing | Step::Publishing) && !task.editor.frozen {
                    page.progress.clear();
                }
                page.import = self.import_header(task_key);
            }
        }
        Some(page)
    }

    fn task_page(&self, task_key: &str) -> Option<Page> {
        let task = self.tasks.get(task_key);
        if let Some(task) = task.filter(|task| task.sample_prompt && self.can_sample(task)) {
            return Some(pages::sample_confirmation(task));
        }
        if let Some(task) = task.filter(|task| {
            task.import_failed() && task.failure_presentation == FailurePresentation::Open
        }) {
            return Some(pages::failure(
                task,
                self.can_sample(task),
                self.operations.contains_key(task_key),
            ));
        }
        if let Some(view) = self.operations.get(task_key) {
            let mut page = view.page(task_key);
            if self.pending.iter().any(|(pending, _)| pending == task_key) {
                page.note = "等待存储任务".into();
            } else if let Some(progress) = self.tasks.get(task_key).and_then(|task| task.progress) {
                page.progress = pages::verified_label(progress);
            }
            if view.is_reviewing() && task.is_some_and(Task::import_failed) {
                page.push(pages::failure_link());
            }
            return Some(page);
        }
        let task = task?;
        let metadata_running = self.metadata_workers.contains_key(task_key);
        let mut page = pages::page(
            task_key,
            task,
            &self.task_move_roots(task),
            metadata_running,
            self.can_sample(task),
        );
        if task.editor.frozen {
            return Some(page.waiting(if task.new_import() {
                "正在保存导入资料"
            } else {
                "正在保存选中的图片"
            }));
        }
        if let Some(status) = self.storage_status(task_key, task) {
            if task.progress.is_some() && !page.progress.is_empty() {
                page.progress = format!("{status} · {}", page.progress);
            } else {
                page.progress = status.into();
            }
        } else if metadata_running && task.pending_meta.is_none() && page.progress.is_empty() {
            page.progress = "等待上一次资料读取结束".into();
        }
        Some(page)
    }

    fn storage_status(&self, key: &str, task: &Task) -> Option<&'static str> {
        if task.step == Step::Preparing
            && self
                .active
                .as_ref()
                .is_some_and(|a| a.key == key && matches!(a.staging_pass, Some(1..)))
        {
            return Some("正在复核导入位置");
        }
        let (_, work) = self.pending.iter().find(|(id, _)| id == key)?;
        match (task.step, work) {
            (Step::Cancelling, _) => Some("取消中 · 等待清理暂存"),
            (Step::Preparing, Work::Recheck(..)) => Some("等待复核导入位置"),
            (Step::Preparing, Work::Prepare(..)) if task.remote.is_some() => Some("等待网络传输"),
            (Step::Creating | Step::Preparing | Step::Publishing | Step::Trashing, _) => {
                Some("等待存储任务")
            }
            _ => None,
        }
    }

    /// Called only by the confirmed foreground import host.
    pub fn show_pending_failure(&mut self, key: &str) {
        if let Some(task) = self.tasks.get_mut(key).filter(|task| {
            task.import_failed()
                && !task.editor.frozen
                && (!task.submitted() || !matches!(task.step, Step::Confirm | Step::Review))
                && task.failure_presentation == FailurePresentation::Pending
        }) {
            task.failure_presentation = FailurePresentation::Open;
            task.bump();
        }
    }

    fn dismiss_failure(&mut self, key: &str) -> bool {
        let Some(task) = self.tasks.get_mut(key).filter(|task| {
            task.import_failed() && task.failure_presentation == FailurePresentation::Open
        }) else {
            return false;
        };
        task.failure_presentation = FailurePresentation::Seen;
        task.bump();
        true
    }

    pub fn add(&mut self, db: &Connection) -> Result<Vec<Outcome>> {
        let key = self.store_draft(db, Task::new(self.root.clone()))?;
        Ok(vec![Outcome::Show(key)])
    }

    pub fn add_from(&mut self, db: &Connection, source: PickedPath) -> Result<Vec<Outcome>> {
        ensure!(source.path.is_absolute(), "expected a local source path");
        let mut task = Task::new(self.root.clone());
        choose_source(&mut task, source);
        let key = self.store_draft(db, task)?;
        Ok(vec![Outcome::Show(key)])
    }

    fn store_draft(&mut self, db: &Connection, task: Task) -> Result<String> {
        let key = task_key(task.id);
        save(db, &key, &task)?;
        self.previews.invalidate(&key);
        self.pickers.remove(&key);
        self.tasks.insert(key.clone(), task);
        Ok(key)
    }

    pub fn edit(&mut self, _db: &Connection, existing: Installation) -> Result<Vec<Outcome>> {
        self.edit_with_steam_app(existing, None)
    }

    pub fn edit_with_steam_app(
        &mut self,
        existing: Installation,
        native: Option<u32>,
    ) -> Result<Vec<Outcome>> {
        if self.relocating(&existing.id) {
            return Ok(vec![Outcome::Inform("请先完成或取消移动")]);
        }
        if let Some(key) = self.editing_key(&existing.id) {
            return Ok(vec![Outcome::Show(key.into())]);
        }
        let mut task = Task::edit(existing, self.root.clone());
        task.editor.native_steam = native.filter(|id| *id > 0);
        let key = task_key(task.id);
        self.tasks.insert(key.clone(), task);
        self.inspect_next();
        Ok(vec![Outcome::Show(key)])
    }

    pub fn field<F>(
        &mut self,
        db: &Connection,
        key: &str,
        revision: u64,
        field: &str,
        value: String,
        register: F,
    ) -> Result<Vec<Outcome>>
    where
        F: FnOnce(&Transaction<'_>, &Installation, Option<&Installation>) -> Result<()>,
    {
        if !self
            .page(key)
            .is_some_and(|page| page.accepts(revision, field, &value))
        {
            return Ok(Vec::new());
        }
        if !self.source_protection_allows(key, field) {
            return Ok(Vec::new());
        }
        match field {
            "cancel-import" | "continue-import" => {
                let task = self.task(key)?;
                task.confirm_cancel = field == "cancel-import";
                task.bump();
                if field == "continue-import" {
                    return self.advance_submission(db, key, false);
                }
                return Ok(Vec::new());
            }
            "confirm-cancel" => return self.cancel(db, key),
            _ => {}
        }
        if field == "sample-retry" {
            let task = self.task(key)?;
            task.sample_prompt = true;
            task.bump();
            return Ok(Vec::new());
        }
        if field == "sample-back" {
            return self.back(db, key);
        }
        if field == "sample-confirm" {
            let eligible = self.can_sample(&self.tasks[key]);
            self.task(key)?.sample_prompt = false;
            return self.retry_input(db, key, None, eligible);
        }
        if field == "failure-details" {
            let task = self.task(key)?;
            task.failure_presentation = FailurePresentation::Open;
            task.bump();
            return Ok(Vec::new());
        }
        if field == "failure-dismiss" {
            return self.back(db, key);
        }
        if self.operations.contains_key(key) {
            return Ok(self.operation_field(key, field));
        }
        if self.tasks[key].editor.frozen {
            return Ok(vec![]);
        }
        if self.tasks[key].in_editor() {
            if let Some(result) = self.editor_action(db, key, field, &value)? {
                return Ok(result);
            }
        }
        if field == "network-password" {
            ensure!(self.tasks[key].remote.is_some(), "missing network input");
            self.network.credentials.insert(key.to_owned(), value);
            let result = self.retry(db, key, None);
            if self.tasks[key].issue.is_some() {
                self.network.credentials.remove(key);
            }
            return result;
        }
        if field == "password" {
            return self.password(db, key, revision, value);
        }
        match field {
            "pick-source" => self.picker(key, Pick::Source),
            "local-cover" => self.picker(key, Pick::Cover),
            "local-hero" => self.picker(key, Pick::Hero),
            "local-logo" => self.picker(key, Pick::Logo),
            "local-icon" => self.picker(key, Pick::Icon),
            "start" => self.start(db, key),
            "edit-submission" => {
                let task = self.task(key)?;
                task.clear_issue();
                task.editor.provider = task
                    .runner
                    .platform()
                    .is_none()
                    .then_some(wdeck_metadata::Provider::Vndb);
                task.query.clone_from(&task.name);
                task.switch(1);
                task.bump();
                self.inspect_next();
                Ok(vec![])
            }
            "plan-check" => self.preview_plan(key),
            "reopen-plan" => self.reopen_plan(db, key),
            "retry" | "retry-create" if self.tasks[key].needs_move_check() => {
                self.reopen_plan(db, key)
            }
            "retry" => self.retry(db, key, None),
            "retry-create" => self.queue_creation(key),
            "inspect-pe" if self.local_backend.is_none() && self.tasks[key].existing.is_some() => {
                let task = self.task(key)?;
                let Some(source) = EntrySource::for_task(task) else {
                    return Ok(Vec::new());
                };
                task.reset_probe();
                let cancel = Cancellation::default();
                task.icons.cancel = Some(cancel.clone());
                self.metadata(key, Action::Pe(source, None, None, cancel))
            }
            "retry-inspect" | "inspect-pe" => {
                let task = self.task(key)?;
                task.icons.reset();
                task.probe = entry::Probe::Idle;
                task.bump();
                self.inspect_next();
                Ok(vec![])
            }
            "platform-confirm" => {
                self.task(key)?.platform_confirmed = value == "true";
                self.changed(db, key)
            }
            "art-next"
                if self.tasks[key].editing_during_prepare()
                    && self.tasks[key].runner.platform().is_some() =>
            {
                let task = self.task(key)?;
                task.editor.platform_review = true;
                task.bump();
                Ok(vec![])
            }
            "art-next" => {
                ensure!(
                    !self.tasks[key].editing_during_prepare() && !self.tasks[key].needs_entry(),
                    "文件或启动入口尚未就绪"
                );
                self.transition(db, key, Step::Confirm)
            }
            "back" => self.back(db, key),
            "close" => self.cancel(db, key),
            "replace" => self.replace(db, key),
            "recheck-move" => {
                let job = storage::recheck_move(db, self.tasks[key].id)?;
                let task = self.task(key)?;
                task.prepared = Some(std::sync::Arc::new(job.clone()));
                task.clear_issue();
                self.transition(db, key, Step::Publishing)?;
                self.queue(key, Work::Recover(job));
                Ok(vec![])
            }
            "abandon-move" => {
                let Some(job) = self.tasks[key].prepared.as_deref().cloned() else {
                    return Ok(Vec::new());
                };
                self.transition(db, key, Step::Publishing)?;
                self.queue(key, Work::Abandon(job));
                Ok(Vec::new())
            }
            "review-trash" => self.transition(db, key, Step::TrashConfirm),
            "trash" => self.trash(db, key),
            "confirm" if self.tasks[key].mode == Some(ImportMode::Move) => {
                self.transition(db, key, Step::MoveConfirm)
            }
            "confirm" | "confirm-move" if self.tasks[key].new_import() => self
                .apply_editor(db, key, register)
                .or_else(|_| self.submission_failed(key)),
            "confirm" | "confirm-move" => self
                .apply_editor(db, key, register)
                .or_else(|error| self.publication_start_failed(db, key, error, None)),
            "lookup" => self.lookup(db, key, None),
            "works-prev" | "works-next" => {
                let Some(results) = self.tasks[key].current_results() else {
                    return Ok(vec![]);
                };
                let page = if field == "works-prev" {
                    results.page.saturating_sub(1)
                } else {
                    results.page.saturating_add(1)
                };
                self.lookup(db, key, Some(page))
            }
            "releases" => self.request_releases(key, false),
            "more-releases" => self.request_releases(key, true),
            "reveal-preview" => self.reveal(key),
            "reveal-cancel" => {
                self.task(key)?.editor.loading = None;
                self.task(key)?.reveal = None;
                self.changed(db, key)
            }
            _ => self.change_value(db, key, field, &value),
        }
    }

    pub fn select(
        &mut self,
        db: &Connection,
        key: &str,
        purpose: Pick,
        selection: PickedPath,
    ) -> Result<Vec<Outcome>> {
        if self.pickers.get(key) != Some(&purpose) || !selection.path.is_absolute() {
            return Ok(Vec::new());
        }
        match purpose {
            Pick::Source if self.is_draft(key) => {
                let mut draft = self.tasks[key].clone();
                choose_source(&mut draft, selection);
                draft.sync_folder();
                draft.bump();
                self.store_draft(db, draft)?;
                Ok(Vec::new())
            }
            Pick::Cover | Pick::Hero | Pick::Logo | Pick::Icon => {
                self.pickers.remove(key);
                if self.tasks.get(key).is_none_or(|task| !task.in_gallery()) {
                    return Ok(Vec::new());
                }
                let slot = match purpose {
                    Pick::Cover => Slot::Cover,
                    Pick::Hero => Slot::Hero,
                    Pick::Logo => Slot::Logo,
                    _ => Slot::Icon,
                };
                let task = self.task(key)?;
                task.editor.selected_origin = "本地".into();
                task.editor.loading = None;
                let path = task.cache_path()?;
                self.metadata(key, Action::Local(slot, selection.path, path))
            }
            _ => Ok(Vec::new()),
        }
    }

    pub fn password(
        &mut self,
        db: &Connection,
        key: &str,
        revision: u64,
        value: String,
    ) -> Result<Vec<Outcome>> {
        if !self
            .page(key)
            .is_some_and(|page| page.accepts(revision, "password", &value))
        {
            return Ok(Vec::new());
        }
        let password = Arc::new(SessionPassword::new(value)?);
        if self.tasks[key].remember_password {
            if let Some(source) = ArchiveKey::of(&self.tasks[key]) {
                self.passwords.push_front((source, password.clone()));
                self.passwords.truncate(4);
            }
        }
        self.retry(db, key, Some(password))
    }

    pub fn back(&mut self, db: &Connection, key: &str) -> Result<Vec<Outcome>> {
        if self.submitting(key) {
            return Ok(vec![]);
        }
        if let Some(task) = self.tasks.get_mut(key).filter(|task| task.confirm_cancel) {
            task.confirm_cancel = false;
            task.bump();
            return self.advance_submission(db, key, false);
        }
        if let Some(task) = self.tasks.get_mut(key).filter(|task| task.sample_prompt) {
            task.sample_prompt = false;
            task.bump();
            return Ok(Vec::new());
        }
        if let Some(t) = self
            .tasks
            .get_mut(key)
            .filter(|t| t.editor.platform_review && !t.editor.frozen)
        {
            t.editor.platform_review = false;
            t.platform_confirmed = false;
            t.bump();
            return Ok(vec![]);
        }
        if self.dismiss_failure(key) {
            return Ok(if self.submitted(key) {
                vec![Outcome::Dismiss(key.into())]
            } else {
                vec![]
            });
        }
        if self.operations.contains_key(key) {
            return Ok(self.operation_back(key));
        }
        let Some(task) = self.tasks.get(key) else {
            return Ok(Vec::new());
        };
        if (task.step == Step::Confirm
            || matches!(task.step, Step::Creating | Step::Preparing) && task.issue.is_some())
            && task
                .relocation
                .as_ref()
                .is_some_and(|old| old.managed.is_some())
        {
            return self.reopen_managed(db, key);
        }
        match task.step {
            _ if task.editing_during_prepare() => self.editor_back(db, key),
            Step::Source if self.untouched(key, task) => self.cancel(db, key),
            Step::Entry
            | Step::Source
            | Step::Trashing
            | Step::Creating
            | Step::Preparing
            | Step::Publishing
            | Step::Cancelling
            | Step::Review
            | Step::Done => Ok(vec![Outcome::Dismiss(key.into())]),
            _ if task.editor.frozen => Ok(vec![]),
            Step::Metadata | Step::Artwork => self.editor_back(db, key),
            Step::Confirm if task.relocation.is_some() || task.submitted() => {
                Ok(vec![Outcome::Dismiss(key.into())])
            }
            Step::Confirm => {
                let tab = task.editor.tab;
                self.task(key)?.switch(tab);
                self.changed(db, key)
            }
            Step::TrashConfirm => self.transition(db, key, Step::Done),
            Step::ReplaceConfirm | Step::MoveConfirm if task.submitted() => {
                self.task(key)?.replacement = None;
                self.transition(db, key, Step::Confirm)?;
                Ok(vec![Outcome::Dismiss(key.into())])
            }
            Step::ReplaceConfirm => {
                self.task(key)?.replacement = None;
                self.transition(db, key, Step::Confirm)
            }
            Step::MoveConfirm => self.transition(db, key, Step::Confirm),
        }
    }

    pub fn cancel(&mut self, db: &Connection, key: &str) -> Result<Vec<Outcome>> {
        if self.tasks.get(key).is_some_and(|task| task.sample_prompt) {
            return self.back(db, key);
        }
        self.network.sampled.remove(key);
        if let Some(view) = self.operations.get(key) {
            if view.is_reviewing() && self.tasks.contains_key(key) && !self.submitted(key) {
                self.parked.insert(key.into());
            }
            return Ok(vec![Outcome::Dismiss(key.into())]);
        }
        let Some(task) = self.tasks.get(key) else {
            return Ok(Vec::new());
        };
        if task.editor.frozen {
            return Ok(vec![]);
        }
        if task.step == Step::Review {
            if task.mode != Some(ImportMode::Move) && !task.submitted() {
                self.parked.insert(key.into());
            }
            return Ok(vec![Outcome::Dismiss(key.into())]);
        }
        if matches!(task.step, Step::Trashing | Step::Cancelling) {
            return Ok(vec![Outcome::Dismiss(key.into())]);
        }
        if task.step == Step::Creating {
            self.erase(db, key)?;
            self.pending.retain(|(other, _)| other != key);
            if let Some(active) = self.active.as_ref().filter(|a| a.key == key) {
                active.cancel.cancel();
            }
            return Ok(vec![Outcome::Dismiss(key.into())]);
        }
        if matches!(task.step, Step::Done | Step::TrashConfirm) {
            if task.issue.is_some()
                || self.active.as_ref().is_some_and(|a| a.key == key)
                || self.pending.iter().any(|(id, _)| id == key)
            {
                self.parked.insert(key.into());
            } else {
                self.erase(db, key)?;
            }
            return Ok(vec![Outcome::Dismiss(key.into())]);
        }
        if task.is_draft() || task.existing.is_some() {
            self.erase(db, key)?;
            self.pending.retain(|(other, _)| other != key);
            if let Some(active) = self.active.as_ref().filter(|a| a.key == key) {
                active.cancel.cancel();
            }
            return Ok(vec![Outcome::Dismiss(key.into())]);
        }
        if task.prepared.as_ref().is_some_and(|job| {
            job.state == JobState::Publishing
                || task.step == Step::Publishing && job.state == JobState::Review
        }) {
            return Ok(vec![Outcome::Dismiss(key.into())]);
        }
        let tx = db.unchecked_transaction()?;
        let (next, job) = Self::record_cancel(&tx, key, task.clone())?;
        tx.commit()?;
        self.queue_cancel(key, next, job);
        Ok(vec![Outcome::Dismiss(key.into())])
    }

    fn record_cancel(tx: &Transaction<'_>, key: &str, mut next: Task) -> Result<(Task, Job)> {
        let job = storage::request_cancel(tx, next.id)?;
        apply_step(&mut next, Step::Cancelling);
        next.hidden = false;
        next.prepared = Some(std::sync::Arc::new(job.clone()));
        next.clear_issue();
        next.progress = None;
        next.bump();
        save(tx, key, &next)?;
        Ok((next, job))
    }

    fn queue_cancel(&mut self, key: &str, next: Task, job: Job) {
        self.tasks.insert(key.into(), next);
        self.cancel_icon(key);
        self.pickers.remove(key);
        self.stop_discovery(key);
        self.pending.retain(|(other, _)| other != key);
        let wait_for_worker = self
            .active
            .iter()
            .chain(self.network.active.iter())
            .any(|active| {
                if active.key == key {
                    active.cancel.cancel();
                    true
                } else {
                    false
                }
            });
        if !wait_for_worker {
            self.queue(key, Work::Cleanup(job));
        }
    }

    pub fn handle<F>(
        &mut self,
        db: &Connection,
        event: WorkerEvent,
        register: F,
    ) -> Result<Vec<Outcome>>
    where
        F: FnOnce(&Transaction<'_>, &Installation, Option<&Installation>) -> Result<()>,
    {
        let WorkerEvent { key, completion } = event;
        let completion = match completion {
            Completion::DiscardedArt(id, removed) => {
                // Failed claims stay recoverable. Defer them to the next open
                // behind other work, without keeping an import busy.
                let sql = if removed {
                    "DELETE FROM workflow_art_stages WHERE id=?"
                } else {
                    "UPDATE workflow_art_stages SET rowid=(SELECT max(rowid)+1 FROM workflow_art_stages) WHERE id=?"
                };
                db.execute(sql, [id.to_string()])?;
                return Ok(vec![]);
            }
            Completion::RemotePlan(token, generation, digest) => {
                if self.network.active.as_ref().is_some_and(|active| {
                    active.live(&key, self.protection_epoch) && active.cancel.same_work(&token)
                }) {
                    if let Some(t) = self.tasks.get_mut(&key).filter(|t| {
                        t.step == Step::Preparing
                            && t.prepared
                                .as_ref()
                                .is_some_and(|job| job.generation == generation)
                    }) {
                        t.transfer_plan = Some(digest);
                        if let Some(approval) = &mut t.submission {
                            if approval.remote_plan.is_some_and(|before| before != digest) {
                                approval.review = Some(Issue::SourceChanged);
                            } else {
                                approval.remote_plan = Some(digest);
                            }
                            save(db, &key, t)?;
                        }
                    }
                }
                return Ok(vec![]);
            }
            Completion::Candidates(origin, batch) => {
                self.accept_candidates(&key, origin, batch);
                self.inspect_next();
                return Ok(Vec::new());
            }
            Completion::DiscoveryDone(token) => {
                self.discovery_done(&key, &token);
                return Ok(Vec::new());
            }
            other => other,
        };
        if let Completion::Entry(token, generation, preview) = completion {
            let live = self
                .active
                .iter()
                .chain(&self.network.active)
                .any(|a| a.live(&key, self.protection_epoch) && a.cancel.same_work(&token));
            if let Some(t) = self.tasks.get_mut(&key).filter(|t| {
                live && t.collecting_entries()
                    && t.prepared
                        .as_ref()
                        .is_some_and(|job| job.generation == generation)
            }) {
                if let Some(preview) = preview {
                    if t.mode == Some(ImportMode::Copy) {
                        t.add_early_entries(
                            [preview.candidate.clone()],
                            discovery::MAX_CANDIDATES + storage::ENTRY_PREVIEW_LIMIT + 1,
                        );
                    }
                    t.copied.push(preview);
                } else {
                    t.clear_copied_entries();
                }
                t.bump();
                self.inspect_next();
            }
            return Ok(Vec::new());
        }
        if let Completion::Progress(token, progress) = completion {
            let live = !token.is_cancelled()
                && self
                    .active
                    .iter()
                    .chain(&self.network.active)
                    .any(|a| a.live(&key, self.protection_epoch) && a.cancel.same_work(&token));
            if let Some(task) = self.tasks.get_mut(&key).filter(|task| {
                live && matches!(task.step, Step::Preparing | Step::Publishing)
                    && task.issue.is_none()
            }) {
                if let Some(download) = progress.download {
                    task.download_status = Some(download);
                }
                // A sealed download is a lifecycle marker with no byte counters.
                // Never render it as a new transfer at zero.
                if progress.download.is_some_and(|d| d.completed) {
                    task.progress = None;
                } else {
                    task.rate
                        .sample(progress, task.progress, std::time::Instant::now());
                    task.progress = Some(progress);
                }
                if task.new_import() && !self.operations.contains_key(&key) {
                    return Ok(vec![Outcome::Progress(key)]);
                }
            }
            return Ok(Vec::new());
        }
        if let Completion::Submission(token, result) = completion {
            return self.saved_submission(db, &key, token, result);
        }
        if let Completion::Metadata(token, output, proxy) = completion {
            if self.inspection == Some(token) {
                self.inspection = None;
                self.inspected(&key, token, output);
                self.inspect_next();
                if self.tasks.get(&key).is_some_and(|t| t.in_gallery()) {
                    self.load_gallery(&key)?;
                }
                return Ok(Vec::new());
            }
            if self.metadata_workers.get(&key) != Some(&token) {
                return Ok(Vec::new());
            }
            self.metadata_workers.remove(&key);
            if self.saving.contains_key(&key) {
                // This is an optional gallery response, not the durable save.
                return Ok(vec![]);
            }
            if self
                .tasks
                .get(&key)
                .is_some_and(|t| t.editor.frozen && !t.new_import())
            {
                let t = self.task(&key)?;
                t.editor.frozen = false;
                let paths: Option<[String; 4]> = match output {
                    Ok(Metadata::Committed(paths)) => paths.try_into().ok(),
                    _ => None,
                };
                let Some([cover, hero, logo, icon]) = paths else {
                    t.message = SAVE_IMAGES_FAILED.into();
                    t.bump();
                    return Ok(vec![]);
                };
                t.art.cover = cover;
                t.art.hero = hero;
                t.art.logo = logo;
                t.art.icon = icon;
                return self
                    .finish_apply(db, &key, register)
                    .or_else(|error| self.publication_start_failed(db, &key, error, None));
            }
            return self.handle_metadata(db, &key, token, output, proxy);
        }
        if let Completion::Preview(ticket, epoch, preview) = completion {
            self.previews.retire(&key, ticket);
            if let Some(task) = self
                .tasks
                .get_mut(&key)
                .filter(|task| task.is_draft() && task.plan_check == Some(ticket))
            {
                task.plan_check = None;
                if epoch == self.protection_epoch {
                    task.preview_plan = preview;
                    if preview.is_none() {
                        task.message = "核对超时或中断，请检查来源和目标后重试".into();
                    }
                } else {
                    task.message = "存储位置已变化，请重新核对".into();
                }
                task.bump();
            }
            return Ok(Vec::new());
        }
        // A late prepare must never consume a different job generation's slot.
        if let Completion::Prepare(job, _, _) = &completion {
            if self.tasks.get(&key).is_none_or(|t| {
                t.step != Step::Cancelling
                    && t.prepared.as_ref().is_none_or(|current| {
                        current.id != job.id || current.generation != job.generation
                    })
            }) || !self
                .active
                .iter()
                .chain(&self.network.active)
                .any(|a| a.key == key)
            {
                return Ok(Vec::new());
            }
        }
        let active = self
            .active
            .take_if(|a| a.key == key)
            .or_else(|| self.network.active.take_if(|a| a.key == key));
        let stale = active
            .as_ref()
            .is_none_or(|a| a.epoch != self.protection_epoch);
        let staging = active.as_ref().and_then(|a| a.staging_pass);
        // A changed reservation invalidates authorization, not bytes. Defer
        // only successful payloads. Real failures and cancellation go through
        // the normal reporting and cleanup paths without an automatic retry.
        let completion = match (completion, staging) {
            (Completion::Prepare(job, _, Ok(prepared)), Some(pass))
                if stale
                    && self
                        .tasks
                        .get(&key)
                        .is_some_and(|t| t.step == Step::Preparing) =>
            {
                if pass < MAX_STAGING_RECHECKS {
                    self.queue(&key, Work::Recheck(job, prepared, pass + 1));
                    return Ok(Vec::new());
                }
                Completion::Prepare(
                    job,
                    Vec::new(),
                    Err(anyhow!(diagnostics::Recheck::Changing)),
                )
            }
            (Completion::Prepare(job, _, Err(error)), Some(1..)) => Completion::Prepare(
                job,
                Vec::new(),
                Err(error.context(diagnostics::Recheck::Failed)),
            ),
            (other, _) => other,
        };
        let stale = stale && staging.is_none();
        if let Some(task) = self.tasks.get_mut(&key).filter(|_| active.is_some()) {
            task.progress = None;
        }
        if !stale {
            if let Some(task) = self.tasks.get(&key).filter(|t| t.step != Step::Cancelling) {
                failure_log::worker(task, &completion);
            }
        }
        let completion = match completion {
            Completion::Operation(report) => {
                let result = self.operation_report(db, &key, *report, stale, register);
                self.dispatch();
                return result;
            }
            Completion::RestorePrepared(prepared) => {
                let result = self.authorize_restore(
                    db,
                    &key,
                    prepared,
                    stale || !self.source_protection_complete,
                );
                self.dispatch();
                return Ok(result);
            }
            Completion::SuggestedFolder(_) if stale => Completion::SuggestedFolder(None),
            Completion::Retirement(_) if stale => {
                Completion::Retirement(Err(anyhow!("retirement confirmation expired")))
            }
            Completion::Create(plan, _) if stale => {
                Completion::Create(plan, Err(anyhow!("source protection changed")))
            }
            Completion::Abandon(_) if stale => {
                Completion::Abandon(Err(anyhow!("source protection changed")))
            }
            other => other,
        };
        if stale {
            if self.tasks.get(&key).is_some_and(|task| {
                task.step == Step::Publishing
                    && match &completion {
                        Completion::Replacement(_) => true,
                        Completion::Publication(_) => {
                            task.mode == Some(ImportMode::Move) || task.replacement.is_some()
                        }
                        _ => false,
                    }
            }) {
                let result = self.publication_failed(db, &key, Issue::Review);
                self.dispatch();
                return result;
            }
            let retry = self
                .tasks
                .get(&key)
                .and_then(|task| match (&completion, task.step) {
                    (Completion::Prepare(job, passwords, _), Step::Preparing) => {
                        Some(Work::Prepare(job.as_ref().clone(), passwords.clone()))
                    }
                    (Completion::Publication(_), Step::Publishing) => {
                        task.prepared.as_deref().cloned().map(Work::Verify)
                    }
                    (Completion::Recover(job, _), Step::Publishing) => {
                        Some(Work::Recover(job.as_ref().clone()))
                    }
                    (Completion::Cleanup(job, Err(_)), _) => {
                        Some(Work::Cleanup(job.as_ref().clone()))
                    }
                    _ => None,
                });
            if let Some(work) = retry {
                if matches!(&work, Work::Prepare(_, _)) {
                    let t = self.task(&key)?;
                    t.progress = None;
                    t.clear_copied_entries();
                    t.bump();
                }
                self.queue(&key, work);
                return Ok(Vec::new());
            }
        }
        let result = self.handle_storage(db, &key, completion, register);
        self.dispatch();
        self.inspect_next();
        result
    }

    fn task(&mut self, key: &str) -> Result<&mut Task> {
        self.tasks
            .get_mut(key)
            .ok_or_else(|| anyhow!("unknown import task"))
    }

    fn changed(&mut self, db: &Connection, key: &str) -> Result<Vec<Outcome>> {
        let task = self.task(key)?;
        task.sync_folder();
        task.bump();
        if !task.in_editor() {
            save(db, key, task)?;
        }
        Ok(Vec::new())
    }

    fn erase(&mut self, db: &Connection, key: &str) -> Result<()> {
        let previous = self.previous_art(db, key);
        db.execute("DELETE FROM workflow_tasks WHERE task_key = ?1", [key])?;
        self.forget_task(key);
        if let Some(art) = previous {
            self.release_art(db, &art);
        }
        Ok(())
    }

    fn forget_task(&mut self, key: &str) {
        self.stop_discovery(key);
        self.cancel_icon(key);
        if let Some(task) = self.tasks.remove(key) {
            self.approved_moves.remove(&task.id);
        }
        self.network.credentials.remove(key);
        self.previews.invalidate(key);
        self.pickers.remove(key);
        self.parked.remove(key);
    }

    fn picker(&mut self, key: &str, purpose: Pick) -> Result<Vec<Outcome>> {
        let task = &self.tasks[key];
        let path = if purpose == Pick::Source && task.is_draft() {
            PathBuf::new()
        } else if task.remote.is_some() {
            task.root.clone()
        } else {
            task.source
                .as_ref()
                .and_then(|source| source.parent())
                .unwrap_or(&task.root)
                .into()
        };
        self.pickers.insert(key.into(), purpose);
        Ok(vec![Outcome::OpenPicker(purpose, path)])
    }

    pub fn dismiss_picker(&mut self, key: &str) {
        self.pickers.remove(key);
    }

    fn transition(&mut self, db: &Connection, key: &str, step: Step) -> Result<Vec<Outcome>> {
        let mut next = self.task(key)?.clone();
        apply_step(&mut next, step);
        next.bump();
        save(db, key, &next)?;
        self.tasks.insert(key.into(), next);
        self.pickers.remove(key);
        Ok(Vec::new())
    }

    fn start(&mut self, db: &Connection, key: &str) -> Result<Vec<Outcome>> {
        ensure!(self.is_draft(key), "only a draft can start an import");
        let mut task = self.tasks[key].clone();
        let plan = initial_plan(&task)?;
        ensure!(
            task.can_select_mode(plan.mode, &self.move_roots),
            "请核对当前来源和可用的处理方式"
        );
        self.check_reservation(key, &plan)?;
        task.step = Step::Creating;
        task.plan_check = None;
        task.bump();
        save(db, key, &task)?;
        self.previews.invalidate(key);
        self.pickers.remove(key);
        self.tasks.insert(key.into(), task);
        let mut outcomes = vec![Outcome::Show(key.into())];
        outcomes.extend(self.queue_creation(key)?);
        Ok(outcomes)
    }

    fn reopen_plan(&mut self, db: &Connection, key: &str) -> Result<Vec<Outcome>> {
        let old = &self.tasks[key];
        ensure!(
            old.new_import()
                && (old.issue.is_some()
                    || old.step == Step::Entry
                    || old.in_editor()
                        && old.runner.platform().is_some()
                        && matches!(old.probe, entry::Probe::Failed(_))),
            "task cannot be reopened as a draft"
        );
        ensure!(
            !self.operations.contains_key(key)
                && self.network.active.as_ref().is_none_or(|a| a.key != key)
                && !self.pending.iter().any(|(other, _)| other == key)
                && self.active.as_ref().is_none_or(|a| a.key != key),
            "task is busy"
        );
        let mut draft = Task::new(old.root.clone());
        draft.source = old.source.clone();
        draft.remote = old.remote.clone();
        draft.remote_summary = old.remote_summary.clone();
        draft.source_directory = old.source_directory;
        draft.reset_source_mode();
        if old.submitted() || old.retained_metadata.is_some() {
            return self.reopen_confirmed(db, key, draft);
        }
        draft.category = old.category.clone();
        draft.details = old.details.clone();
        draft.editor = old.editor.clone();
        draft.editor.tab = 0;
        draft.editor.overlay = editor::Overlay::None;
        draft.editor.suggested_folder = None;
        draft.editor.loading = None;
        draft.name = old.name.clone();
        draft.maker = old.maker.clone();
        draft.destination_name = old.destination_name.clone();
        draft.art = old.art.clone();
        draft.query = old.query.clone();
        draft.work = old.work.clone();
        draft.release = old.release.clone();
        draft.releases = old.releases.clone();
        draft.releases_more = old.releases_more;
        draft.releases_page = old.releases_page;
        draft.entry = old.entry.clone();
        draft.runner = old.runner;
        draft.nup.clone_from(&old.nup);
        draft.reset_probe();
        let draft_key = self.store_draft(db, draft)?;
        // The draft is durable before retiring the previous task or its staging area.
        let mut outcomes = self.cancel(db, key)?;
        outcomes.push(Outcome::Show(draft_key));
        Ok(outcomes)
    }

    fn reopen_confirmed(
        &mut self,
        db: &Connection,
        key: &str,
        mut draft: Task,
    ) -> Result<Vec<Outcome>> {
        let old = &self.tasks[key];
        ensure!(!old.editor.frozen && !self.submitting(key), "task is busy");
        // Read the confirmed row, even when the editor has since replaced
        // a slot with a temporary preview or changed the title.
        let tx = db.unchecked_transaction()?;
        let prior = stored_task(&tx, key)?;
        ensure!(
            prior.id == old.id && (prior.submitted() || prior.retained_metadata.is_some()),
            "missing confirmed metadata"
        );
        let pick = old.step == Step::Entry
            || old.entry_needs_review()
            || old
                .submission
                .as_ref()
                .is_some_and(|s| s.review == Some(Issue::SourceChanged));
        if !pick && old.entry == prior.entry && old.runner == prior.runner {
            draft.entry.clone_from(&old.entry);
            draft.runner = old.runner;
        }
        draft.inherit_metadata(prior, pick);
        draft.query.clone_from(&draft.name);
        let draft_key = task_key(draft.id);
        save(&tx, &draft_key, &draft)?;
        self.transfer_art(&tx, key, &draft_key, &draft.art)?;
        // Both the job journal and the old publication grant must retire
        // in the same transaction as the new owner, before cleanup runs.
        let cleanup = if old.step == Step::Creating {
            tx.execute("DELETE FROM workflow_tasks WHERE task_key=?", [key])?;
            None
        } else {
            let mut retired = old.clone();
            retired.submission = None;
            retired.retained_metadata = None;
            retired.art = Default::default();
            let (next, job) = Self::record_cancel(&tx, key, retired)?;
            ensure!(
                job.state == JobState::CancelPending,
                "task cannot be cancelled"
            );
            Some((next, job))
        };
        tx.commit()?;
        self.tasks.insert(draft_key.clone(), draft);
        self.network.sampled.remove(key);
        if let Some((next, job)) = cleanup {
            self.queue_cancel(key, next, job);
        } else {
            self.forget_task(key);
        }
        Ok(vec![Outcome::Dismiss(key.into()), Outcome::Show(draft_key)])
    }

    fn queue_creation(&mut self, key: &str) -> Result<Vec<Outcome>> {
        let plan = initial_plan(&self.tasks[key]).and_then(|plan| {
            self.check_reservation(key, &plan)?;
            Ok(plan)
        });
        let plan = match plan {
            Ok(plan) => plan,
            Err(error) => return Ok(self.storage_retry_needed(key, &error, None)),
        };
        let task = self.task(key)?;
        task.clear_issue();
        task.bump();
        let expected = selected_source_kind(task);
        self.request_discovery(key);
        self.queue(key, Work::Create(plan, expected));
        self.inspect_next();
        Ok(Vec::new())
    }

    fn finish_creation(
        &mut self,
        db: &Connection,
        key: &str,
        plan: &ImportPlan,
        result: Result<storage::PreparedJobCreation>,
    ) -> Result<Vec<Outcome>> {
        let Some(task) = self
            .tasks
            .get(key)
            .filter(|task| task.step == Step::Creating)
        else {
            return Ok(Vec::new());
        };
        let result = result.and_then(|prepared| {
            ensure!(
                initial_plan(task)? == *plan
                    && prepared.source_kind() == selected_source_kind(task),
                "source changed during creation"
            );
            self.check_reservation(key, plan)?;
            let tx = db.unchecked_transaction()?;
            let job = storage::create_prepared_idempotent(&tx, task.id, prepared)?;
            task.check_job(&job)?;
            let mut next = task.clone();
            next.prepared = Some(std::sync::Arc::new(job.clone()));
            next.step = Step::Preparing;
            next.init_folder();
            next.bump();
            save(&tx, key, &next)?;
            tx.commit()?;
            Ok((job, next))
        });
        match result {
            Ok((job, next)) => {
                self.tasks.insert(key.into(), next);
                let passwords = self.passwords_for(key);
                self.pending
                    .push_front((key.into(), Work::Prepare(job, passwords)));
                Ok(Vec::new())
            }
            Err(error) => Ok(self.storage_retry_needed(key, &error, None)),
        }
    }

    fn retry(
        &mut self,
        db: &Connection,
        key: &str,
        password: Option<Arc<SessionPassword>>,
    ) -> Result<Vec<Outcome>> {
        self.retry_input(db, key, password, false)
    }

    fn retry_input(
        &mut self,
        db: &Connection,
        key: &str,
        password: Option<Arc<SessionPassword>>,
        sample: bool,
    ) -> Result<Vec<Outcome>> {
        self.network.sampled.remove(key);
        let result = (|| {
            let mut next = self.tasks[key].clone();
            next.sample_prompt = false;
            let tx = db.unchecked_transaction()?;
            let job = storage::load(&tx, next.id)?.ok_or_else(|| anyhow!("missing storage job"))?;
            let job = bind_selected_source_kind(&tx, &next, job)?;
            next.check_job(&job)?;
            let work = match job.state {
                JobState::Ready => {
                    advance_prepared(&mut next, &job)?;
                    next.prepared = Some(std::sync::Arc::new(job));
                    None
                }
                JobState::Waiting | JobState::Pending => {
                    let job = storage::begin_attempt(&tx, job.id)?;
                    next.transfer_plan = None;
                    let passwords =
                        password.map_or_else(|| self.passwords_for(key), |value| vec![value]);
                    next.step = Step::Preparing;
                    next.prepared = Some(std::sync::Arc::new(job.clone()));
                    Some(Work::Prepare(job, passwords))
                }
                _ => anyhow::bail!("storage job can no longer prepare files"),
            };
            next.bump();
            next.clear_issue();
            next.network_error = None;
            next.progress = None;
            next.message.clear();
            save(&tx, key, &next)?;
            tx.commit()?;
            Ok((next, work))
        })();
        let (next, work) = match result {
            Ok(next) => next,
            Err(error) => return Ok(self.storage_retry_needed(key, &error, None)),
        };
        if sample && work.is_some() {
            if let Some((source, job)) = next.remote.as_ref().zip(next.prepared.as_ref()) {
                if let Some(info) = self.network.connections.iter().find(|info| {
                    info.can_import(&source.location) && info.endpoint.protocol.is_smb()
                }) {
                    let login = self.network.pool.access(info).login_revision();
                    self.network
                        .sampled
                        .insert(key.into(), (job.generation, source.clone(), login));
                }
            }
        }
        self.tasks.insert(key.into(), next);
        let mut outcomes = if self.submitted(key) {
            vec![Outcome::Resumed(key.into())]
        } else {
            Vec::new()
        };
        if let Some(work) = work {
            if !sample {
                self.request_discovery(key);
            }
            self.queue(key, work);
        } else {
            outcomes.extend(self.advance_submission(db, key, false)?);
        }
        Ok(outcomes)
    }

    fn storage_retry_needed(
        &mut self,
        key: &str,
        error: &anyhow::Error,
        notice: Option<&str>,
    ) -> Vec<Outcome> {
        self.stop_discovery(key);
        let issue = storage::issue(error);
        if let Some(task) = self.tasks.get_mut(key) {
            if matches!(task.step, Step::Creating | Step::Preparing) {
                task.clear_copied_entries();
            }
            task.issue = Some(issue);
            task.failure_detail = diagnostics::detail(error);
            task.progress = None;
            task.hidden = false;
            task.bump();
        }
        if issue == Issue::Cancelled {
            return Vec::new();
        }
        vec![self.failure_notice(key, notice.unwrap_or(pages::issue(issue)))]
    }

    fn publication_start_failed(
        &mut self,
        db: &Connection,
        key: &str,
        error: anyhow::Error,
        summary: Option<&'static str>,
    ) -> Result<Vec<Outcome>> {
        if !self.tasks.get(key).is_some_and(Task::new_import) {
            return Err(error);
        }
        if self.tasks[key].step == Step::MoveConfirm {
            self.transition(db, key, Step::Confirm)?;
        }
        Ok(self.storage_retry_needed(key, &error, summary))
    }

    fn confirm<F>(&mut self, db: &Connection, key: &str, register: F) -> Result<Vec<Outcome>>
    where
        F: FnOnce(&Transaction<'_>, &Installation, Option<&Installation>) -> Result<()>,
    {
        let task = &self.tasks[key];
        ensure!(!task.name.trim().is_empty(), "enter the game title");
        if !self.check_makers(db, key)? {
            return Ok(vec![Outcome::Inform(
                "制作组关联已变化或正在保存，请重新核对",
            )]);
        }
        if task.managed_target()?.is_some() {
            return if task.step == Step::MoveConfirm {
                self.begin_managed_move(db, key)
            } else {
                self.transition(db, key, Step::MoveConfirm)
            };
        }
        if task.mode == Some(ImportMode::Move) {
            ensure!(
                task.step == Step::MoveConfirm,
                "move requires a fresh second confirmation"
            );
        }
        if task.existing.is_some() {
            let installation = task.installation(None)?;
            let mut done = task.clone();
            done.step = Step::Done;
            done.bump();
            let tx = db.unchecked_transaction()?;
            // Steam can update its own title and artwork while a draft is open.
            let before = task.existing.as_ref().filter(|i| i.runner == Runner::Steam);
            register(&tx, &installation, before)?;
            save(&tx, key, &done)?;
            tx.commit()?;
            self.tasks.insert(key.into(), done);
            return Ok(vec![Outcome::Published(Box::new(installation))]);
        }
        self.publish_ready(db, key)
    }

    fn publish_ready(&mut self, db: &Connection, key: &str) -> Result<Vec<Outcome>> {
        let task = &self.tasks[key];
        let tx = db.unchecked_transaction()?;
        let job = storage::load(&tx, task.id)?.ok_or_else(|| anyhow!("files are not ready"))?;
        let job = bind_selected_source_kind(&tx, task, job)?;
        ensure!(job.state == JobState::Ready, "files are not ready");
        ensure!(job.source_kind.is_some(), RESELECT_SOURCE);
        task.check_job(&job)?;
        let relative = task
            .entry
            .as_ref()
            .ok_or_else(|| anyhow!("select an entry point"))?;
        ensure!(
            job.prepared
                .as_ref()
                .is_some_and(|p| p.contains_file(relative)),
            "invalid entry point"
        );
        if task.submitted() {
            ensure!(
                task.prepared
                    .as_deref()
                    .is_some_and(|current| current.generation == job.generation
                        && current.target_root == job.target_root
                        && current.plan == job.plan),
                "文件任务已变化"
            );
        } else if task.new_import() {
            task.check_entry(job.prepared.as_ref().unwrap())?;
        }
        let destination = pages::destination(task)?;
        let mut plan = job.plan.clone();
        plan.destination = Some(destination.clone());
        if let Err(error) = self.check_reservation(key, &plan) {
            if !task.can_number_folder() {
                return Err(error);
            }
            // A reservation is not a successful claim. Keep the stored plan
            // unchanged and check the requested leaf on the storage lane.
            drop(tx);
            return self.check_folder_conflict(db, key, job);
        }
        let job = storage::set_destination(&tx, task.id, &destination)?;
        let mut next = task.clone();
        next.prepared = Some(std::sync::Arc::new(job.clone()));
        next.clear_issue();
        next.editor.suggested_folder = None;
        apply_step(&mut next, Step::Publishing);
        next.bump();
        save(&tx, key, &next)?;
        tx.commit()?;
        self.pickers.remove(key);
        self.tasks.insert(key.into(), next);
        self.queue(key, Work::Verify(job));
        Ok(Vec::new())
    }

    fn restore_task(&mut self, db: &Connection, key: &str, job: Job) -> Result<()> {
        let task = self.task(key)?;
        task.prepared = Some(std::sync::Arc::new(job.clone()));
        let job = match bind_selected_source_kind(db, task, job) {
            Ok(job) => job,
            Err(error) => {
                task.step = Step::Preparing;
                task.issue = Some(storage::issue(&error));
                return Ok(());
            }
        };
        if task.source_directory.is_none() {
            task.source_directory = job
                .source_kind
                .map(|kind| kind == storage::SourceKind::Directory);
        }
        task.prepared = Some(std::sync::Arc::new(job.clone()));
        task.issue = job.issue;
        task.recovering = task.submitted()
            && matches!(
                job.state,
                JobState::Pending | JobState::Ready | JobState::Waiting
            );
        match job.state {
            JobState::Pending | JobState::Waiting | JobState::Ready
                if task.check_job(&job).is_err() =>
            {
                task.step = Step::Preparing;
                task.issue = Some(Issue::SourceChanged);
            }
            JobState::Pending if task.remote.is_some() => {
                task.step = Step::Preparing;
                task.issue = Some(Issue::SourceUnavailable);
            }
            JobState::Pending if job.plan.mode == ImportMode::Move => {
                task.step = Step::Preparing;
                task.issue = Some(Issue::Review);
            }
            JobState::Pending if task.submitted() => {
                // Wait for the session's complete protection and connection set.
                task.step = Step::Preparing;
            }
            JobState::Pending => {
                task.step = Step::Preparing;
                self.pending
                    .push_back((key.into(), Work::Prepare(job, Vec::new())));
            }
            JobState::Waiting => task.step = Step::Preparing,
            JobState::Ready if task.submitted() => {
                task.hidden = false;
                match task.step {
                    Step::Preparing | Step::Publishing => {
                        task.step = if task.submission.as_ref().and_then(|s| s.review)
                            == Some(Issue::SourceChanged)
                        {
                            Step::Entry
                        } else {
                            Step::Preparing
                        };
                    }
                    Step::Entry | Step::Confirm => {}
                    _ => {
                        task.require_review(Issue::Review);
                        task.step = Step::Confirm;
                    }
                }
                if let Some(issue) = task.submission.as_ref().and_then(|s| s.review) {
                    if task.step != Step::Entry {
                        task.step = Step::Confirm;
                        task.issue = Some(issue);
                    }
                }
                if task.step == Step::Entry {
                    task.entry = None;
                    task.native_id = None;
                    task.message = "来源或启动文件已变化，请重新选择并确认".into();
                }
                task.restore_numbered_folder();
                if task.runner.platform().is_some() && task.step == Step::Confirm {
                    task.step = Step::Metadata;
                    task.issue = None;
                }
            }
            JobState::Ready if task.step == Step::Preparing => {
                if let Err(error) = advance_prepared(task, &job) {
                    task.issue = Some(storage::issue(&error));
                }
            }
            JobState::Ready if matches!(task.step, Step::MoveConfirm | Step::Publishing) => {
                task.step = if task.entry.is_some() {
                    Step::Confirm
                } else {
                    Step::Entry
                };
            }
            JobState::Publishing => {
                task.step = Step::Publishing;
                self.pending.push_back((key.into(), Work::Recover(job)));
            }
            JobState::CancelPending => {
                task.step = Step::Cancelling;
                task.hidden = false;
                self.pending.push_back((key.into(), Work::Cleanup(job)));
            }
            JobState::Published => {
                task.step = Step::Done;
                if task.submitted() {
                    self.parked.insert(key.into());
                }
                self.pending.push_back((key.into(), Work::Cleanup(job)));
            }
            JobState::Cancelled => {
                self.erase(db, key)?;
            }
            JobState::Review => {
                task.step = Step::Review;
                task.issue.get_or_insert(Issue::Review);
            }
            JobState::Ready => {}
        }
        Ok(())
    }

    fn queue(&mut self, key: &str, work: Work) {
        self.pending.push_back((key.into(), work));
        self.dispatch();
    }

    fn passwords_for(&self, key: &str) -> Vec<Arc<SessionPassword>> {
        let Some(archive) = self.tasks.get(key).and_then(ArchiveKey::of) else {
            return Vec::new();
        };
        self.passwords
            .iter()
            .filter(|(source, _)| *source == archive)
            .map(|(_, password)| password.clone())
            .collect()
    }

    fn dispatch(&mut self) {
        for remote in [false, true] {
            if (if remote {
                &self.network.active
            } else {
                &self.active
            })
            .is_some()
            {
                continue;
            }
            let Some(index) = self.pending.iter().position(|(key, work)| {
                let transfer = matches!(work, Work::Prepare(..))
                    && self.tasks.get(key).is_some_and(|t| t.remote.is_some());
                transfer == remote
                    && self
                        .network
                        .active
                        .iter()
                        .chain(self.active.iter())
                        .all(|a| a.key != *key)
            }) else {
                continue;
            };
            let (key, work) = self.pending.remove(index).unwrap();
            let active = Active::new(key.clone(), &work, self.protection_epoch);
            let preferred = active.preferred.clone();
            preferred.select(self.tasks.get(&key).and_then(|task| task.entry.as_deref()));
            let cancel = active.cancel.clone();
            let protected = self.protected_for(&key);
            let active = Some(active);
            if remote {
                self.stop_discovery(&key);
                if let Some(task) = self.tasks.get_mut(&key) {
                    task.yield_to_download();
                }
                self.network.active = active
            } else {
                self.active = active
            }
            let download = if matches!(work, Work::Recheck(..) | Work::Promote(_)) {
                None
            } else {
                self.download(&key)
            };
            let move_roots = self.tasks.get(&key).map_or_else(
                || self.move_roots.clone(),
                |task| self.task_move_roots(task),
            );
            let selected = self
                .tasks
                .get(&key)
                .filter(|_| matches!(work, Work::Verify(_) | Work::Replace(..)))
                .and_then(|task| task.selection_files(&self.art_dir));
            worker::dispatch(
                self.send.clone(),
                key,
                work,
                self.rar.clone(),
                cancel,
                protected,
                (
                    move_roots,
                    download,
                    self.source_protection_probe,
                    preferred,
                    selected,
                ),
            );
        }
    }

    fn protected_for(&self, key: &str) -> Vec<PathBuf> {
        let owned = self
            .tasks
            .get(key)
            .and_then(|task| task.relocation.as_ref())
            .map(|game| game.root.as_path());
        self.protected_except(key, owned)
    }

    /// Repair can rebind only the verified installation's own root. Keep
    /// all other reservations, including unfinished file operations.
    fn install_move_roots(&self, install: &Installation) -> Result<storage::MoveRoots> {
        if let Some(library) = install.managed.as_ref() {
            ensure!(install.managed_location(), "托管安装路径已变化");
            storage::MoveRoots::default().with_managed_library(&library.root, &library.origin)
        } else {
            Ok(self.move_roots.clone())
        }
    }

    fn task_move_roots(&self, task: &Task) -> storage::MoveRoots {
        match task.relocation.as_ref().or(task.existing.as_ref()) {
            Some(install) => self.install_move_roots(install).unwrap_or_default(),
            None => self.move_roots.clone(),
        }
    }

    pub fn cross_volume_source(&self, install: &Installation) -> Result<storage::MoveSourceScope> {
        self.install_move_roots(install)?
            .source_scope(&install.root)
    }

    pub fn repair_protected_without_file_actions(&self, install: &Installation) -> Vec<PathBuf> {
        self.active_protected_paths("", Some(&install.root))
    }

    pub fn repair_protected_paths(&self, install: &Installation) -> Vec<PathBuf> {
        self.protected_except("", Some(&install.root))
    }

    pub fn set_file_action_roots(&mut self, mut roots: Vec<PathBuf>) -> Result<()> {
        normalize_protected(&mut roots)?;
        if self.file_action_roots != roots {
            self.file_action_roots = roots;
            self.revoke_early_icons(None);
            self.previews.invalidate_all();
        }
        Ok(())
    }

    pub fn library_claims(&self) -> Vec<PathBuf> {
        let mut roots = self.protected_roots.clone();
        roots.push(self.root.clone());
        roots.extend(self.tasks.values().map(|t| t.root.clone()));
        roots
    }
    pub fn import_claims(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.tasks
            .values()
            .filter(|t| t.remote.is_none() && t.step != Step::Done)
            .filter_map(|t| t.source.clone())
    }

    pub fn protected_without_file_actions(&self) -> Vec<PathBuf> {
        self.active_protected_paths("", None)
    }

    fn protected_except(&self, key: &str, owned: Option<&Path>) -> Vec<PathBuf> {
        let mut paths = self.active_protected_paths(key, owned);
        paths.extend(self.file_action_roots.iter().cloned());
        paths
    }

    fn active_protected_paths(&self, key: &str, owned: Option<&Path>) -> Vec<PathBuf> {
        let mut paths = self.protected_roots.clone();
        if let Some(source) = owned {
            // Only the relocation job is entitled to take its own registered directory.
            if let Some(index) = paths.iter().position(|p| p == source) {
                paths.swap_remove(index);
            }
        }
        paths.push(self.art_dir.clone());
        paths.push(self.root.join(".wdeck-staging"));
        for (other, operation) in &self.operations {
            if other != key {
                paths.extend(operation.intent.paths().iter().cloned());
            }
        }
        for (other, task) in &self.tasks {
            paths.push(task.root.join(".wdeck-staging"));
            if other == key
                || task.is_draft()
                || task.existing.is_some()
                || matches!(task.step, Step::Done | Step::TrashConfirm)
            {
                continue;
            }
            if let Some(source) = task.source.as_ref().filter(|_| task.remote.is_none()) {
                paths.push(source.clone());
            }
            if task.step == Step::Creating {
                if let Some(path) = initial_plan(task)
                    .ok()
                    .as_ref()
                    .and_then(destination_for_plan)
                {
                    paths.push(path);
                }
            }
            if let Some(job) = &task.prepared {
                if task.step == Step::Trashing {
                    paths.extend(storage::cleanup_sources(job, &self.move_roots));
                }
                if let Some(path) = destination_for_plan(&job.plan) {
                    paths.push(path);
                }
            }
        }
        paths
    }

    fn check_reservation(&self, key: &str, plan: &ImportPlan) -> Result<()> {
        let protected = self.protected_for(key);
        let mut paths = if self.tasks.get(key).is_some_and(|t| t.remote.is_some()) {
            Vec::new()
        } else {
            vec![plan.source.clone()]
        };
        if let Some(path) = destination_for_plan(plan) {
            paths.push(path);
        }
        let occupied = self.destination_reserved(key, plan)
            || protected
                .iter()
                .any(|other| plan.library_root.starts_with(other))
            || paths.iter().any(|path| {
                protected
                    .iter()
                    .any(|other| storage::lexical_overlap(path, other))
            });
        ensure!(!occupied, "来源或目标与已登记游戏、受管位置或在途任务重叠");
        if plan.mode == ImportMode::ExtractRar {
            if let Some(group) = storage::source_volume_group(&plan.source) {
                let used = self.tasks.iter().any(|(other_key, task)| {
                    other_key != key
                        && !task.is_draft()
                        && task.mode == Some(ImportMode::ExtractRar)
                        && task.step != Step::Done
                        && task
                            .source
                            .as_deref()
                            .and_then(storage::source_volume_group)
                            .as_ref()
                            == Some(&group)
                });
                ensure!(!used, "该 RAR 卷组已交给另一个导入任务");
            }
        }
        Ok(())
    }

    fn change_value(
        &mut self,
        db: &Connection,
        key: &str,
        field: &str,
        value: &str,
    ) -> Result<Vec<Outcome>> {
        let mut action = None;
        if field == "mode" {
            let task = &self.tasks[key];
            let Some(mode) = task
                .source_modes(task.move_available(&self.move_roots))
                .iter()
                .copied()
                .find(|mode| mode_value(*mode) == value)
                .filter(|mode| {
                    task.is_draft()
                        && task.remote.is_none()
                        && task.can_select_mode(*mode, &self.move_roots)
                })
            else {
                return Ok(Vec::new());
            };
            let task = self.task(key)?;
            task.mode = Some(mode);
            task.message.clear();
            return self.changed(db, key);
        }
        let task = self.task(key)?;
        match field {
            "remember" => task.remember_password = value == "true",
            "name" => {
                task.name = value.into();
            }
            "maker" => {
                task.maker = value.into();
            }
            "suffix-folder" => {
                if let Some(name) = task.editor.suggested_folder.take() {
                    task.editor
                        .numbered_from
                        .get_or_insert_with(|| task.destination_name.clone());
                    task.destination_name = name;
                    task.clear_issue();
                }
            }
            "query" => {
                task.editor.typed_app_id = value.trim().parse().ok();
                task.query = value.into();
                task.pending_meta = None;
            }
            "runner" => {
                task.runner = match value {
                    "0" => Runner::Proton,
                    "1" => Runner::Native,
                    "2" => Runner::Java,
                    _ => return Ok(Vec::new()),
                };
                task.reset_probe();
                task.pending_meta = None;
            }
            "entries-next" => task.editor.entry_offset += entry::PAGE,
            "entries-prev" => {
                task.editor.entry_offset = task.editor.entry_offset.saturating_sub(entry::PAGE)
            }
            _ if field.starts_with("entry-file-") => {
                let index = index_of(field, "entry-file-").ok_or_else(|| anyhow!("无效入口"))?;
                let Some((path, kind)) = task.entry_options().nth(index) else {
                    return Ok(vec![]);
                };
                let path = path.to_owned();
                if let Some(prior) = &mut task.submission {
                    // A deliberate choice can accept new bytes at the same path.
                    // It never authorizes publication without a new confirmation.
                    prior.review = Some(Issue::Review);
                    prior.executable = None;
                }
                if let Some(retained) = &mut task.retained_metadata {
                    retained.entry_check = None;
                }
                task.select_entry(path, kind);
                task.check_icon_size();
                if task.step == Step::Entry {
                    task.step = task.editor.step();
                }
                task.editor.overlay = editor::Overlay::None;
                task.editor.entry_offset = 0;
                task.bump();
                save(db, key, task)?;
                self.inspect_next();
                return Ok(vec![]);
            }
            "pe-name" => {
                if let Some(name) = task
                    .pe
                    .as_ref()
                    .and_then(|pe| pe.evidence.product_name.clone())
                {
                    task.name = name.clone();
                    task.query = name;
                    task.clear_lookup();
                }
            }
            "pe-maker" => {
                if let Some(maker) = task
                    .pe
                    .as_ref()
                    .and_then(|pe| pe.evidence.company_name.clone())
                {
                    task.maker = maker;
                }
            }
            "reconcile" => {
                let job =
                    storage::load(db, task.id)?.ok_or_else(|| anyhow!("missing storage job"))?;
                if job.state != JobState::Publishing {
                    let issue = task.issue.unwrap_or(Issue::Review);
                    return self.mark_publication_failed(db, key, job, issue);
                }
                task.clear_issue();
                task.bump();
                self.queue(key, Work::Recover(job));
                return Ok(Vec::new());
            }
            "retry-cleanup" => {
                let job =
                    storage::load(db, task.id)?.ok_or_else(|| anyhow!("missing storage job"))?;
                if job.state == JobState::Cancelled {
                    return match self.erase(db, key) {
                        Ok(()) => Ok(vec![Outcome::Dismiss(key.into())]),
                        Err(error) => Ok(self.storage_retry_needed(
                            key,
                            &error,
                            Some("暂存清理已完成，任务记录仍待更新"),
                        )),
                    };
                }
                task.clear_issue();
                task.bump();
                self.queue(key, Work::Cleanup(job));
                return Ok(Vec::new());
            }
            _ => {
                if let Some(index) = index_of(field, "term-") {
                    if let Some(term) = task.search_terms().get(index) {
                        task.query = term.text.clone();
                        task.pending_meta = None;
                    }
                } else if let Some(index) = index_of(field, "recent-query-") {
                    if let Some(term) = task.recent_queries.get(index) {
                        task.query = term.clone();
                        task.pending_meta = None;
                    }
                } else if let Some(index) = index_of(field, "pe-icon-") {
                    if let (Some(source), Some(pe), Some((group, frame))) = (
                        EntrySource::for_task(task),
                        &task.pe,
                        task.icon_choices().get(index).copied(),
                    ) {
                        let id = editor::art::pe_key(group, frame);
                        // Recheck the file stamp when the user adopts a specific frame.
                        action = Some(Action::Icon(
                            source,
                            pe.stamp,
                            group.id.clone(),
                            group.language,
                            frame.id,
                            task.cache_path()?,
                            Cancellation::default(),
                        ));
                        task.editor.loading = Some((id, false));
                    }
                }
            }
        }
        task.message.clear();
        self.changed(db, key)?;
        if let Some(action) = action {
            self.metadata(key, action)
        } else {
            Ok(Vec::new())
        }
    }

    fn lookup(&mut self, db: &Connection, key: &str, page: Option<u16>) -> Result<Vec<Outcome>> {
        let provider = self.tasks[key]
            .editor
            .provider
            .unwrap_or(wdeck_metadata::Provider::Vndb);
        let query = match ApprovedQuery::for_provider(provider, &self.tasks[key].query) {
            Ok(query) => query,
            Err(_) => {
                self.task(key)?.message = format!("请输入游戏名称或 {} 条目编号", provider.label());
                return self.changed(db, key);
            }
        };
        if page.is_none() {
            let task = self.task(key)?;
            task.editor.provider = Some(provider);
            task.recent_queries.retain(|term| term != query.text());
            task.recent_queries.insert(0, query.text().into());
            task.recent_queries.truncate(4);
            self.changed(db, key)?;
        }
        self.metadata(key, Action::Lookup(query, page.unwrap_or(1)))
    }

    fn request_releases(&mut self, key: &str, more: bool) -> Result<Vec<Outcome>> {
        let task = &self.tasks[key];
        let work = task
            .work
            .as_ref()
            .ok_or_else(|| anyhow!("尚未选择 VNDB 作品"))?;
        let page = if more {
            task.releases_page.saturating_add(1)
        } else {
            1
        };
        self.metadata(key, Action::Releases(work.id.clone(), page))
    }

    fn reveal(&mut self, key: &str) -> Result<Vec<Outcome>> {
        let cache = self.task(key)?.cache_path()?;
        let Some((slot, candidate)) = self.task(key)?.reveal.clone() else {
            return Ok(Vec::new());
        };
        self.metadata(key, Action::Vndb(slot, candidate, true, cache))
    }

    pub fn set_network_epoch(&mut self, epoch: std::sync::Arc<std::sync::atomic::AtomicU64>) {
        self.network_epoch = epoch;
    }

    pub fn invalidate_metadata_network(&mut self) {
        for (key, token) in &self.metadata_workers {
            let Some(task) = self.tasks.get_mut(key) else {
                continue;
            };
            if task
                .pending_meta
                .as_ref()
                .is_some_and(|request| request.token == *token && request.network_epoch.is_some())
            {
                task.pending_meta = None;
                task.message = "网络已变化，请重新获取资料".into();
                task.bump();
            }
        }
    }

    fn metadata(&mut self, key: &str, action: Action) -> Result<Vec<Outcome>> {
        if self.metadata_workers.contains_key(key) {
            return Ok(Vec::new());
        }
        if self.metadata_workers.len() >= MAX_METADATA_WORKERS {
            let task = self.task(key)?;
            task.message = "资料读取任务已满，请稍后重试".into();
            task.bump();
            return Ok(Vec::new());
        }
        self.token = self.token.saturating_add(1);
        let token = self.token;
        let generation = self
            .network_epoch
            .load(std::sync::atomic::Ordering::Acquire);
        let task = self.task(key)?;
        let artwork = match &action {
            Action::Local(slot, ..) => Some(ArtworkRequest {
                slot: *slot,
                source: ImageSource::Local,
                selection: None,
            }),
            Action::Icon(_, _, group, language, frame, _, cancel) => {
                task.icons.frame = Some(cancel.clone());
                Some(ArtworkRequest {
                    slot: Slot::Icon,
                    source: ImageSource::PeIcon {
                        group_id: group.clone(),
                        language: *language,
                        frame_id: *frame,
                    },
                    selection: None,
                })
            }
            Action::Vndb(slot, candidate, _, _) => Some(ArtworkRequest {
                slot: *slot,
                source: candidate.source(),
                selection: task.artwork_selection(),
            }),
            _ => None,
        };
        if artwork.is_some() {
            task.preview = None;
            task.reveal = None;
        }
        let loading = if matches!(&action, Action::Vndb(..) | Action::Icon(..)) {
            task.editor.loading.take()
        } else {
            None
        };
        let auto = loading.as_ref().is_some_and(|(_, auto)| *auto);
        let origin = match &action {
            Action::Vndb(..) => task.editor.selected_origin.clone(),
            Action::Icon(..) => "EXE".into(),
            Action::Local(_, path, _) => path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            _ => "本地".into(),
        };
        let provider = match &action {
            Action::Lookup(q, _) => Some(q.provider()),
            Action::Releases(..) => Some(wdeck_metadata::Provider::Vndb),
            _ => None,
        };
        task.pending_meta = Some(PendingMetadata {
            network_epoch: matches!(
                action,
                Action::Lookup(..) | Action::Releases(..) | Action::Vndb(..)
            )
            .then_some(generation),
            token,
            provider,
            artwork,
            loading,
            origin,
            detail: task.editor.detail.take(),
            open_preview: !auto,
        });
        if !auto && provider.is_none() {
            task.message = "正在读取资料".into();
        }
        task.bump();
        self.metadata_workers.insert(key.into(), token);
        #[cfg(test)]
        if let Some(requests) = &self.test_metadata_requests {
            let _ = requests.send((key.into(), token, action));
            return Ok(Vec::new());
        }
        if worker::dispatch_metadata(
            self.send.clone(),
            key.into(),
            token,
            action,
            self.local_backend.clone(),
        )
        .is_err()
        {
            self.metadata_workers.remove(key);
            let task = self.task(key)?;
            task.pending_meta = None;
            task.message = "无法启动资料读取，请稍后重试".into();
        }
        Ok(Vec::new())
    }

    fn handle_metadata(
        &mut self,
        db: &Connection,
        key: &str,
        token: u64,
        result: Result<Metadata>,
        proxy: Option<(String, bool)>,
    ) -> Result<Vec<Outcome>> {
        let Some(task) = self.tasks.get_mut(key) else {
            return Ok(Vec::new());
        };
        if task
            .pending_meta
            .as_ref()
            .is_none_or(|pending| pending.token != token)
        {
            // An edit or navigation invalidated the result, but the task's
            // controls can now issue another request. Entry changes may have
            // queued a new gallery while the cancelled frame was exiting.
            task.bump();
            if task.in_gallery() && task.pe.is_some() && !task.editor.frozen {
                self.load_gallery(key)?;
            }
            return Ok(Vec::new());
        }
        task.icons.frame = None;
        let pending = task.pending_meta.take().unwrap();
        if pending.network_epoch.is_some_and(|epoch| {
            epoch
                != self
                    .network_epoch
                    .load(std::sync::atomic::Ordering::Acquire)
        }) {
            task.message = "网络已变化，请重新获取资料".into();
            task.bump();
            return Ok(Vec::new());
        }
        task.message.clear();
        let detail = pending.detail;
        let loading = pending.loading;
        let try_next_image = loading.as_ref().is_some_and(|(_, auto)| *auto)
            && result.as_ref().is_err_and(|error| {
                matches!(
                    error.downcast_ref::<wdeck_metadata::MetadataError>(),
                    Some(
                        wdeck_metadata::MetadataError::ProviderResponseInvalid
                            | wdeck_metadata::MetadataError::InvalidImageReference
                            | wdeck_metadata::MetadataError::InvalidImage
                            | wdeck_metadata::MetadataError::TooLarge
                    )
                )
            });
        if result.is_err() {
            if let Some((id, _)) = &loading {
                task.editor.failed.insert(id.clone());
            }
            if matches!(
                pending.artwork.as_ref().map(|a| &a.source),
                Some(ImageSource::PeIcon { .. })
            ) && result.as_ref().is_err_and(|e| {
                matches!(
                    e.downcast_ref::<wdeck_metadata::MetadataError>(),
                    Some(wdeck_metadata::MetadataError::LocalFileUnavailable)
                )
            }) {
                // This is the live frame's stamp check, not a stale completion.
                // Preserve review even if losing the early source also ends
                // the in-flight rebind. A formal file can still fill the gap.
                let early = task.icons.early.is_some();
                task.icons.review |= task.new_import() && task.pe.is_some();
                task.reset_probe();
                if early {
                    task.icons.waiting = Some("启动文件已变化，等待正式文件");
                } else {
                    task.probe = entry::Probe::Failed("启动文件已变化，请重新读取");
                }
            }
        }
        match result {
            Ok(Metadata::Committed(_) | Metadata::Nup(_) | Metadata::Rejected(_)) => {
                return Ok(Vec::new())
            }
            Ok(Metadata::Works(_, results)) if detail.is_some() => {
                if let Some(w) = results.works.into_iter().find(|w| {
                    Some(&w.id) == detail.as_ref()
                        && Some(w.provider()) == pending.provider
                        && !w.needs_details()
                }) {
                    task.match_work(w);
                } else {
                    task.message = "未能核实完整条目，已保留原候选".into();
                }
            }
            Ok(Metadata::Works(page, results)) => {
                if let Some(provider) = pending.provider {
                    let result = task.editor.searches.entry(provider).or_default();
                    result.works = results
                        .works
                        .into_iter()
                        .filter(|w| w.provider() == provider)
                        .collect();
                    if let Some(platform) = task.runner.platform() {
                        result.works.sort_by_key(|work| {
                            match work.platform_match(platform.aliases()) {
                                Some(true) => 0,
                                None => 1,
                                Some(false) => 2,
                            }
                        });
                    }
                    result.page = page;
                    result.more = results.more;
                    result.query.clone_from(&task.query);
                    if result.works.is_empty() {
                        task.message = "没有匹配的作品".into();
                    }
                }
            }
            Ok(Metadata::Releases(page, releases)) => {
                if page == 1 {
                    task.releases.clear();
                    task.editor
                        .gallery_page
                        .remove(wdeck_metadata::Provider::Vndb.key());
                }
                if let Some(work) = &task.work {
                    task.releases.extend(
                        releases
                            .releases
                            .into_iter()
                            .filter(|release| release.contains_work(&work.id)),
                    );
                }
                task.editor.vndb_artwork = task
                    .work
                    .as_ref()
                    .map(|work| Arc::new(work.artwork_with_releases(&task.releases)));
                task.releases_more = releases.more && page < 20;
                task.releases_page = page;
            }
            Ok(Metadata::Artwork(slot, image)) => {
                if task.in_editor()
                    && pending.artwork.is_some_and(|expected| {
                        expected.slot == slot
                            && expected.source == image.source
                            && (expected.selection.is_none()
                                || expected.selection == task.artwork_selection())
                    })
                {
                    let path = task.remember_image(&image);
                    if image.source == ImageSource::Local
                        && !task.editor.local_images.iter().any(|(p, _)| *p == path)
                    {
                        if task.editor.local_images.len() == 32 {
                            task.editor.local_images.remove(0);
                        }
                        task.editor
                            .local_images
                            .push((path.clone(), pending.origin.clone()));
                    }
                    let auto = loading.as_ref().is_some_and(|(_, auto)| *auto);
                    if let Some((id, _)) = loading {
                        task.editor.failed.remove(&id);
                        task.editor.images.insert(id, path.clone());
                    }
                    if !auto
                        && pending.open_preview
                        && task.in_gallery()
                        && task.editor.overlay == editor::Overlay::None
                        && task.preview.is_none()
                        && task.reveal.is_none()
                    {
                        task.editor.selected_origin = if image.source == ImageSource::Local {
                            "本地".into()
                        } else {
                            pending.origin
                        };
                        task.preview = Some((slot, path));
                    }
                }
            }
            Ok(Metadata::Pe(evidence)) => {
                task.probe = entry::Probe::Ready;
                task.pe = Some(evidence);
            }
            Err(error) => {
                task.message =
                    if let Some(error) = error.downcast_ref::<wdeck_metadata::MetadataError>() {
                        use wdeck_metadata::MetadataError::*;
                        match error {
                            InvalidQuery | InvalidId | InvalidPage => "请检查来源编号或查询词",
                            ProxyInvalid => "无法读取 wDeck 代理配置，请检查网络代理设置",
                            ProxyUnavailable => "代理连接失败，请检查 wDeck 代理地址和网络",
                            NetworkUnavailable => "无法连接资料来源，请检查网络和代理设置",
                            ProviderResponseInvalid if loading.is_some() => "无法读取这张图片",
                            ProviderUnavailable | AccessDenied | ProviderResponseInvalid => {
                                "来源暂不可用，请稍后重试"
                            }
                            TimedOut if loading.is_some() => {
                                "图片下载超时，请检查 wDeck 代理设置或选择图片重试"
                            }
                            TimedOut => "读取资料超时，请重试",
                            RateLimited => "请求过于频繁，请稍后重试",
                            ImageHidden => "显示前请先确认图片内容",
                            InvalidImageReference | InvalidImage => "无法读取图片格式或来源",
                            InvalidNup => "NUP 容器无效或格式不受支持",
                            MissingNupBase => "仅有更新或附加内容，请选择游戏本体",
                            InvalidPe => "无法读取该程序的 Windows 资源",
                            IconUnavailable => "没有可用的 EXE 图标",
                            TooLarge | PeLimit(_) => "文件超出处理上限",
                            LocalFileUnavailable if task.in_gallery() => {
                                "无法读取所选文件，可选择本地图标或图片"
                            }
                            LocalFileUnavailable => "无法读取所选文件",
                            CacheUnavailable => "无法保存图片缓存",
                            InvalidRequest => "无法处理所选资料",
                        }
                        .into()
                    } else {
                        "读取本地资料失败".into()
                    };
            }
        }
        if let Some(provider) = pending.provider {
            if task.editor.tab == 0 || task.editor.provider != Some(provider) {
                task.editor.searches.entry(provider).or_default().message =
                    std::mem::take(&mut task.message);
            }
        }
        let resume_gallery = try_next_image || task.message.is_empty();
        let recheck = task.icons.waiting.is_some();
        self.changed(db, key)?;
        if recheck {
            self.inspect_next();
        }
        if resume_gallery {
            self.load_gallery(key)?;
        }
        // Only catalogue requests made in this process have attributable
        // transport results. Local files and sandboxed artwork do not.
        Ok(match (pending.provider, pending.network_epoch, proxy) {
            (Some(_), Some(_), Some((endpoint, connected))) => {
                vec![Outcome::ProxyEvidence(endpoint, connected)]
            }
            _ => Vec::new(),
        })
    }

    fn handle_storage<F>(
        &mut self,
        db: &Connection,
        key: &str,
        completion: Completion,
        register: F,
    ) -> Result<Vec<Outcome>>
    where
        F: FnOnce(&Transaction<'_>, &Installation, Option<&Installation>) -> Result<()>,
    {
        let Some(task) = self.tasks.get(key) else {
            return Ok(Vec::new());
        };
        let id = task.id;
        if task.step == Step::Cancelling && !matches!(completion, Completion::Cleanup(_, _)) {
            return match storage::load(db, id) {
                Ok(Some(job)) => {
                    self.queue(key, Work::Cleanup(job));
                    Ok(Vec::new())
                }
                Ok(None) => Ok(Vec::new()),
                Err(error) => Ok(self.storage_retry_needed(key, &error, Some("暂存清理仍待完成"))),
            };
        }
        match completion {
            Completion::Promoted(revision, epoch, result) => {
                self.art_promoted(db, key, revision, epoch, result)
            }
            Completion::Create(plan, result) => self.finish_creation(db, key, &plan, result),
            Completion::Prepare(job, _, result) => {
                let mut next = task.clone();
                self.stop_discovery(key);
                next.recheck_failed = result
                    .as_ref()
                    .is_err_and(|e| e.is::<diagnostics::Recheck>());
                next.failure_detail = result.as_ref().err().and_then(diagnostics::detail);
                next.network_error = result
                    .as_ref()
                    .err()
                    .and_then(|e| e.downcast_ref::<wdeck_protocol::NetworkError>())
                    .copied();
                let result = (|| {
                    let tx = db.unchecked_transaction()?;
                    let result = result
                        .map_err(|error| {
                            // Keep persisted failures readable by older releases.
                            if next.network_error
                                == Some(wdeck_protocol::NetworkError::UnsupportedEntry)
                            {
                                next.network_error = None;
                                Issue::UnsafePath
                            } else if next.network_error.is_some() {
                                Issue::SourceUnavailable
                            } else {
                                storage::issue(&error)
                            }
                        })
                        .and_then(|prepared| {
                            advance_entry(&mut next, &prepared)?;
                            Ok(prepared)
                        });
                    let storage_job = match result {
                        Ok(prepared) => storage::record_prepared(&tx, id, &prepared)?,
                        Err(issue) => storage::record_failure(&tx, id, job.generation, issue)?,
                    };
                    next.issue = storage_job.issue;
                    if next.issue.is_some() {
                        next.clear_copied_entries();
                    } else {
                        next.copied.clear();
                        next.early_entries.clear();
                        next.discovery_finished = false;
                        next.download_status = None;
                    }
                    next.prepared = Some(std::sync::Arc::new(storage_job));
                    next.progress = None;
                    next.bump();
                    save(&tx, key, &next)?;
                    tx.commit()?;
                    Ok(())
                })();
                match result {
                    Ok(()) => {
                        if self.approved_moves.remove(&next.id)
                            && next.issue.is_none()
                            && next
                                .relocation
                                .as_ref()
                                .is_some_and(|g| g.managed.is_some())
                        {
                            next.step = Step::MoveConfirm;
                            self.tasks.insert(key.into(), next);
                            return match self.confirm(db, key, register) {
                                Ok(out) => Ok(out),
                                Err(e) => self.publication_failed(db, key, storage::issue(&e)),
                            };
                        }
                        let body = next
                            .issue
                            .map_or(pages::prepared_status(job.plan.mode), |issue| {
                                pages::task_issue(&next, issue)
                            });
                        let failed = next.issue.is_some();
                        let cancelled = next.issue == Some(Issue::Cancelled)
                            || next.network_error == Some(wdeck_protocol::NetworkError::Cancelled);
                        self.tasks.insert(key.into(), next);
                        if cancelled || self.submitting(key) {
                            return Ok(Vec::new());
                        }
                        if self.submitted(key) && !failed {
                            return self.advance_submission(db, key, false);
                        }
                        if !failed && self.tasks[key].new_import() {
                            return Ok(vec![]);
                        }
                        Ok(vec![if failed {
                            self.failure_notice(key, body)
                        } else {
                            self.notice(key, body)
                        }])
                    }
                    Err(error) => Ok(self.storage_retry_needed(
                        key,
                        &error,
                        Some("准备结果暂未保存，请重试或保留资料后重选"),
                    )),
                }
            }
            Completion::SuggestedFolder(suggestion) => {
                let out = self.publication_failed(db, key, Issue::Conflict)?;
                let task = self.task(key)?;
                if task.step == Step::Confirm {
                    task.editor.suggested_folder = suggestion;
                }
                Ok(out)
            }
            Completion::Replacement(candidate) => {
                let task = self.task(key)?;
                task.require_review(Issue::Conflict);
                task.replacement = Some(*candidate);
                task.step = Step::ReplaceConfirm;
                task.clear_issue();
                self.changed(db, key)?;
                Ok(vec![
                    self.notice(key, "目标目录已存在，请核对后选择是否替换")
                ])
            }
            Completion::Retirement(result) => {
                match result.and_then(|prepared| self.authorize_operation(db, key, *prepared)) {
                    Ok(outcome) => Ok(outcome),
                    Err(_) => {
                        self.transition(db, key, Step::Done)?;
                        Ok(vec![self.notice(key, "无法开始安全回收，请重新核对原件")])
                    }
                }
            }
            Completion::Publication(result) => {
                match result.and_then(|operation| self.authorize_operation(db, key, *operation)) {
                    Ok(outcome) => Ok(outcome),
                    Err(error) if error.is::<submission::PackageChanged>() => {
                        self.reselect_entry(db, key)
                    }
                    Err(error)
                        if storage::issue(&error) == Issue::Conflict
                            && self.tasks[key].can_number_folder() =>
                    {
                        let job = self.tasks[key]
                            .prepared
                            .clone()
                            .ok_or_else(|| anyhow!("missing prepared job"))?;
                        self.check_folder_conflict(db, key, (*job).clone())
                    }
                    Err(error) => self.publication_failed(db, key, storage::issue(&error)),
                }
            }
            Completion::Abandon(result) => {
                if result
                    .and_then(|proof| storage::finish_abandon_unmoved(db, *proof))
                    .is_err()
                {
                    self.transition(db, key, Step::Review)?;
                    let task = self.task(key)?;
                    if !task.new_import() {
                        return Ok(vec![Outcome::Inform("无法核实原目录仍在，请检查新旧路径")]);
                    }
                    task.issue = Some(Issue::Review);
                    return Ok(vec![
                        self.failure_notice(key, "无法核实原目录仍在，请检查新旧位置")
                    ]);
                }
                self.erase(db, key)?;
                Ok(vec![Outcome::Dismiss(key.into())])
            }
            Completion::Recover(previous, result) => {
                let result = match result {
                    Ok(proof) => storage::finish_legacy_recovery(db, *proof, |tx, published| {
                        self.check_reservation(key, &previous.plan)?;
                        register(
                            tx,
                            &task.installation(Some(published))?,
                            task.relocation.as_ref(),
                        )
                    }),
                    Err(error) if storage::issue(&error) == Issue::Conflict => {
                        // This branch only marks the legacy row for review.
                        storage::finish_recovery(
                            db,
                            &previous,
                            storage::RecoveryCheck::Review,
                            |_, _| unreachable!(),
                        )
                    }
                    Err(error) => Err(error),
                };
                match result {
                    Ok(storage::Recovery::Published(published)) => {
                        self.published(db, key, &published)
                    }
                    Ok(storage::Recovery::Ready) => {
                        let task = self.task(key)?;
                        task.prepared = storage::load(db, id)?.map(Arc::new);
                        task.clear_issue();
                        self.transition(db, key, Step::Confirm)?;
                        Ok(vec![self.notice(key, "暂存已恢复，等待确认入库")])
                    }
                    Ok(storage::Recovery::Review) => {
                        self.task(key)?.prepared = storage::load(db, id)?.map(Arc::new);
                        self.task(key)?.issue = Some(Issue::Review);
                        self.transition(db, key, Step::Review)?;
                        Ok(vec![self.failure_notice(key, pages::issue(Issue::Review))])
                    }
                    Ok(storage::Recovery::Unchanged(_)) => Ok(Vec::new()),
                    Err(error) => self.publication_failed(db, key, storage::issue(&error)),
                }
            }
            Completion::Cleanup(job, outcome) => {
                let result = outcome
                    .and_then(|()| storage::finish_cleanup(db, id, job.generation))
                    .and_then(|job| {
                        let cancelled = job.state == JobState::Cancelled;
                        if cancelled || self.parked.contains(key) || self.submitted(key) {
                            self.erase(db, key)?;
                        }
                        Ok(Vec::new())
                    });
                match result {
                    Ok(outcomes) => Ok(outcomes),
                    Err(error) => {
                        self.parked.remove(key);
                        Ok(self.storage_retry_needed(key, &error, Some("暂存清理仍待完成")))
                    }
                }
            }
            _ => Ok(Vec::new()),
        }
    }

    fn check_folder_conflict(
        &mut self,
        db: &Connection,
        key: &str,
        mut job: Job,
    ) -> Result<Vec<Outcome>> {
        let task = &self.tasks[key];
        job.plan.destination = Some(pages::destination(task)?);
        let original = task
            .editor
            .numbered_from
            .as_ref()
            .unwrap_or(&task.destination_name)
            .clone();
        if task.step != Step::Publishing {
            self.transition(db, key, Step::Publishing)?;
        }
        let task = self.task(key)?;
        task.clear_issue();
        task.editor.suggested_folder = None;
        task.message.clear();
        self.queue(key, Work::SuggestFolder(job, original));
        Ok(vec![])
    }

    fn publication_failed(
        &mut self,
        db: &Connection,
        key: &str,
        issue: Issue,
    ) -> Result<Vec<Outcome>> {
        let id = self.tasks[key].id;
        let result =
            storage::load(db, id).and_then(|job| job.ok_or_else(|| anyhow!("missing storage job")));
        match result {
            Ok(job) => self.mark_publication_failed(db, key, job, issue),
            Err(error) => {
                Ok(self.storage_retry_needed(key, &error, Some("入库结果暂未读取，请重新核对")))
            }
        }
    }

    fn mark_publication_failed(
        &mut self,
        db: &Connection,
        key: &str,
        job: Job,
        issue: Issue,
    ) -> Result<Vec<Outcome>> {
        let task = self.task(key)?;
        task.replacement = None;
        task.clear_issue();
        let (step, issue) = match job.state {
            JobState::Ready => (Step::Confirm, issue),
            JobState::Publishing => (Step::Publishing, issue),
            _ => (Step::Review, Issue::Review),
        };
        apply_step(task, step);
        task.prepared = Some(std::sync::Arc::new(job));
        task.issue = Some(issue);
        task.require_review(issue);
        task.bump();
        let notice = if save(db, key, task).is_ok() {
            pages::task_issue(task, issue)
        } else {
            "入库核对状态暂未保存，请按当前任务提示处理"
        };
        if issue == Issue::Cancelled {
            return Ok(Vec::new());
        }
        Ok(vec![self.failure_notice(key, notice)])
    }

    fn published(
        &mut self,
        db: &Connection,
        key: &str,
        published: &storage::Published,
    ) -> Result<Vec<Outcome>> {
        let installation = self.tasks[key].installation(Some(published))?;
        if !self.protected_roots.contains(&installation.root) {
            let mut roots = self.protected_roots.clone();
            roots.push(installation.root.clone());
            self.set_protected_roots(roots)?;
        }
        let job = storage::load(db, published.job_id).and_then(|job| {
            job.filter(|job| job.state == JobState::Published)
                .ok_or_else(|| anyhow!("missing published storage job"))
        });
        let task = self.task(key)?;
        apply_step(task, Step::Done);
        task.replacement = None;
        task.clear_issue();
        task.issue = job.as_ref().err().map(storage::issue);
        task.prepared = job.as_ref().ok().cloned().map(Arc::new);
        task.bump();
        let saved = save(db, key, task).is_ok();
        let message = match job {
            Ok(job) => {
                if self.submitted(key) {
                    self.parked.insert(key.into());
                }
                self.queue(key, Work::Cleanup(job));
                if saved {
                    "已添加到游戏库"
                } else {
                    "已添加到游戏库，任务状态暂未保存"
                }
            }
            Err(_) => "已添加到游戏库，暂存清理仍待完成",
        };
        Ok(vec![
            Outcome::Published(Box::new(installation)),
            self.notice(key, message),
        ])
    }

    fn notice(&self, key: &str, body: &str) -> Outcome {
        let task = &self.tasks[key];
        Outcome::Notify(Toast {
            thumbnail: String::new(),
            id: key.into(),
            title: task.title(),
            body: body.into(),
            generation: task.revision,
        })
    }

    fn failure_notice(&mut self, key: &str, body: &str) -> Outcome {
        let task = self.tasks.get_mut(key).expect("failed task exists");
        failure_log::task(task);
        if !task.import_failed() {
            return self.notice(key, body);
        }
        task.failure_presentation = FailurePresentation::Pending;
        task.failure_summary = task
            .issue
            .filter(|issue| pages::task_issue(task, *issue) != body)
            .map(|_| body.into());
        Outcome::ImportFailed(Toast {
            thumbnail: String::new(),
            id: key.into(),
            title: if task.submitted() {
                task.title()
            } else {
                pages::failure_title(task).into()
            },
            body: body.into(),
            generation: task.revision,
        })
    }
}

fn apply_step(task: &mut Task, step: Step) {
    if step == Step::Cancelling && task.mode == Some(ImportMode::ExtractRar) {
        task.clear_copied_entries();
    }
    task.step = step;
    if matches!(step, Step::Done | Step::Cancelling) {
        task.finish_editor();
    }
    if step == Step::Metadata {
        task.init_folder();
        task.editor.tab = 0;
    }

    task.pending_meta = None;
    task.preview = None;
    task.reveal = None;
    task.message.clear();
}

fn normalize_protected(roots: &mut [PathBuf]) -> Result<()> {
    ensure!(
        roots.iter().all(|path| path.is_absolute()
            && !path.components().any(|part| part == Component::ParentDir)),
        "protected paths must be absolute paths without traversal"
    );
    roots.sort_unstable();
    Ok(())
}

fn index_of(field: &str, prefix: &str) -> Option<usize> {
    field.strip_prefix(prefix)?.parse().ok()
}

fn destination_for_plan(plan: &ImportPlan) -> Option<PathBuf> {
    Some(plan.library_root.join(plan.destination.as_ref()?))
}

const RESELECT_SOURCE: &str = "请重新选择来源，确认是单个文件还是整个目录";

fn mode_value(mode: ImportMode) -> &'static str {
    match mode {
        ImportMode::Copy => "1",
        ImportMode::ExtractRar => "2",
        ImportMode::Move => "3",
    }
}

impl Task {
    fn move_in_scope(&self, roots: &storage::MoveRoots) -> bool {
        self.remote.is_none()
            && (self.existing.is_some()
                || selected_source_kind(self) == Some(storage::SourceKind::Directory))
            && self
                .source
                .as_deref()
                .is_some_and(|source| roots.allows(source))
            && roots.allows_library(&self.root)
    }

    fn move_available(&self, roots: &storage::MoveRoots) -> bool {
        self.move_in_scope(roots)
            && (!self.is_draft()
                || self
                    .preview_plan
                    .is_some_and(|plan| plan.blocked(ImportMode::Move).is_none()))
    }

    // The preview binds a live directory. After restart only a prepared job
    // has a durable source identity that can be verified again.
    fn needs_move_check(&self) -> bool {
        self.new_import()
            && self.mode == Some(ImportMode::Move)
            && self.preview_plan.is_none()
            && self
                .prepared
                .as_ref()
                .is_none_or(|job| job.prepared.is_none())
    }

    fn source_modes(&self, move_available: bool) -> &'static [ImportMode] {
        let Some(source) = &self.source else {
            return &[];
        };
        match selected_source_kind(self) {
            Some(storage::SourceKind::Directory) if move_available && self.remote.is_none() => {
                &[ImportMode::Copy, ImportMode::Move]
            }
            Some(storage::SourceKind::File) if storage::source_volume_group(source).is_some() => {
                &[ImportMode::ExtractRar]
            }
            Some(_) => &[ImportMode::Copy],
            None => &[],
        }
    }

    fn reset_source_mode(&mut self) {
        self.mode = self.source_modes(false).first().copied();
    }

    fn can_select_mode(&self, mode: ImportMode, roots: &storage::MoveRoots) -> bool {
        self.plan_check.is_none()
            && self
                .source_modes(self.move_available(roots))
                .contains(&mode)
            && self
                .preview_plan
                .is_none_or(|preview| preview.blocked(mode).is_none())
    }
}

fn initial_plan(task: &Task) -> Result<ImportPlan> {
    let mode = task.mode.ok_or_else(|| anyhow!(RESELECT_SOURCE))?;
    ensure!(
        task.source_modes(true).contains(&mode) && task.existing.is_none(),
        RESELECT_SOURCE
    );
    ensure!(
        task.root.is_absolute() && task.root.file_name().is_some(),
        "请重新选择游戏库"
    );
    Ok(ImportPlan {
        source: if let Some(source) = &task.remote {
            storage::download::input_path(
                &task.root,
                task.id,
                mode,
                source.directory,
                source
                    .location
                    .parts
                    .last()
                    .ok_or_else(|| anyhow!("missing source"))?,
            )?
        } else {
            task.source
                .clone()
                .ok_or_else(|| anyhow!("select a source"))?
        },
        library_root: task.root.clone(),
        destination: if task
            .relocation
            .as_ref()
            .is_some_and(|game| game.managed.is_some())
        {
            Some(pages::destination(task)?)
        } else {
            None
        },
        mode,
    })
}

fn selected_source_kind(task: &Task) -> Option<storage::SourceKind> {
    task.source_directory.map(source_kind).or_else(|| {
        let game = task.relocation.as_ref()?;
        (task.mode == Some(ImportMode::Move)
            && game.origin.is_some()
            && task.source.as_ref() == Some(&game.root))
        .then_some(storage::SourceKind::Directory)
    })
}

fn source_kind(directory: bool) -> storage::SourceKind {
    if directory {
        storage::SourceKind::Directory
    } else {
        storage::SourceKind::File
    }
}

fn job_source_kind(task: &Task, job: &Job) -> Option<storage::SourceKind> {
    selected_source_kind(task).or(job.source_kind).or_else(|| {
        job.prepared
            .as_ref()
            .filter(|_| job.state == JobState::Ready)
            .map(|prepared| source_kind(prepared.source_is_directory()))
    })
}

fn bind_selected_source_kind(db: &Connection, task: &Task, job: Job) -> Result<Job> {
    if matches!(
        job.state,
        JobState::Pending | JobState::Waiting | JobState::Ready
    ) {
        if let Some(expected) =
            job_source_kind(task, &job).filter(|kind| Some(*kind) != job.source_kind)
        {
            return storage::bind_source_kind(db, job.id, expected);
        }
    }
    Ok(job)
}

fn advance_prepared(task: &mut Task, job: &Job) -> Result<()> {
    let prepared = job
        .prepared
        .as_ref()
        .ok_or_else(|| anyhow!("missing prepared source"))?;
    advance_entry(task, prepared).map_err(|issue| anyhow!(pages::issue(issue)))
}

fn advance_entry(task: &mut Task, prepared: &storage::Prepared) -> Result<(), Issue> {
    if task.needs_move_check()
        || task.mode == Some(ImportMode::Move)
            && task
                .preview_plan
                .is_some_and(|plan| !plan.matches_move(prepared))
    {
        return Err(Issue::SourceChanged);
    }
    if task.submitted() || task.editor.frozen {
        task.step = Step::Preparing;
        return Ok(());
    }
    if task.mode == Some(ImportMode::ExtractRar)
        && task
            .copied_entry()
            .is_some_and(|entry| !entry.matches_archive(prepared))
    {
        task.clear_copied_entries();
    }
    task.init_folder();
    let selected = task
        .entry
        .as_deref()
        .is_some_and(|path| prepared.contains_file(path));
    if let Some(previous) = &task.relocation {
        if previous.origin.as_ref() != Some(&prepared.origin) || !selected {
            return Err(Issue::SourceChanged);
        }
        task.step = Step::Confirm;
    } else if selected && task.matches_entry(prepared) {
        // A late completion must preserve the current tab, edit or modal.
        task.step = if std::mem::take(&mut task.editor.platform_review) {
            Step::Confirm
        } else {
            task.editor.step()
        };
    } else if task.entry.is_none()
        && task.retained_entry_check().is_none()
        && prepared.entries.len() == 1
    {
        let entry = &prepared.entries[0];
        task.select_entry(entry.path.clone(), Some(entry.kind));
        task.step = task.editor.step();
    } else {
        if task.entry.take().is_some() {
            task.reset_probe();
            task.message = "之前的启动文件已失效，请重新选择".into();
            task.editor.overlay = editor::Overlay::None;
        }
        task.runner = Runner::default();
        task.editor.entry_offset = 0;
        task.step = Step::Entry;
    }
    Ok(())
}

fn valid_entry_hint(path: &Path) -> bool {
    storage::portable_path_key(path, usize::from(PickedPath::MAX_SCOPE)).is_ok()
        && storage::EntryKind::from_name(path) == Some(storage::EntryKind::WindowsExe)
}

fn choose_source(
    task: &mut Task,
    PickedPath {
        path,
        directory,
        entry_hint,
    }: PickedPath,
) {
    task.remote_summary = None;
    task.download_status = None;
    task.sample_prompt = false;
    task.network_error = None;
    task.remote = None;
    if task.source.as_deref() != Some(path.as_path()) || task.source_directory != Some(directory) {
        task.entry = None;
        task.reset_probe();
        task.runner = Runner::default();
    }
    let hinted = if directory {
        entry_hint.filter(|p| valid_entry_hint(p))
    } else {
        path.file_name().map(PathBuf::from)
    };
    if let Some(entry) =
        hinted.filter(|p| task.retained_entry_check().is_none() && task.entry.as_ref() != Some(p))
    {
        if let Some(kind) = storage::EntryKind::from_name(&entry) {
            task.select_entry(entry, Some(kind));
        }
    }
    task.clear_lookup();
    task.reset_artwork_candidates();
    task.pe = None;
    let previous = task
        .source
        .as_deref()
        .map(|source| source_title(source, task.source_directory == Some(true)));
    let title = source_title(&path, directory);
    if task.name.is_empty() || task.retained_metadata.is_none() && previous == Some(&task.name) {
        task.name = title.into();
        task.editor.auto_title = true;
        task.destination_name = storage::game_folder(title).unwrap_or_default();
    }
    if task.query.is_empty() || previous == Some(&task.query) {
        task.query = source_query(&path, directory).into();
    }
    task.source_directory = Some(directory);
    task.source = Some(path);
    task.reset_source_mode();
    task.message.clear();
    task.preview_plan = None;
    task.plan_check = None;
}

fn source_query(path: &Path, directory: bool) -> &str {
    if directory {
        return path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
    }
    let stem = path
        .file_stem()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if storage::EntryKind::from_name(path) == Some(storage::EntryKind::Nup) {
        wdeck_metadata::nup_title_stem(stem)
    } else {
        stem
    }
}

fn source_title(path: &Path, directory: bool) -> &str {
    let name = source_query(path, directory);
    if name.is_empty() && !directory {
        path.file_stem()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
    } else {
        name
    }
}

fn runner_for(kind: storage::EntryKind) -> Runner {
    match kind {
        storage::EntryKind::WindowsExe => Runner::Proton,
        storage::EntryKind::NativeExecutable => Runner::Native,
        storage::EntryKind::JavaJar => Runner::Java,
        storage::EntryKind::Nup => Runner::Emulated(wdeck_protocol::PlatformId::Switch2),
    }
}

fn stored_task(db: &Connection, key: &str) -> Result<Task> {
    let data: String = db.query_row(
        "SELECT data FROM workflow_tasks WHERE task_key=?",
        [key],
        |row| row.get(0),
    )?;
    Ok(serde_json::from_str(&data)?)
}

fn save(db: &Connection, key: &str, task: &Task) -> Result<()> {
    // Only a committed selection may accompany a resumable file operation.
    // Never replace that selection with transient edits or tmpfs artwork.
    if task.existing.is_some() {
        return Ok(());
    }
    let mut copy;
    let task = if task.submitted() {
        if task.approved_selection() {
            serde_json::to_string(task)?
        } else {
            // Keep the last committed metadata while selecting a new entry or
            // changing a folder. A restart must return to manual review.
            let mut prior = stored_task(db, key)?;
            prior.require_review(Issue::Review);
            prior.step = match task.step {
                Step::Cancelling => Step::Cancelling,
                Step::Entry | Step::Metadata | Step::Artwork => Step::Entry,
                _ => Step::Confirm,
            };
            prior.revision = task.revision;
            serde_json::to_string(&prior)?
        }
    } else if task.relocation.is_none()
        && !matches!(
            task.step,
            Step::Publishing | Step::Done | Step::Trashing | Step::TrashConfirm | Step::Review
        )
    {
        copy = serde_json::to_value(task)?;
        copy["details"] = serde_json::json!({});
        copy["native_id"] = serde_json::Value::Null;
        if task.step == Step::Preparing && task.mode == Some(ImportMode::ExtractRar) {
            // A fresh extraction after restart has no proof for this selection.
            copy["entry"] = serde_json::Value::Null;
            copy["runner"] = serde_json::to_value(Runner::default())?;
        }
        copy["art"] = serde_json::to_value(wdeck_protocol::Artwork::default())?;
        copy["maker"] = "".into();
        copy["destination_name"] = "".into();
        copy["category"] = editor::default_category().into();
        if let Some(path) = &task.source {
            copy["name"] = source_title(path, task.source_directory == Some(true)).into();
        }
        if matches!(
            task.step,
            Step::Metadata | Step::Artwork | Step::Confirm | Step::MoveConfirm
        ) {
            copy["step"] = "Metadata".into();
        }
        serde_json::to_string(&copy)?
    } else {
        serde_json::to_string(task)?
    };
    db.execute(
        "INSERT INTO workflow_tasks VALUES(?1,?2) ON CONFLICT(task_key) DO UPDATE SET data=excluded.data",
        params![key, task],
    )?;
    Ok(())
}

#[cfg(test)]
mod protection_tests {
    #[test]
    fn unknown_source_ownership_revokes_confirmation_without_blocking_cancel() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let db = Connection::open_in_memory()?;
        let mut workflow = Workflow::open(
            &db,
            temporary.path().join("games"),
            temporary.path().join("art"),
        )?;
        let key = shown_task(workflow.add(&db)?);
        assert!(workflow.source_protection_allows(&key, "confirm"));
        let epoch = workflow.protection_epoch;
        workflow.set_source_protection_complete(false);
        assert!(workflow.protection_epoch > epoch);
        assert!(!workflow.source_protection_allows(&key, "confirm"));
        assert!(!workflow.source_protection_allows(&key, "confirm-move"));
        assert!(!workflow.source_protection_allows(&key, "operation-restore"));
        assert!(workflow.source_protection_allows(&key, "close"));
        assert!(workflow.source_protection_allows(&key, "operation-check"));
        workflow.set_source_protection_complete(true);
        assert!(workflow.source_protection_allows(&key, "confirm"));
        Ok(())
    }

    mod rar_preview;
    mod staging;
    use super::*;
    use std::{fs, time::Duration};

    #[test]
    fn selecting_the_same_path_as_another_kind_clears_entry_and_runner() {
        let path = PathBuf::from("/source/game.exe");
        let mut task = Task::new("/library".into());
        task.name = "手填的游戏".into();
        let mut picked = PickedPath {
            entry_hint: None,
            path,
            directory: false,
        };
        choose_source(&mut task, picked.clone());
        task.entry = Some("game.exe".into());
        task.runner = Runner::Java;
        choose_source(&mut task, picked.clone());
        assert_eq!(task.entry.as_deref(), Some(Path::new("game.exe")));
        assert_eq!(task.runner, Runner::Java);
        picked.directory = true;
        choose_source(&mut task, picked);
        assert!(task.entry.is_none());
        assert_eq!(task.runner, Runner::default());
        assert_eq!(task.name, "手填的游戏");
    }

    #[test]
    fn publication_progress_belongs_to_the_live_worker_only() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = Connection::open_in_memory()?;
        let mut wizard = Workflow::open(&db, temp.path().into(), temp.path().join("art"))?;
        let mut task = Task::new(temp.path().into());
        task.step = Step::Publishing;
        task.mode = Some(ImportMode::Copy);
        let key = task_key(task.id);
        wizard.tasks.insert(key.clone(), task);
        let token = Cancellation::default();
        wizard.active = Some(Active {
            key: key.clone(),
            cancel: token.clone(),
            epoch: wizard.protection_epoch,
            preferred: Default::default(),
            staging_pass: None,
        });
        let report = |wizard: &mut Workflow, token, bytes| {
            let progress = storage::Progress {
                total: None,
                phase: storage::WorkPhase::Verify,
                bytes,
                entries: 2,
                download: None,
            };
            wizard.handle(
                &db,
                WorkerEvent {
                    key: key.clone(),
                    completion: Completion::Progress(token, progress),
                },
                |_, _, _| Ok(()),
            )
        };
        report(&mut wizard, token.clone(), 4096)?;
        let page = wizard.page(&key).unwrap();
        assert!(page.progress.is_empty());
        let h = page.import.unwrap();
        assert_eq!(h.phase, "校验中");
        assert_eq!(h.done, Some(4096));
        report(&mut wizard, Cancellation::default(), 7)?;
        wizard.protection_epoch += 1;
        report(&mut wizard, token.clone(), 8)?;
        wizard.protection_epoch -= 1;
        token.cancel();
        report(&mut wizard, token, 9)?;
        assert_eq!(wizard.tasks[&key].progress.unwrap().bytes, 4096);
        Ok(())
    }

    fn pending_worker(wizard: &Workflow) -> anyhow::Result<WorkerEvent> {
        loop {
            let event = wizard.events().recv_timeout(Duration::from_secs(5))?;
            if matches!(&event.completion, Completion::Prepare(..)) {
                return Ok(event);
            }
        }
    }

    fn pending_job(
        db: &Connection,
        root: &Path,
        art: &Path,
        source: &Path,
        library: &Path,
    ) -> Result<String> {
        // Persist the exact state left if the actor stops after the transaction
        // commits and before the worker receives the job.
        drop(Workflow::open(db, root.into(), art.into())?);
        let mut task = Task::new(library.into());
        task.source = Some(source.into());
        task.source_directory = Some(source.is_dir());
        task.mode = Some(ImportMode::Copy);
        task.step = Step::Preparing;
        let plan = ImportPlan {
            source: source.into(),
            library_root: library.into(),
            destination: None,
            mode: ImportMode::Copy,
        };
        task.prepared = Some(std::sync::Arc::new(storage::create_idempotent(
            db, task.id, &plan,
        )?));
        let key = task_key(task.id);
        save(db, &key, &task)?;
        Ok(key)
    }

    #[test]
    fn old_pending_and_waiting_tasks_without_source_scope_require_reselection() -> Result<()> {
        for state in [JobState::Pending, JobState::Waiting] {
            let temp = tempfile::tempdir()?;
            let root = temp.path().join("library");
            let art = temp.path().join("art");
            let source = temp.path().join("game.exe");
            fs::create_dir(&root)?;
            fs::write(&source, b"chosen executable")?;
            let db = Connection::open_in_memory()?;
            let key = pending_job(&db, &root, &art, &source, &root)?;
            db.execute(
                "UPDATE workflow_tasks SET data = json_remove(data, '$.source_directory')",
                [],
            )?;
            db.execute(
                "UPDATE storage_jobs SET plan = json_remove(plan, '$.source_kind')",
                [],
            )?;
            let job = storage::list(&db)?.pop().unwrap();
            if state == JobState::Waiting {
                storage::record_failure(&db, job.id, job.generation, Issue::SourceUnavailable)?;
            }
            fs::remove_file(&source)?;
            fs::create_dir(&source)?;
            fs::write(source.join("nested.exe"), b"outside the chosen file")?;
            let mut wizard = Workflow::open(&db, root.clone(), art)?;
            assert!(!wizard.busy() && wizard.events().is_empty());
            let page = wizard.page(&key).unwrap();
            assert!(page.accepts(page.revision, "reopen-plan", ""));
            assert!(!page.accepts(page.revision, "retry", ""));
            wizard.retry(&db, &key, None)?;
            let stored = storage::load(&db, job.id)?.unwrap();
            assert_eq!(stored.state, state);
            assert_eq!(stored.generation, job.generation);
            assert!(stored.prepared.is_none() && stored.source_kind.is_none());
            assert!(!wizard.busy() && wizard.events().is_empty());
            assert_eq!(fs::read_dir(root)?.count(), 0);
        }
        Ok(())
    }

    #[test]
    fn old_ready_task_binds_source_scope_from_prepared_evidence() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("library");
        let art = temp.path().join("art");
        let source = temp.path().join("game.exe");
        fs::create_dir(&root)?;
        fs::write(&source, b"chosen executable")?;
        let db = Connection::open_in_memory()?;
        let key = pending_job(&db, &root, &art, &source, &root)?;
        db.execute(
            "UPDATE workflow_tasks SET data = json_remove(data, '$.source_directory')",
            [],
        )?;
        let job = storage::list(&db)?.pop().unwrap();
        assert!(job.source_kind.is_none());
        let prepared = storage::prepare(
            &job,
            &storage::WorkOptions::default(),
            &Cancellation::default(),
        )?;
        storage::record_prepared(&db, job.id, &prepared)?;
        let wizard = Workflow::open(&db, root, art)?;
        assert_eq!(
            storage::load(&db, job.id)?.unwrap().source_kind,
            Some(storage::SourceKind::File)
        );
        assert_eq!(wizard.tasks[&key].step, Step::Metadata);
        assert!(!wizard.busy() && wizard.events().is_empty());
        Ok(())
    }

    #[test]
    fn first_recovered_pending_job_cannot_stage_under_a_protected_install() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("library");
        let installed = root.join("installed");
        let library = installed.join("save");
        let source = temp.path().join("source");
        let art = temp.path().join("art");
        fs::create_dir_all(&library)?;
        fs::create_dir(&source)?;
        fs::write(source.join("game.exe"), b"source")?;
        fs::write(library.join("existing"), b"retained")?;
        let db = Connection::open_in_memory()?;
        let key = pending_job(&db, &root, &art, &source, &library)?;
        let mut wizard = Workflow::open_protected(&db, root, art, vec![installed])?;
        let event = pending_worker(&wizard)?;
        wizard.handle(&db, event, |_, _, _| {
            panic!("prepared work must not publish")
        })?;
        assert_eq!(wizard.tasks[&key].issue, Some(Issue::Conflict));
        assert!(!library.join(".wdeck-staging").exists());
        assert_eq!(fs::read(library.join("existing"))?, b"retained");
        Ok(())
    }

    #[test]
    fn changed_protection_rechecks_a_prepared_completion_before_accepting_it() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("library");
        let source = temp.path().join("source");
        let art = temp.path().join("art");
        fs::create_dir(&root)?;
        fs::create_dir(&source)?;
        fs::write(source.join("game.exe"), b"source")?;
        let db = Connection::open_in_memory()?;
        let key = pending_job(&db, &root, &art, &source, &root)?;
        let mut wizard = Workflow::open(&db, root.clone(), art)?;
        let event = pending_worker(&wizard)?;
        assert!(matches!(event.completion, Completion::Prepare(_, _, Ok(_))));
        wizard.set_protected_roots(vec![root])?;
        wizard.handle(&db, event, |_, _, _| {
            panic!("prepared work must not publish")
        })?;
        assert!(wizard.busy());
        let rechecked = pending_worker(&wizard)?;
        wizard.handle(&db, rechecked, |_, _, _| {
            panic!("prepared work must not publish")
        })?;
        assert_eq!(wizard.tasks[&key].issue, Some(Issue::Conflict));
        Ok(())
    }

    #[test]
    fn protected_published_path_is_left_intact_for_review_on_recovery() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("library");
        let source = temp.path().join("source");
        let art = temp.path().join("art");
        fs::create_dir(&root)?;
        fs::create_dir(&source)?;
        fs::write(source.join("game.exe"), b"game data")?;
        let db = Connection::open_in_memory()?;
        let key = pending_job(&db, &root, &art, &source, &root)?;
        let mut task = serde_json::from_str::<Task>(&db.query_row(
            "SELECT data FROM workflow_tasks WHERE task_key=?1",
            [&key],
            |row| row.get::<_, String>(0),
        )?)?;
        let job = storage::load(&db, task.id)?.unwrap();
        let prepared = storage::prepare(
            &job,
            &storage::WorkOptions::default(),
            &Cancellation::default(),
        )?;
        storage::record_prepared(&db, job.id, &prepared)?;
        storage::set_destination(&db, job.id, Path::new("OTHER/staged-game"))?;
        let destination = root.join("OTHER/staged-game");
        assert!(storage::publish(&db, job.id, |_, _| Err(anyhow!(
            "simulate loss before registration"
        )))
        .is_err());
        assert!(destination.join("game.exe").is_file());
        task.step = Step::Publishing;
        task.prepared = storage::load(&db, job.id)?.map(Arc::new);
        save(&db, &key, &task)?;

        let mut wizard = Workflow::open_protected(&db, root, art, vec![destination.clone()])?;
        let event = wizard.events().recv_timeout(Duration::from_secs(5))?;
        wizard.handle(&db, event, |_, _, _| {
            panic!("a protected target must not be registered")
        })?;
        assert_eq!(storage::load(&db, job.id)?.unwrap().state, JobState::Review);
        assert_eq!(fs::read(destination.join("game.exe"))?, b"game data");
        Ok(())
    }
}

#[cfg(test)]
mod managed_move_scope_tests {
    use super::*;
    use anyhow::Context;

    #[test]
    fn a_migrated_managed_library_enables_its_same_volume_confirmation() -> Result<()> {
        let data = tempfile::tempdir()?;
        let default = data.path().join("Games");
        let other = data.path().join("external-library");
        let game = other.join("VN/original");
        let art = data.path().join("art");
        std::fs::create_dir(&default)?;
        std::fs::create_dir_all(&game)?;
        std::fs::create_dir(&art)?;
        std::fs::write(game.join("launch"), b"fixture")?;
        let db = Connection::open_in_memory()?;
        let mut workflow = Workflow::open_with_roots(
            &db,
            default.clone(),
            art,
            vec![game.clone()],
            storage::MoveRoots::new(vec![default])?,
        )?;
        let install = Installation {
            native_id: None,
            id: Uuid::new_v4(),
            name: "Managed".into(),
            developer: String::new(),
            root: game.clone(),
            entry: "launch".into(),
            runner: Runner::Native,
            origin: Some(storage::RootIdentity::capture(&game)?),
            position_version: 1,
            category: "VN".into(),
            details: Default::default(),
            managed: Some(ManagedRoot {
                root: other.clone(),
                origin: storage::RootIdentity::capture(&other)?,
            }),
            art: Default::default(),
            vndb_work: None,
            vndb_release: None,
        };
        let mut edit = Task::edit(install, other.clone());
        edit.step = Step::MoveConfirm;
        edit.destination_name = "renamed".into();
        let edit_key = task_key(edit.id);
        workflow.tasks.insert(edit_key.clone(), edit);
        let page = workflow
            .page(&edit_key)
            .context("missing confirmed editor page")?;
        assert!(page.accepts(page.revision, "confirm-move", ""));

        let mut unrelated = Task::new(other);
        unrelated.source = Some(game);
        unrelated.step = Step::MoveConfirm;
        unrelated.destination_name = "unrelated".into();
        let unrelated_key = task_key(unrelated.id);
        workflow.tasks.insert(unrelated_key.clone(), unrelated);
        let page = workflow
            .page(&unrelated_key)
            .context("missing ordinary move page")?;
        assert!(!page.accepts(page.revision, "confirm-move", ""));
        Ok(())
    }
}
