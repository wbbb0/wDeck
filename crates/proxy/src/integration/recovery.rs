//! A single, private, verifiable recovery bundle for each configuration format.
//! Paths are selected from an allowlist and checked again before restoration.
use super::{
    files::{self, Change, Snapshot},
    reject,
    templates::{ENTRY, ENV, PLASMA, SESSION, WRAPPER},
    Paths, RECOVERY,
};
use crate::{
    invalid,
    persist::{decode, lock_settings, read, read_private, write_atomic},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    io,
    path::{Path, PathBuf},
};

const LIMIT: u64 = 2 * 1024 * 1024;
const RECOVER_V2: &str = "proxy-v2-recovery.json";
const PRESERVE_V3: &str = "proxy-v3-before-restore.json";
const FORMAT: u8 = 1;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Hook {
    Environment,
    Plasma,
    Gamescope,
    SteamDesktop,
    SteamWrapper,
}

impl Hook {
    const ALL: [Self; 5] = [
        Self::Environment,
        Self::Plasma,
        Self::Gamescope,
        Self::SteamDesktop,
        Self::SteamWrapper,
    ];

    fn path(self, paths: &Paths) -> PathBuf {
        match self {
            Self::Environment => paths.config.join(ENV),
            Self::Plasma => paths.config.join(PLASMA),
            Self::Gamescope => paths.config.join(SESSION),
            Self::SteamDesktop => paths.data.join(ENTRY),
            Self::SteamWrapper => paths.data.join(WRAPPER),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Fingerprint {
    digest: [u8; 32],
    mode: u32,
}

impl Fingerprint {
    fn new(bytes: &[u8], mode: u32) -> Self {
        Self {
            digest: Sha256::digest(bytes).into(),
            mode,
        }
    }

    fn snapshot(value: &Snapshot) -> Self {
        Self::new(&value.bytes, value.mode)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Payload {
    text: String,
    fingerprint: Fingerprint,
}

impl Payload {
    fn new(bytes: &[u8], mode: u32) -> io::Result<Self> {
        Ok(Self {
            text: str::from_utf8(bytes)
                .map_err(|_| reject(RECOVERY))?
                .to_owned(),
            fingerprint: Fingerprint::new(bytes, mode),
        })
    }

    fn snapshot(value: &Snapshot) -> io::Result<Self> {
        Self::new(&value.bytes, value.mode)
    }

    fn validate(&self) -> io::Result<()> {
        if self.fingerprint.mode > 0o777
            || self.fingerprint != Fingerprint::new(self.text.as_bytes(), self.fingerprint.mode)
        {
            return Err(reject(RECOVERY));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Entry {
    hook: Hook,
    before: Option<Payload>,
    after: Option<Fingerprint>,
}

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Archive {
    format: u8,
    config: Payload,
    hooks: Vec<Entry>,
}

impl Archive {
    fn new(config: &[u8], hooks: Vec<Entry>) -> io::Result<Self> {
        Ok(Self {
            format: FORMAT,
            config: Payload::new(config, 0o600)?,
            hooks,
        })
    }

    fn load(path: &Path, per_network: bool) -> io::Result<Option<Self>> {
        let Some(bytes) = read_private(path, LIMIT)? else {
            return Ok(None);
        };
        let saved: Self = serde_json::from_slice(&bytes).map_err(|_| reject(RECOVERY))?;
        saved.config.validate()?;
        if saved.format != FORMAT
            || decode(saved.config.text.as_bytes())?.is_per_network() != per_network
        {
            return Err(reject(RECOVERY));
        }
        let mut seen = BTreeSet::new();
        for entry in &saved.hooks {
            if !seen.insert(entry.hook) {
                return Err(reject(RECOVERY));
            }
            if let Some(before) = &entry.before {
                before.validate()?;
            }
        }
        Ok(Some(saved))
    }

    fn write(&self, path: &Path) -> io::Result<()> {
        let data = serde_json::to_vec(self).map_err(|_| reject(RECOVERY))?;
        if data.len() as u64 > LIMIT {
            return Err(invalid("代理恢复副本过大，原配置已保留"));
        }
        write_atomic(path, &data, false)
    }
}

pub(super) fn entries(paths: &Paths, changes: &[Change]) -> io::Result<Vec<Entry>> {
    changes
        .iter()
        .map(|change| {
            let hook = Hook::ALL
                .into_iter()
                .find(|hook| hook.path(paths) == change.path)
                .ok_or_else(|| reject(RECOVERY))?;
            Ok(Entry {
                hook,
                before: change
                    .original
                    .as_ref()
                    .map(Payload::snapshot)
                    .transpose()?,
                after: change
                    .contents
                    .as_ref()
                    .map(|bytes| Fingerprint::new(bytes, change.mode)),
            })
        })
        .collect()
}

pub(super) fn capture(path: &Path, config: &[u8], entries: &[Entry]) -> io::Result<()> {
    let backup = path.with_file_name(RECOVER_V2);
    if let Some(saved) = Archive::load(&backup, false)? {
        // Keep the original snapshot across a failed or interrupted first publication.
        if saved.config.text.as_bytes() == config {
            return Ok(());
        }
        return Err(reject("已有不同的旧代理恢复副本，请先移出原副本后重试"));
    }
    Archive::new(config, entries.to_vec())?.write(&backup)
}

pub(crate) fn verify(path: &Path) -> io::Result<()> {
    Archive::load(&path.with_file_name(RECOVER_V2), false)?
        .ok_or_else(|| reject("找不到旧代理恢复副本"))?;
    Ok(())
}

pub(crate) fn restore(path: &Path) -> io::Result<()> {
    restore_with_paths(path, || Paths::current(path))
}

pub(super) fn restore_with_paths(
    path: &Path,
    paths: impl FnOnce() -> io::Result<Paths>,
) -> io::Result<()> {
    let _lock = lock_settings(path)?;
    let old = Archive::load(&path.with_file_name(RECOVER_V2), false)?
        .ok_or_else(|| reject("找不到旧代理恢复副本"))?;
    let present = read(path)?.ok_or_else(|| reject(RECOVERY))?;
    let current = decode(&present)?;
    if current.managed(crate::Scope::System)
        && !decode(old.config.text.as_bytes())?.managed(crate::Scope::System)
    {
        return Err(reject("新版已新增启动集成，请先核对并恢复接管前的启动文件"));
    }
    let per_network = current.is_per_network();
    if !per_network && present != old.config.text.as_bytes() {
        return Err(reject(RECOVERY));
    }
    let retained_path = path.with_file_name(PRESERVE_V3);
    let retained = Archive::load(&retained_path, true)?;
    if retained
        .as_ref()
        .is_some_and(|backup| per_network && backup.config.text.as_bytes() != present)
    {
        return Err(reject("已有不同的新版代理恢复副本，请先移出原副本后重试"));
    }
    let paths = if old.hooks.is_empty() {
        None
    } else {
        Some(paths()?)
    };
    let (changes, records) = if let Some(paths) = &paths {
        restore_hooks(paths, &old.hooks, !per_network || retained.is_some())?
    } else {
        (Vec::new(), Vec::new())
    };
    if per_network && retained.is_none() {
        Archive::new(&present, records)?.write(&retained_path)?;
    }
    let commit = || {
        if read(path)?.as_deref() != Some(present.as_slice()) {
            return Err(reject(RECOVERY));
        }
        if per_network {
            write_atomic(path, old.config.text.as_bytes(), true)?;
        }
        Ok(())
    };
    if let Some(paths) = paths {
        files::transaction(
            &paths.home,
            &paths.config.join("wdeck/proxy-backups"),
            changes,
            commit,
        )
    } else {
        commit()
    }
}

pub(super) fn restore_hooks(
    paths: &Paths,
    entries: &[Entry],
    accept_restored: bool,
) -> io::Result<(Vec<Change>, Vec<Entry>)> {
    let mut changes = Vec::new();
    let mut records = Vec::new();
    for entry in entries {
        let path = entry.hook.path(paths);
        let actual = files::read(&paths.home, &path)?;
        let stamp = actual.as_ref().map(Fingerprint::snapshot);
        let restored = entry.before.as_ref().map(|data| data.fingerprint.clone());
        if stamp == restored && accept_restored {
            // The migration may not have installed this hook, or recovery already restored it.
            continue;
        }
        if stamp != entry.after {
            return Err(reject("启动文件已变动，请核对恢复副本和当前文件"));
        }
        records.push(Entry {
            hook: entry.hook,
            before: actual.as_ref().map(Payload::snapshot).transpose()?,
            after: restored,
        });
        changes.push(Change {
            path,
            original: actual,
            contents: entry
                .before
                .as_ref()
                .map(|data| data.text.as_bytes().to_vec()),
            mode: entry
                .before
                .as_ref()
                .map_or(0o600, |data| data.fingerprint.mode),
            backup: None,
        });
    }
    Ok((changes, records))
}
