//! The actor owns the catalog. Only explicit queries acquire a reader.
use super::*;
use std::sync::Arc;
use wdeck_remote::{Client, Pool};
const KEY: &str = "network_connections";
type Ticket = (Role, u64, u64);
type Response = (Ticket, std::result::Result<Vec<RemoteItem>, NetworkError>);
struct Pending {
    cancel: Arc<AtomicBool>,
    started: Instant,
    location: Option<RemotePath>,
}
pub(super) struct State {
    pool: Pool,
    items: Vec<ConnectionInfo>,
    pending: HashMap<Ticket, Pending>,
    snapshots: VecDeque<Snapshot>,
    tx: Sender<Response>,
    pub rx: Receiver<Response>,
    add: Option<(u64, uuid::Uuid, bool)>,
    last: Instant,
    summaries: Vec<NetworkSummary>,
}
impl State {
    pub fn open(
        db: &rusqlite::Connection,
        workflow: &mut wdeck_workflow::Workflow,
    ) -> Result<Self> {
        let items: Vec<ConnectionInfo> = db::preference(db, KEY)?.unwrap_or_default();
        let pool = Pool::default();
        workflow.set_connections(pool.clone(), items.clone());
        let (tx, rx) = bounded(24);
        Ok(Self {
            items,
            pool,
            pending: Default::default(),
            snapshots: Default::default(),
            tx,
            rx,
            add: None,
            last: Instant::now(),
            summaries: vec![],
        })
    }
    pub(super) fn forget_ui(&mut self, role: Role) {
        if matches!(role, Role::Files | Role::Import) {
            self.add = None;
        }
        self.snapshots.retain(|view| view.ticket.0 != role);
        for (_, pending) in self.pending.iter().filter(|(ticket, _)| ticket.0 == role) {
            pending.cancel.store(true, Ordering::Release);
        }
    }
    fn find(&self, path: &RemotePath) -> Result<&ConnectionInfo> {
        wdeck_remote::check_parts(&path.parts)?;
        self.items
            .iter()
            .find(|i| i.key == path.key && i.revision == path.revision)
            .ok_or_else(|| NetworkError::Changed.into())
    }
    fn summary(&self) -> Vec<NetworkSummary> {
        self.items
            .iter()
            .cloned()
            .map(|i| self.pool.summary(i))
            .collect()
    }
    fn revoke(&mut self, key: &str) {
        self.snapshots.retain(|s| s.path.key != key);
        self.pool.disconnect(key);
        for pending in self
            .pending
            .values()
            .filter(|p| p.location.as_ref().is_some_and(|r| r.key == key))
        {
            pending.cancel.store(true, Ordering::Release)
        }
    }
}
impl Core {
    pub(super) fn network_catalog(&mut self, r: Role) {
        self.ui.emit(
            r,
            Event::Network(NetworkEvent::Catalog(self.network.summary())),
        );
    }
    fn broadcast_network(&mut self, changed: bool) {
        self.network.summaries = self.network.summary();
        for role in [Role::Files, Role::Import] {
            if self.ui.epoch(role).is_some() {
                self.network_catalog(role);
                if changed {
                    self.ui.emit(role, Event::LocationsChanged);
                }
            }
        }
    }
    pub(super) fn network_tick(&mut self) {
        if self.network.last.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.network.last = Instant::now();
        self.network.pool.expire();
        if self.network.summary() != self.network.summaries {
            self.broadcast_network(false)
        }
    }
    pub(super) fn network_add_page(&mut self) {
        if let Some((_, _, sent @ false)) = &mut self.network.add {
            *sent = true;
            self.network_catalog(Role::Files);
            self.ui.emit(Role::Files, Event::Network(NetworkEvent::Add));
        }
    }
    fn finish_add(&mut self, key: Option<String>) -> Result<()> {
        if let Some((epoch, draft, _)) = self.network.add.take() {
            if self.workflow.draft_id() == Some(draft) && self.ui.epoch(Role::Import) == Some(epoch)
            {
                self.ui
                    .emit(Role::Import, Event::Network(NetworkEvent::AddFinished(key)));
                self.go(wdeck_workflow::DRAFT_TASK)?;
            }
        }
        Ok(())
    }
    pub(super) fn network_request(
        &mut self,
        r: Role,
        epoch: u64,
        cmd: NetworkCommand,
    ) -> Result<()> {
        use NetworkCommand::*;
        if r == Role::Import && !matches!(cmd, Cancel(_)) {
            ensure!(
                self.owner_task()
                    .is_some_and(|key| self.workflow.picking_network_source(&key)),
                NetworkError::Changed
            );
        }
        let from_import = matches!(cmd, SaveForImport(_));
        match cmd {
            Add if r == Role::Import => {
                let draft = self.workflow.draft_id().ok_or(NetworkError::Changed)?;
                self.network.add = Some((epoch, draft, false));
                self.go("files")?;
            }
            CancelAdd if r == Role::Files => self.finish_add(None)?,
            Save(info) | SaveForImport(info) if r == Role::Files => {
                let mut next = self.network.items.clone();
                let saved = wdeck_remote::save(&mut next, info)?;
                let changed = self
                    .network
                    .items
                    .iter()
                    .any(|i| i.key == saved.key && i.revision != saved.revision);
                if changed && self.workflow.transferring(&saved.key) {
                    return Err(NetworkError::Busy.into());
                }
                self.store_network(next)?;
                if changed {
                    self.network.revoke(&saved.key)
                }
                self.broadcast_network(true);
                self.ui
                    .emit(r, Event::Network(NetworkEvent::Saved(saved.key.clone())));
                if from_import {
                    self.finish_add(Some(saved.key))?;
                }
            }
            Disconnect(ref path) | Remove(ref path) if r == Role::Files => {
                self.network.find(path)?;
                if self.workflow.transferring(&path.key) {
                    return Err(NetworkError::Busy.into());
                }
                let remove = matches!(cmd, Remove(_));
                if remove {
                    let mut items = self.network.items.clone();
                    items.retain(|i| i.key != path.key);
                    self.store_network(items)?;
                }
                if remove {
                    self.network.revoke(&path.key)
                } else {
                    self.network.pool.disconnect(&path.key)
                }
                self.broadcast_network(remove);
            }
            Select { source, snapshot } => {
                self.network.find(&source.location)?;
                let view = self
                    .network
                    .snapshots
                    .iter()
                    .find(|s| s.ticket == (r, epoch, snapshot))
                    .ok_or(NetworkError::Changed)?;
                let summary = view.describe(&source)?;
                let task = self.owner_task();
                let picker = if r == Role::Import {
                    Some(task.as_deref().ok_or(NetworkError::Changed)?)
                } else {
                    None
                };
                let result =
                    self.workflow
                        .network_source(&self.db, picker, source, Some(summary))?;
                self.ui.emit(r, Event::Network(NetworkEvent::Selected));
                self.import_result(result, true)?;
            }
            Cancel(serial) => {
                if let Some(p) = self.network.pending.get(&(r, epoch, serial)) {
                    p.cancel.store(true, Ordering::Release)
                }
            }
            Query {
                serial,
                query,
                password,
            } => {
                let ticket = (r, epoch, serial);
                if self.network.pending.len() >= 12 || self.network.pending.contains_key(&ticket) {
                    self.ui.emit(
                        r,
                        Event::Network(NetworkEvent::Result {
                            serial,
                            result: Err(NetworkError::Busy),
                        }),
                    );
                    return Ok(());
                }
                let (client, location) = match &query {
                    NetworkQuery::List(path) => {
                        let Ok(info) = self.network.find(path) else {
                            self.ui.emit(
                                r,
                                Event::Network(NetworkEvent::Result {
                                    serial,
                                    result: Err(NetworkError::Changed),
                                }),
                            );
                            return Ok(());
                        };
                        (Some(self.network.pool.access(info)), Some(path.clone()))
                    }
                    NetworkQuery::Probe { .. } if r == Role::Files => (None, None),
                    _ => return Err(NetworkError::Invalid.into()),
                };
                let started = Instant::now();
                let cancel = Arc::new(AtomicBool::new(false));
                let stop = cancel.clone();
                let tx = self.network.tx.clone();
                thread::Builder::new()
                    .name("network-browser".into())
                    .spawn(move || {
                        let stopped = || {
                            stop.load(Ordering::Acquire)
                                || started.elapsed() >= Duration::from_secs(6)
                        };
                        let mut result = query_remote(client, query, password, &stopped);
                        if started.elapsed() >= Duration::from_secs(6) {
                            result = Err(NetworkError::Timeout)
                        }
                        let _ = tx.send((ticket, result));
                    })?;
                self.network.pending.insert(
                    ticket,
                    Pending {
                        cancel,
                        started,
                        location,
                    },
                );
            }
            _ => {}
        }
        Ok(())
    }
    fn store_network(&mut self, items: Vec<ConnectionInfo>) -> Result<()> {
        db::set(&self.db, KEY, &items)?;
        self.workflow
            .set_connections(self.network.pool.clone(), items.clone());
        self.network.items = items;
        Ok(())
    }
    pub(super) fn network_result(&mut self, ((role, epoch, serial), mut result): Response) {
        let Some(p) = self.network.pending.remove(&(role, epoch, serial)) else {
            return;
        };
        if self.ui.epoch(role) != Some(epoch) {
            return;
        }
        if p.cancel.load(Ordering::Acquire)
            || p.location
                .as_ref()
                .is_some_and(|path| self.network.find(path).is_err())
        {
            result = Err(NetworkError::Cancelled)
        } else if p.started.elapsed() >= Duration::from_secs(6) {
            result = Err(NetworkError::Timeout)
        }
        if let (Some(path), Ok(entries)) = (p.location, &result) {
            let views = &mut self.network.snapshots;
            views.push_back(Snapshot {
                ticket: (role, epoch, serial),
                path,
                entries: entries.clone(),
            });
            while views.len() > 24 || views.iter().map(|v| v.entries.len()).sum::<usize>() > 65_536
            {
                views.pop_front();
            }
        }
        self.ui.emit(
            role,
            Event::Network(NetworkEvent::Result { serial, result }),
        );
        self.broadcast_network(false);
    }
}
fn query_remote(
    client: Option<Client>,
    query: NetworkQuery,
    password: Option<String>,
    stop: &dyn Fn() -> bool,
) -> std::result::Result<Vec<RemoteItem>, NetworkError> {
    match query {
        NetworkQuery::Probe { endpoint, shares } => Pool::probe(endpoint, shares, password, stop),
        NetworkQuery::List(path) => {
            client
                .ok_or(NetworkError::Changed)?
                .use_reader(password, stop, |reader| reader.list(&path.parts, false))
        }
    }
}

/// Selection must refer to a row that this particular browser was shown,
/// or one of the four non-root ancestors offered for an executable.
struct Snapshot {
    ticket: Ticket,
    path: RemotePath,
    entries: Vec<RemoteItem>,
}
impl Snapshot {
    fn describe(&self, source: &RemoteSource) -> Result<String> {
        let path = &source.location;
        if path.key != self.path.key || path.revision != self.path.revision || path.parts.is_empty()
        {
            return Err(NetworkError::Changed.into());
        }
        if source.directory
            && self.path.parts.starts_with(&path.parts)
            && self.path.parts.len() - path.parts.len() < 4
            && self
                .entries
                .iter()
                .any(|e| !e.directory && e.name.to_ascii_lowercase().ends_with(".exe"))
        {
            return Ok("提交后统计目录".into());
        }
        let (name, parent) = path.parts.split_last().ok_or(NetworkError::Changed)?;
        if parent != self.path.parts {
            return Err(NetworkError::Changed.into());
        }
        let item = self
            .entries
            .iter()
            .find(|i| i.name == *name && i.directory == source.directory)
            .ok_or(NetworkError::Changed)?;
        if item.directory {
            return Ok("提交后统计目录".into());
        }
        let bytes = |total: Option<u64>| {
            total.map_or_else(
                || "大小未知".into(),
                |n| format!("{:.1} MiB", n as f64 / 1048576.),
            )
        };
        if wdeck_storage::source_volume_group(std::path::Path::new(name)).is_none() {
            return Ok(bytes(item.size));
        }
        let names = self
            .entries
            .iter()
            .filter(|i| !i.directory)
            .map(|i| i.name.as_str().into())
            .collect();
        let volumes = match wdeck_storage::volume_names(names, name.as_ref()) {
            Ok(volumes) => volumes,
            Err(_) => return Ok("分卷缺失或编号冲突，请补齐后刷新".into()),
        };
        let sizes = self
            .entries
            .iter()
            .map(|i| (i.name.as_str(), i.size))
            .collect::<HashMap<_, _>>();
        let size = volumes.iter().try_fold(0u64, |sum, (name, _)| {
            sum.checked_add(sizes.get(name.to_str()?).copied().flatten()?)
        });
        Ok(format!("{} 卷 · {}", volumes.len(), bytes(size)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn view(names: &[&str]) -> Snapshot {
        Snapshot {
            ticket: (Role::Files, 1, 1),
            path: RemotePath {
                key: "fixture".into(),
                revision: 2,
                parts: vec!["games".into()],
            },
            entries: names
                .iter()
                .map(|name| RemoteItem {
                    name: (*name).into(),
                    directory: false,
                    size: Some(1048576),
                    modified: None,
                })
                .collect(),
        }
    }
    #[test]
    fn directory_must_be_an_offered_non_root_exe_ancestor() {
        let mut snapshot = view(&["setup.exe"]);
        let mut source = RemoteSource {
            location: snapshot.path.clone(),
            directory: true,
        };
        assert!(snapshot.describe(&source).is_ok());
        source.location.revision = 1;
        assert!(snapshot.describe(&source).is_err());
        source.location.revision = 2;
        source.location.parts.clear();
        assert!(snapshot.describe(&source).is_err());
        source.location.parts.push("games".into());
        snapshot
            .path
            .parts
            .extend(["b", "c", "d", "e"].map(String::from));
        assert!(snapshot.describe(&source).is_err());
        source.location.parts.push("b".into());
        assert!(snapshot.describe(&source).is_ok());
    }
    #[test]
    fn volume_summary_is_scoped_to_the_snapshot() -> Result<()> {
        let snapshot = view(&["game.part1.rar", "game.part2.rar", "other.rar"]);
        let mut source = RemoteSource {
            location: snapshot.path.clone(),
            directory: false,
        };
        source.location.parts.push("game.part2.rar".into());
        assert_eq!(snapshot.describe(&source)?, "2 卷 · 2.0 MiB");
        assert!(view(&["game.part2.rar"])
            .describe(&source)?
            .contains("缺失"));
        assert!(view(&["other.rar"]).describe(&source).is_err());
        Ok(())
    }
}
