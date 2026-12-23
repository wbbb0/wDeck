//! Actor-owned import wizard and worker dispatch. Only the caller's actor
//! accesses SQLite; file and metadata work report results over the event channel.

mod local_worker;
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
use std::path::{Component, PathBuf};
use std::sync::Arc;
use uuid::Uuid;
use wdeck_metadata::{ApprovedQuery, Visibility};
use wdeck_protocol::{Card, Page, Pick, Runner, Toast};
use wdeck_storage::{
    self as storage, Cancellation, ImportMode, ImportPlan, Issue, Job, JobState, RarBackend,
    SessionPassword,
};
use worker::{Action, Completion, Metadata, Work};

#[derive(Clone, Debug)]
pub enum Outcome {
    Show(String),
    Dismiss(String),
    Notify(Toast),
    OpenPicker(Pick, PathBuf),
    Published(Installation),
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
    protection_epoch: u64,
}

impl Workflow {
    pub fn open(db: &Connection, root: PathBuf, art_dir: PathBuf) -> Result<Self> {
        ensure!(
            root.is_absolute() && art_dir.is_absolute(),
            "library and artwork roots must be absolute"
        );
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
                task.message = "本版本暂不提供移动，请重新选择文件处理方式。".into();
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
            protected_roots: Vec::new(),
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
                    .is_some_and(|existing| existing.id == *install))
            .then_some(key.as_str())
        })
    }

    /// Refresh protected installs, runtime prefixes and externally-managed
    /// roots. A writable library container is not an installed game root.
    pub fn set_protected_roots(&mut self, mut roots: Vec<PathBuf>) -> Result<()> {
        ensure!(
            roots.iter().all(|path| path.is_absolute()
                && !path.components().any(|part| part == Component::ParentDir)),
            "protected paths must be absolute paths without traversal"
        );
        roots.sort_unstable();
        roots.dedup();
        if self.protected_roots != roots {
            self.protection_epoch = self.protection_epoch.saturating_add(1);
            self.protected_roots = roots;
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
                title: if key == DRAFT_TASK {
                    "添加游戏".into()
                } else {
                    task.title()
                },
                subtitle: pages::status(task).into(),
                art: task.art.icon.clone(),
                close_label: if matches!(task.step, Step::Done | Step::Review) {
                    "关闭".into()
                } else {
                    "取消导入".into()
                },
                foreground: false,
                attention: task.issue.is_some() || task.step == Step::Confirm,
            })
            .collect()
    }

    pub fn page(&self, task_key: &str) -> Option<Page> {
        self.tasks
            .get(task_key)
            .map(|task| pages::page(task_key, task))
    }

    pub fn add(&mut self, db: &Connection) -> Result<Vec<Outcome>> {
        if !self.tasks.contains_key(DRAFT_TASK) {
            let task = Task::new(self.root.clone());
            save(db, DRAFT_TASK, &task)?;
            self.tasks.insert(DRAFT_TASK.into(), task);
        }
        Ok(vec![Outcome::Show(DRAFT_TASK.into())])
    }

    pub fn add_from(&mut self, db: &Connection, source: PathBuf) -> Result<Vec<Outcome>> {
        if !self.tasks.contains_key(DRAFT_TASK) {
            ensure!(source.is_absolute(), "expected a local source path");
            let mut task = Task::new(self.root.clone());
            choose_source(&mut task, source);
            save(db, DRAFT_TASK, &task)?;
            self.tasks.insert(DRAFT_TASK.into(), task);
        }
        Ok(vec![Outcome::Show(DRAFT_TASK.into())])
    }

    pub fn edit(&mut self, db: &Connection, existing: Installation) -> Result<Vec<Outcome>> {
        if let Some(key) = self.editing_key(&existing.id) {
            return Ok(vec![Outcome::Show(key.into())]);
        }
        if !self.tasks.contains_key(DRAFT_TASK) {
            let task = Task::edit(existing, self.root.clone());
            save(db, DRAFT_TASK, &task)?;
            self.tasks.insert(DRAFT_TASK.into(), task);
        }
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
            "confirm" => self.confirm(db, key, register),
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
        path: PathBuf,
    ) -> Result<Vec<Outcome>> {
        if self.pickers.get(key) != Some(&purpose) || !path.is_absolute() {
            return Ok(Vec::new());
        }
        self.pickers.remove(key);
        match purpose {
            Pick::Source => {
                let task = self.task(key)?;
                choose_source(task, path);
                self.changed(db, key)
            }
            Pick::Root => {
                let task = self.task(key)?;
                task.root = path;
                task.root_custom = true;
                self.changed(db, key)
            }
            Pick::Cover | Pick::Hero | Pick::Icon => {
                let slot = match purpose {
                    Pick::Cover => Slot::Cover,
                    Pick::Hero => Slot::Hero,
                    _ => Slot::Icon,
                };
                self.metadata(key, Action::Local(slot, path, self.art_dir.clone()))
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
            | Step::Preparing
            | Step::Publishing
            | Step::Cancelling
            | Step::Review
            | Step::Done => Ok(vec![Outcome::Dismiss(key.into())]),
            Step::Metadata if task.existing.is_some() => Ok(vec![Outcome::Dismiss(key.into())]),
            Step::Metadata => self.transition(db, key, Step::Entry),
            Step::Artwork => self.transition(db, key, Step::Metadata),
            Step::Confirm => self.transition(db, key, Step::Artwork),
        }
    }

    pub fn cancel(&mut self, db: &Connection, key: &str) -> Result<Vec<Outcome>> {
        let Some(task) = self.tasks.get(key) else {
            return Ok(Vec::new());
        };
        if task.step == Step::Review {
            self.parked.insert(key.into());
            return Ok(vec![Outcome::Dismiss(key.into())]);
        }
        if task.step == Step::Done {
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
        if matches!(completion, Completion::Verify(_))
            && epoch.is_some_and(|epoch| epoch != self.protection_epoch)
            && self
                .tasks
                .get(&key)
                .is_some_and(|task| task.step == Step::Publishing)
        {
            if let Some(job) = self.tasks[&key].prepared.clone() {
                self.queue(&key, Work::Verify(job));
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
        self.task(key)?.step = step;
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
            task.prepared = Some(storage::create_idempotent(&transaction, task.id, &plan)?);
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
            return Ok(vec![Outcome::Published(installation)]);
        }
        let job = task
            .prepared
            .as_ref()
            .ok_or_else(|| anyhow!("files are not ready"))?;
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
            JobState::Pending => {
                task.step = Step::Preparing;
                self.queue(key, Work::Prepare(job, Vec::new()));
            }
            JobState::Waiting => task.step = Step::Preparing,
            JobState::Ready if matches!(task.step, Step::Preparing | Step::Publishing) => {
                task.step = if task.entry.is_some() {
                    Step::Confirm
                } else {
                    Step::Entry
                };
            }
            JobState::Publishing => {
                task.step = Step::Publishing;
                self.queue(key, Work::Recover(job));
            }
            JobState::CancelPending => {
                task.step = Step::Cancelling;
                self.queue(key, Work::Cleanup(job));
            }
            JobState::Published => {
                task.step = Step::Done;
                self.queue(key, Work::Cleanup(job));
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
        );
    }

    fn protected_for(&self, key: &str) -> Vec<PathBuf> {
        let mut paths = self.protected_roots.clone();
        paths.push(self.art_dir.clone());
        paths.push(self.root.join(".wdeck-staging"));
        for (other, task) in &self.tasks {
            paths.push(task.root.join(".wdeck-staging"));
            if other == key
                || other == DRAFT_TASK
                || task.existing.is_some()
                || task.step == Step::Done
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
        let occupied = paths.iter().any(|path| {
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
                }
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
            "inspect-pe" => {
                if let (Some(job), Some(entry)) = (&task.prepared, &task.entry) {
                    action = Some(Action::Pe(job.clone(), entry.clone()));
                }
            }
            "pe-name" => {
                if let Some(name) = task.pe.as_ref().and_then(|pe| pe.product_name.clone()) {
                    task.name = name.clone();
                    task.query = name;
                }
            }
            "pe-maker" => {
                if let Some(maker) = task.pe.as_ref().and_then(|pe| pe.company_name.clone()) {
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
                    if let (Some(job), Some(entry), Some(group)) = (
                        &task.prepared,
                        &task.entry,
                        task.pe.as_ref().and_then(|pe| pe.icon_groups.get(index)),
                    ) {
                        action = Some(Action::Icon(
                            job.clone(),
                            entry.clone(),
                            group.id.clone(),
                            group.language,
                            group.preferred_frame,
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
            }
            Ok(Metadata::Pe(evidence)) => task.pe = Some(evidence),
            Err(error) => {
                task.message =
                    if let Some(error) = error.downcast_ref::<wdeck_metadata::MetadataError>() {
                        error.to_string()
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
            Completion::Prepare(job, result) => match result {
                Ok(prepared) => {
                    let storage_job = storage::record_prepared(db, id, &prepared)?;
                    let task = self.task(key)?;
                    let next = match prepared.entries.as_slice() {
                        [entry] => {
                            task.entry = Some(entry.path.clone());
                            task.runner = runner_for(entry.kind);
                            Step::Metadata
                        }
                        _ => Step::Entry,
                    };
                    task.prepared = Some(storage_job);
                    task.step = next;
                    task.issue = None;
                    self.changed(db, key)?;
                    Ok(vec![self.notice(key, "文件准备完成")])
                }
                Err(error) => {
                    let issue = storage::issue(&error);
                    let job = storage::record_failure(db, id, job.generation, issue)?;
                    let task = self.task(key)?;
                    task.prepared = Some(job);
                    task.issue = Some(issue);
                    self.changed(db, key)?;
                    Ok(vec![self.notice(key, pages::issue(issue))])
                }
            },
            Completion::Verify(result) => {
                let plan = self.tasks[key].prepared.as_ref().map(|job| &job.plan);
                if plan.is_some_and(|plan| self.check_reservation(key, plan).is_err()) {
                    return self.publication_failed(db, key, Issue::Conflict);
                }
                match result.and_then(|verified| {
                    let task = self.tasks[key].clone();
                    storage::publish_verified(db, id, verified, |tx, published| {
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
        task.step = if job.state == JobState::Publishing {
            Step::Publishing
        } else {
            Step::Confirm
        };
        task.prepared = Some(job);
        task.issue = Some(issue);
        self.changed(db, key)?;
        Ok(vec![self.notice(key, pages::issue(issue))])
    }

    fn published(
        &mut self,
        db: &Connection,
        key: &str,
        published: &storage::Published,
    ) -> Result<Vec<Outcome>> {
        let installation = self.tasks[key].installation(Some(published))?;
        if !self.protected_roots.contains(&installation.root) {
            self.protected_roots.push(installation.root.clone());
            self.protected_roots.sort_unstable();
            self.protection_epoch = self.protection_epoch.saturating_add(1);
        }
        let task = self.task(key)?;
        task.step = Step::Done;
        task.issue = None;
        task.prepared = storage::load(db, task.id)?;
        let job = task.prepared.clone();
        self.changed(db, key)?;
        if let Some(job) = job {
            self.queue(key, Work::Cleanup(job));
        }
        Ok(vec![Outcome::Published(installation)])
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

fn index_of(field: &str, prefix: &str) -> Option<usize> {
    field.strip_prefix(prefix)?.parse().ok()
}

fn destination_for_plan(plan: &ImportPlan) -> Option<PathBuf> {
    Some(plan.library_root.as_ref()?.join(plan.destination.as_ref()?))
}

fn choose_source(task: &mut Task, path: PathBuf) {
    task.name = path
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or("")
        .into();
    task.query = task.name.clone();
    task.source = Some(path);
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
