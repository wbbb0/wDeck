//! Rebind a local record after verifying the existing installation. Repair
//! never moves files or registers a new installation.

use super::*;
use crate::{db::Record, pages::View};
use std::{
    fs::File,
    io::Read,
    os::unix::fs::MetadataExt,
    path::{Component, Path},
};
use uuid::Uuid;
use wdeck_saves::{InstallGuard, SaveStore};
use wdeck_storage::{
    fs::{Dir, Stamp},
    Cancellation, PathWatch, RootIdentity,
};

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Kind {
    Entry,
    Relocate,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::Entry => "更换启动程序",
            Self::Relocate => "重新定位游戏目录",
        }
    }

    fn picker(self) -> Pick {
        let ticket = Uuid::new_v4().as_u128() as u64;
        match self {
            Self::Entry => Pick::RepairEntry(ticket),
            Self::Relocate => Pick::RepairDirectory(ticket),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Change {
    root: PathBuf,
    entry: PathBuf,
}

impl Change {
    fn from_selection(record: &Record, kind: Kind, selection: PickedPath) -> Result<Self> {
        let install = &record.install;
        let previous_entry = relative_entry(record)?;
        let change = match kind {
            Kind::Entry => {
                ensure!(!selection.directory, "请选择启动文件");
                Self {
                    root: install.root.clone(),
                    entry: selection.path,
                }
            }
            Kind::Relocate => {
                ensure!(selection.directory, "请选择原游戏目录的新位置");
                Self {
                    entry: selection.path.join(previous_entry),
                    root: selection.path,
                }
            }
        };
        change.relative()?;
        ensure!(
            change.root != install.root || change.relative()? != previous_entry,
            "所选路径与现有记录相同"
        );
        ensure!(
            change.root.is_absolute() && change.root.file_name().is_some(),
            "请选择本地游戏目录"
        );
        Ok(change)
    }

    fn apply(&self, current: &mut Record) -> Result<()> {
        if current.install.root != self.root {
            // A manually re-located tree is not an authorization to manage its
            // new parent, even when the path looks like a category directory.
            current.install.managed = None;
        }
        // A prepared pack and its approval are bound to this exact entry, even
        // when both files live in one directory and report the same platform ID.
        if current.install.root != self.root || current.install.runner.platform().is_some() {
            current.install.position_version = current
                .install
                .position_version
                .checked_add(1)
                .context("位置版本已失效")?;
        }
        current.install.root = self.root.clone();
        current.install.entry = self.relative()?.to_path_buf();
        Ok(())
    }

    fn relative(&self) -> Result<&Path> {
        let relative = self
            .entry
            .strip_prefix(&self.root)
            .context("启动程序必须位于游戏目录内")?;
        ensure!(normal_relative(relative), "启动程序路径无效");
        Ok(relative)
    }
}

fn relative_entry(record: &Record) -> Result<&Path> {
    record
        .install
        .relative_entry()
        .context("原启动程序路径无效")
}

fn normal_relative(path: &Path) -> bool {
    path.to_str().is_some_and(|text| {
        !text.is_empty()
            && text.len() <= 4095
            && !text.contains('\0')
            && text.split('/').all(|part| !matches!(part, "" | "." | ".."))
    }) && path
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Scope {
    protected: Vec<PathBuf>,
    directory_install: bool,
}

fn directory_install(db: &rusqlite::Connection, record: &Record) -> Result<bool> {
    let Some(origin) = record.install.origin.as_ref() else {
        return Ok(false);
    };
    db::directory_registration(db, record.install.id, origin)
}

fn validate_change(original: &Record, change: &Change, directory_install: bool) -> Result<()> {
    let install = &original.install;
    ensure!(
        original.steam.is_none() && !original.hidden && install.runner != Runner::Steam,
        "仅可修复库中可见的本地游戏"
    );
    let previous_entry = relative_entry(original)?;
    if change.root != install.root {
        ensure!(
            change.relative()? == previous_entry,
            "重新定位必须保留相对启动路径"
        );
        ensure!(
            !wdeck_storage::lexical_overlap(&change.root, &install.root),
            "新旧目录不能相互包含"
        );
    } else {
        ensure!(
            directory_install || change.relative()? == previous_entry,
            "此游戏按单文件登记，或缺少目录登记证明，不能改选其他文件"
        );
    }
    Ok(())
}

pub(super) fn compatible_entry(
    mut file: &File,
    path: &Path,
    install: &wdeck_workflow::Installation,
) -> Result<()> {
    let runner = install.runner;
    if let Runner::Emulated(PlatformId::Switch2) = runner {
        ensure!(
            wdeck_storage::EntryKind::from_name(path) == Some(wdeck_storage::EntryKind::Nup)
                && Some(wdeck_metadata::nup_title_id(file).context("无法核验 NUP 本体")?)
                    == install.native_id,
            "所选文件与原游戏的本体 ID 不一致，请作为新游戏导入"
        );
        return Ok(());
    }
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default();
    if runner == Runner::Proton {
        ensure!(
            ext.eq_ignore_ascii_case("exe") && wdeck_launcher::windows_executable(file),
            "启动文件必须是 Proton 可启动的 x86 或 x64 Windows 程序"
        );
        return Ok(());
    }
    let mut header = [0; 4];
    file.read_exact(&mut header).context("无法读取启动文件头")?;
    let compatible = match runner {
        Runner::Java => ext.eq_ignore_ascii_case("jar") && header == *b"PK\x03\x04",
        Runner::Native => {
            file.metadata()?.mode() & 0o111 != 0
                && (header.starts_with(b"#!") || header == *b"\x7fELF")
        }
        Runner::Steam | Runner::Proton | Runner::Emulated(_) => false,
    };
    ensure!(compatible, "启动文件与当前运行器不兼容");
    Ok(())
}

pub(super) fn working_path(setup: &str, relative_entry: &Path) -> Result<PathBuf> {
    let source = if setup.is_empty() {
        relative_entry.parent().unwrap_or(Path::new(""))
    } else {
        Path::new(setup)
    };
    let mut path = PathBuf::new();
    for part in source.components() {
        match part {
            Component::Normal(part) => path.push(part),
            Component::CurDir => {}
            _ => anyhow::bail!("工作目录必须位于游戏目录内"),
        }
    }
    Ok(path)
}

pub(super) fn working_dir(root: &Dir, path: &Path) -> Result<Dir> {
    let mut current = root.clone_handle()?;
    for part in path.components() {
        current = current.child(part.as_os_str()).context("工作目录不可用")?;
    }
    Ok(current)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Evidence {
    root: Stamp,
    entry: Stamp,
    cwd: Stamp,
}

struct Verified {
    evidence: Evidence,
    at: Instant,
    watch: PathWatch,
    _guard: InstallGuard,
    _root: Dir,
    _entry: File,
    _cwd: Dir,
}

fn old_location_clear(path: &Path) -> Result<()> {
    match RootIdentity::capture(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        _ => anyhow::bail!("原目录仍被占用，或原位置无法核对"),
    }
}

pub(crate) const INVALID_SAVES: &str =
    "存档位置与新安装不兼容。请检查存档目录，选择位于存档目录外的启动程序。";
pub(crate) const INVALID_PROJECTION: &str =
    "无法安全映射存档。请检查游戏目录中的链接、特殊文件和同级文件数量，或选择其他安装。";

/// Shared by reattachment, relocation and executable replacement. Keep the
/// installation lock and the resulting watch alive through the SQLite commit.
pub(crate) fn installation_watch(
    player: &wdeck_saves::player::Player<'_>,
    candidate: &Record,
    roots: &wdeck_saves::SaveRoots,
    extra: &[&Path],
    cancel: &Cancellation,
) -> Result<PathWatch> {
    let install = &candidate.install;
    let relative = install.relative_entry()?;
    let entry = install.root.join(relative);
    let cwd = working_path(&candidate.options.working_dir, relative)?;
    let working = if cwd.as_os_str().is_empty() {
        install.root.clone()
    } else {
        install.root.join(cwd)
    };
    let preview = player.preview_attachment(cancel).context(INVALID_SAVES)?;
    let mut watched = extra.to_vec();
    watched.extend([entry.as_path(), working.as_path()]);
    let mut parents = std::collections::BTreeSet::from([
        install.root.as_path(),
        entry.parent().context(INVALID_SAVES)?,
    ]);
    for bind in &preview.binds {
        ensure!(
            !entry.starts_with(&bind.target) && !working.starts_with(&bind.target),
            INVALID_SAVES
        );
        watched.extend([bind.target.as_path(), bind.source.as_path()]);
        if !bind.directory {
            parents.extend([
                bind.source.parent().context(INVALID_SAVES)?,
                bind.target.parent().context(INVALID_SAVES)?,
            ]);
        }
    }
    let mut watch = PathWatch::new(&watched).context(INVALID_PROJECTION)?;
    for parent in parents {
        if parent.try_exists().context(INVALID_PROJECTION)? {
            watch.watch_children(parent).context(INVALID_PROJECTION)?;
        }
    }
    cancel.check()?;
    crate::run::preview_projection(install.id, roots, &preview, crate::run::owned_game(install))
        .context(INVALID_PROJECTION)?;
    cancel.check()?;
    Ok(watch)
}

fn verify(
    paths: &Paths,
    original: &Record,
    change: &Change,
    scope: &Scope,
    cancel: &Cancellation,
) -> Result<Verified> {
    cancel.check()?;
    validate_change(original, change, scope.directory_install)?;
    let install = &original.install;
    let origin = install
        .origin
        .as_ref()
        .context("缺少原安装身份，无法安全修复")?;
    if change.root != install.root {
        ensure!(
            origin.supports_relocation(),
            "存储卷未提供足够的目录身份，无法安全重新定位"
        );
        old_location_clear(&install.root)?;
    }
    let directory = origin
        .open_verified(&change.root)
        .context("无法核实所选目录是原安装")?;
    let metadata = directory.metadata()?;
    ensure!(
        metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o022 == 0,
        "目录必须由当前用户独占管理"
    );
    let file = wdeck_storage::open_installed_entry(&change.root, origin, &change.entry)
        .context("启动文件不可用，或通过链接、挂载点离开了游戏目录")?;
    let entry_stamp = Stamp::of(&file.metadata()?);
    compatible_entry(&file, &change.entry, install)?;
    let relative_cwd = working_path(&original.options.working_dir, change.relative()?)?;
    let cwd = working_dir(&directory, &relative_cwd)?;

    let mut next = original.clone();
    change.apply(&mut next)?;
    let roots = next.roots(paths);
    let store = SaveStore::open(&paths.saves).context("无法打开存档库")?;
    let guard = store
        .lock_for(install.id, &roots, Some(origin))
        .context("游戏或存档目录正在使用，或位置已变化")?;
    let mut targets = vec![change.root.clone()];
    if change.root != install.root {
        targets.push(install.root.clone());
    }
    wdeck_storage::check_disjoint(&targets, &scope.protected, cancel)
        .context("所选位置与库、受保护目录或在途任务重叠")?;

    let evidence = Evidence {
        root: Stamp::of(&metadata),
        entry: entry_stamp,
        cwd: Stamp::of(&cwd.metadata()?),
    };
    let watch = installation_watch(
        &store.player(&guard, &roots)?,
        &next,
        &roots,
        &[&change.root, &install.root],
        cancel,
    )?;
    // Slow protection and archive checks may have outlived the candidate.
    let root_now = origin
        .open_verified(&change.root)
        .context("核对期间游戏目录已变化")?;
    let file_now = wdeck_storage::open_installed_entry(&change.root, origin, &change.entry)
        .context("核对期间启动文件已变化")?;
    let cwd_now = working_dir(&root_now, &relative_cwd)?;
    if change.root != install.root {
        old_location_clear(&install.root)?;
    }
    ensure!(
        evidence
            == (Evidence {
                root: Stamp::of(&root_now.metadata()?),
                entry: Stamp::of(&file_now.metadata()?),
                cwd: Stamp::of(&cwd_now.metadata()?),
            }),
        "核对期间目录或文件已变化，请重试"
    );
    cancel.check()?;
    watch.check().context("核对期间目录或文件已变化，请重试")?;
    Ok(Verified {
        evidence,
        at: Instant::now(),
        watch,
        _guard: guard,
        _root: root_now,
        _entry: file_now,
        _cwd: cwd_now,
    })
}

fn commit(
    db: &rusqlite::Connection,
    original: &Record,
    change: &Change,
    scope: &Scope,
    shown: Evidence,
    verified: Verified,
) -> Result<()> {
    ensure!(
        shown == verified.evidence,
        "确认期间文件或目录已变化，请重新核对"
    );
    let tx = db.unchecked_transaction()?;
    let mut current = db::get(&tx, &original.id())?.context("原安装记录已移除")?;
    ensure!(&current == original, "原安装记录已变化，请返回游戏详情");
    ensure!(
        !scope.directory_install || directory_install(&tx, original)?,
        "安装范围已变化，请重新核对"
    );
    validate_change(&current, change, scope.directory_install)?;
    for other in db::list(&tx)?
        .into_iter()
        .filter(|other| other.install.id != current.install.id)
    {
        ensure!(
            !wdeck_storage::lexical_overlap(&other.install.root, &change.root)
                && other.install.origin != current.install.origin,
            "另一项安装已占用所选目录"
        );
    }
    change.apply(&mut current)?;
    db::save(&tx, &current)?;
    ensure!(
        verified.at.elapsed() < Duration::from_secs(2),
        "目录核对已过期，请重新核对"
    );
    verified
        .watch
        .check()
        .context("确认期间文件或目录已变化，请重新核对")?;
    tx.commit()?;
    drop(verified);
    Ok(())
}

struct Preview {
    change: Change,
    scope: Scope,
    evidence: Evidence,
}

enum Stage {
    Choose,
    Selected(Change),
    Checking,
    Ready(Box<Preview>),
    Applying,
    Error(String),
}

struct Draft {
    id: Uuid,
    owner: Role,
    client: Option<u64>,
    kind: Kind,
    record: Record,
    picker: Option<Pick>,
    stage: Stage,
}

impl Draft {
    fn belongs_to(&self, owner: Role, client: Option<u64>, install: Uuid) -> bool {
        self.owner == owner && self.client == client && self.record.install.id == install
    }
}

struct Worker {
    draft: Uuid,
    install: Uuid,
    request: Uuid,
    cancel: Cancellation,
}

pub(super) struct State {
    drafts: HashMap<Uuid, Draft>,
    worker: Option<Worker>,
    send: Sender<Completion>,
    pub(super) receive: Receiver<Completion>,
}

impl State {
    pub(super) fn running(&self) -> bool {
        self.worker.is_some()
    }

    pub(super) fn blocks_switch(&self) -> bool {
        self.running() || !self.drafts.is_empty()
    }

    fn blocks(&self, install: Uuid) -> bool {
        self.worker
            .as_ref()
            .is_some_and(|worker| worker.install == install)
            || self.drafts.values().any(|draft| {
                draft.record.install.id == install
                    && matches!(
                        draft.stage,
                        Stage::Checking | Stage::Ready(_) | Stage::Applying
                    )
            })
    }

    fn cancel(&self, id: Uuid) {
        if let Some(worker) = self.worker.as_ref().filter(|worker| worker.draft == id) {
            worker.cancel.cancel();
        }
    }

    pub(super) fn covered(&mut self, id: Uuid) {
        // A read may finish in the background. An approval must not survive
        // navigation away and back, even inside the same focused window.
        if let Some(draft) = self.drafts.get_mut(&id) {
            if matches!(draft.stage, Stage::Applying) {
                draft.stage = Stage::Error("已离开修复页面，请重新核对".into());
                self.cancel(id);
            }
        }
    }

    fn accept_completion(&mut self, id: Uuid, request: Uuid) -> bool {
        if self
            .worker
            .as_ref()
            .is_none_or(|worker| worker.draft != id || worker.request != request)
        {
            return false;
        }
        self.worker
            .take()
            .is_some_and(|worker| !worker.cancel.is_cancelled())
    }
}

impl Default for State {
    fn default() -> Self {
        let (send, receive) = bounded(1);
        Self {
            drafts: HashMap::new(),
            worker: None,
            send,
            receive,
        }
    }
}

pub(super) struct Completion {
    id: Uuid,
    request: Uuid,
    epoch: u64,
    change: Change,
    scope: Scope,
    shown: Option<Evidence>,
    result: Result<Verified>,
}

impl Draft {
    fn page(&self) -> Page {
        let mut page = Page::new(format!("repair.{}", self.id), self.kind.label())
            .note(&self.record.install.name);
        let installation = &self.record.install;
        page.path("old-root", "原游戏目录", &installation.root);
        page.path(
            "old-entry",
            "原启动程序",
            relative_entry(&self.record).unwrap_or(&installation.entry),
        );
        match &self.stage {
            Stage::Checking | Stage::Applying => {
                page.push(Field::new("checking", "正在核对目录、占用和存档").readonly());
            }
            Stage::Ready(preview) => {
                page.style = Style::Confirm;
                if preview.change.root != installation.root {
                    page.path("new-root", "新游戏目录", &preview.change.root);
                }
                let entry = preview.change.relative().unwrap_or(&preview.change.entry);
                page.path("new-entry", "新相对启动路径", entry);
                let new_dir = entry
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new("."));
                let working = &self.record.options.working_dir;
                let cwd = if working.is_empty() {
                    new_dir
                } else {
                    Path::new(working)
                };
                page.path("working", "相对工作目录", cwd);
                page.push(
                    Field::new("runner", "运行器")
                        .value(match installation.runner {
                            Runner::Proton => "Proton",
                            Runner::Java => "Java",
                            Runner::Native => "原生",
                            Runner::Steam => "Steam",
                            Runner::Emulated(platform) => platform.runner_name(),
                        })
                        .readonly(),
                );
                page.push(
                    Field::new("saves", "存档范围")
                        .note("保留此安装的本机存档和运行环境")
                        .readonly(),
                );
                if installation.runner.platform().is_none() {
                    page.path("discovery", "便携存档探测 · 入口目录", new_dir);
                }
                page.push(Field::new("apply", "确认修复").confirm(Emphasis::Primary));
                page.primary = "apply".into();
            }
            Stage::Error(error) => {
                page.push(Field::new("error", "无法修复").note(error).readonly())
            }
            Stage::Selected(change) => {
                page.path("new-entry", "待核对启动程序", &change.entry);
                page.push(Field::new("check", "核对选择").action());
            }
            Stage::Choose => {}
        }
        if !matches!(&self.stage, Stage::Checking | Stage::Applying) {
            page.push(
                Field::new(
                    "choose",
                    if self.kind == Kind::Entry {
                        "选择启动文件"
                    } else {
                        "选择新位置"
                    },
                )
                .action(),
            );
        }
        page.push(Field::new("back", "取消").cancel());
        page.secondary = "back".into();
        page
    }
}

impl Core {
    pub(super) fn repairing(&self, id: Uuid) -> bool {
        self.repair.blocks(id)
    }

    fn repair_draft(&self, id: Uuid) -> Option<&Draft> {
        self.repair
            .drafts
            .get(&id)
            .filter(|draft| draft.client == self.ui.epoch(draft.owner))
    }

    pub(super) fn repair_install(&self, role: Role, id: Uuid) -> Option<Uuid> {
        let draft = self.repair_draft(id)?;
        (draft.owner == role).then_some(draft.record.install.id)
    }

    fn refresh_repair(&mut self, id: Uuid) -> Result<()> {
        let Some(role) = self.repair_draft(id).map(|draft| draft.owner) else {
            return Ok(());
        };
        if self.pages.view(role) == Some(View::Repair(id)) {
            self.render_page(role)?;
        }
        Ok(())
    }

    fn repair_scope(&self, original: &Record, check_entry_scope: bool) -> Result<Scope> {
        ensure!(
            !self.disk.blocks(original.install.id)
                && !self.transfers.blocks(original.install.id)
                && !self.patch_reserves(original),
            "请先完成存储管理操作"
        );
        let id = original.id();
        ensure!(
            db::get(&self.db, &id)?.as_ref() == Some(original),
            "原安装记录已变化，请返回游戏详情"
        );
        ensure!(
            !self.tasks.present(&id)
                && !self.preparing_game(original.install.id)
                && !self.pending_launch.contains_key(&id)
                && !self.dispatched.contains(&id),
            "请先退出游戏"
        );
        ensure!(
            !self.pending_player.contains_key(&id)
                && !self.archives.busy_for_repair(original.install.id),
            "请先完成此游戏的存档操作"
        );
        ensure!(
            !self.workflow.editing(&original.install.id)
                && !self.workflow.reserves_install(&original.install),
            "请先完成导入器中的任务或未决操作"
        );
        let mut protected = self.workflow.repair_protected_paths(&original.install);
        protected.sort_unstable();
        protected.dedup();
        Ok(Scope {
            protected,
            directory_install: check_entry_scope && directory_install(&self.db, original)?,
        })
    }

    pub(super) fn start_repair(&mut self, role: Role, record: Record, kind: Kind) -> Result<()> {
        ensure!(
            role == pages::GAME && self.management_install(role) == Some(record.install.id),
            "游戏管理窗口已变化"
        );
        ensure!(
            record.steam.is_none() && !record.hidden && record.install.runner != Runner::Steam,
            "仅可修复库中可见的本地游戏"
        );
        if let Some(id) = self
            .repair
            .drafts
            .values()
            .find(|draft| draft.belongs_to(role, self.ui.epoch(role), record.install.id))
            .map(|draft| draft.id)
        {
            return self.push(role, View::Repair(id));
        }
        let id = Uuid::new_v4();
        let stage = match self.repair_scope(&record, kind == Kind::Entry) {
            Ok(scope) if kind == Kind::Entry && !scope.directory_install => {
                Stage::Error("此游戏按单文件登记，或缺少目录登记证明，不能改选其他文件".into())
            }
            Ok(_) => Stage::Choose,
            Err(error) => Stage::Error(error.to_string()),
        };
        self.repair.drafts.insert(
            id,
            Draft {
                id,
                owner: role,
                client: self.ui.epoch(role),
                kind,
                record,
                picker: None,
                stage,
            },
        );
        if let Err(error) = self.push(role, View::Repair(id)) {
            self.release_repair(id);
            return Err(error);
        }
        Ok(())
    }

    pub(super) fn repair_page(&self, id: Uuid) -> Page {
        self.repair_draft(id).map(Draft::page).unwrap_or_else(|| {
            Page::new("repair.expired", "修复已失效").fields([Field::new("back", "返回").cancel()])
        })
    }

    pub(super) fn release_repair(&mut self, id: Uuid) {
        if self.repair.drafts.remove(&id).is_some() {
            self.repair.cancel(id);
        }
    }

    pub(super) fn repair_back(&mut self, id: Uuid) -> Result<()> {
        let Some(role) = self.repair.drafts.get(&id).map(|draft| draft.owner) else {
            return Ok(());
        };
        if self.pages.view(role) == Some(View::Repair(id)) {
            self.pop_back(role)?;
        }
        Ok(())
    }

    pub(super) fn repair_field(&mut self, id: Uuid, key: &str) -> Result<()> {
        if key == "back" {
            return self.repair_back(id);
        }
        let Some(draft) = self.repair_draft(id) else {
            return Ok(());
        };
        let role = draft.owner;
        if self.pages.view(role) != Some(View::Repair(id))
            || self.management_install(role) != Some(draft.record.install.id)
        {
            return Ok(());
        }
        match key {
            "choose" => {
                let scope = self.repair_scope(&draft.record, draft.kind == Kind::Entry);
                let draft = self.repair.drafts.get_mut(&id).unwrap();
                match scope {
                    Ok(scope) if draft.kind != Kind::Entry || scope.directory_install => {}
                    error => {
                        draft.stage = Stage::Error(error.err().map_or_else(
                            || "此游戏只允许使用原启动文件".into(),
                            |err| err.to_string(),
                        ));
                        return self.render_page(role);
                    }
                }
                let purpose = draft.picker.unwrap_or_else(|| draft.kind.picker());
                let path = if draft.kind == Kind::Entry {
                    draft.record.install.root.clone()
                } else {
                    PathBuf::new()
                };
                draft.stage = Stage::Choose;
                draft.picker = Some(purpose);
                self.render_page(role)?;
                self.request_file_pick(
                    role,
                    file_requests::Step::Repair { draft: id, purpose },
                    path,
                )
            }
            "check" => {
                let Stage::Selected(change) = &draft.stage else {
                    return Ok(());
                };
                self.queue_repair(id, change.clone(), None)
            }
            "apply" => {
                let Stage::Ready(ref preview) = draft.stage else {
                    return Ok(());
                };
                let change = preview.change.clone();
                let shown = Some((preview.scope.clone(), preview.evidence));
                self.queue_repair(id, change, shown)
            }
            _ => Ok(()),
        }
    }

    pub(crate) fn repair_picker_owner(&self, purpose: Pick) -> Option<(Uuid, Uuid)> {
        self.repair
            .drafts
            .values()
            .find(|draft| {
                draft.client == self.ui.epoch(draft.owner) && draft.picker == Some(purpose)
            })
            .map(|draft| (draft.id, draft.record.install.id))
    }

    pub(super) fn repair_selection(
        &mut self,
        id: Uuid,
        purpose: Pick,
        selection: Option<PickedPath>,
    ) -> Result<()> {
        let Some(draft) = self
            .repair_draft(id)
            .filter(|draft| draft.picker == Some(purpose))
        else {
            return Ok(());
        };
        let change =
            selection.map(|selection| Change::from_selection(&draft.record, draft.kind, selection));
        self.repair.drafts.get_mut(&id).unwrap().picker = None;
        match change {
            Some(Ok(change)) => self.queue_repair(id, change, None)?,
            Some(Err(error)) => self.repair_error(id, error)?,
            None => self.refresh_repair(id)?,
        }
        Ok(())
    }

    fn repair_error(&mut self, id: Uuid, error: anyhow::Error) -> Result<()> {
        if let Some(draft) = self.repair.drafts.get_mut(&id) {
            draft.stage = Stage::Error(error.to_string());
        }
        self.refresh_repair(id)
    }

    fn queue_repair(
        &mut self,
        id: Uuid,
        change: Change,
        shown: Option<(Scope, Evidence)>,
    ) -> Result<()> {
        let Some(draft) = self.repair_draft(id) else {
            return Ok(());
        };
        let original = draft.record.clone();
        let scope = match self.repair_scope(&original, draft.kind == Kind::Entry) {
            Ok(scope) => scope,
            Err(error) => return self.repair_error(id, error),
        };
        if shown
            .as_ref()
            .is_some_and(|(expected, _)| expected != &scope)
        {
            return self.repair_error(id, anyhow::anyhow!("保护范围或存档策略已变化，请重新核对"));
        }
        if self.repair.worker.is_some() {
            if shown.is_none() {
                self.repair.drafts.get_mut(&id).unwrap().stage = Stage::Selected(change);
                self.refresh_repair(id)?;
            }
            self.inform("正在完成上一次检查，请稍后重试");
            return Ok(());
        }
        let shown = shown.map(|(_, evidence)| evidence);
        let stage = if shown.is_some() {
            Stage::Applying
        } else {
            Stage::Checking
        };
        let paths = self.paths.clone();
        let send = self.repair.send.clone();
        let cancel = Cancellation::default();
        let worker_cancel = cancel.clone();
        let request = Uuid::new_v4();
        let install = original.install.id;
        let epoch = self.focus.epoch;
        if std::thread::Builder::new()
            .name("wdeck-repair".into())
            .spawn(move || {
                let result = verify(&paths, &original, &change, &scope, &worker_cancel);
                let _ = send.send(Completion {
                    id,
                    request,
                    epoch,
                    change,
                    scope,
                    shown,
                    result,
                });
            })
            .is_err()
        {
            return self.repair_error(id, anyhow::anyhow!("无法启动目录检查，请重试"));
        }
        self.repair.drafts.get_mut(&id).unwrap().stage = stage;
        self.repair.worker = Some(Worker {
            draft: id,
            install,
            request,
            cancel,
        });
        self.refresh_repair(id)
    }

    pub(super) fn repair_complete(&mut self, completion: Completion) -> Result<()> {
        let Completion {
            id,
            request,
            epoch,
            change,
            scope,
            shown,
            result,
        } = completion;
        if !self.repair.accept_completion(id, request) {
            return Ok(());
        }
        let Some(draft) = self.repair_draft(id) else {
            self.release_repair(id);
            return Ok(());
        };
        let role = draft.owner;
        let original = draft.record.clone();
        let fresh = self.repair_scope(&original, draft.kind == Kind::Entry);
        match fresh {
            Ok(fresh) if fresh == scope => {}
            Ok(_) => {
                return self
                    .repair_error(id, anyhow::anyhow!("保护范围或存档策略已变化，请重新核对"))
            }
            Err(error) => return self.repair_error(id, error),
        }
        let verified = match result {
            Ok(verified) => verified,
            Err(error) => return self.repair_error(id, error),
        };
        if let Some(shown) = shown {
            if !self.accepts_page_reply(role, epoch)
                || self.pages.view(role) != Some(View::Repair(id))
                || self.management_install(role) != Some(original.install.id)
            {
                return self
                    .repair_error(id, anyhow::anyhow!("确认时游戏详情已离开前台，请重新核对"));
            }
            if !self.admit_task() {
                return self.repair_error(id, anyhow::anyhow!("系统正忙，请稍后重新核对"));
            }
            if let Err(error) = commit(&self.db, &original, &change, &scope, shown, verified) {
                return self.repair_error(id, error);
            }
            self.reload()?;
            self.inform("已更新安装记录");
            self.repair_back(id)
        } else {
            self.repair.drafts.get_mut(&id).unwrap().stage = Stage::Ready(Box::new(Preview {
                change,
                scope,
                evidence: verified.evidence,
            }));
            drop(verified);
            self.refresh_repair(id)
        }
    }
}
