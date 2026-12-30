//! Read-only game files. Never enumerate a live installation as a web folder:
//! every descendant comes from its published manifest and an explicit policy.
mod contents;
#[cfg(test)]
mod tests;

use crate::{
    upload::{lock, token},
    Archive, Download, Failure, Request, Resource, Result, Service,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use uuid::Uuid;
use wdeck_storage::{
    fs::{Dir, Stamp},
    publication::{Proof, Verified},
    Cancellation, EntryKind, Job, RootIdentity,
};
const PAGE: usize = 80;
const MAX_BATCH: usize = 256;
const TTL: Duration = Duration::from_secs(300);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Installation {
    pub id: Uuid,
    pub name: String,
    pub position: u64,
    pub root: PathBuf,
    pub origin: RootIdentity,
    pub library: PathBuf,
    pub library_origin: RootIdentity,
    pub entry: PathBuf,
    pub kind: EntryKind,
}

pub struct Publication {
    pub job: Job,
    pub excluded: Vec<PathBuf>,
}

pub trait Authority: Send + Sync {
    fn installations(&self) -> Result<Vec<Installation>>;
    fn publication(&self, install: &Installation, cancel: &Cancellation) -> Result<Publication>;
    fn current(&self, install: &Installation) -> Result<()>;
}

#[derive(Clone)]
struct Folder {
    game: Arc<Installation>,
    path: PathBuf,
}

#[derive(Clone)]
struct Object {
    game: Arc<Installation>,
    proof: Proof,
    stamp: Stamp,
}

enum Node {
    Folder(Folder),
    File(Object),
}
struct Ticket {
    created: Instant,
    objects: Vec<Object>,
}

#[derive(Default)]
struct Catalog {
    nodes: HashMap<String, Node>,
    age: VecDeque<(Instant, String)>,
    tickets: HashMap<String, Ticket>,
}
impl Catalog {
    fn expire(&mut self) {
        while self.age.len() >= 4096 || self.age.front().is_some_and(|(t, _)| t.elapsed() > TTL) {
            if let Some((_, key)) = self.age.pop_front() {
                self.nodes.remove(&key);
            }
        }
        self.tickets
            .retain(|_, t| t.created.elapsed() < Duration::from_secs(90));
    }
    fn add(&mut self, node: Node) -> String {
        self.expire();
        let key = token("g");
        self.age.push_back((Instant::now(), key.clone()));
        self.nodes.insert(key.clone(), node);
        key
    }
    fn file(&self, id: &str) -> Result<Object> {
        match self.nodes.get(id) {
            Some(Node::File(item)) => Ok(item.clone()),
            _ => Err(Failure::Expired),
        }
    }
}

pub struct Games {
    authority: Arc<dyn Authority>,
    cancel: Cancellation,
    catalog: Mutex<Catalog>,
    scanning: Mutex<()>,
}
impl Games {
    pub fn new(authority: Arc<dyn Authority>) -> Self {
        Self {
            authority,
            cancel: Cancellation::default(),
            catalog: Mutex::default(),
            scanning: Mutex::default(),
        }
    }
    fn live(&self) -> Result<()> {
        if self.cancel.is_cancelled() {
            return Err(Failure::Expired);
        }
        Ok(())
    }
    fn folder(&self, id: &str) -> Result<Folder> {
        let mut catalog = lock(&self.catalog);
        catalog.expire();
        match catalog.nodes.get(id) {
            Some(Node::Folder(folder)) => Ok(folder.clone()),
            _ => Err(Failure::Expired),
        }
    }
    fn root(&self, start: usize) -> Result<Value> {
        let mut installs = self.authority.installations()?;
        installs.sort_unstable_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
        let end = page_end(start, installs.len())?;
        let mut rows = Vec::new();
        let mut catalog = lock(&self.catalog);
        for game in installs.into_iter().skip(start).take(PAGE) {
            let game = Arc::new(game);
            let id = catalog.add(Node::Folder(Folder {
                game: game.clone(),
                path: PathBuf::new(),
            }));
            rows.push(json!({"id":id,"name":game.name,"kind":"dir","actions":["open"]}));
        }
        Ok(page(
            "games",
            "游戏",
            rows,
            end,
            "仅提供可核实的游戏原件，不含存档和未知内容",
        ))
    }
    fn list(&self, id: &str, cursor: Option<&str>) -> Result<Value> {
        let start = match cursor {
            None => 0,
            Some(text) => text
                .strip_prefix(id)
                .and_then(|s| s.strip_prefix('-'))
                .and_then(|s| s.parse::<usize>().ok())
                .filter(|n| n.is_multiple_of(PAGE))
                .ok_or(Failure::Invalid)?,
        };
        if id == "games" {
            return self.root(start);
        }
        let dir = self.folder(id)?;
        let name = dir
            .path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&dir.game.name);
        let _guard = self.scanning.try_lock().map_err(|_| Failure::Busy)?;
        let contents = match self.contents(&dir.game) {
            Ok(data) => data,
            Err(err) => {
                self.live()?;
                let note = match err {
                    Failure::Busy => "游戏正在使用或整理中，请稍后再试",
                    Failure::Conflict(reason) => reason,
                    _ => "安装位置或发布凭据已变化，请返回游戏列表刷新",
                };
                return Ok(page(id, name, vec![], None, note));
            }
        };
        let mut children = BTreeMap::new();
        for proof in &contents.files {
            let Ok(local) = proof.path().strip_prefix(&dir.path) else {
                continue;
            };
            let Some(child) = local.iter().next() else {
                continue;
            };
            let child = child.to_str().ok_or(Failure::Invalid)?;
            let leaf = local == Path::new(child);
            children.insert(child, if leaf { Some(proof) } else { None });
        }
        let end = page_end(start, children.len())?;
        let mut rows = Vec::new();
        let mut eager = 32 * 1024 * 1024;
        for (leaf, proof) in children.into_iter().skip(start).take(PAGE) {
            self.live()?;
            let row = match proof {
                None => {
                    let node = Folder {
                        game: dir.game.clone(),
                        path: dir.path.join(leaf),
                    };
                    let handle = lock(&self.catalog).add(Node::Folder(node));
                    json!({"id":handle,"name":leaf,"kind":"dir","actions":["open"]})
                }
                Some(proof) => {
                    let stamp = contents.inspect(&dir.game, proof, &mut eager, &self.cancel);
                    match stamp {
                        Ok((stamp, verified)) => {
                            let node = Object {
                                game: dir.game.clone(),
                                proof: proof.clone(),
                                stamp,
                            };
                            let handle = lock(&self.catalog).add(Node::File(node));
                            json!({"id":handle,"name":leaf,"kind":"file","size":proof.bytes(),
                                "actions":["download"],"note":if verified{"已核对原件"}else{"下载前核对原件"}})
                        }
                        Err(_) => json!({"id":token("g"),"name":leaf,"kind":"file",
                                        "actions":[],"note":"文件已变化或无法核实"}),
                    }
                }
            };
            rows.push(row);
        }
        self.live()?;
        self.authority.current(&dir.game)?;
        let note = if rows.is_empty() {
            "没有可核实的游戏原件，仅保留安装记录"
        } else {
            "仅列出可识别的游戏文件，不能作为完整备份"
        };
        Ok(page(id, name, rows, end, note))
    }

    fn zip(&self, ids: Vec<String>) -> Result<Value> {
        if ids.is_empty() || ids.len() > MAX_BATCH {
            return Err(Failure::Invalid);
        }
        let mut catalog = lock(&self.catalog);
        catalog.expire();
        if catalog.tickets.len() >= 8 {
            return Err(Failure::Busy);
        }
        let mut seen = HashSet::new();
        let mut objects = Vec::new();
        for id in ids {
            let file = catalog.file(&id)?;
            if objects
                .first()
                .is_some_and(|obj: &Object| obj.game != file.game)
                || !seen.insert(file.proof.path().to_owned())
            {
                return Err(Failure::Invalid);
            }
            objects.push(file);
        }
        let key = token("g");
        catalog.tickets.insert(
            key.clone(),
            Ticket {
                created: Instant::now(),
                objects,
            },
        );
        Ok(json!({"ticket":key}))
    }

    fn download_file(&self, item: Object, contents: &Contents, zip: bool) -> Result<Download> {
        self.live()?;
        let idx = contents
            .files
            .binary_search_by(|f| f.path().cmp(item.proof.path()))
            .map_err(|_| Failure::Expired)?;
        if contents.files[idx] != item.proof {
            return Err(Failure::Expired);
        }
        let path = item.proof.path();
        let name = if zip {
            path.to_str()
        } else {
            path.file_name().and_then(|n| n.to_str())
        }
        .ok_or(Failure::Invalid)?
        .to_owned();
        let len = item.proof.bytes();
        let mut reader = Reader {
            item,
            authority: self.authority.clone(),
            cancel: self.cancel.clone(),
            verified: None,
        };
        if !zip {
            reader.open()?;
        }
        Ok(Download {
            name,
            len,
            content: None,
            reader: Box::new(reader),
        })
    }
}

fn page_end(start: usize, len: usize) -> Result<Option<usize>> {
    if start > len || (start != 0 && start == len) {
        return Err(Failure::Expired);
    }
    Ok((start + PAGE < len).then_some(start + PAGE))
}
fn page(id: &str, name: &str, items: Vec<Value>, next: Option<usize>, note: &str) -> Value {
    let mut value =
        json!({"id":id,"name":name,"items":items,"area":"games","actions":[],"note":note});
    if let Some(next) = next {
        value["next"] = json!(format!("{id}-{next}"));
    }
    value
}

struct Contents {
    root: Dir,
    files: Vec<Proof>,
}

struct Reader {
    item: Object,
    authority: Arc<dyn Authority>,
    cancel: Cancellation,
    verified: Option<Verified>,
}
impl Reader {
    fn open(&mut self) -> Result<&mut Verified> {
        if self.verified.is_none() {
            let game = &self.item.game;
            self.authority.current(game)?;
            let root = game.open()?;
            let verified = self
                .item
                .proof
                .verify(&root, self.item.stamp, &self.cancel)
                .map_err(|_| Failure::Conflict("内容已变化，无法下载原件"))?;
            game.open()?;
            self.authority.current(game)?;
            self.verified = Some(verified);
        }
        self.verified.as_mut().ok_or(Failure::Expired)
    }
}
impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.open()
            .map_err(|_| io::ErrorKind::InvalidData)?
            .read(buf)
    }
}
impl Seek for Reader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.open()
            .map_err(|_| io::ErrorKind::InvalidData)?
            .seek(to)
    }
}

impl Service for Games {
    fn request(&self, query: Request) -> Result<Value> {
        self.live()?;
        match query {
            Request::List { id, cursor } => self.list(&id, cursor.as_deref()),
            Request::Zip { ids, all: false } => self.zip(ids),
            _ => Err(Failure::Invalid),
        }
    }
    fn upload(&self, _: &str, _: u64, _: &mut dyn Read) -> Result<Value> {
        Err(Failure::Invalid)
    }
    fn download(&self, kind: Resource, id: &str) -> Result<Download> {
        self.live()?;
        if !matches!(kind, Resource::File) {
            return Err(Failure::Invalid);
        }
        let item = {
            let mut catalog = lock(&self.catalog);
            catalog.expire();
            catalog.file(id)?
        };
        let contents = self.contents(&item.game)?;
        self.download_file(item, &contents, false)
    }
    fn archive(&self, ticket: &str) -> Result<Box<dyn Archive>> {
        self.live()?;
        let objects = {
            let mut catalog = lock(&self.catalog);
            catalog.expire();
            catalog
                .tickets
                .remove(ticket)
                .ok_or(Failure::Expired)?
                .objects
        };
        let game = &objects.first().ok_or(Failure::Invalid)?.game;
        let contents = self.contents(game)?;
        let downloads = objects
            .into_iter()
            .map(|item| self.download_file(item, &contents, true))
            .collect::<Result<_>>()?;
        crate::archive(downloads)
    }
    fn revoke(&self) {
        self.cancel.cancel()
    }
}
