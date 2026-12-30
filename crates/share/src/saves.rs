//! Per-listener save snapshots. Browsers see random handles, not private
//! locations. A transfer holds a snapshot, never a game's physical lease.
use crate::{
    inbox::{Transfer, UploadBudget},
    upload::{leaf, lock, token, Begin, Destination, Uploads},
    Archive, Download, Failure, Member, Request, Resource, Result, Service,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Weak,
    },
    time::{Duration, Instant},
};
use uuid::Uuid;
use wdeck_saves::{
    player::sharing::{self, Candidate, Export, Room, MAX_BYTES, MAX_CHANGES},
    SaveLimits, SaveRoots, SaveStore,
};
use wdeck_storage::{
    fs::{Dir, Stamp},
    Cancellation, RootIdentity,
};

const PAGE: usize = 48;
pub const MAX_VIEWS: usize = 3;
const MIXED_LIMIT: usize = 512;
const LIFETIME: Duration = Duration::from_secs(600);

fn open_store(root: &Path) -> Result<SaveStore> {
    SaveStore::open_with_limits(
        root,
        SaveLimits {
            max_bytes: MAX_BYTES,
            ..Default::default()
        },
    )
    .map_err(|_| Failure::Storage)
}

#[derive(Clone, PartialEq, Eq)]
pub struct Game {
    pub install: Uuid,
    pub title: String,
    pub binding: [u8; 32],
    pub roots: SaveRoots,
    pub origin: RootIdentity,
}

#[derive(Clone)]
pub struct Choice {
    pub key: Uuid,
    pub label: String,
    pub allowed: Arc<AtomicBool>,
}

/// Session and the snapshot index revoke the same grant on replacement,
/// expiration or loss of the listener. A grant never owns snapshot files.
pub struct Choices {
    pub items: Vec<Choice>,
    active: AtomicBool,
}
impl Choices {
    pub fn live(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }
    pub fn revoke(&self) {
        self.active.store(false, Ordering::Release);
        for item in &self.items {
            item.allowed.store(false, Ordering::Release)
        }
    }
}

pub trait Authority: Send + Sync {
    fn games(&self) -> Result<Vec<Game>>;
    fn check(&self, game: &Game, upload: bool) -> Result<()>;
    fn choices(&self, game: &Game, items: Arc<Choices>) -> Result<()>;
    fn expire_choices(&self);
    fn retained(&self, id: Uuid) -> Result<bool>;
    fn record(
        &self,
        game: &Game,
        candidate: Candidate,
        selected: Vec<Arc<AtomicBool>>,
    ) -> Result<()>;
}

struct Row {
    id: String,
    name: String,
    files: Vec<(usize, String)>,
    approval: Option<Arc<AtomicBool>>,
}

// Assign names in the snapshot's deterministic order, independent of the
// phones viewing it and any later handheld toggles. ZIP uses the same key.
#[derive(Default)]
struct Names(HashMap<String, usize>);
impl Names {
    fn take(&mut self, name: &str) -> Option<String> {
        use std::collections::hash_map::Entry;
        let mut key = leaf(name).ok()?;
        let path = Path::new(name);
        let stem = path.file_stem()?.to_str()?;
        let extension = &name[stem.len()..];
        if let Entry::Vacant(entry) = self.0.entry(key.clone()) {
            entry.insert(1);
            return Some(name.to_owned());
        }
        // Use a shared counter for the fallback, even when many long names
        // would collapse to the same basename after truncation.
        let long = name.len() > 240;
        if long {
            key.clear()
        }
        loop {
            let serial = self.0.entry(key.clone()).or_default();
            *serial += 1;
            let candidate = if long {
                format!("存档 ({serial}).bin")
            } else {
                format!("{stem} ({serial}){extension}")
            };
            if let Entry::Vacant(entry) = self.0.entry(leaf(&candidate).ok()?) {
                entry.insert(1);
                return Some(candidate);
            }
        }
    }
}
impl Row {
    fn visible(&self) -> bool {
        self.approval
            .as_ref()
            .is_none_or(|flag| flag.load(Ordering::Acquire))
    }
}

struct View {
    id: String,
    game: Game,
    export: Export,
    rows: Vec<Row>,
    indices: HashMap<String, usize>,
    created: Instant,
    choices: Arc<Choices>,
}
impl View {
    fn build(game: Game, export: Export, auth: &dyn Authority) -> Result<Self> {
        let mut rows = Vec::new();
        let mut choices = Vec::new();
        if export.emulator {
            // Only paired, complete groups have a browser handle. Subfiles
            // cannot be opened by guessing a URL or requesting them by ID.
            let mut groups = BTreeMap::<String, Vec<(usize, String)>>::new();
            for (idx, item) in export.items.iter().enumerate() {
                let path = item
                    .name
                    .strip_prefix("emulator/")
                    .ok_or(Failure::Invalid)?;
                if let Some((base, child)) = path.split_once('/') {
                    groups
                        .entry(base.into())
                        .or_default()
                        .push((idx, format!("save/{child}")));
                } else if let Some(base) = path.strip_suffix(".size") {
                    groups
                        .entry(base.into())
                        .or_default()
                        .push((idx, "save.size".into()));
                }
            }
            for (base, files) in groups {
                if files.len() < 2
                    || !files.iter().any(|(_, n)| n == "save.size")
                    || base.strip_prefix("save_user_").is_some_and(|account| {
                        let account = account.to_ascii_lowercase();
                        files
                            .iter()
                            .any(|(_, n)| n.to_ascii_lowercase().contains(&account))
                    })
                {
                    continue;
                }
                let name = format!("模拟器存档 {}", rows.len() + 1);
                rows.push(Row {
                    id: token("sf"),
                    name,
                    files,
                    approval: None,
                });
            }
        } else {
            let mut names = Names::default();
            let mut aliases = vec![None; export.items.len()];
            // Unapproved files must not change the public names.
            for automatic in [true, false] {
                for (idx, item) in export
                    .items
                    .iter()
                    .enumerate()
                    .filter(|(_, i)| i.automatic == automatic)
                {
                    if !automatic && item.name.len() > 512 {
                        continue;
                    }
                    let name = Path::new(&item.name)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .ok_or(Failure::Invalid)?;
                    aliases[idx] = names.take(name);
                }
            }
            for (idx, (item, alias)) in export.items.iter().zip(aliases).enumerate() {
                let Some(name) = alias else { continue };
                let approval = if item.automatic {
                    None
                } else {
                    if choices.len() >= MIXED_LIMIT {
                        continue;
                    }
                    let allowed = Arc::new(AtomicBool::new(false));
                    let mut label = format!("{} · {}", game.title, item.name);
                    if !Path::new(&item.name).ends_with(&name) {
                        label.push_str(&format!(" → {name}"))
                    }
                    choices.push(Choice {
                        key: Uuid::new_v4(),
                        label,
                        allowed: allowed.clone(),
                    });
                    Some(allowed)
                };
                rows.push(Row {
                    id: token("sf"),
                    name: name.clone(),
                    files: vec![(idx, name)],
                    approval,
                });
            }
        }
        let choices = Arc::new(Choices {
            items: choices,
            active: AtomicBool::new(true),
        });
        auth.choices(&game, choices.clone())?;
        let indices = rows
            .iter()
            .enumerate()
            .map(|(i, row)| (row.id.clone(), i))
            .collect();
        Ok(Self {
            id: token("sv"),
            game,
            export,
            rows,
            indices,
            created: Instant::now(),
            choices,
        })
    }
    fn find(&self, id: &str) -> Result<&Row> {
        self.indices
            .get(id)
            .map(|i| &self.rows[*i])
            .filter(|row| row.visible())
            .ok_or(Failure::Expired)
    }
    fn live(&self) -> Result<()> {
        if self.live_at(Instant::now()) {
            Ok(())
        } else {
            Err(Failure::Expired)
        }
    }
    fn live_at(&self, now: Instant) -> bool {
        self.choices.live() && now.saturating_duration_since(self.created) < LIFETIME
    }
    fn list(&self, cursor: Option<&str>) -> Result<Value> {
        self.live()?;
        let offset = offset(cursor, &self.id, self.rows.len())?;
        let mut out = Vec::new();
        let mut next = offset;
        for row in self.rows.iter().skip(offset) {
            next += 1;
            if !row.visible() {
                continue;
            }
            let len = row
                .files
                .iter()
                .map(|(i, _)| self.export.items[*i].bytes)
                .sum::<u64>();
            let actions = if self.export.emulator {
                vec!["download"]
            } else {
                vec!["download", "replace"]
            };
            let kind = if self.export.emulator { "dir" } else { "file" };
            out.push(json!({"id":row.id,"name":row.name,"kind":kind,"size":len,"actions":actions}));
            if out.len() == PAGE {
                break;
            }
        }
        let note = if self.export.emulator {
            "模拟器存档仅可整组下载"
        } else {
            "如有其他文件，请在掌机选择开放后刷新。回传后请在掌机存档管理中确认恢复。"
        };
        let mut page = json!({"area":"saves","id":self.id,"name":self.game.title,"actions":[],"items":out,"note":note});
        if next < self.rows.len() {
            page["next"] = json!(format!("{}-{next}", self.id))
        }
        Ok(page)
    }
    fn download(
        self: &Arc<Self>,
        index: usize,
        name: String,
        approval: Option<Arc<AtomicBool>>,
        stop: &Cancellation,
    ) -> Download {
        Download {
            name,
            content: None,
            len: self.export.items[index].bytes,
            reader: Box::new(Source {
                view: Arc::downgrade(self),
                index,
                approval,
                stop: stop.clone(),
                file: None,
            }),
        }
    }
}

// Open one member at a time, including for large emulator archives.
struct Source {
    view: Weak<View>,
    index: usize,
    approval: Option<Arc<AtomicBool>>,
    stop: Cancellation,
    file: Option<(std::fs::File, Stamp)>,
}
impl Source {
    fn file(&mut self) -> io::Result<&mut std::fs::File> {
        let view = self.view.upgrade().ok_or(io::ErrorKind::PermissionDenied)?;
        if self.stop.is_cancelled()
            || view.live().is_err()
            || self
                .approval
                .as_ref()
                .is_some_and(|a| !a.load(Ordering::Acquire))
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if self.file.is_none() {
            self.file = Some(
                view.export
                    .open(self.index, &self.stop)
                    .map_err(|_| io::ErrorKind::InvalidData)?,
            );
        }
        let (file, stamp) = self.file.as_mut().ok_or(io::ErrorKind::InvalidData)?;
        if Stamp::of(&file.metadata()?) != *stamp {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(file)
    }
}
impl Read for Source {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        let n = self.file()?.read(b)?;
        self.file()?;
        Ok(n)
    }
}
impl Seek for Source {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.file()?.seek(to)
    }
}

fn offset(cursor: Option<&str>, version: &str, size: usize) -> Result<usize> {
    let Some(cursor) = cursor else { return Ok(0) };
    cursor
        .strip_prefix(version)
        .and_then(|s| s.strip_prefix('-'))
        .and_then(|n| n.parse().ok())
        .filter(|&i| i < size)
        .ok_or(Failure::Expired)
}

struct Ticket {
    at: Instant,
    ids: Vec<String>,
}
#[derive(Default)]
struct Index {
    version: String,
    games: Vec<(String, Game)>,
    views: VecDeque<Arc<View>>,
    tickets: HashMap<String, Ticket>,
    collected: bool,
}

pub struct Saves {
    root: PathBuf,
    auth: Arc<dyn Authority>,
    uploads: Uploads,
    cancel: Cancellation,
    index: Mutex<Index>,
    exporting: Mutex<()>,
}

impl Saves {
    pub fn new(root: PathBuf, auth: Arc<dyn Authority>, budget: Arc<UploadBudget>) -> Self {
        let cancel = Cancellation::default();
        let mut uploads = Uploads::new("su", cancel.clone());
        uploads.budget = budget;
        Self {
            root,
            auth,
            uploads,
            cancel,
            index: Mutex::default(),
            exporting: Mutex::new(()),
        }
    }
    pub fn sweep(&self) {
        self.uploads.sweep();
        self.update_views(None, Instant::now());
    }

    fn update_views(&self, new: Option<Arc<View>>, now: Instant) {
        let mut index = lock(&self.index);
        if new.is_none() && index.views.iter().all(|v| v.live_at(now)) {
            return;
        }
        let (mut kept, mut retired): (VecDeque<_>, VecDeque<_>) =
            index.views.drain(..).partition(|v| {
                new.as_ref()
                    .is_none_or(|latest| v.game.install != latest.game.install)
                    && v.live_at(now)
            });
        if let Some(view) = new {
            kept.push_front(view)
        }
        retired.extend(kept.drain(MAX_VIEWS.min(kept.len())..));
        index.views = kept;
        for view in &retired {
            view.choices.revoke()
        }
        drop(index);
        if !retired.is_empty() {
            self.auth.expire_choices();
            drop(retired);
        }
    }
    pub fn transfers(&self) -> Vec<Transfer> {
        self.uploads.transfers()
    }
    fn root(&self, cursor: Option<&str>) -> Result<Value> {
        let games = self.auth.games()?;
        let mut index = lock(&self.index);
        if index.version.is_empty() || !index.games.iter().map(|(_, g)| g).eq(&games) {
            index.games = games.into_iter().map(|g| (token("sg"), g)).collect();
            index.version = token("sc");
        }
        let start = offset(cursor, &index.version, index.games.len())?;
        let end = (start + PAGE).min(index.games.len());
        let items = index.games[start..end]
            .iter()
            .map(|(id, game)| json!({"name":game.title,"id":id,"kind":"dir","actions":["open"]}))
            .collect::<Vec<_>>();
        let mut page =
            json!({"id":"saves","area":"saves","name":"存档","items":items,"actions":[]});
        if end < index.games.len() {
            page["next"] = json!(format!("{}-{end}", index.version))
        }
        Ok(page)
    }
    fn view(&self, id: &str) -> Result<Arc<View>> {
        if self.cancel.is_cancelled() {
            return Err(Failure::Expired);
        }
        let view = lock(&self.index)
            .views
            .iter()
            .find(|v| v.id == id || v.indices.contains_key(id))
            .cloned()
            .ok_or(Failure::Expired)?;
        view.live()?;
        self.auth.check(&view.game, false)?;
        Ok(view)
    }
    fn export(&self, id: &str) -> Result<Arc<View>> {
        let _guard = self.exporting.try_lock().map_err(|_| Failure::Busy)?;
        let game = lock(&self.index)
            .games
            .iter()
            .find(|(key, _)| key == id)
            .map(|(_, g)| g.clone())
            .ok_or(Failure::Expired)?;
        self.auth.check(&game, false)?;
        let prior = lock(&self.index)
            .views
            .iter()
            .find(|view| view.game == game && view.live().is_ok())
            .cloned();
        let store = open_store(&self.root)?;
        if !lock(&self.index).collected {
            sharing::collect(&store, |key| {
                self.auth
                    .retained(key)
                    .map_err(|_| anyhow::anyhow!("registry unavailable"))
            })
            .map_err(|_| Failure::Storage)?;
            lock(&self.index).collected = true;
        }
        let export = {
            let guard = store
                .lock_for(game.install, &game.roots, Some(&game.origin))
                .map_err(|_| Failure::Busy)?;
            self.auth.check(&game, false)?;
            let player = store
                .player(&guard, &game.roots)
                .map_err(|_| Failure::Expired)?;
            if let Some(view) = prior {
                if player
                    .web_validate(game.binding, &view.export, &self.cancel)
                    .is_ok()
                {
                    return Ok(view);
                }
            }
            player
                .web_export(game.binding, &self.cancel)
                .map_err(|_| Failure::Conflict("无法导出，请检查存档冲突、大小与剩余空间"))?
        };
        self.auth.check(&game, false)?;
        let view = Arc::new(View::build(game, export, self.auth.as_ref())?);
        self.update_views(Some(view.clone()), Instant::now());
        Ok(view)
    }
    fn begin(&self, start: Begin) -> Result<Value> {
        if !(1..=MAX_CHANGES).contains(&start.count) || start.bytes == 0 || start.bytes > MAX_BYTES
        {
            return Err(Failure::Invalid);
        }
        let parent = start.parent.clone();
        let request = start.request;
        self.uploads.begin(start, || {
            let view = self.view(&parent)?;
            if parent != view.id || view.export.emulator {
                return Err(Failure::Invalid);
            }
            self.auth.check(&view.game, true)?;
            let store = open_store(&self.root)?;
            let room = Room::new(&store).map_err(|_| Failure::Storage)?;
            Ok(Box::new(Upload {
                room,
                view: Arc::downgrade(&view),
                request,
                root: self.root.clone(),
                auth: self.auth.clone(),
                cancel: self.cancel.clone(),
            }))
        })
    }
}

struct Upload {
    room: Room,
    view: Weak<View>,
    request: Uuid,
    root: PathBuf,
    auth: Arc<dyn Authority>,
    cancel: Cancellation,
}
impl Destination for Upload {
    fn room(&self) -> &Dir {
        self.room.directory()
    }
    fn validate(&self, file: &Member) -> Result<()> {
        let view = self.view.upgrade().ok_or(Failure::Expired)?;
        view.live()?;
        let target = view.find(file.target.as_deref().ok_or(Failure::Invalid)?)?;
        if file.directory || file.size == 0 || file.path != target.name {
            return Err(Failure::Invalid);
        }
        Ok(())
    }
    fn publish(&self, files: &[Member], permit: &dyn Fn() -> Result<()>) -> Result<()> {
        let view = self.view.upgrade().ok_or(Failure::Expired)?;
        view.live()?;
        let mut selected = Vec::new();
        let mut approvals = Vec::new();
        for file in files {
            let row = view.find(file.target.as_deref().ok_or(Failure::Invalid)?)?;
            if let Some(a) = &row.approval {
                approvals.push(a.clone())
            }
            selected.push((row.files[0].0, file.path.clone()));
        }
        let game = &view.game;
        let receipt = view
            .export
            .candidate(
                &self.room,
                self.request,
                game.title.clone(),
                &selected,
                &self.cancel,
            )
            .map_err(|_| Failure::Conflict("内容没有变化或替换件无效"))?;
        self.auth.check(game, true)?;
        let store = open_store(&self.root)?;
        let guard = store
            .lock_for(game.install, &game.roots, Some(&game.origin))
            .map_err(|_| Failure::Busy)?;
        let player = store
            .player(&guard, &game.roots)
            .map_err(|_| Failure::Expired)?;
        player
            .web_validate(game.binding, &view.export, &self.cancel)
            .map_err(|_| Failure::Conflict("存档版本已变化，请重新导出"))?;
        view.live()?;
        permit()?;
        self.auth.record(game, receipt, approvals)?;
        self.room.retain();
        Ok(())
    }
}

impl Service for Saves {
    fn request(&self, req: Request) -> Result<Value> {
        if self.cancel.is_cancelled() {
            return Err(Failure::Expired);
        }
        match req {
            Request::List { id, cursor } if id == "saves" => self.root(cursor.as_deref()),
            Request::List { id, cursor } if id.starts_with("sg") && cursor.is_none() => {
                self.export(&id)?.list(None)
            }
            Request::List { id, cursor } => {
                let view = self.view(&id)?;
                if id != view.id {
                    return Err(Failure::Invalid);
                }
                view.list(cursor.as_deref())
            }
            Request::Zip { ids, all: false } => {
                if ids.is_empty() || ids.len() > 512 || ids.iter().any(|id| id.len() > 64) {
                    return Err(Failure::Invalid);
                }
                let view = self.view(&ids[0])?;
                let mut unique = HashSet::new();
                for id in &ids {
                    view.find(id)?;
                    if !unique.insert(id) {
                        return Err(Failure::Invalid);
                    }
                }
                let ticket = token("sz");
                let mut index = lock(&self.index);
                index
                    .tickets
                    .retain(|_, t| t.at.elapsed() < Duration::from_secs(90));
                if index.tickets.len() >= 8 {
                    return Err(Failure::Busy);
                }
                index.tickets.insert(
                    ticket.clone(),
                    Ticket {
                        at: Instant::now(),
                        ids,
                    },
                );
                Ok(json!({"ticket":ticket}))
            }
            Request::Begin {
                request,
                parent,
                name,
                count,
                bytes,
                ..
            } => self.begin(Begin {
                request,
                parent,
                name,
                count,
                bytes,
                directory: true,
            }),
            other => self.uploads.request(other),
        }
    }
    fn upload(&self, ticket: &str, bytes: u64, body: &mut dyn Read) -> Result<Value> {
        self.uploads.upload(ticket, bytes, body)
    }
    fn download(&self, kind: Resource, id: &str) -> Result<Download> {
        if !matches!(kind, Resource::File) {
            return Err(Failure::Invalid);
        }
        let view = self.view(id)?;
        if view.export.emulator {
            return Err(Failure::Invalid);
        }
        let row = view.find(id)?;
        Ok(view.download(
            row.files[0].0,
            row.name.clone(),
            row.approval.clone(),
            &self.cancel,
        ))
    }
    fn archive(&self, ticket: &str) -> Result<Box<dyn Archive>> {
        let ticket = lock(&self.index)
            .tickets
            .remove(ticket)
            .filter(|t| t.at.elapsed() < Duration::from_secs(90))
            .ok_or(Failure::Expired)?;
        let view = self.view(&ticket.ids[0])?;
        let mut files = Vec::new();
        for id in &ticket.ids {
            let row = view.find(id)?;
            for (index, name) in &row.files {
                let path = if view.export.emulator {
                    format!("{}/{name}", row.name)
                } else {
                    name.clone()
                };
                files.push(view.download(*index, path, row.approval.clone(), &self.cancel));
            }
        }
        crate::archive(files)
    }
    fn revoke(&self) {
        self.cancel.cancel()
    }
}

#[cfg(test)]
mod tests;
