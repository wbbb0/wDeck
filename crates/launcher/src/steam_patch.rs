//! Read-only evidence for one selected installation. Run on a worker, never
//! on the session loop. The session owns launch/task exclusion and visibility.
use crate::{
    app_id, appinfo, catalogue, read_file_bounded,
    steam_presence::{unchanged, Stamp},
    LauncherError, Result, SteamRoot,
};
use std::{
    collections::BTreeSet,
    ffi::CString,
    fs::File,
    io,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::MetadataExt,
    },
    path::{Path, PathBuf},
};

const CHANGED: LauncherError = LauncherError::SteamLibraryChanged;
const UNKNOWN: LauncherError = LauncherError::SteamActivityUnknown;

/// A selection, not a write permit. Keep it across preview, admission and
/// publication. The open directory prevents reuse of its inode after removal.
#[derive(Debug)]
pub struct SteamPatchTarget {
    app: u32,
    build: String,
    location: Location,
    manifest: Stamp,
    directory: File,
}

impl SteamPatchTarget {
    /// Supply the current Steam root and the exact selected path. Neither the
    /// path nor a database row establishes eligibility. Never resolve aliases
    /// on behalf of the library index or pick the first matching AppID.
    pub fn capture(steam_root: &Path, app: &str, selected: &Path) -> Result<Self> {
        let id = app_id(app)?;
        let mut scan = Scan::default();
        let paths = scan.libraries(steam_root, app, selected)?;
        let library_path = paths
            .iter()
            .find(|root| selected.parent() == Some(&root.join("steamapps/common")))
            .ok_or(CHANGED)?;
        let (location, directory) = Location::open(steam_root, library_path, selected)?;
        let (build, manifest) = scan.check_manifests(&paths, id, selected, &directory)?;
        let info = appinfo::read_info(steam_root, &BTreeSet::from([id]));
        if !info
            .get(&id)
            .is_some_and(|info| info.kind != appinfo::Kind::Other)
        {
            return Err(UNKNOWN);
        }
        let (current, _) = Location::open(steam_root, library_path, selected)?;
        if current != location || !unchanged(&scan.watched) {
            return Err(CHANGED);
        }
        Ok(Self {
            app: id,
            build,
            location,
            manifest,
            directory,
        })
    }

    pub fn path(&self) -> &Path {
        self.location.install.path()
    }
    pub fn library(&self) -> &Path {
        self.location.library.path()
    }
    pub fn app_id(&self) -> u32 {
        self.app
    }
    pub fn build_id(&self) -> &str {
        &self.build
    }

    /// Repeat at every boundary with the currently discovered Steam root.
    /// Use the returned pinned handle for relative access, not a path reopen.
    pub fn revalidate(&self, steam_root: &Path) -> Result<File> {
        let now = Self::capture(steam_root, &self.app.to_string(), self.path())?;
        if self.location != now.location
            || self.manifest != now.manifest
            || self.build != now.build
            || identity(self.path(), &self.directory)? != self.location.install
        {
            return Err(CHANGED);
        }
        Ok(now.directory)
    }
}

#[derive(Debug, Eq, PartialEq)]
struct Location {
    steam: SteamRoot,
    library: SteamRoot,
    install: SteamRoot,
}

impl Location {
    fn open(steam_root: &Path, library: &Path, selected: &Path) -> Result<(Self, File)> {
        let primary = open(None, steam_root, true).map_err(|_| CHANGED)?;
        let root = open(None, library, true).map_err(|_| CHANGED)?;
        let relative = selected.strip_prefix(library).map_err(|_| CHANGED)?;
        let directory = open(Some(&root), relative, true).map_err(|_| CHANGED)?;
        Ok((
            Self {
                steam: identity(steam_root, &primary)?,
                library: identity(library, &root)?,
                install: identity(selected, &directory)?,
            },
            directory,
        ))
    }
}

#[derive(Default)]
struct Scan {
    watched: Vec<(PathBuf, Option<Stamp>)>,
    bytes: usize,
}

impl Scan {
    fn libraries(
        &mut self,
        steam_root: &Path,
        app: &str,
        selected: &Path,
    ) -> Result<BTreeSet<PathBuf>> {
        let primary = open(None, steam_root, true).map_err(|_| CHANGED)?;
        primary
            .metadata()
            .and_then(|meta| self.record(steam_root, &meta))
            .map_err(|_| UNKNOWN)?;
        let index = catalogue::read_library_index(|name, max| {
            self.read(&primary, steam_root, Path::new(name), max)
                .map(|(bytes, _)| bytes)
        })
        .ok_or(UNKNOWN)?;
        let mut paths = BTreeSet::from([steam_root.to_owned()]);
        let mut consistent = !steam_root.starts_with(selected);
        let indexed = catalogue::visit_libraries(&index, |key, path, entry| {
            if key.is_empty() || (key == "0" && path != steam_root) || path.starts_with(selected) {
                consistent = false;
            }
            if let Some(apps) = entry.map().and_then(|map| map.get("apps")) {
                consistent &= apps.map().is_some_and(|apps| {
                    !apps.contains_key(app)
                        || selected.parent() == Some(&path.join("steamapps/common"))
                });
            }
            paths.insert(path);
        });
        if !indexed || !consistent {
            return Err(UNKNOWN);
        }

        Ok(paths)
    }

    fn check_manifests(
        &mut self,
        paths: &BTreeSet<PathBuf>,
        id: u32,
        selected: &Path,
        directory: &File,
    ) -> Result<(String, Stamp)> {
        let target = directory.metadata().map_err(|_| CHANGED)?;
        let download = Path::new("downloading").join(id.to_string());
        let mut found = None;
        for path in paths {
            let root = open(None, path, true).map_err(|_| UNKNOWN)?;
            let apps = open(Some(&root), Path::new("steamapps"), true).map_err(|_| UNKNOWN)?;
            let base = path.join("steamapps");
            apps.metadata()
                .and_then(|meta| self.record(&base, &meta))
                .map_err(|_| UNKNOWN)?;
            match open(Some(&apps), &download, true) {
                Ok(_) => return Err(LauncherError::SteamBusy),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    self.watched.push((base.join(&download), None));
                }
                Err(_) => return Err(UNKNOWN),
            }
            let pinned = PathBuf::from(format!("/proc/self/fd/{}", apps.as_raw_fd()));
            let complete = catalogue::visit_manifests(&pinned, |file, candidate| {
                let candidate = candidate.ok_or(UNKNOWN)?;
                let name = Path::new(file.file_name().ok_or(UNKNOWN)?);
                let (bytes, stamp) = self
                    .read(&apps, &base, name, catalogue::MANIFEST_LIMIT)
                    .map_err(|_| UNKNOWN)?;
                let manifest = catalogue::parse_manifest(&bytes, path, candidate).ok_or(UNKNOWN)?;
                if manifest.directory.contains('/') {
                    return Err(UNKNOWN);
                }
                let raw = Path::new("common").join(&manifest.directory);
                let location = base.join(&raw);
                if candidate == id {
                    if found.is_some() || location.as_os_str() != selected.as_os_str() {
                        return Err(CHANGED);
                    }
                    manifest.check_patch_state()?;
                    let build = manifest
                        .build
                        .filter(|value| value.parse::<u64>().is_ok_and(|id| id != 0))
                        .ok_or(UNKNOWN)?;
                    found = Some((build, stamp));
                } else {
                    // Include tools, pending installs and unclassified products.
                    if selected.starts_with(&location) || location.starts_with(selected) {
                        return Err(CHANGED);
                    }
                    match open(Some(&apps), &raw, true) {
                        Ok(dir) => {
                            let other = dir.metadata().map_err(|_| UNKNOWN)?;
                            if other.dev() == target.dev() && other.ino() == target.ino() {
                                return Err(CHANGED);
                            }
                        }
                        Err(error)
                            if error.kind() == io::ErrorKind::NotFound
                                && !manifest.expects_install() => {}
                        Err(_) => return Err(UNKNOWN),
                    }
                }
                Ok(true)
            })?;
            if !complete {
                return Err(UNKNOWN);
            }
        }
        found.ok_or(CHANGED)
    }

    fn record(&mut self, path: &Path, metadata: &std::fs::Metadata) -> io::Result<Stamp> {
        if self.watched.len() >= 8192 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let stamp = Stamp::from(metadata);
        self.watched.push((path.to_owned(), Some(stamp.clone())));
        Ok(stamp)
    }

    fn read(
        &mut self,
        dir: &File,
        base: &Path,
        name: &Path,
        max: usize,
    ) -> io::Result<(Vec<u8>, Stamp)> {
        let file = open(Some(dir), name, false).inspect_err(|err| {
            // When using the legacy index, a newly created primary index
            // must invalidate this scan.
            if err.kind() == io::ErrorKind::NotFound {
                self.watched.push((base.join(name), None));
            }
        })?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let stamp = self.record(&base.join(name), &meta)?;
        let bytes = read_file_bounded(file, max.min(128 * 1024 * 1024 - self.bytes))?;
        self.bytes += bytes.len();
        Ok((bytes, stamp))
    }
}

fn identity(path: &Path, file: &File) -> Result<SteamRoot> {
    SteamRoot::from_directory(path.to_owned(), file).map_err(|_| CHANGED)
}

/// Library roots may be mounted volumes. Below one, resolve every component
/// on that mount, including bind mounts with the same device number.
fn open(parent: Option<&File>, path: &Path, directory: bool) -> io::Result<File> {
    if path.is_absolute() != parent.is_none() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let name = CString::new(path.as_os_str().as_encoded_bytes())?;
    // SAFETY: open_how consists of integer fields, with zero reserved for
    // unused fields as required by the kernel ABI.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags =
        (libc::O_CLOEXEC | libc::O_NONBLOCK | if directory { libc::O_DIRECTORY } else { 0 }) as u64;
    how.resolve = libc::RESOLVE_NO_SYMLINKS;
    if parent.is_some() {
        how.resolve |= libc::RESOLVE_BENEATH | libc::RESOLVE_NO_XDEV;
    }
    // SAFETY: name and how live through the syscall. On success the new
    // descriptor is owned exclusively by the File, even for descriptor 0.
    unsafe {
        let fd = libc::syscall(
            libc::SYS_openat2,
            parent.map_or(libc::AT_FDCWD, AsRawFd::as_raw_fd),
            name.as_ptr(),
            &how,
            std::mem::size_of_val(&how),
        );
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(File::from_raw_fd(fd as i32))
    }
}
