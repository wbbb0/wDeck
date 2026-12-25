use super::Update;
use crossbeam_channel::{bounded, Receiver, Sender};
use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use wdeck_browse::Snapshot;
use wdeck_protocol::{BrowseRequest, Listing, Role};

const LIVE_REQUESTS: usize = 32;
const CACHE_BYTES: usize = 32 * 1024 * 1024;
const CACHE_ENTRIES: usize = 24;
const TIMEOUT: Duration = Duration::from_secs(6);

type Reader = dyn Fn(&Job, &Path, Option<&str>, &dyn Fn() -> bool) -> Result<Snapshot, &'static str>
    + Send
    + Sync;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct Key(Role, u64, u64);

struct Job {
    key: Key,
    request: BrowseRequest,
    root: PathBuf,
}

struct Pending {
    serial: u64,
    deadline: Instant,
}

struct Cached {
    key: Key,
    request: BrowseRequest,
    root: PathBuf,
    snapshot: Arc<Snapshot>,
}

#[derive(Default)]
struct State {
    pending: HashMap<Key, Pending>,
    cache: VecDeque<Cached>,
    cache_bytes: usize,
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
        })?;
        let cached = self.cache.remove(index)?;
        let snapshot = cached.snapshot.clone();
        self.cache.push_back(cached);
        Some(snapshot)
    }

    fn keep(&mut self, job: &Job, snapshot: Arc<Snapshot>) {
        self.cache.retain(|item| {
            if item.key != job.key {
                return true;
            }
            self.cache_bytes -= item.snapshot.bytes();
            false
        });
        self.cache_bytes += snapshot.bytes();
        self.cache.push_back(Cached {
            key: job.key,
            request: job.request.clone(),
            root: job.root.clone(),
            snapshot,
        });
        while self.cache_bytes > CACHE_BYTES || self.cache.len() > CACHE_ENTRIES {
            if let Some(oldest) = self.cache.pop_front() {
                self.cache_bytes -= oldest.snapshot.bytes();
            }
        }
    }
}

pub(super) struct DirectoryWorkers {
    incoming: Sender<Job>,
    state: Arc<Mutex<State>>,
    timeout: Duration,
    deadline_changed: Sender<()>,
}

impl DirectoryWorkers {
    pub(super) fn new(home: PathBuf, updates: Sender<Update>) -> Self {
        Self::start(
            home,
            updates,
            TIMEOUT,
            Arc::new(|job, home, user, current| {
                wdeck_browse::scan(&job.request, home, &job.root, user, current)
            }),
        )
    }

    fn start(home: PathBuf, updates: Sender<Update>, timeout: Duration, read: Arc<Reader>) -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let (incoming, route) = bounded::<Job>(LIVE_REQUESTS);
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
            while let Ok(job) = route.recv() {
                if !router_state.lock().unwrap().current(&job) {
                    continue;
                }
                let target = if wdeck_browse::uses_remote_lane(&job.request.path) {
                    &remote
                } else {
                    &local
                };
                if let Err(error) = target.try_send(job) {
                    let job = error.into_inner();
                    let page = Listing::failure(&job.request, "已有多个目录正在读取，请重试");
                    finish(&router_state, &router_updates, &job, page, None);
                }
            }
        });

        let (deadline_changed, changes) = bounded::<()>(1);
        let timer_state = state.clone();
        thread::spawn(move || loop {
            let (expired, deadline) = {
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
                let deadline = state.pending.values().map(|pending| pending.deadline).min();
                (expired, deadline)
            };
            for (Key(role, epoch, browser), serial) in expired {
                let page = Listing {
                    serial,
                    browser,
                    error: "目录读取超时，请返回或重试".into(),
                    ..Listing::default()
                };
                let _ = updates.send(Update::Listed { role, page, epoch });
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
            incoming,
            state,
            timeout,
            deadline_changed,
        }
    }

    pub(super) fn visit(
        &self,
        role: Role,
        epoch: u64,
        request: BrowseRequest,
        root: PathBuf,
    ) -> bool {
        let key = Key(role, epoch, request.browser);
        let serial = request.serial;
        {
            let mut state = self.state.lock().unwrap();
            if state.pending.len() >= LIVE_REQUESTS && !state.pending.contains_key(&key) {
                return false;
            }
            state.pending.insert(
                key,
                Pending {
                    serial,
                    deadline: Instant::now() + self.timeout,
                },
            );
        }
        if self.incoming.try_send(Job { key, request, root }).is_ok() {
            let _ = self.deadline_changed.try_send(());
            return true;
        }
        self.cancel(role, epoch, key.2, serial);
        false
    }

    pub(super) fn cancel(&self, role: Role, epoch: u64, browser: u64, serial: u64) {
        let mut state = self.state.lock().unwrap();
        let key = Key(role, epoch, browser);
        if state.pending.get(&key).is_some_and(|p| p.serial == serial) {
            state.pending.remove(&key);
        }
    }
}

fn spawn_reader(
    jobs: Receiver<Job>,
    state: &Arc<Mutex<State>>,
    updates: &Sender<Update>,
    home: PathBuf,
    user: Option<String>,
    read: Arc<Reader>,
) {
    let (state, updates) = (state.clone(), updates.clone());
    thread::spawn(move || {
        while let Ok(job) = jobs.recv() {
            let current = || state.lock().unwrap().current(&job);
            if !current() {
                continue;
            }
            if let Some(name) = &job.request.file {
                let page = wdeck_browse::file_properties(&job.request, name);
                finish(&state, &updates, &job, page, None);
            } else if job.request.snapshot == 0 {
                let result = read(&job, &home, user.as_deref(), &current);
                match result {
                    Ok(snapshot) => {
                        let page = snapshot.page(&job.request);
                        finish(&state, &updates, &job, page, Some(Arc::new(snapshot)));
                    }
                    Err(error) => finish(
                        &state,
                        &updates,
                        &job,
                        Listing::failure(&job.request, error),
                        None,
                    ),
                }
            } else {
                let cached = state.lock().unwrap().cached(&job);
                let page = cached.map_or_else(
                    || Listing::failure(&job.request, "目录列表已过期，请重新读取"),
                    |snapshot| snapshot.page(&job.request),
                );
                finish(&state, &updates, &job, page, None);
            }
        }
    });
}

fn finish(
    state: &Mutex<State>,
    updates: &Sender<Update>,
    job: &Job,
    page: Listing,
    snapshot: Option<Arc<Snapshot>>,
) {
    {
        let mut state = state.lock().unwrap();
        if !state.current(job) {
            return;
        }
        state.pending.remove(&job.key);
        if let Some(snapshot) = snapshot.filter(|_| page.error.is_empty()) {
            state.keep(job, snapshot);
        }
    }
    let Key(role, epoch, _) = job.key;
    let _ = updates.send(Update::Listed { role, page, epoch });
}

#[cfg(test)]
mod tests {
    use super::*;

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
                root.join("configured")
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
            .any(|entry| entry.name == "游戏" && entry.path == root.join("configured")));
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
