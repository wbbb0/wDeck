//! Best-effort display hints only. A log line cannot authorize a restart,
//! declare a particular build installed or establish process ownership.
use crate::{catalogue::steam_root, gamescope_x86, regular_file, steam_paths::discover_at};
use std::{
    fs::Metadata,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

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

#[derive(Debug)]
pub struct Watch {
    path: Option<PathBuf>,
    file: Option<(u64, u64)>,
    offset: u64,
    skip_partial: bool,
}

impl Watch {
    /// Snapshot the end before starting the client. Never replay a previous
    /// session's diagnostics, retain paths from log lines or copy them to UI.
    pub fn start(home: &Path) -> Self {
        let path = if gamescope_x86() {
            discover_at(home)
                .state
                .ready()
                .map(|root| root.path().join("logs/bootstrap_log.txt"))
        } else {
            steam_root(home).map(|root| root.join("logs/bootstrap_log.txt"))
        };
        let mut watch = Self {
            path,
            file: None,
            offset: 0,
            skip_partial: false,
        };
        if let Some(mut f) = watch.path.as_ref().and_then(|path| regular_file(path).ok()) {
            if let Ok(meta) = f.metadata() {
                watch.file = Some(identity(&meta));
                watch.offset = meta.len();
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

    /// Call from a worker while this request is being observed. Only yield the
    /// newest complete event in the appended bytes. Tolerate rotation and
    /// truncation. An incomplete last line is re-read on the next poll.
    pub fn poll(&mut self) -> Option<Phase> {
        let mut file = regular_file(self.path.as_ref()?).ok()?;
        let meta = file.metadata().ok()?;
        let id = identity(&meta);
        if self.file != Some(id) || meta.len() < self.offset {
            self.file = Some(id);
            self.offset = 0;
            self.skip_partial = false;
        }
        if self.offset == meta.len() {
            return None;
        }
        if meta.len() - self.offset > MAX_READ {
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
        lines
            .rev()
            .find_map(|line| phase(std::str::from_utf8(line).ok()?.trim_end()))
    }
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

fn phase(line: &str) -> Option<Phase> {
    let (timestamp, message) = line.strip_prefix('[')?.split_once("] ")?;
    if timestamp.len() != 19 || timestamp.as_bytes()[10] != b' ' {
        return None;
    }
    let msg = message
        .strip_prefix("Set status message: ")
        .unwrap_or(message);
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
        match msg
            .rsplit_once("existing pending version ")?
            .1
            .parse::<u64>()
            .ok()?
        {
            0 => Some(Phase::Ready),
            _ => Some(Phase::Pending),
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
