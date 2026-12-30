//! On-demand local file browsing and desktop application discovery.
//! The caller runs these blocking functions on bounded worker threads.

#![cfg(target_os = "linux")]

mod applications;
pub mod icons;

pub use applications::{data_dirs, launch_app, scan_apps, scan_desktop, DesktopApp};

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::DirEntryExt;
use std::path::{Component, Path, PathBuf};
use wdeck_protocol::{BrowseRequest, Event, Item, Listing};
use wdeck_storage::file_actions::ListedDirectory;
use wdeck_storage::fs::{Dir, Identity, RootIdentity};

const MOUNTINFO_BYTES: u64 = 2 * 1024 * 1024;
const PAGE_ITEMS: usize = 96;
const PAGE_BYTES: usize = 2 * 1024 * 1024;
const SCAN_LIMIT: usize = 250_000;
const SNAPSHOT_BYTES: usize = 8 * 1024 * 1024;

fn home() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    if !local_path(&home) {
        return None;
    }
    // Resolve only the login environment's trust anchor for app discovery.
    std::fs::canonicalize(home)
        .ok()
        .filter(|path| local_path(path))
}

fn local_path(path: &Path) -> bool {
    let Some(value) = path.to_str() else {
        return false;
    };
    path.is_absolute()
        && value.len() <= 4095
        && !value.contains("://")
        && !value.chars().any(char::is_control)
        && !value[1..]
            .split('/')
            .any(|part| part == "." || part == "..")
        && !path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
}

fn private_component(name: &str) -> bool {
    wdeck_storage::file_actions::private_component(name)
}

fn unescape_mount(value: &str) -> Option<PathBuf> {
    let mut output = Vec::new();
    let mut bytes = value.as_bytes().iter().copied();
    while let Some(byte) = bytes.next() {
        if byte == b'\\' {
            let escaped = [bytes.next()?, bytes.next()?, bytes.next()?];
            let byte = match &escaped {
                b"040" => b' ',
                b"011" => b'\t',
                b"012" => b'\n',
                b"134" => b'\\',
                _ => return None,
            };
            output.push(byte);
        } else {
            output.push(byte);
        }
    }
    let path = PathBuf::from(String::from_utf8(output).ok()?);
    local_path(&path).then_some(path)
}

fn mount_points(table: &str) -> impl Iterator<Item = (PathBuf, &str)> + '_ {
    table.lines().filter_map(|line| {
        let (mounted, volume) = line.split_once(" - ")?;
        // Leave the filesystem-specific volume identifier and mount options
        // alone. They can contain usernames, share paths or credentials.
        Some((
            unescape_mount(mounted.split_ascii_whitespace().nth(4)?)?,
            volume.split_ascii_whitespace().next()?,
        ))
    })
}

fn read_mounts() -> String {
    let mut table = Vec::new();
    if File::open("/proc/self/mountinfo")
        .and_then(|file| file.take(MOUNTINFO_BYTES).read_to_end(&mut table))
        .is_err()
    {
        return String::new();
    }
    String::from_utf8_lossy(&table).into_owned()
}

fn gvfs_path(path: &Path) -> bool {
    path.starts_with("/run/user") && path.components().any(|part| part.as_os_str() == "gvfs")
}

fn remote_filesystem(kind: &str) -> bool {
    matches!(
        kind,
        "autofs"
            | "cifs"
            | "smb3"
            | "smbfs"
            | "nfs"
            | "nfs4"
            | "9p"
            | "afs"
            | "ceph"
            | "coda"
            | "glusterfs"
            | "lustre"
            | "fuse"
    ) || kind.starts_with("fuse.")
}

fn remote_path(path: &Path, table: &str) -> bool {
    gvfs_path(path)
        || mount_points(table)
            .filter(|(point, _)| path.starts_with(point))
            .max_by_key(|(point, _)| point.components().count())
            .is_some_and(|(_, kind)| remote_filesystem(kind))
}

/// Use mount metadata and path components only. In particular, never open
/// an autofs target to decide which worker may open it.
pub fn uses_remote_lane(path: &Path) -> bool {
    !path.as_os_str().is_empty() && remote_path(path, &read_mounts())
}

fn location(name: &str, path: PathBuf, detail: &str) -> Item {
    Item {
        name: name.into(),
        path,
        directory: true,
        size: None,
        detail: detail.into(),
        icon: String::new(),
    }
}

/// Verified shortcuts for one locations listing. No directory contents or
/// file permissions are carried over to the next request.
#[derive(Default, Debug, Eq, PartialEq)]
pub struct SteamLocations(Vec<(PathBuf, Identity)>);

impl SteamLocations {
    pub fn discover<'a>(libraries: impl IntoIterator<Item = &'a Path>) -> Self {
        Self::discover_while(libraries, &|| true)
    }

    /// A catalogue's available flag describes steamapps at scan time. A
    /// fresh read must check common even after the Steam client exits.
    pub fn discover_while<'a>(
        libraries: impl IntoIterator<Item = &'a Path>,
        current: &dyn Fn() -> bool,
    ) -> Self {
        let mut roots = libraries.into_iter().peekable();
        if roots.peek().is_none() {
            return Self::default();
        }
        Self::discover_in(roots, &read_mounts(), current)
    }

    fn discover_in<'a>(
        libraries: impl IntoIterator<Item = &'a Path>,
        table: &str,
        current: &dyn Fn() -> bool,
    ) -> Self {
        // A partial mount table cannot rule out an automounter further down.
        if table.len() as u64 >= MOUNTINFO_BYTES {
            return Self::default();
        }
        // Use the last mount at each point, just as remote_path does for ties.
        // Unlike a requested directory, a shortcut must not touch any remote
        // ancestor, even when a local volume covers the final common directory.
        let mounts: HashMap<_, _> = mount_points(table).collect();
        if !mounts.contains_key(Path::new("/")) {
            return Self::default();
        }
        let mut paths: Vec<_> = libraries
            .into_iter()
            .map(|root| root.join("steamapps/common"))
            .filter(|path| browsable_path(path) && !gvfs_path(path))
            .filter(|path| {
                !path
                    .ancestors()
                    .any(|part| mounts.get(part).is_some_and(|kind| remote_filesystem(kind)))
            })
            .collect();
        paths.sort_unstable();
        paths.dedup();
        let mut verified = Vec::new();
        for path in paths {
            if !current() {
                break;
            }
            // Mounts may change after the metadata snapshot. Storage walks
            // components with O_PATH and checks locality before opening for
            // reading, so a newly appeared autofs map is not activated.
            let Ok(origin) = RootIdentity::capture(&path) else {
                continue;
            };
            if !current() {
                break;
            }
            let Ok(directory) = origin.open_verified(&path) else {
                continue;
            };
            let Ok(identity) = directory.identity() else {
                continue;
            };
            // At most 64 library roots are offered by the launcher.
            if !verified.iter().any(|(_, id)| *id == identity) && directory.read_dir().is_ok() {
                verified.push((path, identity));
            }
        }
        Self(verified)
    }
}

fn locations(
    home: &Path,
    game_root: &Path,
    steam: &SteamLocations,
    user: Option<&str>,
    mountinfo: &str,
) -> Vec<Item> {
    let mut entries = Vec::new();
    if local_path(home) {
        entries.extend([
            location("主目录", home.into(), ""),
            location("下载", home.join("Downloads"), ""),
        ]);
        if local_path(game_root) {
            entries.retain(|entry| entry.path != game_root);
            entries.insert(
                usize::from(!entries.is_empty() && entries[0].path == home),
                location("wDeck 游戏目录", game_root.into(), ""),
            );
        }
    }
    entries.extend(
        steam
            .0
            .iter()
            .map(|(path, _)| location("Steam 游戏目录", path.clone(), &path.to_string_lossy())),
    );
    let removable = user
        .filter(|user| {
            !user.is_empty()
                && *user != "."
                && *user != ".."
                && user
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        })
        .map(|user| Path::new("/run/media").join(user));
    if let Some(removable) = &removable {
        entries.push(location("可移动存储", removable.clone(), ""));
    }
    entries.push(location("挂载介质", PathBuf::from("/media"), ""));
    let mut seen = HashSet::new();
    entries.retain(|entry| seen.insert(entry.path.clone()));
    let mut mounts: Vec<_> = mount_points(mountinfo)
        .filter(|(point, kind)| {
            if point
                .components()
                .any(|part| part.as_os_str().as_encoded_bytes().starts_with(b"."))
            {
                return false;
            }
            if matches!(*kind, "cifs" | "smb3")
                && point.file_name().is_some()
                && !point.starts_with("/run/media")
            {
                // Kernel mounts outside the removable media layout are also
                // selectable. Avoid surfacing a different user's home or a
                // private session. No stat, realpath or server query here.
                let personal = point.starts_with("/home") || point.starts_with("/var/home");
                return !point.starts_with("/run/user") && (!personal || point.starts_with(home));
            }
            let under_media = point.starts_with("/media") && point != Path::new("/media");
            under_media
                || removable
                    .as_ref()
                    .is_some_and(|root| point.starts_with(root) && point != root)
        })
        .filter(|(point, _)| seen.insert(point.clone()))
        .collect();
    mounts.sort_unstable();
    entries.extend(mounts.into_iter().filter_map(|(point, kind)| {
        let name = point.file_name()?.to_str()?.to_owned();
        Some(location(
            &name,
            point,
            if matches!(kind, "cifs" | "smb3") {
                "SMB · 已挂载"
            } else {
                "已挂载"
            },
        ))
    }));
    entries
}

/// Sorted, bounded directory results, held by the session while paging.
pub struct Snapshot {
    parent: Option<PathBuf>,
    entries: Vec<Item>,
    inodes: Vec<u64>,
    binding: Option<ListedDirectory>,
    truncated: bool,
    bytes: usize,
}

impl Snapshot {
    /// Local scans sort directories first. Keep the proof array aligned when
    /// a directory-only picker takes a narrower view of that same scan.
    pub fn directories_only(&mut self) {
        let count = self.entries.partition_point(|entry| entry.directory);
        self.entries.truncate(count);
        self.inodes.truncate(count);
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn page_rows(&self, page: &Listing) -> Option<(ListedDirectory, &[u64])> {
        Some((
            self.binding?,
            self.inodes
                .get(page.start..page.start.checked_add(page.entries.len())?)?,
        ))
    }

    pub fn page(&self, request: &BrowseRequest) -> Listing {
        let focus = request
            .focus
            .as_ref()
            .filter(|_| !self.entries.is_empty())
            .map(|focus| {
                let path = self
                    .parent
                    .as_ref()
                    .and_then(|parent| focus.path.strip_prefix(parent).ok())
                    .unwrap_or(&focus.path);
                self.entries
                    .iter()
                    .position(|entry| entry.path == path)
                    .unwrap_or_else(|| focus.index.min(self.entries.len() - 1))
            });
        let index = focus
            .unwrap_or(request.start)
            .min(self.entries.len().saturating_sub(1));
        let start = index / PAGE_ITEMS * PAGE_ITEMS;
        let end = (start + PAGE_ITEMS).min(self.entries.len());
        let event = Event::Browse(Listing {
            serial: request.serial,
            browser: request.browser,
            path: request.path.clone(),
            parent: self.parent.clone(),
            snapshot: if request.snapshot == 0 {
                request.serial
            } else {
                request.snapshot
            },
            start,
            total: self.entries.len(),
            focus,
            entries: self.entries[start..end].to_vec(),
            patch_rows: Vec::new(),
            error: String::new(),
            truncated: self.truncated,
        });
        // Check the actual JSON event, including escaping and its wrapper.
        if wdeck_protocol::send(io::sink(), &event, PAGE_BYTES).is_err() {
            return Listing::failure(request, "目录页超过传输限制，请缩小搜索范围");
        }
        let Event::Browse(listing) = event else {
            unreachable!()
        };
        listing
    }
}

fn item_bytes(item: &Item) -> usize {
    2 * std::mem::size_of::<Item>()
        + item.name.capacity()
        + item.path.capacity()
        + item.detail.capacity()
        + item.icon.capacity()
}

fn browsable_path(path: &Path) -> bool {
    local_path(path)
        && !path
            .components()
            .any(|part| part.as_os_str().to_str().is_some_and(private_component))
}

fn open_path(request: &BrowseRequest) -> Result<PathBuf, &'static str> {
    browsable_path(&request.path)
        .then(|| request.path.clone())
        .ok_or("无法浏览该位置")
}

pub fn file_properties(request: &BrowseRequest, name: &str) -> Listing {
    let component = Path::new(name);
    if component.file_name() != Some(OsStr::new(name))
        || private_component(name)
        || name.chars().any(char::is_control)
    {
        return Listing::failure(request, "无法读取文件属性");
    }
    let Ok(path) = open_path(request) else {
        return Listing::failure(request, "无法读取文件属性");
    };
    let metadata = Dir::open(&path)
        .and_then(|dir| dir.read(OsStr::new(name)))
        .and_then(|file| file.metadata());
    let Ok(metadata) = metadata else {
        return Listing::failure(request, "文件已失联或无法读取属性");
    };
    if !metadata.is_file() {
        return Listing::failure(request, "文件类型已改变");
    }
    Listing {
        serial: request.serial,
        browser: request.browser,
        path: request.path.clone(),
        parent: Some(path),
        entries: vec![Item {
            name: name.into(),
            path: name.into(),
            size: Some(metadata.len()),
            detail: file_kind(OsStr::new(name)).into(),
            ..Item::default()
        }],
        ..Listing::default()
    }
}

pub fn scan(
    request: &BrowseRequest,
    home: &Path,
    game_root: &Path,
    user: Option<&str>,
    current: impl Fn() -> bool,
) -> Result<Snapshot, &'static str> {
    scan_with_locations(
        request,
        home,
        game_root,
        &SteamLocations::default(),
        user,
        current,
    )
}

pub fn scan_with_locations(
    request: &BrowseRequest,
    home: &Path,
    game_root: &Path,
    steam: &SteamLocations,
    user: Option<&str>,
    current: impl Fn() -> bool,
) -> Result<Snapshot, &'static str> {
    let query = request.query.to_lowercase();
    if request.path.as_os_str().is_empty() {
        let mut entries = locations(home, game_root, steam, user, &read_mounts());
        entries.retain(|entry| query.is_empty() || entry.name.to_lowercase().contains(&query));
        let mut bytes = 0;
        let limit = entries.iter().position(|entry| {
            bytes += item_bytes(entry);
            bytes > SNAPSHOT_BYTES
        });
        if let Some(index) = limit {
            entries.truncate(index);
        }
        return Ok(Snapshot {
            parent: None,
            entries,
            inodes: Vec::new(),
            binding: None,
            bytes,
            truncated: limit.is_some(),
        });
    }
    let path = open_path(request)?;
    let result = Dir::open(&path)
        .and_then(|directory| list_children(&directory, request.hidden, &query, current));
    match result {
        Ok(mut snapshot) => {
            snapshot.parent = Some(path);
            Ok(snapshot)
        }
        Err(error) => Err(match error.kind() {
            io::ErrorKind::NotFound => "位置不存在或未挂载",
            io::ErrorKind::PermissionDenied => "无权读取该位置",
            _ => "无法读取该位置",
        }),
    }
}

fn list_children(
    directory: &Dir,
    hidden: bool,
    query: &str,
    current: impl Fn() -> bool,
) -> io::Result<Snapshot> {
    let binding = ListedDirectory::from_dir(directory).ok();
    let mut entries = Vec::new();
    let mut truncated = false;
    let mut bytes = 0;
    for (scanned, entry) in directory.read_dir()?.enumerate() {
        if scanned % 64 == 0 && !current() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if scanned >= SCAN_LIMIT {
            truncated = true;
            break;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !hidden && name.starts_with('.')
            || name.chars().any(char::is_control)
            || private_component(name)
            || !query.is_empty() && !name.to_lowercase().contains(query)
        {
            continue;
        }
        let kind = match entry.file_type() {
            Ok(kind) => kind,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if !(kind.is_dir() || kind.is_file()) {
            continue;
        }
        let detail = if kind.is_dir() {
            String::new()
        } else {
            file_kind(OsStr::new(name)).into()
        };
        let item = Item {
            name: name.into(),
            path: name.into(),
            directory: kind.is_dir(),
            size: None,
            detail,
            icon: String::new(),
        };
        bytes += item_bytes(&item) + std::mem::size_of::<u64>();
        if bytes > SNAPSHOT_BYTES {
            truncated = true;
            break;
        }
        entries.push((item, entry.ino()));
    }
    entries.sort_by_cached_key(|(entry, _)| {
        (
            !entry.directory,
            entry.name.to_lowercase(),
            entry.name.clone(),
        )
    });
    let (entries, inodes) = entries.into_iter().unzip();
    Ok(Snapshot {
        parent: None,
        entries,
        inodes,
        binding,
        truncated,
        bytes,
    })
}

fn file_kind(name: &OsStr) -> &'static str {
    match Path::new(name)
        .extension()
        .and_then(OsStr::to_str)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("rar") => "RAR 压缩包",
        Some("exe") => "Windows 程序",
        Some("nup") => "NUP 游戏包",
        Some("jar") => "Java 程序",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    fn listing(path: &Path, hidden: bool) -> Listing {
        let request = BrowseRequest {
            serial: 91,
            path: path.into(),
            hidden,
            ..Default::default()
        };
        scan(
            &request,
            Path::new("/home/deck"),
            Path::new("/home/deck/Games"),
            None,
            || true,
        )
        .map(|snapshot| snapshot.page(&request))
        .unwrap_or_else(|error| Listing::failure(&request, error))
    }

    #[test]
    fn package_label_does_not_claim_a_console_before_inspection() {
        assert_eq!(file_kind(OsStr::new("sample.NuP")), "NUP 游戏包");
        assert_eq!(file_kind(OsStr::new("sample.nup.partial")), "");
    }

    #[test]
    fn locations_use_mount_metadata_without_reading_any_shortcut() {
        let table = r"50 20 8:5 / /run/media/deck/USB\040Disk rw - ext4 /dev/sdb1 rw
51 20 8:5 / /media/archive rw - cifs //user:password@example/archive rw
52 20 8:5 / /run/media/other/secret rw - cifs //other/share rw
53 20 8:6 / /var/mnt/Storage\040Box rw - smb3 //example/box rw
54 20 8:7 / /srv/private/.hidden rw - cifs //example/hidden rw
55 20 8:8 / /srv/content rw - cifs //user:password@example/archive rw
56 20 8:9 / /var/home/other/another rw - cifs //example/another rw
57 20 8:10 / /srv/content rw - cifs //example/nested rw";
        let entries = locations(
            Path::new("/unmounted/home"),
            Path::new("/srv/content"),
            &SteamLocations::default(),
            Some("deck"),
            table,
        );
        assert!(!entries.iter().any(|entry| entry.name == "NAS"));
        assert!(entries.iter().any(|entry| entry.name == "USB Disk"));
        assert!(entries.iter().any(|entry| entry.name == "archive"));
        assert!(entries
            .iter()
            .any(|entry| entry.name == "Storage Box" && entry.detail.contains("SMB")));
        assert!(
            entries
                .iter()
                .any(|entry| entry.path == Path::new("/srv/content")
                    && entry.name == "wDeck 游戏目录")
        );
        assert_eq!(
            entries
                .iter()
                .filter(|e| e.path == Path::new("/srv/content"))
                .count(),
            1
        );
        assert!(!entries
            .iter()
            .any(|entry| entry.path == Path::new("/unmounted/home/Games")));
        assert!(!entries
            .iter()
            .any(|entry| matches!(entry.name.as_str(), ".hidden" | "another")));
        assert!(!format!("{entries:?}").contains("password"));
        assert!(!entries.iter().any(|entry| entry.name == "secret"));
    }

    #[test]
    fn steam_shortcuts_only_offer_distinct_browsable_common_directories() {
        let home = tempfile::tempdir().unwrap();
        let library = |name: &str| home.path().join(name);
        let a = library(".local/Steam");
        let b = library("Other Disk");
        let absent = library("empty");
        let file = library("file");
        let link = library("link");
        let private = library(".wdeck-staging");
        for root in [&a, &b, &private] {
            fs::create_dir_all(root.join("steamapps/common")).unwrap();
        }
        for root in [&absent, &file, &link] {
            fs::create_dir_all(root.join("steamapps")).unwrap();
        }
        fs::write(file.join("steamapps/common"), []).unwrap();
        symlink(home.path(), link.join("steamapps/common")).unwrap();
        let steam = SteamLocations::discover(
            [&b, &a, &absent, &link, &file, &private, &b].map(PathBuf::as_path),
        );
        assert_eq!(steam, SteamLocations::discover([a.as_path(), b.as_path()]));
        let request = BrowseRequest {
            serial: 7,
            query: "sTeAm".into(),
            ..Default::default()
        };
        let snapshot = scan_with_locations(
            &request,
            home.path(),
            &library("Games"),
            &steam,
            None,
            || true,
        )
        .unwrap();
        let page = snapshot.page(&request);
        let results: Vec<_> = page
            .entries
            .iter()
            .filter(|entry| entry.path.starts_with(home.path()))
            .collect();
        assert_eq!(results.len(), 2);
        assert!(snapshot.page_rows(&page).is_none());
        for (entry, root) in results.into_iter().zip([&a, &b]) {
            assert_eq!(entry.name, "Steam 游戏目录");
            assert!(entry.directory);
            assert_eq!(entry.path, root.join("steamapps/common"));
            assert_eq!(entry.detail, entry.path.to_str().unwrap());
            assert!(listing(&entry.path, false).error.is_empty());
        }
        let common = b.join("steamapps/common");
        let entries = locations(home.path(), &common, &steam, None, "");
        assert_eq!(entries.iter().filter(|e| e.path == common).count(), 1);
        assert!(entries
            .iter()
            .any(|e| e.name == "wDeck 游戏目录" && e.path == common));
    }

    #[test]
    fn steam_shortcuts_skip_remote_ancestors_before_opening_even_with_local_common() {
        let home = tempfile::tempdir().unwrap();
        let base = home.path();
        let roots = ["nfs", "smb", "auto", "fuse", "covered"].map(|name| base.join(name));
        for root in &roots {
            fs::create_dir_all(root.join("steamapps/common")).unwrap();
        }
        let base = base.display();
        let table = format!(
            "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n\
                     2 1 8:2 / {base}/nfs/steamapps/common rw - nfs server:/games rw\n\
                     3 1 8:3 / {base}/smb rw - cifs //server/share rw\n\
                     4 3 8:4 / {base}/smb/steamapps/common rw - ext4 /dev/sda2 rw\n\
                     5 1 8:5 / {base}/auto/steamapps rw - autofs systemd rw\n\
                     6 5 8:6 / {base}/auto/steamapps/common rw - ext4 /dev/sda3 rw\n\
                     7 1 8:7 / {base}/fuse rw - fuse.sshfs sshfs rw\n\
                     8 1 8:8 / {base}/covered rw - ext4 /dev/sda4 rw\n\
                     9 8 8:9 / {base}/covered rw - autofs systemd rw"
        );
        let gvfs = Path::new("/run/user/wdeck-fixture/gvfs/test");
        let blocked = roots.iter().map(PathBuf::as_path).chain([gvfs]);
        let skipped = SteamLocations::discover_in(blocked, &table, &|| panic!("unexpected probe"));
        assert_eq!(skipped, SteamLocations::default());
        let visible = format!("{table}\n10 9 8:10 / {base}/covered rw - ext4 /dev/sda5 rw");
        let found =
            SteamLocations::discover_in(roots.iter().map(PathBuf::as_path), &visible, &|| true);
        assert_eq!(found.0.len(), 1);
        assert_eq!(found.0[0].0, roots[4].join("steamapps/common"));
    }

    #[test]
    fn missing_or_truncated_mounts_do_not_authorize_steam_probes() {
        let mut table = String::from("1 0 8:1 / / rw - ext4 /dev/sda1 rw\n");
        table.push_str(&" ".repeat(MOUNTINFO_BYTES as usize - table.len()));
        for mounts in ["", table.as_str()] {
            assert_eq!(
                SteamLocations::discover_in([Path::new("/library")], mounts, &|| panic!(
                    "unexpected probe"
                )),
                SteamLocations::default()
            );
        }
    }

    #[test]
    fn a_cancelled_probe_stops_before_the_next_library() {
        let home = tempfile::tempdir().unwrap();
        let a = home.path().join("a");
        let b = home.path().join("b");
        for root in [&a, &b] {
            fs::create_dir_all(root.join("steamapps/common")).unwrap();
        }
        let calls = std::cell::Cell::new(0);
        let cancelled = SteamLocations::discover_while([a.as_path(), b.as_path()], &|| {
            calls.set(calls.get() + 1);
            calls.get() == 1
        });
        assert_eq!(cancelled, SteamLocations::default());
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn location_projection_uses_the_captured_identity_until_the_next_scan() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let path = root.join("steamapps/common");
        fs::create_dir_all(&path).unwrap();
        let old = SteamLocations::discover([root]);
        fs::rename(&path, root.join("prior")).unwrap();
        let entries = locations(root, &root.join("Games"), &old, None, "");
        assert!(entries.iter().any(|entry| entry.path == path));
        assert_eq!(SteamLocations::discover([root]), SteamLocations::default());
        fs::create_dir(&path).unwrap();
        assert_ne!(SteamLocations::discover([root]), old);
    }

    #[test]
    fn listing_refuses_links_and_private_temporary_directories() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("games")).unwrap();
        fs::create_dir(root.path().join(".wdeck-staging")).unwrap();
        fs::write(root.path().join("作品.exe"), []).unwrap();
        fs::write(root.path().join(".hidden"), []).unwrap();
        symlink("/", root.path().join("outside")).unwrap();
        let normal = listing(root.path(), false);
        assert_eq!(normal.serial, 91);
        assert_eq!(
            normal
                .entries
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            ["games", "作品.exe"]
        );
        let hidden = listing(root.path(), true);
        assert_eq!(hidden.entries.len(), 3);
        assert!(!listing(&root.path().join("outside"), true).error.is_empty());
    }

    #[test]
    fn locations_ignore_personal_shortcuts_and_reject_legacy_aliases() {
        let home = tempfile::tempdir().unwrap();
        let link = home.path().join("NasRoot");
        let target = Path::new("/var/mnt/smb/synthetic-never-mounted-fixture");
        symlink(target, &link).unwrap();
        let entries = locations(
            home.path(),
            &home.path().join("Games"),
            &SteamLocations::default(),
            Some("deck"),
            "",
        );
        assert!(!entries.iter().any(|e| e.path == link || e.path == target));
        let request = BrowseRequest {
            path: ":nas".into(),
            ..Default::default()
        };
        assert!(open_path(&request).is_err());
    }

    #[test]
    fn file_properties_are_read_only_for_the_requested_direct_child() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("file.exe"), b"sample").unwrap();
        symlink("file.exe", root.path().join("link.exe")).unwrap();
        let request = BrowseRequest {
            serial: 1,
            path: root.path().into(),
            ..Default::default()
        };
        assert_eq!(listing(root.path(), false).entries[0].size, None);
        assert_eq!(
            file_properties(&request, "file.exe").entries[0].size,
            Some(6)
        );
        for name in ["link.exe", "../file.exe", ".", "missing.exe"] {
            assert!(!file_properties(&request, name).error.is_empty(), "{name}");
        }
    }

    #[test]
    fn deep_directory_paginates_and_searches_past_the_old_scan_limit() {
        let root = tempfile::tempdir().unwrap();
        let mut path = root.path().to_owned();
        for index in 0..14 {
            path.push(format!("{index:02}{}", "x".repeat(238)));
        }
        fs::create_dir_all(&path).unwrap();
        for index in 0..12_400 {
            fs::write(path.join(format!("file-{index:05}-\\\".txt")), []).unwrap();
        }
        let mut request = BrowseRequest {
            serial: 1,
            path: path.clone(),
            ..Default::default()
        };
        let read = |request: &BrowseRequest| {
            scan(request, root.path(), root.path(), None, || true).unwrap()
        };
        let snapshot = read(&request);
        let first = snapshot.page(&request);
        assert!(!first.truncated);
        assert_eq!(first.entries.len(), PAGE_ITEMS);
        assert_eq!(first.total, 12_400);
        assert_eq!(first.parent.as_deref(), Some(path.as_path()));
        assert!(!first.entries[0].path.is_absolute());
        let next = snapshot.page(&BrowseRequest {
            serial: 2,
            snapshot: first.snapshot,
            start: first.entries.len(),
            ..request.clone()
        });
        assert_eq!(next.start, first.entries.len());
        assert_eq!(next.snapshot, first.snapshot);
        assert!(first.entries.last().unwrap().name < next.entries[0].name);
        request.focus = Some(wdeck_protocol::BrowseFocus {
            path: path.join("file-12201-\\\".txt"),
            index: 0,
        });
        let focused = snapshot.page(&request);
        assert_eq!(focused.focus, Some(12_201));
        assert_eq!(
            focused.entries[12_201 - focused.start].name,
            "file-12201-\\\".txt"
        );
        wdeck_protocol::send(io::sink(), &Event::Browse(focused), PAGE_BYTES).unwrap();
        request.focus = None;
        let late_name = fs::read_dir(&path)
            .unwrap()
            .nth(12_300)
            .unwrap()
            .unwrap()
            .file_name()
            .into_string()
            .unwrap();
        request.query = late_name.to_ascii_uppercase();
        let found = read(&request).page(&request);
        assert_eq!(found.total, 1);
        assert_eq!(found.entries[0].name, late_name);
    }

    #[test]
    fn longest_mount_prefix_takes_precedence_over_directory_names() {
        let mounts = "5 1 0:1 / / rw - ext4 /dev/test rw\n\
            6 5 0:2 / /srv rw - nfs4 test:/share rw\n\
            7 6 0:3 / /srv/local rw - ext4 /dev/test2 rw\n\
            8 5 0:4 / /mnt/on-demand rw - autofs systemd rw";
        for path in [
            "/srv/game",
            "/mnt/on-demand/game",
            "/run/user/1000/gvfs/files",
        ] {
            assert!(remote_path(Path::new(path), mounts), "{path}");
        }
        for path in [
            "/srv/local/game",
            "/srv2/game",
            "/home/deck/Games",
            "/home/deck/NasRoot/one",
            "/var/mnt/smb/local",
            "/mnt/smb/local",
        ] {
            assert!(!remote_path(Path::new(path), mounts), "{path}");
        }
    }
}
