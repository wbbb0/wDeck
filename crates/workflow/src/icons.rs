//! Extra reads own no transfer checkpoints or publication rights. The only
//! input retained after a network read is an anonymous private tmpfs file.
mod feedback;
#[cfg(test)]
mod tests;
use super::*;
use crate::entry::Probe;
use crate::local_worker::PreviewFile;
use std::fs::File;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use wdeck_metadata::{MetadataError, PeLimit};
use wdeck_protocol::{NetworkProtocol, RemoteSource};
use wdeck_remote::{Client, LoginRevision, PreviewError, EXE_PREVIEW_LIMIT};

const DRAFT_LIMIT: u64 = 32 * 1024 * 1024;

#[derive(Clone, Default)]
pub(crate) struct Draft {
    pub early: Option<Arc<Early>>,
    pub waiting: Option<&'static str>,
    pub limit: Option<Limit>,
    pub notice: u64,
    pub request: u64,
    pub followup: bool,
    pub rebind: bool,
    pub terminal: Option<Arc<Rejection>>,
    pub review: bool,
    pub frame: Option<Cancellation>,
    pub cancel: Option<Cancellation>,
    pub sizes: BTreeMap<PathBuf, u64>,
    spent: Arc<AtomicU64>,
    // Reuse at most two complete network receipts in this draft. The
    // cumulative byte allowance survives retries and entry changes.
    recent: Vec<Arc<Early>>,
    seen: BTreeSet<(u32, u32, [u8; 32])>,
    // Matching a previous selection reuses the result only after a worker
    // has compared the complete set of bytes which determined that result.
    previous: VecDeque<(PathBuf, model::PeInspection)>,
}

pub(crate) struct Rejection {
    pub error: MetadataError,
    pub binding: wdeck_metadata::PeBinding,
}

#[derive(Clone, Copy)]
pub(crate) enum Limit {
    Network(u64, u64),
    Pe(PeLimit),
}

impl Draft {
    pub fn remember(&mut self, pe: &wdeck_metadata::PeEvidence) -> bool {
        let mut fresh = false;
        for frame in pe.icon_groups.iter().flat_map(|g| &g.frames) {
            if self.seen.len() == 256 {
                break;
            }
            fresh |= self.seen.insert((frame.width, frame.height, frame.pixels));
        }
        fresh
    }

    pub fn previous(&self, entry: Option<&Path>) -> Option<model::PeInspection> {
        self.previous
            .iter()
            .find(|(path, _)| Some(path.as_path()) == entry)
            .map(|(_, pe)| pe.clone())
    }

    pub fn leave(&mut self, entry: Option<&Path>, pe: Option<model::PeInspection>) {
        if let (Some(entry), Some(pe)) = (entry, pe) {
            self.previous.retain(|(path, _)| path != entry);
            self.previous.push_front((entry.to_owned(), pe));
            self.previous.truncate(2);
        }
        self.reset();
    }

    pub fn reset(&mut self) {
        if let Some(token) = self.cancel.take() {
            token.cancel();
        }
        if let Some(source) = self.early.take() {
            if source.cached() {
                self.recent.retain(|old| !Arc::ptr_eq(old, &source));
                if self.recent.len() == 2 {
                    self.recent.remove(0);
                }
                self.recent.push(source);
            } else {
                source.cancel.cancel();
            }
        }
        self.waiting = None;
        self.notice = 0;
        self.request = 0;
        self.limit = None;
        self.followup = false;
        self.rebind = false;
        self.terminal = None;
        if let Some(token) = self.frame.take() {
            token.cancel();
        }
    }

    pub fn retire(&mut self) {
        self.reset();
        self.recent.clear();
        self.sizes.clear();
        self.seen.clear();
        self.previous.clear();
    }

    pub fn check_size(&mut self, entry: &Path) {
        if self
            .recent
            .iter()
            .any(|old| old.entry == entry && old.cached())
        {
            return;
        }
        let Some(&size) = self.sizes.get(entry) else {
            return;
        };
        let cap =
            EXE_PREVIEW_LIMIT.min(DRAFT_LIMIT.saturating_sub(self.spent.load(Ordering::Relaxed)));
        if size > cap && self.early.is_none() && self.waiting.is_none() {
            self.limit = Some(Limit::Network(size, cap));
            self.waiting = Some("超出网络预读上限，等待下载完成");
        }
    }
}

pub(crate) struct Early {
    entry: PathBuf,
    cancel: Cancellation,
    input: Input,
}

enum Input {
    Local {
        path: PathBuf,
        directory: bool,
        protected: Vec<PathBuf>,
        origin: OnceLock<storage::RootIdentity>,
    },
    Remote {
        source: RemoteSource,
        client: Client,
        login: LoginRevision,
        spent: Arc<AtomicU64>,
        file: OnceLock<PreviewFile>,
    },
}

impl Early {
    pub fn current(&self) -> bool {
        !self.cancel.is_cancelled()
            && match &self.input {
                Input::Local { .. } => true,
                Input::Remote {
                    client,
                    login,
                    source,
                    ..
                } => client.login_is_current(login) && client.matches(&source.location),
            }
    }

    fn cached(&self) -> bool {
        matches!(&self.input, Input::Remote{file,..} if file.get().is_some()) && self.current()
    }

    pub fn open(&self) -> Result<File> {
        ensure!(self.current(), MetadataError::LocalFileUnavailable);
        storage::portable_path_key(&self.entry, storage::Limits::default().depth)?;
        match &self.input {
            Input::Local {
                path,
                directory,
                protected,
                origin,
            } => {
                let root = if *directory {
                    path.as_path()
                } else {
                    ensure!(Some(self.entry.as_os_str()) == path.file_name());
                    path.parent().ok_or(MetadataError::LocalFileUnavailable)?
                };
                if origin.get().is_none() {
                    let _ = origin.set(storage::RootIdentity::capture(root)?);
                }
                storage::check_disjoint(std::slice::from_ref(path), protected, &self.cancel)?;
                storage::open_installed_entry(root, origin.get().unwrap(), &root.join(&self.entry))
            }
            Input::Remote {
                client,
                login,
                source,
                spent,
                file,
            } => {
                if file.get().is_none() {
                    let path = remote_entry(source, &self.entry)?;
                    let limit = DRAFT_LIMIT
                        .saturating_sub(spent.load(Ordering::Relaxed))
                        .min(EXE_PREVIEW_LIMIT);
                    ensure!(limit > 0);
                    let deadline = Instant::now() + Duration::from_secs(5);
                    let received = PreviewFile::receive(limit, |dest| {
                        let mut writer = Budget {
                            file: dest,
                            spent,
                            left: limit,
                        };
                        client
                            .preview_file(
                                &path,
                                login,
                                limit,
                                deadline,
                                &|| !self.current(),
                                &mut writer,
                            )
                            .map_err(|error| match error {
                                PreviewError::TooLarge { size, limit } => Wait::Limit(size, limit),
                                PreviewError::Timeout => Wait::Timeout,
                                PreviewError::UnknownSize => Wait::Unknown,
                                _ => Wait::Unavailable,
                            })?;
                        ensure!(self.current() && Instant::now() <= deadline, Wait::Timeout);
                        Ok(())
                    })?;
                    ensure!(file.set(received).is_ok());
                }
                Ok(file.get().unwrap().file.try_clone()?)
            }
        }
    }
}

fn remote_entry(source: &RemoteSource, entry: &Path) -> Result<Vec<String>> {
    storage::portable_path_key(entry, storage::Limits::default().depth)?;
    let mut parts = source.location.parts.clone();
    if source.directory {
        for component in entry {
            parts.push(
                component
                    .to_str()
                    .ok_or(MetadataError::InvalidRequest)?
                    .into(),
            );
        }
    } else {
        ensure!(entry.to_str() == parts.last().map(String::as_str));
    }
    wdeck_remote::check_parts(&parts)?;
    Ok(parts)
}

struct Budget<'a> {
    file: &'a mut File,
    spent: &'a AtomicU64,
    left: u64,
}

impl Write for Budget<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() as u64 > self.left {
            return Err(std::io::ErrorKind::FileTooLarge.into());
        }
        let n = self.file.write(bytes)?;
        self.spent.fetch_add(n as u64, Ordering::Relaxed);
        self.left -= n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

#[derive(Debug)]
pub(crate) enum Wait {
    Limit(u64, u64),
    Timeout,
    Unknown,
    Unavailable,
}

impl std::fmt::Display for Wait {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("waiting for the selected file")
    }
}
impl std::error::Error for Wait {}

impl Task {
    /// Only a fresh selection acknowledges a changed executable. Retrying a
    /// decoder or changing tabs must not implicitly confirm that replacement.
    pub fn entry_needs_review(&self) -> bool {
        self.icons.review || matches!(self.retained_entry_check(), Some(model::EntryCheck::Pick))
    }

    pub(crate) fn clear_icon_frames(&mut self) {
        self.editor.images.retain(|id, _| !id.starts_with("exe|"));
        self.editor.failed.retain(|id| !id.starts_with("exe|"));
        if let Some(token) = self.icons.frame.take() {
            token.cancel();
        }
        if self
            .pending_meta
            .as_ref()
            .and_then(|p| p.artwork.as_ref())
            .is_some_and(|a| matches!(a.source, ImageSource::PeIcon { .. }))
        {
            self.pending_meta = None;
            self.editor.loading = None;
        }
    }

    /// Once the real transfer owns this source, cancel any extra network
    /// stream. A complete anonymous copy already being decoded may finish.
    pub(super) fn yield_to_download(&mut self) {
        if self.icons.early.as_ref().is_some_and(
            |early| matches!(&early.input, Input::Remote {file,..} if file.get().is_none()),
        ) {
            self.icons.reset();
            self.probe = Probe::Idle;
            self.check_icon_size();
            self.icons.waiting.get_or_insert("等待启动文件下载完成");
            self.bump();
        }
    }
}

impl Workflow {
    pub fn set_foreground_import(&mut self, key: Option<&str>) {
        if self.foreground_import.as_deref() != key {
            if let Some(old) = self
                .foreground_import
                .as_ref()
                .and_then(|old| self.tasks.get_mut(old))
            {
                old.icons.notice = 0;
            }
            self.foreground_import = key.map(str::to_owned);
            self.inspect_next();
        }
    }

    pub fn cancel_icon(&mut self, key: &str) {
        if let Some(task) = self.tasks.get_mut(key) {
            task.clear_icon_frames();
            task.icons.retire();
            if task.runner == Runner::Proton {
                task.probe = Probe::Idle;
                task.pe = None;
            }
        }
    }

    pub(super) fn revoke_early_icons(&mut self, connection: Option<&str>) {
        for task in self.tasks.values_mut() {
            let relevant = match connection {
                Some(key) => task.remote.as_ref().is_some_and(|s| s.location.key == key),
                None => task.remote.is_none(),
            };
            if relevant {
                task.icons.recent.clear();
                task.icons.previous.clear();
                if task.icons.early.is_some() {
                    task.reset_probe();
                    task.icons.retire();
                    task.icons.waiting = Some("来源授权已更新，等待正式文件");
                    task.bump();
                }
            }
        }
    }

    pub(super) fn early_icon(&self, key: &str) -> Option<Arc<Early>> {
        let task = &self.tasks[key];
        if !task.editing_during_prepare()
            || task.mode == Some(ImportMode::ExtractRar)
            || task.icons.waiting.is_some()
            || !task.can_inspect_pe()
        {
            return None;
        }
        let entry = task.entry.clone()?;
        let input = if let Some(remote) = &task.remote {
            if self.network.active.as_ref().is_some_and(|a| a.key == key)
                || self.network.credentials.contains_key(key)
            {
                return None;
            }
            let info = self.network.connections.iter().find(|info| {
                info.can_import(&remote.location)
                    && matches!(
                        info.endpoint.protocol,
                        NetworkProtocol::Smb { .. } | NetworkProtocol::WebDav
                    )
            })?;
            if let Some(previous) = task.icons.recent.iter().find(|cached| {
                cached.entry == entry
                    && cached.cached()
                    && matches!(&cached.input, Input::Remote {source,..} if source == remote)
            }) {
                return Some(previous.clone());
            }
            let client = self.network.pool.access(info);
            if !client.matches(&remote.location)
                || task.icons.spent.load(Ordering::Relaxed) >= DRAFT_LIMIT
            {
                return None;
            }
            Input::Remote {
                source: remote.clone(),
                login: client.login_revision(),
                client,
                spent: task.icons.spent.clone(),
                file: OnceLock::new(),
            }
        } else {
            if !self.source_protection_complete {
                return None;
            }
            Input::Local {
                path: task.source.clone()?,
                directory: task.source_directory?,
                protected: self.protected_for(key),
                origin: OnceLock::new(),
            }
        };
        Some(Arc::new(Early {
            entry,
            cancel: Cancellation::default(),
            input,
        }))
    }
}

// The actor only writes a path on selection changes. File workers never
// block the actor on I/O, and never read a live Task or a page.
#[derive(Clone, Default)]
pub(crate) struct Preferred(Arc<Mutex<Option<PathBuf>>>);

impl Preferred {
    pub fn select(&self, entry: Option<&Path>) {
        let mut current = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if current.as_deref() != entry {
            *current = entry.map(Path::to_owned);
        }
    }

    pub fn selected(&self, path: &Path) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).as_deref() == Some(path)
    }

    pub fn changed(&self, last: &mut Option<PathBuf>) -> bool {
        let current = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if *current == *last {
            return false;
        }
        last.clone_from(&current);
        true
    }
}
