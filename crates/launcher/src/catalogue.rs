use crate::{app_id, appinfo, kv, read_bounded, LauncherError, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Component, Path, PathBuf},
};

const FULLY_INSTALLED: u32 = 4;
const INVALID_INSTALL_FLAGS: u32 = 1 | 8 | 16 | 32 | 128 | 2048;
const UPDATE_ACTIVITY_FLAGS: u32 = 256
    | 512
    | 1024
    | 4096
    | 65_536
    | 131_072
    | 262_144
    | 524_288
    | 1_048_576
    | 2_097_152
    | 4_194_304
    | 8_388_608;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SteamLibrary {
    pub root: PathBuf,
    pub available: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct SteamArtwork {
    pub portrait: Option<PathBuf>,
    pub landscape: Option<PathBuf>,
    pub logo: Option<PathBuf>,
    #[serde(default)]
    pub logo_modified: Option<std::time::SystemTime>,
    pub icon: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SteamInstallState {
    Ready,
    Updating,
    UpdateRequired,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SteamInstallation {
    pub library: PathBuf,
    pub path: PathBuf,
    pub state: SteamInstallState,
    pub build_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SteamGame {
    pub app_id: String,
    pub title: String,
    pub demo: bool,
    pub installations: Vec<SteamInstallation>,
    pub artwork: SteamArtwork,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SteamCatalog {
    pub games: Vec<SteamGame>,
    pub libraries: Vec<SteamLibrary>,
    pub unclassified: usize,
    /// False if a mount, manifest, or type record could not be read.
    pub complete: bool,
}

pub fn default_steam_root() -> Option<PathBuf> {
    if crate::gamescope_x86() {
        return crate::steam_root_state()
            .ready()
            .map(|root| root.path().to_owned());
    }
    let home = PathBuf::from(std::env::var_os("HOME")?);
    steam_root(&home)
}

pub fn steam_root(home: &Path) -> Option<PathBuf> {
    if crate::gamescope_x86() {
        return crate::steam_paths::state_at(home)
            .ready()
            .map(|root| root.path().to_owned());
    }
    armada_steam_root(home)
}

pub(crate) fn armada_steam_root(home: &Path) -> Option<PathBuf> {
    [home.join(".local/share/Steam"), home.join(".steam/steam")]
        .into_iter()
        .find_map(|path| path.is_dir().then(|| path.canonicalize().ok()).flatten())
}

pub fn discover_steam(steam_root: &Path) -> Result<SteamCatalog> {
    let manifests = scan_manifests(steam_root)?;
    let wanted = manifests
        .entries
        .iter()
        .filter(|manifest| manifest.installation().is_some())
        .map(|manifest| manifest.id)
        .collect::<BTreeSet<_>>();
    let info = appinfo::read_info(&manifests.root, &wanted);
    let missing = wanted.iter().filter(|id| !info.contains_key(*id)).count();
    let mut games = BTreeMap::<u32, SteamGame>::new();
    let mut complete = manifests.complete && missing == 0;
    for manifest in &manifests.entries {
        let Some(installation) = manifest.installation() else {
            if manifest.expects_install() {
                complete = false;
            }
            continue;
        };
        let Some(info) = info.get(&manifest.id) else {
            continue;
        };
        if info.kind == appinfo::Kind::Other {
            continue;
        }
        let game = games.entry(manifest.id).or_insert_with(|| SteamGame {
            app_id: manifest.id.to_string(),
            title: info.name.clone().unwrap_or_else(|| manifest.name.clone()),
            demo: info.kind == appinfo::Kind::Demo,
            installations: Vec::new(),
            artwork: find_artwork(&manifests.root, manifest.id),
        });
        if !game
            .installations
            .iter()
            .any(|existing| existing.path == installation.path)
        {
            game.installations.push(installation);
        }
    }
    let mut games = games.into_values().collect::<Vec<_>>();
    games.sort_by_cached_key(|game| (game.title.to_lowercase(), game.app_id.clone()));
    Ok(SteamCatalog {
        games,
        libraries: manifests.libraries,
        unclassified: missing,
        complete,
    })
}

pub(crate) struct ManifestSnapshot {
    pub(crate) root: PathBuf,
    pub(crate) libraries: Vec<SteamLibrary>,
    pub(crate) entries: Vec<Manifest>,
    pub(crate) complete: bool,
}

pub(crate) struct Manifest {
    pub(crate) id: u32,
    pub(crate) name: String,
    pub(crate) directory: String,
    pub(crate) flags: u32,
    pub(crate) build: Option<String>,
    pub(crate) library: PathBuf,
}

impl Manifest {
    pub(crate) fn installation(&self) -> Option<SteamInstallation> {
        if self.flags & FULLY_INSTALLED == 0 || self.flags & INVALID_INSTALL_FLAGS != 0 {
            return None;
        }
        let common = self.library.join("steamapps/common").canonicalize().ok()?;
        let path = common.join(&self.directory).canonicalize().ok()?;
        if !path.is_dir() || !path.starts_with(&common) || path == common {
            return None;
        }
        Some(SteamInstallation {
            library: self.library.clone(),
            path,
            build_id: self.build.clone(),
            state: if self.update_activity() {
                SteamInstallState::Updating
            } else if self.update_required() {
                SteamInstallState::UpdateRequired
            } else {
                SteamInstallState::Ready
            },
        })
    }

    pub(crate) fn expects_install(&self) -> bool {
        self.flags & FULLY_INSTALLED != 0
            || self.update_activity()
            || self.app_running()
            || self.update_required()
    }

    pub(crate) fn update_activity(&self) -> bool {
        self.flags & UPDATE_ACTIVITY_FLAGS != 0
    }
    pub(crate) fn update_required(&self) -> bool {
        self.flags & 2 != 0
    }
    pub(crate) fn app_running(&self) -> bool {
        self.flags & 8192 != 0
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn check_patch_state(&self) -> Result<()> {
        if self.app_running() {
            Err(LauncherError::SteamActiveGame)
        } else if self.update_activity() || self.update_required() {
            Err(LauncherError::SteamBusy)
        } else if self.flags != FULLY_INSTALLED {
            Err(LauncherError::SteamActivityUnknown)
        } else {
            Ok(())
        }
    }

    pub(crate) fn ready(&self) -> Option<SteamInstallation> {
        self.installation()
            .filter(|installation| installation.state == SteamInstallState::Ready)
    }
}

pub(crate) fn scan_manifests(root: &Path) -> Result<ManifestSnapshot> {
    let root = root
        .canonicalize()
        .ok()
        .filter(|dir| dir.join("steamapps").is_dir())
        .ok_or(LauncherError::SteamUnavailable)?;
    let (libraries, mut complete) = library_roots(&root);
    let mut entries = Vec::new();
    for library in &libraries {
        complete &= visit_manifests(&library.root.join("steamapps"), &|| false, |path, id| {
            let Some(id) = id else { return Ok(true) };
            if let Some(manifest) = manifest(path, &library.root, id) {
                entries.push(manifest);
                Ok(true)
            } else {
                Ok(false)
            }
        })?;
    }
    Ok(ManifestSnapshot {
        root,
        libraries,
        entries,
        complete,
    })
}

/// Visit before classification, path normalization or AppID deduplication.
/// Tolerant callers can ignore malformed names, strict callers cannot.
pub(crate) fn visit_manifests(
    directory: &Path,
    stopped: &dyn Fn() -> bool,
    mut visit: impl FnMut(&Path, Option<u32>) -> Result<bool>,
) -> Result<bool> {
    let Ok(children) = fs::read_dir(directory) else {
        return Ok(false);
    };
    let mut complete = true;
    for (index, entry) in children.enumerate() {
        if index == 8192 || (index % 64 == 0 && stopped()) {
            return Ok(false);
        }
        let Ok(entry) = entry else {
            complete = false;
            continue;
        };
        let name = entry.file_name();
        let Some(raw) = name
            .as_encoded_bytes()
            .strip_prefix(b"appmanifest_")
            .and_then(|name| name.strip_suffix(b".acf"))
        else {
            continue;
        };
        let id = std::str::from_utf8(raw)
            .ok()
            .and_then(|name| app_id(name).ok());
        complete &= visit(&entry.path(), id)?;
    }
    Ok(complete)
}

pub(crate) fn library_roots(root: &Path) -> (Vec<SteamLibrary>, bool) {
    let scan = library_paths(root);
    let online = scan.libraries.iter().all(|library| library.available);
    (scan.libraries, scan.indexed && online)
}

pub(crate) fn library_protection(root: &Path) -> (Vec<PathBuf>, bool) {
    let scan = library_paths(root);
    (scan.protected.into_iter().collect(), scan.indexed)
}

struct LibraryPaths {
    libraries: Vec<SteamLibrary>,
    protected: BTreeSet<PathBuf>,
    indexed: bool,
}

fn library_paths(root: &Path) -> LibraryPaths {
    let primary = SteamLibrary {
        root: root.to_owned(),
        available: true,
    };
    let mut scan = LibraryPaths {
        libraries: vec![primary],
        protected: BTreeSet::from([root.to_owned()]),
        indexed: false,
    };
    let Some(data) = library_index(root) else {
        return scan;
    };
    let mut seen = BTreeSet::from([root.to_owned()]);
    scan.indexed = visit_libraries(&data, |_, path, _| {
        scan.protected.insert(path.clone());
        let path = path.canonicalize().unwrap_or(path);
        scan.protected.insert(path.clone());
        if seen.insert(path.clone()) {
            let available = path.join("steamapps").is_dir();
            scan.libraries.push(SteamLibrary {
                root: path,
                available,
            });
        }
    });
    scan
}

/// Pass the original index paths to the caller before resolving any links.
pub(crate) fn visit_libraries(
    data: &kv::Map,
    mut visit: impl FnMut(&str, PathBuf, &kv::Value),
) -> bool {
    let Some(libraries) = data.get("libraryfolders").and_then(kv::Value::map) else {
        return false;
    };
    let paths = libraries
        .iter()
        .filter(|(key, _)| key.bytes().all(|byte| byte.is_ascii_digit()));
    // An empty or partially rewritten index cannot prove that another library was removed.
    let mut indexed = libraries
        .keys()
        .any(|k| !k.is_empty() && k.bytes().all(|b| b.is_ascii_digit()));
    for (index, (key, entry)) in paths.enumerate() {
        if index == 63 {
            indexed = false;
            break;
        }
        let value = entry.text().or_else(|| entry.map()?.get("path")?.text());
        let Some(path) = value.map(PathBuf::from).filter(|path| {
            path.is_absolute() && !path.components().any(|part| part == Component::ParentDir)
        }) else {
            indexed = false;
            continue;
        };
        visit(key, path, entry);
    }
    indexed
}

pub(crate) fn library_index(root: &Path) -> Option<BTreeMap<String, kv::Value>> {
    read_library_index(|path, max| read_bounded(&root.join(path), max))
}

pub(crate) fn read_library_index(
    mut read: impl FnMut(&str, usize) -> io::Result<Vec<u8>>,
) -> Option<kv::Map> {
    let bytes = match read("steamapps/libraryfolders.vdf", 4 * 1024 * 1024) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            read("config/libraryfolders.vdf", 4 * 1024 * 1024)
        }
        other => other,
    };
    kv::parse(&bytes.ok()?)
}

pub(crate) const MANIFEST_LIMIT: usize = 2 * 1024 * 1024;

pub(crate) fn manifest(path: &Path, root: &Path, app: u32) -> Option<Manifest> {
    let bytes = read_bounded(path, MANIFEST_LIMIT).ok()?;
    parse_manifest(&bytes, root, app)
}

pub(crate) fn parse_manifest(bytes: &[u8], root: &Path, app: u32) -> Option<Manifest> {
    let data = kv::parse(bytes)?;
    let fields = data.get("appstate")?.map()?;
    let field = |key| fields.get(key).and_then(kv::Value::text);
    if app_id(field("appid")?).ok()? != app {
        return None;
    }
    let directory = field("installdir")?;
    let mut parts = Path::new(directory).components();
    if !matches!(parts.next(), Some(Component::Normal(_)))
        || parts.next().is_some()
        || directory.contains(['\\', '\0'])
    {
        return None;
    }
    let flags = field("stateflags")?.parse().ok()?;
    let build = field("buildid")
        .filter(|value| {
            !value.is_empty()
                && value.len() <= 24
                && value.bytes().all(|byte| byte.is_ascii_digit())
        })
        .map(str::to_owned);
    Some(Manifest {
        id: app,
        flags,
        build,
        library: root.to_owned(),
        directory: directory.to_owned(),
        name: field("name")
            .and_then(appinfo::clean_name)
            .or_else(|| appinfo::clean_name(directory))
            .unwrap_or_else(|| app.to_string()),
    })
}

fn find_artwork(root: &Path, app: u32) -> SteamArtwork {
    let cache = root.join("appcache/librarycache");
    let mut paths = Vec::new();
    add_artwork(&cache.join(app.to_string()), 0, &mut paths);
    let choose = |names: &[&str], legacy_name: &str| {
        for pattern in names {
            if let Some(found) = paths
                .iter()
                .filter(|path| {
                    path.file_stem()
                        .and_then(|stem| stem.to_str())
                        .is_some_and(|stem| {
                            stem == *pattern
                                || stem.strip_prefix(pattern).is_some_and(|suffix| {
                                    suffix.starts_with('_') && !suffix.contains("blur")
                                })
                        })
                })
                .min()
            {
                return Some(found.clone());
            }
        }
        ["jpg", "png", "jpeg", "webp"]
            .iter()
            .map(|ext| cache.join(format!("{app}{legacy_name}.{ext}")))
            .find(|path| image_file(path))
    };
    let logo = choose(&["logo_schinese", "logo"], "_logo");
    SteamArtwork {
        logo_modified: logo
            .as_ref()
            .and_then(|p| fs::symlink_metadata(p).ok()?.modified().ok()),
        portrait: choose(
            &[
                "library_capsule_schinese",
                "library_600x900",
                "library_capsule",
            ],
            "_library_600x900",
        ),
        landscape: choose(&["library_hero_schinese", "library_hero"], "_library_hero"),
        logo,
        icon: choose(&["icon"], "_icon"),
    }
}

fn add_artwork(directory: &Path, depth: usize, paths: &mut Vec<PathBuf>) {
    if depth > 3 || paths.len() >= 192 {
        return;
    }
    let Ok(meta) = fs::symlink_metadata(directory) else {
        return;
    };
    if !meta.is_dir() {
        return;
    }
    let Ok(children) = fs::read_dir(directory) else {
        return;
    };
    for entry in children.take(192).flatten() {
        let path = entry.path();
        if image_file(&path) {
            paths.push(path);
        } else if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            add_artwork(&path, depth + 1, paths);
        }
        if paths.len() >= 192 {
            break;
        }
    }
}

fn image_file(path: &Path) -> bool {
    let image_extension = path
        .extension()
        .and_then(|value| value.to_str())
        .is_some_and(|ext| {
            ["jpg", "png", "jpeg", "webp"]
                .iter()
                .any(|candidate| ext.eq_ignore_ascii_case(candidate))
        });
    image_extension
        && fs::symlink_metadata(path)
            .is_ok_and(|meta| meta.is_file() && meta.len() <= 24 * 1024 * 1024)
}
