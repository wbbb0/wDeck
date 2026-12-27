use crate::FileStamp;
use serde::{Deserialize, Serialize};

pub type ModificationTime = (i64, i64);

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileDetails {
    pub size: Option<u64>,
    pub modified: Option<ModificationTime>,
    pub version: FileVersion,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum FileVersion {
    Smb {
        change: Option<ModificationTime>,
        number: Option<std::num::NonZeroU64>,
    },
    WebDav {
        etag: Option<Box<str>>,
    },
    Ftp {
        unique: Option<Box<str>>,
    },
}

impl From<FileStamp> for FileDetails {
    fn from(stamp: FileStamp) -> Self {
        Self {
            size: Some(stamp.size),
            modified: Some(stamp.modified),
            version: FileVersion::Smb {
                change: stamp.changed,
                number: stamp.file_number,
            },
        }
    }
}

impl FileDetails {
    pub fn is_webdav_strong(&self) -> bool {
        self.size.is_some()
            && matches!(&self.version, FileVersion::WebDav { etag: Some(tag) } if strong_etag(tag))
    }

    /// Absent attributes are unknown, whereas a known strong identifier must
    /// match before any received body can be delivered.
    pub fn permits(&self, opened: &Self) -> bool {
        match (&self.version, &opened.version) {
            (FileVersion::Smb { .. }, FileVersion::Smb { .. }) => self == opened,
            (FileVersion::WebDav { etag: want }, FileVersion::WebDav { etag: have }) => {
                self.size
                    .zip(opened.size)
                    .is_none_or(|(want, have)| want == have)
                    && self
                        .modified
                        .zip(opened.modified)
                        .is_none_or(|(want, have)| want == have)
                    && want.as_ref().is_none_or(|want| have.as_ref() == Some(want))
            }
            (FileVersion::Ftp { .. }, FileVersion::Ftp { .. }) => self == opened,
            _ => false,
        }
    }
}

pub fn strong_etag(tag: &str) -> bool {
    let bytes = tag.as_bytes();
    (2..=256).contains(&bytes.len())
        && bytes.first() == Some(&b'"')
        && bytes.last() == Some(&b'"')
        && bytes[1..bytes.len() - 1]
            .iter()
            .all(|&b| b == 0x21 || (0x23..=0x7e).contains(&b) || b >= 0x80)
}
