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
use wdeck_protocol::{Item, Listing};
use wdeck_storage::fs::Dir;

const CHILD_LIMIT: usize = 5000;
const SCAN_LIMIT: usize = 12_000;

fn home() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    if !local_path(&home) {
        return None;
    }
    // Canonicalize only the trust anchor selected by the login environment.
    // Fedora Atomic may mount the actual home under /var/home.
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

fn mount_points(table: &str) -> impl Iterator<Item = (PathBuf, bool)> + '_ {
    table.lines().filter_map(|line| {
        let (mounted, volume) = line.split_once(" - ")?;
        // Leave the filesystem-specific volume identifier and mount options
        // alone. They can contain usernames, share paths or credentials.
        let smb = matches!(volume.split_ascii_whitespace().next()?, "cifs" | "smb3");
        Some((
            unescape_mount(mounted.split_ascii_whitespace().nth(4)?)?,
            smb,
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

fn locations(home: Option<&Path>, user: Option<&str>, mountinfo: &str) -> Vec<Item> {
    let mut entries = Vec::new();
    if let Some(home) = home {
        entries.extend([
            location("主目录", home.into(), ""),
            location("游戏", home.join("Games"), ""),
            location("下载", home.join("Downloads"), ""),
            location("NAS", nas_location(home), "访问时连接"),
        ]);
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
        .filter(|(point, smb)| {
            if point
                .components()
                .any(|part| part.as_os_str().as_encoded_bytes().starts_with(b"."))
            {
                return false;
            }
            if *smb && point.file_name().is_some() && !point.starts_with("/run/media") {
                // Kernel mounts outside the removable media layout are also
                // selectable. Avoid surfacing a different user's home or a
                // private session. No stat, realpath or server query here.
                let personal = point.starts_with("/home") || point.starts_with("/var/home");
                return !point.starts_with("/run/user")
                    && (!personal || home.is_some_and(|root| point.starts_with(root)));
            }
            let under_media = point.starts_with("/media") && point != Path::new("/media");
            under_media
                || removable
                    .as_ref()
                    .is_some_and(|root| point.starts_with(root) && point != root)
        })
        .filter(|(point, _)| seen.insert(point.clone()))
        .take(CHILD_LIMIT - entries.len())
        .collect();
    mounts.sort_unstable();
    entries.extend(mounts.into_iter().filter_map(|(point, smb)| {
        let name = point.file_name()?.to_str()?.to_owned();
        Some(location(
            &name,
            point,
            if smb { "SMB · 已挂载" } else { "已挂载" },
        ))
    }));
    entries
}

/// Return a bounded snapshot. A blank path lists locations without accessing
/// any mount behind a shortcut. Other paths are explicit local read requests.
pub fn list(serial: u64, path: &Path, hidden: bool) -> Listing {
    if path.as_os_str().is_empty() {
        let table = read_mounts();
        let home = home();
        let user = std::env::var("USER").ok();
        return Listing {
            serial,
            path: PathBuf::new(),
            entries: locations(home.as_deref(), user.as_deref(), &table),
            error: String::new(),
            truncated: false,
        };
    }
    if !local_path(path)
        || path
            .components()
            .any(|part| part.as_os_str().to_str().is_some_and(private_component))
    {
        return Listing {
            serial,
            path: PathBuf::new(),
            entries: Vec::new(),
            error: "无法浏览该位置".into(),
            truncated: false,
        };
    }
    let opened = Dir::open(path);
    let result = opened.and_then(|directory| list_children(&directory, path, hidden));
    match result {
        Ok((entries, truncated)) => Listing {
            serial,
            path: path.into(),
            entries,
            error: String::new(),
            truncated,
        },
        Err(error) => Listing {
            serial,
            path: path.into(),
            entries: Vec::new(),
            truncated: false,
            error: match error.kind() {
                io::ErrorKind::NotFound => "位置不存在或未挂载",
                io::ErrorKind::PermissionDenied => "无权读取该位置",
                _ => "无法读取该位置",
            }
            .into(),
        },
    }
}

fn list_children(directory: &Dir, path: &Path, hidden: bool) -> io::Result<(Vec<Item>, bool)> {
    let mut entries = Vec::new();
    let mut truncated = false;
    for (scanned, entry) in directory.read_dir()?.enumerate() {
        if scanned >= SCAN_LIMIT || entries.len() >= CHILD_LIMIT {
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
        entries.push(Item {
            name: name.into(),
            path: path.join(name),
            directory: kind.is_dir(),
            size: None,
            detail,
            icon: String::new(),
        });
    }
    entries.sort_by_cached_key(|entry| {
        (
            !entry.directory,
            entry.name.to_lowercase(),
            entry.name.clone(),
        )
    });
    Ok((entries, truncated))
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
        let entries = locations(Some(Path::new("/unmounted/home")), Some("deck"), table);
        assert!(entries
            .iter()
            .any(|entry| entry.path == Path::new("/unmounted/home/NasRoot")));
        assert!(entries.iter().any(|entry| entry.name == "USB Disk"));
        assert!(entries.iter().any(|entry| entry.name == "archive"));
        assert!(entries
            .iter()
            .any(|entry| entry.name == "Storage Box" && entry.detail.contains("SMB")));
        assert_eq!(entries.iter().filter(|e| e.name == "content").count(), 1);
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
        let normal = list(91, root.path(), false);
        assert_eq!(normal.serial, 91);
        assert_eq!(
            normal
                .entries
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            ["games", "作品.exe"]
        );
        let hidden = list(92, root.path(), true);
        assert_eq!(hidden.entries.len(), 3);
        assert!(!list(93, &root.path().join("outside"), true)
            .error
            .is_empty());
    }

    #[test]
    fn nas_shortcut_reads_only_the_link_and_uses_an_allowed_mount_target() {
        let home = tempfile::tempdir().unwrap();
        let link = home.path().join("NasRoot");
        let target = Path::new("/var/mnt/smb/synthetic-never-mounted-fixture");
        symlink(target, &link).unwrap();
        let entries = locations(Some(home.path()), Some("deck"), "");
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
    fn listing_cap_reports_truncation() {
        let root = tempfile::tempdir().unwrap();
        for index in 0..=CHILD_LIMIT {
            fs::write(root.path().join(format!("entry-{index}")), []).unwrap();
        }
        let result = list(1, root.path(), false);
        assert!(result.truncated);
        assert_eq!(result.entries.len(), CHILD_LIMIT);
    }
}
