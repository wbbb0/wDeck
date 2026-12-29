//! Session-owned migration of one registered installation across local volumes.
use super::*;
use crate::{
    db::Record,
    pages::{View, STORAGE},
};
use rusqlite::{params, Transaction};
use serde::{Deserialize, Serialize};
use std::{
    cell::Cell,
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use std::{ffi::OsStr, os::fd::AsRawFd, path::Path};
use uuid::Uuid;
use wdeck_archive_ui::Policy;
use wdeck_saves::InstallGuard;
use wdeck_storage::file_actions::{
    self as files,
    transfer::{self as storage, CategoryApproval, MoveRequest, OldCopy, PublishedMove},
    Intent, Phase,
};
use wdeck_storage::{Cancellation, Issue, PathWatch, Progress, WorkOptions};
use wdeck_workflow::{Installation, ManagedRoot};

const LIMIT: usize = 32;
pub(super) const NAME_LIMIT: usize = 180;
const HISTORY: usize = 64;
const MAX_RECORD: usize = 256 * 1024;
const CONTROL_TIMEOUT: Duration = Duration::from_secs(12);
const FIRST_PICK: u64 = 1 << 62;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Transfer {
    intent: Intent,
    before: Installation,
    source_scope: wdeck_storage::MoveSourceScope,
    working_setting: String,
    working: PathBuf,
    policy: Policy,
    target: ManagedRoot,
    target_mount: PathBuf,
    available: u64,
    after: Option<wdeck_storage::RootIdentity>,
    switched: bool,
}

impl Transfer {
    fn id(&self) -> Uuid {
        self.before.id
    }

    fn verify_source(&self) -> Result<()> {
        self.source_scope.verify(
            &self.before.root,
            self.before.origin.as_ref().context("缺少来源目录身份")?,
        )
    }

    fn assert_record(&self, record: &Record) -> Result<()> {
        let current = &record.install;
        let before = &self.before;
        let location = if self.switched {
            current.root == self.intent.destination().context("missing target")?
                && current.origin.is_some()
                && current.origin == self.after
                && current.managed.as_ref() == Some(&self.target)
                && current.position_version
                    == before
                        .position_version
                        .checked_add(1)
                        .context("position version")?
        } else {
            current.root == before.root
                && current.origin == before.origin
                && current.managed == before.managed
                && current.position_version == before.position_version
        };
        ensure!(
            record.steam.is_none()
                && !record.hidden
                && location
                && current.runner == before.runner
                && current.native_id == before.native_id
                && current.category == before.category
                && current.relative_entry()? == before.relative_entry()?
                && record.options.working_dir == self.working_setting,
            "游戏的位置或启动设置已变化"
        );
        Ok(())
    }
}

struct Draft {
    id: Uuid,
    before: Installation,
    name: String,
    target: Option<PathBuf>,
    picker: Option<Pick>,
    review: Option<Box<Transfer>>,
    error: &'static str,
    category_approval: Option<CategoryApproval>,
}

struct RouteCheck {
    request: u64,
    permit: Option<(Role, u64, Option<View>)>,
}

// Bind the worker's mount-id comparison to both path chains until the
// session consumes it. Renames can be undone; an overmount can leave both
// names unchanged. procfs signals changes to the current mount namespace.
pub(super) struct RouteEvidence {
    cross: bool,
    paths: PathWatch,
    mounts: std::fs::File,
}

impl RouteEvidence {
    fn verify(self) -> Result<bool> {
        let mut event = libc::pollfd {
            fd: self.mounts.as_raw_fd(),
            events: libc::POLLPRI,
            revents: 0,
        };
        // SAFETY: the descriptor and the single pollfd live through poll.
        ensure!(unsafe { libc::poll(&mut event, 1, 0) } == 0, "挂载已变化");
        self.paths.check()?;
        Ok(self.cross)
    }
}

struct Review {
    request: u64,
    install: Uuid,
    draft: Uuid,
    cancel: Cancellation,
    creates_category: bool,
}

#[derive(Clone, Copy)]
enum Decision {
    Restore,
    UseOld,
    Resume(Job),
}

struct Running {
    id: Uuid,
    token: Uuid,
    last_control: u64,
    cancel: Cancellation,
    _guard: InstallGuard,
    progress: Option<Progress>,
    temporary_paths: Vec<PathBuf>,
    changes_ownership: bool,
}

#[derive(Clone, Copy)]
enum Job {
    Execute,
    Recheck,
    Keep,
}

#[derive(Clone)]
pub(super) struct ControlRequest {
    sequence: u64,
    expires: Instant,
    available: Arc<AtomicBool>,
}

impl ControlRequest {
    fn new(sequence: u64, ttl: Duration) -> Self {
        Self {
            sequence,
            expires: Instant::now() + ttl,
            available: Arc::new(AtomicBool::new(true)),
        }
    }

    fn revoke(&self) {
        self.available.store(false, Ordering::Release);
    }

    pub(super) fn claim(&self, last: &mut u64) -> bool {
        if self.sequence <= *last
            || Instant::now() >= self.expires
            || !self.available.swap(false, Ordering::AcqRel)
            || Instant::now() >= self.expires
        {
            return false;
        }
        *last = self.sequence;
        true
    }
}

pub(super) enum Report {
    Reviewed(u64, Uuid, Result<Box<Transfer>>),
    DefaultRoute(u64, Box<Installation>, PathBuf, Result<RouteEvidence>),
    Progress(Uuid, Progress),
    Journal(Uuid, ControlRequest, Box<Intent>, Sender<bool>),
    Switch(Uuid, ControlRequest, Box<PublishedMove>, Sender<bool>),
    Finished(Uuid, Box<Intent>, Result<()>),
    OldCopy(Uuid, Box<Transfer>, Box<Policy>, Result<Box<OldCopy>>),
}

pub(super) struct Transfers {
    pending: HashMap<Uuid, Transfer>,
    recent: VecDeque<Transfer>,
    visible_leftovers: HashMap<Uuid, Vec<String>>,
    // One editor per installation. Reopening a closed editor issues a new draft ID.
    drafts: HashMap<Uuid, Draft>,
    pub(super) reports: Receiver<Report>,
    send: Sender<Report>,
    running: Option<Running>,
    reviewing: Option<Review>,
    routing: Option<RouteCheck>,
    decisions: HashMap<Uuid, Decision>,
    serial: u64,
    markers: wdeck_storage::fs::Dir,
    last: Option<(Uuid, &'static str)>,
}

impl Transfers {
    pub(super) fn open(db: &rusqlite::Connection, data: &Path) -> Result<Self> {
        let mut pending = HashMap::new();
        let mut sql = db.prepare(
            "SELECT id,installation,data FROM library_transfers WHERE settled=0 LIMIT 33",
        )?;
        let mut entries = sql.query([])?;
        while let Some(entry) = entries.next()? {
            let key: String = entry.get(0)?;
            let installation: String = entry.get(1)?;
            let data: String = entry.get(2)?;
            ensure!(
                data.len() <= MAX_RECORD && pending.len() < LIMIT,
                "migration journal exceeds size limits"
            );
            let task: Transfer = serde_json::from_str(&data)?;
            ensure!(
                task.id().to_string() == installation
                    && task.intent.id().to_string() == key
                    && task.intent.cross_volume()
                    && task.intent.source() == Some(task.before.root.as_path())
                    && task.switched == task.after.is_some()
                    && task
                        .intent
                        .destination()
                        .is_some_and(|path| path.starts_with(&task.target.root))
                    && repair::working_path(&task.working_setting, task.before.relative_entry()?)?
                        == task.working
                    && !task.intent.complete(),
                "invalid migration journal"
            );
            pending.insert(task.id(), task);
        }
        let mut historical = db.prepare(
            "SELECT data FROM library_transfers WHERE settled=1 ORDER BY rowid DESC LIMIT 64",
        )?;
        let mut recent = VecDeque::new();
        for data in historical.query_map([], |row| row.get::<_, String>(0))? {
            let data = data?;
            ensure!(data.len() <= MAX_RECORD, "migration history exceeds limits");
            let task: Transfer = serde_json::from_str(&data)?;
            ensure!(task.intent.complete(), "invalid completed migration record");
            recent.push_back(task);
        }
        let root = wdeck_storage::fs::Dir::open(data)?;
        let markers = root.ensure_child(OsStr::new("filesystem-operations"), 0o700)?;
        markers.check_private()?;
        root.sync()?;
        let (send, reports) = bounded(8);
        let state = Self {
            pending,
            recent,
            visible_leftovers: HashMap::new(),
            drafts: HashMap::new(),
            reports,
            send,
            running: None,
            reviewing: None,
            routing: None,
            decisions: HashMap::new(),
            serial: 0,
            markers,
            last: None,
        };
        for marker in state.markers.entries(LIMIT + 256)? {
            let Some(id) = marker.to_str().and_then(|m| m.strip_prefix("game-")) else {
                continue;
            };
            let _: Uuid = Uuid::parse_str(id)?;
            let file = state.markers.read(&marker)?;
            ensure!(
                file.metadata()?.is_file() && file.metadata()?.len() == 0,
                "invalid migration marker"
            );
            if !state
                .pending
                .values()
                .any(|task| task.intent.id().to_string() == id)
            {
                let complete: bool = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM library_transfers WHERE id=?1 AND settled=1)",
                    [id],
                    |row| row.get(0),
                )?;
                ensure!(complete, "migration marker has no journal record");
                state.markers.unlink(&marker, false)?;
            }
        }
        for task in state.pending.values() {
            state.marker(task.intent.id(), false)?;
        }
        state.markers.sync()?;
        Ok(state)
    }

    fn marker(&self, id: Uuid, done: bool) -> Result<()> {
        let name = format!("game-{id}");
        let leaf = OsStr::new(&name);
        if done {
            if self.markers.has_name(leaf)? {
                self.markers.unlink(leaf, false)?;
            }
        } else if self.markers.has_name(leaf)? {
            let file = self.markers.read(leaf)?;
            ensure!(
                file.metadata()?.is_file() && file.metadata()?.len() == 0,
                "invalid migration marker"
            );
        } else {
            self.markers.create_file(leaf, 0o600)?.sync_all()?;
        }
        self.markers.sync()?;
        Ok(())
    }

    pub(super) fn claims(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.pending
            .values()
            .flat_map(|task| task.intent.claims().map(Path::to_path_buf))
            .chain(
                self.running
                    .iter()
                    .flat_map(|job| job.temporary_paths.iter().cloned()),
            )
    }

    pub(super) fn verified_reservations(&self) -> usize {
        self.pending.len()
    }

    pub(super) fn blocks(&self, id: Uuid) -> bool {
        self.pending.contains_key(&id)
            || self.running.as_ref().is_some_and(|job| job.id == id)
            || self.reviewing_for(id)
            || self
                .drafts
                .get(&id)
                .is_some_and(|draft| draft.review.is_some())
    }

    fn reviewing_for(&self, id: Uuid) -> bool {
        self.reviewing
            .as_ref()
            .is_some_and(|review| review.install == id)
    }

    pub(super) fn steam_protection_changed(&self, complete: bool, added: &[PathBuf]) {
        if let Some(run) = self.running.as_ref().filter(|run| run.changes_ownership) {
            if crate::catalog::steam_protection_revoked(
                complete,
                added,
                run.temporary_paths.iter().map(PathBuf::as_path),
            ) {
                run.cancel.cancel();
            }
        }
    }

    pub(super) fn blocks_switch(&self) -> bool {
        self.busy() || !self.drafts.is_empty() || self.reviewing.is_some() || self.routing.is_some()
    }

    pub(super) fn busy(&self) -> bool {
        // Only the approved second review can create a destination directory.
        // Closing the draft requests cancellation but does not finish that write.
        self.running.is_some()
            || self
                .reviewing
                .as_ref()
                .is_some_and(|review| review.creates_category)
    }

    pub(super) fn picker_matches(&self, install: Uuid, purpose: Pick) -> bool {
        self.drafts
            .get(&install)
            .is_some_and(|draft| draft.picker == Some(purpose))
    }

    pub(super) fn revoke_route(&mut self) {
        if let Some(route) = &mut self.routing {
            route.permit = None;
        }
    }

    // Read-only checks may complete off screen. Never carry a confirmation
    // into a new visit, or retire a job that the service has already accepted.
    pub(super) fn covered(&mut self, id: Uuid) -> bool {
        let mut changed = self.decisions.remove(&id).is_some();
        if let Some(draft) = self.drafts.get_mut(&id) {
            changed |= draft.review.take().is_some();
            if draft.category_approval.take().is_some() {
                draft.error = "";
                changed = true;
            }
        }
        changed
    }

    fn retire_draft(&mut self, id: Uuid) {
        self.decisions.remove(&id);
        if let Some(review) = self.reviewing.as_ref().filter(|r| r.install == id) {
            review.cancel.cancel();
        }
        self.drafts.remove(&id);
    }

    fn load_leftovers(&mut self, db: &rusqlite::Connection, id: Uuid) -> Result<()> {
        let mut query = db.prepare_cached("SELECT json_extract(data, '$.intent.stage_room.folder') FROM library_transfers
            WHERE installation=?1 AND settled=1 AND json_extract(data, '$.intent.stage_room') IS NOT NULL
            ORDER BY rowid DESC LIMIT 64")?;
        let paths = query
            .query_map([id.to_string()], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        self.visible_leftovers.insert(id, paths);
        Ok(())
    }

    fn placed(&mut self, db: &rusqlite::Connection, task: Transfer) -> Result<()> {
        let settled = task.intent.complete();
        let task_id = task.intent.id();
        let install = task.id();
        ensure!(
            self.pending.contains_key(&install) || self.pending.len() < LIMIT,
            "有过多待处理的游戏迁移"
        );
        save(db, &task)?;
        if settled {
            self.marker(task_id, true)?;
            self.pending.remove(&install);
            if self.visible_leftovers.contains_key(&install) {
                self.load_leftovers(db, install)?;
            }
            self.recent.retain(|receipt| receipt.intent.id() != task_id);
            self.recent.push_front(task);
            self.recent.truncate(HISTORY);
            let stale = db.prepare("SELECT id FROM library_transfers WHERE settled=1 AND json_extract(data, '$.intent.stage_room') IS NULL ORDER BY rowid DESC LIMIT 64 OFFSET 64")?
                .query_map([], |row| row.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
            for old in stale {
                let old_id = Uuid::parse_str(&old)?;
                self.marker(old_id, true)?;
                db.execute(
                    "DELETE FROM library_transfers WHERE id=?1 AND settled=1",
                    [&old],
                )?;
            }
        } else {
            self.pending.insert(install, task);
            self.marker(task_id, false)?;
        }
        Ok(())
    }
}

fn save(db: &rusqlite::Connection, task: &Transfer) -> Result<()> {
    let data = serde_json::to_string(task)?;
    ensure!(data.len() <= MAX_RECORD, "游戏迁移记录超过上限");
    db.execute(
        "INSERT INTO library_transfers(id,installation,settled,data) VALUES (?1,?2,?3,?4)
        ON CONFLICT(id) DO UPDATE SET settled=excluded.settled,data=excluded.data",
        params![
            task.intent.id().to_string(),
            task.id().to_string(),
            task.intent.complete(),
            data
        ],
    )?;
    Ok(())
}

fn switch(
    db: &rusqlite::Connection,
    task: &mut Transfer,
    verification: &PublishedMove,
) -> Result<()> {
    let tx = Transaction::new_unchecked(db, rusqlite::TransactionBehavior::Immediate)?;
    let mut record = db::get(&tx, &task.id().to_string())?.context("游戏已移除")?;
    task.assert_record(&record)?;
    ensure!(
        wdeck_archive_ui::policy(&tx, task.id())? == task.policy,
        "存档配置已变化"
    );
    ensure!(task.intent.has_published_copy(), "游戏还未发布到目标库");
    verification.recheck()?;
    let root = task.intent.destination().context("缺少目标目录")?;
    let expected = wdeck_storage::game_destination(
        &record.install.category,
        root.file_name()
            .and_then(OsStr::to_str)
            .context("无效游戏目录名")?,
    )?;
    ensure!(
        task.target.root.join(expected) == root,
        "目标库与游戏目录不一致"
    );
    task.verify_source()?;
    task.target.origin.open_verified(&task.target.root)?;
    let position = task
        .before
        .position_version
        .checked_add(1)
        .context("游戏位置版本已耗尽")?;
    let entry = record.install.relative_entry()?.to_path_buf();
    record.install.root = root.to_path_buf();
    record.install.entry = entry;
    record.install.origin = Some(verification.origin.clone());
    record.install.managed = Some(task.target.clone());
    record.install.position_version = position;
    record.available = true;
    db::save(&tx, &record)?;
    tx.execute(
        "INSERT INTO current_directory_proofs(installation,position,data) VALUES (?1,?2,?3)
        ON CONFLICT(installation) DO UPDATE SET position=excluded.position,data=excluded.data",
        params![
            task.id().to_string(),
            i64::try_from(position)?,
            serde_json::to_string(&verification.origin)?
        ],
    )?;
    wdeck_archive_ui::revoke_uninstall_review(&tx, task.id())?;
    let mut committed = task.clone();
    committed.after = Some(verification.origin.clone());
    committed.switched = true;
    save(&tx, &committed)?;
    task.verify_source()?;
    verification.recheck()?;
    tx.commit()?;
    *task = committed;
    Ok(())
}

impl Core {
    fn transfer_ready(&self, game: &Record, recovering: bool) -> Result<()> {
        let id = game.id();
        let install = &game.install;
        ensure!(
            game.steam.is_none()
                && !game.hidden
                && (game.available || recovering)
                && install.runner != Runner::Steam
                && install.origin.is_some(),
            "仅支持位置可核验的本地游戏"
        );
        ensure!(
            !self.disk.blocks(install.id)
                && !self.repairing(install.id)
                && !self.workflow.editing(&install.id)
                && !self.workflow.reserves_install(install),
            "请先完成此游戏的修复或其他文件操作"
        );
        ensure!(
            !self.tasks.present(&id)
                && !self.preparing_game(install.id)
                && !self.pending_launch.contains_key(&id)
                && !self.dispatched.contains(&id)
                && !self.pending_backups.contains(&id)
                && !self.archives.busy_for_repair(install.id)
                && !self.updater.prevent_sleep()
                && !self.patch_jobs.busy()
                && !self.files_tasks.busy(),
            "请先退出游戏并结束相关操作"
        );
        if !recovering {
            ensure!(
                self.workflow.cross_volume_source(install).is_ok()
                    && db::directory_registration(
                        &self.db,
                        install.id,
                        install.origin.as_ref().unwrap()
                    )?,
                "仅能迁移具有完整目录登记的本地游戏"
            );
        }
        Ok(())
    }

    fn most_recent(&self, id: Uuid) -> Option<&Transfer> {
        self.transfers.recent.iter().find(|task| task.id() == id)
    }

    pub(super) fn transfer_notice(&self, notice: &str) -> Option<Uuid> {
        let token = Uuid::parse_str(notice.strip_prefix("migration:")?).ok()?;
        self.transfers
            .pending
            .values()
            .find(|entry| entry.intent.id() == token)
            .map(Transfer::id)
    }

    pub(super) fn route_default_move(&mut self, game: Record) -> Result<()> {
        if self.transfers.routing.is_some() {
            self.transfers.revoke_route();
            self.inform("上次核对尚未结束，已取消移动，请稍后再试");
            return Ok(());
        }
        let Some(role @ (Role::Home | Role::App(ManagementKind::Game))) =
            self.focus.active().and_then(|target| target.role)
        else {
            return Ok(());
        };
        self.transfer_ready(&game, false)?;
        let home = self.paths.home.clone();
        let target = self.workflow.root().to_owned();
        let install = game.install;
        let scope = self.workflow.cross_volume_source(&install)?;
        let control = self.transfers.send.clone();
        self.transfers.serial += 1;
        let request = self.transfers.serial;
        self.transfers.routing = Some(RouteCheck {
            request,
            permit: Some((role, self.focus.epoch, self.pages.view(role))),
        });
        std::thread::spawn(move || {
            let result = install
                .origin
                .as_ref()
                .context("缺少目录证据")
                .and_then(|origin| {
                    let mounts = std::fs::File::open("/proc/self/mountinfo")?;
                    let paths = PathWatch::new(&[&install.root, &target])?;
                    let cross =
                        storage::needs_cross_volume(&install.root, origin, &scope, &target, &home)?;
                    Ok(RouteEvidence {
                        cross,
                        paths,
                        mounts,
                    })
                });
            let _ = control.send(Report::DefaultRoute(
                request,
                Box::new(install),
                target,
                result,
            ));
        });
        Ok(())
    }

    pub(crate) fn abandon_storage_entry(&mut self, view: &View) {
        if let View::LibraryTransfer(id) = view {
            if !self.pages.contains_view(STORAGE, view) {
                self.release_transfer(*id);
            }
        }
    }

    pub(super) fn begin_transfer(&mut self, id: Uuid) -> Result<()> {
        self.transfers.revoke_route();
        if !self.transfers.pending.contains_key(&id)
            && self
                .transfers
                .running
                .as_ref()
                .is_none_or(|run| run.id != id)
            && !self.transfers.drafts.contains_key(&id)
            && self.most_recent(id).is_none()
        {
            if !self.new_transfer_draft(id, None)? {
                return Ok(());
            }
        } else {
            self.transfers.load_leftovers(&self.db, id)?;
        }
        self.open_transfer_view(id)
    }

    fn open_transfer_view(&mut self, id: Uuid) -> Result<()> {
        if let Err(error) = self.open_management(
            ManagementKind::Storage,
            None,
            Some(View::LibraryTransfer(id)),
        ) {
            self.abandon_storage_entry(&View::LibraryTransfer(id));
            return Err(error);
        }
        Ok(())
    }

    fn new_transfer_draft(
        &mut self,
        id: Uuid,
        requested: Option<(PathBuf, String)>,
    ) -> Result<bool> {
        let game = self.game(&id.to_string())?;
        if let Err(error) = self.transfer_ready(&game, false) {
            self.inform(error.to_string());
            return Ok(false);
        }
        self.transfers.load_leftovers(&self.db, id)?;
        self.transfers.retire_draft(id);
        let (target, name) = requested.map_or_else(
            || {
                (
                    None,
                    game.install
                        .root
                        .file_name()
                        .and_then(OsStr::to_str)
                        .unwrap_or_default()
                        .to_owned(),
                )
            },
            |(root, name)| (Some(root), name),
        );
        self.transfers.drafts.insert(
            id,
            Draft {
                id: Uuid::new_v4(),
                before: game.install,
                name,
                target,
                picker: None,
                review: None,
                error: "",
                category_approval: None,
            },
        );
        Ok(true)
    }

    pub(super) fn transfer_page(&self, id: Uuid) -> Page {
        let game = self.game(&id.to_string()).ok();
        let title = game.as_ref().map_or("游戏", |game| &game.install.name);
        let mut page = Page::new("library-transfer", "移动游戏").note(title);
        let back = Field::new("back", "返回");
        if let Some(task) = self.transfers.pending.get(&id) {
            transfer_paths(&mut page, task);
            if let Some(stage) = task.intent.staging_path() {
                page.push(
                    Field::new("transfer-current-stage", "本次暂存位置")
                        .note(stage.to_string_lossy())
                        .readonly(),
                );
            }
            if let Some(Decision::Resume(job)) = self.transfers.decisions.get(&id) {
                let (label, tone) = match job {
                    Job::Keep => {
                        page.title = "保留现有副本？".into();
                        page.note = if task.switched {
                            "保留已发布的文件。无法核对的暂存内容会留在记录中。"
                        } else {
                            "核对原位置后结束迁移，仍可从原位置启动。无法核对的暂存和目标数据会保留。"
                        }.into();
                        ("确认保留", Emphasis::Primary)
                    }
                    Job::Recheck => {
                        page.title = "继续处理迁移？".into();
                        page.note =
                            "再次核对两处位置后继续。旧目录进入原卷回收站后仍会占用原卷空间。"
                                .into();
                        ("确认继续", Emphasis::Warning)
                    }
                    Job::Execute => {
                        page.push(back.cancel());
                        return page;
                    }
                };
                return page.confirmation(back, Field::new("transfer-run", label), tone);
            } else if let Some(active) = self
                .transfers
                .running
                .as_ref()
                .filter(|active| active.id == id)
            {
                let step = match (task.switched, task.intent.phase, active.progress) {
                    (true, Phase::Retired, _) => "记录完成结果",
                    (true, _, _) => "核对并处理旧位置",
                    (false, Phase::Published, _) => "更新游戏库位置",
                    (false, Phase::Prepared, _) => "校验并发布目标副本",
                    (
                        false,
                        _,
                        Some(Progress {
                            phase: wdeck_storage::WorkPhase::Copy,
                            ..
                        }),
                    ) => "复制游戏文件",
                    _ => "核对目录和卷",
                };
                let mut status = Field::new("task-progress", step).readonly();
                if let Some(progress) = active.progress.filter(|_| !task.switched) {
                    status = status.value(format!(
                        "{} / {}",
                        amount(progress.bytes),
                        amount(task.intent.bytes)
                    ));
                }
                page.push(status);
                page.push(Field::new("transfer-stop", "停止后续操作").action());
            } else {
                page.push(
                    Field::new(
                        "task-state",
                        if task.switched {
                            "游戏已改用新位置"
                        } else {
                            "游戏仍登记在原位置"
                        },
                    )
                    .note(task_text(
                        self.transfers.last,
                        id,
                        "迁移已暂停。继续前会重新核对两处位置。",
                    ))
                    .readonly(),
                );
                page.push(
                    Field::new(
                        "transfer-resume",
                        if task.switched {
                            "核对并处理旧位置"
                        } else {
                            "重新核对并继续"
                        },
                    )
                    .action(),
                );
                page.push(Field::new("transfer-keep", "保留可见文件并结束").action());
            }
        } else if let Some(draft) = self.transfers.drafts.get(&id) {
            self.show_leftover_staging(&mut page, id);
            if game
                .as_ref()
                .is_none_or(|game| game.install != draft.before)
            {
                page.push(
                    Field::new("transfer-stale", "原安装记录已变化，请重新选择目标").readonly(),
                );
                page.push(Field::new("transfer-new", "重新核对").action());
            } else if let Some(task) = draft.review.as_ref() {
                transfer_paths(&mut page, task);
                page.push(Field::new("steps", "迁移步骤").readonly().note(
                    "复制并校验内容，再更新游戏入口。旧目录会移入原卷回收站，出现变化时保留。",
                ));
                if game
                    .as_ref()
                    .is_some_and(|game| !game.options.args.is_empty())
                {
                    page.push(
                        Field::new("transfer-arguments", "启动参数")
                            .readonly()
                            .note(
                            "已有启动参数会保留。如参数引用原卷的绝对路径，请先返回运行设置核对。",
                        ),
                    );
                }
                page.push(Field::new("transfer-change", "更换目标").action());
                return page.confirmation(
                    back,
                    Field::new("transfer-confirm", "确认迁移"),
                    Emphasis::Primary,
                );
            } else {
                if let Some(game) = game.as_ref() {
                    page.push(
                        Field::new("origin", "当前目录")
                            .note(game.install.root.to_string_lossy())
                            .readonly(),
                    );
                }
                page.push(
                    Field::new("target", "目标库")
                        .value(
                            draft
                                .target
                                .as_ref()
                                .map(|folder| folder.to_string_lossy().into_owned())
                                .unwrap_or_default(),
                        )
                        .readonly(),
                );
                page.push(
                    Field::new("transfer-choose", "选择其他卷上的游戏库")
                        .action()
                        .off(self.transfers.reviewing_for(id)),
                );
                page.push(
                    Field::new("transfer-name", "游戏文件夹名")
                        .value(&draft.name)
                        .edit(NAME_LIMIT)
                        .keep_edit()
                        .off(self.transfers.reviewing_for(id)),
                );
                page.push(
                    Field::new("transfer-review", "核对迁移")
                        .action()
                        .off(draft.target.is_none() || self.transfers.reviewing_for(id)),
                );
                if draft.category_approval.is_some() {
                    if let Some(game) = game.as_ref() {
                        page.push(
                            Field::new(
                                "transfer-prepare",
                                format!("在目标库新建 {} 分类", game.install.category),
                            )
                            .action()
                            .off(self.transfers.reviewing_for(id)),
                        );
                    }
                }
                if !draft.error.is_empty() {
                    page.push(
                        Field::new("transfer-note", "需要处理")
                            .note(draft.error)
                            .readonly(),
                    );
                }
            }
        } else if let Some(task) = self.most_recent(id) {
            transfer_paths(&mut page, task);
            if let Some(game) = game.as_ref() {
                page.push(
                    Field::new("transfer-current", "当前登记目录")
                        .note(game.install.root.to_string_lossy())
                        .readonly(),
                );
            }
            self.show_leftover_staging(&mut page, id);
            let recoverable = task.intent.restore_retired_copy().is_ok();
            let current_is_migrated = game
                .as_ref()
                .is_some_and(|current| task.switched && task.assert_record(current).is_ok());
            if let Some(run) = self.transfers.running.as_ref().filter(|run| run.id == id) {
                let status = if run.temporary_paths.is_empty() {
                    "正在保存迁移结果"
                } else {
                    "正在核对旧副本"
                };
                page.push(Field::new("transfer-final-progress", status).readonly());
                if !run.temporary_paths.is_empty() {
                    page.push(Field::new("transfer-stop", "停止核对").action());
                }
            } else if matches!(self.transfers.decisions.get(&id), Some(Decision::UseOld))
                && current_is_migrated
            {
                page.title = "使用旧卷上的副本？".into();
                page.note = "仅在新位置无法确认时切换到可验证的旧副本。新卷上的便携存档可能更新，离线时无法核对或带回。两处文件都会保留。".into();
                return page.confirmation(
                    back,
                    Field::new("transfer-use-old-confirm", "确认使用旧副本"),
                    Emphasis::Warning,
                );
            } else if matches!(self.transfers.decisions.get(&id), Some(Decision::Restore))
                && recoverable
            {
                page.title = "恢复旧目录副本？".into();
                page.note = "把核对无误的旧副本恢复到原路径。现有游戏库位置继续使用。".into();
                return page.confirmation(
                    back,
                    Field::new("transfer-restore-confirm", "确认恢复旧副本"),
                    Emphasis::Warning,
                );
            } else {
                if recoverable {
                    page.push(Field::new("transfer-restore", "从回收站恢复旧副本").action());
                }
                if current_is_migrated {
                    page.push(Field::new("transfer-use-old", "新卷离线时使用旧副本").action());
                }
                if current_is_migrated && task.before.managed.is_some() {
                    page.push(Field::new("transfer-return", "核对迁回原位置").action());
                }
                page.push(Field::new("transfer-new", "再次跨盘迁移").action());
            }
        } else {
            page.push(
                Field::new("transfer-finished", "迁移状态")
                    .note(task_text(self.transfers.last, id, "当前没有待处理的迁移"))
                    .readonly(),
            );
        }
        page.push(back.cancel());
        page
    }

    fn show_leftover_staging(&self, page: &mut Page, id: Uuid) {
        if let Some(paths) = self.transfers.visible_leftovers.get(&id) {
            for (index, path) in paths.iter().enumerate() {
                page.push(
                    Field::new(
                        format!("transfer-retained-stage-{index}"),
                        "待核对的暂存位置",
                    )
                    .note(path)
                    .readonly(),
                );
            }
        }
    }

    pub(super) fn transfer_field(&mut self, id: Uuid, key: &str, value: String) -> Result<()> {
        if self.transfers.reviewing_for(id)
            && matches!(
                key,
                "transfer-choose" | "transfer-change" | "transfer-name" | "transfer-new"
            )
        {
            return Ok(());
        }
        // Keep the draft and confirmation intact if a system action won.
        if matches!(
            key,
            "transfer-prepare"
                | "transfer-confirm"
                | "transfer-run"
                | "transfer-use-old-confirm"
                | "transfer-restore-confirm"
        ) && !self.admit_task()
        {
            self.inform("系统正忙，请稍后重试");
            return Ok(());
        }
        match key {
            "back" => return self.transfer_back(),
            "transfer-new" => {
                self.new_transfer_draft(id, None)?;
            }
            "transfer-return" => {
                let requested = self.most_recent(id).and_then(|task| {
                    Some((
                        task.before.managed.as_ref()?.root.clone(),
                        task.before.root.file_name()?.to_str()?.to_owned(),
                    ))
                });
                if let Some(requested) = requested {
                    self.new_transfer_draft(id, Some(requested))?;
                }
            }
            "transfer-restore" => {
                self.transfers.decisions.insert(id, Decision::Restore);
            }
            "transfer-use-old" => {
                self.transfers.decisions.insert(id, Decision::UseOld);
            }
            "transfer-use-old-confirm" => {
                if matches!(self.transfers.decisions.remove(&id), Some(Decision::UseOld)) {
                    return self.use_old_copy(id);
                }
            }
            "transfer-restore-confirm" => {
                if matches!(
                    self.transfers.decisions.remove(&id),
                    Some(Decision::Restore)
                ) {
                    let task = self.most_recent(id).context("旧副本记录已变化")?;
                    self.restore_old_installation_copy(task.intent.restore_retired_copy()?)?;
                }
            }
            "transfer-stop" => {
                if let Some(active) = self.transfers.running.as_ref().filter(|a| a.id == id) {
                    active.cancel.cancel();
                }
            }
            "transfer-choose" => {
                if !self.transfers.drafts.contains_key(&id) {
                    return Ok(());
                }
                self.transfers.serial = self.transfers.serial.wrapping_add(1).max(1);
                let draft = self.transfers.drafts.get_mut(&id).unwrap();
                let purpose = draft
                    .picker
                    .unwrap_or(Pick::LocalDirectory(FIRST_PICK | self.transfers.serial));
                draft.picker = Some(purpose);
                draft.review = None;
                draft.category_approval = None;
                let path = draft.target.clone().unwrap_or_default();
                return self.request_file_pick(
                    STORAGE,
                    file_requests::Step::Transfer {
                        install: id,
                        purpose,
                    },
                    path,
                );
            }
            "transfer-change" => {
                if let Some(draft) = self.transfers.drafts.get_mut(&id) {
                    draft.review = None;
                }
            }
            "transfer-name" => {
                if let Some(draft) = self.transfers.drafts.get_mut(&id) {
                    draft.name = value;
                    draft.review = None;
                    draft.category_approval = None;
                }
            }
            "transfer-review" => return self.review_transfer(id, false),
            "transfer-prepare" => return self.review_transfer(id, true),
            "transfer-confirm" => {
                if self.transfers.busy() || self.transfers.reviewing.is_some() {
                    self.inform("已有一项迁移正在处理");
                    return Ok(());
                }
                let task = self
                    .transfers
                    .drafts
                    .get_mut(&id)
                    .and_then(|draft| draft.review.take())
                    .context("迁移审阅已失效")?;
                return self.run_transfer(*task, Job::Execute);
            }
            "transfer-resume" | "transfer-keep" => {
                if self.transfers.blocks(id) && !self.transfers.busy() {
                    let job = if key == "transfer-resume" {
                        Job::Recheck
                    } else {
                        Job::Keep
                    };
                    self.transfers.decisions.insert(id, Decision::Resume(job));
                }
            }
            "transfer-run" => {
                let Some(Decision::Resume(job)) = self.transfers.decisions.remove(&id) else {
                    return Ok(());
                };
                let task = self
                    .transfers
                    .pending
                    .get(&id)
                    .context("无待处理的迁移")?
                    .clone();
                return self.run_transfer(task, job);
            }
            _ => return Ok(()),
        }
        self.render_page(STORAGE)
    }

    pub(super) fn release_transfer(&mut self, id: Uuid) {
        self.transfers.visible_leftovers.remove(&id);
        self.transfers.retire_draft(id);
    }

    pub(super) fn transfer_back(&mut self) -> Result<()> {
        let Some(View::LibraryTransfer(id)) = self.pages.view(STORAGE) else {
            return Ok(());
        };
        if self.transfers.decisions.remove(&id).is_some() {
            return self.render_page(STORAGE);
        }
        self.pop_back(STORAGE)
    }

    pub(super) fn transfer_selected(
        &mut self,
        id: Uuid,
        purpose: Pick,
        picked: Option<PickedPath>,
    ) -> Result<bool> {
        let Some(draft) = self
            .transfers
            .drafts
            .get_mut(&id)
            .filter(|draft| draft.picker == Some(purpose))
        else {
            return Ok(false);
        };
        draft.picker = None;
        if let Some(picked) = picked.filter(|path| path.directory && path.path.is_absolute()) {
            draft.target = Some(picked.path);
            draft.error = "";
            draft.category_approval = None;
            self.transfers.revoke_route();
        }
        self.refresh_transfer(id)?;
        Ok(true)
    }

    fn review_transfer(&mut self, id: Uuid, create_category: bool) -> Result<()> {
        if self.transfers.reviewing.is_some() || self.transfers.busy() {
            self.inform("已有一项迁移正在处理");
            return Ok(());
        }
        let game = self.game(&id.to_string())?;
        self.transfer_ready(&game, false)?;
        let draft = self
            .transfers
            .drafts
            .get_mut(&id)
            .context("迁移页面已失效")?;
        ensure!(game.install == draft.before, "游戏位置已变化，请重新核对");
        let draft_id = draft.id;
        ensure!(draft.picker.is_none(), "请先完成目录选择");
        let library = draft.target.clone().context("请先选择目标游戏库")?;
        let name = draft.name.clone();
        let approval = draft.category_approval.take();
        if create_category && approval.is_none() {
            return Ok(());
        }
        let approval = approval.filter(|_| create_category);
        draft.error = "";
        let policy = wdeck_archive_ui::policy(&self.db, id)?;
        let before = game.install;
        let source_scope = self.workflow.cross_volume_source(&before)?;
        let work = repair::working_path(&game.options.working_dir, before.relative_entry()?)?;
        let home = self.paths.home.clone();
        let protected = self.workflow.repair_protected_paths(&before);
        let worker = self.transfers.send.clone();
        self.transfers.serial += 1;
        let token = self.transfers.serial;
        let cancel = Cancellation::default();
        self.transfers.reviewing = Some(Review {
            request: token,
            install: id,
            draft: draft_id,
            cancel: cancel.clone(),
            creates_category: approval.is_some(),
        });
        std::thread::spawn(move || {
            let reviewed = (|| {
                let reviewed = storage::review_move(
                    MoveRequest {
                        source: &before.root,
                        origin: before.origin.as_ref().context("缺少原始身份")?,
                        source_scope: &source_scope,
                        entry: before.relative_entry()?,
                        working: &work,
                        home: &home,
                        library: &library,
                        category: &before.category,
                        name: &name,
                        category_approval: approval.as_ref(),
                    },
                    &protected,
                    &cancel,
                )?;
                Ok(Box::new(Transfer {
                    intent: reviewed.intent,
                    before,
                    source_scope,
                    working_setting: game.options.working_dir,
                    working: work,
                    policy,
                    target: ManagedRoot {
                        root: library,
                        origin: reviewed.library,
                    },
                    target_mount: reviewed.target_mount,
                    available: reviewed.available,
                    after: None,
                    switched: false,
                }))
            })();
            let _ = worker.send(Report::Reviewed(token, id, reviewed));
        });
        self.render_page(STORAGE)
    }

    fn run_transfer(&mut self, task: Transfer, job: Job) -> Result<()> {
        if !matches!(job, Job::Keep) && !self.steam_mutations_allowed() {
            self.inform(crate::catalog::STEAM_PROTECTION_INCOMPLETE);
            return Ok(());
        }
        if self.transfers.busy() || self.transfers.reviewing.is_some() {
            self.inform("已有一项迁移正在处理");
            return Ok(());
        }
        let id = task.id();
        let active = self.game(&id.to_string())?;
        self.transfer_ready(&active, !matches!(job, Job::Execute))?;
        task.assert_record(&active)?;
        let current_policy = wdeck_archive_ui::policy(&self.db, id)?;
        if !task.switched {
            ensure!(task.policy == current_policy, "存档配置已变化，请重新审阅");
        }
        let guard = self.archives.removal_guard(id)?;
        let operation = task.intent.id();
        let token = Uuid::new_v4();
        let protected = self.transfer_protected(&active.install, operation);
        if matches!(job, Job::Execute) {
            let journaled = self.transfers.placed(&self.db, task.clone());
            self.update_file_claims()?;
            if journaled.is_err() {
                self.inform("无法安全记录迁移，请先核对操作记录");
                return Ok(());
            }
        }
        let cancel = Cancellation::default();
        self.transfers.running = Some(Running {
            id,
            token,
            last_control: 0,
            cancel: cancel.clone(),
            _guard: guard,
            progress: None,
            temporary_paths: task.intent.claims().map(Path::to_path_buf).collect(),
            changes_ownership: !matches!(job, Job::Keep),
        });
        let worker = self.transfers.send.clone();
        let home = self.paths.home.clone();
        std::thread::spawn(move || do_work(worker, token, task, job, home, protected, cancel));
        self.banner(Toast {
            id: format!("migration:{operation}"),
            title: "跨盘迁移".into(),
            body: "可从通知返回并查看迁移进度".into(),
            ..Default::default()
        });
        self.render_page(STORAGE)
    }

    fn use_old_copy(&mut self, id: Uuid) -> Result<()> {
        if !self.steam_mutations_allowed() {
            self.inform(crate::catalog::STEAM_PROTECTION_INCOMPLETE);
            return Ok(());
        }
        if self.transfers.busy() || self.transfers.reviewing.is_some() {
            self.inform("已有一项迁移正在处理");
            return Ok(());
        }
        let task = self.most_recent(id).context("旧副本记录已变化")?.clone();
        let game = self.game(&id.to_string())?;
        self.transfer_ready(&game, true)?;
        task.assert_record(&game)?;
        let policy = wdeck_archive_ui::policy(&self.db, id)?;
        let guard = self.archives.removal_guard(id)?;
        let protected = self.transfer_protected(&game.install, task.intent.id());
        let token = Uuid::new_v4();
        let cancel = Cancellation::default();
        self.transfers.running = Some(Running {
            id,
            token,
            last_control: 0,
            cancel: cancel.clone(),
            _guard: guard,
            progress: None,
            temporary_paths: task.intent.claims().map(Path::to_path_buf).collect(),
            changes_ownership: true,
        });
        self.update_file_claims()?;
        let worker = self.transfers.send.clone();
        std::thread::spawn(move || {
            let result = (|| {
                ensure!(missing_current(&task)?, "新位置仍可用，请使用迁回流程");
                task.verify_source()?;
                let protected = crate::catalog::live_steam_protection(protected)?;
                let verified = task.intent.verify_old_copy(
                    task.before.relative_entry()?,
                    &task.working,
                    &protected,
                    &cancel,
                )?;
                crate::catalog::recheck_steam_scope(&protected, task.intent.claims())?;
                Ok(Box::new(verified))
            })();
            let _ = worker.send(Report::OldCopy(
                token,
                Box::new(task),
                Box::new(policy),
                result,
            ));
        });
        self.render_page(STORAGE)
    }

    fn transfer_protected(&self, game: &Installation, token: Uuid) -> Vec<PathBuf> {
        let mut roots = self.workflow.repair_protected_without_file_actions(game);
        roots.extend(self.files_tasks.claims());
        roots.extend(
            self.transfers
                .pending
                .values()
                .filter(|t| t.intent.id() != token)
                .flat_map(|t| t.intent.claims().map(Path::to_path_buf)),
        );
        roots
    }

    pub(super) fn transfer_report(&mut self, report: Report) -> Result<()> {
        match report {
            Report::DefaultRoute(request, previous, target, result) => {
                let outcome = (|| -> Result<()> {
                    if self
                        .transfers
                        .routing
                        .as_ref()
                        .is_none_or(|route| route.request != request)
                    {
                        return Ok(());
                    }
                    let Some((role, epoch, view)) =
                        self.transfers.routing.take().and_then(|route| route.permit)
                    else {
                        return Ok(());
                    };
                    if !self.accepts_page_reply(role, epoch)
                        || view != self.pages.view(role)
                        || target != self.workflow.root()
                    {
                        return Ok(());
                    }
                    let current = self.game(&previous.id.to_string())?;
                    if current.install != *previous
                        || self.transfers.blocks(current.install.id)
                        || self.transfer_ready(&current, false).is_err()
                    {
                        self.inform("游戏或目标库已变化，请重新打开迁移");
                        return Ok(());
                    }
                    match result.and_then(RouteEvidence::verify) {
                        Ok(true) => {
                            let name = current
                                .install
                                .root
                                .file_name()
                                .and_then(OsStr::to_str)
                                .unwrap_or_default()
                                .to_owned();
                            if self.transfers.drafts.contains_key(&current.install.id)
                                || self
                                    .new_transfer_draft(current.install.id, Some((target, name)))?
                            {
                                self.open_transfer_view(current.install.id)?;
                            }
                        }
                        Ok(false) => {
                            if !self.admit_task() {
                                self.inform("系统正忙，请稍后重试");
                                return Ok(());
                            }
                            let outcomes = self.workflow.relocate(&self.db, current.install)?;
                            self.import_result(outcomes, true)?;
                        }
                        Err(_) => self.inform(
                            "无法核对源盘和默认游戏库，请检查存储设备或在安装管理中选择其他盘",
                        ),
                    }
                    Ok(())
                })();
                if outcome.is_err() {
                    self.inform("游戏或存储位置已变化，或正在被其他操作使用。请重新核对后移动。");
                }
                Ok(())
            }
            Report::Reviewed(token, id, result) => {
                if self
                    .transfers
                    .reviewing
                    .as_ref()
                    .is_none_or(|review| review.request != token || review.install != id)
                {
                    return Ok(());
                }
                let review = self.transfers.reviewing.take().context("迁移审阅已失效")?;
                if review.cancel.check().is_err() {
                    return self.refresh_transfer(id);
                }
                if let Some(draft) = self
                    .transfers
                    .drafts
                    .get_mut(&id)
                    .filter(|draft| draft.id == review.draft)
                {
                    match result {
                        Ok(task) => draft.review = Some(task),
                        Err(error) => match error.downcast::<CategoryApproval>() {
                            Ok(approval) => {
                                draft.category_approval = Some(approval);
                                draft.error = "目标库需要对应的分类目录";
                            }
                            Err(error) => draft.error = text(&error),
                        },
                    }
                }
                self.refresh_transfer(id)
            }
            Report::Progress(token, progress) => {
                let Some(run) = self.transfers.running.as_mut().filter(|r| r.token == token) else {
                    return Ok(());
                };
                run.progress = Some(progress);
                let id = run.id;
                self.refresh_transfer(id)
            }
            Report::Journal(token, control, intent, accept) => {
                let result = self.transfer_checkpoint(token, &control, |core, mut task| {
                    task.intent = *intent;
                    core.transfers.placed(&core.db, task)?;
                    core.update_file_claims()
                });
                let _ = accept.send(result.is_ok());
                if result.is_ok() {
                    if let Some(id) = self.transfers.running.as_ref().map(|job| job.id) {
                        self.refresh_transfer(id)?;
                    }
                }
                Ok(())
            }
            Report::Switch(token, control, verification, accept) => {
                let result = self.transfer_checkpoint(token, &control, |core, mut task| {
                    ensure!(
                        core.steam_mutations_allowed(),
                        crate::catalog::SteamProtectionIncomplete
                    );
                    switch(&core.db, &mut task, &verification)?;
                    core.transfers.pending.insert(task.id(), task);
                    Ok(())
                });
                let _ = accept.send(result.is_ok());
                if result.is_ok() {
                    self.reload()?;
                    if let Some(id) = self.transfers.running.as_ref().map(|job| job.id) {
                        self.refresh_transfer(id)?;
                    }
                }
                Ok(())
            }
            Report::OldCopy(token, task, policy, verify) => {
                if self
                    .transfers
                    .running
                    .as_ref()
                    .is_none_or(|run| run.token != token)
                {
                    return Ok(());
                }
                let run = self.transfers.running.take().context("旧副本核对已失效")?;
                let id = run.id;
                let result = run.cancel.check().and(verify).and_then(|proof| {
                    ensure!(
                        self.steam_mutations_allowed(),
                        crate::catalog::SteamProtectionIncomplete
                    );
                    restore_binding(&self.db, &task, &policy, &proof)
                });
                self.update_file_claims()?;
                let message = if result.is_ok() {
                    self.reload()?;
                    self.invalidate_usage(id)?;
                    "游戏已指向经核对的旧副本"
                } else {
                    "无法安全核对旧副本，当前登记位置已保留"
                };
                self.transfers.last = Some((id, message));
                self.local_banner("跨盘迁移", message);
                self.refresh_transfer(id)
            }
            Report::Finished(token, intent, result) => {
                if self
                    .transfers
                    .running
                    .as_ref()
                    .is_none_or(|r| r.token != token)
                {
                    return Ok(());
                }
                let run = self.transfers.running.take().context("迁移任务已失效")?;
                let id = run.id;
                let note = if let Err(ref problem) = result {
                    text(problem)
                } else {
                    match intent.phase {
                        Phase::KeptBoth => "已结束，保留可见的游戏目录",
                        Phase::Done => "迁移已完成，游戏已使用目标位置",
                        _ => "迁移已暂停，请核对两处位置",
                    }
                };
                self.transfers.last = Some((id, note));
                let operation = intent.id();
                if let Some(mut task) = self.transfers.pending.get(&id).cloned() {
                    task.intent = *intent;
                    if self.transfers.placed(&self.db, task).is_err() {
                        self.update_file_claims()?;
                        self.local_banner("跨盘迁移", "未能保存结果，请重新核对迁移");
                        return self.refresh_transfer(id);
                    }
                }
                self.update_file_claims()?;
                self.transfers.retire_draft(id);
                self.invalidate_usage(id)?;
                self.banner(Toast {
                    id: format!("migration:{operation}"),
                    title: "跨盘迁移".into(),
                    body: note.into(),
                    ..Default::default()
                });
                self.refresh_transfer(id)
            }
        }
    }

    fn transfer_checkpoint(
        &mut self,
        token: Uuid,
        control: &ControlRequest,
        change: impl FnOnce(&mut Self, Transfer) -> Result<()>,
    ) -> Result<()> {
        let run = self
            .transfers
            .running
            .as_mut()
            .filter(|r| r.token == token)
            .context("迁移任务已过期")?;
        run.cancel.check()?;
        ensure!(control.claim(&mut run.last_control), "迁移控制请求已过期");
        let task = self
            .transfers
            .pending
            .get(&run.id)
            .context("迁移登记已丢失")?
            .clone();
        change(self, task)
    }

    fn refresh_transfer(&mut self, id: Uuid) -> Result<()> {
        if self.pages.view(STORAGE) == Some(View::LibraryTransfer(id)) {
            self.render_page(STORAGE)?;
        }
        Ok(())
    }
}

fn missing_current(task: &Transfer) -> Result<bool> {
    let target = task.intent.destination().context("缺少已迁移目标目录")?;
    let origin = task.after.as_ref().context("缺少新位置身份")?;
    Ok(origin.open_verified(target).is_err())
}

fn restore_binding(
    db: &rusqlite::Connection,
    task: &Transfer,
    policy: &Policy,
    verified: &OldCopy,
) -> Result<()> {
    let tx = Transaction::new_unchecked(db, rusqlite::TransactionBehavior::Immediate)?;
    let mut current = db::get(&tx, &task.id().to_string())?.context("游戏已移除")?;
    task.assert_record(&current)?;
    ensure!(
        task.switched
            && missing_current(task)?
            && task.before.origin.as_ref() == Some(&verified.origin),
        "游戏目录身份或目标可用性已变化"
    );
    ensure!(
        wdeck_archive_ui::policy(&tx, task.id())? == *policy,
        "存档配置已变化"
    );
    task.verify_source()?;
    if let Some(library) = task.before.managed.as_ref() {
        library.origin.open_verified(&library.root)?;
    }
    verified.recheck()?;
    current.install.root = task.before.root.clone();
    current.install.origin = Some(verified.origin.clone());
    current.install.managed = task.before.managed.clone();
    current.install.position_version = current
        .install
        .position_version
        .checked_add(1)
        .context("位置版本已耗尽")?;
    current.available = true;
    db::save(&tx, &current)?;
    tx.execute(
        "UPDATE current_directory_proofs SET position=?2,data=?3 WHERE installation=?1",
        params![
            task.id().to_string(),
            i64::try_from(current.install.position_version)?,
            serde_json::to_string(&verified.origin)?
        ],
    )?;
    ensure!(tx.changes() == 1, "迁移目录证明已变化");
    wdeck_archive_ui::revoke_uninstall_review(&tx, task.id())?;
    verified.recheck()?;
    ensure!(missing_current(task)?, "新游戏位置已连接，请重新核对");
    tx.commit()?;
    Ok(())
}

fn amount(bytes: u64) -> String {
    format!("{:.1} MiB", bytes as f64 / 1_048_576.0)
}

fn task_text(last: Option<(Uuid, &'static str)>, id: Uuid, fallback: &'static str) -> &'static str {
    last.filter(|(task, _)| *task == id)
        .map_or(fallback, |(_, message)| message)
}

fn transfer_paths(page: &mut Page, task: &Transfer) {
    for (key, label, path) in [
        ("source", "原目录", task.intent.source()),
        ("destination", "目标目录", task.intent.destination()),
        ("entry", "启动程序", task.before.relative_entry().ok()),
    ] {
        if let Some(path) = path {
            page.push(
                Field::new(key, label)
                    .note(path.to_string_lossy())
                    .readonly(),
            );
        }
    }
    page.push(
        Field::new("target-volume", "目标卷挂载点")
            .note(task.target_mount.to_string_lossy())
            .readonly(),
    );
    page.push(
        Field::new("target-free", "核对时卷可用空间")
            .value(amount(task.available))
            .readonly(),
    );
    page.push(
        Field::new("file-count", "待复制内容")
            .value(format!(
                "{} 项 · {}",
                task.intent.entries,
                amount(task.intent.bytes)
            ))
            .readonly(),
    );
}

fn text(error: &anyhow::Error) -> &'static str {
    if error.is::<crate::catalog::SteamProtectionIncomplete>() {
        return crate::catalog::STEAM_PROTECTION_INCOMPLETE;
    }
    match wdeck_storage::issue(error) {
        Issue::NoSpace => "目标卷的可用空间不足",
        Issue::Conflict => "目标目录已存在，请更换目标或文件夹名",
        Issue::Unsupported => "此位置不支持跨盘迁移。同盘操作可使用现有的移动或重命名入口",
        Issue::Review => "需核对目标库分类目录，或者文件系统状态已变化",
        Issue::Cancelled => "已停止后续步骤，请核对两处位置",
        Issue::Limit => "文件数量超过可安全核验的范围",
        Issue::SourceChanged => "目录已变化或仍在使用，请重新核对",
        _ => "无法验证目录、入口或旧位置。请核对后继续",
    }
}

pub(super) fn acknowledgement<T>(
    sender: &Sender<T>,
    sequence: u64,
    ttl: Duration,
    report: impl FnOnce(ControlRequest, Sender<bool>) -> T,
) -> Result<()> {
    let request = ControlRequest::new(sequence, ttl);
    let (accept, receive) = bounded(1);
    sender
        .send_deadline(report(request.clone(), accept), request.expires)
        .map_err(|_| anyhow::anyhow!("迁移日志暂不可用"))?;
    let response = receive.recv_deadline(request.expires);
    request.revoke();
    ensure!(response?, "迁移日志或游戏位置已变化");
    Ok(())
}

fn do_work(
    sender: Sender<Report>,
    token: Uuid,
    mut task: Transfer,
    job: Job,
    home: PathBuf,
    protected: Vec<PathBuf>,
    cancel: Cancellation,
) {
    let protected = if matches!(job, Job::Execute | Job::Recheck) {
        match crate::catalog::live_steam_protection(protected) {
            Ok(roots) => roots,
            Err(error) => {
                let _ = sender.send(Report::Finished(token, Box::new(task.intent), Err(error)));
                return;
            }
        }
    } else {
        protected
    };
    let progress = sender.clone();
    let options = WorkOptions {
        progress: Some(Arc::new(move |current| {
            let _ = progress.try_send(Report::Progress(token, current));
        })),
        ..Default::default()
    };
    let run = files::Execution {
        home: &home,
        protected: &protected,
        cancel: &cancel,
        options: &options,
        source_scope: Some(&task.source_scope),
    };
    let mut switched = task.switched;
    let sequence = Cell::new(0u64);
    let next = || {
        let step = sequence.get() + 1;
        sequence.set(step);
        step
    };
    let checkpoint = |state: &Intent| -> Result<()> {
        cancel.check()?;
        acknowledgement(&sender, next(), CONTROL_TIMEOUT, |control, accept| {
            Report::Journal(token, control, Box::new(state.clone()), accept)
        })?;
        if !state.complete() && state.phase != Phase::Retired {
            crate::catalog::recheck_steam_scope(&protected, state.claims())?;
        }
        if state.has_published_copy() && !switched {
            let proof = state.verify_library_publication(
                task.before.relative_entry()?,
                &task.working,
                &cancel,
            )?;
            crate::catalog::recheck_steam_scope(&protected, state.claims())?;
            acknowledgement(&sender, next(), CONTROL_TIMEOUT, |control, accept| {
                Report::Switch(token, control, Box::new(proof), accept)
            })?;
            switched = true;
        }
        Ok(())
    };
    let result = match job {
        Job::Execute => task.intent.execute(&run, checkpoint),
        Job::Recheck => task.intent.resume_library_copy(&run, checkpoint),
        Job::Keep => {
            let visible = task.intent.keep_visible(&cancel);
            if visible.is_err() && !task.switched {
                (|| {
                    task.intent.keep_uncommitted_library_source(
                        task.before.origin.as_ref().context("缺少来源身份")?,
                        &task.source_scope,
                        task.before.relative_entry()?,
                        &task.working,
                        &cancel,
                    )
                })()
            } else {
                visible
            }
        }
    };
    let _ = sender.send(Report::Finished(token, Box::new(task.intent), result));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use wdeck_storage::RootIdentity;

    #[test]
    fn a_queued_control_request_cannot_start_after_the_worker_times_out() -> Result<()> {
        let home = tempfile::tempdir()?;
        let folder = files::Folder::capture(home.path(), home.path())?;
        let intent = files::review(
            files::Request {
                kind: files::Kind::NewFile,
                source: None,
                target: Some((&folder, "outside")),
            },
            &[],
            &Cancellation::default(),
        )?;
        let (send, queued) = bounded(1);
        let run = Uuid::new_v4();
        assert!(
            acknowledgement(&send, 1, Duration::from_millis(20), |control, accept| {
                Report::Journal(run, control, Box::new(intent), accept)
            })
            .is_err()
        );
        let Report::Journal(token, expired, _, _) = queued.try_recv()? else {
            anyhow::bail!("expected a queued control request");
        };
        assert_eq!(run, token);
        let mut last = 0;
        assert!(!expired.claim(&mut last));
        assert_eq!(last, 0);
        let live = ControlRequest::new(2, Duration::from_secs(2));
        assert!(live.claim(&mut last));
        assert!(!live.claim(&mut last));
        assert!(!ControlRequest::new(1, Duration::from_secs(2)).claim(&mut last));
        assert_eq!(last, 2);
        Ok(())
    }

    #[test]
    #[ignore = "requires a second supported local filesystem"]
    fn migrated_game_keeps_current_metadata_and_recovers_before_retiring_the_source() -> Result<()>
    {
        let source = tempfile::tempdir()?;
        let volume = std::env::var_os("WDECK_FILE_ACTIONS_TEST_VOLUME")
            .context("missing temporary second volume")?;
        let target = tempfile::tempdir_in(volume)?;
        let data = source.path().join("data");
        let old_library = source.path().join("Games");
        let root = old_library.join("OTHER/fixture");
        let entry = PathBuf::from("bin/game");
        let working = PathBuf::from("bin");
        std::fs::create_dir(&data)?;
        std::fs::create_dir_all(root.join("bin"))?;
        std::fs::write(root.join(&entry), b"#!/bin/sh\nexit 0\n")?;
        std::fs::set_permissions(root.join(&entry), std::fs::Permissions::from_mode(0o755))?;
        std::fs::write(root.join("portable-save"), b"portable contents")?;
        std::fs::write(root.join("large-content"), vec![21; 8 * 1024 * 1024])?;
        let origin = RootIdentity::capture(&root)?;
        let install = Installation {
            native_id: None,
            category: "OTHER".into(),
            details: Default::default(),
            managed: Some(ManagedRoot {
                root: old_library.clone(),
                origin: RootIdentity::capture(&old_library)?,
            }),
            position_version: 3,
            id: Uuid::new_v4(),
            name: "Test fixture".into(),
            developer: String::new(),
            root: root.clone(),
            origin: Some(origin.clone()),
            entry: entry.clone(),
            runner: Runner::Native,
            art: Default::default(),
            vndb_work: None,
            vndb_release: None,
        };
        let db = rusqlite::Connection::open_in_memory()?;
        db::configure(&db)?;
        let id = install.id;
        let record = Record {
            install: install.clone(),
            steam: None,
            favorite: false,
            options: db::Options {
                working_dir: "bin".into(),
                ..Default::default()
            },
            title_override: false,
            art_overrides: 0,
            hidden: false,
            last_played: 0,
            added: 0,
            available: true,
        };
        db::save(&db, &record)?;
        let cancel = Cancellation::default();
        let source_scope = wdeck_storage::MoveRoots::default()
            .with_managed_library(&old_library, &RootIdentity::capture(&old_library)?)?
            .source_scope(&root)?;
        assert!(!storage::needs_cross_volume(
            &root,
            &origin,
            &source_scope,
            &old_library,
            source.path()
        )?);
        assert!(storage::needs_cross_volume(
            &root,
            &origin,
            &source_scope,
            target.path(),
            source.path()
        )?);
        let request = |approval| MoveRequest {
            source: &root,
            origin: &origin,
            source_scope: &source_scope,
            entry: &entry,
            working: &working,
            home: source.path(),
            library: target.path(),
            category: "OTHER",
            name: "fixture",
            category_approval: approval,
        };
        let approval = match storage::review_move(request(None), &[], &cancel) {
            Err(error) => error.downcast::<CategoryApproval>()?,
            Ok(_) => anyhow::bail!("unprepared category was unexpectedly present"),
        };
        let original_library = source.path().join("original-library");
        std::fs::rename(&old_library, &original_library)?;
        std::fs::create_dir_all(old_library.join("OTHER"))?;
        std::fs::rename(original_library.join("OTHER/fixture"), &root)?;
        assert_eq!(RootIdentity::capture(&root)?, origin);
        assert!(storage::review_move(request(Some(&approval)), &[], &cancel).is_err());
        assert!(!target.path().join("OTHER").exists());
        std::fs::rename(&root, original_library.join("OTHER/fixture"))?;
        std::fs::remove_dir(old_library.join("OTHER"))?;
        std::fs::remove_dir(&old_library)?;
        std::fs::rename(original_library, &old_library)?;

        let displaced = target.path().with_extension("original");
        std::fs::rename(target.path(), &displaced)?;
        std::fs::create_dir(target.path())?;
        assert!(storage::review_move(request(Some(&approval)), &[], &cancel).is_err());
        assert!(!target.path().join("OTHER").exists());
        assert!(!displaced.join("OTHER").exists());
        std::fs::remove_dir(target.path())?;
        std::fs::rename(displaced, target.path())?;
        let reviewed = storage::review_move(request(Some(&approval)), &[], &cancel)
            .context("review of the original library and restored target")?;
        let mut task = Transfer {
            intent: reviewed.intent,
            before: install,
            source_scope: source_scope.clone(),
            working_setting: "bin".into(),
            working: working.clone(),
            policy: wdeck_archive_ui::policy(&db, id)?,
            target: ManagedRoot {
                root: target.path().into(),
                origin: reviewed.library,
            },
            target_mount: reviewed.target_mount,
            available: reviewed.available,
            after: None,
            switched: false,
        };
        let mut runtime = Transfers::open(&db, &data)?;
        let marker = data
            .join("filesystem-operations")
            .join(format!("game-{}", task.intent.id()));
        std::fs::write(&marker, b"invalid test marker")?;
        assert!(runtime.placed(&db, task.clone()).is_err());
        assert!(runtime.blocks(id));
        assert_eq!(runtime.claims().count(), 2);
        std::fs::remove_file(marker)?;
        runtime.placed(&db, task.clone())?;
        assert!(file_tasks::FileTasks::open(&db, &data, None).is_err());

        let interrupted = Cancellation::default();
        let stop_copy = interrupted.clone();
        let options = WorkOptions {
            progress: Some(Arc::new(move |current| {
                if current.phase == wdeck_storage::WorkPhase::Copy {
                    stop_copy.cancel();
                }
            })),
            ..Default::default()
        };
        let interrupted_run = files::Execution {
            home: source.path(),
            protected: &[],
            cancel: &interrupted,
            options: &options,
            source_scope: Some(&source_scope),
        };
        let mut partial = task.intent.clone();
        assert!(partial.execute(&interrupted_run, |_| Ok(())).is_err());
        let room = partial
            .staging_path()
            .context("copy did not record its temporary workspace")?
            .to_path_buf();
        assert!(room.join("payload").exists());
        task.intent = partial;
        runtime.placed(&db, task.clone())?;
        drop(runtime);
        let mut runtime = Transfers::open(&db, &data)?;
        let mut stopped = runtime
            .pending
            .get(&id)
            .context("partial game migration was not recovered")?
            .clone();
        assert!(stopped.intent.keep_visible(&cancel).is_err());
        stopped.intent.keep_uncommitted_library_source(
            &origin,
            &source_scope,
            &entry,
            &stopped.working,
            &cancel,
        )?;
        runtime.placed(&db, stopped)?;
        assert!(!runtime.blocks(id));
        assert!(root.join(&entry).exists());
        assert!(room.join("payload").exists());
        assert!(runtime
            .recent
            .front()
            .and_then(|receipt| receipt.intent.staging_path())
            .is_some());
        file_tasks::FileTasks::open(&db, &data, None)?;

        task.intent = storage::review_move(request(None), &[], &cancel)?.intent;
        runtime.placed(&db, task.clone())?;
        let run = files::Execution {
            home: source.path(),
            protected: &[],
            cancel: &cancel,
            options: &WorkOptions::default(),
            source_scope: Some(&source_scope),
        };
        let mut operation = task.intent.clone();
        assert!(operation
            .execute(&run, |state| {
                task.intent = state.clone();
                save(&db, &task)?;
                if state.has_published_copy() {
                    let proof = state.verify_library_publication(&entry, &task.working, &cancel)?;
                    let mut latest = db::get(&db, &id.to_string())?.context("missing fixture")?;
                    latest.favorite = true;
                    latest.options.args = "recent user settings".into();
                    db::save(&db, &latest)?;
                    switch(&db, &mut task, &proof)?;
                    anyhow::bail!("interrupted before retiring old directory");
                }
                Ok(())
            })
            .is_err());
        assert!(task.switched);
        assert!(root.exists());
        let target_path = target.path().join("OTHER/fixture");
        assert_eq!(
            std::fs::read(target_path.join("portable-save"))?,
            b"portable contents"
        );
        assert_eq!(
            std::fs::metadata(target_path.join(&entry))?
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        let moved = db::get(&db, &id.to_string())?.context("missing fixture")?;
        assert_eq!(moved.install.root, target_path);
        assert_eq!(moved.install.position_version, 4);
        assert!(moved.favorite);
        assert_eq!(moved.options.args, "recent user settings");
        assert!(task.assert_record(&record).is_err());
        let origin_after = moved
            .install
            .origin
            .as_ref()
            .context("missing new origin")?;
        assert!(db::directory_registration(&db, id, origin_after)?);
        assert!(!db::directory_registration(&db, id, &origin)?);

        drop(runtime);
        let mut recovered = Transfers::open(&db, &data)?;
        assert!(recovered.blocks(id));
        assert_eq!(recovered.verified_reservations(), 1);
        assert_eq!(recovered.claims().count(), 2);
        file_tasks::FileTasks::open(&db, &data, Some(&recovered))?;
        let mut resumed = recovered
            .pending
            .get(&id)
            .context("missing recovered migration")?
            .clone();
        resumed
            .intent
            .finish_cross_volume(&run, |_| Ok(()))
            .context("continued retirement from verified original library")?;
        recovered.placed(&db, resumed)?;
        assert!(!root.exists());
        assert!(!recovered.blocks(id));

        let receipt = recovered
            .recent
            .front()
            .context("missing completed receipt")?;
        assert!(!missing_current(receipt)?);
        let mut restore = receipt.intent.restore_retired_copy()?;
        let restore_run = files::Execution {
            source_scope: None,
            ..run
        };
        restore
            .execute(&restore_run, |_| Ok(()))
            .context("restore the retired copy without authorizing another move")?;
        assert!(root.join("portable-save").exists());
        assert!(target_path.join("portable-save").exists());

        let offline = target.path().join("OTHER/disconnected");
        std::fs::rename(&target_path, &offline)?;
        assert!(missing_current(receipt)?);
        let proof = receipt
            .intent
            .verify_old_copy(&entry, &receipt.working, &[], &cancel)?;
        restore_binding(&db, receipt, &wdeck_archive_ui::policy(&db, id)?, &proof)
            .context("rebind the verified old copy")?;
        let mut reverted =
            db::get(&db, &id.to_string())?.context("missing original installation")?;
        assert_eq!(reverted.install.position_version, 5);
        assert_eq!(reverted.install.root, root);
        assert!(reverted.favorite);
        assert!(offline.join("portable-save").exists());
        drop(proof);
        let renamed = old_library.join("OTHER/renamed");
        std::fs::rename(&root, &renamed)?;
        reverted.install.root = renamed;
        reverted.install.position_version += 1;
        db::save(&db, &reverted)?;
        assert!(db::directory_registration(&db, id, &origin)?);
        assert!(!db::directory_registration(&db, id, origin_after)?);
        db.execute("DELETE FROM library WHERE id=?1", [id.to_string()])?;
        assert!(!db::directory_registration(&db, id, &origin)?);
        Ok(())
    }
}
