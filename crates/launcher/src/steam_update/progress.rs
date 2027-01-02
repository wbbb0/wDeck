//! Best-effort display hints only. A log line cannot authorize a restart,
//! declare a particular build installed or establish process ownership.
use super::{Channel, SteamClientLease, SteamRoot};
use crate::regular_file;
use std::{
    fs::Metadata,
    io::{Read, Seek, SeekFrom},
    path::PathBuf,
};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    Checking,
    Downloading(Option<u8>),
    Pending,
    Installing,
    Verifying,
    Restarting,
    Ready,
    Failed,
}

const MAX_READ: u64 = 32 * 1024;

#[cfg(unix)]
fn identity(meta: &Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

#[cfg(not(unix))]
fn identity(_: &Metadata) -> (u64, u64) {
    (0, 0)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Watch {
    path: PathBuf,
    root: SteamRoot,
    generation: Uuid,
    pid: Option<u32>,
    file: Option<(u64, u64)>,
    offset: u64,
    modified: Option<std::time::SystemTime>,
    skip_partial: bool,
    conflict: bool,
    pub(super) request: Option<Channel>,
    pub(super) installed: Option<u64>,
    pub(super) pending: Option<u64>,
}

impl Watch {
    /// The launcher snapshots the log immediately before spawning the actual
    /// bootstrap, including each exit-code-42 replacement.
    pub(crate) fn before_spawn(root: &SteamRoot, generation: Uuid) -> Self {
        let path = root.path().join("logs/bootstrap_log.txt");
        let conflict = !std::fs::symlink_metadata(&path)
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
        let mut watch = Self {
            path,
            root: root.clone(),
            generation,
            pid: None,
            file: None,
            offset: 0,
            modified: None,
            skip_partial: false,
            conflict,
            request: None,
            installed: None,
            pending: None,
        };
        if let Ok(mut f) = regular_file(&watch.path) {
            if let Ok(meta) = f.metadata() {
                watch.file = Some(identity(&meta));
                watch.conflict = false;
                watch.offset = meta.len();
                watch.modified = meta.modified().ok();
                let mut last = [0];
                if watch.offset > 0 {
                    watch.skip_partial = f.seek(SeekFrom::Start(watch.offset - 1)).is_err()
                        || f.read_exact(&mut last).is_err()
                        || last[0] != b'\n';
                }
            }
        }
        watch
    }

    pub(crate) fn spawned(&mut self, pid: u32) {
        self.pid = Some(pid);
    }

    pub(super) fn has_request(&self) -> bool {
        self.request.is_some() || self.conflict
    }

    /// Keep a concrete pending version through quiet periods. This does not
    /// replace a fresh local read or the live lease and activity checks.
    pub fn has_pending_version(&self) -> bool {
        self.pending.is_some() && !self.conflict
    }

    pub(super) fn matches(&self, lease: &SteamClientLease) -> bool {
        !self.conflict
            && self.generation == lease.generation
            && self.root == lease.root
            && (crate::gamescope_x86() || self.pid == Some(lease.client.pid))
            && self.unchanged()
    }

    fn unchanged(&self) -> bool {
        // A diagnostic unrelated to the updater may follow the last event.
        // Re-read only the bounded suffix. A new event, replacement or
        // incomplete line requires a fresh observation, including at close.
        let mut current = self.clone();
        if current.poll().is_some() || current.conflict {
            return false;
        }
        std::fs::symlink_metadata(&current.path).is_ok_and(|m| {
            m.is_file()
                && Some(identity(&m)) == current.file
                && m.len() == current.offset
                && m.modified().ok() == current.modified
        })
    }

    fn observe(&mut self, message: &str) {
        let (name, skipped) = if let Some(url) = message.strip_prefix("Downloading manifest: ") {
            let name = url.strip_prefix('/').or_else(|| {
                let (host, name) = url.strip_prefix("https://")?.split_once('/')?;
                (host.ends_with(".steamstatic.com")
                    && host
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-'))
                .then_some(name)
            });
            (name.unwrap_or(""), None)
        } else if message.starts_with("Download skipped: /steam_client_") {
            let record = &message["Download skipped: /".len()..];
            let Some((name, values)) = record.split_once(" version ") else {
                self.conflict = true;
                return;
            };
            (name, Some(values))
        } else {
            return;
        };
        let Some(channel) = Channel::from_manifest(name) else {
            self.conflict = true;
            return;
        };
        if self.request.is_some_and(|old| old != channel) {
            self.conflict = true;
        }
        self.request = Some(channel);
        if let Some(values) = skipped {
            let Some((target, installed, pending)) = versions(values) else {
                self.conflict = true;
                return;
            };
            if self.installed.is_some_and(|old| old != installed) || installed == 0 {
                self.conflict = true;
            }
            self.installed = Some(installed);
            if pending == target && pending > installed {
                self.pending = Some(pending);
            }
        }
    }

    /// Call from a worker while this request is being observed. Only yield the
    /// newest complete event in the appended bytes. Tolerate rotation and
    /// truncation. An incomplete last line is re-read on the next poll.
    pub fn poll(&mut self) -> Option<Phase> {
        let mut file = regular_file(&self.path).ok()?;
        let meta = file.metadata().ok()?;
        let id = identity(&meta);
        if self.file != Some(id) || meta.len() < self.offset {
            self.conflict |= self.file.is_some();
            self.file = Some(id);
            self.offset = 0;
            self.skip_partial = false;
        }
        if self.offset == meta.len() {
            if self.modified.is_some() && meta.modified().ok() != self.modified {
                self.conflict = true;
            }
            return None;
        }
        self.modified = meta.modified().ok();
        if meta.len() - self.offset > MAX_READ {
            self.conflict = true;
            self.offset = meta.len() - MAX_READ;
            self.skip_partial = true;
        }
        file.seek(SeekFrom::Start(self.offset)).ok()?;
        let mut bytes = Vec::new();
        file.take(meta.len() - self.offset)
            .read_to_end(&mut bytes)
            .ok()?;
        let last = bytes.iter().rposition(|b| *b == b'\n')?;
        self.offset += (last + 1) as u64;
        let mut lines = bytes[..last].split(|b| *b == b'\n');
        if std::mem::take(&mut self.skip_partial) {
            lines.next();
        }
        let mut newest = None;
        for line in lines {
            let Some(msg) = std::str::from_utf8(line)
                .ok()
                .and_then(|s| message(s.trim_end()))
            else {
                continue;
            };
            if let Some(next) = phase(msg) {
                newest = Some(next);
                // A second, unversioned pending hint cannot extend an older
                // versioned offer. Only the matching record below can set it.
                self.pending = None;
                if matches!(next, Phase::Installing | Phase::Restarting) {
                    self.installed = None;
                }
            }
            self.observe(msg);
        }
        newest
    }
}

fn versions(values: &str) -> Option<(u64, u64, u64)> {
    let (target, rest) = values.split_once(", installed version ")?;
    let (installed, pending) = rest.split_once(", existing pending version ")?;
    let number = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| s.parse().ok())
            .flatten()
    };
    Some((number(target)?, number(installed)?, number(pending)?))
}

fn percent(text: &str) -> Option<u8> {
    fn kib(text: &str) -> Option<u64> {
        if !text.bytes().all(|b| b.is_ascii_digit() || b == b',') {
            return None;
        }
        text.replace(',', "").parse().ok()
    }
    let (done, total) = text
        .strip_prefix("Downloading update (")?
        .split_once(" KB)")?
        .0
        .split_once(" of ")?;
    let (done, total) = (kib(done)?, kib(total)?);
    if total == 0 || done > total {
        return None;
    }
    Some((u128::from(done) * 100 / u128::from(total)) as u8)
}

fn message(line: &str) -> Option<&str> {
    let (timestamp, message) = line.strip_prefix('[')?.split_once("] ")?;
    if timestamp.len() != 19 || timestamp.as_bytes()[10] != b' ' {
        return None;
    }
    Some(
        message
            .strip_prefix("Set status message: ")
            .unwrap_or(message),
    )
}

fn phase(msg: &str) -> Option<Phase> {
    if msg.starts_with("Startup - updater built")
        || msg.starts_with("Checking for ")
        || msg.starts_with("Downloading manifest:")
    {
        Some(Phase::Checking)
    } else if msg.starts_with("Downloading update") {
        Some(Phase::Downloading(percent(msg)))
    } else if msg.starts_with("Update ready to apply") {
        Some(Phase::Pending)
    } else if msg.starts_with("Found pending update")
        || msg.starts_with("Extracting package")
        || msg.starts_with("Installing update")
    {
        // On startup, "Found pending update" precedes extraction and
        // installation. The user is not being asked to restart the client.
        Some(Phase::Installing)
    } else if msg.starts_with("Verifying installation")
        || msg.starts_with("Verifying all executable checksums")
    {
        Some(Phase::Verifying)
    } else if msg.starts_with("Restarting Steam") || msg.starts_with("Update complete, launching") {
        Some(Phase::Restarting)
    } else if msg.starts_with("Verification complete") || msg.starts_with("No updates required") {
        Some(Phase::Ready)
    } else if msg.starts_with("Download skipped: /steam_client_") {
        let (target, installed, pending) = versions(msg.split_once(" version ")?.1)?;
        if pending == target && pending > installed {
            Some(Phase::Pending)
        } else {
            Some(Phase::Ready)
        }
    } else if msg.starts_with("Fatal error:")
        || msg.starts_with("Update failed")
        || msg.starts_with("Failed to apply update")
        || msg.starts_with("Error: Download failed")
    {
        Some(Phase::Failed)
    } else {
        None
    }
}
