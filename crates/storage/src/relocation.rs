use crate::fs::{Dir, RootIdentity, Stamp};
use crate::tree::Tree;
use crate::{problem, Cancellation, Issue, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, File, Metadata};
use std::io::{self, BufRead, BufReader, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

const MAX_MOVE_ENTRIES: usize = 16_384;
const MAX_PROC_ENTRIES: usize = 32_768;
const MAX_OPEN_REFERENCES: usize = 100_000;
const VERIFICATION_LIFETIME: Duration = Duration::from_secs(2);

/// A session-provided, pinned allowlist for moving downloaded or local games.
/// The caller must pass the Downloads and Games directories of its home.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MoveRoots(Vec<(PathBuf, RootIdentity)>);

/// The recorded parent boundary authorizing movement of an installation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MoveSourceScope {
    root: PathBuf,
    identity: RootIdentity,
}

impl MoveSourceScope {
    pub fn verify(&self, path: &Path, origin: &RootIdentity) -> Result<()> {
        self.check(path, &origin.open_verified(path)?)
    }

    pub(crate) fn check(&self, path: &Path, directory: &Dir) -> Result<()> {
        MoveRoots(vec![(self.root.clone(), self.identity.clone())]).check_source(path, directory)
    }
}

impl MoveRoots {
    pub fn new(mut paths: Vec<PathBuf>) -> Result<Self> {
        paths.sort_unstable();
        paths.dedup();
        let mut roots = Vec::new();
        for path in paths {
            crate::names::absolute_path(&path)?;
            if !path
                .file_name()
                .is_some_and(|name| name == "Downloads" || name == "Games")
            {
                return Err(problem(Issue::UnsafePath, "invalid movable source root"));
            }
            let home = path.parent().ok_or_else(unsafe_location)?;
            let home = RootIdentity::open_local_dir(home)?;
            owned(&home.metadata()?)?;
            let dir = match home.child(path.file_name().unwrap()) {
                Ok(dir) => dir,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            owned(&dir.metadata()?)?;
            roots.push((path, RootIdentity::from_dir(&dir)?));
        }
        Ok(Self(roots))
    }

    /// Extend the move boundary for one game in its registered managed library.
    /// The worker verifies this exact root before authorizing either endpoint.
    pub fn with_managed_library(&self, root: &Path, origin: &RootIdentity) -> Result<Self> {
        crate::names::absolute_path(root)?;
        if root == Path::new("/") || !origin.supports_relocation() {
            return Err(unsafe_location());
        }
        let mut scope = self.clone();
        scope.0.retain(|(path, _)| path != root);
        scope.0.insert(0, (root.to_path_buf(), origin.clone()));
        Ok(scope)
    }

    pub fn source_scope(&self, path: &Path) -> Result<MoveSourceScope> {
        let (root, identity) = self.roots_for(path).ok_or_else(unsafe_location)?;
        Ok(MoveSourceScope {
            root: root.to_path_buf(),
            identity: identity.clone(),
        })
    }

    /// A lexical hint for the source picker. Storage verifies the open handles.
    pub fn allows(&self, path: &Path) -> bool {
        self.roots_for(path).is_some()
    }

    pub fn allows_library(&self, path: &Path) -> bool {
        self.allows(path) || self.0.iter().any(|(root, _)| root == path)
    }

    pub(crate) fn home_for(&self, path: &Path) -> Result<&Path> {
        self.roots_for(path)
            .and_then(|(root, _)| root.parent())
            .ok_or_else(unsafe_location)
    }

    pub(crate) fn check_parent(&self, path: &Path, parent: &Dir) -> Result<()> {
        let (root, _) = self.roots_for(path).ok_or_else(unsafe_location)?;
        self.check_target(root, path)?;
        let current = RootIdentity::open_local_dir(path.parent().ok_or_else(unsafe_location)?)?;
        if current.identity()? != parent.identity()? {
            return Err(problem(Issue::SourceChanged, "source parent changed"));
        }
        owned(&current.metadata()?)
    }

    fn roots_for<'a>(&'a self, path: &Path) -> Option<(&'a Path, &'a RootIdentity)> {
        self.0.iter().find_map(|(root, identity)| {
            let tail = path.strip_prefix(root).ok()?;
            let allowed =
                tail.components().all(|part| match part {
                    Component::Normal(name) => name.to_str().is_some_and(|name| {
                        !name.starts_with('.')
                        && !name.eq_ignore_ascii_case("steamapps")
                        && !name.eq_ignore_ascii_case("steam")
                        && !name.chars().any(|ch| ch.is_control()
                            || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
                    }),
                    _ => false,
                });
            (!tail.as_os_str().is_empty() && allowed).then_some((root.as_path(), identity))
        })
    }

    pub(crate) fn check_source(&self, path: &Path, source: &Dir) -> Result<()> {
        let (root, identity) = self.roots_for(path).ok_or_else(unsafe_location)?;
        let mut opened = RootIdentity::open_local_dir(root)?;
        if RootIdentity::from_dir(&opened)? != *identity {
            return Err(problem(Issue::SourceChanged, "movable source root changed"));
        }
        reject_steam_library(&opened)?;
        for component in path.strip_prefix(root)?.components() {
            opened = opened.child(component.as_os_str())?;
            owned(&opened.metadata()?)?;
            reject_steam_library(&opened)?;
        }
        if opened.identity()? != source.identity()? {
            return Err(problem(Issue::SourceChanged, "move source binding changed"));
        }
        Ok(())
    }

    pub(crate) fn check_target(&self, library: &Path, target: &Path) -> Result<()> {
        if !self.allows(target) || !target.starts_with(library) {
            return Err(unsafe_location());
        }
        let (root, identity) = self.roots_for(target).ok_or_else(unsafe_location)?;
        if !library.starts_with(root) {
            return Err(unsafe_location());
        }
        let mut opened = RootIdentity::open_local_dir(root)?;
        if RootIdentity::from_dir(&opened)? != *identity {
            return Err(problem(Issue::SourceChanged, "move target root changed"));
        }
        reject_steam_library(&opened)?;
        for component in target
            .parent()
            .ok_or_else(unsafe_location)?
            .strip_prefix(root)?
            .components()
        {
            match opened.child(component.as_os_str()) {
                Ok(child) => {
                    owned(&child.metadata()?)?;
                    reject_steam_library(&child)?;
                    opened = child;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }
}

pub(crate) fn reject_steam_library(dir: &Dir) -> Result<()> {
    if dir.has_name(OsStr::new("steamapps"))? {
        return Err(problem(Issue::UnsafePath, "move overlaps a Steam library"));
    }
    Ok(())
}

pub(crate) fn reject_steam_tree(tree: &Tree) -> Result<()> {
    let steam = tree.items.iter().any(|item| {
        !item.is_file()
            && item
                .path
                .file_name()
                .and_then(OsStr::to_str)
                .is_some_and(|name| name.eq_ignore_ascii_case("steamapps"))
    });
    if steam {
        return Err(problem(
            Issue::UnsafePath,
            "move source contains a Steam library",
        ));
    }
    Ok(())
}

fn unsafe_location() -> anyhow::Error {
    problem(
        Issue::UnsafePath,
        "move requires an owned game directory inside Downloads or Games",
    )
}

pub(crate) fn owned(metadata: &Metadata) -> Result<()> {
    if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o022 != 0 {
        return Err(unsafe_location());
    }
    Ok(())
}

pub(crate) fn same_mount(source: &Dir, target: &Dir) -> Result<()> {
    if source.mount_id()? != target.mount_id()? {
        return Err(problem(
            Issue::Unsupported,
            "move requires the same local mount; choose copy instead",
        ));
    }
    Ok(())
}

pub(crate) struct MoveGuard {
    roots: MoveRoots,
    source: PathBuf,
    library: PathBuf,
    target: PathBuf,
    source_stamp: Stamp,
    checked: Instant,
    changes: DirectoryGuard,
}

impl MoveGuard {
    pub(crate) fn verify(
        roots: MoveRoots,
        plan: &crate::ImportPlan,
        source_snapshot: (&Dir, Stamp),
        destination: &Dir,
        protected: &[PathBuf],
        tree: &Tree,
        cancel: &Cancellation,
    ) -> Result<Self> {
        let (source, source_stamp) = source_snapshot;
        let library = plan.library_root.clone().ok_or_else(unsafe_location)?;
        let target = library.join(plan.destination.as_ref().ok_or_else(unsafe_location)?);
        roots.check_source(&plan.source, source)?;
        roots.check_target(&library, &target)?;
        crate::check_disjoint(
            std::slice::from_ref(&plan.source),
            std::slice::from_ref(&target),
            cancel,
        )?;
        crate::check_disjoint(&[plan.source.clone(), target.clone()], protected, cancel)?;
        owned(&destination.metadata()?)?;
        same_mount(source, destination)?;
        let changes = DirectoryGuard::verify(&plan.source, source, source_stamp, tree, cancel)?;
        Ok(Self {
            roots,
            source: plan.source.clone(),
            library,
            target,
            source_stamp,
            checked: Instant::now(),
            changes,
        })
    }

    pub(crate) fn check_fresh(&self) -> Result<()> {
        if self.checked.elapsed() >= VERIFICATION_LIFETIME {
            return Err(problem(
                Issue::Review,
                "move verification expired; confirm again",
            ));
        }
        Ok(())
    }

    pub(crate) fn validate_target(&self) -> Result<()> {
        self.check_fresh()?;
        self.roots.check_target(&self.library, &self.target)
    }

    pub(crate) fn validate_handles(&self, source: &Dir, destination: &Dir) -> Result<()> {
        self.validate_target()?;
        check_stamp(&source.metadata()?, &self.source_stamp)?;
        self.roots.check_source(&self.source, source)?;
        let parent = self.target.parent().ok_or_else(unsafe_location)?;
        if RootIdentity::open_local_dir(parent)?.identity()? != destination.identity()? {
            return Err(problem(Issue::Review, "move target parent changed"));
        }
        same_mount(source, destination)
    }

    pub(crate) fn check_changes(&self) -> Result<()> {
        self.changes.check()
    }
}

pub(crate) struct DirectoryGuard {
    changes: Changes,
    checked: Instant,
    identities: HashSet<FileId>,
}

impl DirectoryGuard {
    pub(crate) fn verify(
        path: &Path,
        source: &Dir,
        stamp: Stamp,
        tree: &Tree,
        cancel: &Cancellation,
    ) -> Result<Self> {
        if tree.items.len() >= MAX_MOVE_ENTRIES {
            return Err(problem(Issue::Limit, "directory contains too many entries"));
        }
        reject_steam_tree(tree)?;
        let changes = Changes::new()?;
        changes.watch(&source.descriptor_location())?;
        let mut identities = HashSet::with_capacity(tree.items.len() + 1);
        let metadata = source.metadata()?;
        owned(&metadata)?;
        check_stamp(&metadata, &stamp)?;
        identities.insert(file_id(&metadata));
        for item in &tree.items {
            cancel.check()?;
            let file = source.read_path(&item.path)?;
            let meta = file.metadata()?;
            if meta.is_dir() {
                let dir = Dir::from_file(file)?;
                changes.watch(&dir.descriptor_location())?;
            }
            owned(&meta)?;
            if Some(Stamp::of(&meta)) != item.stamp {
                return Err(problem(Issue::SourceChanged, "directory contents changed"));
            }
            identities.insert(file_id(&meta));
        }
        check_activity(Some(path), &identities, cancel)?;
        for item in &tree.items {
            cancel.check()?;
            if Some(Stamp::of(&source.read_path(&item.path)?.metadata()?)) != item.stamp {
                return Err(problem(Issue::SourceChanged, "directory contents changed"));
            }
        }
        check_stamp(&source.metadata()?, &stamp)?;
        changes.check()?;
        Ok(Self {
            changes,
            identities,
            checked: Instant::now(),
        })
    }

    pub(crate) fn recheck_activity(&mut self, path: &Path, cancel: &Cancellation) -> Result<()> {
        self.unchanged()?;
        check_activity(Some(path), &self.identities, cancel)?;
        self.unchanged()?;
        self.checked = Instant::now();
        Ok(())
    }

    pub(crate) fn check(&self) -> Result<()> {
        if self.checked.elapsed() >= VERIFICATION_LIFETIME {
            return Err(problem(Issue::Review, "directory verification expired"));
        }
        self.unchanged()
    }

    /// The installed payload can be watched over a long source digest pass.
    /// No rename of this payload is authorized by a long-lived watch.
    pub(crate) fn unchanged(&self) -> Result<()> {
        self.changes.check()
    }
}

pub(crate) fn check_files(files: &[Metadata], cancel: &Cancellation) -> Result<()> {
    let identities = files.iter().map(file_id).collect::<HashSet<_>>();
    // File identity alone suffices for a set of regular files.
    check_activity(None, &identities, cancel)
}

pub(crate) fn check_payload_activity(tree: &Tree, cancel: &Cancellation) -> Result<()> {
    let identities = tree
        .items
        .iter()
        .filter_map(|item| item.stamp)
        .map(|stamp| {
            let (device, inode) = stamp.object();
            (libc::major(device), libc::minor(device), inode)
        })
        .collect();
    check_activity(None, &identities, cancel)
}

pub(crate) struct Changes {
    events: File,
    import_directories: usize,
}

const CHANGE_EVENTS: u32 = libc::IN_ONLYDIR
    | libc::IN_MODIFY
    | libc::IN_ATTRIB
    | libc::IN_CLOSE_WRITE
    | libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF;

impl Changes {
    pub(crate) fn new() -> Result<Self> {
        let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
        if fd < 0 {
            return Err(watch_unavailable());
        }
        Ok(Self {
            events: unsafe { File::from_raw_fd(fd) },
            import_directories: 0,
        })
    }

    fn watch(&self, directory: &Path) -> Result<()> {
        self.watch_id(directory).map(|_| ())
    }

    fn watch_id(&self, directory: &Path) -> Result<i32> {
        self.add_watch(directory, CHANGE_EVENTS)
    }

    pub(crate) fn watch_publication(&mut self, directory: &Dir, root: bool) -> Result<()> {
        let events = if root {
            CHANGE_EVENTS & !libc::IN_MOVE_SELF
        } else {
            CHANGE_EVENTS
        };
        self.watch_import_directory(directory, events)
    }

    pub(crate) fn watch_download(&mut self, directory: &Dir) -> Result<()> {
        // The sink links completed files and then lets the flush queue close
        // them. The inventory independently accounts for any created names.
        let events = CHANGE_EVENTS & !(libc::IN_CREATE | libc::IN_CLOSE_WRITE);
        self.watch_import_directory(directory, events)
    }

    pub(crate) fn finish_download(
        &self,
        root: &Dir,
        tree: &Tree,
        cancel: &Cancellation,
    ) -> Result<()> {
        // After all flush workers close their outputs, creation and close-write
        // become unexpected too. Add those events without dropping the old watch.
        let expand = |directory: &Dir| {
            self.add_watch(
                &directory.descriptor_location(),
                CHANGE_EVENTS | libc::IN_MASK_ADD,
            )
        };
        expand(root)?;
        for item in tree.items.iter().filter(|item| !item.is_file()) {
            cancel.check()?;
            expand(&Dir::from_file(root.read_path(&item.path)?)?)?;
        }
        self.check()
    }

    fn watch_import_directory(&mut self, directory: &Dir, events: u32) -> Result<()> {
        // Bound kernel watches held by an import while its intent is committed.
        // Larger trees retain the full content verification path.
        if self.import_directories == 4096 {
            return Err(watch_unavailable());
        }
        self.add_watch(&directory.descriptor_location(), events)?;
        self.import_directories += 1;
        Ok(())
    }

    fn add_watch(&self, directory: &Path, events: u32) -> Result<i32> {
        let path = CString::new(directory.as_os_str().as_bytes())?;
        let watch =
            unsafe { libc::inotify_add_watch(self.events.as_raw_fd(), path.as_ptr(), events) };
        if watch < 0 {
            return Err(watch_unavailable());
        }
        Ok(watch)
    }

    pub(crate) fn check(&self) -> Result<()> {
        // A nonempty queue, including overflow or unmount, invalidates the proof.
        let mut events = &self.events;
        match events.read(&mut [0; 4096]) {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(()),
            Ok(count) if count > 0 => Err(problem(Issue::SourceChanged, "move source changed")),
            _ => Err(watch_unavailable()),
        }
    }
}

/// Short-lived guard for the named components of paths verified on a worker.
/// Unrelated children in shared ancestors do not invalidate the proof.
pub struct PathWatch {
    changes: Changes,
    names: HashMap<i32, HashSet<OsString>>,
    contents: HashSet<i32>,
}

impl PathWatch {
    pub fn new(paths: &[&Path]) -> Result<Self> {
        let mut watch = Self {
            changes: Changes::new()?,
            names: HashMap::new(),
            contents: HashSet::new(),
        };
        for path in paths {
            crate::names::absolute_path(path)?;
            let ancestors: Vec<_> = path.ancestors().collect();
            for child in ancestors.into_iter().rev() {
                let (Some(parent), Some(name)) = (child.parent(), child.file_name()) else {
                    continue;
                };
                let directory = match RootIdentity::open_local_dir(parent) {
                    Ok(directory) => directory,
                    // The original path may be absent after an external move.
                    // Its nearest existing ancestor is already covered.
                    Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                    Err(error) => return Err(error.into()),
                };
                let id = watch.changes.watch_id(&directory.descriptor_location())?;
                watch.names.entry(id).or_default().insert(name.to_owned());
            }
        }
        Ok(watch)
    }

    /// Also invalidate on any immediate child change, including names
    /// that did not exist when the proof was built.
    pub fn watch_children(&mut self, path: &Path) -> Result<()> {
        crate::names::absolute_path(path)?;
        let directory = RootIdentity::open_local_dir(path)?;
        let id = self.changes.watch_id(&directory.descriptor_location())?;
        self.contents.insert(id);
        Ok(())
    }

    /// Nonblocking. A full queue or a lost watch also invalidates the proof.
    pub fn check(&self) -> Result<()> {
        let changed = || problem(Issue::SourceChanged, "a verified path changed");
        let mut bytes = [0; 4096];
        let mut queue = &self.changes.events;
        for _ in 0..8 {
            let count = match queue.read(&mut bytes) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Ok(count) if count != 0 => count,
                _ => return Err(changed()),
            };
            let mut events = &bytes[..count];
            while !events.is_empty() {
                // Linux inotify places a 16-byte header before the padded name.
                let header = events.get(..16).ok_or_else(changed)?;
                let id = i32::from_ne_bytes(header[..4].try_into()?);
                let length = u32::from_ne_bytes(header[12..16].try_into()?) as usize;
                let (name, tail) = events[16..].split_at_checked(length).ok_or_else(changed)?;
                if self.contents.contains(&id) {
                    return Err(changed());
                }
                let names = self.names.get(&id).ok_or_else(changed)?;
                let name = name.split(|byte| *byte == 0).next().unwrap_or_default();
                if name.is_empty() || names.contains(OsStr::from_bytes(name)) {
                    return Err(changed());
                }
                events = tail;
            }
        }
        Err(changed())
    }
}

fn watch_unavailable() -> anyhow::Error {
    problem(
        Issue::Unsupported,
        "cannot monitor move source; choose copy instead",
    )
}

fn check_stamp(metadata: &Metadata, expected: &Stamp) -> Result<()> {
    if Stamp::of(metadata) != *expected {
        return Err(problem(
            Issue::SourceChanged,
            "move source directory changed",
        ));
    }
    Ok(())
}

type FileId = (u32, u32, u64);

fn file_id(metadata: &Metadata) -> FileId {
    (
        libc::major(metadata.dev()),
        libc::minor(metadata.dev()),
        metadata.ino(),
    )
}

fn in_use() -> anyhow::Error {
    problem(
        Issue::Busy,
        "close programs using this directory before moving it",
    )
}

fn known_gone(proc: &Path) -> bool {
    matches!(fs::symlink_metadata(proc), Err(error) if error.kind() == io::ErrorKind::NotFound)
}

fn hidden(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound
    )
}

fn check_activity(
    source: Option<&Path>,
    identities: &HashSet<FileId>,
    cancel: &Cancellation,
) -> Result<()> {
    let uid = unsafe { libc::geteuid() };
    let pid = std::process::id();
    let mut references = 0;
    for (index, entry) in fs::read_dir("/proc")?.enumerate() {
        cancel.check()?;
        if index == MAX_PROC_ENTRIES {
            return Err(in_use());
        }
        let entry = entry?;
        let name = entry.file_name();
        let Some(process) = name.to_str().and_then(|name| name.parse::<u32>().ok()) else {
            continue;
        };
        if process == pid {
            continue;
        }
        let proc = entry.path();
        let status = match fs::read_to_string(proc.join("status")) {
            Ok(status) => status,
            Err(error) if hidden(&error) => continue,
            Err(_) if known_gone(&proc) => continue,
            Err(_) => return Err(in_use()),
        };
        let uids = status
            .lines()
            .find_map(|line| line.strip_prefix("Uid:"))
            .ok_or_else(in_use)?;
        if !uids
            .split_whitespace()
            .any(|value| value.parse::<u32>().ok() == Some(uid))
            || status
                .lines()
                .any(|line| line.starts_with("State:\tZ") || line.starts_with("State:\tX"))
        {
            continue;
        }
        if let Err(error) = check_process(&proc, source, identities, &mut references, cancel) {
            if !known_gone(&proc) {
                return Err(error);
            }
        }
    }
    Ok(())
}

fn check_process(
    proc: &Path,
    source: Option<&Path>,
    identities: &HashSet<FileId>,
    references: &mut usize,
    cancel: &Cancellation,
) -> Result<()> {
    for name in ["cwd", "root", "exe"] {
        check_link(&proc.join(name), source, identities)?;
    }
    match fs::read_dir(proc.join("fd")) {
        Ok(entries) => {
            for entry in entries {
                cancel.check()?;
                *references += 1;
                if *references >= MAX_OPEN_REFERENCES {
                    return Err(in_use());
                }
                match entry {
                    Ok(entry) => check_link(&entry.path(), source, identities)?,
                    Err(error) if hidden(&error) => continue,
                    Err(_) => return Err(in_use()),
                }
            }
        }
        Err(error) if hidden(&error) => (),
        Err(_) => return Err(in_use()),
    }
    let maps = match File::open(proc.join("maps")) {
        Ok(maps) => maps,
        Err(error) if hidden(&error) => return Ok(()),
        Err(_) => return Err(in_use()),
    };
    for line in BufReader::new(maps).lines() {
        cancel.check()?;
        *references += 1;
        if *references >= MAX_OPEN_REFERENCES {
            return Err(in_use());
        }
        let line = match line {
            Ok(line) => line,
            Err(error) if hidden(&error) => return Ok(()),
            Err(_) => return Err(in_use()),
        };
        let mut fields = line.split_ascii_whitespace();
        let Some((major, minor)) = fields.nth(3).and_then(|device| device.split_once(':')) else {
            return Err(in_use());
        };
        let id = (
            u32::from_str_radix(major, 16),
            u32::from_str_radix(minor, 16),
            fields.next().and_then(|inode| inode.parse::<u64>().ok()),
        );
        let (Ok(major), Ok(minor), Some(inode)) = id else {
            return Err(in_use());
        };
        if inode != 0 && identities.contains(&(major, minor, inode)) {
            return Err(in_use());
        }
    }
    Ok(())
}

fn check_link(link: &Path, source: Option<&Path>, identities: &HashSet<FileId>) -> Result<()> {
    let target = match fs::read_link(link) {
        Ok(target) => target,
        Err(error) if hidden(&error) => return Ok(()),
        Err(_) => return Err(in_use()),
    };
    if source.is_some_and(|source| target.starts_with(source)) {
        return Err(in_use());
    }
    if target.is_absolute() {
        match fs::metadata(link) {
            Ok(meta) if identities.contains(&file_id(&meta)) => return Err(in_use()),
            Ok(_) => (),
            Err(error) if hidden(&error) => (),
            Err(_) => return Err(in_use()),
        }
    }
    Ok(())
}
