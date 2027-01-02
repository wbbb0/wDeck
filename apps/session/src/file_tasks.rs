mod media;

use super::*;
use crate::{
    library_transfer::{acknowledgement, ControlRequest},
    workers::directory::FileActionPage,
};
use std::{cell::Cell, path::Path, sync::Arc};
use wdeck_protocol::{FileActionCommand, FileActionEvent, FileActionKind};
use wdeck_storage::file_actions::{
    self as storage, Folder, Intent, Kind, Phase, PreservedPath, Row,
};
use wdeck_storage::{Cancellation, Issue, WorkOptions};

const MAX_HISTORY: usize = 128;
const MAX_HISTORY_BYTES: usize = 8 * 1024 * 1024;
const RECOVERY_RECORD_HEADROOM: usize = 2048;
const MAX_AGE: i64 = 30 * 24 * 60 * 60 * 1000;
const MARK_TIME: Duration = Duration::from_secs(15 * 60);

pub(super) fn install_schema(db: &rusqlite::Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS file_actions (
            id TEXT PRIMARY KEY NOT NULL,
            updated INTEGER NOT NULL,
            settled INTEGER NOT NULL CHECK (settled IN (0,1)),
            data TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS file_action_age ON file_actions(settled, updated);
        CREATE TABLE IF NOT EXISTS media_batches (
            id TEXT PRIMARY KEY NOT NULL,
            updated INTEGER NOT NULL,
            settled INTEGER NOT NULL CHECK (settled IN (0,1)),
            data TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS file_action_members (
            owner TEXT NOT NULL REFERENCES media_batches(id) ON DELETE CASCADE,
            restore INTEGER NOT NULL DEFAULT 0 CHECK (restore IN (0,1,2)),
            media TEXT NOT NULL,
            data TEXT NOT NULL,
            PRIMARY KEY(owner, media)
        );
        CREATE TABLE IF NOT EXISTS library_transfers (
            id TEXT PRIMARY KEY NOT NULL,
            installation TEXT NOT NULL,
            settled INTEGER NOT NULL CHECK (settled IN (0,1)),
            data TEXT NOT NULL
        );
        CREATE UNIQUE INDEX IF NOT EXISTS active_library_transfer
            ON library_transfers(installation) WHERE settled=0;",
    )?;
    Ok(())
}

#[derive(Clone)]
struct Record {
    cost: usize,
    intent: Intent,
    updated: i64,
    settled: bool,
    note: String,
}

struct Permit {
    key: u64,
    folder: Folder,
    rows: Vec<Option<Row>>,
}

struct Mark {
    kind: Kind,
    row: Row,
    at: Instant,
    run: Option<uuid::Uuid>,
}

struct Choice {
    kind: Kind,
    row: Option<Row>,
    folder: Option<Folder>,
    label: String,
}

enum View {
    Name(Box<Choice>),
    Reading,
    Confirm(Box<Intent>),
    History(usize),
    Details(uuid::Uuid),
    Keep(uuid::Uuid),
    RestoreName(uuid::Uuid),
    DiscardStage(uuid::Uuid),
    Retire(uuid::Uuid),
    Forget(uuid::Uuid),
}

struct Reading {
    request: u64,
    cancel: Cancellation,
}

struct Running {
    id: uuid::Uuid,
    run: uuid::Uuid,
    protected: Vec<PathBuf>,
    kind: RunKind,
    last_control: u64,
    cancel: Cancellation,
    progress: Option<wdeck_storage::Progress>,
}

pub(super) enum Report {
    Media(Box<media::Update>),
    Reviewed(u64, Result<Intent>),
    Progress(uuid::Uuid, wdeck_storage::Progress),
    Checkpoint(uuid::Uuid, ControlRequest, Intent, Sender<bool>),
    Finished(uuid::Uuid, Intent, Result<()>),
}

pub(super) struct FileTasks {
    browser: Option<(u64, u64)>,
    browser_serial: Option<u64>,
    permit: Option<Permit>,
    mark: Option<Mark>,
    view: Option<View>,
    wire: Option<Page>,
    serial: u64,
    reading: Option<Reading>,
    running: Option<Running>,
    records: std::collections::BTreeMap<uuid::Uuid, Record>,
    markers: wdeck_storage::fs::Dir,
    media_epoch: Arc<std::sync::atomic::AtomicU64>,
    pub reports: Receiver<Report>,
    send: Sender<Report>,
}

impl FileTasks {
    pub(super) fn open(
        db: &rusqlite::Connection,
        data: &Path,
        recovered: Option<&library_transfer::Transfers>,
    ) -> Result<Self> {
        let undecided: i64 = db.query_row(
            "SELECT COUNT(*) FROM library_transfers WHERE settled=0",
            [],
            |row| row.get(0),
        )?;
        ensure!(
            usize::try_from(undecided).ok()
                == Some(recovered.map_or(0, library_transfer::Transfers::verified_reservations)),
            "unfinished game migrations must have verified startup reservations"
        );
        let (send, reports) = bounded(8);
        // A v8 rollback can fill the ordinary ledger without seeing our
        // batches. Bound each on load and admit new work against their sum.
        let mut records = std::collections::BTreeMap::new();
        for (media, query) in [
            (
                false,
                "SELECT data,updated,settled FROM file_actions LIMIT 129",
            ),
            (
                true,
                "SELECT data,updated,settled FROM media_batches LIMIT 129",
            ),
        ] {
            let mut load = db.prepare(query)?;
            let mut rows = load.query([])?;
            let mut size = 0usize;
            let mut count = 0;
            while let Some(row) = rows.next()? {
                let data: String = row.get(0)?;
                let intent = serde_json::from_str::<Intent>(&data)?;
                ensure!(intent.batch.is_some() == media, "misplaced file action");
                let mut cost = data.len();
                if let Some(batch) = &intent.batch {
                    ensure!(
                        (1..=wdeck_storage::media::MAX_BATCH).contains(&batch.total)
                            && batch.reserved <= MAX_HISTORY_BYTES,
                        "invalid media batch"
                    );
                    cost += batch.reserved;
                }
                size += cost;
                count += 1;
                ensure!(
                    count <= MAX_HISTORY && size <= MAX_HISTORY_BYTES,
                    "file operation journal exceeds limit"
                );
                let settled = row.get(2)?;
                let id = intent.id();
                let record = Record {
                    cost,
                    intent,
                    updated: row.get(1)?,
                    settled,
                    note: if settled {
                        String::new()
                    } else {
                        "上次操作已中断，请核对磁盘状态".into()
                    },
                };
                ensure!(
                    records.insert(id, record).is_none(),
                    "duplicate file action"
                );
            }
        }
        let root = wdeck_storage::fs::Dir::open(data)?;
        let markers = root.ensure_child(std::ffi::OsStr::new("filesystem-operations"), 0o700)?;
        markers.check_private()?;
        root.sync()?;
        for marker in markers.entries(MAX_HISTORY * 2)? {
            let name = marker
                .to_str()
                .context("invalid filesystem operation marker")?;
            let id = name
                .strip_prefix("file-")
                .or_else(|| name.strip_prefix("media-"))
                .and_then(|id| uuid::Uuid::parse_str(id).ok());
            if let Some(id) = id {
                let record = records
                    .get(&id)
                    .context("filesystem operation marker has no ledger record")?;
                let file = markers.read(&marker)?;
                ensure!(
                    file.metadata()?.is_file() && file.metadata()?.len() == 0,
                    "invalid filesystem operation marker"
                );
                if record.settled {
                    markers.unlink(&marker, false)?;
                }
            }
        }
        markers.sync()?;
        let state = Self {
            browser: None,
            browser_serial: None,
            permit: None,
            mark: None,
            view: None,
            wire: None,
            serial: 0,
            reading: None,
            running: None,
            records,
            reports,
            send,
            markers,
            media_epoch: Arc::default(),
        };
        for record in state.records.values().filter(|record| !record.settled) {
            state.marker(record.intent.id(), false)?;
        }
        Ok(state)
    }

    pub(super) fn claims(&self) -> Vec<PathBuf> {
        self.records
            .values()
            .filter(|record| !record.settled)
            .flat_map(|record| record.intent.claims().map(Path::to_path_buf))
            .collect()
    }

    pub(super) fn steam_protection_changed(&self, complete: bool, added: &[PathBuf]) {
        if let Some(run) = self.running.as_ref().filter(|run| run.kind.writes()) {
            let paths = self
                .records
                .get(&run.id)
                .into_iter()
                .flat_map(|record| record.intent.claims());
            if crate::catalog::steam_protection_revoked(complete, added, paths) {
                run.cancel.cancel();
            }
        }
    }

    pub(super) fn blocks_switch(&self) -> bool {
        self.reading.is_some() || self.view.is_some() || self.busy()
    }

    pub(super) fn busy(&self) -> bool {
        self.running.is_some()
    }

    pub(super) fn retire_focus(&mut self) {
        self.browser = None;
        self.browser_serial = None;
        self.permit = None;
        self.mark = None;
        self.drop_view();
    }

    fn drop_view(&mut self) {
        if let Some(read) = self.reading.as_ref() {
            read.cancel.cancel();
        }
        self.view = None;
        self.wire = None;
    }

    pub(super) fn network_browser(&self, epoch: u64, browser: u64) -> bool {
        browser != 0 && self.browser == Some((epoch, browser))
    }

    pub(super) fn local_browser(&self, epoch: u64, selection: LocalSelection) -> bool {
        self.browser_page(epoch, selection.browser, selection.serial)
    }

    pub(super) fn browser_page(&self, epoch: u64, browser: u64, serial: u64) -> bool {
        self.network_browser(epoch, browser) && self.browser_serial == Some(serial)
    }

    pub(super) fn can_pick_patch(&self, epoch: u64, browser: u64, serial: u64) -> bool {
        self.browser_page(epoch, browser, serial) && !self.blocks_switch()
    }

    pub(super) fn browsing(&mut self, epoch: u64, request: &BrowseRequest) -> bool {
        if self.browser != Some((epoch, request.browser)) || request.file.is_some() {
            return false;
        }
        self.browser_serial = Some(request.serial);
        self.permit = None;
        true
    }

    pub(super) fn offered(
        &mut self,
        epoch: u64,
        browser: u64,
        serial: u64,
        proof: FileActionPage,
    ) -> Option<FileActionEvent> {
        if self.browser != Some((epoch, browser)) || self.browser_serial != Some(serial) {
            return None;
        }
        self.serial += 1;
        let rows = proof.rows.iter().map(Option::is_some).collect();
        self.permit = Some(Permit {
            key: self.serial,
            folder: proof.folder,
            rows: proof.rows,
        });
        Some(FileActionEvent::Permit {
            browser,
            serial,
            token: self.serial,
            rows,
        })
    }

    fn take_finished(&mut self, token: uuid::Uuid, id: uuid::Uuid) -> Option<Running> {
        if self
            .running
            .as_ref()
            .is_some_and(|run| run.run == token && run.id == id)
        {
            return self.running.take();
        }
        None
    }

    fn forget_record(&mut self, db: &rusqlite::Connection, id: uuid::Uuid) -> Result<()> {
        let record = self.records.get(&id).context("missing file action")?;
        ensure!(record.settled, "cannot forget unsettled action");
        self.marker(id, true)?;
        let tx = db.unchecked_transaction()?;
        if record.intent.batch.is_some() {
            tx.execute(
                "DELETE FROM file_action_members WHERE owner=?1",
                [id.to_string()],
            )?;
            tx.execute(
                "DELETE FROM media_batches WHERE id=?1 AND settled=1",
                [id.to_string()],
            )?;
        } else {
            tx.execute(
                "DELETE FROM file_actions WHERE id=?1 AND settled=1",
                [id.to_string()],
            )?;
        }
        tx.commit()?;
        self.records.remove(&id);
        Ok(())
    }

    fn trim_history(&mut self, db: &rusqlite::Connection, max: usize, needed: usize) -> Result<()> {
        loop {
            let pressure = self.records.len() >= max
                || self.records.values().map(|r| r.cost).sum::<usize>() + needed
                    > MAX_HISTORY_BYTES;
            let now = db::now();
            let oldest = self
                .records
                .values()
                .filter(|record| {
                    record.settled
                        && !record.intent.has_preserved_stage()
                        && record
                            .intent
                            .undo_of()
                            .is_none_or(|parent| !self.records.contains_key(&parent))
                })
                .filter(|record| {
                    let inverse = self
                        .records
                        .values()
                        .find(|other| other.intent.undo_of() == Some(record.intent.id()));
                    let expired = now.saturating_sub(record.updated) > MAX_AGE;
                    let dispensable =
                        !record.intent.admits_undo() || inverse.is_some_and(|r| r.settled);
                    inverse.is_none_or(|r| r.settled) && (expired || (pressure && dispensable))
                })
                .min_by_key(|record| record.updated)
                .map(|record| record.intent.id());
            let Some(oldest) = oldest else {
                return Ok(());
            };
            self.forget_record(db, oldest)?;
        }
    }

    fn marker(&self, id: uuid::Uuid, settled: bool) -> Result<()> {
        let prefix = if self
            .records
            .get(&id)
            .is_some_and(|r| r.intent.batch.is_some())
        {
            "media"
        } else {
            "file"
        };
        let name = format!("{prefix}-{id}");
        let name = std::ffi::OsStr::new(&name);
        if self.markers.has_name(name)? {
            ensure!(
                self.markers.read(name)?.metadata()?.len() == 0,
                "invalid filesystem operation marker"
            );
            if settled {
                self.markers.unlink(name, false)?;
            }
        } else if !settled {
            self.markers.create_file(name, 0o600)?.sync_all()?;
        }
        self.markers.sync()?;
        Ok(())
    }

    fn record(
        &mut self,
        db: &rusqlite::Connection,
        mut intent: Intent,
        settled: bool,
        note: String,
    ) -> Result<()> {
        let id = intent.id();
        let release = settled && !intent.admits_undo() && intent.batch.is_some();
        if let Some(batch) = intent.batch.as_mut().filter(|_| release) {
            batch.reserved = 0;
        }
        let data = serde_json::to_string(&intent)?;
        let cost = data.len() + intent.batch.as_ref().map_or(0, |b| b.reserved);
        if !self.records.contains_key(&id) {
            let max = if intent.undo_of().is_some() {
                MAX_HISTORY
            } else {
                MAX_HISTORY - 1
            };
            let needed = cost + if settled { 0 } else { RECOVERY_RECORD_HEADROOM };
            ensure!(
                needed <= MAX_HISTORY_BYTES,
                "file operation journal is full"
            );
            self.trim_history(db, max, needed)?;
            ensure!(
                self.records.len() < max
                    && self.records.values().map(|r| r.cost).sum::<usize>() + needed
                        <= MAX_HISTORY_BYTES,
                "file operation journal is full"
            );
        } else {
            // A recovery must still fit its own ledger even after v8 has
            // independently used all ordinary slots during a rollback.
            let other = self
                .records
                .values()
                .filter(|r| {
                    r.intent.id() != id && r.intent.batch.is_some() == intent.batch.is_some()
                })
                .map(|r| r.cost)
                .sum::<usize>();
            ensure!(
                other + cost <= MAX_HISTORY_BYTES,
                "file operation journal is full"
            );
        }
        let updated = db::now();
        let tx = db.unchecked_transaction()?;
        let sql = if intent.batch.is_some() {
            "INSERT INTO media_batches(id,updated,settled,data) VALUES(?1,?2,?3,?4)
            ON CONFLICT(id) DO UPDATE SET updated=excluded.updated,settled=excluded.settled,data=excluded.data"
        } else {
            "INSERT INTO file_actions(id,updated,settled,data) VALUES(?1,?2,?3,?4)
            ON CONFLICT(id) DO UPDATE SET updated=excluded.updated,settled=excluded.settled,data=excluded.data"
        };
        tx.execute(
            sql,
            rusqlite::params![id.to_string(), updated, settled, data],
        )?;
        if release {
            tx.execute(
                "DELETE FROM file_action_members WHERE owner=?1",
                [id.to_string()],
            )?;
        }
        tx.commit()?;
        self.media_epoch
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        self.records.insert(
            id,
            Record {
                cost,
                intent,
                updated,
                settled,
                note,
            },
        );
        self.marker(id, settled)
    }

    fn present(&mut self, ui: &clients::Clients) {
        self.serial += 1;
        let page = self
            .view
            .as_ref()
            .map(|view| self.render(view, self.serial));
        self.wire = page.clone();
        ui.emit(
            Role::Files,
            Event::FileAction(FileActionEvent::Page(page.map(Box::new))),
        );
    }

    fn render(&self, view: &View, revision: u64) -> Page {
        let mut page = Page::new("organize", "文件操作").style(Style::Dialog);
        page.revision = revision;
        match view {
            View::Name(choice) => {
                page.title = label(choice.kind).into();
                page.push(
                    Field::new("organize-name", "名称")
                        .edit(255)
                        .value(&choice.label),
                );
                page.push(action("organize-plan", "核对操作").confirm(Emphasis::Primary));
            }
            View::Reading => page.note = "正在核对文件、目录与挂载".into(),
            View::Confirm(intent) => {
                page.style = Style::Confirm;
                page.title = intent_label(intent).into();
                if let Some(path) = intent.source() {
                    page.path("organize-source", "来源", path);
                }
                if let Some(path) = intent.destination() {
                    page.path("organize-target", "目标", path);
                }
                if intent.cross_volume() && intent.kind == Kind::Move {
                    page.note = "校验副本后再处理旧源。回收站的文件仍占用原盘空间。".into();
                }
                if intent.batch.is_none() {
                    page.push(
                        Field::new("organize-size", "预计范围")
                            .value(format!("{} 项，{} 字节", intent.entries, intent.bytes))
                            .readonly(),
                    );
                }
                if !intent.reversible && intent.undo_of().is_none() {
                    page.push(
                        Field::new("organize-no-undo", "此操作完成后不可从记录撤销").readonly(),
                    );
                }
                if intent.undo_of().is_some() {
                    page.note = "先核对现有文件。遇到同名文件或内容变化时会保留当前内容。".into();
                }
                if let Some(batch) = &intent.batch {
                    page.title = "整体恢复图库媒体？".into();
                    page.note = format!("将核对并恢复整组 {} 项。目标已存在时不覆盖。", batch.done);
                }
                page.push(action("organize-confirm", "确认").confirm(Emphasis::Warning));
            }
            View::History(offset) => {
                page.title = "文件操作记录".into();
                let mut records = self.records.values().collect::<Vec<_>>();
                records.sort_unstable_by_key(|record| std::cmp::Reverse(record.updated));
                for entry in records.iter().skip(*offset).take(8) {
                    page.push(
                        Field::new(
                            format!("organize-task-{}", entry.intent.id()),
                            state_label(entry),
                        )
                        .child()
                        .value(intent_label(&entry.intent)),
                    );
                }
                if records.is_empty() {
                    page.note = "没有文件操作记录".into();
                }
                if *offset > 0 {
                    page.push(action("organize-prev", "上一页"));
                }
                if offset + 8 < records.len() {
                    page.push(action("organize-next", "下一页"));
                }
            }
            View::Details(id) => {
                if let Some(record) = self.records.get(id) {
                    let intent = &record.intent;
                    if let Some(batch) = &intent.batch {
                        return self.media_details(page, record, batch);
                    }
                    page.title = intent_label(intent).into();
                    page.note = state_label(record).into();
                    if let Some(path) = intent.source() {
                        page.path("organize-source", "来源", path);
                    }
                    if let Some(path) = intent.destination() {
                        page.path("organize-target", "目标", path);
                    }
                    if let Some(preservation) = intent.preservation() {
                        if let Some(state) = preservation.source {
                            page.push(observation(
                                "organize-original-state",
                                "来源 · 结算时",
                                state,
                            ));
                        }
                        page.push(observation(
                            "organize-output-state",
                            "目标 · 结算时",
                            preservation.destination,
                        ));
                        if let Some(state) = preservation.stage {
                            if let Some(path) = intent.preserved_stage_path() {
                                page.path("organize-staging", "保留的暂存位置", &path);
                            }
                            page.push(observation(
                                "organize-stage-state",
                                "暂存 · 最近核对",
                                state,
                            ));
                        }
                    } else if !record.settled {
                        if let Some(path) = intent.staging_path() {
                            page.path("organize-staging", "本次暂存位置", path);
                        }
                        if let Some(path) = intent.case_intermediate_path() {
                            page.path("organize-interim", "改名中间位置", path);
                        }
                    }
                    if let Some(path) = intent.recycle_receipt_path() {
                        page.path("organize-trash-receipt", "关联的回收票据位置", path);
                    }
                    if let Some(job) = self.running.as_ref().filter(|job| job.id == *id) {
                        if let Some(progress) = job.progress {
                            page.progress =
                                format!("已处理 {} 字节 · {} 项", progress.bytes, progress.entries);
                        }
                        page.push(action("organize-stop", "请求取消"));
                    } else if !record.settled {
                        page.push(action("organize-recheck", "重新核对"));
                        if intent.can_recover_case_rename() {
                            page.push(action("organize-restore-name", "核对并恢复原名"));
                        }
                        if intent.can_preserve_interrupted_copy() {
                            page.push(action("organize-keep", "保留暂存并结束"));
                            if intent.can_discard_interrupted_copy() {
                                page.push(action("organize-discard-stage", "核验并清理本次暂存"));
                            }
                        } else if intent.can_keep_visible() {
                            page.push(action("organize-keep", "保留现在的文件"));
                        }
                        if intent.has_published_copy() {
                            page.push(action("organize-retire", "核对并处理旧源"));
                        }
                    } else if intent.has_preserved_stage() {
                        page.push(action("organize-stage-recheck", "复核暂存位置"));
                    } else if intent.preservation().is_some() {
                        page.push(action("organize-forget", "移除此条记录"));
                    } else if intent.admits_undo()
                        && db::now() - record.updated <= MAX_AGE
                        && !self
                            .records
                            .values()
                            .any(|entry| entry.intent.undo_of() == Some(*id))
                    {
                        page.push(action("organize-undo", "核对撤销"));
                        page.push(action("organize-forget", "放弃从记录撤销"));
                    }
                    page.push(Field::new("organize-history", "操作记录").jump());
                }
            }
            View::Retire(id) => {
                page.style = Style::Confirm;
                page.title = "移至原卷回收站？".into();
                page.note = "已校验的目标副本会保留。旧文件在清空原卷回收站前仍占用空间。".into();
                if let Some(record) = self.records.get(id) {
                    if let Some(source) = record.intent.source() {
                        page.path("organize-source", "将移至回收站", source);
                    }
                    if let Some(target) = record.intent.destination() {
                        page.path("organize-target", "保留的目标副本", target);
                    }
                    page.push(
                        Field::new("organize-size", "旧文件大小")
                            .value(format!("{} 字节", record.intent.bytes))
                            .readonly(),
                    );
                }
                page.push(
                    action("organize-retire-confirm", "确认处理旧源").confirm(Emphasis::Warning),
                );
            }
            View::Forget(id) => {
                page.style = Style::Confirm;
                if self
                    .records
                    .get(id)
                    .is_some_and(|record| record.intent.preservation().is_some())
                {
                    page.title = "移除此条操作记录？".into();
                    page.note = "原位置已核对未发现暂存，移除记录只影响历史显示。".into();
                    page.push(
                        action("organize-forget-confirm", "移除记录").confirm(Emphasis::Warning),
                    );
                } else {
                    page.title = "放弃撤销？".into();
                    page.note = "放弃从操作记录撤销，保留当前文件和回收站内容。".into();
                    page.push(
                        action("organize-forget-confirm", "放弃撤销").confirm(Emphasis::Warning),
                    );
                }
            }
            View::Keep(id) => {
                page.style = Style::Confirm;
                if self
                    .records
                    .get(id)
                    .is_some_and(|record| record.intent.batch.is_some())
                {
                    page.title = "结束无法核实项的核对？".into();
                    page.note =
                        "当前位置和回收站内容都将保留。只有已确认回收的媒体还能从记录撤销。".into();
                } else if self
                    .records
                    .get(id)
                    .is_some_and(|record| record.intent.can_preserve_interrupted_copy())
                {
                    page.title = "保留暂存并结束？".into();
                    page.note = "核对目前可见的位置，保留现有的源、目标和暂存。确认后可重新发起操作。暂存仍占空间，可从记录查看位置，在系统文件管理中核对后再移除。".into();
                } else {
                    page.title = "保留现在的文件".into();
                    page.note = if self
                        .records
                        .get(id)
                        .is_some_and(|record| record.intent.case_intermediate_path().is_some())
                    {
                        "保留当前可见的名称和内容。若文件仍在中间位置，请从记录确认恢复原名。"
                            .into()
                    } else {
                        "结算此项操作，已发布的文件和原件均保留。".into()
                    };
                }
                page.push(action("organize-keep-confirm", "确认保留").confirm(Emphasis::Primary));
            }
            View::DiscardStage(id) => {
                page.style = Style::Confirm;
                page.title = "核验并清理本次暂存？".into();
                page.note = "只清理这一次已完整校验的暂存。若原件、暂存或磁盘身份无法确认，请保留现有文件。".into();
                if let Some(path) = self
                    .records
                    .get(id)
                    .and_then(|record| record.intent.staging_path())
                {
                    page.path("organize-staging", "将核验的暂存位置", path);
                }
                page.push(
                    action("organize-discard-stage-confirm", "确认核验并清理")
                        .confirm(Emphasis::Warning),
                );
            }
            View::RestoreName(id) => {
                page.style = Style::Confirm;
                page.title = "恢复改名前的名称？".into();
                page.note =
                    "仅在中间位置的文件身份和内容均可核对且原名空闲时恢复。已有文件会保留。".into();
                if let Some(path) = self
                    .records
                    .get(id)
                    .and_then(|record| record.intent.source())
                {
                    page.path("organize-source", "原名和位置", path);
                }
                page.push(
                    action("organize-restore-name-confirm", "确认核对并恢复")
                        .confirm(Emphasis::Warning),
                );
            }
        }
        page.push(action("organize-close", "返回").cancel());
        if page.style == Style::Confirm {
            page.cursor = "organize-close".into();
        }
        page
    }
}

fn state_label(record: &Record) -> &str {
    if !record.note.is_empty() {
        return &record.note;
    }
    match record.intent.phase {
        Phase::Approved => "已确认，准备处理",
        Phase::Prepared => "已暂存，正在校验",
        Phase::Published => "目标已发布",
        Phase::Retired => "原件已退役",
        Phase::Done => "已完成",
        Phase::KeptBoth => "当前文件已保留",
    }
}

fn observation(key: &str, label: &str, state: PreservedPath) -> Field {
    let value = match state {
        PreservedPath::Missing => "原位置未发现",
        PreservedPath::Present => "存在，身份未确认",
        PreservedPath::Verified => "已确认此任务记录的对象",
        PreservedPath::Unavailable => "位置暂不可核对",
    };
    Field::new(key, label).value(value).readonly()
}

fn action(key: impl Into<String>, label: impl Into<String>) -> Field {
    Field::new(key, label).action()
}

fn intent_label(intent: &Intent) -> &'static str {
    if let Some(batch) = &intent.batch {
        return if batch.restoring {
            "恢复图库媒体"
        } else {
            "图库批量回收"
        };
    }
    match (intent.undo_of(), intent.kind, intent.destination()) {
        (Some(_), Kind::Trash, Some(_)) => "从回收站恢复",
        (Some(_), Kind::Trash, None) => "撤销新建或复制",
        (Some(_), _, _) => "撤销名称或位置变更",
        (None, kind, _) => label(kind),
    }
}

fn label(kind: Kind) -> &'static str {
    match kind {
        Kind::NewFolder => "新建文件夹",
        Kind::NewFile => "新建空白文件",
        Kind::Rename => "重命名",
        Kind::Copy => "复制",
        Kind::Move => "移动",
        Kind::Trash => "移至回收站",
    }
}

fn requested_kind(kind: FileActionKind) -> Kind {
    match kind {
        FileActionKind::NewFolder => Kind::NewFolder,
        FileActionKind::NewFile => Kind::NewFile,
        FileActionKind::Rename => Kind::Rename,
        FileActionKind::Copy => Kind::Copy,
        FileActionKind::Move => Kind::Move,
        FileActionKind::Trash => Kind::Trash,
    }
}

#[derive(Clone, Copy)]
enum RunKind {
    Execute,
    Recheck,
    Retire,
    Keep,
    PreserveCopy,
    RecheckStage,
    RestoreName,
    DiscardStage,
}

impl RunKind {
    fn writes(self) -> bool {
        matches!(
            self,
            Self::Execute | Self::Retire | Self::RestoreName | Self::DiscardStage
        )
    }

    fn preservation_only(self) -> bool {
        matches!(self, Self::PreserveCopy | Self::RecheckStage)
    }
}

impl Core {
    pub(super) fn file_protected(&self, owner: Option<uuid::Uuid>) -> Vec<PathBuf> {
        let mut roots = self.file_protected_without_shares(owner);
        roots.extend(self.share.claims());
        roots
    }
    pub(super) fn file_protected_without_shares(&self, owner: Option<uuid::Uuid>) -> Vec<PathBuf> {
        let mut protected = self.workflow.protected_without_file_actions();
        protected.extend(self.transfers.claims());
        for record in self
            .files_tasks
            .records
            .values()
            .filter(|r| !r.settled && Some(r.intent.id()) != owner)
        {
            protected.extend(record.intent.claims().map(Path::to_path_buf));
        }
        protected.sort_unstable();
        protected.dedup();
        protected
    }

    pub(super) fn update_file_claims(&mut self) -> Result<()> {
        self.workflow.set_file_action_roots(
            self.files_tasks
                .claims()
                .into_iter()
                .chain(self.transfers.claims())
                .chain(self.share.claims())
                .collect(),
        )
    }

    pub(super) fn file_action(&mut self, epoch: u64, command: FileActionCommand) -> Result<()> {
        match command {
            FileActionCommand::Browser(browser) => {
                self.share_browser_changed(epoch, browser);
                self.files_tasks.browser = browser.map(|id| (epoch, id));
                self.files_tasks.browser_serial = None;
                self.files_tasks.permit = None;
                self.files_tasks.drop_view();
            }
            FileActionCommand::Start { permit, row, kind } => {
                let kind = requested_kind(kind);
                let Some(allowed) = self
                    .files_tasks
                    .permit
                    .as_ref()
                    .filter(|allowed| allowed.key == permit)
                else {
                    return Ok(());
                };
                let row = row.and_then(|row| allowed.rows.get(row)?.clone());
                if matches!(kind, Kind::Copy | Kind::Move) {
                    if let Some(row) = row {
                        self.files_tasks.mark = Some(Mark {
                            kind,
                            row,
                            at: Instant::now(),
                            run: None,
                        });
                        self.ui
                            .emit(Role::Files, Event::FileAction(FileActionEvent::Mark(true)));
                    }
                    return Ok(());
                }
                if matches!(kind, Kind::Trash | Kind::Rename) && row.is_none() {
                    return Ok(());
                }
                let name = row
                    .as_ref()
                    .map(|row| row.name().to_owned())
                    .unwrap_or_default();
                let choice = Choice {
                    kind,
                    row,
                    folder: (kind != Kind::Trash).then(|| allowed.folder.clone()),
                    label: name,
                };
                if kind == Kind::Trash {
                    self.review_file_action(choice)?;
                } else {
                    self.files_tasks.view = Some(View::Name(Box::new(choice)));
                    self.files_tasks.present(&self.ui);
                }
            }
            FileActionCommand::Paste(token) => {
                let Some(allowed) = self.files_tasks.permit.as_ref().filter(|p| p.key == token)
                else {
                    return Ok(());
                };
                let Some(mark) = self
                    .files_tasks
                    .mark
                    .as_ref()
                    .filter(|m| m.at.elapsed() < MARK_TIME)
                else {
                    self.files_tasks.mark = None;
                    self.ui
                        .emit(Role::Files, Event::FileAction(FileActionEvent::Mark(false)));
                    self.inform("请重新选择要复制或移动的来源");
                    return Ok(());
                };
                self.files_tasks.view = Some(View::Name(Box::new(Choice {
                    kind: mark.kind,
                    row: Some(mark.row.clone()),
                    folder: Some(allowed.folder.clone()),
                    label: mark.row.name().into(),
                })));
                self.files_tasks.present(&self.ui);
            }
            FileActionCommand::ClearMark => {
                self.files_tasks.mark = None;
                self.ui
                    .emit(Role::Files, Event::FileAction(FileActionEvent::Mark(false)));
            }
            FileActionCommand::History => {
                self.files_tasks.view = Some(View::History(0));
                self.files_tasks.present(&self.ui);
            }
            FileActionCommand::Field {
                revision,
                key,
                value,
            } => {
                if self
                    .files_tasks
                    .wire
                    .as_ref()
                    .is_some_and(|page| page.accepts(revision, &key, &value))
                {
                    self.file_field(&key, value)?;
                }
            }
            FileActionCommand::Cancel => self.files_tasks.drop_view(),
        }
        Ok(())
    }

    fn review_file_action(&mut self, choice: Choice) -> Result<()> {
        if self.files_tasks.reading.is_some() || self.files_tasks.busy() {
            self.inform("正在处理上一项文件操作");
            return Ok(());
        }
        let protected = self.file_protected(None);
        self.files_tasks.serial += 1;
        let request = self.files_tasks.serial;
        let cancel = Cancellation::default();
        self.files_tasks.reading = Some(Reading {
            request,
            cancel: cancel.clone(),
        });
        self.files_tasks.view = Some(View::Reading);
        self.files_tasks.present(&self.ui);
        let output = self.files_tasks.send.clone();
        std::thread::spawn(move || {
            let input = storage::Request {
                kind: choice.kind,
                source: choice.row.as_ref(),
                target: choice
                    .folder
                    .as_ref()
                    .map(|folder| (folder, choice.label.as_str())),
            };
            let _ = output.send(Report::Reviewed(
                request,
                storage::review(input, &protected, &cancel),
            ));
        });
        Ok(())
    }

    fn file_field(&mut self, key: &str, value: String) -> Result<()> {
        match (key, self.files_tasks.view.take()) {
            ("organize-close", _) => self.files_tasks.drop_view(),
            ("organize-name", Some(View::Name(mut choice))) => {
                choice.label = value;
                self.files_tasks.view = Some(View::Name(choice));
            }
            ("organize-plan", Some(View::Name(choice))) => return self.review_file_action(*choice),
            ("organize-confirm", Some(View::Confirm(intent))) => {
                if intent.batch.is_some() {
                    return self.resume_media(*intent, true);
                }
                return self.run_file_action(*intent, RunKind::Execute);
            }
            ("organize-history", _) => self.files_tasks.view = Some(View::History(0)),
            ("organize-prev", Some(View::History(at))) => {
                self.files_tasks.view = Some(View::History(at.saturating_sub(8)))
            }
            ("organize-next", Some(View::History(at))) => {
                self.files_tasks.view = Some(View::History(at + 8))
            }
            ("organize-stop", Some(View::Details(id))) => {
                if let Some(job) = self.files_tasks.running.as_ref().filter(|job| job.id == id) {
                    job.cancel.cancel();
                }
                self.files_tasks.view = Some(View::Details(id));
            }
            ("organize-keep", Some(View::Details(id))) => {
                self.files_tasks.view = Some(View::Keep(id))
            }
            ("organize-keep-confirm", Some(View::Keep(id))) => {
                let intent = self
                    .files_tasks
                    .records
                    .get(&id)
                    .context("file action is unavailable")?
                    .intent
                    .clone();
                if let Some(batch) = &intent.batch {
                    if !self.files_tasks.busy()
                        && intent.phase == Phase::Prepared
                        && batch.pending > 0
                        && !batch.restoring
                    {
                        let mut finished = intent.clone();
                        finished.phase = Phase::Done;
                        finished.reversible = batch.done > 0;
                        self.files_tasks.record(
                            &self.db,
                            finished,
                            true,
                            "已保留无法核实的文件".into(),
                        )?;
                        self.update_file_claims()?;
                    }
                    self.files_tasks.view = Some(View::Details(id));
                    self.files_tasks.present(&self.ui);
                    return Ok(());
                }
                let kind = if intent.can_preserve_interrupted_copy() {
                    RunKind::PreserveCopy
                } else {
                    RunKind::Keep
                };
                return self.run_file_action(intent, kind);
            }
            ("organize-stage-recheck", Some(View::Details(id))) => {
                let intent = self
                    .files_tasks
                    .records
                    .get(&id)
                    .context("file action is unavailable")?
                    .intent
                    .clone();
                return self.run_file_action(intent, RunKind::RecheckStage);
            }
            ("organize-discard-stage", Some(View::Details(id))) => {
                self.files_tasks.view = Some(View::DiscardStage(id));
            }
            ("organize-discard-stage-confirm", Some(View::DiscardStage(id))) => {
                let intent = self
                    .files_tasks
                    .records
                    .get(&id)
                    .context("file action is unavailable")?
                    .intent
                    .clone();
                return self.run_file_action(intent, RunKind::DiscardStage);
            }
            ("organize-restore-name", Some(View::Details(id))) => {
                self.files_tasks.view = Some(View::RestoreName(id));
            }
            ("organize-restore-name-confirm", Some(View::RestoreName(id))) => {
                let intent = self
                    .files_tasks
                    .records
                    .get(&id)
                    .context("file action is unavailable")?
                    .intent
                    .clone();
                return self.run_file_action(intent, RunKind::RestoreName);
            }
            ("organize-undo", Some(View::Details(id))) => {
                let intent = &self
                    .files_tasks
                    .records
                    .get(&id)
                    .context("file action is unavailable")?
                    .intent;
                let intent = if intent.batch.is_some() {
                    intent.clone()
                } else {
                    intent.reverse()?
                };
                self.files_tasks.view = Some(View::Confirm(Box::new(intent)));
            }
            ("organize-retire", Some(View::Details(id))) => {
                self.files_tasks.view = Some(View::Retire(id))
            }
            ("organize-forget", Some(View::Details(id))) => {
                self.files_tasks.view = Some(View::Forget(id))
            }
            ("organize-forget-confirm", Some(View::Forget(id))) => {
                if let Some(record) = self
                    .files_tasks
                    .records
                    .get(&id)
                    .filter(|record| record.settled && !record.intent.has_preserved_stage())
                {
                    if record.intent.preservation().is_some() {
                        self.files_tasks.forget_record(&self.db, id)?;
                    } else {
                        let mut intent = record.intent.clone();
                        intent.reversible = false;
                        self.files_tasks
                            .record(&self.db, intent, true, "已放弃撤销".into())?;
                    }
                }
                self.files_tasks.view = Some(View::History(0));
            }
            ("organize-recheck", Some(View::Details(id)))
            | ("organize-retire-confirm", Some(View::Retire(id))) => {
                let intent = self
                    .files_tasks
                    .records
                    .get(&id)
                    .context("file action is unavailable")?
                    .intent
                    .clone();
                if intent.batch.is_some() {
                    return self.resume_media(intent, false);
                }
                return self.run_file_action(
                    intent,
                    if key == "organize-recheck" {
                        RunKind::Recheck
                    } else {
                        RunKind::Retire
                    },
                );
            }
            (key, view) => {
                self.files_tasks.view = if let Some(id) = key
                    .strip_prefix("organize-task-")
                    .and_then(|id| uuid::Uuid::parse_str(id).ok())
                {
                    self.files_tasks
                        .records
                        .contains_key(&id)
                        .then_some(View::Details(id))
                } else {
                    view
                };
            }
        }
        self.files_tasks.present(&self.ui);
        Ok(())
    }

    pub(super) fn restore_old_installation_copy(&mut self, intent: Intent) -> Result<()> {
        self.run_file_action(intent, RunKind::Execute)
    }

    fn run_file_action(&mut self, intent: Intent, kind: RunKind) -> Result<()> {
        let writes = kind.writes();
        if writes && !self.steam_mutations_allowed() {
            self.inform(crate::catalog::STEAM_PROTECTION_INCOMPLETE);
            return Ok(());
        }
        if self.files_tasks.busy()
            || self.patch_jobs.busy()
            || self.transfers.busy()
            || self.updater.prevent_sleep()
            || !self.admit_task()
        {
            self.inform("请先完成正在处理的系统或文件操作");
            return Ok(());
        }
        let id = intent.id();
        if matches!(kind, RunKind::Execute)
            && self
                .files_tasks
                .record(&self.db, intent.clone(), false, String::new())
                .is_err()
        {
            self.update_file_claims()?;
            self.inform("无法记录文件操作。可先核对未决操作，或在记录中放弃不需要的撤销");
            return Ok(());
        }
        self.update_file_claims()?;
        let protected = self.file_protected(Some(id));
        let cancel = Cancellation::default();
        let token = uuid::Uuid::new_v4();
        if matches!(kind, RunKind::Execute) && intent.undo_of().is_none() {
            if let Some(mark) = self.files_tasks.mark.as_mut().filter(|mark| {
                intent.kind == mark.kind && intent.source() == Some(mark.row.path().as_path())
            }) {
                mark.run = Some(token);
            }
        }
        self.files_tasks.running = Some(Running {
            id,
            run: token,
            protected: protected.clone(),
            kind,
            last_control: 0,
            cancel: cancel.clone(),
            progress: None,
        });
        self.files_tasks.view = Some(View::Details(id));
        self.files_tasks.present(&self.ui);
        let home = self.paths.home.clone();
        let output = self.files_tasks.send.clone();
        std::thread::spawn(move || {
            let mut intent = intent;
            let protected = if writes {
                match crate::catalog::live_steam_protection(protected) {
                    Ok(roots) => roots,
                    Err(error) => {
                        let _ = output.send(Report::Finished(token, intent, Err(error)));
                        return;
                    }
                }
            } else {
                protected
            };
            let progress = output.clone();
            let options = WorkOptions {
                progress: Some(Arc::new(move |progress_update| {
                    let _ = progress.try_send(Report::Progress(token, progress_update));
                })),
                ..Default::default()
            };
            let run = storage::Execution {
                home: &home,
                protected: &protected,
                cancel: &cancel,
                options: &options,
                source_scope: None,
            };
            let counter = Cell::new(0);
            let checkpoint = |state: &Intent| -> Result<()> {
                let sequence = counter.get() + 1;
                counter.set(sequence);
                cancel.check()?;
                acknowledgement(
                    &output,
                    sequence,
                    Duration::from_secs(4),
                    |control, accept| Report::Checkpoint(token, control, state.clone(), accept),
                )?;
                if writes && !state.complete() && state.phase != Phase::Retired {
                    crate::catalog::recheck_steam_scope(&protected, state.claims())?;
                }
                Ok(())
            };
            let result = match kind {
                RunKind::Execute => intent.execute(&run, checkpoint),
                RunKind::Recheck => intent.inspect(&cancel),
                RunKind::Retire => intent.finish_cross_volume(&run, checkpoint),
                RunKind::Keep => intent.keep_visible(&cancel),
                RunKind::PreserveCopy => intent.preserve_interrupted_copy(&cancel),
                RunKind::RecheckStage => intent.recheck_preserved_stage(&cancel),
                RunKind::RestoreName => intent.recover_case_rename(&run, checkpoint),
                RunKind::DiscardStage => intent.discard_interrupted_copy(&run, checkpoint),
            };
            let _ = output.send(Report::Finished(token, intent, result));
        });
        Ok(())
    }

    pub(super) fn file_report(&mut self, report: Report) -> Result<()> {
        match report {
            Report::Media(update) => return self.media_report(*update),
            Report::Reviewed(request, result) => {
                if self
                    .files_tasks
                    .reading
                    .as_ref()
                    .is_none_or(|read| read.request != request)
                {
                    return Ok(());
                }
                let read = self
                    .files_tasks
                    .reading
                    .take()
                    .context("missing file review request")?;
                if read.cancel.check().is_err()
                    || !matches!(self.files_tasks.view, Some(View::Reading))
                {
                    return Ok(());
                }
                self.files_tasks.view = result
                    .as_ref()
                    .ok()
                    .cloned()
                    .map(Box::new)
                    .map(View::Confirm);
                if let Err(error) = result {
                    self.inform(file_error(&error));
                }
                self.files_tasks.present(&self.ui);
            }
            Report::Progress(token, progress) => {
                if let Some(running) = self
                    .files_tasks
                    .running
                    .as_mut()
                    .filter(|job| job.run == token && !job.cancel.is_cancelled())
                {
                    let id = running.id;
                    running.progress = Some(progress);
                    if matches!(self.files_tasks.view, Some(View::Details(view)) if view == id) {
                        self.files_tasks.present(&self.ui);
                    }
                }
            }
            Report::Checkpoint(token, control, intent, answer) => {
                let id = intent.id();
                let current = self.file_protected(Some(id));
                let approved = self.files_tasks.running.as_mut().is_some_and(|running| {
                    running.id == id
                        && running.run == token
                        && running.protected == current
                        && !running.cancel.is_cancelled()
                        && running.kind.writes()
                        && control.claim(&mut running.last_control)
                });
                let accepted = approved
                    && self.steam_mutations_allowed()
                    && self
                        .files_tasks
                        .record(&self.db, intent.clone(), intent.complete(), String::new())
                        .is_ok();
                let _ = answer.send(accepted);
                if accepted
                    && matches!(self.files_tasks.view, Some(View::Details(view)) if view == id)
                {
                    self.files_tasks.present(&self.ui);
                }
            }
            Report::Finished(token, intent, result) => {
                let id = intent.id();
                let Some(run) = self.files_tasks.take_finished(token, id) else {
                    return Ok(());
                };
                let cancelled = run.cancel.is_cancelled();
                if run.kind.preservation_only() && (cancelled || result.is_err()) {
                    self.local_banner(
                        "文件操作",
                        if cancelled {
                            "已取消核对，现有文件和记录保留"
                        } else {
                            "未能核对暂存，现有文件和记录保留"
                        },
                    );
                    if matches!(self.files_tasks.view, Some(View::Details(view)) if view == id) {
                        self.files_tasks.present(&self.ui);
                    }
                    return Ok(());
                }
                let ok = result.is_ok() && !cancelled;
                let note = if cancelled {
                    "已请求取消，已核对的文件状态会保留".into()
                } else {
                    match result {
                        Err(error) => file_error(&error).into(),
                        Ok(()) if !intent.complete() => "尚未确认完成，请核对或保留当前文件".into(),
                        Ok(()) => String::new(),
                    }
                };
                if self
                    .files_tasks
                    .record(&self.db, intent.clone(), intent.complete(), note)
                    .is_err()
                {
                    self.update_file_claims()?;
                    self.local_banner("文件操作", "未能保存结果，请从操作记录重新核对");
                    return Ok(());
                }
                self.update_file_claims()?;
                if intent.complete() && !run.kind.preservation_only() {
                    let paths = intent
                        .claims()
                        .filter_map(Path::parent)
                        .map(Path::to_path_buf)
                        .collect();
                    self.ui.emit(
                        Role::Files,
                        Event::FileAction(FileActionEvent::Refresh(paths)),
                    );
                    if ok
                        && self
                            .files_tasks
                            .mark
                            .take_if(|mark| mark.run == Some(token))
                            .is_some()
                    {
                        self.ui
                            .emit(Role::Files, Event::FileAction(FileActionEvent::Mark(false)));
                    }
                }
                if matches!(self.files_tasks.view, Some(View::Details(view)) if view == id) {
                    self.files_tasks.present(&self.ui);
                }
                self.local_banner(
                    "文件操作",
                    if cancelled {
                        "已请求取消，请从操作记录核对文件状态"
                    } else if matches!(run.kind, RunKind::PreserveCopy) {
                        "已结束，可从操作记录查看保留的位置"
                    } else if matches!(run.kind, RunKind::RecheckStage) {
                        if intent.has_preserved_stage() {
                            "暂存仍需保留，可从操作记录查看"
                        } else {
                            "在原位置未发现暂存，可从操作记录移除此条"
                        }
                    } else if intent.complete() {
                        "已处理，可从文件管理查看记录"
                    } else {
                        "请核对当前文件和目标位置"
                    },
                );
            }
        }
        Ok(())
    }
}

fn file_error(error: &anyhow::Error) -> &'static str {
    if error.is::<crate::catalog::SteamProtectionIncomplete>() {
        return crate::catalog::STEAM_PROTECTION_INCOMPLETE;
    }
    match wdeck_storage::issue(error) {
        Issue::SourceChanged | Issue::Conflict => "来源或目标已改变，请重新核对",
        Issue::Cancelled => "已取消，现有文件可以在记录中核对",
        Issue::SourceUnavailable => "存储位置失联，请检查挂载",
        Issue::NoSpace => "目标存储空间不足",
        Issue::Unsupported | Issue::UnsafePath => "此位置或文件类型不允许执行该操作",
        Issue::Limit => "达到文件检查上限",
        Issue::Review => "无法确认全部暂存内容，请核对详情中的暂存位置",
        _ => "文件操作暂未完成，请重新核对",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_stage_survives_restart_and_pruning_but_does_not_reserve_the_target() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir()?;
        let db = rusqlite::Connection::open_in_memory()?;
        install_schema(&db)?;
        let folder = Folder::capture(root.path(), root.path())?;
        let cancel = Cancellation::default();
        let mut intent = storage::review(
            storage::Request {
                kind: Kind::NewFile,
                source: None,
                target: Some((&folder, "new.txt")),
            },
            &[],
            &cancel,
        )?;
        let id = intent.id();
        let path = root.path().join(".wdeck-file-actions").join(id.to_string());
        std::fs::create_dir_all(&path)?;
        std::fs::set_permissions(
            path.parent().context("stage root")?,
            std::fs::Permissions::from_mode(0o700),
        )?;
        std::fs::write(path.join("payload"), b"unverified")?;
        let mut tasks = FileTasks::open(&db, root.path(), None)?;
        tasks.record(&db, intent.clone(), false, String::new())?;
        assert_eq!(tasks.claims(), [root.path().join("new.txt")]);
        intent.preserve_interrupted_copy(&cancel)?;
        tasks.record(&db, intent, true, String::new())?;
        let mut reboot = FileTasks::open(&db, root.path(), None)?;
        assert!(reboot.claims().is_empty());
        let record = reboot
            .records
            .get_mut(&id)
            .context("missing retained record")?;
        assert!(record.settled);
        assert_eq!(record.intent.preserved_stage_path(), Some(path.clone()));
        record.updated = db::now() - MAX_AGE - 1;
        reboot.trim_history(&db, 0, 0)?;
        assert!(reboot.records.contains_key(&id));
        assert_eq!(std::fs::read(path.join("payload"))?, b"unverified");
        std::fs::remove_file(path.join("payload"))?;
        std::fs::remove_dir(path)?;
        let mut retained = reboot
            .records
            .get(&id)
            .context("missing retained record")?
            .intent
            .clone();
        retained.recheck_preserved_stage(&cancel)?;
        assert!(retained.preserved_stage_path().is_none());
        reboot.forget_record(&db, id)?;
        assert!(!FileTasks::open(&db, root.path(), None)?
            .records
            .contains_key(&id));
        Ok(())
    }

    #[test]
    #[ignore = "requires isolated Xvfb and disposable session storage"]
    fn storage_actor_file_close_preserves_claims_and_spares_a_later_mark() -> Result<()> {
        ensure!(crate::enabled("WD_ISOLATED"));
        let temp = tempfile::tempdir()?;
        let (signals, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(
            crate::pages::fixture_paths(temp.path())?,
            false,
            signals,
            updates,
        )?;
        let home = temp.path();
        std::fs::write(home.join("source"), b"fixture")?;
        let folder = Folder::capture(home, home)?;
        let row = folder
            .rows(["source".to_owned()])?
            .pop()
            .flatten()
            .context("source row")?;
        let intent = storage::review(
            storage::Request {
                kind: Kind::Copy,
                source: Some(&row),
                target: Some((&folder, "copy")),
            },
            &core.file_protected(None),
            &Cancellation::default(),
        )?;
        let mark = |core: &mut Core, key| -> Result<()> {
            core.files_tasks.permit = Some(Permit {
                key,
                folder: folder.clone(),
                rows: vec![Some(row.clone())],
            });
            core.file_action(
                1,
                FileActionCommand::Start {
                    permit: key,
                    row: Some(0),
                    kind: FileActionKind::Copy,
                },
            )
        };
        mark(&mut core, 1)?;
        core.run_file_action(intent, RunKind::Execute)?;
        assert!(core.files_tasks.busy());
        core.files_tasks.retire_focus();
        assert!(core.files_tasks.permit.is_none() && core.files_tasks.mark.is_none());
        assert!(core.files_tasks.busy());
        assert!(core.files_tasks.claims().contains(&home.join("copy")));
        mark(&mut core, 2)?;
        while core.files_tasks.busy() {
            let report = core
                .files_tasks
                .reports
                .recv_timeout(Duration::from_secs(5))?;
            core.file_report(report)?;
        }
        assert_eq!(std::fs::read(home.join("copy"))?, b"fixture");
        assert!(core.files_tasks.claims().is_empty());
        assert!(
            core.files_tasks.mark.is_some(),
            "old completion cleared a later selection"
        );
        Ok(())
    }

    #[test]
    fn a_same_operation_late_finish_leaves_the_new_execution_in_place() -> Result<()> {
        let root = tempfile::tempdir()?;
        let db = rusqlite::Connection::open_in_memory()?;
        install_schema(&db)?;
        let mut tasks = FileTasks::open(&db, root.path(), None)?;
        let id = uuid::Uuid::new_v4();
        let current = uuid::Uuid::new_v4();
        tasks.running = Some(Running {
            id,
            run: current,
            protected: Vec::new(),
            kind: RunKind::PreserveCopy,
            last_control: 0,
            cancel: Cancellation::default(),
            progress: None,
        });
        assert!(tasks.take_finished(uuid::Uuid::new_v4(), id).is_none());
        assert!(tasks.take_finished(current, uuid::Uuid::new_v4()).is_none());
        assert!(tasks.take_finished(current, id).is_some());
        assert!(tasks.take_finished(current, id).is_none());
        Ok(())
    }

    #[test]
    fn history_preserves_pending_and_spares_a_slot_for_undo() -> Result<()> {
        let root = tempfile::tempdir()?;
        let db = rusqlite::Connection::open_in_memory()?;
        install_schema(&db)?;
        let folder = Folder::capture(root.path(), root.path())?;
        let review_new = || {
            storage::review(
                storage::Request {
                    kind: Kind::NewFile,
                    source: None,
                    target: Some((&folder, "new.txt")),
                },
                &[],
                &Cancellation::default(),
            )
        };
        let mut tasks = FileTasks::open(&db, root.path(), None)?;
        let pending = review_new()?;
        tasks.record(&db, pending.clone(), false, String::new())?;
        let mut oldest = None;
        for _ in 1..MAX_HISTORY - 1 {
            let mut intent = review_new()?;
            intent.phase = Phase::Done;
            oldest.get_or_insert(intent.id());
            tasks.record(&db, intent, true, String::new())?;
        }
        let oldest = oldest.context("missing history record")?;
        let rejected = review_new()?;
        assert!(tasks
            .record(&db, rejected.clone(), false, String::new())
            .is_err());
        let entry = tasks
            .records
            .get_mut(&oldest)
            .context("missing completed record")?;
        entry.intent.reversible = false;
        tasks.record(&db, rejected, false, String::new())?;
        assert!(!tasks.records.contains_key(&oldest));
        assert!(tasks.records.contains_key(&pending.id()));
        assert_eq!(tasks.records.len(), MAX_HISTORY - 1);
        Ok(())
    }
}
