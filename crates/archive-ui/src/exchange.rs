use super::*;
use std::path::PathBuf;
use wdeck_protocol::{Nav, Pick, PickedPath};
use wdeck_saves::exchange::{
    Comparison, Directory, ExportReview, ImportReview, ReceivedReview, Scope, SyncDirectory,
};

const PAGE_SIZE: usize = 10;
// Both outstanding Files requests can finish before either review is read.
const MAX_EXCHANGE_WORKERS: usize = wdeck_protocol::FILE_REQUESTS;
const WAIT_LIMIT: std::time::Duration = std::time::Duration::from_secs(180);

#[derive(Clone, Copy)]
pub(super) enum Purpose {
    Export,
    Import,
    Sync,
}

impl Purpose {
    fn picker(self, request: u64) -> Pick {
        match self {
            Self::Import => Pick::LocalFile(request),
            Self::Export | Self::Sync => Pick::LocalDirectory(request),
        }
    }
}

#[derive(Default)]
pub(super) struct Form {
    context: Option<Context>,
    state: Option<Step>,
    page: usize,
}

impl Form {
    pub(super) fn has_review(&self) -> bool {
        matches!(
            self.state,
            Some(
                Step::Export(..) | Step::Import(..) | Step::Restore(_) | Step::Unlink | Step::Abandon
            )
        )
    }
    pub(super) fn is_open(&self) -> bool {
        self.state.is_some()
    }
    pub(super) fn available(&self) -> bool {
        self.context.is_some()
    }
}

#[derive(Clone)]
struct Context {
    game: String,
    device: String,
    protected: Vec<PathBuf>,
}

#[derive(Clone)]
pub(super) enum Destination {
    File(Arc<Directory>),
    Sync(Arc<SyncDirectory>),
}

#[derive(Clone)]
pub(super) enum Step {
    Menu,
    Choose(Purpose, u64),
    Working(&'static str, Instant),
    Sync(Arc<SyncDirectory>),
    Export(Arc<ExportReview>, Destination),
    Import(Arc<ImportReview>, Option<Arc<SyncDirectory>>),
    Restore(Arc<ReceivedReview>),
    Saved(Option<SnapshotId>, Option<Arc<SyncDirectory>>),
    Published(String),
    Abandon,
    Abandoned(bool),
    Unlink,
    Unlinked(bool),
    Restored,
}

#[derive(Clone)]
pub(super) enum Job {
    OpenExport(PathBuf),
    OpenImport(PathBuf),
    OpenSync(PathBuf),
    ReviewExport(Arc<SyncDirectory>),
    ReadPeer(Arc<SyncDirectory>, usize),
    Publish(Arc<ExportReview>, Destination),
    Receive(Arc<ImportReview>, Option<Arc<SyncDirectory>>),
    ReviewRestore(SnapshotId),
    Restore(Arc<ReceivedReview>),
    Abandon,
    Unlink,
}

impl Job {
    fn writes(&self) -> bool {
        matches!(
            self,
            Self::Publish(..) | Self::Receive(..) | Self::Restore(_) | Self::Abandon | Self::Unlink
        )
    }

    fn description(&self) -> &'static str {
        match self {
            Self::OpenExport(_) | Self::ReviewExport(_) => "正在核对本机已选存档",
            Self::OpenImport(_) | Self::ReadPeer(_, _) => "正在读取并校验存档包",
            Self::OpenSync(_) => "正在查看专用目录",
            Self::Publish(_, _) => "正在封存并发布存档包",
            Self::Receive(_, _) => "正在保存接收备份",
            Self::ReviewRestore(_) => "正在核对本机将新增和覆盖的文件",
            Self::Restore(_) => "正在保护本机原有存档并恢复",
            Self::Abandon => "正在放弃未完成发布",
            Self::Unlink => "正在解除同步关联",
        }
    }
}

pub(super) struct Complete {
    step: Step,
    snapshot: Option<Snapshot>,
    changed: bool,
    listing: Option<wdeck_saves::SnapshotListing>,
}

struct Inputs<'a> {
    roots: &'a SaveRoots,
    origin: Option<&'a RootIdentity>,
    clearance: Option<&'a Clearance>,
    policy: &'a Policy,
    context: &'a Context,
}

fn execute(
    store: &SaveStore,
    id: Uuid,
    inputs: Inputs<'_>,
    job: &Job,
    cancel: &Cancellation,
) -> Result<Complete> {
    let scope = Scope {
        roots: inputs.roots,
        selected: &inputs.policy.selected,
        clearance: inputs.clearance,
    };
    let protected = &inputs.context.protected;
    let origin = inputs.origin;
    let mut snapshot = None;
    let mut changed = false;
    let mut listing = None;
    let step = match job {
        Job::OpenExport(path) => {
            let destination = Directory::export(path, protected, cancel)?;
            let review = store.review_export(id, &scope, origin, None, cancel)?;
            Step::Export(Arc::new(review), Destination::File(Arc::new(destination)))
        }
        Job::OpenSync(path) => {
            Step::Sync(Arc::new(store.sync_directory(id, path, protected, cancel)?))
        }
        Job::OpenImport(path) => {
            let incoming = store.read_save_package(path, protected, cancel)?;
            let review = store.review_import(id, &scope, origin, incoming, cancel)?;
            Step::Import(Arc::new(review), None)
        }
        Job::ReviewExport(directory) => {
            let review = store.review_export(id, &scope, origin, Some(directory.id), cancel)?;
            Step::Export(Arc::new(review), Destination::Sync(directory.clone()))
        }
        Job::ReadPeer(directory, index) => {
            let incoming = store.read_sync_package(directory, *index, protected, cancel)?;
            let review = store.review_import(id, &scope, origin, incoming, cancel)?;
            Step::Import(Arc::new(review), Some(directory.clone()))
        }
        Job::Publish(review, destination) => {
            let (mut directory, shared_id) = match destination {
                Destination::File(directory) => (directory.duplicate()?, None),
                Destination::Sync(directory) => {
                    (directory.directory.duplicate()?, Some(directory.id))
                }
            };
            if let Some(shared_id) = shared_id {
                directory.recheck(protected, cancel)?;
                directory.initialize(shared_id, cancel)?;
                if let Some(name) =
                    store.reuse_publication(&directory, review, &scope, origin, cancel)?
                {
                    return Ok(Complete {
                        step: Step::Published(name),
                        snapshot: None,
                        changed: false,
                        listing: None,
                    });
                }
            }
            let outgoing = store.prepare_export(
                &scope,
                origin,
                review,
                (&inputs.context.game, &inputs.context.device),
                shared_id,
                cancel,
            )?;
            Step::Published(store.publish_exchange(directory, outgoing, protected, cancel)?)
        }
        Job::Receive(review, directory) => {
            let outcome = store.confirm_import(id, &scope, origin, review, cancel)?;
            snapshot = outcome.snapshot;
            changed = snapshot.is_some();
            let snapshot_id = snapshot
                .as_ref()
                .map(|snapshot| snapshot.id)
                .or_else(|| review.existing_snapshot());
            Step::Saved(snapshot_id, directory.clone())
        }
        Job::ReviewRestore(snapshot) => Step::Restore(Arc::new(
            store.review_received(id, &scope, origin, *snapshot, cancel)?,
        )),
        Job::Abandon => Step::Abandoned(store.abandon_publication(id)?),
        Job::Unlink => Step::Unlinked(store.unlink_sync_source(id)?),
        Job::Restore(review) => {
            store.restore_received(id, &scope, origin, review, cancel)?;
            changed = true;
            listing = store
                .lock(id)
                .and_then(|guard| store.list_with_issues(&guard))
                .ok();
            Step::Restored
        }
    };
    Ok(Complete {
        step,
        snapshot,
        changed,
        listing,
    })
}

impl Archives {
    pub fn with_exchange_device(mut self, device: &str) -> Self {
        self.exchange_device = device.into();
        self
    }

    pub fn exchange_context(
        &mut self,
        id: Uuid,
        game: String,
        protected: Vec<PathBuf>,
    ) -> Option<Page> {
        let view = self.views.get_mut(&id)?;
        if view.exchange.is_open()
            && view
                .exchange
                .context
                .as_ref()
                .is_some_and(|old| old.protected != protected)
        {
            // Keep the original proof while a worker still owns its inputs.
            if view.running.is_some() {
                return self.page(id);
            }
            reset_exchange(view);
        }
        view.exchange.context = Some(Context {
            game,
            device: self.exchange_device.clone(),
            protected,
        });
        self.page(id)
    }

    pub fn exchange_scope_matches(
        &self,
        id: Uuid,
        clearance: Option<&Clearance>,
        protected: &[PathBuf],
    ) -> bool {
        self.views.get(&id).is_some_and(|view| {
            view.install == id
                && view.clearance.as_deref() == clearance
                && view
                    .exchange
                    .context
                    .as_ref()
                    .is_some_and(|context| context.protected == protected)
        })
    }

    pub fn picker_owner(&self, picker: Pick) -> Option<ViewRef> {
        self.views.values().find(|view| {
            matches!(view.exchange.state, Some(Step::Choose(purpose, request)) if purpose.picker(request) == picker)
        }).map(View::reference)
    }

    pub fn exchange_picked(&mut self, picker: Pick, selection: Option<PickedPath>) -> Vec<Outcome> {
        let Some(owner) = self.picker_owner(picker) else {
            return Vec::new();
        };
        let view = self.views.get_mut(&owner.install).unwrap();
        let Some(Step::Choose(purpose, _)) = view.exchange.state else {
            return Vec::new();
        };
        view.exchange.state = Some(Step::Menu);
        if let Some(selection) = selection {
            let job = match purpose {
                Purpose::Export if selection.directory => Some(Job::OpenExport(selection.path)),
                Purpose::Import if !selection.directory => Some(Job::OpenImport(selection.path)),
                Purpose::Sync if selection.directory => Some(Job::OpenSync(selection.path)),
                _ => None,
            };
            if let Some(job) = job {
                self.start_exchange(owner.install, job);
            }
        }
        self.updated_for(owner.install)
    }

    pub(super) fn exchange_field(&mut self, id: Uuid, key: &str) -> Vec<Outcome> {
        let Some(view) = self.views.get_mut(&id) else {
            return Vec::new();
        };
        if view.exchange.context.is_none() {
            return Vec::new();
        }
        match key {
            "exchange-open" => {
                view.exchange.state = Some(Step::Menu);
                return self.updated_for(id);
            }
            "exchange-unlink" => {
                view.exchange.state = Some(Step::Unlink);
                return self.updated_for(id);
            }
            "exchange-abandon" => {
                view.exchange.state = Some(Step::Abandon);
                return self.updated_for(id);
            }
            "exchange-next" => {
                view.exchange.page += 1;
                return self.updated_for(id);
            }
            "exchange-previous" => {
                view.exchange.page = view.exchange.page.saturating_sub(1);
                return self.updated_for(id);
            }
            _ => {}
        }
        let choice = match key {
            "exchange-export" => Some(Purpose::Export),
            "exchange-import" => Some(Purpose::Import),
            "exchange-sync" => Some(Purpose::Sync),
            _ => None,
        };
        if let Some(purpose) = choice {
            if self.exchange_workers.contains_key(&id) {
                view.status = "上一项存档传输仍在退出，请稍后重试".into();
                return self.updated_for(id);
            }
            self.serial = self.serial.saturating_add(1);
            view.exchange.state = Some(Step::Choose(purpose, self.serial));
            view.status.clear();
            let owner = view.reference();
            let mut result = self.updated_for(id);
            result.push(Outcome::Pick(owner, purpose.picker(self.serial)));
            return result;
        }
        let job = match (key, view.exchange.state.as_ref()) {
            ("exchange-publish", Some(Step::Sync(directory))) => {
                Some(Job::ReviewExport(directory.clone()))
            }
            (key, Some(Step::Sync(directory))) => {
                index(key, "exchange-peer-").map(|i| Job::ReadPeer(directory.clone(), i))
            }
            ("exchange-confirm", Some(Step::Export(review, destination))) => {
                Some(Job::Publish(review.clone(), destination.clone()))
            }
            ("exchange-confirm", Some(Step::Import(review, back))) => {
                Some(Job::Receive(review.clone(), back.clone()))
            }
            ("exchange-restore", Some(Step::Saved(Some(snapshot), _))) => {
                Some(Job::ReviewRestore(*snapshot))
            }
            ("exchange-confirm", Some(Step::Restore(review))) => Some(Job::Restore(review.clone())),
            ("exchange-confirm", Some(Step::Abandon)) => Some(Job::Abandon),
            ("exchange-confirm", Some(Step::Unlink)) => Some(Job::Unlink),
            _ => None,
        };
        if let Some(job) = job {
            self.start_exchange(id, job);
        }
        self.updated_for(id)
    }

    pub(super) fn start_exchange(&mut self, id: Uuid, job: Job) {
        let Some(view) = self.views.get_mut(&id) else {
            return;
        };
        let (Some(roots), Some(context)) = (view.roots.clone(), view.exchange.context.clone())
        else {
            return;
        };
        if view.running.is_some()
            || self.exchange_workers.contains_key(&id)
            || self.exchange_workers.len() >= MAX_EXCHANGE_WORKERS
        {
            view.status = "存档传输仍在进行，请稍后重试".into();
            return;
        }
        self.serial = self.serial.saturating_add(1);
        let serial = self.serial;
        self.exchange_workers.insert(id, serial);
        self.workers.insert(serial, (view.install, job.writes()));
        view.running = Some(serial);
        view.exchange.state = Some(Step::Working(job.description(), Instant::now()));
        view.exchange.page = 0;
        view.status.clear();
        let install = view.install;
        let root = self.root.clone();
        let origin = view.origin.clone();
        let clearance = view.clearance.clone();
        let policy = view.policy.clone();
        let send = self.send.clone();
        let cancel = Cancellation::default();
        view.read_cancel = (!job.writes()).then(|| cancel.clone());
        std::thread::spawn(move || {
            let result = SaveStore::open(&root)
                .and_then(|store| {
                    execute(
                        &store,
                        install,
                        Inputs {
                            roots: &roots,
                            origin: origin.as_ref(),
                            clearance: clearance.as_deref(),
                            policy: &policy,
                            context: &context,
                        },
                        &job,
                        &cancel,
                    )
                })
                .map(|complete| WorkResult {
                    exchange: Some(complete),
                    ..Default::default()
                });
            let _ = send.send(WorkerEvent {
                install,
                serial,
                result,
                operation: Operation::Exchange,
                effects: WorkerEffects::default(),
            });
        });
    }

    pub(super) fn exchange_done(&mut self, event: WorkerEvent) -> Vec<Outcome> {
        if self.exchange_workers.get(&event.install) != Some(&event.serial) {
            return Vec::new();
        }
        self.exchange_workers.remove(&event.install);
        let changed = event
            .result
            .as_ref()
            .ok()
            .and_then(|r| r.exchange.as_ref())
            .is_some_and(|r| r.changed);
        let matches = self
            .views
            .get(&event.install)
            .is_some_and(|v| v.running == Some(event.serial));
        let mut output = Vec::new();
        if matches {
            let view = self.views.get_mut(&event.install).unwrap();
            view.running = None;
            view.read_cancel = None;
            view.exchange.page = 0;
            view.status.clear();
            match event.result {
                Ok(work) => {
                    if let Some(complete) = work.exchange {
                        if let Some(listing) = complete.listing {
                            view.snapshots = listing.snapshots;
                            view.unavailable = listing.unavailable;
                            view.snapshot_page = 0;
                        }
                        if let Some(snapshot) = complete.snapshot {
                            view.snapshots.insert(0, snapshot);
                            view.snapshot_page = 0;
                        }
                        view.exchange.state = Some(complete.step);
                    }
                }
                Err(error) => {
                    view.status = match issue(&error) {
                        SaveIssue::InvalidSnapshot => "存档包损坏或格式不受支持",
                        SaveIssue::UnsafePath => "位置或文件不在允许范围，请核对已选存档路径",
                        SaveIssue::Changed => "来源、目录代次或本机存档已变化，请重新核对",
                        other => problem(other),
                    }
                    .into();
                    view.recover_pending |= issue(&error) == SaveIssue::RecoveryNeeded;
                    view.exchange.state = if view.recover_pending {
                        None
                    } else {
                        Some(Step::Menu)
                    };
                }
            }
            output.extend(self.updated_for(event.install));
        }
        if changed {
            output.push(Outcome::SummaryChanged(event.install));
        }
        output
    }

    pub fn exchange_tick(&mut self) -> Vec<Outcome> {
        let mut expired = Vec::new();
        for (&id, &worker) in &self.exchange_workers {
            let Some(view) = self.views.get_mut(&id).filter(|v| v.running == Some(worker)) else {
                continue;
            };
            let Some(Step::Working(_, since)) = view.exchange.state else {
                continue;
            };
            if !view.status.is_empty() || since.elapsed() <= WAIT_LIMIT {
                continue;
            }
            if view.read_cancel.is_some() {
                reset_exchange(view);
                view.exchange.state = Some(Step::Menu);
                view.status = "读取等待超时。挂载仍可能在返回，请稍后重新核对。".into();
            } else {
                // Keep the committed worker attached until its real receipt.
                view.status = "正在等待存档写入完成，可先返回。".into();
            }
            expired.push(id);
        }
        expired.into_iter().flat_map(|id| self.updated_for(id)).collect()
    }
}

fn reset_exchange(view: &mut View) {
    if let Some(cancel) = view.read_cancel.take() {
        cancel.cancel();
    }
    view.running = None;
    view.exchange.state = None;
    view.exchange.page = 0;
    view.status.clear();
}

pub(super) fn go_back(view: &mut View) -> bool {
    let Some(step) = view.exchange.state.take() else {
        return false;
    };
    view.exchange.state = match step {
        Step::Menu => None,
        Step::Sync(_)
        | Step::Choose(..)
        | Step::Export(_, Destination::File(_))
        | Step::Import(_, None)
        | Step::Saved(_, None)
        | Step::Published(_)
        | Step::Restore(_)
        | Step::Abandon
        | Step::Abandoned(_)
        | Step::Unlink
        | Step::Unlinked(_)
        | Step::Restored => Some(Step::Menu),
        Step::Working(_, _) => {
            if let Some(cancel) = view.read_cancel.take() {
                cancel.cancel();
            }
            view.running = None;
            Some(Step::Menu)
        }
        Step::Export(_, Destination::Sync(sync))
        | Step::Import(_, Some(sync))
        | Step::Saved(_, Some(sync)) => Some(Step::Sync(sync)),
    };
    view.exchange.page = 0;
    view.status.clear();
    true
}

pub(super) fn render(view: &View, mut page: Page) -> Page {
    let Some(step) = &view.exchange.state else {
        return page;
    };
    page.title = "跨设备存档".into();
    if let Some(context) = &view.exchange.context {
        page.note = context.game.clone();
    }
    let mut count = 0;
    let mut confirmation = None;
    let start = view.exchange.page.saturating_mul(PAGE_SIZE);
    match step {
        Step::Menu => {
            page.push(button("exchange-export", "导出存档包").off(view.locked));
            page.push(button("exchange-import", "核对并导入存档包").off(view.locked));
            page.push(button("exchange-sync", "手动同步").off(view.locked));
            page.push(button("exchange-abandon", "放弃未完成发布").off(view.locked));
            page.push(button("exchange-unlink", "解除同步关联").off(view.locked));
            page.push(
                Field::new(
                    "exchange-note",
                    "仅交换已选路径。同步请使用本游戏专用文件夹。",
                )
                .readonly(),
            );
        }
        Step::Choose(..) => page.note = "等待文件管理器选择".into(),
        Step::Working(message, _) => page.note = (*message).into(),
        Step::Sync(directory) => {
            page.title = "手动同步存档".into();
            if directory.switch_directory {
                page.push(
                    Field::new(
                        "exchange-new-directory",
                        "已选择其他目录，接收时需重新核对关联",
                    )
                    .readonly(),
                );
            }
            if directory.candidates.is_empty() {
                page.push(Field::new("exchange-no-peer", "这里还没有对端发布的存档").readonly());
            }
            page.push(button("exchange-publish", "核对并发布本机版本"));
            count = directory.candidates.len();
            for (i, candidate) in directory
                .candidates
                .iter()
                .enumerate()
                .skip(start)
                .take(PAGE_SIZE)
            {
                let code = candidate.origin.simple().to_string();
                page.push(button(
                    format!("exchange-peer-{i}"),
                    format!(
                        "核对对端版本 · 设备 {} · 第 {} 份",
                        &code[..8],
                        candidate.sequence
                    ),
                ));
            }
        }
        Step::Export(review, destination) => {
            page.title = match destination {
                Destination::File(_) => "确认导出存档包",
                Destination::Sync(_) => "确认发布本机版本",
            }
            .into();
            page.note = "存档包是已选文件的明文副本，请只存放在信任的位置。".into();
            if let Some(context) = &view.exchange.context {
                page.push(
                    Field::new("exchange-game", "来源游戏")
                        .value(&context.game)
                        .readonly(),
                );
            }
            let location = match destination {
                Destination::File(directory) => directory.path(),
                Destination::Sync(directory) => directory.directory.path(),
            };
            page.path("exchange-folder", "目标目录", location);
            if review.retrying() {
                page.push(Field::new("exchange-pending", "将继续发布上次已封存的版本").readonly());
            }
            count = review.targets().len();
            page.push(
                Field::new("exchange-count", format!("{count} 个文件"))
                    .value(status::size_text(review.bytes()))
                    .readonly(),
            );
            append_targets(
                &mut page,
                review.targets().skip(start).take(PAGE_SIZE),
                start,
            );
            confirmation = Some(("确认发布", Emphasis::Primary));
        }
        Step::Import(review, _) => {
            page.title = "核对并接收存档包".into();
            page.note = "来源由文件声明，未经认证。接收为单独的备份，现用存档保持原样。".into();
            let incoming = review.package();
            let source = incoming.source();
            page.push(
                Field::new("exchange-source", format!("来源 · {}", source.label()))
                    .value(&source.game)
                    .readonly(),
            );
            if let Some(context) = &view.exchange.context {
                page.push(
                    Field::new("exchange-game", "本机目标游戏")
                        .value(&context.game)
                        .readonly(),
                );
            }
            page.push(
                Field::new("exchange-source-time", "来源备份时间")
                    .value(date_time(incoming.source_time()))
                    .readonly(),
            );
            page.push(
                Field::new(
                    "exchange-size",
                    format!("{} 个文件", review.targets().len()),
                )
                .value(status::size_text(incoming.bytes()))
                .readonly(),
            );
            if let Some(comparison) = review.comparison {
                let note = match comparison {
                    Comparison::Equal => "两侧所选内容一致",
                    Comparison::LocalChanged => "本机自上次共同版本后有变化",
                    Comparison::PeerChanged => "对端自上次共同版本后有变化",
                    Comparison::BothChanged => "两侧均有变化，可分别保留",
                    Comparison::NoCommonVersion => "两侧内容不同，先保留对端备份再核对",
                };
                page.push(Field::new("exchange-comparison", note).readonly());
            }
            if let Some((previous, next)) = review.association_change() {
                let action = if previous.is_some() {
                    "确认后更改同步关联"
                } else {
                    "确认后建立同步关联"
                };
                page.push(Field::new("exchange-association", action).readonly());
                for (key, label, previous, next) in [
                    (
                        "origin",
                        "来源设备编号",
                        previous.map(|pair| pair.origin),
                        next.origin,
                    ),
                    (
                        "install",
                        "对端安装编号",
                        previous.map(|pair| pair.install),
                        next.install,
                    ),
                    (
                        "directory",
                        "同步目录编号",
                        previous.map(|pair| pair.directory),
                        next.directory,
                    ),
                ] {
                    if previous != Some(next) {
                        let next = wdeck_saves::exchange::short_code(next);
                        let value = previous.map_or_else(
                            || next.clone(),
                            |old| format!("{} → {next}", wdeck_saves::exchange::short_code(old)),
                        );
                        page.push(
                            Field::new(format!("exchange-link-{key}"), label)
                                .value(value)
                                .readonly(),
                        );
                    }
                }
            } else if review.source_changed {
                page.push(
                    Field::new(
                        "exchange-other-origin",
                        "其他来源的独立备份，现有同步关联会保留",
                    )
                    .readonly(),
                );
            }
            count = review.targets().len();
            for (i, target) in review
                .targets()
                .iter()
                .enumerate()
                .skip(start)
                .take(PAGE_SIZE)
            {
                page.path(
                    &format!("exchange-path-{i}"),
                    status::base_name(target.base),
                    &target.relative,
                );
            }
            confirmation = Some((
                if review.needs_pairing() {
                    "关联并保存为备份"
                } else if review.already_saved.is_some() {
                    "确认已接收"
                } else {
                    "保存为备份"
                },
                Emphasis::Primary,
            ));
        }
        Step::Restore(review) => {
            page.title = "核对并恢复对端备份".into();
            page.note = "将保留本机已选存档和恢复前副本。清单之外的本机文件会保留。".into();
            if let Some(context) = &view.exchange.context {
                page.push(
                    Field::new("exchange-game", "本机目标游戏")
                        .value(&context.game)
                        .readonly(),
                );
            }
            page.push(
                Field::new(
                    "exchange-source",
                    format!("来源 · {}", review.receipt.source.label()),
                )
                .value(&review.receipt.source.game)
                .readonly(),
            );
            page.push(
                Field::new("exchange-source-time", "来源备份时间")
                    .value(date_time(review.receipt.source_time))
                    .readonly(),
            );
            page.push(
                Field::new("exchange-received-time", "本机接收时间")
                    .value(date_time(review.snapshot().snapshot().created_unix_millis))
                    .readonly(),
            );
            let new = review.targets().filter(|(_, present)| !present).count();
            let replacing = review.targets().len() - new;
            let retained = review.retained().len();
            page.push(
                Field::new("exchange-count", "写入范围")
                    .value(format!("新增 {new} · 覆盖 {replacing} · 保留 {retained}"))
                    .readonly(),
            );
            count = new + replacing + retained;
            let paths = review
                .targets()
                .map(|(target, present)| (target, if present { "将覆盖" } else { "将新增" }));
            let paths = paths.chain(review.retained().iter().map(|target| (target, "会保留")));
            for (i, (target, mode)) in paths.enumerate().skip(start).take(PAGE_SIZE) {
                page.path(
                    &format!("exchange-path-{i}"),
                    &format!("{mode} · {}", status::base_name(target.base)),
                    &target.relative,
                );
            }
            confirmation = Some(("确认恢复", Emphasis::Warning));
        }
        Step::Saved(snapshot, _) => {
            page.note = if snapshot.is_some() {
                "对端备份已保留，现用存档尚未写入"
            } else {
                "这份包已接收过，删除的备份不会重新生成"
            }
            .into();
            if snapshot.is_some() {
                page.push(button("exchange-restore", "核对并恢复"));
            }
        }
        Step::Published(name) => {
            page.note = "存档包已发布".into();
            page.push(Field::new("exchange-file", name).readonly());
        }
        Step::Abandon => {
            page.note = "放弃尚未确认完成的发布。共享目录里的存档包会保留。".into();
            confirmation = Some(("确认放弃发布", Emphasis::Warning));
        }
        Step::Abandoned(abandoned) => {
            page.note = if *abandoned {
                "已放弃待处理发布"
            } else {
                "没有待处理发布"
            }
            .into()
        }
        Step::Unlink => {
            page.note = "解除本机游戏与对端的关联，现有存档和接收记录会保留。".into();
            confirmation = Some(("确认解除关联", Emphasis::Warning));
        }
        Step::Unlinked(removed) => {
            page.note = if *removed {
                "已解除同步关联"
            } else {
                "这款游戏尚未关联对端"
            }
            .into()
        }
        Step::Restored => page.note = "对端存档已恢复，本机原有版本已保留".into(),
    }
    if count > PAGE_SIZE {
        page.push(
            button("exchange-previous", "上一页")
                .footer(Nav::Lb, Emphasis::Normal)
                .off(start == 0),
        );
        page.push(
            button("exchange-next", "下一页")
                .footer(Nav::Rb, Emphasis::Normal)
                .off(start + PAGE_SIZE >= count),
        );
    }
    if let Some((title, emphasis)) = confirmation {
        page.style = Style::Confirm;
        page.push(button("exchange-confirm", title).confirm(emphasis));
        page.primary = "exchange-confirm".into();
        page.cursor = "exchange-back".into();
    }
    page.push(
        button(
            "exchange-back",
            if matches!(step, Step::Export(..) | Step::Import(..) | Step::Restore(..))
                || (matches!(step, Step::Working(..)) && view.read_cancel.is_some())
            {
                "取消"
            } else {
                "返回"
            },
        )
        .cancel(),
    );
    page.secondary = "exchange-back".into();
    page
}

fn append_targets<'a>(
    page: &mut Page,
    targets: impl Iterator<Item = &'a wdeck_saves::exchange::Target>,
    start: usize,
) {
    for (index, target) in targets.enumerate() {
        page.path(
            &format!("exchange-path-{}", start + index),
            target.area.label(),
            &target.path,
        );
    }
}
