//! One listener's upload accounting. No lock is held while moving bytes,
//! checking the destination, asking Session, or deleting a retired room.
use crate::{Failure, Member, Request, Result};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    io::{Read, Write},
    path::Path,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::{Duration, Instant},
};
use uuid::Uuid;
use wdeck_storage::{
    file_actions::private_component,
    fs::{Dir, Stamp},
    portable_path_key, Cancellation, Limits, RootIdentity,
};

const SLOTS: usize = 4;
const TICKET: Duration = Duration::from_secs(15);
const IDLE: Duration = Duration::from_secs(300);
const MAX_GROUPS: usize = 8;
const MAX_REQUESTS: usize = 4096;
const PATH_BYTES: usize = 32 * 1024 * 1024;

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}
pub(crate) fn token(prefix: &str) -> String {
    format!("{prefix}{}", Uuid::new_v4().simple())
}

pub(crate) fn key(path: &str) -> Result<String> {
    if path
        .split('/')
        .any(|s| private_component(s) || s.to_ascii_lowercase().starts_with(".trash"))
    {
        return Err(Failure::Invalid);
    }
    portable_path_key(Path::new(path), Limits::default().depth).map_err(|_| Failure::Invalid)
}
pub(crate) fn leaf(name: &str) -> Result<String> {
    if name.contains('/') {
        return Err(Failure::Invalid);
    }
    key(name)
}

#[derive(PartialEq, Eq)]
pub(crate) struct Begin {
    pub request: Uuid,
    pub parent: String,
    pub name: String,
    pub directory: bool,
    pub count: usize,
    pub bytes: u64,
}

/// The adapter holds the scope reservation until the last writer leaves.
/// Its room is a new, private directory, with a single child "payload".
pub(crate) trait Destination: Send + Sync {
    fn room(&self) -> &Dir;
    fn validate(&self, item: &Member) -> Result<()>;
    fn publish(&self, files: &[Member], permit: &dyn Fn() -> Result<()>) -> Result<()>;
}

#[derive(Default)]
pub struct UploadBudget(Mutex<Budget>);
#[derive(Default)]
struct Budget {
    spaces: HashMap<String, Space>,
    tickets: HashMap<String, Slot>,
    requests: HashMap<Uuid, String>,
    waiting: VecDeque<(String, Instant)>,
}
struct Space {
    volume: RootIdentity,
    remaining: u64,
    entries: usize,
    paths: usize,
}
struct Slot {
    group: String,
    index: usize,
    created: Instant,
    running: bool,
}
impl Budget {
    fn expire(&mut self) {
        self.tickets
            .retain(|_, s| s.running || s.created.elapsed() < TICKET);
        self.waiting
            .retain(|(_, time)| time.elapsed() < Duration::from_secs(2));
    }
    fn reserve(
        &mut self,
        id: &str,
        start: &Begin,
        volume: RootIdentity,
        available: u64,
    ) -> Result<()> {
        if self.spaces.len() >= MAX_GROUPS
            || self.spaces.values().map(|r| r.entries).sum::<usize>() + start.count
                > Limits::default().entries
        {
            return Err(Failure::Busy);
        }
        let outstanding = self
            .spaces
            .values()
            .filter(|r| r.volume.same_volume(&volume))
            .map(|r| r.remaining)
            .sum::<u64>();
        let remaining = start.bytes + 4096 * (1 + start.count as u64);
        if outstanding + remaining > available {
            return Err(Failure::Conflict("目标卷可用空间不足"));
        }
        self.spaces.insert(
            id.into(),
            Space {
                volume,
                remaining,
                entries: start.count,
                paths: 0,
            },
        );
        Ok(())
    }
}

struct Stage {
    id: String,
    target: Box<dyn Destination>,
    budget: Arc<UploadBudget>,
}
impl Drop for Stage {
    fn drop(&mut self) {
        let mut budget = lock(&self.budget.0);
        budget.spaces.remove(&self.id);
        budget.tickets.retain(|_, s| s.group != self.id);
        budget.waiting.retain(|(id, _)| id != &self.id);
    }
}

#[derive(Default)]
struct Manifest {
    files: Vec<Member>,
    stamps: Vec<Option<Stamp>>,
    // Normalized path -> exact name, is a directory, explicitly listed.
    names: HashMap<String, (String, bool, bool)>,
    bytes: u64,
    paths: usize,
}
impl Manifest {
    fn add(&mut self, start: &Begin, stage: &Stage, item: Member) -> Result<()> {
        if self.files.len() >= start.count
            || item.directory && item.size != 0
            || !start.directory && (item.directory || item.path != start.name)
            || item.target.as_ref().is_some_and(|id| id.len() > 128)
        {
            return Err(Failure::Invalid);
        }
        stage.target.validate(&item)?;
        self.bytes = self
            .bytes
            .checked_add(item.size)
            .filter(|v| *v <= start.bytes)
            .ok_or(Failure::Invalid)?;
        let mut normalized = key(&item.path)?;
        let mut exact = item.path.as_str();
        let mut explicit = true;
        self.paths += item.path.len() + item.target.as_ref().map_or(0, String::len);
        loop {
            let dir = !explicit || item.directory;
            if let Some((original, was_dir, listed)) = self.names.get_mut(&normalized) {
                if original != exact || !*was_dir || !dir || explicit && *listed {
                    return Err(Failure::Conflict("清单中的文件名或目录重复"));
                }
                *listed |= explicit;
                break;
            }
            self.paths += normalized.len() + exact.len();
            if self.paths > PATH_BYTES || self.names.len() >= Limits::default().entries {
                return Err(Failure::Conflict("目录过大，请分批上传"));
            }
            self.names
                .insert(normalized.clone(), (exact.into(), dir, explicit));
            let Some((parent, _)) = exact.rsplit_once('/') else {
                break;
            };
            exact = parent;
            normalized.truncate(normalized.rfind('/').ok_or(Failure::Invalid)?);
            explicit = false;
        }
        self.files.push(item);
        self.stamps.push(None);
        Ok(())
    }

    fn append(
        &mut self,
        start: &Begin,
        stage: &Stage,
        offset: usize,
        files: Vec<Member>,
    ) -> Result<()> {
        if files.is_empty() || files.len() > 64 || offset > self.files.len() {
            return Err(Failure::Invalid);
        }
        for (i, item) in files.into_iter().enumerate() {
            if let Some(old) = self.files.get(offset + i) {
                if old.path != item.path
                    || old.size != item.size
                    || old.directory != item.directory
                    || old.target != item.target
                {
                    return Err(Failure::Conflict("清单已变化"));
                }
            } else {
                self.add(start, stage, item)?;
            }
        }
        let mut b = lock(&stage.budget.0);
        let others = b
            .spaces
            .iter()
            .filter(|(id, _)| *id != &stage.id)
            .map(|(_, s)| s.paths)
            .sum::<usize>();
        if others + self.paths > PATH_BYTES {
            return Err(Failure::Conflict("上传清单总量超限"));
        }
        b.spaces.get_mut(&stage.id).ok_or(Failure::Expired)?.paths = self.paths;
        Ok(())
    }

    fn verify(&self, stage: &Stage, directory: bool, check: &dyn Fn() -> Result<()>) -> Result<()> {
        let room = stage.target.room();
        if directory {
            let root = room.child("payload".as_ref())?;
            for item in &self.files {
                check()?;
                if item.directory {
                    let (parent, name) = root.path_parent(Path::new(&item.path), true)?;
                    parent.ensure_child(&name, 0o700)?;
                }
            }
            let mut count = 0;
            self.walk(&root, Path::new(""), &mut count, check)?;
            if count != self.names.len() {
                return Err(Failure::Expired);
            }
        }
        for (item, stamp) in self.files.iter().zip(&self.stamps) {
            check()?;
            if !item.directory {
                let file = if directory {
                    room.child("payload".as_ref())?
                        .read_path(Path::new(&item.path))?
                } else {
                    room.read("payload".as_ref())?
                };
                if Some(Stamp::of(&file.metadata()?)) != *stamp {
                    return Err(Failure::Expired);
                }
            }
        }
        room.sync()?;
        Ok(())
    }
    fn walk(
        &self,
        dir: &Dir,
        prefix: &Path,
        count: &mut usize,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        for entry in dir.read_dir()? {
            check()?;
            let name = entry?.file_name();
            let path = prefix.join(&name);
            let text = path.to_str().ok_or(Failure::Invalid)?;
            let (exact, is_dir, _) = self.names.get(&key(text)?).ok_or(Failure::Expired)?;
            if exact != text {
                return Err(Failure::Expired);
            }
            *count += 1;
            if *is_dir {
                self.walk(&dir.child(&name)?, &path, count, check)?
            }
        }
        dir.sync()?;
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Listing,
    Ready,
    Verifying,
    Publishing,
    Done,
    Cancelled,
    Failed,
}
struct Group {
    state: State,
    stage: Option<Arc<Stage>>,
    manifest: Manifest,
    updated: Instant,
    received: u64,
    completed: usize,
    total_files: usize,
    message: Option<&'static str>,
}
impl Group {
    fn label(&self) -> &'static str {
        match self.state {
            State::Listing => "listing",
            State::Ready => "ready",
            State::Verifying | State::Publishing => "publishing",
            State::Done => "done",
            State::Cancelled => "cancelled",
            State::Failed => "failed",
        }
    }
    fn status(&self) -> Value {
        json!({"state":self.label(),"received":self.received,"completed":self.completed,"message":self.message})
    }
    fn end(&mut self, state: State) -> Option<Arc<Stage>> {
        self.state = state;
        self.manifest = Manifest::default();
        self.stage.take()
    }
}
struct Entry {
    begin: Begin,
    group: Mutex<Group>,
    partial: AtomicU64,
}

#[derive(Clone, Debug)]
pub struct Transfer {
    pub group: String,
    pub name: String,
    pub received: u64,
    pub bytes: u64,
    pub status: String,
    pub cancellable: bool,
}
struct Partial<'a> {
    bytes: u64,
    total: &'a AtomicU64,
}
impl Drop for Partial<'_> {
    fn drop(&mut self) {
        self.total.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}
#[derive(Default)]
struct Book {
    ids: HashMap<Uuid, String>,
    groups: HashMap<String, Arc<Entry>>,
    visible: VecDeque<String>,
}
pub(crate) struct Uploads {
    prefix: &'static str,
    pub budget: Arc<UploadBudget>,
    cancel: Cancellation,
    book: Mutex<Book>,
}
impl Uploads {
    pub fn new(prefix: &'static str, cancel: Cancellation) -> Self {
        Self {
            prefix,
            budget: Arc::default(),
            cancel,
            book: Mutex::default(),
        }
    }
    fn live(&self) -> Result<()> {
        if self.cancel.is_cancelled() {
            Err(Failure::Expired)
        } else {
            Ok(())
        }
    }
    pub fn transfers(&self) -> Vec<Transfer> {
        let Ok(book) = self.book.try_lock() else {
            return Vec::new();
        };
        book.visible
            .iter()
            .filter_map(|id| {
                let e = book.groups.get(id)?;
                let g = e.group.try_lock().ok()?;
                Some(Transfer {
                    group: id.clone(),
                    name: e.begin.name.clone(),
                    bytes: e.begin.bytes,
                    received: g.received + e.partial.load(Ordering::Relaxed),
                    status: g.label().into(),
                    cancellable: matches!(
                        g.state,
                        State::Listing | State::Ready | State::Verifying
                    ),
                })
            })
            .collect()
    }
    #[cfg(test)]
    pub(crate) fn elapse(&self, id: &str, duration: Duration) {
        let entry = self.get(id).unwrap();
        lock(&entry.group).updated -= duration;
    }
    pub fn sweep(&self) {
        let active = {
            let mut b = lock(&self.budget.0);
            b.expire();
            b.spaces.keys().cloned().collect::<Vec<_>>()
        };
        for id in active {
            let Some(entry) = lock(&self.book).groups.get(&id).cloned() else {
                continue;
            };
            let mut g = lock(&entry.group);
            if matches!(g.state, State::Ready | State::Listing)
                && (self.cancel.is_cancelled() || g.updated.elapsed() > IDLE)
            {
                let release = g.end(State::Cancelled);
                drop(g);
                drop(release);
            }
        }
    }
    pub fn begin(
        &self,
        start: Begin,
        create: impl FnOnce() -> Result<Box<dyn Destination>>,
    ) -> Result<Value> {
        self.live()?;
        leaf(&start.name)?;
        if start.parent.len() > 128
            || start.count > Limits::default().entries
            || start.bytes > Limits::default().bytes
            || !start.directory && start.count != 1
            || start.count == 0 && start.bytes != 0
        {
            return Err(Failure::Invalid);
        }
        self.sweep();
        let id = token(self.prefix);
        {
            let mut book = lock(&self.book);
            if let Some(existing) = book.ids.get(&start.request) {
                let e = book.groups.get(existing).ok_or(Failure::Busy)?;
                if e.begin != start {
                    return Err(Failure::Invalid);
                }
                return Ok(json!({"group":existing}));
            }
            let mut b = lock(&self.budget.0);
            if b.requests.len() >= MAX_REQUESTS {
                return Err(Failure::Conflict("请重新开启文件管理"));
            }
            if b.requests.contains_key(&start.request) {
                return Err(Failure::Invalid);
            }
            b.requests.insert(start.request, id.clone());
            book.ids.insert(start.request, id.clone());
        }
        let setup = (|| {
            let target = create()?;
            let volume = RootIdentity::from_dir(target.room())?;
            let free = target.room().available()?;
            self.live()?;
            lock(&self.budget.0).reserve(&id, &start, volume, free)?;
            let stage = Arc::new(Stage {
                id: id.clone(),
                target,
                budget: self.budget.clone(),
            });
            if start.directory {
                stage.target.room().mkdir("payload".as_ref(), 0o700)?;
            }
            Ok(stage)
        })();
        let mut book = lock(&self.book);
        let stage = match setup {
            Ok(s) => s,
            Err(err) => {
                book.ids.remove(&start.request);
                lock(&self.budget.0).requests.remove(&start.request);
                return Err(err);
            }
        };
        let group = Mutex::new(Group {
            state: State::Listing,
            stage: Some(stage),
            manifest: Manifest::default(),
            updated: Instant::now(),
            received: 0,
            completed: 0,
            total_files: 0,
            message: None,
        });
        if book.visible.len() >= 32 {
            let budget = lock(&self.budget.0);
            if let Some(index) = book
                .visible
                .iter()
                .rposition(|id| !budget.spaces.contains_key(id))
            {
                book.visible.remove(index);
            }
        }
        book.visible.push_front(id.clone());
        book.groups.insert(
            id.clone(),
            Arc::new(Entry {
                begin: start,
                group,
                partial: AtomicU64::new(0),
            }),
        );
        Ok(json!({"group":id}))
    }
    fn get(&self, id: &str) -> Result<Arc<Entry>> {
        self.live()?;
        lock(&self.book)
            .groups
            .get(id)
            .cloned()
            .ok_or(Failure::Expired)
    }
    pub fn request(&self, req: Request) -> Result<Value> {
        match req {
            Request::Manifest {
                group,
                offset,
                files,
            } => {
                let e = self.get(&group)?;
                let mut g = lock(&e.group);
                if g.state != State::Listing {
                    return Err(Failure::Invalid);
                }
                let stage = g.stage.clone().ok_or(Failure::Expired)?;
                if let Err(error) = g.manifest.append(&e.begin, &stage, offset, files) {
                    // A lost manifest response must not lose its failure reason.
                    g.message = Some(error.message());
                    g.end(State::Failed);
                    let receipt = g.status();
                    drop(g);
                    return Err(Failure::UploadFailed {
                        cause: Box::new(error),
                        receipt,
                    });
                }
                g.updated = Instant::now();
                Ok(g.status())
            }
            Request::Seal { group } => {
                let e = self.get(&group)?;
                let mut g = lock(&e.group);
                if g.state == State::Listing {
                    if g.manifest.files.len() != e.begin.count || g.manifest.bytes != e.begin.bytes
                    {
                        return Err(Failure::Invalid);
                    }
                    g.total_files = g.manifest.files.iter().filter(|f| !f.directory).count();
                    if g.manifest.names.len() >= 16384 {
                        g.message = Some("目录过大，建议复制导入或分目录处理")
                    }
                    g.state = State::Ready;
                    g.updated = Instant::now();
                }
                Ok(g.status())
            }
            Request::Slot { group, index } => self.slot(&group, index),
            Request::Status { group } => Ok(lock(&self.get(&group)?.group).status()),
            Request::Finish { group } => self.finish(&group),
            Request::Cancel { group } => {
                let e = self.get(&group)?;
                let mut g = lock(&e.group);
                if matches!(g.state, State::Listing | State::Ready | State::Verifying) {
                    let release = g.end(State::Cancelled);
                    drop(g);
                    drop(release);
                    g = lock(&e.group);
                }
                Ok(g.status())
            }
            _ => Err(Failure::Invalid),
        }
    }
    fn slot(&self, id: &str, index: usize) -> Result<Value> {
        let e = self.get(id)?;
        let mut g = lock(&e.group);
        if g.state == State::Done {
            return Ok(json!({"done":true}));
        }
        if g.state != State::Ready {
            return Err(Failure::Expired);
        }
        let item = g.manifest.files.get(index).ok_or(Failure::Invalid)?;
        if item.directory || g.manifest.stamps[index].is_some() {
            // Recovery walks acknowledged slots before the first new PUT.
            // Renew the normal idle window only after a valid slot check.
            g.updated = Instant::now();
            return Ok(json!({"done":true}));
        }
        let mut b = lock(&self.budget.0);
        b.expire();
        if b.tickets
            .values()
            .any(|s| s.group == id && s.index == index)
        {
            return Err(Failure::Busy);
        }
        if b.tickets.len() >= SLOTS || b.waiting.front().is_some_and(|(group, _)| group != id) {
            if !b.waiting.iter().any(|(group, _)| group == id) {
                b.waiting.push_back((id.into(), Instant::now()));
            }
            return Err(Failure::Busy);
        }
        b.waiting.pop_front();
        let ticket = token(self.prefix);
        g.updated = Instant::now();
        b.tickets.insert(
            ticket.clone(),
            Slot {
                group: id.into(),
                index,
                created: g.updated,
                running: false,
            },
        );
        Ok(json!({"ticket":ticket}))
    }
    pub fn upload(&self, ticket: &str, bytes: u64, body: &mut dyn Read) -> Result<Value> {
        self.live()?;
        let (id, index) = {
            let mut b = lock(&self.budget.0);
            b.expire();
            let slot = b.tickets.get_mut(ticket).ok_or(Failure::Expired)?;
            if slot.running || !slot.group.starts_with(self.prefix) {
                return Err(Failure::Busy);
            }
            slot.running = true;
            (slot.group.clone(), slot.index)
        };
        let result = self.stream(&id, index, bytes, body);
        lock(&self.budget.0).tickets.remove(ticket);
        result
    }
    fn stream(&self, id: &str, index: usize, bytes: u64, body: &mut dyn Read) -> Result<Value> {
        let e = self.get(id)?;
        let (stage, path) = {
            let g = lock(&e.group);
            if g.state != State::Ready {
                return Err(Failure::Expired);
            }
            let item = g.manifest.files.get(index).ok_or(Failure::Invalid)?;
            if bytes != item.size || item.directory || g.manifest.stamps[index].is_some() {
                return Err(Failure::Invalid);
            }
            (g.stage.clone().ok_or(Failure::Expired)?, item.path.clone())
        };
        let room = stage.target.room();
        let (parent, name) = if e.begin.directory {
            room.child("payload".as_ref())?
                .path_parent(Path::new(&path), true)?
        } else {
            (room.clone_handle()?, "payload".into())
        };
        let mut file = parent.create_unnamed_file(0o600)?;
        let mut buffer = vec![0u8; 128 * 1024];
        let mut remaining = bytes;
        let mut partial = Partial {
            bytes: 0,
            total: &e.partial,
        };
        loop {
            self.live()?;
            let n = body.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            remaining = remaining.checked_sub(n as u64).ok_or(Failure::Invalid)?;
            let mut g = lock(&e.group);
            if g.state != State::Ready {
                return Err(Failure::Expired);
            }
            g.updated = Instant::now();
            drop(g);
            file.write_all(&buffer[..n])?;
            partial.bytes += n as u64;
            partial.total.fetch_add(n as u64, Ordering::Relaxed);
        }
        if remaining != 0 {
            return Err(Failure::Invalid);
        }
        self.live()?;
        file.sync_all()?;
        parent.link_unnamed_file(&file, &name)?;
        let stamp = Stamp::of(&file.metadata()?);
        let mut g = lock(&e.group);
        if g.state != State::Ready {
            return Err(Failure::Expired);
        }
        g.manifest.stamps[index] = Some(stamp);
        g.completed += 1;
        drop(partial);
        g.received += bytes;
        g.updated = Instant::now();
        if let Some(space) = lock(&self.budget.0).spaces.get_mut(id) {
            space.remaining -= bytes;
        }
        Ok(g.status())
    }
    fn finish(&self, id: &str) -> Result<Value> {
        let e = self.get(id)?;
        let (stage, manifest) = {
            let mut g = lock(&e.group);
            if g.state != State::Ready {
                return Ok(g.status());
            }
            if g.completed != g.total_files || g.received != e.begin.bytes {
                return Err(Failure::Conflict("仍有文件未传完"));
            }
            g.state = State::Verifying;
            (
                g.stage.clone().ok_or(Failure::Expired)?,
                std::mem::take(&mut g.manifest),
            )
        };
        let check = || {
            self.live()?;
            if lock(&e.group).state != State::Verifying {
                return Err(Failure::Expired);
            }
            Ok(())
        };
        let result = manifest
            .verify(&stage, e.begin.directory, &check)
            .and_then(|()| {
                stage.target.publish(&manifest.files, &|| {
                    let mut g = lock(&e.group);
                    if g.state != State::Verifying {
                        return Err(Failure::Expired);
                    }
                    self.live()?;
                    g.state = State::Publishing;
                    Ok(())
                })
            });
        let mut g = lock(&e.group);
        if g.state != State::Cancelled {
            let state = if result.is_ok() && g.state == State::Publishing {
                State::Done
            } else {
                State::Failed
            };
            if state == State::Failed {
                g.message = Some(match result {
                    Err(Failure::Conflict(m)) => m,
                    _ if g.state == State::Publishing => "发布结果待核对，请刷新目录",
                    _ => "未能发布，目标可能已变化",
                });
            }
            g.end(state);
        }
        Ok(g.status())
    }
}
