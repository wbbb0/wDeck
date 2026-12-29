//! Per-operation positive evidence for hash-addressed, immutable objects.
//! No bytes, negative lookups, mutable leases or write permits are cached.
use crate::{
    strong_etag, DirectoryListing, FileDetails, FileVersion, ListedVersion, ModificationTime,
    MAX_LIST,
};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

const MAX_DIRECTORIES: usize = 3;
const LIFETIME: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub(super) enum Evidence {
    Dav(FileDetails),
    Smb {
        size: u64,
        modified: ModificationTime,
        changed: Option<ModificationTime>,
    },
}

impl Evidence {
    pub(super) fn matches_smb(&self, opened: &FileDetails) -> bool {
        let Self::Smb {
            size,
            modified,
            changed,
        } = self
        else {
            return false;
        };
        matches!(opened.version, FileVersion::Smb { change, .. } if changed.is_none() || *changed == change)
            && Some(*size) == opened.size
            && Some(*modified) == opened.modified
    }
}

struct Directory {
    path: Vec<String>,
    listed: Instant,
    entries: HashMap<Box<str>, Evidence>,
}

#[derive(Default)]
pub(super) struct Listings {
    session: Weak<()>,
    directories: VecDeque<Directory>,
}

fn hex(name: &str, len: usize) -> bool {
    name.len() == len
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn immutable(path: &[String]) -> bool {
    matches!(path, [root, game, kind]
        if root == "sync-v1" && hex(game, 32)
        && matches!(kind.as_str(), "versions" | "chunks" | "trees" | "manifests"))
}

impl Listings {
    // Called after obtaining the transfer lane, before any lookup.
    pub(super) fn bind(&mut self, session: &Arc<()>) {
        let session = Arc::downgrade(session);
        if !self.session.ptr_eq(&session) {
            self.directories.clear();
            self.session = session;
        }
        self.directories
            .retain(|dir| dir.listed.elapsed() < LIFETIME);
    }

    pub(super) fn get(&self, path: &[String], name: &str) -> Option<Evidence> {
        self.directories
            .iter()
            .find(|dir| dir.path == path)?
            .entries
            .get(name)
            .cloned()
    }

    pub(super) fn refresh(&mut self, path: &[String], listing: Option<&DirectoryListing>) {
        self.directories.retain(|dir| !dir.path.starts_with(path));
        let Some(listing) = listing else { return };
        if !immutable(path)
            || !listing.omitted.is_empty()
            || listing.items.len() > MAX_LIST
            || listing.items.len() != listing.versions.len()
        {
            return;
        }
        // The reader rejects duplicate names. Requiring canonical lowercase
        // digests here also excludes case aliases and unrecognized entries.
        let mut entries = HashMap::new();
        for (item, version) in listing.items.iter().zip(&listing.versions) {
            if item.name.starts_with(".wdeck-") {
                continue;
            }
            if item.directory || !hex(&item.name, 64) {
                return;
            }
            let proof = match version {
                Some(ListedVersion::WebDav { etag: Some(tag) }) if strong_etag(tag) => {
                    Evidence::Dav(FileDetails {
                        size: item.size,
                        modified: item.modified,
                        version: FileVersion::WebDav {
                            etag: Some(tag.clone()),
                        },
                    })
                }
                Some(ListedVersion::Smb { changed, .. }) => {
                    let (Some(size), Some(modified)) = (item.size, item.modified) else {
                        continue;
                    };
                    Evidence::Smb {
                        size,
                        modified,
                        changed: *changed,
                    }
                }
                _ => continue,
            };
            entries.insert(item.name.as_str().into(), proof);
        }
        if entries.is_empty() {
            return;
        }
        // At most one protocol listing's worth of entries across the three
        // active directories. Keys are 64 bytes and strong tags at most 256.
        while self.directories.len() >= MAX_DIRECTORIES
            || self
                .directories
                .iter()
                .map(|d| d.entries.len())
                .sum::<usize>()
                + entries.len()
                > MAX_LIST
        {
            self.directories.pop_front();
        }
        self.directories.push_back(Directory {
            path: path.to_vec(),
            listed: Instant::now(),
            entries,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Omission, OmittedEntry};
    use wdeck_protocol::RemoteItem;

    fn path(kind: &str) -> [String; 3] {
        ["sync-v1".into(), "a".repeat(32), kind.into()]
    }

    fn listing() -> DirectoryListing {
        DirectoryListing {
            items: vec![RemoteItem {
                name: "b".repeat(64),
                directory: false,
                size: Some(8),
                modified: Some((100, 0)),
            }],
            versions: vec![Some(ListedVersion::WebDav {
                etag: Some("\"strong\"".into()),
            })],
            ..Default::default()
        }
    }

    #[test]
    fn only_exact_immutable_entries_with_evidence_are_reused() {
        let mut cache = Listings::default();
        let dir = path("chunks");
        let id = "b".repeat(64);
        let mut items = listing();
        cache.refresh(&dir, Some(&items));
        assert!(cache.get(&dir, &id).is_some());
        assert!(cache.get(&dir, &"c".repeat(64)).is_none());
        assert!(cache.get(&path("versions"), &id).is_none());
        let mut different = dir.clone();
        different[1] = "f".repeat(32);
        assert!(cache.get(&different, &id).is_none());
        let lease = path("leases");
        cache.refresh(&lease, Some(&items));
        assert!(cache.get(&lease, &id).is_none());
        items.versions[0] = Some(ListedVersion::WebDav {
            etag: Some("W/\"weak\"".into()),
        });
        cache.refresh(&dir, Some(&items));
        assert!(cache.get(&dir, &id).is_none());
        let mut items = listing();
        items.omitted.push(OmittedEntry {
            name: "link".into(),
            reason: Omission::UnsupportedType,
        });
        cache.refresh(&dir, Some(&items));
        assert!(cache.get(&dir, &id).is_none());
        items.omitted.clear();
        let mut alias = items.items[0].clone();
        alias.name.make_ascii_uppercase();
        items.items.push(alias);
        items.versions.push(items.versions[0].clone());
        cache.refresh(&dir, Some(&items));
        assert!(cache.get(&dir, &id).is_none());
    }

    #[test]
    fn expiry_reconnect_and_new_ancestor_listing_discard_old_names() {
        let mut cache = Listings::default();
        let session = Arc::new(());
        cache.bind(&session);
        let dir = path("versions");
        let id = "b".repeat(64);
        cache.refresh(&dir, Some(&listing()));
        cache.bind(&session);
        assert!(cache.get(&dir, &id).is_some());
        cache.refresh(&dir[..2], None);
        assert!(cache.get(&dir, &id).is_none());
        cache.refresh(&dir, Some(&listing()));
        cache.directories[0].listed -= LIFETIME;
        cache.bind(&session);
        assert!(cache.get(&dir, &id).is_none());
        cache.refresh(&dir, Some(&listing()));
        cache.bind(&Arc::new(()));
        assert!(cache.get(&dir, &id).is_none());
    }

    #[test]
    fn smb_rechecks_opened_size_time_and_change_stamp() {
        let mut cache = Listings::default();
        let dir = path("trees");
        let mut items = listing();
        items.versions[0] = Some(ListedVersion::Smb {
            changed: Some((110, 0)),
            birth: None,
        });
        cache.refresh(&dir, Some(&items));
        let proof = cache.get(&dir, &"b".repeat(64)).unwrap();
        let mut opened = FileDetails {
            size: Some(8),
            modified: Some((100, 0)),
            version: FileVersion::Smb {
                change: Some((110, 0)),
                number: None,
            },
        };
        assert!(proof.matches_smb(&opened));
        opened.size = Some(9);
        assert!(!proof.matches_smb(&opened));
        opened.size = Some(8);
        opened.modified = Some((101, 0));
        assert!(!proof.matches_smb(&opened));
        opened.modified = Some((100, 0));
        opened.version = FileVersion::Smb {
            change: None,
            number: None,
        };
        assert!(!proof.matches_smb(&opened));
    }
}
