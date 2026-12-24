//! On-demand local file browsing and desktop application discovery.
//! The caller runs these blocking functions on bounded worker threads.

#![cfg(target_os = "linux")]

mod applications;

pub use applications::{launch_app, scan_apps, DesktopApp};

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use wdeck_protocol::{BrowseRequest, Event, Item, Listing};
use wdeck_storage::fs::Dir;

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
    name == ".wdeck-staging" || name.starts_with(".wdeck-save-")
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
        .and_then(|file| file.take(2 * 1024 * 1024).read_to_end(&mut table))
        .is_err()
    {
        return String::new();
    }
    String::from_utf8_lossy(&table).into_owned()
}

fn remote_path(path: &Path, home: &Path, table: &str) -> bool {
    if path == Path::new(":nas")
        || path.starts_with(home.join("NasRoot"))
        || path.starts_with("/var/mnt/smb")
        || path.starts_with("/mnt/smb")
        || path.starts_with("/run/user") && path.components().any(|part| part.as_os_str() == "gvfs")
    {
        return true;
    }
    mount_points(table)
        .filter(|(point, _)| path.starts_with(point))
        .max_by_key(|(point, _)| point.components().count())
        .is_some_and(|(_, kind)| {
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
        })
}

/// Use mount metadata and path components only. In particular, never open
/// an autofs target to decide which worker may open it.
pub fn uses_remote_lane(path: &Path, home: &Path) -> bool {
    !path.as_os_str().is_empty() && remote_path(path, home, &read_mounts())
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

fn nas_location(home: &Path) -> PathBuf {
    let shortcut = home.join("NasRoot");
    // read_link inspects the named link itself. Never resolve or check its
    // target while building the locations screen: it may be an autofs mount.
    if let Ok(target) = std::fs::read_link(&shortcut) {
        if local_path(&target)
            && ["/var/mnt/smb", "/mnt/smb"]
                .iter()
                .any(|root| target.starts_with(root) && target != Path::new(root))
        {
            return target;
        }
    }
    shortcut
}

fn locations(home: &Path, game_root: &Path, user: Option<&str>, mountinfo: &str) -> Vec<Item> {
    let mut entries = Vec::new();
    if local_path(home) {
        entries.extend([
            location("主目录", home.into(), ""),
            location("下载", home.join("Downloads"), ""),
            location("NAS", nas_location(home), "访问时连接"),
        ]);
        if local_path(game_root) {
            entries.retain(|entry| entry.path != game_root);
            entries.insert(
                usize::from(!entries.is_empty() && entries[0].path == home),
                location("游戏", game_root.into(), ""),
            );
        }
    }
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
    let mut seen: HashSet<_> = entries.iter().map(|entry| entry.path.clone()).collect();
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
    truncated: bool,
    bytes: usize,
}

impl Snapshot {
    pub fn bytes(&self) -> usize {
        self.bytes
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

fn open_path(request: &BrowseRequest, home: &Path) -> Result<PathBuf, &'static str> {
    let path = if request.path == Path::new(":nas") {
        nas_location(home)
    } else {
        request.path.clone()
    };
    if !local_path(&path)
        || path
            .components()
            .any(|part| part.as_os_str().to_str().is_some_and(private_component))
    {
        return Err("无法浏览该位置");
    }
    Ok(path)
}

pub fn file_properties(request: &BrowseRequest, home: &Path, name: &str) -> Listing {
    let component = Path::new(name);
    if component.file_name() != Some(OsStr::new(name))
        || private_component(name)
        || name.chars().any(char::is_control)
    {
        return Listing::failure(request, "无法读取文件属性");
    }
    let Ok(path) = open_path(request, home) else {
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
    let query = request.query.to_lowercase();
    if request.path.as_os_str().is_empty() {
        let mut entries = locations(home, game_root, user, &read_mounts());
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
            bytes,
            truncated: limit.is_some(),
        });
    }
    let path = open_path(request, home)?;
    let result = Dir::open(&path)
        .and_then(|directory| list_children(&directory, request.hidden, &query, current));
    match result {
        Ok((entries, bytes, truncated)) => Ok(Snapshot {
            parent: Some(path),
            entries,
            bytes,
            truncated,
        }),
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
) -> io::Result<(Vec<Item>, usize, bool)> {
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
        bytes += item_bytes(&item);
        if bytes > SNAPSHOT_BYTES {
            truncated = true;
            break;
        }
        entries.push(item);
    }
    entries.sort_by_cached_key(|entry| {
        (
            !entry.directory,
            entry.name.to_lowercase(),
            entry.name.clone(),
        )
    });
    Ok((entries, bytes, truncated))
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
            Some("deck"),
            table,
        );
        assert!(entries
            .iter()
            .any(|entry| entry.path == Path::new("/unmounted/home/NasRoot")));
        assert!(entries.iter().any(|entry| entry.name == "USB Disk"));
        assert!(entries.iter().any(|entry| entry.name == "archive"));
        assert!(entries
            .iter()
            .any(|entry| entry.name == "Storage Box" && entry.detail.contains("SMB")));
        assert!(entries
            .iter()
            .any(|entry| entry.path == Path::new("/srv/content") && entry.name == "游戏"));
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
    fn nas_shortcut_reads_only_the_link_and_uses_an_allowed_mount_target() {
        let home = tempfile::tempdir().unwrap();
        let link = home.path().join("NasRoot");
        let target = Path::new("/var/mnt/smb/synthetic-never-mounted-fixture");
        symlink(target, &link).unwrap();
        let entries = locations(home.path(), &home.path().join("Games"), Some("deck"), "");
        assert_eq!(
            entries
                .iter()
                .find(|entry| entry.name == "NAS")
                .unwrap()
                .path,
            target
        );
        fs::remove_file(&link).unwrap();
        symlink("/var/mnt/smb/../private", &link).unwrap();
        assert_eq!(nas_location(home.path()), link);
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
            file_properties(&request, root.path(), "file.exe").entries[0].size,
            Some(6)
        );
        for name in ["link.exe", "../file.exe", ".", "missing.exe"] {
            assert!(
                !file_properties(&request, root.path(), name)
                    .error
                    .is_empty(),
                "{name}"
            );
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
    fn longest_mount_prefix_with_known_nas_alias() {
        let home = Path::new("/home/deck");
        let mounts = "5 1 0:1 / / rw - ext4 /dev/test rw\n\
            6 5 0:2 / /srv rw - nfs4 test:/share rw\n\
            7 6 0:3 / /srv/local rw - ext4 /dev/test2 rw\n\
            8 5 0:4 / /mnt/on-demand rw - autofs systemd rw";
        for path in [
            ":nas",
            "/home/deck/NasRoot/one",
            "/srv/game",
            "/mnt/on-demand/game",
        ] {
            assert!(remote_path(Path::new(path), home, mounts), "{path}");
        }
        for path in ["/srv/local/game", "/srv2/game", "/home/deck/Games"] {
            assert!(!remote_path(Path::new(path), home, mounts), "{path}");
        }
    }
}
