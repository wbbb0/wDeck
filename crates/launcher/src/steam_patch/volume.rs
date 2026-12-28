//! Namespace paths can hide physical containment across bind mounts. As in
//! storage's local_mount_path, resolve only the record of the open descriptor.
use super::{Result, SteamRoot, UNKNOWN};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    ops::Range,
    os::unix::ffi::OsStringExt,
    path::{Component, Path, PathBuf},
};

pub(super) struct Mounts {
    bytes: Vec<u8>,
    records: BTreeMap<u64, Range<usize>>,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct VolumePath {
    device: u64,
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

    pub(super) fn locate(&self, root: &SteamRoot) -> Result<VolumePath> {
        let (mount, device) = root.mount_device().ok_or(UNKNOWN)?;
        let record = self.records.get(&mount).ok_or(UNKNOWN)?;
        let mut fields = self.bytes[record.clone()].split(|&b| b == b' ');
        let expected = format!("{}:{}", libc::major(device), libc::minor(device));
        if fields.nth(1) != Some(expected.as_bytes()) {
            return Err(UNKNOWN);
        }
        let base = decode(fields.next().ok_or(UNKNOWN)?)?;
        let point = decode(fields.next().ok_or(UNKNOWN)?)?;
        fields.find(|&field| field == b"-").ok_or(UNKNOWN)?;
        // Match storage's local filesystems. Remote or unknown mounts cannot
        // establish a unique local relationship between two installations.
        match fields.next().ok_or(UNKNOWN)? {
            b"ext2" | b"ext3" | b"ext4" | b"btrfs" | b"f2fs" | b"xfs" | b"zfs" | b"bcachefs"
            | b"vfat" | b"msdos" | b"exfat" | b"ntfs3" | b"ntfs" | b"tmpfs" | b"overlay" => {}
            _ => return Err(UNKNOWN),
        }
        let relative = root.path().strip_prefix(point).map_err(|_| UNKNOWN)?;
        Ok(VolumePath {
            device,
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
    fn trusts_only_the_open_mount_device_and_local_path() {
        let temp = tempfile::tempdir().unwrap();
        let root = SteamRoot::capture(temp.path()).unwrap();
        let (id, device) = root.mount_device().unwrap();
        let dev = format!("{}:{}", libc::major(device), libc::minor(device));
        let locate = |device: &str, point: &str, kind: &str| {
            let line = format!("{id} 1 {device} /nested\\040root {point} rw - {kind} source rw\n");
            Mounts::parse(line.into_bytes(), &|| false)
                .unwrap()
                .locate(&root)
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
