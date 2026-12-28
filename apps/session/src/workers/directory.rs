use super::Update;
use crate::file_requests::{Check, PickPage};
use crossbeam_channel::{bounded, Receiver, Sender};
use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use wdeck_browse::{Snapshot, SteamLocations};
use wdeck_launcher::SteamLibrary;
use wdeck_protocol::{BrowseRequest, Listing, Role};

const LIVE_REQUESTS: usize = 32;
const CACHE_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const CACHE_ENTRIES: usize = 24;
const TIMEOUT: Duration = Duration::from_secs(6);

type Reader = dyn Fn(&Job, &Path, Option<&str>, &dyn Fn() -> bool) -> Result<Snapshot, &'static str>
    + Send
    + Sync;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct Key(Role, u64, u64);

pub(crate) struct FileActionPage {
    pub folder: wdeck_storage::file_actions::Folder,
    pub rows: Vec<Option<wdeck_storage::file_actions::Row>>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum BrowseUse {
    Read,
    Actions,
    Import,
    Picker,
}

pub(crate) enum PageProof {
    Local {
        source: PickPage,
        actions: Option<Box<FileActionPage>>,
    },
    Picker(PickPage),
}

enum Read {
    List(Job),
    Verify(u64, Check),
}

struct Job {
    key: Key,
    request: BrowseRequest,
    root: PathBuf,
    steam: Option<Arc<Vec<SteamLibrary>>>,
    usage: BrowseUse,
}

impl Job {
    fn library_roots(&self) -> impl Iterator<Item = &Path> {
        self.steam
            .iter()
            .flat_map(|libraries| libraries.iter())
            .map(|l| l.root.as_path())
    }

    fn read(
        &self,
        home: &Path,
        user: Option<&str>,
        current: &dyn Fn() -> bool,
    ) -> Result<Snapshot, &'static str> {
        // Recheck registered libraries only on a fresh listing.
        // Do not queue a full game scan or emit LocationsChanged
        // from a read response: either would feed back into Browse.
        let steam = SteamLocations::discover_while(self.library_roots(), current);
        if !current() {
            return Err("目录请求已失效");
        }
        wdeck_browse::scan_with_locations(&self.request, home, &self.root, &steam, user, current)
    }
}

struct Pending {
    locations: bool,
    serial: u64,
    deadline: Instant,
}

struct Cached {
    key: Key,
    request: BrowseRequest,
    root: PathBuf,
    steam: Option<Arc<Vec<SteamLibrary>>>,
    snapshot: Arc<Snapshot>,
}

#[derive(Default)]
struct State {
    checking: HashMap<u64, Instant>,
    pending: HashMap<Key, Pending>,
    cache: VecDeque<Cached>,
    cache_bytes: usize,
    retired: HashMap<Role, u64>,
}

impl State {
    fn current(&self, job: &Job) -> bool {
        self.pending
            .get(&job.key)
            .is_some_and(|p| p.serial == job.request.serial)
    }

    fn cached(&mut self, job: &Job) -> Option<Arc<Snapshot>> {
        let index = self.cache.iter().position(|item| {
            item.key == job.key
                && item.request.serial == job.request.snapshot
                && item.request.path == job.request.path
                && item.request.query == job.request.query
                && item.request.hidden == job.request.hidden
                && item.root == job.root
                // A removed and subsequently remounted library must not
                // resurrect a prior paging token, even at the same path.
                && item.steam.as_ref().map(Arc::as_ptr) == job.steam.as_ref().map(Arc::as_ptr)
        })?;
        let cached = self.cache.remove(index)?;
        let snapshot = cached.snapshot.clone();
        self.cache.push_back(cached);
        Some(snapshot)
    }

    fn discard(&mut self, matches: impl Fn(Key) -> bool) -> Vec<Arc<Snapshot>> {
        let mut discarded = Vec::new();
        self.cache.retain(|item| {
            if !matches(item.key) {
                return true;
            }
            self.cache_bytes -= item.snapshot.bytes();
            discarded.push(Arc::clone(&item.snapshot));
            false
        });
        discarded
    }

    fn collect_retired(&mut self) -> Vec<Arc<Snapshot>> {
        if self.retired.is_empty() {
            return vec![];
        }
        let retired = std::mem::take(&mut self.retired);
        self.discard(|Key(role, epoch, _)| retired.get(&role).is_some_and(|last| epoch <= *last))
    }

    fn keep(&mut self, job: &Job, snapshot: Arc<Snapshot>) -> Vec<Arc<Snapshot>> {
        let mut discarded = self.discard(|key| key == job.key);
        self.cache_bytes += snapshot.bytes();
        self.cache.push_back(Cached {
            key: job.key,
            request: job.request.clone(),
            root: job.root.clone(),
            steam: job.steam.clone(),
            snapshot,
        });
        while self.cache_bytes > CACHE_BYTES || self.cache.len() > CACHE_ENTRIES {
            if let Some(oldest) = self.cache.pop_front() {
                self.cache_bytes -= oldest.snapshot.bytes();
                discarded.push(oldest.snapshot);
            }
        }
        discarded
    }
}

pub(super) struct DirectoryWorkers {
    steam: Arc<Vec<SteamLibrary>>,
    incoming: Sender<Read>,
    state: Arc<Mutex<State>>,
    timeout: Duration,
    deadline_changed: Sender<()>,
}

impl DirectoryWorkers {
    pub(super) fn new(home: PathBuf, updates: Sender<Update>) -> Self {
        Self::start(home, updates, TIMEOUT, Arc::new(Job::read))
    }

    fn start(home: PathBuf, updates: Sender<Update>, timeout: Duration, read: Arc<Reader>) -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let (incoming, route) = bounded::<Read>(LIVE_REQUESTS);
        let (local, local_jobs) = bounded(12);
        let (remote, remote_jobs) = bounded(6);
        let user = std::env::var("USER").ok();
        // Reserve independent local capacity even when several remote syscalls
        // are blocked in the kernel.
        for (receiver, count) in [(local_jobs, 3), (remote_jobs, 2)] {
            for _ in 0..count {
                spawn_reader(
                    receiver.clone(),
                    &state,
                    &updates,
                    home.clone(),
                    user.clone(),
                    read.clone(),
                );
            }
        }

        let router_state = state.clone();
        let router_updates = updates.clone();
        thread::spawn(move || {
            while let Ok(work) = route.recv() {
                let mounted = match &work {
                    Read::List(job) => {
                        if !router_state.lock().unwrap().current(job) {
                            continue;
                        }
                        wdeck_browse::uses_remote_lane(&job.request.path)
                    }
                    Read::Verify(_, check) => check.remote,
                };
                let target = if mounted { &remote } else { &local };
                if let Err(error) = target.try_send(work) {
                    match error.into_inner() {
                        Read::List(job) => {
                            let page =
                                Listing::failure(&job.request, "已有多个目录正在读取，请重试");
                            finish(&router_state, &router_updates, &job, page, None, None);
                        }
                        Read::Verify(id, _) => verified(&router_state, &router_updates, id, None),
                    }
                }
            }
        });

        let (deadline_changed, changes) = bounded::<()>(1);
        let timer_state = state.clone();
        thread::spawn(move || loop {
            let (expired, checks, deadline, retired) = {
                let mut state = timer_state.lock().unwrap();
                let now = Instant::now();
                let mut expired = Vec::new();
                state.pending.retain(|key, pending| {
                    if pending.deadline > now {
                        return true;
                    }
                    expired.push((*key, pending.serial));
                    false
                });
                let mut checks = Vec::new();
                state.checking.retain(|id, until| {
                    if *until <= now {
                        checks.push(*id);
                        return false;
                    }
                    true
                });
                let deadline = state
                    .pending
                    .values()
                    .map(|pending| pending.deadline)
                    .chain(state.checking.values().copied())
                    .min();
                (expired, checks, deadline, state.collect_retired())
            };
            // A snapshot can contain thousands of strings. Drop it outside
            // the mutex, on this worker instead of the session actor.
            drop(retired);
            for ticket in checks {
                let _ = updates.send(Update::VerifiedLocal(ticket, None));
            }
            for (Key(role, epoch, browser), serial) in expired {
                let page = Listing {
                    serial,
                    browser,
                    error: "目录读取超时，请返回或重试".into(),
                    ..Listing::default()
                };
                let _ = updates.send(Update::Listed {
                    role,
                    page,
                    epoch,
                    proof: None,
                });
            }
            let disconnected = match deadline {
                Some(deadline) => changes
                    .recv_deadline(deadline)
                    .is_err_and(|e| e.is_disconnected()),
                None => changes.recv().is_err(),
            };
            if disconnected {
                break;
            }
        });
        Self {
            steam: Arc::default(),
            incoming,
            state,
            timeout,
            deadline_changed,
        }
    }

    pub(super) fn steam_locations(&self) -> Arc<Vec<SteamLibrary>> {
        self.steam.clone()
    }

    pub(super) fn set_steam_locations(&mut self, locations: Vec<SteamLibrary>) -> bool {
        if *self.steam == locations {
            return false;
        }
        self.steam = Arc::new(locations);
        // Invalidate only outstanding synthetic pages. A worker dropping a
        // stale result cannot replace the cache for the next request.
        self.state
            .lock()
            .unwrap()
            .pending
            .retain(|_, p| !p.locations);
        let _ = self.deadline_changed.try_send(());
        true
    }

    pub(super) fn visit(
        &self,
        role: Role,
        epoch: u64,
        request: BrowseRequest,
        root: PathBuf,
        usage: BrowseUse,
    ) -> bool {
        let key = Key(role, epoch, request.browser);
        let serial = request.serial;
        let locations = request.path.as_os_str().is_empty();
        {
            let mut state = self.state.lock().unwrap();
            if state.pending.len() >= LIVE_REQUESTS && !state.pending.contains_key(&key) {
                return false;
            }
            state.pending.insert(
                key,
                Pending {
                    locations,
                    serial,
                    deadline: Instant::now() + self.timeout,
                },
            );
        }
        if self
            .incoming
            .try_send(Read::List(Job {
                key,
                request,
                root,
                steam: locations.then(|| Arc::clone(&self.steam)),
                usage,
            }))
            .is_ok()
        {
            let _ = self.deadline_changed.try_send(());
            return true;
        }
        self.cancel(role, epoch, key.2, serial);
        false
    }

    pub(super) fn verify(&self, ticket: u64, check: Check) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.checking.len() >= LIVE_REQUESTS || state.checking.contains_key(&ticket) {
            return false;
        }
        state.checking.insert(ticket, Instant::now() + self.timeout);
        if self.incoming.try_send(Read::Verify(ticket, check)).is_err() {
            state.checking.remove(&ticket);
            return false;
        }
        let _ = self.deadline_changed.try_send(());
        true
    }

    pub(super) fn cancel(&self, role: Role, epoch: u64, browser: u64, serial: u64) {
        let mut state = self.state.lock().unwrap();
        let key = Key(role, epoch, browser);
        if state.pending.get(&key).is_some_and(|p| p.serial == serial) {
            state.pending.remove(&key);
        }
    }

    pub(super) fn retire(&self, role: Role, epoch: u64) {
        let mut state = self.state.lock().unwrap();
        state
            .pending
            .retain(|&Key(r, e, _), _| r != role || e > epoch);
        // Clients assigns increasing epochs. One wake covers any number of
        // consecutive closes, including a rapid restart of the same role.
        state.retired.insert(role, epoch);
        let _ = self.deadline_changed.try_send(());
    }
}

fn spawn_reader(
    jobs: Receiver<Read>,
    state: &Arc<Mutex<State>>,
    updates: &Sender<Update>,
    home: PathBuf,
    user: Option<String>,
    read: Arc<Reader>,
) {
    let (state, updates) = (state.clone(), updates.clone());
    thread::spawn(move || {
        while let Ok(work) = jobs.recv() {
            let job = match work {
                Read::List(job) => job,
                Read::Verify(ticket, check) => {
                    let pending = state.lock().unwrap().checking.contains_key(&ticket);
                    if pending {
                        verified(&state, &updates, ticket, check.verify());
                    }
                    continue;
                }
            };
            let current = || state.lock().unwrap().current(&job);
            if !current() {
                continue;
            }
            if let Some(name) = &job.request.file {
                let page = wdeck_browse::file_properties(&job.request, name);
                finish(&state, &updates, &job, page, None, None);
            } else if job.request.snapshot == 0 {
                let result = read(&job, &home, user.as_deref(), &current);
                match result {
                    Ok(snapshot) => {
                        let mut page = snapshot.page(&job.request);
                        let proof = authorize_page(&mut page, &snapshot, &job, &home);
                        finish(
                            &state,
                            &updates,
                            &job,
                            page,
                            Some(Arc::new(snapshot)),
                            proof,
                        );
                    }
                    Err(error) => finish(
                        &state,
                        &updates,
                        &job,
                        Listing::failure(&job.request, error),
                        None,
                        None,
                    ),
                }
            } else {
                let cached = state.lock().unwrap().cached(&job);
                let mut page = cached.as_ref().map_or_else(
                    || Listing::failure(&job.request, "目录列表已过期，请重新读取"),
                    |snapshot| snapshot.page(&job.request),
                );
                let proof = cached
                    .as_ref()
                    .and_then(|snapshot| authorize_page(&mut page, snapshot, &job, &home));
                finish(&state, &updates, &job, page, None, proof);
            }
        }
    });
}

fn authorize_page(
    page: &mut Listing,
    snapshot: &Snapshot,
    job: &Job,
    home: &Path,
) -> Option<PageProof> {
    if job.usage == BrowseUse::Read || !page.error.is_empty() {
        return None;
    }
    if job.usage == BrowseUse::Picker {
        return PickPage::from_snapshot(page, snapshot).map(PageProof::Picker);
    }
    let source = PickPage::import_page(page, snapshot)?;
    // Importing a readable row does not grant file-management permissions.
    let actions = if job.usage == BrowseUse::Actions && !source.remote {
        authorize_actions(page, snapshot, home).map(Box::new)
    } else {
        None
    };
    Some(PageProof::Local { source, actions })
}

fn authorize_actions(
    page: &mut Listing,
    snapshot: &Snapshot,
    home: &Path,
) -> Option<FileActionPage> {
    let path = page.parent.as_deref().unwrap_or(&page.path);
    let (binding, inodes) = snapshot.page_rows(page)?;
    let folder = wdeck_storage::file_actions::Folder::capture(path, home).ok()?;
    let rows = folder
        .listed_rows(
            binding,
            page.entries.iter().zip(inodes).map(|(item, &inode)| {
                let relative = item.path.strip_prefix(path).unwrap_or(&item.path);
                if relative.components().count() == 1 {
                    (relative.to_str().unwrap_or(".").into(), inode)
                } else {
                    (".".into(), inode)
                }
            }),
        )
        .ok()?;
    for (row, item) in rows.iter().zip(&mut page.entries) {
        if let Some(row) = row {
            item.directory = row.directory();
            item.size = row.size();
        }
    }
    Some(FileActionPage { folder, rows })
}

fn verified(
    state: &Mutex<State>,
    updates: &Sender<Update>,
    ticket: u64,
    selection: Option<wdeck_protocol::PickedPath>,
) {
    let deadline = state.lock().unwrap().checking.remove(&ticket);
    if let Some(until) = deadline {
        let result = selection.filter(|_| Instant::now() < until);
        let _ = updates.send(Update::VerifiedLocal(ticket, result));
    }
}

fn finish(
    state: &Mutex<State>,
    updates: &Sender<Update>,
    job: &Job,
    page: Listing,
    snapshot: Option<Arc<Snapshot>>,
    proof: Option<PageProof>,
) {
    let snapshot = snapshot.filter(|_| page.error.is_empty());
    let discarded = {
        let mut state = state.lock().unwrap();
        if !state.current(job) {
            return;
        }
        state.pending.remove(&job.key);
        snapshot.map(|s| state.keep(job, s))
    };
    drop(discarded);
    let Key(role, epoch, _) = job.key;
    let _ = updates.send(Update::Listed {
        role,
        page,
        epoch,
        proof,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retiring_a_browser_forgets_only_that_client_and_rejects_late_reads() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("sample"), b"sample").unwrap();
        let (updates, receive) = bounded(8);
        let workers = DirectoryWorkers::new(root.into(), updates.clone());
        let job = |role, epoch, browser| Job {
            key: Key(role, epoch, browser),
            request: BrowseRequest {
                serial: 1,
                browser,
                path: root.into(),
                ..Default::default()
            },
            root: root.into(),
            steam: None,
            usage: BrowseUse::Read,
        };
        let old = job(Role::Import, 2, 1);
        let newer = job(Role::Import, 3, 1);
        let files = job(Role::Files, 1, 1);
        let late = job(Role::Import, 2, 2);
        let read =
            || Arc::new(wdeck_browse::scan(&old.request, root, root, None, || true).unwrap());
        let cached = read();
        let kept = read();
        let bytes = cached.bytes();
        assert!(bytes > 0);
        let weak = Arc::downgrade(&cached);
        {
            let mut state = workers.state.lock().unwrap();
            state.keep(&old, cached);
            state.keep(&newer, Arc::clone(&kept));
            state.keep(&files, kept);
            state.pending.insert(
                late.key,
                Pending {
                    locations: false,
                    serial: late.request.serial,
                    deadline: Instant::now() + TIMEOUT,
                },
            );
        }
        workers.retire(Role::Import, 2);
        finish(
            &workers.state,
            &updates,
            &late,
            Listing::default(),
            Some(read()),
            None,
        );
        let until = Instant::now() + Duration::from_secs(2);
        while weak.upgrade().is_some() && Instant::now() < until {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(weak.upgrade().is_none());
        let state = workers.state.lock().unwrap();
        assert_eq!(state.cache_bytes, bytes * 2);
        assert!(state.cache.iter().map(|c| c.key).eq([newer.key, files.key]));
        assert!(state.pending.is_empty());
        assert!(receive.is_empty());
    }

    fn library_at(root: &Path, available: bool) -> Vec<SteamLibrary> {
        vec![SteamLibrary {
            root: root.into(),
            available,
        }]
    }

    #[test]
    fn fresh_locations_observe_a_returning_disk_and_common_changes_without_steam() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let library = root.join("disk");
        let common = library.join("steamapps/common");
        let (updates, receive) = bounded(4);
        let mut workers = DirectoryWorkers::new(root.into(), updates);
        // One catalogue delivery, then no Steam process or periodic scans.
        workers.set_steam_locations(library_at(&library, false));
        let refresh = |serial| {
            let request = BrowseRequest {
                serial,
                browser: 1,
                ..Default::default()
            };
            assert!(workers.visit(Role::Files, 2, request, root.into(), BrowseUse::Actions));
            let Update::Listed { page, proof, .. } = receive.recv_timeout(TIMEOUT).unwrap() else {
                panic!("missing locations");
            };
            assert!(page.error.is_empty());
            assert_eq!(page.serial, serial);
            assert!(proof.is_none());
            page.entries.iter().any(|e| e.path == common)
        };
        assert!(!refresh(1));
        std::fs::create_dir_all(&common).unwrap();
        assert!(refresh(2));
        std::fs::remove_dir(&common).unwrap();
        assert!(!refresh(3));
        std::fs::create_dir(&common).unwrap();
        assert!(refresh(4));
        let detached = root.join("detached");
        std::fs::rename(&library, &detached).unwrap();
        assert!(!refresh(5));
        std::fs::rename(detached, &library).unwrap();
        assert!(refresh(6));
    }

    #[test]
    fn location_changes_expire_only_synthetic_pages_and_never_offer_row_permissions() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let games = root.join("default");
        let other = root.join("new-default");
        let common = root.join("steamapps/common");
        std::fs::create_dir_all(&common).unwrap();
        let (updates, receive) = bounded(8);
        let mut workers = DirectoryWorkers::new(root.into(), updates);
        let read =
            |workers: &DirectoryWorkers, serial, snapshot, path: &Path, game_root: &Path, usage| {
                let request = BrowseRequest {
                    browser: if path.as_os_str().is_empty() { 1 } else { 2 },
                    serial,
                    snapshot,
                    path: path.into(),
                    ..Default::default()
                };
                assert!(workers.visit(Role::Files, 1, request, game_root.into(), usage));
                let Update::Listed { page, proof, .. } = receive.recv_timeout(TIMEOUT).unwrap()
                else {
                    panic!("missing listing");
                };
                assert!(proof.is_none());
                assert_eq!(page.serial, serial);
                page
            };
        let locations = Path::new("");
        assert!(workers.set_steam_locations(library_at(root, true)));
        let first = read(&workers, 1, 0, locations, &games, BrowseUse::Actions);
        assert!(first
            .entries
            .iter()
            .any(|e| e.name == "Steam 游戏目录" && e.path == common));
        assert!(first
            .entries
            .iter()
            .any(|e| e.name == "wDeck 游戏目录" && e.path == games));
        let ordinary = read(&workers, 2, 0, root, &games, BrowseUse::Read);
        assert!(ordinary.error.is_empty());
        assert!(!workers.set_steam_locations(library_at(root, true)));
        let same = read(
            &workers,
            3,
            first.snapshot,
            locations,
            &games,
            BrowseUse::Picker,
        );
        assert_eq!(same.entries, first.entries);
        assert!(workers.set_steam_locations(Vec::new()));
        assert!(!workers.set_steam_locations(Vec::new()));
        assert!(workers.set_steam_locations(library_at(root, true)));
        let stale = read(
            &workers,
            4,
            first.snapshot,
            locations,
            &games,
            BrowseUse::Actions,
        );
        assert!(!stale.error.is_empty());
        let unchanged = read(
            &workers,
            5,
            ordinary.snapshot,
            root,
            &games,
            BrowseUse::Read,
        );
        assert_eq!(unchanged.entries, ordinary.entries);
        assert!(workers.set_steam_locations(Vec::new()));
        let removed = read(&workers, 6, 0, locations, &games, BrowseUse::Picker);
        assert!(!removed.entries.iter().any(|e| e.path == common));
        let stale = read(
            &workers,
            7,
            removed.snapshot,
            locations,
            &other,
            BrowseUse::Picker,
        );
        assert!(!stale.error.is_empty());
        let updated = read(&workers, 8, 0, locations, &other, BrowseUse::Picker);
        assert!(updated
            .entries
            .iter()
            .any(|e| e.name == "wDeck 游戏目录" && e.path == other));
    }

    #[test]
    fn retiring_locations_discards_an_in_flight_list_without_cancelling_an_ordinary_read() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::create_dir_all(root.join("steamapps/common")).unwrap();
        let (updates, receive) = bounded(8);
        let (started, observed) = bounded(2);
        let (release, gate) = bounded(2);
        let mut workers = DirectoryWorkers::start(
            root.into(),
            updates,
            TIMEOUT,
            Arc::new(move |job, home, user, current| {
                started.send(()).unwrap();
                gate.recv_timeout(TIMEOUT).unwrap();
                wdeck_browse::scan(&job.request, home, &job.root, user, current)
            }),
        );
        for (browser, path) in [(1, PathBuf::new()), (2, root.into())] {
            let request = BrowseRequest {
                browser,
                serial: 1,
                path,
                ..Default::default()
            };
            assert!(workers.visit(Role::Import, 1, request, root.into(), BrowseUse::Read));
            observed.recv_timeout(TIMEOUT).unwrap();
        }
        assert!(workers.set_steam_locations(library_at(root, true)));
        release.send(()).unwrap();
        release.send(()).unwrap();
        assert!(matches!(receive.recv_timeout(TIMEOUT).unwrap(),
            Update::Listed { page, .. } if page.browser == 2 && page.error.is_empty()));
        let state = workers.state.lock().unwrap();
        assert!(state.pending.is_empty());
        assert_eq!(state.cache.len(), 1);
        assert_eq!(state.cache.front().unwrap().key, Key(Role::Import, 1, 2));
    }

    #[test]
    fn import_verifies_only_the_offered_page_and_settles_expired_checks_once() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let file = root.join("example.zip");
        std::fs::write(&file, b"fixture").unwrap();
        let (updates, receive) = bounded(8);
        let workers = DirectoryWorkers::new(root.into(), updates.clone());
        let request = BrowseRequest {
            serial: 1,
            browser: 2,
            path: root.into(),
            ..Default::default()
        };
        assert!(workers.visit(Role::Import, 3, request, root.into(), BrowseUse::Import));
        let reply = receive.recv_timeout(TIMEOUT).unwrap();
        let Update::Listed {
            proof:
                Some(PageProof::Local {
                    source,
                    actions: None,
                }),
            ..
        } = reply
        else {
            panic!("missing read-only import proof");
        };
        let check = source.choice(wdeck_protocol::FileChoice::Row(0)).unwrap();
        assert!(workers.verify(5, check));
        let reply = receive.recv_timeout(TIMEOUT).unwrap();
        let Update::VerifiedLocal(5, Some(selected)) = reply else {
            panic!("missing verified row");
        };
        assert_eq!(selected.path, file);
        workers
            .state
            .lock()
            .unwrap()
            .checking
            .insert(6, Instant::now());
        verified(&workers.state, &updates, 6, Some(selected));
        verified(&workers.state, &updates, 6, None);
        assert!(matches!(
            receive.recv_timeout(TIMEOUT).unwrap(),
            Update::VerifiedLocal(6, None)
        ));
        assert!(receive.is_empty());
    }

    #[test]
    fn slow_steam_mounts_never_block_fresh_or_cached_locations_and_local_verification() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let data = root.join("ordinary");
        let common = root.join("steamapps/common");
        let games = root.join("configured");
        std::fs::create_dir_all(&common).unwrap();
        std::fs::create_dir(&data).unwrap();
        let file = data.join("example.zip");
        std::fs::write(&file, b"fixture").unwrap();
        let (updates, receive) = bounded(12);
        let (started, observed) = bounded(3);
        let (release, blocked) = bounded(2);
        let remote = Path::new("/run/user/wdeck-fixture/gvfs/slow");
        let mut workers = DirectoryWorkers::start(
            root.into(),
            updates,
            Duration::from_millis(1200),
            Arc::new(move |job, home, user, current| {
                if job.request.path.starts_with(remote) {
                    let _ = started.send(job.request.browser);
                    let _ = blocked.recv_timeout(TIMEOUT);
                    return Err("模拟迟到的远程目录读取");
                }
                job.read(home, user, current)
            }),
        );
        let mut libraries = library_at(root, true);
        libraries.extend(library_at(remote, true));
        workers.set_steam_locations(libraries);
        let visit = |browser, serial, snapshot, path: &Path| {
            let request = BrowseRequest {
                serial,
                browser,
                snapshot,
                path: path.into(),
                ..Default::default()
            };
            assert!(workers.visit(Role::Import, 3, request, games.clone(), BrowseUse::Import));
        };
        let locations = Path::new("");
        let next = || receive.recv_timeout(TIMEOUT).unwrap();
        // Occupy both remote workers and fill their six waiting slots.
        for browser in 2..=3 {
            visit(browser, 1, 0, remote);
            assert_eq!(observed.recv_timeout(TIMEOUT).unwrap(), browser);
        }
        for browser in 4..=9 {
            visit(browser, 1, 0, remote);
        }
        visit(1, 1, 0, locations);
        let Update::Listed {
            page: first,
            proof: None,
            ..
        } = next()
        else {
            panic!("missing initial location list");
        };
        assert_eq!(first.browser, 1);
        assert!(first.error.is_empty(), "{}", first.error);
        for (name, path) in [
            ("主目录", root.to_owned()),
            ("下载", root.join("Downloads")),
            ("wDeck 游戏目录", games.clone()),
            ("Steam 游戏目录", common.clone()),
        ] {
            assert!(
                first
                    .entries
                    .iter()
                    .any(|e| e.name == name && e.path == path),
                "{name}"
            );
        }
        assert!(!first.entries.iter().any(|e| e.path.starts_with(remote)));
        // Paging must retain the original rows without probing again.
        std::fs::remove_dir(&common).unwrap();
        visit(1, 2, first.snapshot, locations);
        assert!(matches!(next(), Update::Listed { page, proof: None, .. }
            if page.browser == 1 && page.entries == first.entries && page.error.is_empty()));
        visit(10, 1, 0, &data);
        let Update::Listed {
            proof:
                Some(PageProof::Local {
                    source,
                    actions: None,
                }),
            ..
        } = next()
        else {
            panic!("missing import proof");
        };
        let check = source.choice(wdeck_protocol::FileChoice::Row(0)).unwrap();
        assert!(workers.verify(11, check));
        assert!(matches!(next(), Update::VerifiedLocal(11, Some(item)) if item.path == file));
        let mut expired = Vec::new();
        for _ in 2..=9 {
            let Update::Listed {
                page, proof: None, ..
            } = next()
            else {
                panic!("missing remote timeout");
            };
            assert!(page.error.contains("超时"));
            expired.push(page.browser);
        }
        expired.sort_unstable();
        assert_eq!(expired, (2..=9).collect::<Vec<_>>());
        release.send(()).unwrap();
        release.send(()).unwrap();
        assert!(receive.recv_timeout(Duration::from_millis(100)).is_err());
        assert!(observed.is_empty());
        visit(1, 3, first.snapshot, locations);
        assert!(matches!(next(), Update::Listed { page, proof: None, .. }
            if page.browser == 1 && page.entries == first.entries && page.error.is_empty()));
    }

    #[test]
    fn local_requests_continue_and_expired_remote_results_are_discarded() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let (updates, receive) = bounded(12);
        let (started, observed) = bounded(3);
        let (release, blocked) = bounded(2);
        let timeout = Duration::from_millis(700);
        let remote = Path::new("/run/user/1000/gvfs/fixture");
        let workers = DirectoryWorkers::start(
            root.into(),
            updates,
            timeout,
            Arc::new(move |job, home, user, current| {
                if job.request.path.starts_with(remote) {
                    started.send(job.request.serial).unwrap();
                    let _ = blocked.recv_timeout(Duration::from_secs(4));
                    return Err("模拟的迟到结果");
                }
                wdeck_browse::scan(&job.request, home, &job.root, user, current)
            }),
        );
        let visit = |serial, browser, path: PathBuf| {
            assert!(workers.visit(
                Role::Files,
                1,
                BrowseRequest {
                    serial,
                    browser,
                    path,
                    ..Default::default()
                },
                root.join("configured"),
                BrowseUse::Read,
            ));
        };
        for serial in 1..=3 {
            visit(serial, serial, remote.join(format!("test-{serial}")));
        }
        for _ in 0..2 {
            observed.recv_timeout(Duration::from_secs(1)).unwrap();
        }

        // Reuse one tab for the locations page while both remote readers are blocked.
        visit(4, 1, PathBuf::new());
        let next = || match receive.recv_timeout(Duration::from_secs(2)).unwrap() {
            Update::Listed { page, .. } => page,
            _ => panic!("unexpected worker event"),
        };
        let local = next();
        assert_eq!(local.serial, 4);
        assert!(local
            .entries
            .iter()
            .any(|entry| entry.name == "wDeck 游戏目录" && entry.path == root.join("configured")));
        let mut timeouts = [next(), next()];
        timeouts.sort_by_key(|page| page.serial);
        assert_eq!(
            timeouts.map(|page| (page.serial, page.error)),
            [
                (2, "目录读取超时，请返回或重试".into()),
                (3, "目录读取超时，请返回或重试".into()),
            ]
        );
        release.send(()).unwrap();
        release.send(()).unwrap();
        assert!(receive.recv_timeout(Duration::from_millis(100)).is_err());
        assert!(observed.try_recv().is_err());
    }
}
