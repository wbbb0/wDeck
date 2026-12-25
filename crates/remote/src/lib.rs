//! A credential and its connection are scoped to one immutable endpoint.
//! Neither browsing nor a worker receives a mount point or a library path.
mod pipe;
mod reader;
mod smb;
use pipe::Pipe;
pub use reader::reader_main;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use wdeck_protocol::{
    ConnectionInfo, Endpoint, NetworkError, NetworkProtocol, NetworkSummary, RemoteItem, RemotePath,
};
pub type Result<T> = std::result::Result<T, NetworkError>;
const MAX_LIST: usize = 32_768;
const CHUNK: usize = 256 * 1024;
pub fn check_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 255
        || matches!(name, "." | "..")
        || name.contains(['\\', '/', ':'])
        || name.chars().any(char::is_control)
    {
        return Err(NetworkError::Invalid);
    }
    Ok(())
}
pub fn check_parts(parts: &[String]) -> Result<()> {
    if parts.len() > 96 || parts.iter().map(|p| p.len() + 1).sum::<usize>() > 4096 {
        return Err(NetworkError::Limit);
    }
    parts.iter().try_for_each(|p| check_name(p))
}
fn validate(endpoint: &Endpoint, shares: bool) -> Result<()> {
    let NetworkProtocol::Smb { share, domain } = &endpoint.protocol;
    if endpoint.host.is_empty()
        || endpoint.host.len() > 253
        || endpoint.host.starts_with('.')
        || endpoint.port == 0
        || !endpoint
            .host
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        || [&endpoint.user, domain].iter().any(|v| {
            v.len() > 127
                || v.contains(['@', ';', '/', '\\', ':'])
                || v.chars().any(char::is_control)
        })
    {
        return Err(NetworkError::Invalid);
    }
    if !shares {
        check_name(share)?
    }
    check_parts(&endpoint.base)
}
pub fn save(items: &mut Vec<ConnectionInfo>, mut info: ConnectionInfo) -> Result<ConnectionInfo> {
    validate(&info.endpoint, false)?;
    if info.label.trim().is_empty() {
        let NetworkProtocol::Smb { share, .. } = &info.endpoint.protocol;
        info.label = format!("{} · {share}", info.endpoint.host)
    }
    if info.label.len() > 512 || info.label.chars().any(char::is_control) {
        return Err(NetworkError::Invalid);
    }
    if info.key.is_empty() {
        if items.len() >= 128 {
            return Err(NetworkError::Limit);
        }
        info.key = uuid::Uuid::new_v4().to_string();
        info.revision = 1;
        items.push(info.clone());
    } else {
        let old = items
            .iter_mut()
            .find(|i| i.key == info.key && i.revision == info.revision)
            .ok_or(NetworkError::Changed)?;
        if old.endpoint != info.endpoint {
            info.revision += 1
        }
        *old = info.clone();
    }
    Ok(info)
}
#[derive(Default, Clone)]
pub struct Pool(Arc<Mutex<HashMap<String, Arc<Slot>>>>);
struct Slot {
    key: String,
    endpoint: Endpoint,
    revision: u64,
    revoked: AtomicBool,
    // Two lanes prevent an active transfer from blocking explicit directory
    // requests. Both borrow the same login, never another connection's.
    browse: Mutex<State>,
    transfer: Mutex<State>,
    password: Mutex<Option<Secret>>,
}
#[derive(Default)]
struct State {
    pipe: Option<Pipe>,
    last: Option<Instant>,
}
struct Secret(String);
impl Drop for Secret {
    fn drop(&mut self) {
        for b in unsafe { self.0.as_bytes_mut() } {
            unsafe { std::ptr::write_volatile(b, 0) }
        }
    }
}
impl Slot {
    fn new(info: &ConnectionInfo) -> Self {
        Self {
            key: info.key.clone(),
            endpoint: info.endpoint.clone(),
            revision: info.revision,
            revoked: AtomicBool::new(false),
            browse: Mutex::default(),
            transfer: Mutex::default(),
            password: Mutex::default(),
        }
    }
}
impl Pool {
    pub fn summary(&self, info: ConnectionInfo) -> NetworkSummary {
        let pool = self.0.lock().unwrap();
        let slot = pool.get(&info.key);
        let busy = slot.is_some_and(|s| Arc::strong_count(s) > 1);
        let connected = slot.is_some_and(|s| {
            [&s.browse, &s.transfer]
                .iter()
                .any(|lane| lane.try_lock().is_ok_and(|v| v.pipe.is_some()))
        });
        let remembered = slot.is_some_and(|s| s.password.lock().unwrap().is_some());
        NetworkSummary {
            remembered,
            info,
            connected,
            busy,
        }
    }
    pub fn expire(&self) {
        let mut pool = self.0.lock().unwrap();
        pool.retain(|_, slot| {
            let mut used = Arc::strong_count(slot) > 1;
            for lane in [&slot.browse, &slot.transfer] {
                if let Ok(mut state) = lane.try_lock() {
                    if state
                        .last
                        .is_some_and(|t| t.elapsed() >= Duration::from_secs(60))
                    {
                        state.pipe = None;
                    }
                    used |= state.pipe.is_some();
                } else {
                    used = true
                }
            }
            if !used && !slot.endpoint.remember_session {
                slot.password.lock().unwrap().take();
            }
            used || slot.password.lock().unwrap().is_some()
        });
    }
    pub fn disconnect(&self, key: &str) {
        if let Some(slot) = self.0.lock().unwrap().remove(key) {
            slot.revoked.store(true, Ordering::Release)
        }
    }
    pub fn access(&self, info: &ConnectionInfo) -> Client {
        let mut pool = self.0.lock().unwrap();
        let slot = pool
            .entry(info.key.clone())
            .or_insert_with(|| Arc::new(Slot::new(info)));
        if slot.revision != info.revision || slot.endpoint != info.endpoint {
            slot.revoked.store(true, Ordering::Release);
            *slot = Arc::new(Slot::new(info));
        }
        Client(slot.clone())
    }
    pub fn probe(
        endpoint: Endpoint,
        shares: bool,
        password: Option<String>,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Vec<RemoteItem>> {
        validate(&endpoint, shares)?;
        let client = Client(Arc::new(Slot::new(&ConnectionInfo {
            endpoint,
            ..Default::default()
        })));
        client.use_reader(password, cancel, |reader| reader.list(&[], shares))
    }
}
#[derive(Clone)]
pub struct Client(Arc<Slot>);
impl Client {
    pub fn matches(&self, path: &RemotePath) -> bool {
        self.0.key == path.key
            && self.0.revision == path.revision
            && !self.0.revoked.load(Ordering::Acquire)
    }
    pub fn use_reader<T, E: From<NetworkError>>(
        &self,
        password: Option<String>,
        cancel: &dyn Fn() -> bool,
        action: impl FnOnce(&mut Reader) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E> {
        self.use_lane(&self.0.browse, password, cancel, action)
    }
    pub fn transfer<T, E: From<NetworkError>>(
        &self,
        password: Option<String>,
        cancel: &dyn Fn() -> bool,
        action: impl FnOnce(&mut Reader) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E> {
        self.use_lane(&self.0.transfer, password, cancel, action)
    }
    fn use_lane<T, E: From<NetworkError>>(
        &self,
        lane: &Mutex<State>,
        password: Option<String>,
        cancel: &dyn Fn() -> bool,
        action: impl FnOnce(&mut Reader) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E> {
        let slot = &self.0;
        let stopped = || slot.revoked.load(Ordering::Acquire) || cancel();
        let mut state = loop {
            if stopped() {
                return Err(NetworkError::Cancelled.into());
            }
            if let Ok(s) = lane.try_lock() {
                break s;
            }
            std::thread::sleep(Duration::from_millis(25));
        };
        let endpoint = &slot.endpoint;
        let submitted = password.map(Secret);
        if let Some(secret) = &submitted {
            if secret.0.len() > 255 || secret.0.contains('\0') {
                return Err(NetworkError::Invalid.into());
            }
            state.pipe = None;
        }
        let pass = if endpoint.user.is_empty() || state.pipe.is_some() {
            String::new()
        } else if let Some(secret) = &submitted {
            secret.0.clone()
        } else if let Some(secret) = slot.password.lock().unwrap().as_ref() {
            secret.0.clone()
        } else {
            return Err(NetworkError::Password.into());
        };
        let mut reader = Reader {
            pipe: match state.pipe.take() {
                Some(pipe) => pipe,
                None => match Pipe::start(endpoint.clone(), pass, &stopped) {
                    Ok(pipe) => pipe,
                    Err(e) => {
                        return Err(e.into());
                    }
                },
            },
            stopped: &stopped,
            denied: false,
        };
        let result = action(&mut reader);
        if result.is_ok() && !stopped() {
            if submitted.is_some() {
                *slot.password.lock().unwrap() = submitted;
            }
            state.pipe = Some(reader.pipe);
            state.last = Some(Instant::now());
        } else if reader.denied {
            slot.password.lock().unwrap().take();
        }
        result
    }
}
pub struct Reader<'a> {
    pipe: Pipe,
    stopped: &'a dyn Fn() -> bool,
    denied: bool,
}
impl Reader<'_> {
    pub fn list(&mut self, path: &[String], shares: bool) -> Result<Vec<RemoteItem>> {
        check_parts(path)?;
        let r = self.pipe.list(path, shares, self.stopped);
        self.denied |= matches!(r, Err(NetworkError::Denied));
        r
    }
    pub fn stream(
        &mut self,
        path: &[String],
        sink: impl FnMut(&[u8]) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        check_parts(path)?;
        let r = self.pipe.stream(path, self.stopped, sink);
        self.denied |= r
            .as_ref()
            .err()
            .and_then(|e| e.downcast_ref::<NetworkError>())
            == Some(&NetworkError::Denied);
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> ConnectionInfo {
        ConnectionInfo {
            endpoint: Endpoint {
                host: "fixture".into(),
                port: 445,
                protocol: NetworkProtocol::Smb {
                    share: "games".into(),
                    domain: String::new(),
                },
                ..Default::default()
            },
            ..Default::default()
        }
    }
    #[test]
    fn names_are_components_and_addresses_cannot_embed_credentials() {
        for name in ["", "..", ".", "a/b", "a\\b", "a:b", "x\0"] {
            assert!(check_name(name).is_err());
        }
        let mut info = fixture();
        info.endpoint.host = "name:pass@host".into();
        assert_eq!(save(&mut Vec::new(), info), Err(NetworkError::Invalid));
    }
    #[test]
    fn a_handle_cannot_cross_accounts_or_revisions() {
        let mut catalog = Vec::new();
        let a = save(&mut catalog, fixture()).unwrap();
        let b = save(&mut catalog, fixture()).unwrap();
        let pool = Pool::default();
        let handle = pool.access(&a);
        assert!(!handle.matches(&b.root()));
        let mut edit = a.clone();
        edit.endpoint.user = "other".into();
        let next = save(&mut catalog, edit).unwrap();
        assert!(pool.access(&next).matches(&next.root()));
        assert!(!handle.matches(&a.root()));
    }
    #[test]
    fn renaming_keeps_the_revision_retargeting_and_recreation_do_not() {
        let mut catalog = Vec::new();
        let first = save(&mut catalog, fixture()).unwrap();
        let mut edit = first.clone();
        edit.label = "别名".into();
        edit.pinned = true;
        assert_eq!(
            save(&mut catalog, edit.clone()).unwrap().root(),
            first.root()
        );
        edit.endpoint.base.push("other".into());
        let revised = save(&mut catalog, edit).unwrap();
        assert_ne!(revised.root(), first.root());
        assert_eq!(
            save(&mut catalog, first.clone()),
            Err(NetworkError::Changed)
        );
        catalog.clear();
        assert_ne!(save(&mut catalog, fixture()).unwrap().key, first.key);
    }
}
