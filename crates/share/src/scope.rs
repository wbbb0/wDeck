//! One scope owns one set of services. A selection has no route to management.
use super::*;
use std::io::{self, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

pub trait Admission: Send + Sync {
    fn admit(&self) -> Result<()>;
    fn revoke(&self);
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Zone {
    Inbox,
    Media,
    Games,
    Saves,
}
impl Zone {
    fn route(self) -> (&'static str, &'static str) {
        match self {
            Self::Inbox => ("inbox", "导入区"),
            Self::Media => ("media", "媒体"),
            Self::Games => ("games", "游戏"),
            Self::Saves => ("saves", "存档"),
        }
    }
}

#[derive(Default)]
struct Slots {
    revoked: AtomicBool,
    active: AtomicUsize,
    reads: AtomicUsize,
    packing: AtomicBool,
}

struct Permit {
    slots: Arc<Slots>,
    read: bool,
    pack: bool,
}
impl Drop for Permit {
    fn drop(&mut self) {
        if self.read {
            self.slots.reads.fetch_sub(1, Ordering::AcqRel);
        }
        if self.pack {
            self.slots.packing.store(false, Ordering::Release)
        }
        self.slots.active.fetch_sub(1, Ordering::AcqRel);
    }
}

pub struct Scope {
    services: Vec<(Zone, Arc<dyn Service>)>,
    selection: bool,
    gate: Arc<dyn Admission>,
    slots: Arc<Slots>,
}

impl Scope {
    pub fn management(services: Vec<(Zone, Arc<dyn Service>)>, gate: Arc<dyn Admission>) -> Self {
        Self {
            services,
            selection: false,
            gate,
            slots: Arc::default(),
        }
    }
    pub fn selection(media: Arc<dyn Service>, gate: Arc<dyn Admission>) -> Self {
        Self {
            services: vec![(Zone::Media, media)],
            selection: true,
            gate,
            slots: Arc::default(),
        }
    }
    pub fn active(&self) -> bool {
        self.slots.active.load(Ordering::Acquire) != 0
    }

    fn permit(&self, read: bool, pack: bool) -> Result<Permit> {
        let slots = &self.slots;
        if slots.revoked.load(Ordering::Acquire) {
            return Err(Failure::Expired);
        }
        slots.active.fetch_add(1, Ordering::AcqRel);
        let mut slot = Permit {
            slots: slots.clone(),
            read,
            pack: false,
        };
        if read && slots.reads.fetch_add(1, Ordering::AcqRel) >= 2 {
            return Err(Failure::Busy);
        }
        if pack {
            if slots.packing.swap(true, Ordering::AcqRel) {
                return Err(Failure::Busy);
            }
            slot.pack = true;
        }
        self.gate.admit()?;
        if slots.revoked.load(Ordering::Acquire) {
            return Err(Failure::Expired);
        }
        Ok(slot)
    }
    fn service(&self, id: &str) -> Result<&dyn Service> {
        if self.selection {
            return Ok(&*self.services[0].1);
        }
        self.services
            .iter()
            .find(|(k, _)| id.as_bytes().first() == k.route().0.as_bytes().first())
            .map(|(_, v)| v.as_ref())
            .ok_or(Failure::Expired)
    }
    fn root(&self) -> Value {
        let items = self
            .services
            .iter()
            .map(|(zone, _)| {
                let (id, name) = zone.route();
                serde_json::json!({"name":name,"id":id,"kind":"dir","actions":["open"]})
            })
            .collect::<Vec<_>>();
        serde_json::json!({"name":"文件","id":"root","area":"root","actions":[],"items":items})
    }
}

impl Service for Scope {
    fn request(&self, req: Request) -> Result<Value> {
        use Request::*;
        if self.slots.revoked.load(Ordering::Acquire) {
            return Err(Failure::Expired);
        }
        if self.selection && !matches!(req, List { .. } | Zip { .. }) {
            return Err(Failure::Invalid);
        }
        let route = match &req {
            List { id, cursor } if id == "root" && !self.selection => {
                if cursor.is_some() {
                    return Err(Failure::Expired);
                }
                return Ok(self.root());
            }
            List { id, .. } => id.as_str(),
            Zip { ids, all } => {
                if *all && self.selection && ids.is_empty() {
                    "media"
                } else {
                    ids.first().ok_or(Failure::Invalid)?
                }
            }
            Edit { ids, parent, .. } => parent
                .as_ref()
                .or_else(|| ids.first())
                .ok_or(Failure::Invalid)?,
            Begin { parent, .. } => parent,
            Manifest { group, .. }
            | Seal { group }
            | Slot { group, .. }
            | Status { group }
            | Finish { group }
            | Cancel { group } => group,
        };
        let service = self.service(route)?;
        let _permit = if matches!(req, Status { .. } | Slot { .. } | Cancel { .. }) {
            None
        } else {
            Some(self.permit(false, false)?)
        };
        service.request(req)
    }
    fn upload(&self, ticket: &str, bytes: u64, body: &mut dyn Read) -> Result<Value> {
        if self.selection {
            return Err(Failure::Invalid);
        }
        let _permit = self.permit(false, false)?;
        self.service(ticket)?.upload(ticket, bytes, body)
    }
    fn download(&self, kind: Resource, id: &str) -> Result<Download> {
        let permit = self.permit(true, false)?;
        let mut file = self.service(id)?.download(kind, id)?;
        file.reader = Box::new(Transfer {
            inner: file.reader,
            _guard: permit,
        });
        Ok(file)
    }
    fn archive(&self, ticket: &str) -> Result<Box<dyn Archive>> {
        let permit = self.permit(true, true)?;
        Ok(Box::new(Transfer {
            inner: self.service(ticket)?.archive(ticket)?,
            _guard: permit,
        }))
    }
    fn revoke(&self) {
        if !self.slots.revoked.swap(true, Ordering::AcqRel) {
            self.gate.revoke();
            for (_, s) in &self.services {
                s.revoke()
            }
        }
    }
}

struct Transfer<T> {
    inner: T,
    _guard: Permit,
}
impl Read for Transfer<Box<dyn ReadSeek>> {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        self.inner.read(b)
    }
}
impl Seek for Transfer<Box<dyn ReadSeek>> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}
impl Archive for Transfer<Box<dyn Archive>> {
    fn write(self: Box<Self>, out: &mut dyn Write) -> io::Result<()> {
        self.inner.write(out)
    }
}
