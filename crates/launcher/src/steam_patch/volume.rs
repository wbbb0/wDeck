//! Namespace paths can hide physical containment across bind mounts. As in
//! storage's local_mount_path, resolve only the record of the open descriptor.
use super::{LauncherError, Result, SteamRoot};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs::File,
    ops::Range,
    os::{fd::AsRawFd, unix::ffi::OsStringExt},
    path::{Component, Path, PathBuf},
};

const UNKNOWN: LauncherError = LauncherError::SteamMountUnavailable;

pub(super) struct Mounts {
    bytes: Vec<u8>,
    records: BTreeMap<u64, Range<usize>>,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct VolumePath {
    device: (u32, u32),
    path: PathBuf,
}

impl VolumePath {
    pub(super) fn contains(&self, other: &Self) -> bool {
        self.device == other.device && other.path.starts_with(&self.path)
    }

    // Only for descendants resolved with RESOLVE_NO_XDEV.
    pub(super) fn child(&self, relative: &Path) -> Self {
        Self {
            device: self.device,
            path: self.path.join(relative),
        }
    }
}

impl Mounts {
    pub(super) fn read(stopped: &dyn Fn() -> bool) -> Result<Self> {
        let bytes = crate::read_bounded(Path::new("/proc/self/mountinfo"), 16 * 1024 * 1024)
            .map_err(|_| UNKNOWN)?;
        Self::parse(bytes, stopped)
    }

    // One pass per snapshot, even when the library index spans many mounts.
    fn parse(bytes: Vec<u8>, stopped: &dyn Fn() -> bool) -> Result<Self> {
        let mut records = BTreeMap::new();
        let mut start = 0;
        for (i, line) in bytes.split_inclusive(|&b| b == b'\n').enumerate() {
            if i == 65_536 || (i % 256 == 0 && stopped()) {
                return Err(UNKNOWN);
            }
            let line = line.strip_suffix(b"\n").ok_or(UNKNOWN)?;
            let space = line.iter().position(|&b| b == b' ').ok_or(UNKNOWN)?;
            let id = std::str::from_utf8(&line[..space])
                .ok()
                .and_then(|s| s.parse().ok())
                .ok_or(UNKNOWN)?;
            let end = start + line.len();
            if records.insert(id, start + space + 1..end).is_some() {
                return Err(UNKNOWN);
            }
            start = end + 1;
        }
        Ok(Self { bytes, records })
    }

    pub(super) fn locate(&self, root: &SteamRoot, directory: &File) -> Result<VolumePath> {
        let (mount, device) = root.mount_device().ok_or(UNKNOWN)?;
        self.resolve(mount, device, root.path(), || {
            let mut stats = std::mem::MaybeUninit::<libc::statfs>::uninit();
            // SAFETY: fstatfs initializes stats on success. This is the same
            // descriptor from which SteamRoot captured mnt_id and st_dev.
            unsafe {
                libc::fstatfs(directory.as_raw_fd(), stats.as_mut_ptr()) == 0
                    && stats.assume_init().f_type == libc::BTRFS_SUPER_MAGIC
            }
        })
    }

    fn resolve(
        &self,
        mount: u64,
        device: u64,
        path: &Path,
        btrfs: impl FnOnce() -> bool,
    ) -> Result<VolumePath> {
        let record = self.records.get(&mount).ok_or(UNKNOWN)?;
        let mut fields = self.bytes[record.clone()].split(|&b| b == b' ');
        let (major, minor) = std::str::from_utf8(fields.nth(1).ok_or(UNKNOWN)?)
            .ok()
            .and_then(|s| s.split_once(':'))
            .ok_or(UNKNOWN)?;
        let volume = (
            major.parse().map_err(|_| UNKNOWN)?,
            minor.parse().map_err(|_| UNKNOWN)?,
        );
        let base = decode(fields.next().ok_or(UNKNOWN)?)?;
        let point = decode(fields.next().ok_or(UNKNOWN)?)?;
        fields.find(|&field| field == b"-").ok_or(UNKNOWN)?;
        // Match storage's local filesystems. Remote or unknown mounts cannot
        // establish a unique local relationship between two installations.
        match fields.next().ok_or(UNKNOWN)? {
            // Btrfs reports st_dev per subvolume. A NO_XDEV descent may
            // cross subvolumes, but stays in the mount's physical tree.
            // Keep st_dev paired with inode in SteamRoot for revalidation.
            b"btrfs" if btrfs() => {}
            b"ext2" | b"ext3" | b"ext4" | b"f2fs" | b"xfs" | b"zfs" | b"bcachefs" | b"vfat"
            | b"msdos" | b"exfat" | b"ntfs3" | b"ntfs" | b"tmpfs" | b"overlay"
                if volume == (libc::major(device), libc::minor(device)) => {}
            _ => return Err(UNKNOWN),
        }
        let relative = path.strip_prefix(point).map_err(|_| UNKNOWN)?;
        Ok(VolumePath {
            device: volume,
            path: base.join(relative),
        })
    }
}

fn decode(raw: &[u8]) -> Result<PathBuf> {
    let mut bytes = Vec::with_capacity(raw.len());
    let mut input = raw.iter().copied();
    while let Some(byte) = input.next() {
        if byte != b'\\' {
            bytes.push(byte);
            continue;
        }
        let mut value = 0u8;
        for _ in 0..3 {
            let digit = input
                .next()
                .filter(|b| (b'0'..=b'7').contains(b))
                .ok_or(UNKNOWN)?;
            value = value.checked_mul(8).ok_or(UNKNOWN)? + (digit - b'0');
        }
        bytes.push(value);
    }
    let path = PathBuf::from(OsString::from_vec(bytes));
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return Err(UNKNOWN);
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_ambiguous_or_incomplete_tables_and_invalid_escapes() {
        let line = b"11 3 8:1 / /test rw - ext4 /dev/test rw\n";
        assert!(Mounts::parse(line.repeat(2), &|| false).is_err());
        assert!(Mounts::parse(line[..line.len() - 1].to_vec(), &|| false).is_err());
        assert!(Mounts::parse(line.to_vec(), &|| true).is_err());
        assert_eq!(
            decode(br"/nested\040library/\134").unwrap(),
            Path::new("/nested library/\\")
        );
        for bad in [
            b"/bad\\77".as_slice(),
            br"/bad\777",
            b"relative",
            b"/a/../b",
        ] {
            assert!(decode(bad).is_err());
        }
    }

    #[test]
    fn btrfs_uses_the_mount_tree_across_subvolumes_and_aliases() {
        let table = b"10 1 0:31 /home /home rw - btrfs source rw\n\
                      11 1 0:31 /home/Steam/steamapps /alias rw - btrfs source rw\n\
                      12 1 0:32 /home/Steam/steamapps /other rw - btrfs source rw\n\
                      13 1 0:xx / /broken rw - btrfs source rw\n";
        let mounts = Mounts::parse(table.to_vec(), &|| false).unwrap();
        let resolve = |id, dev, path: &str| {
            mounts.resolve(id, libc::makedev(0, dev), Path::new(path), || true)
        };
        let library = resolve(10, 41, "/home/Steam").unwrap();
        let game = resolve(10, 42, "/home/Steam/steamapps/common/Game").unwrap();
        assert_eq!(game, library.child(Path::new("steamapps/common/Game")));
        assert!(library.contains(&game));
        assert_eq!(game, resolve(11, 42, "/alias/common/Game").unwrap());
        assert!(game.contains(&resolve(11, 43, "/alias/common/Game/Nested").unwrap()));
        assert!(!library.contains(&resolve(12, 44, "/other/common/Game").unwrap()));
        assert!(resolve(13, 42, "/broken").is_err());
        assert!(resolve(99, 42, "/home/Steam").is_err());
        assert!(mounts
            .resolve(10, 41, Path::new("/home/Steam"), || false)
            .is_err());
    }

    #[test]
    fn trusts_only_the_open_mount_device_and_local_path() {
        let temp = tempfile::tempdir().unwrap();
        let root = SteamRoot::capture(temp.path()).unwrap();
        let (id, device) = root.mount_device().unwrap();
        let dev = format!("{}:{}", libc::major(device), libc::minor(device));
        let locate = |device: &str, point: &str, kind: &str| {
            let line = format!("{id} 1 {device} /nested\\040root {point} rw - {kind} source rw\n");
            Mounts::parse(line.into_bytes(), &|| false)
                .unwrap()
                .locate(&root, &File::open(root.path()).unwrap())
        };
        assert!(locate("0:0", "/", "ext4").is_err());
        assert!(locate(&dev, "/", "fuse.example").is_err());
        assert!(locate(&dev, "/elsewhere", "ext4").is_err());
        let path = locate(&dev, "/", "ext4").unwrap();
        assert_eq!(
            path.path,
            Path::new("/nested root").join(root.path().strip_prefix("/").unwrap())
        );
    }
}
