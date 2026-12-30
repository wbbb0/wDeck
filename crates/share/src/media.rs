//! The library owns the catalogue and local identities. Browser handles bind
//! one immutable file revision to one listener, never a display name or path.
mod publish;
mod read;
#[cfg(test)]
mod tests;

use crate::{
    inbox::{Transfer, UploadBudget},
    upload::{lock, token, Begin, Uploads},
    Archive, Download, Edit, Failure, MediaType, Request, Resource, Result, Service,
};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::Read,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use uuid::Uuid;
use wdeck_storage::{
    media::{Entry, Kind, Library, MAX_BATCH},
    Cancellation,
};

const PAGE: usize = 48;
const ZIP_LIFE: Duration = Duration::from_secs(90);

pub trait Authority: Send + Sync {
    fn thumbnail(&self, entry: &Entry, cancel: &Cancellation) -> Result<Vec<u8>>;
    fn validate(&self, file: &File, format: MediaType, cancel: &Cancellation) -> Result<()>;
    fn commit(&self) -> Result<()>;
    fn changed(&self);
    /// Session rechecks the listener and current entries at admission to its
    /// paired recycle operation. Return only a browser-safe result summary.
    fn trash(&self, entries: Vec<Entry>) -> Result<String>;
}

struct Item {
    handle: String,
    entry: Entry,
}

#[derive(Default)]
struct View {
    revision: String,
    items: Vec<Arc<Item>>,
    indices: HashMap<String, usize>,
}

impl View {
    fn refresh(entries: Vec<Entry>, previous: &Self, cancel: &Cancellation) -> Result<Self> {
        let mut previous_by_id: HashMap<_, _> = previous
            .items
            .iter()
            .map(|old| (old.entry.id.as_str(), old))
            .collect();
        let mut items = Vec::with_capacity(entries.len());
        let mut indices = HashMap::with_capacity(entries.len());
        let mut seen = HashSet::with_capacity(entries.len());
        for entry in entries {
            live(cancel)?;
            if !seen.insert(entry.id.clone()) {
                return Err(Failure::Invalid);
            }
            let item = match previous_by_id
                .remove(entry.id.as_str())
                .filter(|old| old.entry.matches(&entry))
            {
                Some(old) => old.clone(),
                None => Arc::new(Item {
                    handle: token("m"),
                    entry,
                }),
            };
            indices.insert(item.handle.clone(), items.len());
            items.push(item);
        }
        let unchanged = previous.items.len() == items.len()
            && items
                .iter()
                .zip(&previous.items)
                .all(|(a, b)| Arc::ptr_eq(a, b));
        let revision = if unchanged {
            previous.revision.clone()
        } else {
            token("m")
        };
        Ok(Self {
            revision,
            items,
            indices,
        })
    }
    fn get(&self, id: &str) -> Result<Arc<Item>> {
        self.indices
            .get(id)
            .map(|i| self.items[*i].clone())
            .ok_or(Failure::Expired)
    }
    fn resolve(&self, ids: &[String]) -> Result<Vec<Arc<Item>>> {
        if ids.is_empty() || ids.len() > self.items.len() {
            return Err(Failure::Invalid);
        }
        let mut unique = HashSet::new();
        ids.iter()
            .map(|id| {
                if !unique.insert(id) {
                    return Err(Failure::Invalid);
                }
                self.get(id)
            })
            .collect()
    }
    fn page(&self, cursor: Option<&str>) -> Result<usize> {
        let Some(cursor) = cursor else { return Ok(0) };
        cursor
            .strip_prefix(&self.revision)
            .and_then(|s| s.strip_prefix('-'))
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|i| *i < self.items.len() && i.is_multiple_of(PAGE))
            .ok_or(Failure::Expired)
    }
}

struct Ticket {
    issued: Instant,
    items: Vec<Arc<Item>>,
}

struct Receipt {
    ids: Vec<String>,
    result: Option<Result<String>>,
}

pub struct Media {
    library: Option<Library>,
    authority: Arc<dyn Authority>,
    cancel: Cancellation,
    uploads: Uploads,
    view: Mutex<Arc<View>>,
    scanning: Mutex<()>,
    publishing: Arc<Mutex<()>>,
    tickets: Mutex<HashMap<String, Ticket>>,
    receipts: Mutex<HashMap<Uuid, Receipt>>,
    thumbs: Mutex<read::Thumbs>,
}

fn live(cancel: &Cancellation) -> Result<()> {
    if cancel.is_cancelled() {
        Err(Failure::Expired)
    } else {
        Ok(())
    }
}

impl Media {
    pub fn new(library: Library, authority: Arc<dyn Authority>, budget: Arc<UploadBudget>) -> Self {
        let mut media = Self::build(Some(library), authority);
        media.uploads.budget = budget;
        media
    }

    pub fn selection(entries: Vec<Entry>, authority: Arc<dyn Authority>) -> Result<Self> {
        if entries.is_empty() {
            return Err(Failure::Invalid);
        }
        let mut media = Self::build(None, authority);
        let view = View::refresh(entries, &View::default(), &media.cancel)?;
        media.view = Mutex::new(Arc::new(view));
        Ok(media)
    }
    fn build(library: Option<Library>, authority: Arc<dyn Authority>) -> Self {
        let cancel = Cancellation::default();
        Self {
            library,
            authority,
            uploads: Uploads::new("m", cancel.clone()),
            cancel,
            view: Mutex::default(),
            scanning: Mutex::default(),
            publishing: Arc::default(),
            tickets: Mutex::default(),
            receipts: Mutex::default(),
            thumbs: Mutex::default(),
        }
    }

    pub fn transfers(&self) -> Vec<Transfer> {
        self.uploads.transfers()
    }
    pub fn sweep(&self) {
        self.uploads.sweep();
        lock(&self.tickets).retain(|_, t| t.issued.elapsed() < ZIP_LIFE);
    }

    fn list(&self, id: &str, cursor: Option<&str>) -> Result<Value> {
        let selection = self.library.is_none();
        if id != if selection { "root" } else { "media" } {
            return Err(Failure::Invalid);
        }
        if let Some(library) = self.library.as_ref().filter(|_| cursor.is_none()) {
            let _guard = self.scanning.try_lock().map_err(|_| Failure::Busy)?;
            let previous = lock(&self.view).clone();
            // A damaged private stage must not hide otherwise readable media.
            let _ = self.recover(library);
            let entries = library.scan(&self.cancel).map_err(|_| Failure::Storage)?;
            let view = View::refresh(entries, &previous, &self.cancel)?;
            *lock(&self.view) = Arc::new(view);
        }
        let view = lock(&self.view).clone();
        let start = view.page(cursor)?;
        let end = (start + PAGE).min(view.items.len());
        let mut items = Vec::new();
        for item in &view.items[start..end] {
            live(&self.cancel)?;
            items.push(item.row(selection));
        }
        let mut page = json!({"id":id,"items":items,"actions":if selection{vec![]}else{vec!["upload"]},
                           "name":if selection{"选中的媒体"}else{"媒体"},
                           "area":if selection{"selection"}else{"media"}});
        if end < view.items.len() {
            page["next"] = json!(format!("{}-{end}", view.revision))
        }
        live(&self.cancel)?;
        Ok(page)
    }

    fn zip(&self, ids: Vec<String>, all: bool) -> Result<Value> {
        let view = lock(&self.view).clone();
        let items = if all {
            if self.library.is_some() || !ids.is_empty() {
                return Err(Failure::Invalid);
            }
            view.items.clone()
        } else {
            view.resolve(&ids)?
        };
        let key = token("m");
        let mut tickets = lock(&self.tickets);
        tickets.retain(|_, t| t.issued.elapsed() < ZIP_LIFE);
        if tickets.len() >= 8 {
            return Err(Failure::Busy);
        }
        tickets.insert(
            key.clone(),
            Ticket {
                issued: Instant::now(),
                items,
            },
        );
        Ok(json!({"ticket":key}))
    }

    fn trash(&self, request: Uuid, ids: Vec<String>) -> Result<Value> {
        if ids.is_empty() || ids.len() > MAX_BATCH {
            return Err(Failure::Invalid);
        }
        {
            let mut receipts = lock(&self.receipts);
            if let Some(receipt) = receipts.get(&request) {
                if receipt.ids != ids {
                    return Err(Failure::Invalid);
                }
                return match &receipt.result {
                    None => Err(Failure::Busy),
                    Some(Ok(message)) => Ok(json!({"message":message})),
                    Some(Err(_)) => Err(Failure::Conflict("上次回收未全部完成，请刷新媒体")),
                };
            }
            if receipts.len() >= 256 {
                return Err(Failure::Conflict("请重新开启文件管理"));
            }
            if ids.iter().any(|id| id.len() != 33) {
                return Err(Failure::Invalid);
            }
            receipts.insert(
                request,
                Receipt {
                    ids: ids.clone(),
                    result: None,
                },
            );
        }
        let result = (|| {
            let items = lock(&self.view).resolve(&ids)?;
            let mut entries = Vec::with_capacity(items.len());
            for item in items {
                live(&self.cancel)?;
                item.entry
                    .verify_selection()
                    .map_err(|_| Failure::Expired)?;
                entries.push(item.entry.clone());
            }
            live(&self.cancel)?;
            let result = self.authority.trash(entries);
            self.authority.changed();
            result
        })();
        let response = match &result {
            Ok(message) => Ok(json!({"message":message})),
            Err(Failure::Busy) => Err(Failure::Busy),
            Err(Failure::Expired) => Err(Failure::Expired),
            Err(_) => Err(Failure::Conflict("回收未全部完成，请刷新媒体")),
        };
        let mut receipts = lock(&self.receipts);
        if matches!(result, Err(Failure::Busy)) {
            receipts.remove(&request);
        } else if let Some(receipt) = receipts.get_mut(&request) {
            receipt.result = Some(result);
        }
        response
    }
}

impl Service for Media {
    fn request(&self, query: Request) -> Result<Value> {
        live(&self.cancel)?;
        match query {
            Request::List { id, cursor } => self.list(&id, cursor.as_deref()),
            Request::Zip { ids, all } => self.zip(ids, all),
            _ if self.library.is_none() => Err(Failure::Invalid),
            Request::Edit {
                request,
                action: Edit::Trash,
                ids,
                parent: None,
                name: None,
            } => self.trash(request, ids),
            Request::Edit { .. } => Err(Failure::Invalid),
            Request::Begin {
                request,
                parent,
                name,
                directory,
                count,
                bytes,
            } => self.begin(Begin {
                request,
                parent,
                name,
                directory,
                count,
                bytes,
            }),
            other => self.uploads.request(other),
        }
    }
    fn upload(&self, ticket: &str, bytes: u64, body: &mut dyn Read) -> Result<Value> {
        if self.library.is_none() {
            return Err(Failure::Invalid);
        }
        self.uploads.upload(ticket, bytes, body)
    }
    fn download(&self, kind: Resource, id: &str) -> Result<Download> {
        live(&self.cancel)?;
        let item = lock(&self.view).get(id)?;
        match kind {
            Resource::File => item.original(&self.cancel, false),
            Resource::Preview => item.original(&self.cancel, true),
            Resource::Thumb => self.thumbnail(item),
            Resource::Zip => Err(Failure::Invalid),
        }
    }
    fn archive(&self, ticket: &str) -> Result<Box<dyn Archive>> {
        live(&self.cancel)?;
        let ticket = lock(&self.tickets)
            .remove(ticket)
            .filter(|t| t.issued.elapsed() < ZIP_LIFE)
            .ok_or(Failure::Expired)?;
        let mut files = Vec::with_capacity(ticket.items.len());
        for item in ticket.items {
            live(&self.cancel)?;
            files.push(item.original(&self.cancel, false)?);
        }
        crate::archive(files)
    }
    fn revoke(&self) {
        self.cancel.cancel()
    }
}
