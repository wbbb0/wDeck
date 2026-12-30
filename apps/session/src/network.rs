//! The actor owns the catalog. Only explicit queries acquire a reader.
mod calls;
mod creation;
mod discovery;
use super::*;
use calls::Step;
use std::sync::Arc;
use wdeck_remote::{ClearConnection, Client, DirectoryListing, Pool};
const KEY: &str = "network_connections";
const PROTOCOLS_KEY: &str = "network_additional_connections_v1";
type Ticket = (Role, u64, u64);
pub(super) enum Reply {
    Entries(DirectoryListing, wdeck_remote::LoginRevision),
    Probed,
    Hosts(Vec<DiscoveredHost>),
    Prepared(Box<ConnectionInfo>, Sender<wdeck_remote::Result<()>>),
    Published,
    Cleared(Box<ClearConnection>, wdeck_remote::Result<()>),
}
type Response = (Ticket, std::result::Result<Reply, NetworkError>);
const QUERY_LIMIT: Duration = Duration::from_secs(8);

struct Pending {
    browser: u64,
    step: Option<Step>,
    cancel: Arc<AtomicBool>,
    started: Instant,
    location: Option<RemotePath>,
    discovering: bool,
    effect: Effect,
    revoked: bool,
}
enum Effect {
    Query,
    RememberLogin,
    Create(creation::Request),
    Finishing,
    Clear { path: RemotePath, change: Change },
}

impl Effect {
    fn query(query: &NetworkQuery) -> Self {
        if matches!(query, NetworkQuery::Authenticate { remember: true, .. }) {
            Self::RememberLogin
        } else {
            Self::Query
        }
    }

    // A worker may have staged or installed credentials even after the UI
    // cancels. Its ticket remains in the actor until the reply is consumed.
    fn writing(&self) -> bool {
        !matches!(self, Self::Query)
    }
}

enum Change {
    Forget,
    Remove,
    Replace(Box<ConnectionInfo>),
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
    mutation_serial: u64,
    calls: calls::Calls,
    pickers: HashMap<(u64, u64), Step>,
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
            mutation_serial: u64::MAX,
            calls: calls::Calls::default(),
            pickers: HashMap::new(),
            last: Instant::now(),
            summaries: vec![],
            browsing: HashSet::new(),
            watch: None,
        })
    }
    pub(super) fn forget_import(&mut self, task: &str) {
        self.calls.forget_import(task);
        self.pickers.retain(|_, step| step.task != task);
        self.snapshots
            .retain(|view| view.step.as_ref().is_none_or(|s| s.task != task));
        for pending in self.pending.values_mut() {
            if pending.step.as_ref().is_some_and(|step| step.task == task) {
                if matches!(pending.effect, Effect::Clear { .. }) {
                    pending.revoked = true;
                } else {
                    pending.revoke();
                }
            }
        }
    }

    // Searching the same path on another tab must not invalidate this one.
    fn refresh_browser(&mut self, role: Role, epoch: u64, browser: u64) {
        let same = |ticket: Ticket, id: u64| (ticket.0, ticket.1, id) == (role, epoch, browser);
        self.snapshots
            .retain(|view| !same(view.ticket, view.browser));
        for (&ticket, pending) in &mut self.pending {
            if same(ticket, pending.browser)
                && matches!(pending.effect, Effect::Query | Effect::RememberLogin)
            {
                pending.revoke();
            }
        }
    }

    fn close_browser(&mut self, role: Role, epoch: u64, browser: u64) {
        self.refresh_browser(role, epoch, browser);
        if role == Role::Import {
            self.pickers.remove(&(epoch, browser));
            self.calls.forget_browser(epoch, browser);
        }
        for (&ticket, pending) in &mut self.pending {
            if (ticket.0, ticket.1, pending.browser) == (role, epoch, browser) {
                self.browsing.remove(&ticket);
                if matches!(pending.effect, Effect::Clear { .. }) {
                    pending.revoked = true;
                } else {
                    pending.revoke();
                }
            }
        }
        if self.browsing.is_empty() {
            self.watch = None;
        }
    }

    pub(super) fn forget_ui(&mut self, role: Role) {
        if role == Role::Import {
            self.calls.disconnect();
            self.pickers.clear();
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
            if matches!(pending.effect, Effect::Clear { .. }) {
                pending.revoked = true;
                continue;
            }
            pending.revoke();
        }
    }
    fn cancel_request(&self, ticket: Ticket) -> Option<NetworkEvent> {
        let Some(request) = self.pending.get(&ticket) else {
            return Some(NetworkEvent::Result {
                serial: ticket.2,
                omitted: 0,
                result: Err(NetworkError::Cancelled),
            });
        };
        if !matches!(request.effect, Effect::Clear { .. }) {
            request.cancel.store(true, Ordering::Release);
        }
        None
    }
    pub(super) fn picker_for(&self, task: &str) -> Option<(u64, u64, u64)> {
        self.pickers
            .iter()
            .find(|(_, step)| step.task == task)
            .map(|(&(epoch, browser), step)| (epoch, browser, step.revision))
    }

    pub(crate) fn sync_remote(
        &self,
        path: &RemotePath,
    ) -> wdeck_remote::Result<wdeck_remote::SaveRemote> {
        let info = self.available(path)?;
        if !crate::save_settings::destination(info, path) {
            return Err(NetworkError::Changed);
        }
        self.pool.access(info).save_remote(&path.parts)
    }
    pub(super) fn blocks_switch(&self) -> bool {
        !self.pending.is_empty() || !self.pickers.is_empty()
    }

    pub(super) fn writing(&self) -> bool {
        self.pending
            .values()
            .any(|request| request.effect.writing())
    }
    fn find(&self, path: &RemotePath) -> wdeck_remote::Result<&ConnectionInfo> {
        wdeck_remote::check_parts(&path.parts)?;
        self.items
            .iter()
            .find(|i| i.key == path.key && i.revision == path.revision)
            .ok_or(NetworkError::Changed)
    }
    pub(crate) fn connections(&self) -> &[ConnectionInfo] {
        &self.items
    }
    pub(crate) fn available(&self, path: &RemotePath) -> wdeck_remote::Result<&ConnectionInfo> {
        let info = self.find(path)?;
        if self.pending.values().any(|request| {
            matches!(&request.effect, Effect::Clear { path: pending, .. } if pending.key == path.key)
        }) {
            return Err(NetworkError::Busy);
        }
        Ok(info)
    }
    fn mutation_ticket(&mut self, role: Role, epoch: u64) -> Ticket {
        loop {
            let ticket = (role, epoch, self.mutation_serial);
            self.mutation_serial = self.mutation_serial.wrapping_sub(1);
            if !self.pending.contains_key(&ticket) {
                return ticket;
            }
        }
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
        for pending in self
            .pending
            .values_mut()
            .filter(|p| p.location.as_ref().is_some_and(|r| r.key == key))
        {
            pending.revoke();
        }
    }
}
impl Core {
    pub(super) fn cancel_network_request(&self, role: Role, epoch: u64, serial: u64) {
        if self.ui.epoch(role) != Some(epoch) {
            return;
        }
        if let Some(event) = self.network.cancel_request((role, epoch, serial)) {
            // Any reply already sent for this ticket is earlier in the same
            // client's queue and is consumed before this fallback.
            self.ui.emit(role, Event::Network(event));
        }
    }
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
        self.flush_network_tabs();
        self.check_discovery_network();
        self.network.pool.expire();
        self.network.snapshots.retain(Snapshot::current);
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
    pub(super) fn bind_network_picker(&mut self, epoch: u64, browser: u64) {
        let Some(task) = self.owner_task() else {
            return;
        };
        let Some(revision) = self.workflow.network_source_revision(&task) else {
            return;
        };
        if browser == 0 || self.network.pickers.contains_key(&(epoch, browser)) {
            return;
        }
        // A new browser for the same draft is a new picker incarnation.
        self.network.forget_import(&task);
        self.flush_network_tabs();
        self.network
            .pickers
            .insert((epoch, browser), Step { task, revision });
    }

    fn network_step(
        &self,
        role: Role,
        epoch: u64,
        browser: u64,
    ) -> wdeck_remote::Result<Option<Step>> {
        if browser != 0 && role == Role::Files {
            return Ok(None);
        }
        let step = self
            .network
            .pickers
            .get(&(epoch, browser))
            .filter(|step| {
                role == Role::Import
                    && self.owner_task().as_ref() == Some(&step.task)
                    && self.workflow.network_source_revision(&step.task) == Some(step.revision)
            })
            .ok_or(NetworkError::Changed)?;
        Ok(Some(step.clone()))
    }

    // Cleanup and acknowledgements authenticate the client but require no
    // foreground lease. They cannot authorize an operation or change focus.
    pub(super) fn network_cleanup(
        &mut self,
        role: Role,
        epoch: u64,
        command: &NetworkCommand,
    ) -> bool {
        match *command {
            NetworkCommand::Cancel(serial) => self.cancel_network_request(role, epoch, serial),
            NetworkCommand::AckAdd { browser, request } if role == Role::Import => {
                self.network.calls.ack(request, epoch, browser);
            }
            NetworkCommand::Close { browser } => {
                self.network.close_browser(role, epoch, browser);
                self.flush_network_tabs();
            }
            NetworkCommand::Release { browser, snapshot } => {
                let ticket = (role, epoch, snapshot);
                self.network
                    .snapshots
                    .retain(|view| view.ticket != ticket || view.browser != browser);
                if let Some(pending) = self.network.pending.get_mut(&ticket) {
                    if pending.browser == browser
                        && matches!(pending.effect, Effect::Query | Effect::RememberLogin)
                    {
                        pending.revoke();
                    }
                }
            }
            NetworkCommand::EndDiscovery(serial) => {
                self.network.browsing.remove(&(role, epoch, serial));
                if self.network.browsing.is_empty() {
                    self.network.watch = None;
                }
            }
            _ => return false,
        }
        true
    }

    fn select_network(
        &mut self,
        ticket: Ticket,
        browser: u64,
        serial: u64,
        source: RemoteSource,
        scope: u8,
    ) -> Result<Vec<wdeck_workflow::Outcome>> {
        let step = self.network_step(ticket.0, ticket.1, browser)?;
        if ticket.0 == Role::Files {
            ensure!(
                self.files_tasks.network_browser(ticket.1, browser),
                NetworkError::Changed
            );
        }
        let index = self
            .network
            .snapshots
            .iter()
            .position(|view| {
                view.ticket == ticket
                    && view.browser == browser
                    && view.step == step
                    && serial > view.last_selection
                    && view.current()
            })
            .ok_or(NetworkError::Changed)?;
        let (source, summary, hint) = self.network.snapshots[index].selection(source, scope)?;
        ensure!(
            self.network
                .available(&source.location)?
                .can_import(&source.location),
            NetworkError::Invalid
        );
        let picker = step.as_ref().map(|step| step.task.as_str());
        let result = self.workflow.network_source_with_hint(
            &self.db,
            picker,
            source,
            Some(summary),
            hint,
        )?;
        // Files may submit a different row later. Replaying this intent must
        // never create another import from the same listing.
        self.network.snapshots[index].last_selection = serial;
        if let Some(task) = picker {
            self.network.forget_import(task);
            self.flush_network_tabs();
        }
        Ok(result)
    }

    pub(super) fn network_request(
        &mut self,
        r: Role,
        epoch: u64,
        cmd: NetworkCommand,
    ) -> Result<()> {
        use NetworkCommand::*;
        match cmd {
            Add { browser, serial } if r == Role::Import => {
                self.request_add(epoch, browser, serial)?;
            }
            CancelAdd { browser, request } if r == Role::Files => {
                if self.network_provider(request, epoch, browser) {
                    self.finish_network_add(request, Err(NetworkError::Cancelled), true)?;
                }
            }
            Save {
                browser,
                serial,
                info,
                request,
                login,
            } if r == Role::Files => {
                let ticket = (r, epoch, serial);
                let origin = creation::Request {
                    generation: self.focus.epoch,
                    browser,
                    request,
                    epoch,
                };
                if !origin.current(self) || request.is_some() && !info.key.is_empty() {
                    return self.saved_network(serial, Err(NetworkError::Changed), None);
                }
                if !self.admit_task() {
                    return self.saved_network(serial, Err(NetworkError::Busy), None);
                }
                if let Some(login) = login {
                    if let Err(error) = self.create_network(ticket, info, login, origin) {
                        self.saved_network(serial, Err(error), None)?;
                    }
                } else {
                    match self.save_network(ticket, info, browser) {
                        Ok(Some(key)) => self.saved_network(serial, Ok(key), request)?,
                        Ok(None) => {}
                        Err(error) => {
                            self.saved_network(serial, Err(creation::network_error(error)), None)?;
                        }
                    }
                }
            }
            Forget { browser, path } => {
                let step = self.network_step(r, epoch, browser)?;
                ensure!(
                    r == Role::Import || self.files_tasks.network_browser(epoch, browser),
                    NetworkError::Changed
                );
                ensure!(self.admit_task(), NetworkError::Busy);
                let ticket = self.network.mutation_ticket(r, epoch);
                self.start_clear(ticket, &path, Change::Forget)?;
                self.network.bind(ticket, browser, step);
            }
            Disconnect { browser, ref path } | Remove { browser, ref path } if r == Role::Files => {
                ensure!(
                    self.files_tasks.network_browser(epoch, browser),
                    NetworkError::Changed
                );
                if self.workflow.transferring(&path.key) {
                    return Err(NetworkError::Busy.into());
                }
                if matches!(cmd, Remove { .. }) {
                    ensure!(self.admit_task(), NetworkError::Busy);
                    let ticket = self.network.mutation_ticket(r, epoch);
                    self.start_clear(ticket, path, Change::Remove)?;
                    self.network.bind(ticket, browser, None);
                } else {
                    self.network.available(path)?;
                    self.revoke_network_access(&path.key);
                    self.network.pool.disconnect(&path.key);
                    self.broadcast_network(false);
                }
            }
            Select {
                browser,
                serial,
                source,
                snapshot,
                scope,
            } => {
                let result =
                    self.select_network((r, epoch, snapshot), browser, serial, source, scope);
                match result {
                    Ok(outcomes) => {
                        self.ui.emit(
                            r,
                            Event::Network(NetworkEvent::Selected {
                                browser,
                                serial,
                                result: Ok(()),
                            }),
                        );
                        self.import_result(outcomes, true)?;
                    }
                    Err(error) => self.ui.emit(
                        r,
                        Event::Network(NetworkEvent::Selected {
                            browser,
                            serial,
                            result: Err(creation::network_error(error)),
                        }),
                    ),
                }
            }
            Query {
                browser,
                serial,
                query,
                password,
            } => {
                let ticket = (r, epoch, serial);
                let discovering = matches!(query, NetworkQuery::Discover);
                let result = self.network_step(r, epoch, browser).and_then(|step| {
                    if r == Role::Files && !self.files_tasks.network_browser(epoch, browser) {
                        let id = self
                            .network
                            .calls
                            .provider(epoch, browser)
                            .ok_or(NetworkError::Changed)?;
                        if !self.network_provider(id, epoch, browser)
                            || !matches!(
                                query,
                                NetworkQuery::Discover
                                    | NetworkQuery::Probe {
                                        configuration: None,
                                        ..
                                    }
                            )
                        {
                            return Err(NetworkError::Changed);
                        }
                    }
                    self.network.refresh_browser(r, epoch, browser);
                    self.start_query(ticket, query, password)?;
                    self.network.bind(ticket, browser, step);
                    Ok(())
                });
                if let Err(err) = result {
                    self.query_reply(ticket, discovering, Err(err));
                }
            }
            _ => {}
        }
        Ok(())
    }
    fn save_network(
        &mut self,
        ticket: Ticket,
        info: ConnectionInfo,
        browser: u64,
    ) -> Result<Option<String>> {
        if !info.key.is_empty() {
            self.network.available(&info.root())?;
        }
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
            self.start_clear(ticket, &old.root(), Change::Replace(Box::new(saved)))?;
            self.network.bind(ticket, browser, None);
            return Ok(None);
        }
        self.store_network(next)?;
        self.broadcast_network(true);
        Ok(Some(saved.key))
    }
    fn revoke_network_access(&mut self, key: &str) {
        self.network.revoke(key);
        self.workflow.revoke_network_login(key);
    }
    fn start_clear(
        &mut self,
        ticket: Ticket,
        path: &RemotePath,
        change: Change,
    ) -> wdeck_remote::Result<()> {
        self.network.check_queue(ticket)?;
        let mut clear = Box::new(
            self.network
                .pool
                .begin_clear(self.network.available(path)?)?,
        );
        self.revoke_network_access(&path.key);
        self.network.queue(
            ticket,
            None,
            false,
            Effect::Clear {
                path: path.clone(),
                change,
            },
            move |stop| {
                let result = clear.clear_saved(stop).map_err(|error| match error {
                    NetworkError::Cancelled => NetworkError::Timeout,
                    error => error,
                });
                Ok(Reply::Cleared(clear, result))
            },
        )?;
        self.broadcast_network(false);
        Ok(())
    }
    fn complete_clear(
        &mut self,
        ticket: Ticket,
        path: RemotePath,
        change: Change,
        recipient: Option<u64>,
        result: wdeck_remote::Result<Reply>,
    ) {
        let outcome = result.and_then(|reply| {
            let Reply::Cleared(clear, result) = reply else {
                return Err(NetworkError::Invalid);
            };
            result?;
            let index = self
                .network
                .items
                .iter()
                .position(|i| i.key == path.key && i.revision == path.revision)
                .ok_or(NetworkError::Changed)?;
            let changed = !matches!(change, Change::Forget);
            if changed {
                let mut items = self.network.items.clone();
                match &change {
                    Change::Forget => unreachable!(),
                    Change::Remove => {
                        items.remove(index);
                    }
                    Change::Replace(info) => items[index].clone_from(info),
                }
                self.store_network(items).map_err(creation::network_error)?;
            }
            clear.finish(matches!(change, Change::Remove));
            Ok(changed)
        });
        if let Some(browser) = recipient.filter(|_| self.ui.epoch(ticket.0) == Some(ticket.1)) {
            match (change, outcome) {
                (Change::Replace(_), result) => {
                    // Announcing a new revision invalidates the old editor.
                    // An existing connection is never an add delegation.
                    let _ = self.saved_network(ticket.2, result.map(|_| path.key), None);
                }
                (_, Err(error)) => {
                    self.ui.emit(
                        ticket.0,
                        Event::Network(NetworkEvent::Error { browser, error }),
                    );
                }
                _ => {}
            }
        }
        self.broadcast_network(outcome == Ok(true));
    }
    fn store_network(&mut self, items: Vec<ConnectionInfo>) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        persist_connections(&tx, &items)?;
        tx.commit()?;
        self.update_network_catalog(items);
        self.save_connections_changed();
        Ok(())
    }
    fn update_network_catalog(&mut self, items: Vec<ConnectionInfo>) {
        self.workflow
            .set_connections(self.network.pool.clone(), items.clone());
        self.network.items = items;
    }
    pub(crate) fn browse_save_directory(
        &mut self,
        path: RemotePath,
        password: Option<String>,
    ) -> wdeck_remote::Result<u64> {
        if !save_settings::supported(self.network.available(&path)?) {
            return Err(NetworkError::Invalid);
        }
        let epoch = self
            .ui
            .epoch(pages::SETTINGS)
            .ok_or(NetworkError::Cancelled)?;
        let ticket = self.network.mutation_ticket(pages::SETTINGS, epoch);
        let query = if password.is_some() {
            NetworkQuery::Authenticate {
                path,
                remember: false,
            }
        } else {
            NetworkQuery::List(path)
        };
        self.start_query(ticket, query, password)?;
        Ok(ticket.2)
    }
    fn start_query(
        &mut self,
        ticket: Ticket,
        query: NetworkQuery,
        password: Option<String>,
    ) -> std::result::Result<(), NetworkError> {
        self.check_discovery_network();
        let network = &mut self.network;
        network.check_queue(ticket)?;
        let discovering = matches!(query, NetworkQuery::Discover);
        let effect = Effect::query(&query);
        let (client, location) = match &query {
            NetworkQuery::List(path) | NetworkQuery::Authenticate { path, .. } => {
                let info = network.available(path)?;
                if effect.writing() && !info.save_password {
                    return Err(NetworkError::Changed);
                }
                (Some(network.pool.access(info)), Some(path.clone()))
            }
            NetworkQuery::Probe { configuration, .. } if ticket.0 == Role::Files => {
                if let Some(path) = configuration {
                    if !path.parts.is_empty() {
                        return Err(NetworkError::Changed);
                    }
                    network.available(path)?;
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
        if effect.writing() && !self.admit_task() {
            return Err(NetworkError::Busy);
        }
        self.network
            .queue(ticket, location, discovering, effect, move |stop| {
                query_remote(client, query, password, stop)
            })?;
        if discovering {
            self.network.browsing.insert(ticket);
            self.network.watch.get_or_insert_with(|| {
                discovery::Watch::new(self.control.snapshot.wifi_name.clone())
            });
        }
        Ok(())
    }
}

impl State {
    fn bind(&mut self, ticket: Ticket, browser: u64, step: Option<Step>) {
        let pending = self
            .pending
            .get_mut(&ticket)
            .expect("queued network request");
        pending.browser = browser;
        pending.step = step;
    }

    fn check_queue(&self, ticket: Ticket) -> wdeck_remote::Result<()> {
        if self.pending.len() >= 12 || self.pending.contains_key(&ticket) {
            return Err(NetworkError::Busy);
        }
        Ok(())
    }
    fn queue(
        &mut self,
        ticket: Ticket,
        location: Option<RemotePath>,
        discovering: bool,
        effect: Effect,
        work: impl FnOnce(&dyn Fn() -> bool) -> wdeck_remote::Result<Reply> + Send + 'static,
    ) -> wdeck_remote::Result<()> {
        self.check_queue(ticket)?;
        let started = Instant::now();
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let tx = self.tx.clone();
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
        self.pending.insert(
            ticket,
            Pending {
                browser: 0,
                step: None,
                cancel,
                started,
                location,
                discovering,
                effect,
                revoked: false,
            },
        );
        Ok(())
    }
}

impl Core {
    pub(super) fn network_result(&mut self, (ticket, mut result): Response) {
        self.check_discovery_network();
        let Some(p) = self.network.pending.remove(&ticket) else {
            return;
        };
        if let Effect::Clear { path, change } = p.effect {
            self.complete_clear(
                ticket,
                path,
                change,
                (!p.revoked).then_some(p.browser),
                result,
            );
            return;
        }
        if let Effect::Create(request) = p.effect {
            return self.complete_creation(ticket, request, p, result);
        }
        if matches!(p.effect, Effect::Finishing) {
            return self.creation_error(ticket, &p, result);
        }
        if self.ui.epoch(ticket.0) != Some(ticket.1) {
            return;
        }
        if p.discard(&result)
            || p.step.as_ref().is_some_and(|step| {
                self.workflow.network_source_revision(&step.task) != Some(step.revision)
                    || self.network.pickers.get(&(ticket.1, p.browser)) != Some(step)
            })
            || matches!(&result, Ok(Reply::Entries(_, login)) if !login.current())
            || p.location
                .as_ref()
                .is_some_and(|path| self.network.find(path).is_err())
            || p.discovering && !self.network.browsing.contains(&ticket)
        {
            result = Err(NetworkError::Cancelled)
        }
        if ticket.0 == pages::SETTINGS {
            let listing = result.and_then(|reply| match reply {
                Reply::Entries(entries, login) => Ok((entries, login)),
                _ => Err(NetworkError::Invalid),
            });
            self.save_directory_result(ticket.2, listing);
            self.broadcast_network(false);
            return;
        }
        if let (Some(path), Ok(Reply::Entries(entries, login))) = (p.location, &result) {
            let views = &mut self.network.snapshots;
            views.retain(Snapshot::current);
            views.push_back(Snapshot {
                ticket,
                browser: p.browser,
                step: p.step,
                login: login.clone(),
                listed: Instant::now(),
                last_selection: 0,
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
                    Ok(Reply::Entries(list, _)) => list.omitted.len(),
                    _ => 0,
                },
                result: result.and_then(|v| match v {
                    Reply::Entries(entries, _) => Ok(entries.items),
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
            client.authenticate_listing(
                password.ok_or(NetworkError::Password)?,
                remember,
                &path.parts,
                stop,
            )
        }
        NetworkQuery::List(path) => {
            client
                .ok_or(NetworkError::Changed)?
                .use_reader(password, stop, |reader| {
                    Ok((reader.list(&path.parts)?, reader.login_revision()))
                })
        }
    };
    result.map(|(entries, login)| Reply::Entries(entries, login))
}

/// Selection must refer to a row that this particular browser was shown,
/// or one of the four non-root ancestors offered for an executable.
struct Snapshot {
    ticket: Ticket,
    browser: u64,
    step: Option<Step>,
    login: wdeck_remote::LoginRevision,
    listed: Instant,
    last_selection: u64,
    path: RemotePath,
    listing: DirectoryListing,
}
impl Snapshot {
    fn current(&self) -> bool {
        self.listed.elapsed() < wdeck_remote::BROWSE_IDLE && self.login.current()
    }

    fn selection(
        &self,
        mut source: RemoteSource,
        depth: u8,
    ) -> Result<(RemoteSource, String, Option<std::path::PathBuf>)> {
        let summary = self.describe(&source)?;
        if depth == 0 {
            return Ok((source, summary, None));
        }
        let parts = &mut source.location.parts;
        ensure!(
            !source.directory
                && depth <= PickedPath::MAX_SCOPE
                && usize::from(depth) < parts.len()
                && parts
                    .last()
                    .is_some_and(|name| name.to_ascii_lowercase().ends_with(".exe")),
            NetworkError::Invalid
        );
        let components = parts.split_off(parts.len() - usize::from(depth));
        ensure!(
            components.iter().all(|name| !name.is_empty()
                && !matches!(name.as_str(), "." | "..")
                && !name.contains(['/', '\\'])),
            NetworkError::Invalid
        );
        source.directory = true;
        Ok((
            source,
            "提交后统计目录".into(),
            Some(components.iter().collect()),
        ))
    }

    fn describe(&self, source: &RemoteSource) -> Result<String> {
        let path = &source.location;
        if path.key != self.path.key || path.revision != self.path.revision || path.parts.is_empty()
        {
            return Err(NetworkError::Changed.into());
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

    fn fixture_login() -> wdeck_remote::LoginRevision {
        Pool::default()
            .access(&ConnectionInfo::default())
            .login_revision()
    }

    fn empty_entries() -> Reply {
        Reply::Entries(DirectoryListing::default(), fixture_login())
    }

    fn fixture_state() -> Result<(State, tempfile::TempDir)> {
        let db = rusqlite::Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE preferences (name TEXT PRIMARY KEY, value TEXT NOT NULL)")?;
        let temporary = tempfile::tempdir()?;
        let mut workflow = wdeck_workflow::Workflow::open(
            &db,
            temporary.path().join("games"),
            temporary.path().join("art"),
        )?;
        let state = State::open(&db, &mut workflow, temporary.path().join("vault"))?;
        Ok((state, temporary))
    }

    #[test]
    fn cancel_acknowledges_missing_tickets_and_preserves_authoritative_replies() -> Result<()> {
        let (mut state, _temporary) = fixture_state()?;
        let ticket = (Role::Files, 1, 2);
        let acknowledged = |event| {
            matches!(
                event,
                Some(NetworkEvent::Result {
                    serial: 2,
                    omitted: 0,
                    result: Err(NetworkError::Cancelled),
                })
            )
        };
        // The original request may have been rejected by the input gate.
        assert!(acknowledged(state.cancel_request(ticket)));

        state.queue(ticket, None, false, Effect::Query, |_| Ok(empty_entries()))?;
        let (reported, result) = state.rx.recv_timeout(Duration::from_secs(1))?;
        assert_eq!(reported, ticket);
        assert!(!state.pending.remove(&reported).unwrap().discard(&result));
        assert!(result.is_ok());
        // If a result already left the actor, a fallback follows it.
        assert!(acknowledged(state.cancel_request(ticket)));

        for committed in [false, true] {
            let (release, wait) = bounded::<()>(1);
            state.queue(ticket, None, false, Effect::Query, move |stop| {
                wait.recv_timeout(Duration::from_secs(3)).unwrap();
                if !committed && stop() {
                    Err(NetworkError::Cancelled)
                } else {
                    Ok(empty_entries())
                }
            })?;
            // The role and serial alone do not identify an in-flight request.
            assert!(acknowledged(state.cancel_request((
                ticket.0,
                ticket.1 + 1,
                ticket.2
            ))));
            assert!(!state.pending[&ticket].cancel.load(Ordering::Acquire));
            assert!(state.cancel_request(ticket).is_none());
            assert!(state.pending[&ticket].cancel.load(Ordering::Acquire));
            release.send(())?;
            let (reported, result) = state.rx.recv_timeout(Duration::from_secs(1))?;
            assert_eq!(reported, ticket);
            let pending = state.pending.remove(&reported).unwrap();
            // A worker that has already committed still reports success.
            assert_eq!(result.is_ok(), committed);
            assert_eq!(pending.discard(&result), !committed);
        }
        Ok(())
    }

    #[test]
    fn cancelling_a_persistent_login_does_not_release_its_write_guard() -> Result<()> {
        let (mut state, _temp) = fixture_state()?;
        let path = view(&[]).path;
        assert!(!Effect::query(&NetworkQuery::List(path.clone())).writing());
        assert!(!Effect::query(&NetworkQuery::Discover).writing());
        for remember in [false, true] {
            let ticket = (Role::Files, 1, 7);
            let effect = Effect::query(&NetworkQuery::Authenticate {
                path: path.clone(),
                remember,
            });
            let (release, wait) = bounded(1);
            state.queue(ticket, Some(path.clone()), false, effect, move |_| {
                wait.recv_timeout(Duration::from_secs(3)).unwrap();
                Ok(empty_entries())
            })?;
            assert_eq!(state.writing(), remember);
            assert!(state.cancel_request(ticket).is_none());
            assert_eq!(state.writing(), remember);
            release.send(())?;
            let (reported, result) = state.rx.recv_timeout(Duration::from_secs(2))?;
            assert_eq!(state.writing(), remember);
            assert!(!state.pending.remove(&reported).unwrap().discard(&result));
            assert!(!state.writing());
        }
        Ok(())
    }

    #[test]
    fn requery_and_close_revoke_only_the_matching_browser_and_its_queued_result() -> Result<()> {
        let (mut state, _temp) = fixture_state()?;
        for (browser, task) in [(11, "import:a"), (12, "import:b")] {
            let ticket = (Role::Import, 4, browser + 100);
            let mut snapshot = view(&["same.exe"]);
            snapshot.ticket = ticket;
            snapshot.browser = browser;
            snapshot.step = Some(Step {
                task: task.into(),
                revision: 1,
            });
            state.queue(ticket, None, false, Effect::Query, |_| Ok(Reply::Probed))?;
            let pending = state.pending.get_mut(&ticket).unwrap();
            pending.browser = browser;
            pending.step = snapshot.step.clone();
            state.snapshots.push_back(snapshot);
        }
        state.refresh_browser(Role::Import, 4, 11);
        assert_eq!(state.snapshots.len(), 1);
        assert_eq!(state.snapshots[0].browser, 12);
        for _ in 0..2 {
            let (ticket, reply) = state.rx.recv_timeout(Duration::from_secs(2))?;
            assert_eq!(state.pending[&ticket].discard(&reply), ticket.2 == 111);
        }
        state.forget_import("import:a");
        assert_eq!(state.snapshots.len(), 1);
        state.forget_import("import:b");
        assert!(state.snapshots.is_empty());
        assert!(state.pending[&(Role::Import, 4, 112)].revoked);
        Ok(())
    }

    #[test]
    fn retiring_either_browser_invalidates_even_queued_success() -> Result<()> {
        let (mut state, _temp) = fixture_state()?;
        for role in [Role::Files, Role::Import] {
            let ticket = (role, 3, 17);
            state.queue(ticket, None, false, Effect::Query, |_| Ok(empty_entries()))?;
            let (_, reply) = state.rx.recv_timeout(Duration::from_secs(2))?;
            assert!(reply.is_ok());
            state.forget_ui(role);
            assert!(
                state.pending.remove(&ticket).unwrap().discard(&reply),
                "{role:?}"
            );
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires isolated Xvfb and a disposable session"]
    fn storage_actor_prepared_creation_must_still_have_an_active_editor_at_commit() -> Result<()> {
        ensure!(crate::enabled("WD_ISOLATED"));
        let temp = tempfile::tempdir()?;
        let (signals, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(
            crate::pages::fixture_paths(temp.path())?,
            false,
            signals,
            updates,
        )?;
        std::os::unix::fs::symlink("/bin/cat", temp.path().join(Role::Files.program()))?;
        core.ui.start(
            temp.path(),
            Role::Files,
            &Theme::default(),
            &Status::default(),
        )?;
        let epoch = core.ui.epoch(Role::Files).unwrap();
        core.focus.current = Some(crate::focus::Scene {
            base: crate::focus::Target::ui(Role::Files, 1, "files".into()),
            layer: None,
        });
        core.focus.confirmed = true;
        for serial in 1..=4 {
            let ticket = (Role::Files, epoch, serial);
            core.file_action(epoch, FileActionCommand::Browser(Some(71)))?;
            let request = creation::Request {
                epoch,
                generation: core.focus.epoch,
                browser: 71,
                request: None,
            };
            let info = wdeck_remote::save(
                &mut Vec::new(),
                ConnectionInfo {
                    endpoint: Endpoint {
                        host: "fixture.invalid".into(),
                        port: 445,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )?;
            let key = info.key.clone();
            let tx = core.network.tx.clone();
            let (chosen, decision) = bounded(1);
            let (released, wait) = bounded(1);
            core.network
                .queue(ticket, None, false, Effect::Create(request), move |_| {
                    let (vote, approved) = bounded(1);
                    tx.send((ticket, Ok(Reply::Prepared(Box::new(info), vote))))
                        .unwrap();
                    let outcome = approved.recv_timeout(Duration::from_secs(2)).unwrap();
                    chosen.send(outcome).unwrap();
                    wait.recv_timeout(Duration::from_secs(2)).unwrap();
                    outcome.map(|_| Reply::Published)
                })?;
            core.network.bind(ticket, 71, None);
            let prepared = core.network.rx.recv_timeout(Duration::from_secs(2))?;
            match serial {
                1 => core.cancel_network_request(Role::Files, epoch, serial),
                2 => core.file_action(epoch, FileActionCommand::Browser(Some(72)))?,
                3 => core.focus.epoch += 1,
                _ => {}
            }
            core.network_result(prepared);
            let committed = serial == 4;
            assert_eq!(
                decision.recv_timeout(Duration::from_secs(2))?.is_ok(),
                committed
            );
            assert_eq!(core.network.items.iter().any(|i| i.key == key), committed);
            assert!(core.network.writing());
            // A second cancel cannot undo acceptance or end cleanup early.
            core.cancel_network_request(Role::Files, epoch, serial);
            assert!(core.network.writing());
            released.send(())?;
            let final_reply = core.network.rx.recv_timeout(Duration::from_secs(2))?;
            core.network_result(final_reply);
            assert!(!core.network.writing());
            assert_eq!(load_connections(&core.db, |_| false)?, core.network.items);
        }
        assert_eq!(core.network.items.len(), 1);
        Ok(())
    }

    #[test]
    #[ignore = "requires isolated Xvfb and a disposable session"]
    fn storage_actor_remote_selection_is_bound_to_tab_step_and_exact_login() -> Result<()> {
        ensure!(crate::enabled("WD_ISOLATED"));
        let temp = tempfile::tempdir()?;
        let (signals, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(
            crate::pages::fixture_paths(temp.path())?,
            false,
            signals,
            updates,
        )?;
        let info = wdeck_remote::save(
            &mut Vec::new(),
            ConnectionInfo {
                endpoint: Endpoint {
                    host: "fixture.invalid".into(),
                    port: 445,
                    ..Default::default()
                },
                ..Default::default()
            },
        )?;
        core.store_network(vec![info.clone()])?;
        let mut source = RemoteSource {
            location: info.root(),
            directory: false,
        };
        source
            .location
            .parts
            .extend(["games".into(), "setup.exe".into()]);
        let snapshot = |core: &Core, ticket, browser, step| {
            let mut snapshot = view(&["setup.exe"]);
            snapshot.path = info.root();
            snapshot.path.parts.push("games".into());
            snapshot.ticket = ticket;
            snapshot.browser = browser;
            snapshot.step = step;
            snapshot.login = core.network.pool.access(&info).login_revision();
            snapshot
        };
        let files = (Role::Files, 7, 44);
        core.file_action(7, FileActionCommand::Browser(Some(11)))?;
        let mut expired = snapshot(&core, files, 11, None);
        expired.listed -= wdeck_remote::BROWSE_IDLE;
        core.network.snapshots.push_back(expired);
        assert!(core
            .select_network(files, 11, 100, source.clone(), 0)
            .is_err());
        core.network.snapshots.clear();
        let revoked = snapshot(&core, files, 11, None);
        core.network.pool.disconnect(&info.key);
        core.network.snapshots.push_back(revoked);
        assert!(core
            .select_network(files, 11, 100, source.clone(), 0)
            .is_err());
        core.network.snapshots.clear();
        let latest = snapshot(&core, files, 11, None);
        core.network.snapshots.push_back(latest);
        assert!(core
            .select_network(files, 12, 100, source.clone(), 0)
            .is_err());
        let created = core.select_network(files, 11, 100, source.clone(), 0)?;
        assert!(core
            .select_network(files, 11, 100, source.clone(), 0)
            .is_err());
        let [wdeck_workflow::Outcome::Show(first)] = created.as_slice() else {
            anyhow::bail!("missing new import");
        };
        let added = core.workflow.add(&core.db)?;
        let [wdeck_workflow::Outcome::Show(second)] = added.as_slice() else {
            anyhow::bail!("missing second draft");
        };
        for (task, browser) in [(first, 81), (second, 82)] {
            core.focus.current = Some(crate::focus::Scene {
                base: crate::focus::Target::ui(Role::Import, 2, task.clone()),
                layer: None,
            });
            let revision = core.workflow.page(task).unwrap().revision;
            core.workflow.field(
                &core.db,
                task,
                revision,
                "pick-source",
                String::new(),
                |_, _, _| Ok(()),
            )?;
            core.bind_network_picker(8, browser);
            let step = core.network_step(Role::Import, 8, browser)?;
            let view = snapshot(&core, (Role::Import, 8, browser), browser, step);
            core.network.snapshots.push_back(view);
        }
        assert!(core
            .select_network((Role::Import, 8, 81), 81, 101, source.clone(), 0)
            .is_err());
        assert!(core
            .select_network((Role::Import, 8, 81), 82, 101, source.clone(), 0)
            .is_err());
        let result = core.select_network((Role::Import, 8, 82), 82, 101, source.clone(), 0)?;
        assert!(matches!(
            result.as_slice(),
            [wdeck_workflow::Outcome::Show(key)] if key == second
        ));
        assert!(core.workflow.picking_network_source(first));
        assert!(!core.workflow.picking_network_source(second));
        core.focus
            .current
            .as_mut()
            .unwrap()
            .base
            .task
            .clone_from(first);
        // Local selection into the original picker ends just that step.
        // A late remote result from the same browser must not replace it.
        let local = PickedPath {
            path: temp.path().join("local.exe"),
            directory: false,
            entry_hint: None,
        };
        core.workflow
            .select(&core.db, first, Pick::Source, local.clone())?;
        assert_eq!(
            core.workflow.local_draft_source(first),
            Some(local.path.as_path())
        );
        assert!(core
            .select_network((Role::Import, 8, 81), 81, 101, source, 0)
            .is_err());
        assert_eq!(
            core.workflow.local_draft_source(first),
            Some(local.path.as_path())
        );
        assert!(core.workflow.local_draft_source(second).is_none());
        // A separate command from Files has new-work semantics for local data too.
        let created = core.workflow.add_from(&core.db, local.clone())?;
        let [wdeck_workflow::Outcome::Show(third)] = created.as_slice() else {
            anyhow::bail!("missing local import");
        };
        assert!(third != first && third != second);
        assert_eq!(
            core.workflow.local_draft_source(third),
            Some(local.path.as_path())
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires isolated Xvfb and a disposable session"]
    fn storage_actor_remembered_login_guards_writes_until_the_actual_reply() -> Result<()> {
        ensure!(crate::enabled("WD_ISOLATED"));
        let temp = tempfile::tempdir()?;
        let (signals, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(
            crate::pages::fixture_paths(temp.path())?,
            false,
            signals,
            updates,
        )?;
        let info = wdeck_remote::save(
            &mut core.network.items,
            ConnectionInfo {
                save_password: true,
                endpoint: Endpoint {
                    user: "fixture".into(),
                    host: "fixture.invalid".into(),
                    port: 445,
                    ..Default::default()
                },
                ..Default::default()
            },
        )?;
        for (role, remember) in [
            (Role::Files, false),
            (Role::Files, true),
            (Role::Import, true),
        ] {
            let ticket = (role, 1, 7);
            // An omitted password makes the worker finish without a network or vault call.
            let query = NetworkQuery::Authenticate {
                path: info.root(),
                remember,
            };
            if remember {
                core.control.idle.begin_explicit_sleep();
                assert!(matches!(
                    core.start_query(ticket, query.clone(), None),
                    Err(NetworkError::Busy)
                ));
                assert!(!core.network.writing());
                core.control.idle.finish_explicit_sleep(false);
            }
            core.start_query(ticket, query, None)?;
            let response = core.network.rx.recv_timeout(Duration::from_secs(2))?;
            assert!(matches!(response.1, Err(NetworkError::Password)));
            assert_eq!(core.network.writing(), remember);
            assert_eq!(core.busy(), remember);
            assert!(core.network.cancel_request(ticket).is_none());
            assert_eq!(core.network.writing(), remember);
            core.network.forget_ui(role);
            assert_eq!(core.network.writing(), remember);
            core.network_result(response);
            assert!(!core.network.writing());
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires isolated Xvfb and a disposable session"]
    fn storage_actor_network_rechecks_origin_and_revokes_disconnected_snapshots() -> Result<()> {
        ensure!(crate::enabled("WD_ISOLATED"));
        let temp = tempfile::tempdir()?;
        let (signals, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(
            crate::pages::fixture_paths(temp.path())?,
            false,
            signals,
            updates,
        )?;
        std::os::unix::fs::symlink("/bin/cat", temp.path().join(Role::Files.program()))?;
        core.ui.start(
            temp.path(),
            Role::Files,
            &Theme::default(),
            &Status::default(),
        )?;
        let epoch = core.ui.epoch(Role::Files).unwrap();
        core.focus.current = Some(crate::focus::Scene {
            base: crate::focus::Target::ui(Role::Files, 1, "files".into()),
            layer: None,
        });
        core.focus.confirmed = true;
        core.file_action(epoch, FileActionCommand::Browser(Some(77)))?;
        let save = |serial, from_import: bool| NetworkCommand::Save {
            browser: 77,
            serial,
            info: ConnectionInfo {
                label: format!("Local {serial}"),
                endpoint: Endpoint {
                    host: "fixture.invalid".into(),
                    port: 445,
                    ..Default::default()
                },
                ..Default::default()
            },
            login: None,
            request: from_import.then_some(1),
        };
        core.network_request(Role::Files, epoch, save(1, true))?;
        assert!(
            core.network.items.is_empty(),
            "expired picker created a connection"
        );
        core.network.calls.orphan(epoch, 77);
        core.network_request(Role::Files, epoch, save(1, true))?;
        assert!(
            core.network.items.is_empty(),
            "lost requester created a connection"
        );
        core.network.forget_ui(Role::Import);
        core.network_request(Role::Files, epoch, save(2, false))?;
        core.network_request(Role::Files, epoch, save(3, false))?;
        assert_eq!(core.network.items.len(), 2);
        let first = core.network.items[0].root();
        let second = core.network.items[1].root();
        for (serial, path) in [(4, first.clone()), (5, second.clone())] {
            core.network.snapshots.push_back(Snapshot {
                ticket: (Role::Import, 2, serial),
                browser: serial,
                step: None,
                listed: Instant::now(),
                last_selection: 0,
                login: fixture_login(),
                path,
                listing: DirectoryListing::default(),
            });
        }
        let ticket = (Role::Files, epoch, 6);
        core.network
            .queue(ticket, Some(first.clone()), false, Effect::Query, |_| {
                Ok(empty_entries())
            })?;
        let (_, result) = core.network.rx.recv_timeout(Duration::from_secs(2))?;
        core.network_request(
            Role::Files,
            epoch,
            NetworkCommand::Disconnect {
                browser: 77,
                path: first,
            },
        )?;
        assert!(core.network.pending[&ticket].discard(&result));
        assert_eq!(core.network.snapshots.len(), 1);
        assert_eq!(core.network.snapshots[0].path, second);

        // Losing the editor cannot release a committed replacement's guard.
        let mut edited = core.network.items[1].clone();
        edited.endpoint.host = "changed.invalid".into();
        core.network_request(
            Role::Files,
            epoch,
            NetworkCommand::Save {
                serial: 7,
                info: edited,
                login: None,
                browser: 77,
                request: None,
            },
        )?;
        core.network.forget_ui(Role::Files);
        assert!(core.network.writing() && core.busy());
        let report = core.network.rx.recv_timeout(Duration::from_secs(2))?;
        core.network_result(report);
        assert!(!core.network.writing());
        assert_eq!(core.network.items[1].revision, second.revision + 1);
        assert_eq!(load_connections(&core.db, |_| false)?, core.network.items);
        Ok(())
    }

    #[test]
    fn blocked_connection_clear_cannot_delay_an_unrelated_network_reply() -> Result<()> {
        let (mut state, _temporary) = fixture_state()?;
        let fixture = |label: &str| ConnectionInfo {
            label: label.into(),
            endpoint: Endpoint {
                host: "fixture.invalid".into(),
                port: 445,
                protocol: NetworkProtocol::Smb {
                    share: "games".into(),
                    domain: String::new(),
                },
                ..Default::default()
            },
            ..Default::default()
        };
        let first = wdeck_remote::save(&mut state.items, fixture("first"))?;
        let second = wdeck_remote::save(&mut state.items, fixture("second"))?;

        let old_read = (Role::Files, 1, 1);
        state.queue(old_read, Some(first.root()), false, Effect::Query, |_| {
            Ok(empty_entries())
        })?;
        assert!(!state.writing());
        let (ticket, old_reply) = state.rx.recv_timeout(Duration::from_secs(1))?;
        assert_eq!(ticket, old_read);
        assert!(old_reply.is_ok());
        state.snapshots.push_back(Snapshot {
            ticket: (Role::Files, 1, 0),
            browser: 1,
            step: None,
            listed: Instant::now(),
            last_selection: 0,
            login: fixture_login(),
            path: first.root(),
            listing: DirectoryListing::default(),
        });

        let clear_ticket = state.mutation_ticket(Role::Files, 1);
        let mut clear = Box::new(state.pool.begin_clear(&first)?);
        state.revoke(&first.key);
        assert!(state.snapshots.is_empty());
        assert!(state.pending.remove(&old_read).unwrap().discard(&old_reply));
        let (entered, starting) = bounded(1);
        let (release, waiting) = bounded(1);
        state.queue(
            clear_ticket,
            None,
            false,
            Effect::Clear {
                path: first.root(),
                change: Change::Forget,
            },
            move |_| {
                entered.send(()).unwrap();
                waiting.recv_timeout(Duration::from_secs(3)).unwrap();
                let result = clear.clear_saved(&|| false);
                Ok(Reply::Cleared(clear, result))
            },
        )?;
        starting.recv_timeout(Duration::from_secs(1))?;
        assert!(state.writing());
        state.forget_ui(Role::Files);
        assert!(state.writing());
        assert!(!state.pending[&clear_ticket].cancel.load(Ordering::Acquire));
        assert_eq!(state.available(&first.root()), Err(NetworkError::Busy));

        let read = (Role::Import, 2, 1);
        state.available(&second.root())?;
        state.queue(read, Some(second.root()), false, Effect::Query, |_| {
            Ok(empty_entries())
        })?;
        let (ticket, reply) = state.rx.recv_timeout(Duration::from_secs(1))?;
        assert_eq!(ticket, read);
        let Reply::Entries(listing, login) = reply? else {
            anyhow::bail!("missing directory reply");
        };
        state.pending.remove(&read);
        state.snapshots.push_back(Snapshot {
            ticket,
            browser: 2,
            step: None,
            listed: Instant::now(),
            last_selection: 0,
            login,
            path: second.root(),
            listing,
        });

        release.send(())?;
        let (ticket, reply) = state.rx.recv_timeout(Duration::from_secs(1))?;
        assert_eq!(ticket, clear_ticket);
        assert!(state.writing());
        assert_eq!(state.available(&first.root()), Err(NetworkError::Busy));
        let Reply::Cleared(clear, result) = reply? else {
            anyhow::bail!("missing clear result");
        };
        result?;
        state.pending.remove(&ticket);
        clear.finish(false);
        assert!(!state.writing());
        assert_eq!(state.available(&first.root()), Ok(&first));
        assert!(state.pool.access(&first).matches(&first.root()));
        assert_eq!(state.snapshots.len(), 1);
        assert_eq!(state.snapshots[0].path, second.root());
        Ok(())
    }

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
    fn closing_an_import_revokes_only_its_listing_and_late_result() -> Result<()> {
        let (mut state, _temporary) = fixture_state()?;
        for (serial, key) in [(1, "import:a"), (2, "import:b")] {
            let ticket = (Role::Import, 7, serial);
            let mut snapshot = view(&["same.exe"]);
            snapshot.ticket = ticket;
            snapshot.step = Some(Step {
                task: key.into(),
                revision: 1,
            });
            state.snapshots.push_back(snapshot);
            state.queue(ticket, None, false, Effect::Query, |_| Ok(empty_entries()))?;
            state.bind(
                ticket,
                serial,
                Some(Step {
                    task: key.into(),
                    revision: 1,
                }),
            );
        }
        state.forget_import("import:a");
        assert_eq!(state.snapshots.len(), 1);
        assert_eq!(
            state.snapshots[0]
                .step
                .as_ref()
                .map(|step| step.task.as_str()),
            Some("import:b")
        );
        for _ in 0..2 {
            let (ticket, reply) = state.rx.recv_timeout(Duration::from_secs(2))?;
            assert_eq!(state.pending[&ticket].discard(&reply), ticket.2 == 1);
        }
        Ok(())
    }

    #[test]
    fn forgetting_a_login_discards_even_an_already_queued_success() {
        let mut request = Pending {
            browser: 1,
            step: None,
            cancel: Arc::new(AtomicBool::new(false)),
            started: Instant::now(),
            location: Some(view(&[]).path),
            discovering: false,
            effect: Effect::Query,
            revoked: false,
        };
        let success = Ok(empty_entries());
        request.cancel.store(true, Ordering::Release);
        assert!(!request.discard(&success));
        assert!(request.discard(&Err(NetworkError::Timeout)));
        request.revoke();
        assert!(request.discard(&success));
    }

    fn view(names: &[&str]) -> Snapshot {
        Snapshot {
            ticket: (Role::Files, 1, 1),
            browser: 1,
            step: None,
            login: fixture_login(),
            listed: Instant::now(),
            last_selection: 0,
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
    fn directory_must_be_an_offered_non_root_exe_ancestor() -> Result<()> {
        let mut snapshot = view(&["setup.exe", "play.EXE", "manual.txt"]);
        snapshot
            .path
            .parts
            .extend(["b", "c", "d", "e"].map(String::from));
        let mut source = RemoteSource {
            location: snapshot.path.clone(),
            directory: false,
        };
        source.location.parts.push("play.EXE".into());
        let (folder, _, hint) = snapshot.selection(source.clone(), 4)?;
        assert_eq!(folder.location.parts, ["games", "b"]);
        assert!(folder.directory);
        assert_eq!(hint, Some("c/d/e/play.EXE".into()));
        assert!(snapshot.selection(source.clone(), 5).is_err());
        let (single, _, hint) = snapshot.selection(source.clone(), 0)?;
        assert_eq!(single, source);
        assert_eq!(hint, None);
        for invalid in ["absent.exe", "manual.txt"] {
            *source.location.parts.last_mut().unwrap() = invalid.into();
            assert!(snapshot.selection(source.clone(), 1).is_err());
        }
        source.location.parts.pop();
        source.directory = true;
        assert!(snapshot.selection(source, 0).is_err());
        Ok(())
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
