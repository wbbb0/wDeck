//! Read-only evidence for one selected installation. Run on a worker, never
//! on the session loop. The session owns launch/task exclusion and visibility.
use crate::{
    app_id, appinfo, catalogue, read_file_bounded, steam_presence::Stamp, LauncherError, Result,
    SteamRoot,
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
    time::{Duration, Instant},
};

mod volume;
use volume::{Mounts, VolumePath};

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
    app_info: Vec<(PathBuf, Option<Stamp>)>,
    directory: File,
}

impl SteamPatchTarget {
    /// Supply the current Steam root and the exact selected path. Neither the
    /// path nor a database row establishes eligibility. Never resolve aliases
    /// on behalf of the library index or pick the first matching AppID.
    pub fn capture(steam_root: &Path, app: &str, selected: &Path) -> Result<Self> {
        Self::capture_cancellable(steam_root, app, selected, &|| false)
    }

    /// Cancellation is cooperative between filesystem operations. A cancelled
    /// or expired check never supplies a handle, even if appinfo returned data.
    pub fn capture_cancellable(
        steam_root: &Path,
        app: &str,
        selected: &Path,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Self> {
        Self::inspect(steam_root, app, selected, cancelled, None)
    }

    fn inspect(
        steam_root: &Path,
        app: &str,
        selected: &Path,
        cancelled: &dyn Fn() -> bool,
        previous: Option<&Self>,
    ) -> Result<Self> {
        let id = app_id(app)?;
        let deadline = Instant::now() + Duration::from_secs(5);
        let stopped = || cancelled() || Instant::now() >= deadline;
        check(&stopped)?;
        let mut scan = Scan::default();
        let mounts = Mounts::read(&stopped)?;
        let mut primary = Library::open(steam_root, &mounts)?;
        let paths = primary.paths(app, selected, &mut scan)?;
        let mut libraries = vec![primary];
        for path in paths {
            check(&stopped)?;
            if path != steam_root {
                libraries.push(Library::open(&path, &mounts)?);
            }
        }
        let library = libraries
            .iter()
            .find(|lib| selected.parent() == Some(&lib.root.path().join("steamapps/common")))
            .ok_or(CHANGED)?;
        let relative = selected
            .strip_prefix(library.root.path())
            .map_err(|_| CHANGED)?;
        let directory =
            open(Some(&library.directory), relative, libc::O_DIRECTORY).map_err(|_| CHANGED)?;
        let install = identity(selected, &directory)?;
        let location = Location {
            steam: libraries[0].root.clone(),
            library: library.root.clone(),
            volume: mounts.locate(&install, &directory)?,
            install,
        };
        drop(mounts);
        let (build, manifest) =
            scan.check_manifests(&mut libraries, id, &location, &directory, &stopped)?;
        let primary = &mut libraries[0];
        let start = primary.watched.len();
        primary.check_app_kind(id, previous, &stopped)?;
        let app_info = primary.watched[start..].to_vec();
        check(&stopped)?;
        let current = Mounts::read(&stopped)?;
        for library in &libraries {
            library.verify(&current, &stopped)?;
        }
        check(&stopped)?;
        Ok(Self {
            app: id,
            build,
            location,
            manifest,
            app_info,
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

    /// Evidence is checked sequentially, not as an atomic filesystem snapshot.
    /// Revalidate with the current Steam root at every boundary, including
    /// immediately before publishing.
    /// Use the returned pinned handle for relative access, not a path reopen.
    pub fn revalidate(&self, steam_root: &Path) -> Result<File> {
        self.revalidate_cancellable(steam_root, &|| false)
    }

    pub fn revalidate_cancellable(
        &self,
        steam_root: &Path,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<File> {
        let now = Self::inspect(
            steam_root,
            &self.app.to_string(),
            self.path(),
            cancelled,
            Some(self),
        )?;
        if self.location != now.location
            || self.manifest != now.manifest
            || self.build != now.build
            || identity(self.path(), &self.directory)? != self.location.install
        {
            return Err(CHANGED);
        }
        check(cancelled)?;
        Ok(now.directory)
    }
}

#[derive(Debug, Eq, PartialEq)]
struct Location {
    steam: SteamRoot,
    library: SteamRoot,
    install: SteamRoot,
    volume: VolumePath,
}

fn check(stopped: &dyn Fn() -> bool) -> Result<()> {
    if stopped() {
        Err(UNKNOWN)
    } else {
        Ok(())
    }
}

struct Library {
    root: SteamRoot,
    directory: File,
    volume: VolumePath,
    watched: Vec<(PathBuf, Option<Stamp>)>,
}

impl Library {
    fn open(path: &Path, mounts: &Mounts) -> Result<Self> {
        let directory = open(None, path, libc::O_DIRECTORY).map_err(|_| UNKNOWN)?;
        let root = identity(path, &directory)?;
        let volume = mounts.locate(&root, &directory)?;
        Ok(Self {
            root,
            directory,
            volume,
            watched: Vec::new(),
        })
    }

    fn paths(&mut self, app: &str, selected: &Path, scan: &mut Scan) -> Result<BTreeSet<PathBuf>> {
        let index = catalogue::read_library_index(|name, max| {
            self.read(Path::new(name), max, scan)
                .map(|(bytes, _)| bytes)
        })
        .ok_or(UNKNOWN)?;
        let steam_root = self.root.path();
        let mut paths = BTreeSet::new();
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

    // Reuse only the classification of this AppID. The library list, manifest
    // states, mount map, and installation directories are still scanned afresh.
    // Absence of a shard is evidence too. Repeat the final verification of
    // every path even when no parsing was needed.
    fn check_app_kind(
        &mut self,
        id: u32,
        previous: Option<&SteamPatchTarget>,
        stopped: &dyn Fn() -> bool,
    ) -> Result<()> {
        if let Some(prior) = previous
            .filter(|p| p.app == id && p.location.steam == self.root && !p.app_info.is_empty())
        {
            for (path, expected) in &prior.app_info {
                match self.observe_file(path) {
                    Ok((file, stamp)) if expected.as_ref() == Some(&stamp) => {
                        check(stopped)?;
                        drop(file);
                    }
                    Err(e) if expected.is_none() && e.kind() == io::ErrorKind::NotFound => {}
                    _ => return Err(CHANGED),
                }
            }
            return Ok(());
        }
        let info = appinfo::read_info_limited_with(
            &BTreeSet::from([id]),
            stopped,
            || true,
            |path| match self.observe_file(path) {
                Ok((file, _)) => Ok(Some(file)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error),
            },
        )
        .map_err(|_| UNKNOWN)?;
        if !info
            .get(&id)
            .is_some_and(|info| info.kind != appinfo::Kind::Other)
        {
            return Err(UNKNOWN);
        }
        Ok(())
    }

    fn observe_dir(&mut self, path: &Path) -> Result<Option<File>> {
        let file = match open(Some(&self.directory), path, libc::O_DIRECTORY) {
            Ok(file) => Some(file),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(_) => return Err(UNKNOWN),
        };
        let stamp = file
            .as_ref()
            .map(File::metadata)
            .transpose()
            .map_err(|_| UNKNOWN)?
            .as_ref()
            .map(Stamp::from);
        self.watched.push((path.to_owned(), stamp));
        Ok(file)
    }

    fn observe_file(&mut self, name: &Path) -> io::Result<(File, Stamp)> {
        let file = open(Some(&self.directory), name, libc::O_RDONLY).inspect_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                self.watched.push((name.to_owned(), None));
            }
        })?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let stamp = Stamp::from(&meta);
        self.watched.push((name.to_owned(), Some(stamp.clone())));
        Ok((file, stamp))
    }

    fn read(&mut self, name: &Path, max: usize, scan: &mut Scan) -> io::Result<(Vec<u8>, Stamp)> {
        if scan.files == 8192 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let (file, stamp) = self.observe_file(name)?;
        let bytes = read_file_bounded(file, max.min(128 * 1024 * 1024 - scan.bytes))?;
        scan.files += 1;
        scan.bytes += bytes.len();
        Ok((bytes, stamp))
    }

    // Reopen relative to the current root. A path-only stat would follow
    // replaced ancestors and would miss a bind mount of the original inode.
    fn verify(&self, mounts: &Mounts, stopped: &dyn Fn() -> bool) -> Result<()> {
        check(stopped)?;
        let current = Self::open(self.root.path(), mounts)?;
        if self.root != current.root || self.volume != current.volume {
            return Err(CHANGED);
        }
        for (name, expected) in &self.watched {
            check(stopped)?;
            let actual = match open(Some(&current.directory), name, libc::O_PATH) {
                Ok(file) => Some(Stamp::from(&file.metadata().map_err(|_| CHANGED)?)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(_) => return Err(CHANGED),
            };
            if actual != *expected {
                return Err(CHANGED);
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct Scan {
    files: usize,
    bytes: usize,
}

impl Scan {
    fn check_manifests(
        &mut self,
        libraries: &mut [Library],
        id: u32,
        selected: &Location,
        directory: &File,
        stopped: &dyn Fn() -> bool,
    ) -> Result<(String, Stamp)> {
        let target = directory.metadata().map_err(|_| CHANGED)?;
        let download = Path::new("steamapps/downloading").join(id.to_string());
        let mut found = None;
        for lib in libraries {
            check(stopped)?;
            if selected.volume.contains(&lib.volume) {
                return Err(CHANGED);
            }
            let apps = lib.observe_dir(Path::new("steamapps"))?.ok_or(UNKNOWN)?;
            lib.observe_dir(Path::new("steamapps/common"))?;
            if lib.observe_dir(&download)?.is_some() {
                return Err(LauncherError::SteamBusy);
            }
            let pinned = PathBuf::from(format!("/proc/self/fd/{}", apps.as_raw_fd()));
            let complete = catalogue::visit_manifests(&pinned, stopped, |file, candidate| {
                check(stopped)?;
                let candidate = candidate.ok_or(UNKNOWN)?;
                let name = Path::new("steamapps").join(file.file_name().ok_or(UNKNOWN)?);
                let (bytes, stamp) = lib
                    .read(&name, catalogue::MANIFEST_LIMIT, self)
                    .map_err(|_| UNKNOWN)?;
                let manifest =
                    catalogue::parse_manifest(&bytes, lib.root.path(), candidate).ok_or(UNKNOWN)?;
                if manifest.directory.contains('/') {
                    return Err(UNKNOWN);
                }
                let raw = Path::new("steamapps/common").join(&manifest.directory);
                let location = lib.root.path().join(&raw);
                let volume = lib.volume.child(&raw);
                let dir = lib.observe_dir(&raw)?;
                if candidate == id {
                    if found.is_some()
                        || location.as_os_str() != selected.install.path().as_os_str()
                        || volume != selected.volume
                        || identity(&location, &dir.ok_or(CHANGED)?)? != selected.install
                    {
                        return Err(CHANGED);
                    }
                    manifest.check_patch_state()?;
                    let build = manifest
                        .build
                        .filter(|value| value.parse::<u64>().is_ok_and(|id| id != 0))
                        .ok_or(UNKNOWN)?;
                    found = Some((build, stamp));
                } else {
                    let path = selected.install.path();
                    if path.starts_with(&location)
                        || location.starts_with(path)
                        || volume.contains(&selected.volume)
                        || selected.volume.contains(&volume)
                    {
                        return Err(CHANGED);
                    }
                    if let Some(dir) = dir {
                        // An alias on a case-insensitive volume can otherwise
                        // conceal the physical prefix of another library.
                        SteamRoot::verify_path(&location, &dir).map_err(|_| UNKNOWN)?;
                        let other = dir.metadata().map_err(|_| UNKNOWN)?;
                        if other.dev() == target.dev() && other.ino() == target.ino() {
                            return Err(CHANGED);
                        }
                    } else if manifest.expects_install() {
                        return Err(UNKNOWN);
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
}

fn identity(path: &Path, file: &File) -> Result<SteamRoot> {
    SteamRoot::from_directory(path.to_owned(), file).map_err(|_| CHANGED)
}

/// Library roots may be mounted volumes. Below one, resolve every component
/// on that mount, including bind mounts with the same device number.
fn open(parent: Option<&File>, path: &Path, flags: i32) -> io::Result<File> {
    if path.is_absolute() != parent.is_none() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let name = CString::new(path.as_os_str().as_encoded_bytes())?;
    // SAFETY: open_how consists of integer fields, with zero reserved for
    // unused fields as required by the kernel ABI.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    let flags = if flags == libc::O_PATH {
        flags
    } else {
        flags | libc::O_NONBLOCK
    };
    how.flags = (libc::O_CLOEXEC | flags) as u64;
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
