//! All filesystem work and remote I/O happen here. No SQLite or UI handle
//! crosses this boundary. A download requires a second, live actor grant.
use super::*;
use anyhow::ensure;
use std::{
    cell::Cell,
    path::Path,
    sync::{Arc, RwLock},
};
use wdeck_saves::{
    sync::{self, Store},
    SaveStore,
};

#[derive(Clone, Default)]
pub(super) struct Cache(Arc<RwLock<HistoryCache>>);

#[derive(Default)]
struct HistoryCache {
    by_id: HashMap<String, Vec<u8>>,
    oldest: VecDeque<String>,
    bytes: usize,
}

impl Cache {
    fn versions(path: &[String]) -> bool {
        matches!(path, [root, game, kind] if root == "sync-v1" && kind == "versions"
            && game.len() == 32 && !game.bytes().any(|b| b.is_ascii_uppercase())
            && Uuid::try_parse(game).is_ok_and(|id| !id.is_nil()))
    }

    fn key(path: &[String]) -> Option<&str> {
        let (id, parent) = path.split_last()?;
        (id.len() == 64 && Self::versions(parent) && id.bytes().all(|b| b.is_ascii_hexdigit()))
            .then_some(id)
    }

    // Read hits before a miss can evict the next record in a FIFO sweep.
    // Preserve every name, including duplicates and invalid entries. History
    // remains responsible for validation against the complete live listing.
    fn hits_first(&self, path: &[String], names: &mut [String], stop: &Cancellation) -> Result<()> {
        if !Self::versions(path) || names.len() < 2 {
            return Ok(());
        }
        // Only classify against a single view of the keys. Drop the guard
        // before moving names and never wait behind another job's admission.
        let mut hits = Vec::with_capacity(names.len());
        {
            let Ok(map) = self.0.try_read() else {
                return Ok(());
            };
            if map.by_id.is_empty() {
                return Ok(());
            }
            for name in names.iter() {
                if stop.is_cancelled() {
                    anyhow::bail!(NetworkError::Cancelled);
                }
                hits.push(name.len() == 64 && map.by_id.contains_key(name));
            }
        }
        let mut next = 0;
        for (index, hit) in hits.into_iter().enumerate() {
            if hit {
                names.swap(index, next);
                next += 1;
            }
        }
        Ok(())
    }

    fn remember(&self, key: &str, bytes: &[u8]) {
        use sha2::{Digest, Sha256};
        if bytes.len() > 64 * 1024 || format!("{:x}", Sha256::digest(bytes)) != key {
            return;
        }
        if let Ok(mut map) = self.0.try_write() {
            if map.by_id.contains_key(key) {
                return;
            }
            while map.by_id.len() >= 4096 || map.bytes + bytes.len() > 8 * 1024 * 1024 {
                let Some(id) = map.oldest.pop_front() else {
                    return;
                };
                if let Some(removed) = map.by_id.remove(&id) {
                    map.bytes -= removed.len();
                }
            }
            map.bytes += bytes.len();
            map.oldest.push_back(key.into());
            map.by_id.insert(key.into(), bytes.into());
        }
    }
}

pub(super) struct Job {
    pub serial: u64,
    pub kind: Kind,
    pub game: Option<Box<db::Record>>,
    pub roots: Option<wdeck_saves::SaveRoots>,
    pub saves: PathBuf,
    pub device: Device,
    pub remote: wdeck_remote::Result<wdeck_remote::SaveRemote>,
    pub pair: Pair,
    pub cache: Cache,
    pub stop: Cancellation,
    pub tx: Sender<Message>,
}

pub(crate) enum Message {
    Progress(u64, Option<u8>),
    Commit(u64, Box<CommitProof>, Sender<bool>),
    Done(u64, Box<Result<Reply, Failure>>),
}

#[derive(Debug)]
pub(crate) struct Failure {
    pub message: &'static str,
    pub local: Option<bool>,
}

pub(crate) enum Reply {
    Tested,
    Heartbeat,
    Associate(Vec<association::Group>, bool),
    Local(Option<Baseline>, Option<bool>),
    Checked {
        group: Uuid,
        result: Box<Outcome>,
        peers: Vec<Device>,
        registered: bool,
        local_description: String,
        local: bool,
    },
}

#[cfg(test)]
#[path = "cache_tests.rs"]
mod cache_tests;

// Keep the counting fixture below Store, including cache lookup and admission.
enum Transport<'a> {
    Server(&'a wdeck_remote::SaveRemote),
    #[cfg(test)]
    Fixture(&'a cache_tests::Fixture),
}

impl Transport<'_> {
    fn server(&self) -> &wdeck_remote::SaveRemote {
        match self {
            Self::Server(server) => server,
            #[cfg(test)]
            Self::Fixture(_) => panic!("read-only history fixture"),
        }
    }
}

struct Remote<'a> {
    inner: Transport<'a>,
    stop: &'a Cancellation,
    deadline: &'a Cell<Instant>,
    cache: &'a Cache,
    job: Option<&'a Job>,
    checking: bool,
    last_io: Cell<Instant>,
}

#[cfg(test)]
#[path = "transport_tests.rs"]
mod transport_tests;

#[cfg(test)]
fn test_remote<'a>(
    inner: &'a wdeck_remote::SaveRemote,
    stop: &'a Cancellation,
    deadline: &'a Cell<Instant>,
    cache: &'a Cache,
) -> Remote<'a> {
    Remote {
        inner: Transport::Server(inner),
        stop,
        deadline,
        cache,
        job: None,
        checking: false,
        last_io: Cell::new(Instant::now()),
    }
}

impl Remote<'_> {
    fn stopped(&self) -> bool {
        self.stop.is_cancelled() || self.checking && Instant::now() >= self.deadline.get()
    }
    // Only count time spent waiting on the network. Local hashing and
    // validation must not consume the launch check's transport budget.
    fn start_io(&self) -> Result<()> {
        if self.checking {
            self.deadline
                .set(self.deadline.get() + self.last_io.get().elapsed());
        }
        self.check()
    }
    fn check(&self) -> Result<()> {
        if self.stop.is_cancelled() {
            anyhow::bail!(NetworkError::Cancelled)
        }
        self.last_io.set(Instant::now());
        if self.stopped() {
            anyhow::bail!(NetworkError::Timeout)
        }
        Ok(())
    }
}
impl Store for Remote<'_> {
    fn list(&mut self, p: &[String]) -> Result<Vec<String>> {
        self.start_io()?;
        let rows = match self.inner {
            Transport::Server(server) => server.list(p, &|| self.stopped())?,
            #[cfg(test)]
            Transport::Fixture(fixture) => fixture.list(p)?,
        };
        self.check()?;
        let mut names: Vec<_> = rows.into_iter().map(|r| r.name).collect();
        self.cache.hits_first(p, &mut names, self.stop)?;
        Ok(names)
    }
    fn get(&mut self, p: &[String], limit: usize) -> Result<Option<Vec<u8>>> {
        ensure!(!self.stop.is_cancelled());
        let key = Cache::key(p);
        if let Some(hit) = key.and_then(|id| {
            self.cache
                .0
                .try_read()
                .ok()?
                .by_id
                .get(id)
                .filter(|v| v.len() <= limit)
                .cloned()
        }) {
            return Ok(Some(hit));
        }
        self.start_io()?;
        let data = match self.inner {
            Transport::Server(server) => server.read(p, limit, &|| self.stopped())?,
            #[cfg(test)]
            Transport::Fixture(fixture) => fixture.read(p, limit, self.stop)?,
        };
        self.check()?;
        if let (Some(key), Some(bytes)) = (key, &data) {
            self.cache.remember(key, bytes)
        }
        Ok(data)
    }
    fn authorize(&mut self, proof: &CommitProof) -> Result<()> {
        self.check()?;
        if let Some(job) = self.job {
            job.grant(proof)?;
        }
        Ok(())
    }
    fn put(&mut self, p: &[String], data: &[u8]) -> Result<bool> {
        self.check()?;
        let created = self.inner.server().put(p, data, &|| self.stopped())?;
        self.check()?;
        Ok(created)
    }
    fn replace(&mut self, p: &[String], data: &[u8]) -> Result<()> {
        self.check()?;
        self.inner.server().heartbeat(p, data, &|| self.stopped())?;
        self.check()
    }
}

// Absence of an internet route, a disconnected Wi-Fi radio, and provider
// errors do not establish this. Keep wired, VPN and link-local LAN usable.
fn offline() -> bool {
    let mut first = std::ptr::null_mut();
    // SAFETY: getifaddrs supplies a null-terminated list valid up to freeifaddrs.
    unsafe {
        if libc::getifaddrs(&mut first) != 0 || first.is_null() {
            return false;
        }
        let mut link = first;
        let mut usable = false;
        while let Some(item) = link.as_ref() {
            if item.ifa_flags & libc::IFF_LOOPBACK as u32 == 0
                && item.ifa_flags & libc::IFF_UP as u32 != 0
                && item.ifa_addr.as_ref().is_some_and(|addr| {
                    matches!(addr.sa_family as i32, libc::AF_INET | libc::AF_INET6)
                })
            {
                usable = true;
                break;
            }
            link = item.ifa_next;
        }
        libc::freeifaddrs(first);
        !usable
    }
}

pub(super) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn has_file(root: &Path, stop: &Cancellation) -> Result<bool> {
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir)? {
            ensure!(!stop.is_cancelled());
            let entry = entry?;
            if entry.file_type()?.is_file() {
                return Ok(true);
            }
            ensure!(entry.file_type()?.is_dir());
            dirs.push(entry.path());
        }
    }
    Ok(false)
}

impl Job {
    pub fn perform(self) {
        let local = Cell::new(None);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.run(&local)))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("worker stopped")))
            .map_err(|e| Failure {
                message: reason(&e),
                local: local.get(),
            });
        let _ = self.tx.send(Message::Done(self.serial, Box::new(result)));
    }

    fn grant(&self, proof: &CommitProof) -> Result<()> {
        let (grant, ack) = bounded(1);
        self.tx
            .send(Message::Commit(self.serial, Box::new(proof.clone()), grant))?;
        ensure!(ack.recv_timeout(Duration::from_secs(2))? && !self.stop.is_cancelled());
        Ok(())
    }

    fn run(&self, known: &Cell<Option<bool>>) -> Result<Reply> {
        let local =
            matches!(self.kind, Kind::Local) || matches!(self.kind, Kind::Play) && offline();
        match self.execute(known, local) {
            // Export, discovery and temporary space are sync prerequisites.
            // Actual launch still requires the launcher's player guard.
            Err(_) if local && !self.stop.is_cancelled() => Ok(Reply::Local(None, known.get())),
            other => other,
        }
    }

    fn execute(&self, known: &Cell<Option<bool>>, local_only: bool) -> Result<Reply> {
        let deadline = Cell::new(Instant::now() + Duration::from_secs(8));
        let remote = || -> Result<Remote<'_>> {
            Ok(Remote {
                inner: Transport::Server(self.remote.as_ref().map_err(|e| *e)?),
                stop: &self.stop,
                deadline: &deadline,
                cache: &self.cache,
                job: Some(self),
                checking: true,
                last_io: Cell::new(Instant::now()),
            })
        };
        let stop = &self.stop;
        if matches!(self.kind, Kind::Test) {
            let client = remote()?;
            client.inner.server().test(&|| client.stopped())?;
            return Ok(Reply::Tested);
        }
        if let Kind::Heartbeat(active) = self.kind {
            let group = self.pair.group.context("unpaired")?;
            sync::heartbeat(&mut remote()?, group, &self.device, now_ms(), active)?;
            return Ok(Reply::Heartbeat);
        }

        if self.kind == Kind::Upload && self.pair.review.is_none() {
            if let (Some(group), Ok(mut client)) = (self.pair.group, remote()) {
                // Absence is also bounded by expiry. Failed hint removal
                // must never block publishing the actual save.
                let _ = sync::heartbeat(&mut client, group, &self.device, now_ms(), false);
            }
        }
        let record = self.game.as_ref().context("missing game")?;
        ensure!(record.steam.is_none() && record.install.runner != Runner::Steam);
        let roots = self.roots.as_ref().context("missing roots")?;
        let store = SaveStore::open(&self.saves)?;
        let id = record.install.id;
        let lock = || store.lock_for(id, roots, record.install.origin.as_ref());
        use std::os::unix::fs::PermissionsExt;
        let scratch = tempfile::Builder::new()
            .prefix(".sync-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&self.saves)?;
        let exported = scratch.path().join("local");
        let output = scratch.path().join("remote");
        private_dir(&exported)?;
        // Serialize local mutations through the same installation guard as
        // the launcher. Keep it through publication and the local exchange.
        let guard = lock()?;
        let player = store.player(&guard, roots)?;
        let report = player.prepare(stop)?;
        known.set(Some(report.bytes > 0));
        if !local_only {
            ensure!(report.conflicts.is_empty(), "unresolved import");
        }
        let identity = association::Match::identify(record, &report, self.device.id)?;
        let revision = player.export(&exported, stop)?;
        let exists = has_file(&exported, stop)?;
        known.set(Some(exists));
        let proof = match &self.pair.review {
            Some(Review::Commit { proof, .. }) => Some(proof.as_ref()),
            _ => None,
        };
        let initial = proof
            .map(CommitProof::group)
            .or(self.pair.group)
            .unwrap_or_else(|| identity.default_id());
        let previous = self.pair.base.as_ref();
        let keep_empty = !report.local_clear
            && proof.map_or_else(
                || previous.is_some_and(Baseline::has_tree),
                |p| p.has_tree_at(revision),
            );
        let local = (exists || keep_empty).then_some(exported.as_path());
        if local_only {
            let base = sync::launch_base(
                initial,
                local,
                previous.filter(|b| b.game() == initial),
                stop,
            )?;
            return Ok(Reply::Local(Some(base), Some(exists)));
        }
        ensure!(!stop.is_cancelled());
        let mut rem = remote()?;
        let foreground = matches!(self.kind, Kind::Play);
        let check = if foreground {
            Duration::from_millis(1500)
        } else {
            Duration::from_secs(8)
        };
        deadline.set(Instant::now() + check);
        let (group, mut registered) =
            if let Some(id) = proof.map(CommitProof::group).or(self.pair.group) {
                (id, true)
            } else {
                match identity.discover(&mut rem)? {
                    Ok(id) => id,
                    Err(groups) => return Ok(Reply::Associate(groups, exists)),
                }
            };
        let base = previous.filter(|b| b.game() == group);
        let review = self
            .pair
            .review
            .as_ref()
            .filter(|_| !matches!(self.kind, Kind::Resolve(_)));
        let action = match &self.kind {
            _ if review.is_some() => Operation::Inspect,
            Kind::Play | Kind::Inspect | Kind::Prefetch => Operation::Inspect,
            Kind::Upload => Operation::Upload,
            Kind::Resolve(op) => op.clone(),
            _ => Operation::Sync,
        };
        let progress = Cell::new(None);
        let run = |rem: &mut Remote<'_>, operation| -> Result<Outcome> {
            let transfers = !matches!(operation, Operation::Inspect);
            rem.checking = !transfers;
            let req = sync::Request {
                game: group,
                device: &self.device,
                now_ms: now_ms(),
                local,
                output: &output,
                base,
                operation,
            };
            if let Some(Review::Commit {
                origin,
                position,
                proof,
            }) = review
            {
                let mut result = sync::inspect_commit(rem, req, proof, stop)?;
                if Some(origin) != record.install.origin.as_ref()
                    || *position != record.install.position_version
                {
                    result.status = SyncStatus::Stale;
                }
                return Ok(result);
            }
            let report = |done: u64, total: u64| {
                if !transfers {
                    return;
                }

                let percent = done
                    .saturating_mul(100)
                    .checked_div(total)
                    .map(|n| n.min(100) as u8);
                if progress.replace(percent) != percent {
                    let _ = self.tx.try_send(Message::Progress(self.serial, percent));
                }
            };
            if let Some(proof) = proof.filter(|_| matches!(req.operation, Operation::Choose { .. }))
            {
                sync::confirm_choice(rem, req, proof, stop, report)
            } else {
                sync::run(rem, req, stop, report)
            }
        };
        let mut result = if matches!(action, Operation::Inspect) {
            let mut answer = run(&mut rem, action)?;
            ensure!(
                registered || answer.heads.is_empty(),
                "unregistered save group"
            );
            if matches!(review, Some(Review::Compare))
                && !answer.heads.is_empty()
                && answer.status != SyncStatus::Current
            {
                answer.status = SyncStatus::Stale;
            }
            if review.is_none() && foreground && answer.status == SyncStatus::Behind {
                run(&mut rem, Operation::Sync)?
            } else {
                answer
            }
        } else {
            rem.checking = false;
            if !registered
                || matches!(
                    self.kind,
                    Kind::Manual | Kind::Play | Kind::Upload | Kind::Batch
                )
            {
                identity.register(&mut rem, group, registered)?;
                registered = true;
            }
            run(&mut rem, action)?
        };
        if foreground && matches!(result.status, SyncStatus::Ahead | SyncStatus::Current) {
            result.base = Some(sync::launch_base(
                group,
                local,
                result.base.as_ref().or(base),
                stop,
            )?);
        }
        if matches!(result.status, SyncStatus::Downloaded | SyncStatus::Deleted) {
            ensure!(!stop.is_cancelled());
            let proof = CommitProof::apply(&result, revision, local.is_some())?;
            if result.status == SyncStatus::Deleted && !output.exists() {
                private_dir(&output)?;
            }
            let owned = crate::run::owned_game(&record.install);
            player.apply_authorized(&output, revision, owned, stop, || self.grant(&proof))?;
        }
        let peers = if matches!(self.kind, Kind::Prefetch | Kind::Manual | Kind::Batch) {
            rem.checking = true;
            rem.last_io.set(Instant::now());
            deadline.set(Instant::now() + Duration::from_secs(2));
            sync::active_devices(&mut rem, group, self.device.id, now_ms()).unwrap_or_default()
        } else {
            Vec::new()
        };
        let local_description = format!(
            "{} · {} · {} B",
            self.device.name,
            if record.last_played > 0 {
                format!(
                    "上次游玩 {}",
                    crate::pages::local_time(Some(record.last_played))
                )
            } else {
                "本机存档".into()
            },
            report.bytes
        );
        Ok(Reply::Checked {
            group,
            result: Box::new(result),
            peers,
            registered,
            local_description,
            local: local.is_some(),
        })
    }
}

fn private_dir(p: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().mode(0o700).create(p)?;
    Ok(())
}

fn reason(e: &anyhow::Error) -> &'static str {
    match e.downcast_ref::<NetworkError>() {
        Some(NetworkError::Password | NetworkError::Vault | NetworkError::Denied) => {
            "请检查连接账户和目录权限"
        }
        Some(NetworkError::Changed) => "连接已更改，请重新选择同步目录",
        Some(NetworkError::Timeout | NetworkError::Cancelled) => "同步超时",
        Some(NetworkError::Certificate) => "同步服务器证书无效",
        Some(_) => "无法访问同步目录",
        None => match wdeck_saves::issue(e) {
            wdeck_saves::SaveIssue::NoSpace => "存储空间不足",
            wdeck_saves::SaveIssue::Busy => "存档正在使用",
            wdeck_saves::SaveIssue::Changed => "本地存档已变化",
            wdeck_saves::SaveIssue::InvalidSnapshot => "同步数据校验失败",
            _ => "未能完成存档同步",
        },
    }
}
