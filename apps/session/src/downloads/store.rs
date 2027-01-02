use super::*;
use rusqlite::OptionalExtension;
use sha2::{Digest, Sha256};
use url::Url;

pub(crate) fn install(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS firefox_handoffs(
        id TEXT PRIMARY KEY NOT NULL, profile TEXT NOT NULL,
        url TEXT, result TEXT NOT NULL CHECK(result IN ('pending','queued','rejected'))
    ); CREATE TABLE IF NOT EXISTS downloads(
        id TEXT PRIMARY KEY NOT NULL,
        detail BLOB NOT NULL CHECK(length(detail)<=131072),
        checkpoint BLOB CHECK(length(checkpoint)<=164228)
    )",
    )?;
    super::firefox::capture_schema(db)?;
    Ok(())
}
impl State {
    pub fn load(db: &Connection) -> Result<Self> {
        let mut tasks = Vec::new();
        let mut stmt =
            db.prepare("SELECT id,detail,checkpoint FROM downloads ORDER BY rowid DESC LIMIT 265")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            ensure!(tasks.len() < MAX_OPEN + HISTORY, "下载记录过多");
            let record: Record = serde_json::from_slice(row.get_ref(1)?.as_blob()?)?;
            ensure!(record.id.to_string() == row.get::<_, String>(0)?);
            let checkpoint: Option<Vec<u8>> = row.get(2)?;
            tasks.push(Task::from_saved(record, checkpoint));
        }
        drop(rows);
        drop(stmt);
        tasks.sort_by_key(|t| std::cmp::Reverse((t.record.created, t.id())));
        let config = db::preference::<Config>(db, "downloads")?
            .filter(|c| (1..=4).contains(&c.simultaneous) && c.limit_mib <= 1024)
            .unwrap_or_default();
        let (tx, io) = bounded(16);
        let mut state = Self {
            tasks,
            config,
            live: false,
            closing: false,
            pool: None,
            events: crossbeam_channel::never(),
            io,
            tx,
            next: 0,
            sleeping: false,
            changed: false,
            locations: 0,
            cooldowns: Default::default(),
        };
        state.trim_history(db)?;
        Ok(state)
    }
    pub fn duplicate(&self, url: &str, dest: &Destination) -> Result<Option<Uuid>> {
        let link = Link::parse(url)?;
        Ok(self
            .tasks
            .iter()
            .find(|t| {
                !t.done()
                    && !t.record.remove
                    && t.record.source == link.source
                    && t.record.dest.path() == dest.path()
            })
            .map(Task::id))
    }
    pub fn add(
        &mut self,
        db: &Connection,
        url: &str,
        manual: &str,
        dest: Destination,
        replay: bool,
    ) -> Result<Uuid> {
        self.add_owned(db, url, manual, dest, replay, None)
    }
    pub(crate) fn add_owned(
        &mut self,
        db: &Connection,
        url: &str,
        manual: &str,
        dest: Destination,
        replay: bool,
        request: Option<Uuid>,
    ) -> Result<Uuid> {
        ensure!(self.live && !self.closing, "下载管理正在关闭");
        ensure!(
            self.tasks.iter().filter(|t| !t.done()).count() < MAX_OPEN,
            "最多保留 64 个未完成任务"
        );
        self.trim_history(db)?;
        ensure!(self.tasks.len() < MAX_OPEN + HISTORY);
        let l = Link::parse(url)?;
        let id = Uuid::new_v4();
        let manual = manual.trim();
        let mut r = Record {
            id,
            created: db::now(),
            completed: None,
            attempt: 1,
            site: l.site,
            initiator: None,
            source: l.source,
            plain: l.plain,
            name: if manual.is_empty() {
                l.name
            } else {
                safe_name(manual)
            },
            manual: !manual.is_empty(),
            dest,
            replay,
            issued: false,
            direct: request.is_some(),
            bytes: 0,
            total: None,
            workers: 0,
            resumable: false,
            problem: None,
            stage: None,
            obsolete: None,
            seal: None,
            plan: None,
            published: None,
            remove: false,
            fallback: false,
        };
        let tx = db::try_write(db)?;
        if let Some(request) = request {
            r.initiator = tx
                .query_row(
                    "SELECT origin FROM firefox_handoff_details WHERE id=?1",
                    [request.to_string()],
                    |row| row.get(0),
                )
                .optional()?;
            ensure!(tx.execute("UPDATE firefox_handoffs SET result='queued',url=NULL WHERE id=?1 AND result='pending' AND url=?2",rusqlite::params![request.to_string(),url])?==1,"下载请求已处理");
        }
        write_record(&tx, &r, None)?;
        tx.commit()?;
        let mut task = Task::from_saved(r, None);
        task.url = Some(l.url);
        task.permit = true;
        self.tasks.insert(0, task);
        self.changed = true;
        Ok(id)
    }
    pub(super) fn trim_history(&mut self, db: &Connection) -> Result<()> {
        while self.tasks.iter().filter(|t| t.done()).count() > HISTORY {
            let Some(id) = self
                .tasks
                .iter()
                .rev()
                .filter(|t| t.done() && !t.active() && !t.dirty)
                .min_by_key(|t| t.record.completed)
                .map(Task::id)
            else {
                break;
            };
            self.clear_history(db, Some(id))?;
        }
        Ok(())
    }
    pub fn clear_history(&mut self, db: &Connection, only: Option<Uuid>) -> Result<()> {
        let tx = db::try_write(db)?;
        let remove = |t: &Task| t.done() && !t.active() && only.is_none_or(|id| id == t.id());
        for t in self.tasks.iter().filter(|t| remove(t)) {
            tx.execute("DELETE FROM downloads WHERE id=?1", [t.id().to_string()])?;
        }
        tx.commit()?;
        self.tasks.retain(|t| !remove(t));
        self.changed = true;
        Ok(())
    }
}
pub(crate) struct Link {
    pub url: String,
    pub name: String,
    pub site: String,
    pub source: [u8; 32],
    pub plain: Option<String>,
}
impl Link {
    pub fn parse(raw: &str) -> Result<Self> {
        let text = raw.trim();
        ensure!(
            text.len() <= 8192
                && !text.contains('\\')
                && !text.chars().any(|c| c.is_whitespace() || c.is_control()),
            "请输入完整的 HTTP 或 HTTPS 链接"
        );
        let mut url = Url::parse(text).context("链接无效")?;
        ensure!(
            matches!(url.scheme(), "http" | "https")
                && url.has_host()
                && url.port() != Some(0)
                && url.username().is_empty()
                && url.password().is_none(),
            "只接受不含账户密码的 HTTP 或 HTTPS 链接"
        );
        url.set_fragment(None);
        ensure!(url.as_str().len() <= 8192, "链接过长");
        let site = url.host_str().unwrap().to_owned();
        let tail = url
            .path_segments()
            .and_then(|mut parts| parts.next_back())
            .unwrap_or_default();
        let label = percent_encoding::percent_decode_str(tail).decode_utf8_lossy();
        let name = if label.is_empty() {
            "下载文件".to_string()
        } else {
            safe_name(&label)
        };
        let source = Sha256::digest(url.as_str()).into();
        let plain = url.query().is_none().then(|| url.to_string());
        Ok(Self {
            url: url.into(),
            name,
            site,
            source,
            plain,
        })
    }
}
pub(super) fn write(db: &Connection, r: &Record, cp: Option<&[u8]>) -> Result<()> {
    let tx = db::try_write(db)?;
    write_record(&tx, r, cp)?;
    tx.commit()?;
    Ok(())
}
fn write_record(tx: &Connection, r: &Record, cp: Option<&[u8]>) -> Result<()> {
    let detail = serde_json::to_vec(r)?;
    ensure!(detail.len() <= 131072 && cp.is_none_or(|c| c.len() <= MAX_CHECKPOINT));
    tx.execute(
        "INSERT INTO downloads(id,detail,checkpoint) VALUES(?1,?2,?3)
        ON CONFLICT(id) DO UPDATE SET detail=excluded.detail,checkpoint=excluded.checkpoint",
        rusqlite::params![r.id.to_string(), detail, cp],
    )?;
    Ok(())
}
impl Task {
    pub(super) fn save(&mut self, db: &Connection) -> bool {
        self.dirty = write(db, &self.record, self.checkpoint.as_deref()).is_err();
        if self.dirty {
            self.fail(Problem::Save);
        }
        !self.dirty
    }
    pub(super) fn commit(&mut self, db: &Connection, r: Record, cp: Option<Vec<u8>>) -> Result<()> {
        write(db, &r, cp.as_deref())?;
        self.record = r;
        self.checkpoint = cp;
        self.dirty = false;
        Ok(())
    }
}
