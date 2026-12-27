use super::*;
use std::time::{SystemTime, UNIX_EPOCH};
use wdeck_saves::SnapshotReview;

const COVERAGE_PREVIEW: usize = 8;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Success {
    pub(super) snapshot: Snapshot,
    directories: Option<Vec<(SaveBase, PathBuf)>>,
    other_directories: usize,
}

impl Success {
    pub(super) fn new(snapshot: Snapshot, review: Option<&SnapshotReview>) -> Self {
        let Some(review) = review else {
            return Self {
                snapshot,
                directories: None,
                other_directories: 0,
            };
        };
        let directories: BTreeSet<_> = review
            .targets()
            .filter(|(_, present)| *present)
            .map(|(target, _)| {
                (
                    target.base,
                    target.relative.parent().unwrap_or(Path::new("")),
                )
            })
            .collect();
        let other_directories = directories.len().saturating_sub(COVERAGE_PREVIEW);
        let directories = directories
            .into_iter()
            .take(COVERAGE_PREVIEW)
            .map(|(base, path)| (base, path.into()))
            .collect();
        Self {
            snapshot,
            directories: Some(directories),
            other_directories,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
enum ResultKind {
    Saved(Success),
    Disabled,
    NoSelection,
    Failed(SaveIssue),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct BackupReport {
    at: u64,
    result: ResultKind,
}

impl BackupReport {
    pub(super) fn new(result: Result<Option<Success>>, disabled: bool) -> Self {
        let result = match result {
            Ok(Some(saved)) => ResultKind::Saved(saved),
            Ok(None) if disabled => ResultKind::Disabled,
            Ok(None) => ResultKind::NoSelection,
            Err(error) => ResultKind::Failed(issue(&error)),
        };
        Self {
            at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
                .try_into()
                .unwrap_or(u64::MAX),
            result,
        }
    }

    pub fn failed(&self) -> bool {
        matches!(self.result, ResultKind::Failed(_))
    }

    pub(super) fn failure(error: &anyhow::Error) -> Self {
        let mut report = Self::new(Ok(None), false);
        report.result = ResultKind::Failed(issue(error));
        report
    }

    pub fn message(&self) -> &'static str {
        match self.result {
            ResultKind::Saved(_) => "已创建存档快照",
            ResultKind::Disabled => "已关闭自动备份",
            ResultKind::NoSelection => "没有选择可备份的存档路径",
            ResultKind::Failed(failure) => problem(failure),
        }
    }
}

pub(super) fn install_schema(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS archive_backup_status (
             installation TEXT PRIMARY KEY NOT NULL,
             latest TEXT,
             success TEXT
         );",
    )?;
    Ok(())
}

#[derive(Default)]
pub(super) struct History {
    pub(super) latest: Option<BackupReport>,
    pub(super) success: Option<Success>,
}

pub(super) fn read(db: &Connection, id: Uuid) -> Result<History> {
    let row: Option<(Option<String>, Option<String>)> = db
        .query_row(
            "SELECT latest, success FROM archive_backup_status WHERE installation=?1",
            [id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((latest, success)) = row else {
        return Ok(History::default());
    };
    Ok(History {
        latest: latest.as_deref().map(serde_json::from_str).transpose()?,
        success: success.as_deref().map(serde_json::from_str).transpose()?,
    })
}

pub fn record_backup(db: &Connection, id: Uuid, report: &BackupReport) -> Result<()> {
    install_schema(db)?;
    let mut history = read(db, id)?;
    if history
        .latest
        .as_ref()
        .is_none_or(|previous| previous.at <= report.at)
    {
        history.latest = Some(report.clone());
    }
    if let ResultKind::Saved(saved) = &report.result {
        ensure!(
            saved.snapshot.install == id,
            "backup result belongs to another installation"
        );
        update_success(&mut history, saved.clone());
    }
    save(db, id, history)
}

pub(super) fn record_history(
    db: &Connection,
    id: Uuid,
    previous: Option<SnapshotId>,
    saved: Success,
) -> Result<()> {
    let mut history = read(db, id)?;
    if history.success.as_ref().map(|old| old.snapshot.id) != previous
        || history.success.as_ref().is_some_and(|old| {
            old.snapshot.created_unix_millis >= saved.snapshot.created_unix_millis
                && old.snapshot.id != saved.snapshot.id
        })
    {
        return Ok(());
    }
    update_success(&mut history, saved);
    save(db, id, history)
}

pub(super) fn forget_retired(db: &Connection, id: Uuid, retired: &[SnapshotId]) -> Result<()> {
    let mut history = read(db, id)?;
    if history
        .success
        .as_ref()
        .is_some_and(|saved| retired.contains(&saved.snapshot.id))
    {
        history.success = None;
    }
    if history.latest.as_ref().is_some_and(|report| {
        matches!(&report.result, ResultKind::Saved(saved) if retired.contains(&saved.snapshot.id))
    }) {
        history.latest = None;
    }
    save(db, id, history)
}

fn update_success(history: &mut History, saved: Success) {
    if history.success.as_ref().is_none_or(|old| {
        (old.snapshot.created_unix_millis, old.snapshot.id)
            <= (saved.snapshot.created_unix_millis, saved.snapshot.id)
    }) {
        history.success = Some(saved);
    }
}

fn save(db: &Connection, id: Uuid, history: History) -> Result<()> {
    db.execute(
        "INSERT INTO archive_backup_status VALUES (?1,?2,?3)
         ON CONFLICT(installation) DO UPDATE SET latest=excluded.latest,success=excluded.success",
        params![
            id.to_string(),
            history
                .latest
                .map(|row| serde_json::to_string(&row))
                .transpose()?,
            history
                .success
                .map(|row| serde_json::to_string(&row))
                .transpose()?
        ],
    )?;
    Ok(())
}

pub(super) fn render(page: &mut Page, history: &History, checking: bool) {
    if let Some(report) = &history.latest {
        page.push(
            Field::new("save-attempt", "最近备份结果")
                .value(report.message())
                .note(date_time(report.at))
                .readonly(),
        );
    }
    if let Some(saved) = &history.success {
        page.push(
            Field::new("last-save", "上次成功备份")
                .value(summary(&saved.snapshot))
                .note(size_text(saved.snapshot.bytes))
                .readonly(),
        );
        if let Some(directories) = &saved.directories {
            for (index, (base, path)) in directories.iter().enumerate() {
                let directory = if path.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    path
                };
                page.path(
                    &format!("saved-directory-{index}"),
                    base_name(*base),
                    directory,
                );
            }
            if saved.other_directories > 0 {
                page.push(
                    Field::new("saved-other", "其他已捕获目录")
                        .value(saved.other_directories.to_string())
                        .readonly(),
                );
            }
        } else {
            page.push(
                Field::new("saved-coverage-unknown", "无法读取上次快照的路径清单").readonly(),
            );
        }
        if saved.snapshot.skipped_entries > 0 {
            page.push(
                Field::new("save-skipped", "上次备份跳过")
                    .value(format!("{} 项", saved.snapshot.skipped_entries))
                    .note("链接、跨挂载路径、系统文件和无法表示的文件名会跳过")
                    .readonly(),
            );
        }
    } else {
        page.push(
            Field::new("last-save", "上次成功备份")
                .value(if checking {
                    "正在核对历史"
                } else {
                    "暂无可显示的成功记录"
                })
                .readonly(),
        );
    }
    page.push(
        Field::new("save-scope", "备份范围")
            .note("仅覆盖快照清单中的文件。未选路径、链接指向的前缀外文档不纳入备份")
            .readonly(),
    );
}

pub(super) fn base_name(base: SaveBase) -> &'static str {
    match base {
        SaveBase::Game => "游戏目录",
        SaveBase::Prefix => "Proton 前缀",
        SaveBase::Emulator => "模拟器存档",
    }
}

pub(super) fn size_text(bytes: u64) -> String {
    format!("{bytes} 字节")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_started_before_a_new_success_cannot_replace_it() -> Result<()> {
        let db = Connection::open_in_memory()?;
        let install = Uuid::new_v4();
        let fresh = Snapshot {
            id: Uuid::from_u128(1),
            install,
            created_unix_millis: 100,
            kind: SnapshotKind::Automatic,
            files: 1,
            bytes: 20,
            skipped_entries: 0,
        };
        let stale = Snapshot {
            id: Uuid::from_u128(2),
            bytes: 10,
            ..fresh.clone()
        };
        let report = BackupReport::new(Ok(Some(Success::new(fresh.clone(), None))), false);
        record_backup(&db, install, &report)?;
        record_history(&db, install, None, Success::new(stale, None))?;
        assert_eq!(read(&db, install)?.success.unwrap().snapshot, fresh);
        Ok(())
    }
}
