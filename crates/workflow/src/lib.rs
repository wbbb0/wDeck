//! Actor-owned import wizard and worker dispatch. Only the caller's actor
//! accesses SQLite; file and metadata work report results over the event channel.

mod local_worker;
mod maintenance;
mod model;
mod pages;
mod worker;

#[doc(hidden)]
pub use local_worker::metadata_worker_main;
pub use local_worker::LocalBackend;
pub use model::{task_key, Installation, DRAFT_TASK};
pub use worker::WorkerEvent;

use anyhow::{anyhow, ensure, Result};
use crossbeam_channel::{unbounded, Receiver, Sender};
use model::{Slot, Step, Task};
use rusqlite::{params, Connection, Transaction};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use uuid::Uuid;
use wdeck_metadata::{ApprovedQuery, Visibility};
use wdeck_protocol::{Card, Page, Pick, PickedPath, Runner, Toast};
use wdeck_storage::{
    self as storage, Cancellation, ImportMode, ImportPlan, Issue, Job, JobState, RarBackend,
    SessionPassword,
};
use worker::{Action, Completion, Metadata, PeSource, Work};

#[derive(Clone, Debug)]
pub enum Outcome {
    Inform(&'static str),
    Show(String),
    Dismiss(String),
    Notify(Toast),
    OpenPicker(Pick, PathBuf),
    Published(Box<Installation>),
}

pub struct Workflow {
    root: PathBuf,
    art_dir: PathBuf,
    tasks: BTreeMap<String, Task>,
    send: Sender<WorkerEvent>,
    receive: Receiver<WorkerEvent>,
    pending: VecDeque<(String, Work)>,
    active: Option<(String, Cancellation, u64)>,
    metadata_workers: BTreeSet<u64>,
    parked: BTreeSet<String>,
    pickers: HashMap<String, Pick>,
    passwords: VecDeque<(PathBuf, Arc<SessionPassword>)>,
    rar: Option<RarBackend>,
    local_backend: Option<LocalBackend>,
    token: u64,
    protected_roots: Vec<PathBuf>,
    move_roots: storage::MoveRoots,
    protection_epoch: u64,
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
        mut roots: Vec<PathBuf>,
    ) -> Result<Self> {
        ensure!(
            root.is_absolute() && art_dir.is_absolute(),
            "library and artwork roots must be absolute"
        );
        normalize_protected(&mut roots)?;
        storage::install_schema(db)?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS workflow_tasks(
            task_key TEXT PRIMARY KEY NOT NULL, data TEXT NOT NULL
        );",
        )?;
        let mut statement = db.prepare("SELECT task_key, data FROM workflow_tasks")?;
        let mut tasks = BTreeMap::new();
        for row in statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })? {
            let (key, data) = row?;
            let mut task: Task = serde_json::from_str(&data)?;
            if key == DRAFT_TASK && task.mode == ImportMode::Move {
                task.mode = ImportMode::Reference;
                task.message = "重启后请重新选择文件处理方式。".into();
            }
            if key == DRAFT_TASK && task.source.is_none() && !task.root_custom {
                task.root = root.clone();
            }
            task.bump();
            tasks.insert(key, task);
        }
        drop(statement);
        let (send, receive) = unbounded();
        let mut result = Self {
            root,
            art_dir,
            tasks,
            send,
            receive,
            pending: VecDeque::new(),
            active: None,
            metadata_workers: BTreeSet::new(),
            parked: BTreeSet::new(),
            pickers: HashMap::new(),
            passwords: VecDeque::new(),
            rar: RarBackend::discover(),
            local_backend: LocalBackend::discover(),
            token: 0,
            protected_roots: roots,
            move_roots: storage::MoveRoots::default(),
            protection_epoch: 0,
        };
        let keys: Vec<_> = result
            .tasks
            .keys()
            .filter(|key| key.as_str() != DRAFT_TASK)
            .cloned()
            .collect();
        for key in keys {
            let id = result.tasks[&key].id;
            let Some(job) = storage::load(db, id)? else {
                continue;
            };
            result.restore_task(db, &key, job)?;
        }
        result.dispatch();
        Ok(result)
    }

    pub fn events(&self) -> &Receiver<WorkerEvent> {
        &self.receive
    }

    pub fn busy(&self) -> bool {
        self.active.is_some() || !self.pending.is_empty() || !self.metadata_workers.is_empty()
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

    /// Refresh protected installs, runtime prefixes and externally-managed
    /// roots. A writable library container is not an installed game root.
    pub fn set_protected_roots(&mut self, mut roots: Vec<PathBuf>) -> Result<()> {
        normalize_protected(&mut roots)?;
        if self.protected_roots != roots {
            self.protection_epoch = self.protection_epoch.saturating_add(1);
            self.protected_roots = roots;
            if let Some((_, cancel, _)) = &self.active {
                cancel.cancel();
            }
        }
        Ok(())
    }

    /// Opt in only to trusted Downloads and Games roots of the current user.
    pub fn set_move_roots(&mut self, roots: Vec<PathBuf>) -> Result<()> {
        let roots = storage::MoveRoots::new(roots)?;
        if self.move_roots != roots {
            self.move_roots = roots;
            self.protection_epoch = self.protection_epoch.saturating_add(1);
            if let Some((_, cancel, _)) = &self.active {
                cancel.cancel();
            }
            for task in self.tasks.values_mut() {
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
    }

    /// Set the default library for future imports without moving a selected
    /// source, explicit destination or submitted job.
    pub fn set_root(&mut self, root: PathBuf) -> Result<()> {
        ensure!(
            root.is_absolute() && root.file_name().is_some(),
            "library root must be an absolute directory path"
        );
        if let Some(draft) = self.tasks.get_mut(DRAFT_TASK) {
            if draft.source.is_none() && !draft.root_custom {
                draft.root = root.clone();
                draft.bump();
            }
        }
        self.root = root;
        Ok(())
    }

    pub fn cards(&self) -> Vec<Card> {
        self.tasks
            .iter()
            .filter(|(key, task)| !task.hidden && !self.parked.contains(key.as_str()))
            .map(|(key, task)| Card {
                id: key.clone(),
                terminate_run: None,
                title: if key == DRAFT_TASK && task.existing.is_none() {
                    "添加游戏".into()
                } else {
                    task.title()
                },
                subtitle: pages::status(task).into(),
                art: task.art.icon.clone(),
                close_label: if matches!(task.step, Step::Done | Step::Review) {
                    "关闭".into()
                } else if task.existing.is_some() {
                    "取消编辑".into()
                } else if task.relocation.is_some() {
                    "取消移动".into()
                } else if matches!(task.step, Step::TrashConfirm | Step::Trashing) {
                    "关闭".into()
                } else {
                    "取消导入".into()
                },
                foreground: false,
                attention: task.issue.is_some()
                    || matches!(
                        task.step,
                        Step::Confirm | Step::ReplaceConfirm | Step::TrashConfirm
                    ),
            })
            .collect()
    }

    pub fn page(&self, task_key: &str) -> Option<Page> {
        self.tasks
            .get(task_key)
            .map(|task| pages::page(task_key, task, &self.move_roots))
    }

    pub fn add(&mut self, db: &Connection) -> Result<Vec<Outcome>> {
        if self
            .tasks
            .get(DRAFT_TASK)
            .is_some_and(|task| task.existing.is_some())
        {
            return Ok(vec![
                self.notice(DRAFT_TASK, "请先完成或取消当前资料编辑，再添加游戏")
            ]);
        }
        if !self.tasks.contains_key(DRAFT_TASK) {
            let task = Task::new(self.root.clone());
            save(db, DRAFT_TASK, &task)?;
            self.tasks.insert(DRAFT_TASK.into(), task);
        }
        Ok(vec![Outcome::Show(DRAFT_TASK.into())])
    }

    pub fn add_from(&mut self, db: &Connection, source: PickedPath) -> Result<Vec<Outcome>> {
        ensure!(source.path.is_absolute(), "expected a local source path");
        if let Some(task) = self.tasks.get_mut(DRAFT_TASK) {
            if task.existing.is_some()
                || task
                    .source
                    .as_ref()
                    .is_some_and(|current| *current != source.path)
            {
                return Ok(vec![
                    self.notice(DRAFT_TASK, "请先完成或取消当前草稿，再从此处添加游戏")
                ]);
            }
            if task.source.is_none() {
                choose_source(task, source);
                self.changed(db, DRAFT_TASK)?;
            }
        } else {
            let mut task = Task::new(self.root.clone());
            choose_source(&mut task, source);
            save(db, DRAFT_TASK, &task)?;
            self.tasks.insert(DRAFT_TASK.into(), task);
        }
        Ok(vec![Outcome::Show(DRAFT_TASK.into())])
    }

    pub fn edit(&mut self, db: &Connection, existing: Installation) -> Result<Vec<Outcome>> {
        if self.relocating(&existing.id) {
            return Ok(vec![Outcome::Inform("请先完成或取消移动")]);
        }
        if let Some(key) = self.editing_key(&existing.id) {
            return Ok(vec![Outcome::Show(key.into())]);
        }
        if self.tasks.contains_key(DRAFT_TASK) {
            return Ok(vec![
                self.notice(DRAFT_TASK, "请先完成或取消当前草稿，再编辑此游戏")
            ]);
        }
        let task = Task::edit(existing, self.root.clone());
        save(db, DRAFT_TASK, &task)?;
        self.tasks.insert(DRAFT_TASK.into(), task);
        Ok(vec![Outcome::Show(DRAFT_TASK.into())])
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
        F: FnOnce(&Transaction<'_>, &Installation) -> Result<()>,
    {
        if !self
            .page(key)
            .is_some_and(|page| page.accepts(revision, field, &value))
        {
            return Ok(Vec::new());
        }
        if field == "password" {
            return self.password(db, key, revision, value);
        }
        match field {
            "pick-source" => self.picker(key, Pick::Source),
            "pick-root" => self.picker(key, Pick::Root),
            "local-cover" => self.picker(key, Pick::Cover),
            "local-hero" => self.picker(key, Pick::Hero),
            "local-icon" => self.picker(key, Pick::Icon),
            "start" => self.start(db, key),
            "retry" => self.retry(db, key, None),
            "entry-next" => self.transition(db, key, Step::Metadata),
            "metadata-next" => self.transition(db, key, Step::Artwork),
            "art-next" => self.transition(db, key, Step::Confirm),
            "back" => self.back(db, key),
            "close" => self.cancel(db, key),
            "replace" => self.replace(db, key),
            "recheck-move" => {
                let job = storage::recheck_move(db, self.tasks[key].id)?;
                let task = self.task(key)?;
                task.prepared = Some(job.clone());
                task.issue = None;
                self.transition(db, key, Step::Publishing)?;
                self.queue(key, Work::Recover(job));
                Ok(vec![])
            }
            "abandon-move" => {
                if storage::abandon_unmoved(db, self.tasks[key].id).is_err() {
                    return Ok(vec![Outcome::Inform("无法核实原目录仍在，请检查新旧路径")]);
                }
                self.erase(db, key)?;
                Ok(vec![Outcome::Dismiss(key.into())])
            }
            "review-trash" => self.transition(db, key, Step::TrashConfirm),
            "trash" => self.trash(db, key),
            "confirm" if self.tasks[key].mode == ImportMode::Move => {
                self.transition(db, key, Step::MoveConfirm)
            }
            "confirm" | "confirm-move" => self.confirm(db, key, register),
            "lookup" => self.lookup(db, key),
            "releases" => self.request_releases(key, false),
            "more-releases" => self.request_releases(key, true),
            "reveal-use" => self.reveal(key),
            "reveal-cancel" => {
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
        self.pickers.remove(key);
        match purpose {
            Pick::Source => {
                let task = self.task(key)?;
                choose_source(task, selection);
                self.changed(db, key)
            }
            Pick::Root => {
                let task = self.task(key)?;
                task.root = selection.path;
                task.root_custom = true;
                self.changed(db, key)
            }
            Pick::Cover | Pick::Hero | Pick::Icon => {
                let slot = match purpose {
                    Pick::Cover => Slot::Cover,
                    Pick::Hero => Slot::Hero,
                    _ => Slot::Icon,
                };
                self.metadata(
                    key,
                    Action::Local(slot, selection.path, self.art_dir.clone()),
                )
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
            if let Some(source) = self.tasks[key].source.clone() {
                self.passwords.push_front((source, password.clone()));
                self.passwords.truncate(4);
            }
        }
        self.retry(db, key, Some(password))
    }

    pub fn back(&mut self, db: &Connection, key: &str) -> Result<Vec<Outcome>> {
        let Some(task) = self.tasks.get(key) else {
            return Ok(Vec::new());
        };
        match task.step {
            Step::Entry
            | Step::Source
            | Step::Trashing
            | Step::Preparing
            | Step::Publishing
            | Step::Cancelling
            | Step::Review
            | Step::Done => Ok(vec![Outcome::Dismiss(key.into())]),
            Step::Metadata if task.existing.is_some() => Ok(vec![Outcome::Dismiss(key.into())]),
            Step::Metadata => self.transition(db, key, Step::Entry),
            Step::Artwork if task.reveal.is_some() => {
                self.task(key)?.reveal = None;
                self.changed(db, key)
            }
            Step::Artwork => self.transition(db, key, Step::Metadata),
            Step::Confirm if task.relocation.is_some() => Ok(vec![Outcome::Dismiss(key.into())]),
            Step::Confirm => self.transition(db, key, Step::Artwork),
            Step::TrashConfirm => self.transition(db, key, Step::Done),
            Step::ReplaceConfirm => {
                self.task(key)?.replacement = None;
                self.transition(db, key, Step::Confirm)
            }
            Step::MoveConfirm => self.transition(db, key, Step::Confirm),
        }
    }

    pub fn cancel(&mut self, db: &Connection, key: &str) -> Result<Vec<Outcome>> {
        let Some(task) = self.tasks.get(key) else {
            return Ok(Vec::new());
        };
        if task.step == Step::Review {
            if task.mode != ImportMode::Move {
                self.parked.insert(key.into());
            }
            return Ok(vec![Outcome::Dismiss(key.into())]);
        }
        if task.step == Step::Trashing {
            return Ok(vec![Outcome::Dismiss(key.into())]);
        }
        if matches!(task.step, Step::Done | Step::TrashConfirm) {
            if task.issue.is_some()
                || self.active.as_ref().is_some_and(|(id, _, _)| id == key)
                || self.pending.iter().any(|(id, _)| id == key)
            {
                self.parked.insert(key.into());
            } else {
                self.erase(db, key)?;
            }
            return Ok(vec![Outcome::Dismiss(key.into())]);
        }
        if key == DRAFT_TASK || task.existing.is_some() {
            self.erase(db, key)?;
            return Ok(vec![Outcome::Dismiss(key.into())]);
        }
        let id = task.id;
        if task
            .prepared
            .as_ref()
            .is_some_and(|job| job.state == JobState::Publishing)
        {
            return Ok(vec![Outcome::Dismiss(key.into())]);
        }
        let job = storage::request_cancel(db, id)?;
        self.pending.retain(|(other, _)| other != key);
        let wait_for_worker = self.active.as_ref().is_some_and(|(active_id, cancel, _)| {
            if active_id == key {
                cancel.cancel();
                true
            } else {
                false
            }
        });
        let task = self.task(key)?;
        task.step = Step::Cancelling;
        task.hidden = true;
        task.prepared = Some(job.clone());
        task.pending_meta = None;
        save(db, key, task)?;
        if !wait_for_worker {
            self.queue(key, Work::Cleanup(job));
        }
        Ok(vec![Outcome::Dismiss(key.into())])
    }

    pub fn handle<F>(
        &mut self,
        db: &Connection,
        event: WorkerEvent,
        register: F,
    ) -> Result<Vec<Outcome>>
    where
        F: FnOnce(&Transaction<'_>, &Installation) -> Result<()>,
    {
        let WorkerEvent { key, completion } = event;
        if let Completion::Progress(progress) = completion {
            if let Some(task) = self.tasks.get_mut(&key) {
                if task.step == Step::Preparing {
                    task.progress = Some(progress);
                }
            }
            return Ok(Vec::new());
        }
        if let Completion::Metadata(token, output) = completion {
            self.metadata_workers.remove(&token);
            return self.handle_metadata(db, &key, token, output);
        }
        let epoch = if self.active.as_ref().is_some_and(|(id, _, _)| id == &key) {
            self.active.take().map(|(_, _, epoch)| epoch)
        } else {
            None
        };
        if epoch.is_some_and(|epoch| epoch != self.protection_epoch) {
            if self.tasks.get(&key).is_some_and(|task| {
                task.step == Step::Publishing
                    && match &completion {
                        Completion::Replacement(_) => true,
                        Completion::Verify(_) => {
                            task.mode == ImportMode::Move || task.replacement.is_some()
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
                    (Completion::Verify(_), Step::Publishing) => {
                        task.prepared.clone().map(Work::Verify)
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
                    self.task(&key)?.progress = None;
                }
                self.queue(&key, work);
                return Ok(Vec::new());
            }
        }
        let result = self.handle_storage(db, &key, completion, register);
        self.dispatch();
        result
    }

    fn task(&mut self, key: &str) -> Result<&mut Task> {
        self.tasks
            .get_mut(key)
            .ok_or_else(|| anyhow!("unknown import task"))
    }

    fn changed(&mut self, db: &Connection, key: &str) -> Result<Vec<Outcome>> {
        let task = self.task(key)?;
        task.bump();
        save(db, key, task)?;
        Ok(Vec::new())
    }

    fn erase(&mut self, db: &Connection, key: &str) -> Result<()> {
        db.execute("DELETE FROM workflow_tasks WHERE task_key = ?1", [key])?;
        self.tasks.remove(key);
        self.pickers.remove(key);
        self.parked.remove(key);
        Ok(())
    }

    fn picker(&mut self, key: &str, purpose: Pick) -> Result<Vec<Outcome>> {
        let task = &self.tasks[key];
        let path = match purpose {
            Pick::Root => task.root.clone(),
            _ => task
                .source
                .as_ref()
                .and_then(|source| source.parent())
                .unwrap_or(&task.root)
                .into(),
        };
        self.pickers.insert(key.into(), purpose);
        Ok(vec![Outcome::OpenPicker(purpose, path)])
    }

    fn transition(&mut self, db: &Connection, key: &str, step: Step) -> Result<Vec<Outcome>> {
        let task = self.task(key)?;
        task.step = step;
        if task.pending_meta.is_none() {
            task.message.clear();
        }
        self.changed(db, key)
    }

    fn start(&mut self, db: &Connection, key: &str) -> Result<Vec<Outcome>> {
        ensure!(key == DRAFT_TASK, "only the draft can start an import");
        let mut task = self
            .tasks
            .get(key)
            .cloned()
            .ok_or_else(|| anyhow!("draft missing"))?;
        let key = task_key(task.id);
        let transaction = db.unchecked_transaction()?;
        if task.existing.is_some() {
            task.step = Step::Metadata;
        } else {
            let source = task
                .source
                .clone()
                .ok_or_else(|| anyhow!("select a source"))?;
            let plan = ImportPlan {
                source,
                library_root: (task.mode != ImportMode::Reference).then(|| task.root.clone()),
                destination: None,
                mode: task.mode,
            };
            self.check_reservation(&key, &plan)?;
            task.prepared = Some(if plan.mode == ImportMode::Move {
                storage::create_move_idempotent(&transaction, task.id, &plan, &self.move_roots)?
            } else {
                storage::create_idempotent(&transaction, task.id, &plan)?
            });
            task.step = Step::Preparing;
        }
        task.bump();
        save(&transaction, &key, &task)?;
        transaction.execute(
            "DELETE FROM workflow_tasks WHERE task_key = ?1",
            [DRAFT_TASK],
        )?;
        transaction.commit()?;
        self.tasks.remove(DRAFT_TASK);
        self.pickers.remove(DRAFT_TASK);
        let job = task.prepared.clone();
        self.tasks.insert(key.clone(), task);
        if let Some(job) = job {
            let passwords = self.passwords_for(&job);
            self.queue(&key, Work::Prepare(job, passwords));
        }
        Ok(vec![Outcome::Show(key)])
    }

    fn retry(
        &mut self,
        db: &Connection,
        key: &str,
        password: Option<Arc<SessionPassword>>,
    ) -> Result<Vec<Outcome>> {
        let id = self.tasks[key].id;
        let job = storage::begin_attempt(db, id)?;
        let passwords = password.map_or_else(|| self.passwords_for(&job), |value| vec![value]);
        let task = self.task(key)?;
        task.step = Step::Preparing;
        task.prepared = Some(job.clone());
        task.issue = None;
        task.progress = None;
        task.message.clear();
        self.changed(db, key)?;
        self.queue(key, Work::Prepare(job, passwords));
        Ok(Vec::new())
    }

    fn confirm<F>(&mut self, db: &Connection, key: &str, register: F) -> Result<Vec<Outcome>>
    where
        F: FnOnce(&Transaction<'_>, &Installation) -> Result<()>,
    {
        let task = &self.tasks[key];
        ensure!(!task.name.trim().is_empty(), "enter the game title");
        if task.mode == ImportMode::Move {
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
            register(&tx, &installation)?;
            save(&tx, key, &done)?;
            tx.commit()?;
            self.tasks.insert(key.into(), done);
            return Ok(vec![Outcome::Published(Box::new(installation))]);
        }
        let job = task
            .prepared
            .as_ref()
            .ok_or_else(|| anyhow!("files are not ready"))?;
        ensure!(job.plan.mode == task.mode, "file handling mode changed");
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
        let job = if job.plan.mode != ImportMode::Reference {
            let destination = pages::destination(task)?;
            let mut plan = job.plan.clone();
            plan.destination = Some(destination.clone());
            self.check_reservation(key, &plan)?;
            storage::set_destination(db, task.id, &destination)?
        } else {
            job.clone()
        };
        self.task(key)?.prepared = Some(job.clone());
        self.transition(db, key, Step::Publishing)?;
        self.queue(key, Work::Verify(job));
        Ok(Vec::new())
    }

    fn restore_task(&mut self, db: &Connection, key: &str, job: Job) -> Result<()> {
        let task = self.task(key)?;
        task.prepared = Some(job.clone());
        task.issue = job.issue;
        match job.state {
            JobState::Pending if job.plan.mode == ImportMode::Move => {
                task.step = Step::Preparing;
                task.issue = Some(Issue::Review);
            }
            JobState::Pending => {
                task.step = Step::Preparing;
                self.pending
                    .push_back((key.into(), Work::Prepare(job, Vec::new())));
            }
            JobState::Waiting => task.step = Step::Preparing,
            JobState::Ready
                if matches!(
                    task.step,
                    Step::Preparing | Step::MoveConfirm | Step::Publishing
                ) =>
            {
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
                self.pending.push_back((key.into(), Work::Cleanup(job)));
            }
            JobState::Published => {
                task.step = Step::Done;
                self.pending.push_back((key.into(), Work::Cleanup(job)));
            }
            JobState::Cancelled => {
                self.erase(db, key)?;
            }
            JobState::Review => task.step = Step::Review,
            JobState::Ready => {}
        }
        Ok(())
    }

    fn queue(&mut self, key: &str, work: Work) {
        self.pending.push_back((key.into(), work));
        self.dispatch();
    }

    fn passwords_for(&self, job: &Job) -> Vec<Arc<SessionPassword>> {
        self.passwords
            .iter()
            .filter(|(source, _)| *source == job.plan.source)
            .map(|(_, password)| password.clone())
            .collect()
    }

    fn dispatch(&mut self) {
        if self.active.is_some() {
            return;
        }
        let Some((key, work)) = self.pending.pop_front() else {
            return;
        };
        let cancel = Cancellation::default();
        let protected = self.protected_for(&key);
        self.active = Some((key.clone(), cancel.clone(), self.protection_epoch));
        worker::dispatch(
            self.send.clone(),
            key,
            work,
            self.rar.clone(),
            cancel,
            protected,
            self.move_roots.clone(),
        );
    }

    fn protected_for(&self, key: &str) -> Vec<PathBuf> {
        let owned = self
            .tasks
            .get(key)
            .and_then(|task| task.relocation.as_ref())
            .map(|game| game.root.as_path());
        self.protected_except(key, owned)
    }

    fn protected_except(&self, key: &str, owned: Option<&Path>) -> Vec<PathBuf> {
        let mut paths = self.protected_roots.clone();
        if let Some(source) = owned {
            // Only the relocation job is entitled to take its own registered directory.
            if let Some(index) = paths.iter().position(|p| p == source) {
                paths.swap_remove(index);
            }
        }
        paths.push(self.art_dir.clone());
        paths.push(self.root.join(".wdeck-staging"));
        for (other, task) in &self.tasks {
            paths.push(task.root.join(".wdeck-staging"));
            if other == key
                || other == DRAFT_TASK
                || task.existing.is_some()
                || matches!(task.step, Step::Done | Step::TrashConfirm)
            {
                continue;
            }
            if let Some(source) = &task.source {
                paths.push(source.clone());
                if task
                    .prepared
                    .as_ref()
                    .and_then(|job| job.prepared.as_ref())
                    .is_some_and(|prepared| !prepared.source_is_directory())
                    && task.mode == ImportMode::Reference
                {
                    if let Some(parent) = source.parent() {
                        paths.push(parent.into());
                    }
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
        let mut paths = vec![plan.source.clone()];
        if plan.mode == ImportMode::Reference
            && self
                .tasks
                .get(key)
                .and_then(|task| task.prepared.as_ref())
                .and_then(|job| job.prepared.as_ref())
                .is_some_and(|prepared| !prepared.source_is_directory())
        {
            paths.push(plan.source.parent().unwrap().into());
        }
        if let Some(path) = destination_for_plan(plan) {
            paths.push(path);
        }
        let occupied = plan
            .library_root
            .as_ref()
            .is_some_and(|library| protected.iter().any(|other| library.starts_with(other)))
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
                        && other_key != DRAFT_TASK
                        && task.mode == ImportMode::ExtractRar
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
        let cache = self.art_dir.clone();
        let task = self.task(key)?;
        match field {
            "mode" => {
                task.mode = match value {
                    "0" => ImportMode::Reference,
                    "1" => ImportMode::Copy,
                    "2" => ImportMode::ExtractRar,
                    "3" => ImportMode::Move,
                    _ => return Ok(Vec::new()),
                }
            }
            "vn-folder" => task.vn_folder = value == "true",
            "remember" => task.remember_password = value == "true",
            "name" => task.name = value.into(),
            "maker" => task.maker = value.into(),
            "destination" => task.destination_name = value.into(),
            "query" => {
                task.query = value.into();
                task.works.clear();
                task.pending_meta = None;
            }
            "runner" => {
                task.runner = match value {
                    "0" => Runner::Proton,
                    "1" => Runner::Native,
                    "2" => Runner::Java,
                    _ => return Ok(Vec::new()),
                };
                task.pe = None;
                task.pending_meta = None;
            }
            "entry" => {
                let number: usize = value.parse()?;
                let job = task
                    .prepared
                    .as_ref()
                    .ok_or_else(|| anyhow!("files are not ready"))?;
                let entries = &job
                    .prepared
                    .as_ref()
                    .ok_or_else(|| anyhow!("files are not ready"))?
                    .entries;
                task.entry = number
                    .checked_sub(1)
                    .and_then(|index| entries.get(index))
                    .map(|entry| {
                        task.runner = runner_for(entry.kind);
                        entry.path.clone()
                    });
                task.pe = None;
                task.pending_meta = None;
            }
            "entry-path" => {
                let path = PathBuf::from(value);
                if !task
                    .prepared
                    .as_ref()
                    .and_then(|job| job.prepared.as_ref())
                    .is_some_and(|prepared| prepared.contains_file(&path))
                {
                    task.message = "该文件不在已确认的导入清单中".into();
                    return self.changed(db, key);
                }
                task.entry = Some(path);
                task.pe = None;
                task.pending_meta = None;
            }
            "clear-chosen-cover" | "clear-chosen-hero" | "clear-chosen-icon" => {
                let slot = match field {
                    "clear-chosen-hero" => Slot::Hero,
                    "clear-chosen-icon" => Slot::Icon,
                    _ => Slot::Cover,
                };
                task.art_mut(slot).clear();
                task.preview = None;
            }
            "inspect-pe" => {
                if let Some(source) = PeSource::for_task(task) {
                    task.pe = None;
                    action = Some(Action::Pe(source));
                }
            }
            "pe-name" => {
                if let Some(name) = task
                    .pe
                    .as_ref()
                    .and_then(|pe| pe.evidence.product_name.clone())
                {
                    task.name = name.clone();
                    task.query = name;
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
                task.issue = None;
                self.changed(db, key)?;
                self.queue(key, Work::Recover(job));
                return Ok(Vec::new());
            }
            "retry-cleanup" => {
                let job =
                    storage::load(db, task.id)?.ok_or_else(|| anyhow!("missing storage job"))?;
                task.issue = None;
                self.changed(db, key)?;
                self.queue(key, Work::Cleanup(job));
                return Ok(Vec::new());
            }
            _ => {
                if let Some(index) = index_of(field, "work-") {
                    if let Some(work) = task.works.get(index).cloned() {
                        task.name = work.title.clone();
                        task.release = work.selected_release.clone();
                        let makers = work.archive_developers(task.release.as_ref());
                        if makers.len() == 1 {
                            task.maker = makers[0].display_name().into();
                        }
                        task.work = Some(work);
                        task.releases.clear();
                        task.releases_more = false;
                        task.pending_meta = None;
                    }
                } else if let Some(index) = index_of(field, "release-") {
                    if let Some(release) = task.releases.get(index).cloned() {
                        if let Some(work) = &task.work {
                            if !release.contains_work(&work.id) {
                                return Ok(Vec::new());
                            }
                            let makers = work.archive_developers(Some(&release));
                            if makers.len() == 1 {
                                task.maker = makers[0].display_name().into();
                            }
                            task.release = Some(release);
                        }
                    }
                } else if let Some(index) = index_of(field, "maker-vndb-") {
                    if let Some(work) = &task.work {
                        if let Some(maker) =
                            work.archive_developers(task.release.as_ref()).get(index)
                        {
                            task.maker = maker.display_name().into();
                        }
                    }
                } else if let Some(index) = index_of(field, "pe-icon-") {
                    if let (Some(source), Some(pe), Some((group, frame))) = (
                        PeSource::for_task(task),
                        &task.pe,
                        task.icon_choices().get(index).copied(),
                    ) {
                        action = Some(Action::Icon(
                            source,
                            pe.stamp,
                            group.id.clone(),
                            group.language,
                            frame.id,
                            cache,
                        ));
                    }
                } else if let Some((slot, index)) = index_of(field, "art-cover-")
                    .map(|index| (Slot::Cover, index))
                    .or_else(|| index_of(field, "art-hero-").map(|index| (Slot::Hero, index)))
                {
                    if let Some(candidate) = task.image_list(slot).get(index).cloned() {
                        if candidate.visibility() == Visibility::Visible {
                            action = Some(Action::Vndb(slot, candidate, false, cache));
                        } else {
                            task.reveal = Some((slot, candidate));
                        }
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

    fn lookup(&mut self, db: &Connection, key: &str) -> Result<Vec<Outcome>> {
        let query = match ApprovedQuery::new(&self.tasks[key].query) {
            Ok(query) => query,
            Err(_) => {
                self.task(key)?.message = "请输入标题、VNDB ID 或作品链接".into();
                return self.changed(db, key);
            }
        };
        self.metadata(key, Action::Lookup(query))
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
        let cache = self.art_dir.clone();
        let Some((slot, candidate)) = self.task(key)?.reveal.take() else {
            return Ok(Vec::new());
        };
        self.metadata(key, Action::Vndb(slot, candidate, true, cache))
    }

    fn metadata(&mut self, key: &str, action: Action) -> Result<Vec<Outcome>> {
        if self.tasks[key].pending_meta.is_some() {
            return Ok(Vec::new());
        }
        self.token = self.token.saturating_add(1);
        let token = self.token;
        let task = self.task(key)?;
        task.pending_meta = Some(token);
        task.message = "正在读取资料".into();
        task.bump();
        self.metadata_workers.insert(token);
        worker::dispatch_metadata(
            self.send.clone(),
            key.into(),
            token,
            action,
            self.local_backend.clone(),
        );
        Ok(Vec::new())
    }

    fn handle_metadata(
        &mut self,
        db: &Connection,
        key: &str,
        token: u64,
        result: Result<Metadata>,
    ) -> Result<Vec<Outcome>> {
        let Some(task) = self.tasks.get_mut(key) else {
            return Ok(Vec::new());
        };
        if task.pending_meta != Some(token) {
            return Ok(Vec::new());
        }
        task.pending_meta = None;
        task.message.clear();
        match result {
            Ok(Metadata::Works(works)) => {
                task.works = works.into_iter().take(3).collect();
                if task.works.is_empty() {
                    task.message = "未匹配到作品，可手动填写".into();
                }
            }
            Ok(Metadata::Releases(page, releases)) => {
                if page == 1 {
                    task.releases.clear();
                }
                if let Some(work) = &task.work {
                    task.releases.extend(
                        releases
                            .releases
                            .into_iter()
                            .filter(|release| release.contains_work(&work.id)),
                    );
                }
                task.releases_more = releases.more && page < 20;
                task.releases_page = page;
            }
            Ok(Metadata::Artwork(slot, image)) => {
                *task.art_mut(slot) = image.thumbnail.to_string_lossy().into_owned();
                task.preview = Some(slot);
            }
            Ok(Metadata::Pe(evidence)) => task.pe = Some(evidence),
            Err(error) => {
                task.message =
                    if let Some(error) = error.downcast_ref::<wdeck_metadata::MetadataError>() {
                        use wdeck_metadata::MetadataError::*;
                        match error {
                            InvalidQuery | InvalidId | InvalidPage => "请检查 VNDB 编号或查询词",
                            NetworkUnavailable
                            | ProviderUnavailable
                            | AccessDenied
                            | ProviderResponseInvalid => "VNDB 暂不可用，可手动填写或稍后重试",
                            TimedOut => "读取资料超时，请重试",
                            RateLimited => "VNDB 请求过于频繁，请稍后重试",
                            ImageHidden => "显示前请先确认图片内容",
                            InvalidImageReference | InvalidImage => "无法读取图片格式或来源",
                            InvalidPe => "无法读取该程序的 Windows 资源",
                            IconUnavailable => "没有可用的 EXE 图标",
                            TooLarge => "文件超出处理上限",
                            LocalFileUnavailable if task.step == Step::Artwork => {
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
        self.changed(db, key)
    }

    fn handle_storage<F>(
        &mut self,
        db: &Connection,
        key: &str,
        completion: Completion,
        register: F,
    ) -> Result<Vec<Outcome>>
    where
        F: FnOnce(&Transaction<'_>, &Installation) -> Result<()>,
    {
        let Some(task) = self.tasks.get(key) else {
            return Ok(Vec::new());
        };
        let id = task.id;
        if task.step == Step::Cancelling && !matches!(completion, Completion::Cleanup(_, _)) {
            if let Some(job) = storage::load(db, id)? {
                self.queue(key, Work::Cleanup(job));
            }
            return Ok(Vec::new());
        }
        match completion {
            Completion::Prepare(job, _, result) => match result
                .map_err(|error| storage::issue(&error))
                .and_then(|prepared| {
                    if let Some(previous) = &task.relocation {
                        if previous.origin.as_ref() != Some(&prepared.origin)
                            || !task
                                .entry
                                .as_deref()
                                .is_some_and(|path| prepared.contains_file(path))
                        {
                            return Err(Issue::SourceChanged);
                        }
                    }
                    Ok(prepared)
                }) {
                Ok(prepared) => {
                    let storage_job = storage::record_prepared(db, id, &prepared)?;
                    let task = self.task(key)?;
                    let next = if task.relocation.is_some() {
                        Step::Confirm
                    } else {
                        match prepared.entries.as_slice() {
                            [entry] => {
                                task.entry = Some(entry.path.clone());
                                task.runner = runner_for(entry.kind);
                                Step::Metadata
                            }
                            _ => Step::Entry,
                        }
                    };
                    task.prepared = Some(storage_job);
                    task.step = next;
                    task.issue = None;
                    self.changed(db, key)?;
                    Ok(vec![
                        self.notice(key, pages::prepared_status(self.tasks[key].mode))
                    ])
                }
                Err(issue) => {
                    let job = storage::record_failure(db, id, job.generation, issue)?;
                    let task = self.task(key)?;
                    task.prepared = Some(job);
                    task.issue = Some(issue);
                    self.changed(db, key)?;
                    Ok(vec![
                        self.notice(key, pages::task_issue(&self.tasks[key], issue))
                    ])
                }
            },
            Completion::Replacement(candidate) => {
                let task = self.task(key)?;
                task.replacement = Some(*candidate);
                task.step = Step::ReplaceConfirm;
                task.issue = None;
                self.changed(db, key)?;
                Ok(vec![
                    self.notice(key, "目标目录已存在，请核对后选择是否替换")
                ])
            }
            Completion::Trashed(result) => {
                let task = self.task(key)?;
                task.step = Step::Done;
                let message = match result {
                    Ok(_) => "原件已移至回收站",
                    Err(_) => "未能安全清理全部原件，请检查原位置和回收站",
                };
                task.cleanup_message = Some(message.into());
                self.changed(db, key)?;
                Ok(vec![self.notice(key, message)])
            }
            Completion::Verify(result) => {
                let plan = self.tasks[key].prepared.as_ref().map(|job| &job.plan);
                if plan.is_some_and(|plan| self.check_reservation(key, plan).is_err()) {
                    return self.publication_failed(db, key, Issue::Conflict);
                }
                match result.and_then(|verified| {
                    let task = self.tasks[key].clone();
                    storage::publish_verified(db, id, *verified, |tx, published| {
                        register(tx, &task.installation(Some(published))?)
                    })
                }) {
                    Ok(published) => self.published(db, key, &published),
                    Err(error) => self.publication_failed(db, key, storage::issue(&error)),
                }
            }
            Completion::Recover(previous, result) => {
                match result.and_then(|check| {
                    let task = self.tasks[key].clone();
                    storage::finish_recovery(db, &previous, check, |tx, published| {
                        register(tx, &task.installation(Some(published))?)
                    })
                }) {
                    Ok(storage::Recovery::Published(published)) => {
                        self.published(db, key, &published)
                    }
                    Ok(storage::Recovery::Ready) => {
                        self.task(key)?.prepared = storage::load(db, id)?;
                        self.transition(db, key, Step::Confirm)?;
                        Ok(vec![self.notice(key, "暂存已恢复，等待确认入库")])
                    }
                    Ok(storage::Recovery::Review) => {
                        self.task(key)?.prepared = storage::load(db, id)?;
                        self.task(key)?.issue = Some(Issue::Review);
                        self.transition(db, key, Step::Review)?;
                        Ok(vec![self.notice(key, pages::issue(Issue::Review))])
                    }
                    Ok(storage::Recovery::Unchanged(_)) => Ok(Vec::new()),
                    Err(error) => self.publication_failed(db, key, storage::issue(&error)),
                }
            }
            Completion::Cleanup(job, outcome) => {
                match outcome {
                    Ok(()) => {
                        let job = storage::finish_cleanup(db, id, job.generation)?;
                        if job.state == JobState::Cancelled || self.parked.contains(key) {
                            self.erase(db, key)?;
                        }
                    }
                    Err(error) => {
                        let issue = storage::issue(&error);
                        let task = self.task(key)?;
                        task.issue = Some(issue);
                        task.hidden = false;
                        self.parked.remove(key);
                        self.changed(db, key)?;
                        return Ok(vec![self.notice(key, "暂存清理仍待完成")]);
                    }
                }
                Ok(Vec::new())
            }
            _ => Ok(Vec::new()),
        }
    }

    fn publication_failed(
        &mut self,
        db: &Connection,
        key: &str,
        issue: Issue,
    ) -> Result<Vec<Outcome>> {
        let id = self.tasks[key].id;
        let job = storage::load(db, id)?.ok_or_else(|| anyhow!("missing storage job"))?;
        let task = self.task(key)?;
        task.replacement = None;
        task.step = if job.state == JobState::Publishing {
            Step::Publishing
        } else {
            Step::Confirm
        };
        task.prepared = Some(job);
        task.issue = Some(issue);
        self.changed(db, key)?;
        Ok(vec![
            self.notice(key, pages::task_issue(&self.tasks[key], issue))
        ])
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
        let task = self.task(key)?;
        task.step = Step::Done;
        task.replacement = None;
        task.issue = None;
        task.prepared = storage::load(db, task.id)?;
        let job = task.prepared.clone();
        self.changed(db, key)?;
        if let Some(job) = job {
            self.queue(key, Work::Cleanup(job));
        }
        Ok(vec![Outcome::Published(Box::new(installation))])
    }

    fn notice(&self, key: &str, body: &str) -> Outcome {
        let task = &self.tasks[key];
        Outcome::Notify(Toast {
            id: key.into(),
            title: task.title(),
            body: body.into(),
            generation: task.revision,
        })
    }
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
    Some(plan.library_root.as_ref()?.join(plan.destination.as_ref()?))
}

fn choose_source(task: &mut Task, PickedPath { path, directory }: PickedPath) {
    if !directory && is_rar(&path) {
        let keep_copy = task.mode == ImportMode::Copy
            && task.source_directory != Some(true)
            && task.source.as_deref().is_some_and(is_rar);
        if !keep_copy {
            task.mode = ImportMode::ExtractRar;
        }
    } else if matches!(task.mode, ImportMode::ExtractRar | ImportMode::Move) {
        task.mode = ImportMode::Reference;
    }
    task.name = if directory {
        path.file_name()
    } else {
        path.file_stem()
    }
    .and_then(|name| name.to_str())
    .unwrap_or("")
    .into();
    task.query = task.name.clone();
    task.source_directory = Some(directory);
    task.source = Some(path);
}

fn is_rar(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("rar"))
}

fn runner_for(kind: storage::EntryKind) -> Runner {
    match kind {
        storage::EntryKind::WindowsExe => Runner::Proton,
        storage::EntryKind::NativeExecutable => Runner::Native,
        storage::EntryKind::JavaJar => Runner::Java,
    }
}

fn save(db: &Connection, key: &str, task: &Task) -> Result<()> {
    db.execute(
        "INSERT INTO workflow_tasks VALUES(?1,?2) ON CONFLICT(task_key) DO UPDATE SET data=excluded.data",
        params![key, serde_json::to_string(task)?],
    )?;
    Ok(())
}

#[cfg(test)]
mod protection_tests {
    use super::*;
    use std::{fs, time::Duration};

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
        task.mode = ImportMode::Copy;
        task.step = Step::Preparing;
        let plan = ImportPlan {
            source: source.into(),
            library_root: Some(library.into()),
            destination: None,
            mode: ImportMode::Copy,
        };
        task.prepared = Some(storage::create_idempotent(db, task.id, &plan)?);
        let key = task_key(task.id);
        save(db, &key, &task)?;
        Ok(key)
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
        wizard.handle(&db, event, |_, _| panic!("prepared work must not publish"))?;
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
        wizard.handle(&db, event, |_, _| panic!("prepared work must not publish"))?;
        assert!(wizard.busy());
        let rechecked = pending_worker(&wizard)?;
        wizard.handle(&db, rechecked, |_, _| {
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
        storage::set_destination(&db, job.id, Path::new("staged-game"))?;
        let destination = root.join("staged-game");
        assert!(storage::publish(&db, job.id, |_, _| Err(anyhow!(
            "simulate loss before registration"
        )))
        .is_err());
        assert!(destination.join("game.exe").is_file());
        task.step = Step::Publishing;
        task.prepared = storage::load(&db, job.id)?;
        save(&db, &key, &task)?;

        let mut wizard = Workflow::open_protected(&db, root, art, vec![destination.clone()])?;
        let event = wizard.events().recv_timeout(Duration::from_secs(5))?;
        wizard.handle(&db, event, |_, _| {
            panic!("a protected target must not be registered")
        })?;
        assert_eq!(storage::load(&db, job.id)?.unwrap().state, JobState::Review);
        assert_eq!(fs::read(destination.join("game.exe"))?, b"game data");
        Ok(())
    }
}
