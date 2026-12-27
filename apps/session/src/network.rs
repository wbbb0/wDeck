//! The actor owns the catalog. Only explicit queries acquire a reader.
mod creation;
mod discovery;
use super::*;
use std::sync::Arc;
use wdeck_remote::{Client, DirectoryListing, Pool};
const KEY: &str = "network_connections";
const PROTOCOLS_KEY: &str = "network_additional_connections_v1";
type Ticket = (Role, u64, u64);
pub(super) enum Reply {
    Entries(DirectoryListing),
    Probed,
    Hosts(Vec<DiscoveredHost>),
    Created(Box<wdeck_remote::NewConnection>),
}
type Response = (Ticket, std::result::Result<Reply, NetworkError>);
const QUERY_LIMIT: Duration = Duration::from_secs(8);

struct Pending {
    cancel: Arc<AtomicBool>,
    location: Option<RemotePath>,
    discovering: bool,
    creating: Option<creation::Request>,
    revoked: bool,
}
impl Pending {
    // An ordinary cancel can race a completed login. Explicit revocation
    // also invalidates successful replies already in the actor's inbox.
    fn revoke(&mut self) {
        self.revoked = true;
        self.cancel.store(true, Ordering::Release);
    }

    fn discard(&self, result: &std::result::Result<Reply, NetworkError>) -> bool {
        self.revoked || self.cancel.load(Ordering::Acquire) && result.is_err()
    }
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
    browsing: HashSet<Ticket>,
    watch: Option<discovery::Watch>,
}
// Only pre-policy entries infer a default. An explicit opt-out always wins.
fn load_connections(
    db: &rusqlite::Connection,
    saved: impl Fn(&ConnectionInfo) -> bool,
) -> Result<Vec<ConnectionInfo>> {
    let rows: Vec<serde_json::Value> = db::preference(db, KEY)?.unwrap_or_default();
    ensure!(
        rows.len() <= wdeck_remote::MAX_CONNECTIONS,
        NetworkError::Invalid
    );
    let mut upgrade = false;
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        let legacy = row.get("save_password").is_none();
        let mut info: ConnectionInfo = serde_json::from_value(row)?;
        ensure!(info.endpoint.protocol.is_smb(), NetworkError::Invalid);
        if legacy {
            info.save_password = !info.endpoint.user.is_empty() && saved(&info);
            upgrade = true;
        }
        items.push(info);
    }
    let added: Vec<ConnectionInfo> = db::preference(db, PROTOCOLS_KEY)?.unwrap_or_default();
    ensure!(
        added.len() <= wdeck_remote::MAX_CONNECTIONS
            && added.iter().all(|item| !item.endpoint.protocol.is_smb()),
        NetworkError::Invalid
    );
    items.extend(added);
    let mut seen = HashSet::with_capacity(items.len());
    // An older version can add SMB entries without seeing the newer
    // preference. Keep both sets available after re-upgrading. New saves
    // still enforce the total limit before they start a connection.
    ensure!(
        items.iter().all(|item| seen.insert(&item.key)),
        NetworkError::Invalid
    );
    if upgrade {
        let tx = db.unchecked_transaction()?;
        persist_connections(&tx, &items)?;
        tx.commit()?;
    }
    Ok(items)
}

fn persist_connections(db: &rusqlite::Connection, items: &[ConnectionInfo]) -> Result<()> {
    let (smb, others): (Vec<_>, Vec<_>) = items
        .iter()
        .partition(|item| item.endpoint.protocol.is_smb());
    ensure!(
        smb.len() <= wdeck_remote::MAX_CONNECTIONS && others.len() <= wdeck_remote::MAX_CONNECTIONS,
        NetworkError::Limit
    );
    db::set(db, KEY, &smb)?;
    db::set(db, PROTOCOLS_KEY, &others)?;
    Ok(())
}

impl State {
    pub fn open(
        db: &rusqlite::Connection,
        workflow: &mut wdeck_workflow::Workflow,
        vault: PathBuf,
    ) -> Result<Self> {
        let pool = Pool::with_vault(vault);
        let items = load_connections(db, |info| pool.summary(info.clone()).saved)?;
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
            browsing: HashSet::new(),
            watch: None,
        })
    }
    pub(super) fn forget_ui(&mut self, role: Role) {
        if matches!(role, Role::Files | Role::Import) {
            self.add = None;
        }
        self.browsing.retain(|ticket| ticket.0 != role);
        if self.browsing.is_empty() {
            self.watch = None;
        }
        self.snapshots.retain(|view| view.ticket.0 != role);
        for (_, pending) in self
            .pending
            .iter_mut()
            .filter(|(ticket, _)| ticket.0 == role)
        {
            if role == Role::Import {
                pending.revoked = true;
            }
            pending.cancel.store(true, Ordering::Release);
        }
    }
    pub(super) fn cancel_request(&self, role: Role, epoch: u64, serial: u64) {
        if let Some(request) = self.pending.get(&(role, epoch, serial)) {
            request.cancel.store(true, Ordering::Release);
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
            .values_mut()
            .filter(|p| p.location.as_ref().is_some_and(|r| r.key == key))
        {
            pending.revoke()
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
        self.check_discovery_network();
        self.network.pool.expire();
        if self.network.summary() != self.network.summaries {
            self.broadcast_network(false)
        }
    }
    fn check_discovery_network(&mut self) {
        if self
            .network
            .watch
            .as_ref()
            .is_none_or(|watch| !watch.changed(&self.control.snapshot.wifi_name))
        {
            return;
        }
        self.network.watch = None;
        for ticket in self.network.browsing.drain() {
            if let Some(p) = self.network.pending.get(&ticket) {
                p.cancel.store(true, Ordering::Release);
            }
        }
        if self.ui.epoch(Role::Files).is_some() {
            self.ui
                .emit(Role::Files, Event::Network(NetworkEvent::DiscoveryReset));
        }
    }
    pub(super) fn network_add_page(&mut self) {
        if let Some((_, _, sent @ false)) = &mut self.network.add {
            *sent = true;
            self.network_catalog(Role::Files);
            self.ui.emit(Role::Files, Event::Network(NetworkEvent::Add));
        }
    }
    pub(super) fn finish_add(&mut self, key: Option<String>) -> Result<()> {
        if let Some((epoch, draft, _)) = self.network.add.take() {
            let task = wdeck_workflow::task_key(draft);
            if self.workflow.picking_network_source(&task)
                && self.ui.epoch(Role::Import) == Some(epoch)
                && self
                    .last_scene
                    .get(&Role::Import)
                    .is_some_and(|(_, key)| key == &task)
            {
                self.ui
                    .emit(Role::Import, Event::Network(NetworkEvent::AddFinished(key)));
                self.go(&task)?;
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
        match cmd {
            Add if r == Role::Import => {
                let draft = self
                    .owner_task()
                    .and_then(|key| self.workflow.draft_id(&key))
                    .ok_or(NetworkError::Changed)?;
                self.network.add = Some((epoch, draft, false));
                self.go("files")?;
            }
            CancelAdd if r == Role::Files => self.finish_add(None)?,
            Save {
                serial,
                info,
                from_import,
                login,
            } if r == Role::Files => {
                let ticket = (r, epoch, serial);
                if let Some(login) = login {
                    if let Err(error) = self.create_network(ticket, info, login, from_import) {
                        self.saved_network(serial, Err(error), false)?;
                    }
                } else {
                    let result = self.save_network(info).map_err(creation::network_error);
                    self.saved_network(serial, result, from_import)?;
                }
            }
            Forget(path) => {
                let info = self.network.find(&path)?;
                self.workflow.revoke_network_login(&path.key);
                self.network.pool.forget(info)?;
                self.network.revoke(&path.key);
                self.broadcast_network(false);
            }
            Disconnect(ref path) | Remove(ref path) if r == Role::Files => {
                let info = self.network.find(path)?;
                if self.workflow.transferring(&path.key) {
                    return Err(NetworkError::Busy.into());
                }
                let remove = matches!(cmd, Remove(_));
                if remove {
                    self.workflow.revoke_network_login(&path.key);
                    self.network.pool.remove(info)?;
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
                ensure!(
                    self.network
                        .find(&source.location)?
                        .can_import(&source.location),
                    NetworkError::Invalid
                );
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
            EndDiscovery(serial) => {
                self.network.browsing.remove(&(r, epoch, serial));
                if self.network.browsing.is_empty() {
                    self.network.watch = None;
                }
            }
            Cancel(serial) => self.network.cancel_request(r, epoch, serial),
            Query {
                serial,
                query,
                password,
            } => {
                let ticket = (r, epoch, serial);
                let discovering = matches!(query, NetworkQuery::Discover);
                if let Err(err) = self.start_query(ticket, query, password) {
                    self.query_reply(ticket, discovering, Err(err));
                }
            }
            _ => {}
        }
        Ok(())
    }
    fn save_network(&mut self, info: ConnectionInfo) -> Result<String> {
        let mut next = self.network.items.clone();
        let saved = wdeck_remote::save(&mut next, info)?;
        let changed = self
            .network
            .items
            .iter()
            .find(|i| i.key == saved.key && i.revision != saved.revision);
        if let Some(old) = changed {
            if self.workflow.transferring(&saved.key) {
                return Err(NetworkError::Busy.into());
            }
            self.workflow.revoke_network_login(&saved.key);
            self.network.pool.forget(old)?;
            self.network.revoke(&saved.key);
        }
        self.store_network(next)?;
        self.broadcast_network(true);
        Ok(saved.key)
    }
    fn store_network(&mut self, items: Vec<ConnectionInfo>) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        persist_connections(&tx, &items)?;
        tx.commit()?;
        self.update_network_catalog(items);
        Ok(())
    }
    fn update_network_catalog(&mut self, items: Vec<ConnectionInfo>) {
        self.workflow
            .set_connections(self.network.pool.clone(), items.clone());
        self.network.items = items;
    }
    fn start_query(
        &mut self,
        ticket: Ticket,
        query: NetworkQuery,
        password: Option<String>,
    ) -> std::result::Result<(), NetworkError> {
        self.check_discovery_network();
        let network = &mut self.network;
        if network.pending.len() >= 12 || network.pending.contains_key(&ticket) {
            return Err(NetworkError::Busy);
        }
        let discovering = matches!(query, NetworkQuery::Discover);
        let (client, location) = match &query {
            NetworkQuery::List(path) | NetworkQuery::Authenticate { path, .. } => {
                let info = network.find(path).map_err(|_| NetworkError::Changed)?;
                if matches!(query, NetworkQuery::Authenticate { remember: true, .. })
                    && !info.save_password
                {
                    return Err(NetworkError::Changed);
                }
                (Some(network.pool.access(info)), Some(path.clone()))
            }
            NetworkQuery::Probe { configuration, .. } if ticket.0 == Role::Files => {
                if let Some(path) = configuration {
                    if !path.parts.is_empty() || network.find(path).is_err() {
                        return Err(NetworkError::Changed);
                    }
                }
                (None, configuration.clone())
            }
            NetworkQuery::Discover if ticket.0 == Role::Files && password.is_none() => {
                if network.browsing.len() >= 9
                    || network
                        .pending
                        .values()
                        .filter(|p| p.discovering && !p.cancel.load(Ordering::Acquire))
                        .count()
                        >= 2
                {
                    return Err(NetworkError::Busy);
                }
                (None, None)
            }
            _ => return Err(NetworkError::Invalid),
        };
        self.queue_network(ticket, location, discovering, None, move |stop| {
            query_remote(client, query, password, stop)
        })
    }
    fn queue_network(
        &mut self,
        ticket: Ticket,
        location: Option<RemotePath>,
        discovering: bool,
        creating: Option<creation::Request>,
        work: impl FnOnce(&dyn Fn() -> bool) -> wdeck_remote::Result<Reply> + Send + 'static,
    ) -> wdeck_remote::Result<()> {
        let network = &mut self.network;
        if network.pending.len() >= 12 || network.pending.contains_key(&ticket) {
            return Err(NetworkError::Busy);
        }
        let started = Instant::now();
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let tx = network.tx.clone();
        thread::Builder::new()
            .name("network-browser".into())
            .spawn(move || {
                let stopped = || stop.load(Ordering::Acquire) || started.elapsed() >= QUERY_LIMIT;
                let mut result = work(&stopped);
                // A successful login may already have committed its encrypted
                // record. A late consumer cannot turn that commit into a timeout.
                if result.is_err() && started.elapsed() >= QUERY_LIMIT {
                    result = Err(NetworkError::Timeout);
                }
                let _ = tx.send((ticket, result));
            })
            .map_err(|_| NetworkError::Unavailable)?;
        if discovering {
            network.browsing.insert(ticket);
            network.watch.get_or_insert_with(|| {
                discovery::Watch::new(self.control.snapshot.wifi_name.clone())
            });
        }
        network.pending.insert(
            ticket,
            Pending {
                cancel,
                location,
                discovering,
                creating,
                revoked: false,
            },
        );
        Ok(())
    }
    pub(super) fn network_result(&mut self, (ticket, mut result): Response) {
        self.check_discovery_network();
        let Some(p) = self.network.pending.remove(&ticket) else {
            return;
        };
        if self.ui.epoch(ticket.0) != Some(ticket.1) {
            return;
        }
        if let Some(request) = p.creating {
            return self.complete_creation(
                ticket,
                request,
                p.cancel.load(Ordering::Acquire),
                result,
            );
        }
        if p.discard(&result)
            || p.location
                .as_ref()
                .is_some_and(|path| self.network.find(path).is_err())
            || p.discovering && !self.network.browsing.contains(&ticket)
        {
            result = Err(NetworkError::Cancelled)
        }
        if let (Some(path), Ok(Reply::Entries(entries))) = (p.location, &result) {
            let views = &mut self.network.snapshots;
            views.push_back(Snapshot {
                ticket,
                path,
                listing: entries.clone(),
            });
            while views.len() > 24
                || views.iter().map(|v| v.listing.total()).sum::<usize>() > 65_536
            {
                views.pop_front();
            }
        }
        self.query_reply(ticket, p.discovering, result);
        self.broadcast_network(false);
    }
    fn query_reply(
        &mut self,
        (role, _, serial): Ticket,
        discovering: bool,
        result: std::result::Result<Reply, NetworkError>,
    ) {
        let event = if discovering {
            NetworkEvent::Discovered {
                serial,
                result: result.and_then(|v| match v {
                    Reply::Hosts(hosts) => Ok(hosts),
                    _ => Err(NetworkError::Invalid),
                }),
            }
        } else {
            NetworkEvent::Result {
                serial,
                omitted: match &result {
                    Ok(Reply::Entries(list)) => list.omitted.len(),
                    _ => 0,
                },
                result: result.and_then(|v| match v {
                    Reply::Entries(entries) => Ok(entries.items),
                    Reply::Probed => Ok(Vec::new()),
                    _ => Err(NetworkError::Invalid),
                }),
            }
        };
        self.ui.emit(role, Event::Network(event));
    }
}

fn query_remote(
    client: Option<Client>,
    query: NetworkQuery,
    password: Option<String>,
    stop: &dyn Fn() -> bool,
) -> std::result::Result<Reply, NetworkError> {
    let result = match query {
        NetworkQuery::Discover => return discovery::browse(stop).map(Reply::Hosts),
        NetworkQuery::Probe { endpoint, .. } => {
            return Pool::probe(endpoint, password, stop).map(|_| Reply::Probed)
        }
        NetworkQuery::Authenticate { path, remember } => {
            let client = client.ok_or(NetworkError::Changed)?;
            client.authenticate_list(
                password.ok_or(NetworkError::Password)?,
                remember,
                &path.parts,
                stop,
            )
        }
        NetworkQuery::List(path) => {
            client
                .ok_or(NetworkError::Changed)?
                .use_reader(password, stop, |reader| reader.list(&path.parts))
        }
    };
    result.map(Reply::Entries)
}

/// Selection must refer to a row that this particular browser was shown,
/// or one of the four non-root ancestors offered for an executable.
struct Snapshot {
    ticket: Ticket,
    path: RemotePath,
    listing: DirectoryListing,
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
                .listing
                .items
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
            .listing
            .items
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
        let family = match wdeck_workflow::remote_volume_family(&self.listing, name) {
            Ok(items) => items,
            Err(NetworkError::UnsupportedEntry) => {
                return Ok("包含无法读取的分卷，不能完整解包".into())
            }
            Err(error) => return Err(error.into()),
        };
        let names = family.iter().map(|i| i.name.as_str().into()).collect();
        let group = match wdeck_storage::archive_volumes(names, name.as_ref()) {
            Ok(volumes) => volumes,
            Err(_) => return Ok("分卷缺失或编号冲突，请补齐后刷新".into()),
        };
        let sizes = family
            .iter()
            .map(|i| (i.name.as_str(), i.size))
            .collect::<HashMap<_, _>>();
        let volumes = group.data;
        let size = volumes.iter().try_fold(0u64, |sum, (name, _)| {
            sum.checked_add(sizes.get(name.to_str()?).copied().flatten()?)
        });
        let mut summary = format!("{} 卷 · {}", volumes.len(), bytes(size));
        if !group.recovery.is_empty() {
            summary.push_str(&format!(" · {} 个恢复卷", group.recovery.len()));
            if group.missing {
                summary.push_str(" · 将尝试补卷");
            }
        }
        Ok(summary)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn new_protocol_preferences_leave_legacy_smb_rows_decodable() -> Result<()> {
        let db = rusqlite::Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE preferences (name TEXT PRIMARY KEY, value TEXT NOT NULL)")?;
        let smb = ConnectionInfo {
            key: "legacy-smb".into(),
            ..ConnectionInfo::default()
        };
        let extra = ConnectionInfo {
            key: "https-fixture".into(),
            endpoint: Endpoint {
                protocol: NetworkProtocol::WebDav,
                ..Endpoint::default()
            },
            ..ConnectionInfo::default()
        };
        let tx = db.unchecked_transaction()?;
        persist_connections(&tx, &[smb.clone(), extra.clone()])?;
        tx.commit()?;
        let old: Vec<ConnectionInfo> = db::preference(&db, KEY)?.unwrap();
        assert_eq!(old.as_slice(), std::slice::from_ref(&smb));
        assert_eq!(load_connections(&db, |_| false)?, [smb.clone(), extra]);
        let tx = db.unchecked_transaction()?;
        let duplicate = ConnectionInfo {
            key: smb.key,
            endpoint: Endpoint {
                protocol: NetworkProtocol::WebDav,
                ..Endpoint::default()
            },
            ..ConnectionInfo::default()
        };
        db::set(&tx, PROTOCOLS_KEY, &[duplicate])?;
        tx.commit()?;
        assert!(load_connections(&db, |_| false).is_err());
        Ok(())
    }

    #[test]
    fn legacy_growth_beyond_total_limit_preserves_browsing_and_edits() -> Result<()> {
        let db = rusqlite::Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE preferences (name TEXT PRIMARY KEY, value TEXT NOT NULL)")?;
        let smb: Vec<_> = (0..wdeck_remote::MAX_CONNECTIONS)
            .map(|index| ConnectionInfo {
                key: format!("smb-{index}"),
                revision: 1,
                endpoint: Endpoint {
                    host: "fixture".into(),
                    port: 445,
                    ..Endpoint::default()
                },
                ..ConnectionInfo::default()
            })
            .collect();
        let dav = ConnectionInfo {
            key: "dav".into(),
            revision: 1,
            endpoint: Endpoint {
                host: "fixture".into(),
                port: 443,
                protocol: NetworkProtocol::WebDav,
                ..Endpoint::default()
            },
            ..ConnectionInfo::default()
        };
        persist_connections(&db, std::slice::from_ref(&dav))?;
        // Only this key is visible when rolled back to the SMB-only version.
        db::set(&db, KEY, &smb)?;
        let mut items = load_connections(&db, |_| false)?;
        assert_eq!(items.len(), smb.len() + 1);
        let mut new = dav.clone();
        new.key.clear();
        assert!(matches!(
            wdeck_remote::save(&mut items, new),
            Err(NetworkError::Limit)
        ));
        let mut edited = dav;
        edited.label = "New label".into();
        wdeck_remote::save(&mut items, edited.clone())?;
        persist_connections(&db, &items)?;
        assert_eq!(load_connections(&db, |_| false)?.last(), Some(&edited));
        items.remove(0);
        persist_connections(&db, &items)?;
        assert_eq!(
            load_connections(&db, |_| false)?.len(),
            wdeck_remote::MAX_CONNECTIONS
        );
        Ok(())
    }

    #[test]
    fn password_choice_is_inferred_once_and_never_overrides_opt_out() -> Result<()> {
        let db = rusqlite::Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE preferences (name TEXT PRIMARY KEY, value TEXT NOT NULL)")?;
        let mut info = ConnectionInfo::default();
        info.endpoint.user = "fixture".into();
        info.key = "explicit".into();
        let current = serde_json::to_value(&info)?;
        let mut old = current.clone();
        old["key"] = "legacy".into();
        old.as_object_mut().unwrap().remove("save_password");
        let mut no_record = old.clone();
        no_record["key"] = "temporary".into();
        db::set(&db, KEY, &[old, no_record, current])?;
        let items = load_connections(&db, |i| i.key != "temporary")?;
        assert!(items[0].save_password);
        assert!(!items[1].save_password);
        assert!(!items[2].save_password);
        assert_eq!(
            items,
            load_connections(&db, |_| panic!("already upgraded"))?
        );
        Ok(())
    }
    #[test]
    fn forgetting_a_login_discards_even_an_already_queued_success() {
        let mut request = Pending {
            cancel: Arc::new(AtomicBool::new(false)),
            location: Some(view(&[]).path),
            discovering: false,
            creating: None,
            revoked: false,
        };
        let success = Ok(Reply::Entries(DirectoryListing::default()));
        request.cancel.store(true, Ordering::Release);
        assert!(!request.discard(&success));
        assert!(request.discard(&Err(NetworkError::Timeout)));
        request.revoke();
        assert!(request.discard(&success));
    }

    fn view(names: &[&str]) -> Snapshot {
        Snapshot {
            ticket: (Role::Files, 1, 1),
            path: RemotePath {
                key: "fixture".into(),
                revision: 2,
                parts: vec!["games".into()],
            },
            listing: DirectoryListing {
                omitted: vec![],
                versions: vec![],
                items: names
                    .iter()
                    .map(|name| RemoteItem {
                        name: (*name).into(),
                        directory: false,
                        size: Some(1048576),
                        modified: None,
                    })
                    .collect(),
            },
        }
    }
    #[test]
    fn omitted_entries_are_not_sources_or_silently_lost_volumes() {
        let mut snapshot = view(&["game.part1.rar"]);
        snapshot.listing.omitted.push(wdeck_remote::OmittedEntry {
            name: "game.part2.rar".into(),
            reason: wdeck_remote::Omission::UnsupportedType,
        });
        let mut source = RemoteSource {
            location: snapshot.path.clone(),
            directory: false,
        };
        source.location.parts.push("game.part2.rar".into());
        assert!(snapshot.describe(&source).is_err());
        *source.location.parts.last_mut().unwrap() = "game.part1.rar".into();
        assert!(snapshot.describe(&source).unwrap().contains("无法读取"));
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
