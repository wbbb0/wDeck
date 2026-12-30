//! Bounded read-only hints while the file operation is waiting or scanning.
//! Only the staging worker can grant a file handle or seal an entry.
use super::*;
use std::ffi::OsStr;
use std::time::{Duration, Instant};
use wdeck_protocol::RemotePath;
use wdeck_remote::{Client, LoginRevision};
use wdeck_storage::{fs::Dir, EntryCandidate, EntryKind};

pub(super) const MAX_CANDIDATES: usize = 128;
const MAX_WORKERS: usize = 2;
const MAX_WAITING: usize = 16;
const MAX_ENTRIES: usize = 4096;
const MAX_DIRECTORIES: usize = 128;
const SCAN_TIME: Duration = Duration::from_secs(6);
const LIST_TIME: Duration = Duration::from_millis(900);
const LIST_PAUSE: Duration = Duration::from_millis(35);
const REPORT_INTERVAL: Duration = Duration::from_millis(150);

enum Source {
    Local(PathBuf, Vec<PathBuf>),
    Remote(Client, LoginRevision, RemotePath),
}

pub(crate) enum Origin {
    Discovery(Cancellation),
    Plan(Cancellation, u64),
}

pub(crate) struct Batch {
    entries: Vec<EntryCandidate>,
    sizes: BTreeMap<PathBuf, u64>,
    completed_empty: bool,
}

#[derive(Default)]
pub(super) struct Discovery {
    waiting: VecDeque<String>,
    active: BTreeMap<String, Running>,
}

struct Running {
    cancel: Cancellation,
    login: Option<(Client, LoginRevision)>,
}

impl Drop for Discovery {
    fn drop(&mut self) {
        for running in self.active.values() {
            running.cancel.cancel();
        }
    }
}

impl Workflow {
    pub(super) fn request_discovery(&mut self, key: &str) {
        if self.discovery.waiting.len() < MAX_WAITING
            && self.tasks.get(key).is_some_and(Task::discovering_entries)
            && !self.discovery.waiting.iter().any(|other| other == key)
            && self
                .discovery
                .active
                .get(key)
                .is_none_or(|run| run.cancel.is_cancelled())
        {
            self.discovery.waiting.push_back(key.into());
            self.dispatch_discovery();
        }
    }

    pub(super) fn stop_discovery(&mut self, key: &str) {
        self.discovery.waiting.retain(|other| other != key);
        if let Some(run) = self.discovery.active.get(key) {
            run.cancel.cancel();
        }
    }

    pub(super) fn invalidate_discovery(&mut self) {
        self.discovery.waiting.clear();
        for run in self.discovery.active.values() {
            run.cancel.cancel();
        }
    }

    pub(super) fn revoke_remote_discovery(&mut self, connection: &str) {
        let belongs = |key: &str| {
            self.tasks
                .get(key)
                .and_then(|task| task.remote.as_ref())
                .is_some_and(|remote| remote.location.key == connection)
        };
        self.discovery.waiting.retain(|key| !belongs(key));
        for (key, run) in &self.discovery.active {
            if belongs(key) {
                run.cancel.cancel();
            }
        }
    }

    fn discovery_source(&self, key: &str) -> Option<Source> {
        let task = self.tasks.get(key).filter(|t| t.discovering_entries())?;
        if let Some(remote) = &task.remote {
            let blocked =
                self.network.active.is_some() || self.active.is_some() || !self.pending.is_empty();
            if !blocked || self.network.credentials.contains_key(key) {
                // The transfer plan already enumerates the ordinary case.
                return None;
            }
            let info = self.network.connections.iter().find(|info| {
                info.can_import(&remote.location) && info.endpoint.protocol.is_smb()
            })?;
            let client = self.network.pool.access(info);
            client.matches(&remote.location).then(|| {
                Source::Remote(
                    client.clone(),
                    client.login_revision(),
                    remote.location.clone(),
                )
            })
        } else if self.source_protection_complete {
            Some(Source::Local(task.source.clone()?, self.protected_for(key)))
        } else {
            None
        }
    }

    fn dispatch_discovery(&mut self) {
        while self.discovery.active.len() < MAX_WORKERS {
            let Some(index) = self
                .discovery
                .waiting
                .iter()
                .position(|key| !self.discovery.active.contains_key(key))
            else {
                break;
            };
            let key = self.discovery.waiting.remove(index).unwrap();
            let Some(source) = self.discovery_source(&key) else {
                continue;
            };
            let cancel = Cancellation::default();
            let token = cancel.clone();
            let worker_key = key.clone();
            let send = self.send.clone();
            let login = match &source {
                Source::Remote(client, login, _) => Some((client.clone(), login.clone())),
                Source::Local(..) => None,
            };
            if std::thread::Builder::new()
                .name("import-entry-discovery".into())
                .spawn(move || {
                    let reporter =
                        Reporter::new(send.clone(), worker_key.clone(), token.clone(), None);
                    let mut scan = Scan::new(reporter);
                    let _ = scan.run(source);
                    scan.reporter.flush(true);
                    let _ = send.send(WorkerEvent {
                        key: worker_key,
                        completion: Completion::DiscoveryDone(token),
                    });
                })
                .is_ok()
            {
                self.discovery.active.insert(key, Running { cancel, login });
            }
        }
    }

    pub(super) fn discovery_done(&mut self, key: &str, token: &Cancellation) {
        if self
            .discovery
            .active
            .get(key)
            .is_some_and(|r| r.cancel.same_work(token))
        {
            self.discovery.active.remove(key);
            self.dispatch_discovery();
        }
    }

    pub(super) fn accept_candidates(&mut self, key: &str, origin: Origin, batch: Batch) {
        let live = match &origin {
            Origin::Discovery(token) => self.discovery.active.get(key).is_some_and(|run| {
                !run.cancel.is_cancelled()
                    && run.cancel.same_work(token)
                    && run
                        .login
                        .as_ref()
                        .is_none_or(|(client, login)| client.login_is_current(login))
            }),
            Origin::Plan(token, generation) => {
                self.network.active.as_ref().is_some_and(|active| {
                    active.live(key, self.protection_epoch) && active.cancel.same_work(token)
                }) && self
                    .tasks
                    .get(key)
                    .and_then(|t| t.prepared.as_ref())
                    .is_some_and(|job| job.generation == *generation)
            }
        };
        if let Some(task) = self.tasks.get_mut(key).filter(|task| {
            live && match origin {
                Origin::Discovery(_) => task.discovering_entries(),
                Origin::Plan(..) => {
                    task.collecting_entries() && task.mode == Some(ImportMode::Copy)
                }
            }
        }) {
            let sizes_changed = !batch.sizes.is_empty();
            task.icons.sizes.extend(batch.sizes);
            task.check_icon_size();
            if batch.completed_empty {
                task.discovery_finished = true;
                if task.early_entries.is_empty() {
                    task.bump();
                }
            } else if task.add_early_entries(batch.entries, MAX_CANDIDATES) || sizes_changed {
                task.bump();
            }
        }
    }
}

struct Scan {
    reporter: Reporter,
    deadline: Instant,
    entries: usize,
    directories: usize,
    pending: VecDeque<PathBuf>,
}

impl Scan {
    fn new(reporter: Reporter) -> Self {
        Self {
            reporter,
            deadline: Instant::now() + SCAN_TIME,
            entries: 0,
            directories: 1,
            pending: VecDeque::from([PathBuf::new()]),
        }
    }

    fn run(&mut self, source: Source) -> Result<()> {
        match source {
            Source::Local(source, protected) => {
                storage::check_disjoint(
                    std::slice::from_ref(&source),
                    &protected,
                    &self.reporter.cancel,
                )?;
                let root = Dir::open(&source)?;
                self.walk(|scan, parent| {
                    let mut dir = None;
                    for part in parent.components() {
                        dir = Some(dir.as_ref().unwrap_or(&root).child(part.as_os_str())?);
                    }
                    for item in dir.as_ref().unwrap_or(&root).read_dir()? {
                        if !scan.available() {
                            break;
                        }
                        let item = item?;
                        let kind = item.file_type()?;
                        scan.visit(parent, &item.file_name(), kind.is_dir(), kind.is_file());
                    }
                    Ok(())
                })
            }
            Source::Remote(client, login, path) => {
                wdeck_remote::check_parts(&path.parts)?;
                let cancel = self.reporter.cancel.clone();
                let deadline = self.deadline;
                let connect_until = deadline.min(Instant::now() + LIST_TIME);
                let mut reader = client.discovery_reader(&login, &|| {
                    cancel.is_cancelled() || Instant::now() >= connect_until
                })?;
                let mut list = |parts: &[String]| {
                    cancel.check()?;
                    let now = Instant::now();
                    ensure!(now < deadline, "entry discovery expired");
                    let until = deadline.min(now + LIST_TIME);
                    let listing =
                        reader.list(parts, &|| cancel.is_cancelled() || Instant::now() >= until)?;
                    std::thread::sleep(LIST_PAUSE);
                    Ok::<_, anyhow::Error>(listing)
                };
                // Revalidate the selected directory and its ancestors before descending.
                for (index, name) in path.parts.iter().enumerate() {
                    list(&path.parts[..index])?.require(name, true)?;
                }
                self.walk(|scan, parent| {
                    let mut parts = path.parts.clone();
                    parts.extend(
                        parent
                            .iter()
                            .map(|part| part.to_string_lossy().into_owned()),
                    );
                    let listing = list(&parts)?;
                    for item in listing.items {
                        if !scan.available() {
                            break;
                        }
                        scan.visit(
                            parent,
                            OsStr::new(&item.name),
                            item.directory,
                            !item.directory,
                        );
                    }
                    Ok(())
                })
            }
        }
    }

    fn available(&self) -> bool {
        !self.reporter.cancel.is_cancelled()
            && Instant::now() < self.deadline
            && self.entries < MAX_ENTRIES
            && self.reporter.count < MAX_CANDIDATES
    }

    fn walk(&mut self, mut list: impl FnMut(&mut Self, &Path) -> Result<()>) -> Result<()> {
        while self.available() {
            let Some(parent) = self.pending.pop_front() else {
                break;
            };
            let result = list(self, &parent);
            self.reporter.flush(false);
            result?;
        }
        Ok(())
    }

    fn visit(&mut self, parent: &Path, name: &OsStr, directory: bool, file: bool) {
        self.entries += 1;
        let path = parent.join(name);
        let kind = file.then(|| EntryKind::from_name(&path)).flatten();
        if (kind.is_some() || directory && self.directories < MAX_DIRECTORIES)
            && storage::portable_path_key(&path, storage::Limits::default().depth).is_ok()
        {
            if let Some(kind) = kind {
                self.reporter.push(path, kind);
            } else {
                self.directories += 1;
                self.pending.push_back(path);
            }
        }
    }
}

pub(super) struct Reporter {
    send: Sender<WorkerEvent>,
    key: String,
    cancel: Cancellation,
    generation: Option<u64>,
    count: usize,
    last: Option<Instant>,
    batch: Vec<EntryCandidate>,
    sizes: BTreeMap<PathBuf, u64>,
}

impl Reporter {
    pub(super) fn new(
        send: Sender<WorkerEvent>,
        key: String,
        cancel: Cancellation,
        generation: Option<u64>,
    ) -> Self {
        Self {
            send,
            key,
            cancel,
            generation,
            count: 0,
            last: None,
            batch: Vec::new(),
            sizes: BTreeMap::new(),
        }
    }

    fn push(&mut self, path: PathBuf, kind: EntryKind) {
        self.count += 1;
        self.batch.push(EntryCandidate { path, kind });
    }

    pub(super) fn record(&mut self, path: &Path, size: Option<u64>) {
        if self.count < MAX_CANDIDATES && !self.cancel.is_cancelled() {
            if let Some(kind) = EntryKind::from_name(path).filter(|_| {
                storage::portable_path_key(path, storage::Limits::default().depth).is_ok()
            }) {
                if let Some(size) = size.filter(|_| kind == EntryKind::WindowsExe) {
                    self.sizes.insert(path.into(), size);
                }
                self.push(path.into(), kind);
            }
        }
    }

    pub(super) fn plan(&self, digest: [u8; 32]) {
        if let Some(generation) = self.generation {
            let _ = self.send.send(WorkerEvent {
                key: self.key.clone(),
                completion: Completion::RemotePlan(self.cancel.clone(), generation, digest),
            });
        }
    }

    pub(super) fn flush(&mut self, finished: bool) {
        let completed_empty = finished && self.count == 0;
        if self.cancel.is_cancelled() || (self.batch.is_empty() && !completed_empty) {
            return;
        }
        let now = Instant::now();
        if finished
            || self
                .last
                .is_none_or(|last| now.duration_since(last) >= REPORT_INTERVAL)
        {
            self.last = Some(now);
            let origin = match self.generation {
                Some(generation) => Origin::Plan(self.cancel.clone(), generation),
                None => Origin::Discovery(self.cancel.clone()),
            };
            let _ = self.send.send(WorkerEvent {
                key: self.key.clone(),
                completion: Completion::Candidates(
                    origin,
                    Batch {
                        entries: std::mem::take(&mut self.batch),
                        sizes: std::mem::take(&mut self.sizes),
                        completed_empty,
                    },
                ),
            });
        }
    }
}
