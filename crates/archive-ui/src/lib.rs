//! Installation-bound player data pages. Session owns launch/transfer admission.
//! File system work runs with the same physical installation lease as launch.
use anyhow::{ensure, Context, Result};
use crossbeam_channel::{Receiver, Sender};
use rusqlite::Connection;
use std::{
    collections::BTreeMap,
    ffi::OsString,
    path::{Path, PathBuf},
};
use uuid::Uuid;
use wdeck_protocol::{
    Emphasis, Field, Page, PatchAction, PatchContent, PatchMode, PatchPicker, PatchRow, PatchTicket,
};
use wdeck_saves::{
    player::{Edit, Report, Source},
    Cancellation, InstallGuard, RootIdentity, SaveBase, SaveRoots, SaveStore,
};

mod shared;
pub use shared::{SharedCandidate, SharedChange};

const WINDOW: usize = 48;
const MAX_JOBS: usize = 4;
const PAGE: usize = 12;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ViewRef {
    pub install: Uuid,
    generation: u64,
}
pub enum Outcome {
    Page(ViewRef, Box<Page>),
    Close(ViewRef),
    SummaryChanged(Uuid),
    SharedRestore {
        owner: ViewRef,
        revision: u64,
        id: Uuid,
        apply: bool,
    },
    Open(ViewRef, PathBuf),
}
#[derive(Clone, PartialEq, Eq)]
struct Binding {
    roots: SaveRoots,
    origin: Option<RootIdentity>,
    position: u64,
}

struct Listing {
    at: PathBuf,
    hidden: bool,
    cursor: usize,
    names: Vec<OsString>,
    identity: RootIdentity,
}
impl Listing {
    fn start(&self) -> usize {
        self.cursor / WINDOW * WINDOW
    }
    fn picker(&self, ticket: PatchTicket) -> PatchPicker {
        let rows = self
            .names
            .iter()
            .skip(self.start())
            .take(WINDOW)
            .map(|name| PatchRow {
                name: name.to_string_lossy().into_owned(),
                directory: true,
                ..Default::default()
            })
            .collect();
        PatchPicker {
            ticket,
            title: "选择存档文件夹".into(),
            subtitle: if self.at.as_os_str().is_empty() {
                "游戏目录".into()
            } else {
                self.at.display().to_string()
            },
            note: "进入文件夹后选择此目录，可重复添加多处。".into(),
            start: self.start(),
            total: self.names.len(),
            cursor: self.cursor,
            content: PatchContent::Rows {
                mode: PatchMode::Target,
                rows,
                current: !self.at.as_os_str().is_empty(),
                hidden: self.hidden,
                select_all: false,
                all_selected: false,
                done: false,
            },
        }
    }
}

struct View {
    owner: ViewRef,
    binding: Option<Binding>,
    revision: u64,
    report: Option<Report>,
    confirm: Option<(String, Edit)>,
    listing: Option<Listing>,
    page: usize,
    running: bool,
    message: &'static str,
    shared: shared::Shared,
}
impl View {
    fn ticket(&self) -> PatchTicket {
        PatchTicket {
            request: self.owner.generation,
            step: self.revision,
            revision: self.revision,
        }
    }
    fn render(&self) -> Page {
        if let Some(page) = self
            .shared
            .page(self.owner, self.revision, self.binding.is_some())
        {
            return page;
        }
        let mut page = self.render_base();
        if self.confirm.is_none() && self.listing.is_none() && !self.running {
            if let Some(field) = self.shared.entry() {
                page.fields.insert(0, field);
            }
        }
        page
    }
    fn render_base(&self) -> Page {
        let mut p = Page::new(format!("saves:{}", self.owner.install), "存档管理");
        p.revision = self.revision;
        if self.binding.is_none() {
            return p
                .note("游戏已卸载，存档留在本机。重新导入并关联原游戏后即可管理。")
                .fields([Field::new("back", "返回").cancel()]);
        }
        if self.running {
            return p
                .note("正在核对存档位置与用量…")
                .fields([Field::new("back", "返回").cancel()]);
        }
        if let Some((label, _)) = &self.confirm {
            p.title = "确认更改存档".into();
            return p.note(label).confirmation(
                Field::new("cancel", "取消"),
                Field::new("confirm", "确认更改"),
                Emphasis::Danger,
            );
        }
        p.note = self.message.into();
        if let Some(list) = &self.listing {
            p.patch = Some(Box::new(list.picker(self.ticket())));
        }
        let Some(data) = &self.report else {
            return p.fields([
                Field::new("retry", "重新检查").action(),
                Field::new("back", "返回").cancel(),
            ]);
        };
        p.push(
            Field::new("usage", "本机存档")
                .note(format!("{} 处 · {} 字节", data.locations.len(), data.bytes))
                .readonly(),
        );
        if data.unprotected {
            p.note = "有未独立保存的进度，卸载前请恢复管理已排除的位置，并核对游戏目录。".into();
        } else if !data.conflicts.is_empty() && self.message.is_empty() {
            p.note = "发现不同的导入存档，游戏优先使用本机进度。请选择要保留的版本。".into();
        }
        for (i, loc) in data
            .locations
            .iter()
            .enumerate()
            .skip(self.page * PAGE)
            .take(PAGE)
        {
            let source = match loc.source {
                Source::Automatic => "自动识别",
                Source::Manual => "手动选择",
                Source::Proton => "Proton 前缀",
                Source::Emulator => "模拟器",
            };
            let sel = &loc.selection;
            let section = format!("{} · {} 字节", source, loc.bytes);
            p.push(
                Field::new(format!("open-{i}"), sel.relative.display().to_string())
                    .section(section)
                    .note(format!("打开目录 · {}", loc.path.display()))
                    .glyph("folder")
                    .action(),
            );
            if data.conflicts.contains(sel) {
                p.push(Field::new(format!("keep-{i}"), "保留本机进度").action());
                p.push(
                    Field::new(format!("use-{i}"), "改用导入存档")
                        .action()
                        .danger(),
                );
            }
            if sel.base == SaveBase::Game {
                let label = if loc.source == Source::Manual {
                    "移除手选位置"
                } else {
                    "排除此位置"
                };
                let mut field = Field::new(format!("exclude-{i}"), label).action();
                if !loc.directory {
                    field = field.note("同目录的单文件存档和关联目录会一起排除或恢复。");
                }
                p.push(field);
            }
        }
        for (i, sel) in data.excluded.iter().enumerate() {
            if (i + data.locations.len()) / PAGE == self.page {
                p.push(
                    Field::new(format!("include-{i}"), "恢复管理")
                        .section("已排除")
                        .note(format!(
                            "{} · 单文件存档按同目录一起恢复",
                            sel.relative.display()
                        ))
                        .action(),
                );
            }
        }
        if self.page > 0 {
            p.push(Field::new("previous", "上一页").action());
        }
        if (self.page + 1) * PAGE < data.locations.len() + data.excluded.len() {
            p.push(Field::new("next", "下一页").action());
        }
        if self
            .binding
            .as_ref()
            .is_some_and(|b| b.roots.emulator.is_none())
        {
            p.push(Field::new("add", "添加存档文件夹").action().glyph("folder"));
            p.push(Field::new("discover", "重新识别").action());
        }
        p.push(Field::new("retry", "刷新用量与位置").action());
        if !data.locations.is_empty() && data.conflicts.is_empty() {
            p.push(Field::new("clear", "删除本地存档").action().danger());
        }
        p
    }
    fn changed(&mut self) -> Vec<Outcome> {
        self.revision += 1;
        vec![Outcome::Page(self.owner, Box::new(self.render()))]
    }
}

enum Job {
    Prepare,
    List(PathBuf, bool),
    Edit(Edit, [u8; 32], Option<RootIdentity>),
}
enum Reply {
    Data(Report),
    Directory(Listing),
}
pub struct WorkerEvent {
    owner: ViewRef,
    result: Result<Reply>,
}
fn execute(root: &Path, id: Uuid, b: Binding, job: Job, cancel: &Cancellation) -> Result<Reply> {
    let store = SaveStore::open(root)?;
    let lock = store.lock_for(id, &b.roots, b.origin.as_ref())?;
    let player = store.player(&lock, &b.roots)?;
    match job {
        Job::Prepare => Ok(Reply::Data(player.prepare(cancel)?)),
        Job::Edit(edit, expected, identity) => {
            if let Edit::Add(path) = &edit {
                ensure!(
                    Some(RootIdentity::capture(&b.roots.game.join(path))?) == identity,
                    "directory changed"
                );
            }
            Ok(Reply::Data(player.edit_checked(edit, expected, cancel)?))
        }
        Job::List(at, hidden) => {
            ensure!(b.roots.emulator.is_none(), "not a game directory");
            let origin = b.origin.context("missing game identity")?;
            let mut dir = origin.open_verified(&b.roots.game)?;
            for part in at.components() {
                let std::path::Component::Normal(name) = part else {
                    anyhow::bail!("invalid folder")
                };
                dir = dir.child(name)?;
            }
            let identity = RootIdentity::from_dir(&dir)?;
            let mut names = vec![];
            for (n, entry) in dir.read_dir()?.enumerate() {
                cancel.check()?;
                ensure!(n < 65536, "directory too large");
                let entry = entry?;
                let name = entry.file_name();
                if entry.file_type()?.is_dir()
                    && (hidden || !name.as_encoded_bytes().starts_with(b"."))
                {
                    names.push(name);
                }
            }
            names.sort_unstable();
            Ok(Reply::Directory(Listing {
                at,
                hidden,
                names,
                identity,
                cursor: 0,
            }))
        }
    }
}
pub struct Archives {
    root: PathBuf,
    serial: u64,
    views: BTreeMap<Uuid, View>,
    jobs: BTreeMap<Uuid, (ViewRef, Cancellation)>,
    tx: Sender<WorkerEvent>,
    rx: Receiver<WorkerEvent>,
}

impl Archives {
    pub fn open(root: PathBuf) -> Result<Self> {
        let (tx, rx) = crossbeam_channel::bounded(MAX_JOBS);
        Ok(Self {
            root,
            serial: 0,
            views: Default::default(),
            jobs: Default::default(),
            tx,
            rx,
        })
    }
    pub fn events(&self) -> &Receiver<WorkerEvent> {
        &self.rx
    }
    pub fn busy(&self) -> bool {
        !self.jobs.is_empty()
    }
    pub fn blocks_switch(&self) -> bool {
        self.busy() || self.views.values().any(|v| v.confirm.is_some())
    }
    pub fn busy_for(&self, id: Uuid) -> bool {
        self.jobs.contains_key(&id)
    }
    pub fn busy_for_repair(&self, id: Uuid) -> bool {
        self.busy_for(id)
            || self
                .views
                .get(&id)
                .is_some_and(|v| v.confirm.is_some() || v.listing.is_some() || v.shared.pending())
    }
    pub fn removal_guard(&self, id: Uuid) -> Result<InstallGuard> {
        ensure!(!self.busy_for_repair(id), "pending save operation");
        SaveStore::open(&self.root)?.lock(id)
    }
    pub fn view_ref(&self, id: Uuid) -> Option<ViewRef> {
        self.views.get(&id).map(|v| v.owner)
    }
    pub fn current_revision(&self, owner: ViewRef, revision: u64) -> bool {
        self.views
            .get(&owner.install)
            .is_some_and(|v| v.owner == owner && v.revision == revision)
    }
    pub fn shared_candidate(&mut self, id: Uuid, candidate: Option<SharedCandidate>, busy: bool) {
        if let Some(view) = self.views.get_mut(&id) {
            if view.shared.update(candidate, busy) {
                view.revision += 1;
            }
        }
    }
    pub fn page(&self, id: Uuid) -> Option<Page> {
        self.views.get(&id).map(View::render)
    }
    pub fn binding_matches(
        &self,
        id: Uuid,
        roots: Option<&SaveRoots>,
        origin: Option<&RootIdentity>,
        position: u64,
    ) -> bool {
        self.views.get(&id).is_some_and(|v| match &v.binding {
            None => roots.is_none(),
            Some(b) => {
                Some(&b.roots) == roots && b.origin.as_ref() == origin && b.position == position
            }
        })
    }
    pub fn view(
        &mut self,
        id: Uuid,
        attached: Option<(SaveRoots, Option<RootIdentity>, u64)>,
        ready: bool,
    ) -> Page {
        let binding = attached.map(|(roots, origin, position)| Binding {
            roots,
            origin,
            position,
        });
        if let Some(v) = self.views.get(&id).filter(|v| v.binding == binding) {
            return v.render();
        }
        self.close_view(id);
        self.serial += 1;
        let owner = ViewRef {
            install: id,
            generation: self.serial,
        };
        let prepare = binding.is_some() && ready;
        self.views.insert(
            id,
            View {
                owner,
                binding,
                revision: 1,
                report: None,
                confirm: None,
                listing: None,
                page: 0,
                running: false,
                shared: shared::Shared::default(),
                message: "退出游戏并完成文件操作后可重新检查存档。",
            },
        );
        if prepare {
            self.start(owner, Job::Prepare);
        }
        self.views[&id].render()
    }
    fn start(&mut self, owner: ViewRef, job: Job) {
        let id = owner.install;
        let view = self.views.get_mut(&id).unwrap();
        let Some(binding) = view.binding.clone() else {
            return;
        };
        view.confirm = None;
        view.listing = None;
        if self.jobs.len() >= MAX_JOBS || self.jobs.contains_key(&id) {
            view.message = "其他存档操作正在进行，请稍后重试";
            return;
        }
        let root = self.root.clone();
        let tx = self.tx.clone();
        let cancel = Cancellation::default();
        self.jobs.insert(id, (owner, cancel.clone()));
        view.running = true;
        if std::thread::Builder::new()
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    execute(&root, id, binding, job, &cancel)
                }))
                .unwrap_or_else(|_| Err(anyhow::anyhow!("worker failed")));
                let _ = tx.send(WorkerEvent { owner, result });
            })
            .is_err()
        {
            self.jobs.remove(&id);
            view.running = false;
            view.message = "无法启动存档操作，请稍后重试";
        }
    }
    /// Invalidate data but keep a parked management instance responsive.
    pub fn after_play(&mut self, id: Uuid) -> Vec<Outcome> {
        self.invalidate_report(id, "游戏已结束，请重新检查最新的存档位置与用量。")
    }
    pub fn after_restore(&mut self, id: Uuid) -> Vec<Outcome> {
        self.invalidate_report(id, "已恢复回传进度，请重新检查最新的存档位置与用量。")
    }
    fn invalidate_report(&mut self, id: Uuid, message: &'static str) -> Vec<Outcome> {
        let Some(view) = self.views.get_mut(&id).filter(|v| !v.running) else {
            return vec![];
        };
        view.report = None;
        view.confirm = None;
        view.listing = None;
        view.shared.back();
        view.message = message;
        view.changed()
    }

    pub fn close_view(&mut self, id: Uuid) {
        self.views.remove(&id);
        if let Some((_, cancel)) = self.jobs.get(&id) {
            cancel.cancel();
        }
    }
    pub fn handle(&mut self, _db: &Connection, event: WorkerEvent) -> Result<Vec<Outcome>> {
        let id = event.owner.install;
        if self
            .jobs
            .get(&id)
            .is_none_or(|(owner, _)| *owner != event.owner)
        {
            return Ok(vec![]);
        }
        self.jobs.remove(&id);
        let mut out = vec![];
        if matches!(event.result, Ok(Reply::Data(_))) {
            out.push(Outcome::SummaryChanged(id));
        }
        if let Some(v) = self.views.get_mut(&id).filter(|v| v.owner == event.owner) {
            v.running = false;
            v.message = "";
            match event.result {
                Ok(Reply::Data(data)) => {
                    v.page = v
                        .page
                        .min((data.locations.len() + data.excluded.len()).saturating_sub(1) / PAGE);
                    v.report = Some(data);
                }
                Ok(Reply::Directory(list)) => v.listing = Some(list),
                Err(error) => {
                    use wdeck_saves::SaveIssue::*;
                    v.report = None;
                    v.message = match wdeck_saves::issue(&error) {
                        Busy => "存档正在使用，请稍后重试。",
                        Limit => "存档文件数量、目录层级或容量超出限制。",
                        Changed => "存档或目录已变化，请重新核对后操作。",
                        NoSpace => "本机空间不足，请释放空间后重试。",
                        RecoveryNeeded => "上次存档操作中断，请核对原目录后重试。",
                        UnsafePath => "位置不安全或与其他存档重叠，请核对目录。",
                        _ => "请检查目录权限、位置变化或重复选择，再重新检查存档。",
                    };
                }
            }
            out.extend(v.changed());
        }
        Ok(out)
    }
    pub fn back(&mut self, owner: ViewRef) -> Vec<Outcome> {
        let Some(v) = self
            .views
            .get_mut(&owner.install)
            .filter(|v| v.owner == owner)
        else {
            return vec![];
        };
        if v.shared.back() || v.confirm.take().is_some() || v.listing.take().is_some() {
            return v.changed();
        }
        vec![Outcome::Close(owner)]
    }
    pub fn edit(
        &mut self,
        owner: ViewRef,
        revision: u64,
        key: &str,
        value: String,
    ) -> Result<Vec<Outcome>> {
        let id = owner.install;
        let Some(v) = self
            .views
            .get_mut(&id)
            .filter(|v| v.owner == owner && v.revision == revision && v.listing.is_none())
        else {
            return Ok(vec![]);
        };
        if !v.render().accepts(revision, key, &value) {
            return Ok(vec![]);
        }
        if key.starts_with("shared-") {
            if let Some(outcome) = v.shared.edit(owner, revision, key) {
                return Ok(vec![outcome]);
            }
            return Ok(v.changed());
        }
        if matches!(key, "cancel" | "back") {
            return Ok(self.back(owner));
        }
        if v.running {
            return Ok(vec![]);
        }
        let job = if key == "retry" {
            Job::Prepare
        } else {
            let Some(data) = &v.report else {
                return Ok(vec![]);
            };
            let expected = data.revision;
            match key {
                "next" => {
                    v.page += 1;
                    return Ok(v.changed());
                }
                "previous" => {
                    v.page = v.page.saturating_sub(1);
                    return Ok(v.changed());
                }
                "add" => Job::List(PathBuf::new(), false),
                "discover" => Job::Edit(Edit::Rediscover, expected, None),
                _ if key.starts_with("include-") => {
                    let Some(sel) = key[8..]
                        .parse::<usize>()
                        .ok()
                        .and_then(|i| data.excluded.get(i))
                    else {
                        return Ok(vec![]);
                    };
                    Job::Edit(Edit::Include(sel.clone()), expected, None)
                }
                "clear" => {
                    v.confirm=Some((format!("将删除此游戏的本机进度（{} 字节），无法撤销。游戏本体与原始来源将保留。",data.bytes),Edit::Clear(expected)));
                    return Ok(v.changed());
                }
                "confirm" => {
                    let Some((_, edit)) = v.confirm.take() else {
                        return Ok(vec![]);
                    };
                    Job::Edit(edit, expected, None)
                }
                _ => {
                    let Some((action, i)) = key.split_once('-') else {
                        return Ok(vec![]);
                    };
                    let Some(loc) = i.parse::<usize>().ok().and_then(|i| data.locations.get(i))
                    else {
                        return Ok(vec![]);
                    };
                    let sel = loc.selection.clone();
                    match action {
                        "open" => {
                            let path = if loc.directory {
                                loc.path.clone()
                            } else {
                                loc.path.parent().context("missing directory")?.to_owned()
                            };
                            return Ok(vec![Outcome::Open(owner, path)]);
                        }
                        "exclude" => {
                            let mut label = format!("停止管理 {}？", sel.relative.display());
                            if !loc.directory {
                                label.push_str("同目录的其他单文件存档和关联目录会一起排除。");
                            } else if data.locations.iter().any(|v| {
                                !v.directory
                                    && v.selection.base == sel.base
                                    && v.selection.relative.parent() == sel.relative.parent()
                            }) {
                                label.push_str("若此目录属于单文件存档组，会同时排除整组。");
                            }
                            label.push_str("独立进度会保留，下次启动会使用游戏目录中的文件。");
                            let edit = if loc.source == Source::Manual {
                                Edit::Remove(sel.relative)
                            } else {
                                Edit::Exclude(sel.relative)
                            };
                            v.confirm = Some((label, edit));
                            return Ok(v.changed());
                        }
                        "keep" => Job::Edit(Edit::KeepLocal(sel), expected, None),
                        "use" => {
                            v.confirm = Some((
                                format!(
                                    "用导入存档覆盖 {} 的本机进度，无法撤销。",
                                    sel.relative.display()
                                ),
                                Edit::UseImported(sel),
                            ));
                            return Ok(v.changed());
                        }
                        _ => return Ok(vec![]),
                    }
                }
            }
        };
        self.start(owner, job);
        Ok(self.views.get_mut(&id).unwrap().changed())
    }
    pub fn picker_ticket(&self, owner: ViewRef) -> Option<PatchTicket> {
        self.views
            .get(&owner.install)
            .filter(|v| v.owner == owner && v.listing.is_some())
            .map(View::ticket)
    }
    pub fn pick(
        &mut self,
        owner: ViewRef,
        ticket: PatchTicket,
        action: PatchAction,
    ) -> Vec<Outcome> {
        if self.picker_ticket(owner) != Some(ticket) {
            return vec![];
        }
        let v = self.views.get_mut(&owner.install).unwrap();
        let list = v.listing.as_mut().unwrap();
        let job = match action {
            PatchAction::Open(i)
                if (list.start()..list.start() + WINDOW).contains(&i) && i < list.names.len() =>
            {
                Job::List(list.at.join(&list.names[i]), list.hidden)
            }
            PatchAction::Page(i) if i < list.names.len() => {
                list.cursor = i;
                return v.changed();
            }
            PatchAction::Hidden(hidden) => Job::List(list.at.clone(), hidden),
            PatchAction::Back if !list.at.as_os_str().is_empty() => {
                list.at.pop();
                Job::List(list.at.clone(), list.hidden)
            }
            PatchAction::Cancel | PatchAction::Back => return self.back(owner),
            PatchAction::Current if !list.at.as_os_str().is_empty() => Job::Edit(
                Edit::Add(list.at.clone()),
                v.report.as_ref().unwrap().revision,
                Some(list.identity.clone()),
            ),
            _ => return vec![],
        };
        self.start(owner, job);
        self.views.get_mut(&owner.install).unwrap().changed()
    }
}
