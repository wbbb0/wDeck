//! Local Steam install activity and its underlying filesystem evidence.
#[cfg(test)]
mod tests;
use crate::{
    app_id, appinfo,
    catalogue::{library_index, scan_manifests},
    LauncherError, Result,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SteamPresenceKind {
    Installed,
    Working,
    Absent,
    Unknown,
}

#[derive(Clone, Debug)]
pub struct SteamProduct {
    pub name: Option<String>,
    pub game: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Stamp {
    device: u64,
    inode: u64,
    size: u64,
    times: [i64; 4],
}

impl From<&fs::Metadata> for Stamp {
    fn from(m: &fs::Metadata) -> Self {
        Self {
            device: m.dev(),
            inode: m.ino(),
            size: m.len(),
            times: [m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec()],
        }
    }
}

impl Stamp {
    fn of(path: &Path) -> io::Result<Option<Self>> {
        match fs::symlink_metadata(path) {
            Ok(m) if m.is_file() || m.is_dir() => Ok(Some(Self::from(&m))),
            Ok(_) => Err(io::Error::from(io::ErrorKind::InvalidData)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}

#[derive(Clone, Debug)]
pub struct SteamPresence {
    pub root: PathBuf,
    pub libraries: Vec<PathBuf>,
    pub products: BTreeMap<u32, SteamProduct>,
    pub observed: Instant,
    current: BTreeMap<u32, SteamPresenceKind>,
    checked: BTreeSet<u32>,
    complete: bool,
    watches: Vec<(PathBuf, Option<Stamp>)>,
}

impl SteamPresence {
    pub fn scan(root: &Path, wanted: &BTreeSet<u32>) -> Result<Self> {
        Self::read(root, wanted, false)
    }

    /// Obtain short-lived evidence for a single URI without parsing other apps' manifests.
    pub fn for_app(root: &Path, app: u32) -> Result<Self> {
        Self::read(root, &BTreeSet::from([app]), true)
    }

    fn read(root: &Path, wanted: &BTreeSet<u32>, targeted: bool) -> Result<Self> {
        let root = root
            .canonicalize()
            .map_err(|_| LauncherError::SteamUnavailable)?;
        let mut watches = Vec::new();
        let mut complete = watch(&mut watches, &root)
            && watch(&mut watches, &root.join("steamapps/libraryfolders.vdf"))
            && watch(&mut watches, &root.join("config/libraryfolders.vdf"));
        let mut current = BTreeMap::new();
        let mut libraries = Vec::new();
        let data = library_index(&root);
        let index = data
            .as_ref()
            .and_then(|data| data.get("libraryfolders")?.map());
        let mut paths = Vec::new();
        match index {
            Some(index) => {
                for (key, entry) in index
                    .iter()
                    .filter(|(key, _)| !key.is_empty() && key.bytes().all(|b| b.is_ascii_digit()))
                {
                    if paths.len() == 64 {
                        complete = false;
                        break;
                    }
                    let Some(entry) = entry.map() else {
                        complete = false;
                        continue;
                    };
                    let Some(path) = entry
                        .get("path")
                        .and_then(|value| value.text())
                        .map(PathBuf::from)
                        .filter(|path| path.is_absolute())
                    else {
                        complete = false;
                        continue;
                    };
                    if path
                        .components()
                        .any(|c| c == std::path::Component::ParentDir)
                        || path.canonicalize().as_deref().ok() != Some(&path)
                    {
                        complete = false;
                    }
                    if key == "0" && path != root {
                        complete = false;
                    }
                    paths.push(path);
                    let Some(apps) = entry.get("apps").and_then(|apps| apps.map()) else {
                        complete = false;
                        continue;
                    };
                    if apps.len() > 20_000 {
                        complete = false;
                        continue;
                    }
                    for key in apps.keys() {
                        if let Ok(id) = app_id(key) {
                            if wanted.contains(&id) {
                                current.insert(id, SteamPresenceKind::Unknown);
                            }
                        } else {
                            complete = false;
                        }
                    }
                }
                complete &= !paths.is_empty();
            }
            None => complete = false,
        }
        if !paths.contains(&root) {
            paths.push(root.clone());
        }
        paths.sort_unstable();
        paths.dedup();
        let mut downloading = BTreeSet::new();
        let mut malformed = BTreeSet::new();
        for path in paths {
            complete &= watch(&mut watches, &path);
            let steamapps = path.join("steamapps");
            complete &= steamapps.is_dir() && watch(&mut watches, &steamapps);
            let folder = steamapps.join("downloading");
            complete &= watch(&mut watches, &folder);
            if targeted {
                for id in wanted {
                    let path = folder.join(id.to_string());
                    complete &= watch(&mut watches, &path);
                    match fs::symlink_metadata(path) {
                        Ok(_) => {
                            downloading.insert(*id);
                        }
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(_) => {
                            malformed.insert(*id);
                            complete = false;
                        }
                    }
                }
            } else {
                match fs::read_dir(&folder) {
                    Ok(entries) => {
                        for (i, entry) in entries.enumerate() {
                            if i == 8_192 {
                                complete = false;
                                break;
                            }
                            match entry {
                                Ok(entry) => {
                                    if let Some(id) = entry
                                        .file_name()
                                        .to_str()
                                        .and_then(|id| app_id(id).ok())
                                        .filter(|id| wanted.contains(id))
                                    {
                                        downloading.insert(id);
                                    }
                                }
                                Err(_) => complete = false,
                            }
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(_) => complete = false,
                }
            }
            libraries.push(path);
        }
        let manifests = if targeted {
            let mut manifests = Vec::new();
            for library in &libraries {
                for app in wanted {
                    let path = library
                        .join("steamapps")
                        .join(format!("appmanifest_{app}.acf"));
                    complete &= watch(&mut watches, &path);
                    match fs::symlink_metadata(&path) {
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Ok(file) if file.is_file() => {
                            match crate::catalogue::manifest(&path, library, *app) {
                                Some(manifest) => manifests.push(manifest),
                                None => {
                                    malformed.insert(*app);
                                }
                            }
                        }
                        _ => {
                            malformed.insert(*app);
                        }
                    }
                }
            }
            manifests
        } else {
            let snapshot = scan_manifests(&root)?;
            complete &= snapshot.complete;
            snapshot.entries
        };
        let mut seen = BTreeSet::new();
        for manifest in manifests {
            let id = manifest.id;
            if !wanted.contains(&id) {
                continue;
            }
            if !seen.insert(id) || malformed.contains(&id) {
                current.insert(id, SteamPresenceKind::Unknown);
                continue;
            }
            let state = if manifest.update_activity() || manifest.update_required() {
                SteamPresenceKind::Working
            } else if manifest.installation().is_some() {
                SteamPresenceKind::Installed
            } else {
                SteamPresenceKind::Working
            };
            current.insert(id, state);
        }
        for id in downloading {
            if current.get(&id) == Some(&SteamPresenceKind::Installed) || seen.contains(&id) {
                current.insert(id, SteamPresenceKind::Unknown);
            } else {
                current.insert(id, SteamPresenceKind::Working);
            }
        }
        current.extend(
            malformed
                .into_iter()
                .map(|app| (app, SteamPresenceKind::Unknown)),
        );
        let observed = Instant::now();
        complete &= unchanged(&watches);
        Ok(Self {
            root,
            libraries,
            products: BTreeMap::new(),
            current,
            checked: wanted.clone(),
            complete,
            watches,
            observed,
        })
    }

    pub fn products(&mut self, candidates: &BTreeSet<u32>) {
        self.products = Self::read_products(&self.root, candidates);
    }

    pub fn read_products(root: &Path, candidates: &BTreeSet<u32>) -> BTreeMap<u32, SteamProduct> {
        appinfo::read_info_limited(
            root,
            candidates,
            96 * 1024 * 1024,
            Instant::now() + Duration::from_millis(750),
        )
        .into_iter()
        .map(|(id, info)| {
            (
                id,
                SteamProduct {
                    name: info.name,
                    game: info.kind != appinfo::Kind::Other,
                },
            )
        })
        .collect()
    }

    pub fn state(&self, id: u32) -> SteamPresenceKind {
        self.current
            .get(&id)
            .copied()
            .unwrap_or(if self.complete && self.checked.contains(&id) {
                SteamPresenceKind::Absent
            } else {
                SteamPresenceKind::Unknown
            })
    }

    pub fn complete(&self) -> bool {
        self.complete
    }

    pub fn verify_installed(&self, id: u32, deadline: Instant) -> Result<()> {
        if self.state(id) != SteamPresenceKind::Installed || !self.fresh(deadline) {
            return Err(LauncherError::SteamLibraryChanged);
        }
        Ok(())
    }

    fn fresh(&self, deadline: Instant) -> bool {
        Instant::now() < deadline
            && self.watches.iter().all(|(path, stamp)| {
                Instant::now() < deadline && Stamp::of(path).ok().as_ref() == Some(stamp)
            })
    }

    pub fn verify_absent(&self, id: u32, deadline: Instant) -> Result<()> {
        if self.state(id) != SteamPresenceKind::Absent || !self.fresh(deadline) {
            return Err(LauncherError::SteamActivityUnknown);
        }
        for library in &self.libraries {
            let dir = library.join("steamapps");
            let manifest = dir.join(format!("appmanifest_{id}.acf"));
            let download = dir.join("downloading").join(id.to_string());
            for path in [manifest, download] {
                if Instant::now() >= deadline || !matches!(Stamp::of(&path), Ok(None)) {
                    return Err(LauncherError::SteamActivityUnknown);
                }
            }
        }
        Ok(())
    }
}

pub(crate) fn unchanged(watches: &[(PathBuf, Option<Stamp>)]) -> bool {
    watches
        .iter()
        .all(|(path, stamp)| Stamp::of(path).ok().as_ref() == Some(stamp))
}

fn watch(watches: &mut Vec<(PathBuf, Option<Stamp>)>, path: &Path) -> bool {
    let Ok(stamp) = Stamp::of(path) else {
        return false;
    };
    watches.push((path.to_owned(), stamp));
    true
}
