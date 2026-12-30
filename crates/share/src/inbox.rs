//! A session-bound view of an independently owned receiving directory.
mod vault;
pub use vault::registered;
#[cfg(test)]
mod tests;

pub use crate::upload::{Transfer, UploadBudget};
use crate::{
    upload::{key, leaf, lock, token, Begin, Destination, Uploads},
    Archive, Download, Edit, Failure, Member, Request, Resource, Result, Service,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    fs::{File, Metadata, ReadDir},
    io::{self, Read, Seek, SeekFrom},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use uuid::Uuid;
use vault::Vault;
use wdeck_storage::{
    file_actions as actions,
    fs::{Dir, Identity, Stamp},
    Cancellation, RootIdentity, WorkOptions,
};

/// Session includes selected sources, volume siblings, and outstanding tasks.
/// A lease excludes overlapping owners until its last worker has settled.
pub trait Authority: Send + Sync {
    fn protected(&self) -> Result<Vec<PathBuf>>;
    /// Whole libraries and private areas, excluding transient task claims below the inbox.
    fn excluded_roots(&self) -> Result<Vec<PathBuf>> {
        self.protected()
    }
    fn reserve(&self, paths: &[PathBuf]) -> Result<Box<dyn Lease>>;
}
pub trait Lease: Send {
    fn commit(&self) -> Result<()>;
}
fn storage(error: anyhow::Error) -> Failure {
    use wdeck_storage::Issue;
    match wdeck_storage::issue(&error) {
        Issue::Busy => Failure::Busy,
        Issue::Conflict => Failure::Conflict("名称已使用或文件被占用"),
        Issue::Limit => Failure::Conflict("目录过大，请分目录处理"),
        Issue::SourceChanged | Issue::SourceUnavailable => Failure::Expired,
        _ => Failure::Storage,
    }
}
fn disjoint(paths: &[PathBuf], protected: &[PathBuf]) -> Result<()> {
    wdeck_storage::check_disjoint(paths, protected, &Cancellation::default()).map_err(storage)
}
fn empty_name(dir: &Dir, name: &str) -> Result<()> {
    let wanted = leaf(name)?;
    for (index, entry) in dir.read_dir()?.enumerate() {
        if index >= wdeck_storage::Limits::default().entries {
            return Err(Failure::Conflict("目录已满"));
        }
        if entry?
            .file_name()
            .to_str()
            .is_some_and(|n| leaf(n).is_ok_and(|n| n == wanted))
        {
            return Err(Failure::Conflict("已有同名文件或目录，请改名后上传"));
        }
    }
    Ok(())
}
fn owned(meta: &Metadata) -> Result<()> {
    if meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o022 != 0
        || !(meta.is_dir() || meta.is_file() && meta.nlink() == 1)
    {
        return Err(Failure::Expired);
    }
    Ok(())
}

const ROOT: &str = "inbox";
const CACHE: usize = 8192;
const PAGE: usize = 100;
const LIMIT: usize = 128;
const LIFETIME: Duration = Duration::from_secs(120);
struct Node {
    relative: PathBuf,
    stamp: Stamp,
    dir: bool,
    identity: Identity,
}
impl Node {
    fn capture(relative: PathBuf, file: &File) -> Result<Self> {
        let m = file.metadata()?;
        owned(&m)?;
        Ok(Self {
            relative,
            stamp: Stamp::of(&m),
            identity: Identity::of(file)?,
            dir: m.is_dir(),
        })
    }
    fn name(&self) -> Result<&str> {
        self.relative
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or(Failure::Invalid)
    }
    fn open(&self, vault: &Vault) -> Result<File> {
        let file = vault.root()?.read_path(&self.relative)?;
        let m = file.metadata()?;
        owned(&m)?;
        if Stamp::of(&m) != self.stamp || Identity::of(&file)? != self.identity {
            return Err(Failure::Expired);
        }
        Ok(file)
    }
}
struct Page {
    directory: String,
    stamp: Stamp,
    names: ReadDir,
    created: Instant,
}
struct EditReceipt {
    signature: [u8; 32],
    result: Option<Result<Value>>,
}
#[derive(Default)]
struct Catalog {
    nodes: HashMap<String, Arc<Node>>,
    order: VecDeque<String>,
    cursors: HashMap<String, Page>,
    replay: VecDeque<(String, Stamp, Instant, Value)>,
    tickets: HashMap<String, (Instant, Snapshot)>,
    edits: HashMap<Uuid, EditReceipt>,
}
impl Catalog {
    fn expire(&mut self) {
        self.replay.retain(|(_, _, at, _)| at.elapsed() < LIFETIME);
        self.cursors.retain(|_, p| p.created.elapsed() < LIFETIME);
        self.tickets.retain(|_, (t, _)| t.elapsed() < LIFETIME);
    }
    fn remember(&mut self, id: String, node: Node) {
        if self.nodes.contains_key(&id) {
            return;
        }
        if self.nodes.len() >= CACHE {
            if let Some(old) = self.order.pop_front() {
                self.nodes.remove(&old);
            }
        }
        self.order.push_back(id.clone());
        self.nodes.insert(id, Arc::new(node));
    }
}

pub struct Inbox {
    vault: Arc<Vault>,
    cancel: Cancellation,
    catalog: Mutex<Catalog>,
    secret: Uuid,
    uploads: Uploads,
    scanning: Mutex<()>,
}
impl Inbox {
    pub fn open(
        home: &Path,
        state: &Path,
        candidates: &[PathBuf],
        authority: Arc<dyn Authority>,
    ) -> Result<Self> {
        let vault = Vault::open(home, state, candidates, authority)?;
        let cancel = Cancellation::default();
        Ok(Self {
            vault,
            scanning: Mutex::default(),
            uploads: Uploads::new("i", cancel.clone()),
            cancel,
            catalog: Mutex::default(),
            secret: Uuid::new_v4(),
        })
    }
    pub fn with_budget(mut self, budget: Arc<UploadBudget>) -> Self {
        self.uploads.budget = budget;
        self
    }
    pub fn path(&self) -> &Path {
        &self.vault.path
    }
    pub fn transfers(&self) -> Vec<Transfer> {
        self.uploads.transfers()
    }
    pub fn sweep(&self) {
        self.uploads.sweep();
        lock(&self.catalog).expire();
    }
    fn live(&self) -> Result<()> {
        if self.cancel.is_cancelled() {
            return Err(Failure::Expired);
        }
        Ok(())
    }
    fn node(&self, id: &str) -> Result<Arc<Node>> {
        lock(&self.catalog)
            .nodes
            .get(id)
            .cloned()
            .ok_or(Failure::Expired)
    }
    fn directory(&self, id: &str) -> Result<(PathBuf, Dir)> {
        if id == ROOT {
            return Ok((PathBuf::new(), self.vault.root()?));
        }
        let node = self.node(id)?;
        if !node.dir {
            return Err(Failure::Invalid);
        }
        let dir = self.vault.folder(&node.relative)?;
        if dir.identity()? != node.identity {
            return Err(Failure::Expired);
        }
        Ok((node.relative.clone(), dir))
    }
    fn list(&self, id: String, cursor: Option<String>) -> Result<Value> {
        let (parent, dir) = self.directory(&id)?;
        let stamp = Stamp::of(&dir.metadata()?);
        let mut page = if let Some(cursor) = &cursor {
            let mut catalog = lock(&self.catalog);
            catalog.expire();
            if let Some((_, saved, _, result)) =
                catalog.replay.iter().find(|(k, _, _, _)| k == cursor)
            {
                return if *saved == stamp && result["id"] == id {
                    Ok(result.clone())
                } else {
                    Err(Failure::Expired)
                };
            }
            let p = catalog.cursors.remove(cursor).ok_or(Failure::Expired)?;
            if p.stamp != stamp || p.directory != id {
                return Err(Failure::Expired);
            }
            p
        } else {
            Page {
                stamp,
                directory: id.clone(),
                names: dir.read_dir()?,
                created: Instant::now(),
            }
        };
        let protected = self.vault.auth.protected()?;
        let occupied = |p: &Path| {
            protected
                .iter()
                .any(|root| wdeck_storage::lexical_overlap(p, root))
        };
        let mut items = Vec::new();
        let mut more = true;
        for _ in 0..PAGE {
            self.live()?;
            let Some(entry) = page.names.next() else {
                more = false;
                break;
            };
            let os = entry?.file_name();
            let Some(name) = os.to_str() else { continue };
            if leaf(name).is_err() {
                continue;
            }
            let relative = parent.join(name);
            if key(relative.to_str().ok_or(Failure::Invalid)?).is_err() {
                continue;
            }
            let Ok(file) = dir.read(&os) else { continue };
            let Ok(row) = Node::capture(relative, &file) else {
                continue;
            };
            let mut hash = Sha256::new();
            hash.update(self.secret.as_bytes());
            hash.update(
                serde_json::to_vec(&(&row.relative, row.stamp)).map_err(|_| Failure::Storage)?,
            );
            let item_id = format!("i{:x}", hash.finalize());
            let mut actions = vec!["download"];
            if row.dir {
                actions.push("open")
            }
            if !occupied(&self.path().join(&row.relative)) {
                actions.extend(["rename", "move", "trash"])
            }
            let mut item = json!({"id":item_id,"name":name,"kind":if row.dir{"dir"}else{"file"},"actions":actions});
            if !row.dir {
                item["size"] = json!(file.metadata()?.len());
            }
            lock(&self.catalog).remember(item_id, row);
            items.push(item);
        }
        if Stamp::of(&self.vault.folder(&parent)?.metadata()?) != stamp {
            return Err(Failure::Expired);
        }
        let display = parent
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("导入区");
        let mut actions = Vec::new();
        if !protected
            .iter()
            .any(|p| self.path().join(&parent).starts_with(p))
        {
            actions.extend(["upload", "mkdir"]);
        }
        let mut value = json!({"name":display,"area":"inbox","id":id,"items":items,"actions":actions,"free":dir.available()?});
        if more {
            let next = token("i");
            let mut catalog = lock(&self.catalog);
            catalog.expire();
            if catalog.cursors.len() >= 32 {
                return Err(Failure::Busy);
            }
            catalog.cursors.insert(next.clone(), page);
            value["next"] = json!(next);
        }
        if let Some(key) = cursor {
            let mut catalog = lock(&self.catalog);
            if catalog.replay.len() >= 32 {
                catalog.replay.pop_front();
            }
            catalog
                .replay
                .push_back((key, stamp, Instant::now(), value.clone()));
        }
        Ok(value)
    }
    fn download_file(&self, node: &Node, name: String) -> Result<Download> {
        self.live()?;
        let file = node.open(&self.vault)?;
        if node.dir {
            return Err(Failure::Invalid);
        }
        Ok(Download {
            name,
            content: None,
            len: file.metadata()?.len(),
            reader: Box::new(Version {
                file,
                stamp: node.stamp,
                cancel: self.cancel.clone(),
            }),
        })
    }
    fn zip(&self, ids: Vec<String>) -> Result<Value> {
        if ids.is_empty() || ids.len() > LIMIT {
            return Err(Failure::Invalid);
        }
        let _scanner = self.scanning.try_lock().map_err(|_| Failure::Busy)?;
        let mut batch = Snapshot::default();
        for id in ids {
            let node = self.node(&id)?;
            batch.capture(
                &self.cancel,
                &node,
                node.name()?.to_owned(),
                node.open(&self.vault)?,
            )?;
        }
        if batch.files.is_empty() {
            return Err(Failure::Conflict("所选目录中没有可下载的文件"));
        }
        let ticket = token("i");
        let mut catalog = lock(&self.catalog);
        catalog.expire();
        let (names, items) = catalog
            .tickets
            .values()
            .fold((batch.names, batch.count), |(n, c), (_, s)| {
                (n + s.names, c + s.count)
            });
        if catalog.tickets.len() >= 16 || names > ZIP_PATHS || items > ZIP_ITEMS {
            return Err(Failure::Busy);
        }
        catalog
            .tickets
            .insert(ticket.clone(), (Instant::now(), batch));
        Ok(json!({"ticket":ticket}))
    }
    fn edit(
        &self,
        request: Uuid,
        action: Edit,
        ids: Vec<String>,
        parent: Option<String>,
        name: Option<String>,
    ) -> Result<Value> {
        if ids.len() > 64 || ids.iter().any(|id| id.len() > 128) {
            return Err(Failure::Invalid);
        }
        let kind = match action {
            Edit::Mkdir => actions::Kind::NewFolder,
            Edit::Rename => actions::Kind::Rename,
            Edit::Move => actions::Kind::Move,
            Edit::Trash => actions::Kind::Trash,
        };
        let signature: [u8; 32] = Sha256::digest(
            serde_json::to_vec(&(kind, &ids, &parent, &name)).map_err(|_| Failure::Invalid)?,
        )
        .into();
        {
            let mut c = lock(&self.catalog);
            if let Some(receipt) = c.edits.get(&request) {
                if receipt.signature != signature {
                    return Err(Failure::Invalid);
                }
                return match &receipt.result {
                    None => Err(Failure::Busy),
                    Some(Ok(value)) => Ok(value.clone()),
                    Some(Err(_)) => Err(Failure::Conflict("操作未完成，请刷新目录核对")),
                };
            }
            if c.edits.len() >= 4096 {
                return Err(Failure::Conflict("请重新开启文件管理"));
            }
            c.edits.insert(
                request,
                EditReceipt {
                    signature,
                    result: None,
                },
            );
        }
        let result = self.change(kind, &ids, parent.as_deref(), name.as_deref());
        let receipt = match &result {
            Ok(v) => Ok(v.clone()),
            Err(_) => Err(Failure::Expired),
        };
        lock(&self.catalog)
            .edits
            .get_mut(&request)
            .expect("reserved edit")
            .result = Some(receipt);
        result
    }
    fn change(
        &self,
        kind: actions::Kind,
        ids: &[String],
        parent: Option<&str>,
        name: Option<&str>,
    ) -> Result<Value> {
        use actions::Kind::{Move, NewFolder, Rename, Trash};
        let _guard = lock(&self.vault.mutations);
        let folder = match kind {
            NewFolder | Move => {
                if (kind == NewFolder) != ids.is_empty() || name.is_some() != (kind == NewFolder) {
                    return Err(Failure::Invalid);
                }
                let (path, _) = self.directory(parent.ok_or(Failure::Invalid)?)?;
                Some(self.folder(&path)?)
            }
            Rename if ids.len() == 1 && name.is_some() && parent.is_none() => None,
            Trash if !ids.is_empty() && name.is_none() && parent.is_none() => None,
            _ => return Err(Failure::Invalid),
        };
        if let Some(name) = name {
            leaf(name)?;
        }
        let mut done = 0;
        let mut failed = Vec::new();
        for index in 0..ids.len().max(1) {
            let result = (|| {
                let node = ids.get(index).map(|id| self.node(id)).transpose()?;
                let source = node.as_ref().map(|n| self.row(n)).transpose()?;
                let rename = if kind == Rename {
                    let parent = node
                        .as_ref()
                        .and_then(|n| n.relative.parent())
                        .ok_or(Failure::Invalid)?;
                    Some(self.folder(parent)?)
                } else {
                    None
                };
                let target = if let Some(dir) = folder.as_ref().or(rename.as_ref()) {
                    let target_name = name
                        .or_else(|| source.as_ref().map(actions::Row::name))
                        .ok_or(Failure::Invalid)?;
                    Some((dir, target_name))
                } else {
                    None
                };
                self.perform(actions::Request {
                    kind,
                    source: source.as_ref(),
                    target,
                })
            })();
            match result {
                Ok(()) => done += 1,
                Err(error) if ids.len() <= 1 => return Err(error),
                Err(_) => failed.push(index),
            }
        }
        if done == 0 {
            return Err(Failure::Conflict("操作未完成，请刷新目录核对"));
        }
        Ok(json!({"message":format!("已完成 {done} / {} 项",ids.len().max(1)),"failed":failed}))
    }
    fn folder(&self, path: &Path) -> Result<actions::Folder> {
        let dir = self.vault.folder(path)?;
        let absolute = if path.as_os_str().is_empty() {
            self.path().to_owned()
        } else {
            self.path().join(path)
        };
        let folder = actions::Folder::capture(&absolute, &self.vault.home).map_err(storage)?;
        if Dir::open(&absolute)?.identity()? != dir.identity()? {
            return Err(Failure::Expired);
        }
        Ok(folder)
    }
    fn row(&self, node: &Node) -> Result<actions::Row> {
        let parent = node.relative.parent().ok_or(Failure::Invalid)?;
        let folder = self.folder(parent)?;
        let row = folder
            .rows([node.name()?.to_owned()])
            .map_err(storage)?
            .pop()
            .flatten()
            .ok_or(Failure::Expired)?;
        node.open(&self.vault)?;
        Ok(row)
    }
    fn perform(&self, request: actions::Request<'_>) -> Result<()> {
        self.live()?;
        let protected = self.vault.auth.protected()?;
        let mut intent = actions::review(request, &protected, &self.cancel).map_err(storage)?;
        if intent.cross_volume() {
            return Err(Failure::Invalid);
        }
        let paths = intent.claims().map(Path::to_owned).collect::<Vec<_>>();
        let lease = self.vault.auth.reserve(&paths)?;
        self.vault.checkpoint(&intent)?;
        let result = (|| {
            lease.commit()?;
            self.live()?;
            let run = actions::Execution {
                home: &self.vault.home,
                protected: &protected,
                cancel: &self.cancel,
                options: &WorkOptions::default(),
                source_scope: None,
            };
            intent
                .execute(&run, |step| {
                    self.vault
                        .checkpoint(step)
                        .map_err(|_| anyhow::anyhow!("file receipt failed"))
                })
                .map_err(storage)
        })();
        if result.is_err() && intent.keep_visible(&Cancellation::default()).is_ok() {
            self.vault.checkpoint(&intent)?;
        }
        result
    }
}
impl Service for Inbox {
    fn request(&self, query: Request) -> Result<Value> {
        self.live()?;
        match query {
            Request::List { id, cursor } => self.list(id, cursor),
            Request::Zip { ids, all: false } => self.zip(ids),
            Request::Edit {
                request,
                action,
                ids,
                parent,
                name,
            } => self.edit(request, action, ids, parent, name),
            Request::Begin {
                request,
                parent,
                name,
                directory,
                count,
                bytes,
            } => {
                let begin = Begin {
                    request,
                    parent: parent.clone(),
                    name: name.clone(),
                    directory,
                    count,
                    bytes,
                };
                self.uploads.begin(begin, || {
                    let (path, dir) = self.directory(&parent)?;
                    self.vault
                        .destination(&path, dir.identity()?, &name, request)
                })
            }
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
        let node = self.node(id)?;
        self.download_file(&node, node.name()?.to_owned())
    }
    fn archive(&self, ticket: &str) -> Result<Box<dyn Archive>> {
        self.live()?;
        let batch = {
            let mut catalog = lock(&self.catalog);
            catalog.expire();
            catalog.tickets.remove(ticket).ok_or(Failure::Expired)?.1
        };
        let root = Arc::new(self.vault.root()?);
        let files = batch
            .files
            .into_iter()
            .map(|(name, relative, stamp, len)| Download {
                name,
                content: None,
                len,
                reader: Box::new(Deferred {
                    root: root.clone(),
                    relative,
                    stamp,
                    cancel: self.cancel.clone(),
                    opened: None,
                }),
            })
            .collect();
        crate::archive(files)
    }
    fn revoke(&self) {
        self.cancel.cancel()
    }
}

const ZIP_PATHS: usize = 16 * 1024 * 1024;
const ZIP_ITEMS: usize = 150_000;
#[derive(Default)]
struct Snapshot {
    files: Vec<(String, PathBuf, Stamp, u64)>,
    names: usize,
    count: usize,
}
impl Snapshot {
    fn capture(
        &mut self,
        cancel: &Cancellation,
        node: &Node,
        name: String,
        file: File,
    ) -> Result<()> {
        if cancel.is_cancelled() {
            return Err(Failure::Expired);
        }
        self.count += 1;
        self.names += name.len() + node.relative.as_os_str().len();
        if self.names > ZIP_PATHS || self.count > ZIP_ITEMS {
            return Err(Failure::Conflict("选中的项目过多，请分批下载"));
        }
        if !node.dir {
            self.files.push((
                name,
                node.relative.clone(),
                node.stamp,
                file.metadata()?.len(),
            ));
            return Ok(());
        }
        let dir = Dir::from_file(file)?;
        for entry in dir.read_dir()? {
            let os = entry?.file_name();
            let leaf = os.to_str().ok_or(Failure::Invalid)?;
            let path = format!("{name}/{leaf}");
            key(&path)?;
            let file = dir.read(&os)?;
            let child = Node::capture(node.relative.join(&os), &file)?;
            self.capture(cancel, &child, path, file)?;
        }
        if Stamp::of(&dir.metadata()?) != node.stamp {
            return Err(Failure::Expired);
        }
        Ok(())
    }
}

// ZIP emits one member at a time. Keep versions in memory, not a descriptor per file.
struct Deferred {
    root: Arc<Dir>,
    relative: PathBuf,
    stamp: Stamp,
    cancel: Cancellation,
    opened: Option<Version>,
}
impl Deferred {
    fn reader(&mut self) -> io::Result<&mut Version> {
        if self.opened.is_none() {
            let file = self.root.read_path(&self.relative)?;
            if file.metadata()?.nlink() != 1 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            self.opened = Some(Version {
                file,
                stamp: self.stamp,
                cancel: self.cancel.clone(),
            });
        }
        self.opened
            .as_mut()
            .ok_or_else(|| io::ErrorKind::InvalidData.into())
    }
}
impl Read for Deferred {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.reader()?.read(buf)
    }
}
impl Seek for Deferred {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.reader()?.seek(to)
    }
}

struct Version {
    file: File,
    stamp: Stamp,
    cancel: Cancellation,
}
impl Version {
    fn check(&self) -> io::Result<()> {
        if self.cancel.is_cancelled() || Stamp::of(&self.file.metadata()?) != self.stamp {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }
}
impl Read for Version {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.check()?;
        let n = self.file.read(buf)?;
        self.check()?;
        Ok(n)
    }
}
impl Seek for Version {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.check()?;
        self.file.seek(to)
    }
}
