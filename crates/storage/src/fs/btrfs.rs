//! Btrfs distinguishes subvolumes even where openat2 sees a single mount.
//! Linux c2a74ed0494c also folded the block device number into statfs for
//! single-device filesystems. That part is not stable across boots.
use super::{check, Dir, RootIdentity};
use serde::{Deserialize, Serialize};
use std::{fs::File, io, os::fd::AsRawFd};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub struct BtrfsVolume {
    pub filesystem: Uuid,
    pub subvolume: Uuid,
    pub tree: u64,
}

fn filesystem(file: &File) -> io::Result<(Uuid, u64)> {
    // BTRFS_IOC_FS_INFO. The 1 KiB UAPI starts with max_id, num_devices, fsid.
    let mut info = [0_u64; 128];
    check(unsafe { libc::ioctl(file.as_raw_fd(), 0x8400_941f, info.as_mut_ptr()) })?;
    let uuid = uuid_at(&info, 2);
    if uuid.is_nil() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok((uuid, info[1]))
}

fn uuid_at(words: &[u64], offset: usize) -> Uuid {
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&words[offset].to_ne_bytes());
    bytes[8..].copy_from_slice(&words[offset + 1].to_ne_bytes());
    Uuid::from_bytes(bytes)
}

// O_PATH cannot be used for ioctls. Reopen the pinned inode, never its name.
fn descriptor(file: &File) -> io::Result<File> {
    let metadata = file.metadata()?;
    if !metadata.is_dir() && !metadata.is_file() {
        return Err(io::ErrorKind::Unsupported.into());
    }
    File::open(Dir::descriptor_path(file))
}

pub(crate) fn filesystem_uuid(file: &File) -> io::Result<Uuid> {
    Ok(filesystem(&descriptor(file)?)?.0)
}

fn volume(file: &File, recovery: bool) -> io::Result<BtrfsVolume> {
    let fd = descriptor(file)?;
    let (filesystem, count) = filesystem(&fd)?;
    // BTRFS_IOC_GET_SUBVOL_INFO. On 64-bit Linux the 504-byte output begins
    // with treeid and has UUID, parent UUID, received UUID at 296, 312, 328.
    let mut info = [0_u64; 63];
    check(unsafe { libc::ioctl(fd.as_raw_fd(), 0x81f8_943c, info.as_mut_ptr()) })?;
    let subvolume = uuid_at(&info, 37);
    if info[0] == 0 || (recovery && (count != 1 || subvolume.is_nil() || info[39..43] != [0; 4])) {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(BtrfsVolume {
        filesystem,
        subvolume,
        tree: info[0],
    })
}

pub(super) fn stable_id(file: &File) -> io::Result<[u8; 8]> {
    Ok(volume(file, false)?.id(0))
}

impl BtrfsVolume {
    // Keep the original Linux btrfs_statfs representation compatible. The two
    // fields are stored in host order, but the UUID words use network order.
    fn id(self, device: u32) -> [u8; 8] {
        let (hi, lo) = self.filesystem.as_u64_pair();
        let key = hi ^ lo ^ self.tree ^ u64::from(device);
        let mut bytes = [0; 8];
        bytes[..4].copy_from_slice(&((key >> 32) as u32).to_ne_bytes());
        bytes[4..].copy_from_slice(&(key as u32).to_ne_bytes());
        bytes
    }

    /// For an explicit offline recovery only. Each device number must have
    /// been independently verified for this exact volume, never guessed from
    /// a partial match. This grants no new access to published files.
    pub fn recover_origin(
        self,
        path: &std::path::Path,
        anchor: &Dir,
        old: &RootIdentity,
        devices: &[(u32, u32)],
    ) -> io::Result<RootIdentity> {
        let dir = RootIdentity::open_local_dir(path)?;
        let current = RootIdentity::from_dir(&dir)?;
        if current.filesystem_type != libc::BTRFS_SUPER_MAGIC as u32
            || dir.mount_id()? != anchor.mount_id()?
            || volume(&dir.0, true)? != self
            || !self.recognizes(&current, old, devices)
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(current)
    }

    fn recognizes(
        self,
        current: &RootIdentity,
        old: &RootIdentity,
        devices: &[(u32, u32)],
    ) -> bool {
        if current.birth_time.is_none() || current.filesystem_id != self.id(0) {
            return false;
        }
        let mut prior = current.clone();
        prior.filesystem_id = old.filesystem_id;
        if &prior != old {
            return false;
        }
        old == current
            || devices.iter().any(|&(major, minor)| {
                // Linux huge_encode_dev uses the new_encode_dev 12:20 layout.
                major > 0
                    && major < 4096
                    && minor < 1 << 20
                    && self.id((major << 8) | (minor & 255) | ((minor & !255) << 12))
                        == old.filesystem_id
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_statfs_keeps_both_uuid_halves_and_the_subvolume() {
        let volume = BtrfsVolume {
            filesystem: Uuid::from_u64_pair(0x0123456789abcdef, 0xfedcba9876543210),
            subvolume: Uuid::new_v4(),
            tree: 0x1234_5678_9abc_def0,
        };
        let stable = volume.id(0);
        assert_eq!(&stable[..4], &0xedcb_a987u32.to_ne_bytes());
        assert_eq!(&stable[4..], &0x6543_210fu32.to_ne_bytes());
        assert_ne!(
            stable,
            BtrfsVolume {
                tree: volume.tree + 1,
                ..volume
            }
            .id(0)
        );
        assert_ne!(
            stable,
            BtrfsVolume {
                filesystem: Uuid::new_v4(),
                ..volume
            }
            .id(0)
        );
    }

    #[test]
    fn only_the_exact_proven_device_variation_can_be_repaired() {
        let volume = BtrfsVolume {
            filesystem: Uuid::new_v4(),
            subvolume: Uuid::new_v4(),
            tree: 400,
        };
        let current = RootIdentity {
            filesystem_type: libc::BTRFS_SUPER_MAGIC as u32,
            filesystem_id: volume.id(0),
            inode: 349,
            birth_time: Some((123, 456)),
            volume_uuid: None,
        };
        let old = RootIdentity {
            filesystem_id: volume.id(0x10_0807),
            ..current.clone()
        };
        let proof = [(8, 263)];
        assert!(volume.recognizes(&current, &current, &proof));
        assert!(volume.recognizes(&current, &old, &proof));
        assert!(!volume.recognizes(&current, &old, &[(8, 262)]));
        assert!(!volume.recognizes(&current, &old, &[(8, 263 + (1 << 20))]));
        for bad in [
            RootIdentity {
                inode: 350,
                ..old.clone()
            },
            RootIdentity {
                birth_time: Some((123, 458)),
                ..old.clone()
            },
            RootIdentity {
                filesystem_type: 0,
                ..old.clone()
            },
            RootIdentity {
                filesystem_id: volume.id(0x10_0807 ^ 0x10000),
                ..old.clone()
            },
        ] {
            assert!(!volume.recognizes(&current, &bad, &proof));
        }
        let weak = RootIdentity {
            birth_time: None,
            ..current
        };
        assert!(!volume.recognizes(&weak, &weak, &proof));
    }
}
