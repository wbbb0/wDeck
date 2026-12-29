//! Plan only the selected read-only source. Reuse the same bounded walk for
//! the final comparison, without materializing a second copy of the plan.
use super::*;
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use wdeck_remote::{FileDetails, FileVersion, ListedVersion, Reader};

const PLAN_NAMES: usize = 16 * 1024 * 1024;

pub(super) struct Entry {
    pub local: PathBuf,
    pub item: RemoteItem,
    pub evidence: Option<FileEvidence>,
    pub directory: bool,
}

#[derive(Clone, Eq, PartialEq, serde::Serialize)]
pub(super) struct FileEvidence {
    pub stamp: FileDetails,
    pub birth: Option<(i64, i64)>,
}

pub(super) struct Plan {
    pub entries: Vec<Entry>,
    pub files: usize,
    pub total: Option<u64>,
    pub key: [u8; 32],
}

#[derive(Debug)]
pub(super) struct ChangedVolumeFamily;

impl std::fmt::Display for ChangedVolumeFamily {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("archive volume family changed")
    }
}

struct Scan<'a> {
    entries: Vec<Entry>,
    bytes: Option<u64>,
    files: usize,
    count: usize,
    reserved_entries: usize,
    names: usize,
    hash: Sha256,
    limits: storage::Limits,
    previous: Option<&'a [Entry]>,
    phase: Phase,
    protocol: &'a wdeck_protocol::NetworkProtocol,
    cancel: &'a Cancellation,
    report_entry: Option<&'a mut crate::discovery::Reporter>,
}

pub(super) struct Selection<'a> {
    mode: ImportMode,
    recovery: bool,
    report_entry: Option<&'a mut crate::discovery::Reporter>,
}

impl<'a> Selection<'a> {
    pub fn new(mode: ImportMode, recovery: bool) -> Self {
        Self {
            mode,
            recovery,
            report_entry: None,
        }
    }

    pub fn report_entries(mut self, report: &'a mut crate::discovery::Reporter) -> Self {
        if self.mode == ImportMode::Copy {
            self.report_entry = Some(report);
        }
        self
    }
}

/// Move at most one entry and its not-yet-created ancestors ahead at a
/// safe file boundary. Keep the original file number for every checkpoint.
/// RAR streams and recovery supplements always stay in their original order.
pub(super) fn order<'a>(
    entries: &'a [Entry],
    preferred: Option<&'a crate::icons::Preferred>,
) -> impl Iterator<Item = (usize, usize)> + 'a {
    let mut next = 0;
    let mut ordinal = 0;
    let mut last = None;
    let mut ahead = VecDeque::new();
    let mut handled = BTreeSet::new();
    let mut promoted = false;
    std::iter::from_fn(move || {
        if !promoted && preferred.is_some_and(|p| p.changed(&mut last)) {
            if let Some(target) = last.as_deref() {
                let mut file = ordinal;
                for (index, item) in entries.iter().enumerate().skip(next) {
                    if !item.directory && item.local == target {
                        ahead.push_back((index, file));
                        promoted = true;
                        break;
                    }
                    if item.directory && target.starts_with(&item.local) {
                        ahead.push_back((index, file));
                    }
                    file += usize::from(!item.directory);
                }
                if !promoted {
                    ahead.clear();
                }
            }
        }
        if let Some((index, file)) = ahead.pop_front() {
            handled.insert(index);
            return Some((index, file));
        }
        loop {
            let index = next;
            let entry = entries.get(index)?;
            let file = ordinal;
            next += 1;
            ordinal += usize::from(!entry.directory);
            if !handled.remove(&index) {
                return Some((index, file));
            }
        }
    })
}

impl Plan {
    pub fn archive_identity(
        &self,
        source: &RemoteSource,
        observed: &[(FileDetails, bool)],
    ) -> Result<std::collections::BTreeMap<PathBuf, [u8; 32]>> {
        ensure!(self.entries.len() == observed.len(), NetworkError::Invalid);
        self.entries
            .iter()
            .zip(observed)
            .map(|(entry, actual)| {
                let encoded = serde_json::to_vec(&(
                    source,
                    &entry.local,
                    &entry.item,
                    &entry.evidence,
                    actual,
                ))?;
                Ok((entry.local.clone(), Sha256::digest(encoded).into()))
            })
            .collect()
    }

    pub fn read(
        reader: &mut Reader,
        source: &RemoteSource,
        protocol: &wdeck_protocol::NetworkProtocol,
        selection: Selection<'_>,
        limits: storage::Limits,
        previous: Option<&[Entry]>,
        cancel: &Cancellation,
    ) -> Result<Self> {
        let Selection {
            mode,
            recovery,
            report_entry,
        } = selection;
        let parts = &source.location.parts;
        let name = parts.last().ok_or(NetworkError::Invalid)?;
        let listing = reader
            .selected_parent(parts, source.directory)
            .map_err(|error| {
                diagnostics::attach(error, Phase::Selection, Some(name), Reason::Network)
            })?;
        let phase = match (previous.is_some(), mode) {
            (true, ImportMode::ExtractRar) => Phase::ArchiveRecheck,
            (true, _) => Phase::DirectoryRecheck,
            (false, ImportMode::ExtractRar) => Phase::ArchiveScan,
            (false, _) => Phase::DirectoryScan,
        };
        let mut scan = Scan {
            entries: Vec::new(),
            bytes: Some(0),
            files: 0,
            count: 0,
            reserved_entries: 0,
            names: 0,
            hash: Sha256::new(),
            limits,
            previous,
            phase,
            protocol,
            cancel,
            report_entry,
        };
        scan.hash.update(b"wDeck download plan 1");
        scan.hash.update(serde_json::to_vec(&(source, mode))?);
        if source.directory {
            scan.tree(reader, parts, Path::new(""))?;
        } else if mode == ImportMode::ExtractRar {
            let family = volume_family(&listing, name, phase)?;
            let names = family
                .iter()
                .map(|item| item.name.as_str().into())
                .collect();
            let group = storage::archive_volumes(names, name.as_ref()).map_err(|error| {
                if matches!(
                    storage::issue(&error),
                    Issue::MissingVolume | Issue::Conflict
                ) {
                    error.context(ChangedVolumeFamily)
                } else {
                    error
                }
            })?;
            let mut volumes = group.data;
            if recovery {
                volumes.extend(group.recovery);
            }
            ensure!(
                volumes
                    .iter()
                    .any(|(original, _)| original == OsStr::new(name)),
                diagnostics::attach(
                    NetworkError::Changed,
                    Phase::Selection,
                    Some(name),
                    Reason::Network
                )
            );
            let mut indexed: HashMap<_, _> = listing
                .items
                .iter()
                .enumerate()
                .map(|(i, item)| (item.name.as_str(), (i, item)))
                .collect();
            for (original, local) in volumes {
                let original = original.to_str().ok_or(NetworkError::Invalid)?;
                let (index, item) = indexed.remove(original).ok_or(NetworkError::Changed)?;
                scan.reserve(Path::new(""), std::iter::once(item), 1)?;
                scan.push(
                    Path::new(&local),
                    item,
                    evidence(&listing, index, item, protocol),
                )?;
            }
        } else {
            let (index, item) = listing
                .items
                .iter()
                .enumerate()
                .find(|(_, item)| item.name == *name)
                .ok_or(NetworkError::Changed)?;
            scan.reserve(Path::new(""), std::iter::once(item), 1)?;
            scan.push(
                Path::new(name),
                item,
                evidence(&listing, index, item, protocol),
            )?;
        }
        if let Some(missing) = previous.and_then(|entries| entries.get(scan.count)) {
            verify_listing(&[&missing.item], &[], phase)?;
        }
        Ok(Self {
            entries: scan.entries,
            files: scan.files,
            total: scan.bytes,
            key: scan.hash.finalize().into(),
        })
    }
}

impl Scan<'_> {
    fn tree(&mut self, reader: &mut Reader, source: &[String], local: &Path) -> Result<()> {
        self.cancel.check()?;
        let name = source.last().map(String::as_str);
        let listing = reader
            .list(source)
            .map_err(|error| diagnostics::attach(error, self.phase, name, Reason::Network))?;
        if let Some(entry) = listing.omitted.first() {
            return Err(diagnostics::attach(
                NetworkError::UnsupportedEntry,
                self.phase,
                Some(&entry.name),
                Reason::Omitted {
                    count: listing.omitted.len(),
                },
            ));
        }
        // Reserve every sibling before stacking another remote listing.
        self.reserve(local, listing.items.iter(), listing.items.len())?;
        let mut ordered: Vec<_> = listing.items.iter().enumerate().collect();
        ordered.sort_unstable_by_key(|(_, item)| {
            (
                item.directory || storage::EntryKind::from_name(Path::new(&item.name)).is_none(),
                item.name.as_str(),
            )
        });
        for (i, item) in ordered {
            let next = local.join(&item.name);
            self.push(&next, item, evidence(&listing, i, item, self.protocol))?;
            if item.directory {
                if let Some(report) = &mut self.report_entry {
                    report.flush(false);
                }
                let mut remote = source.to_vec();
                remote.push(item.name.clone());
                self.tree(reader, &remote, &next)?;
            }
        }
        if let Some(report) = &mut self.report_entry {
            report.flush(false);
        }
        Ok(())
    }

    fn reserve<'a>(
        &mut self,
        local: &Path,
        items: impl Iterator<Item = &'a RemoteItem>,
        count: usize,
    ) -> Result<()> {
        self.reserved_entries = self
            .reserved_entries
            .checked_add(count)
            .filter(|entries| *entries <= self.limits.entries)
            .ok_or(NetworkError::Limit)?;
        let parent = local.as_os_str().len() + 1;
        for item in items {
            self.names = self
                .names
                .checked_add(parent + 2 * item.name.len())
                .filter(|bytes| *bytes <= PLAN_NAMES)
                .ok_or(NetworkError::Limit)?;
        }
        Ok(())
    }

    fn push(
        &mut self,
        local: &Path,
        item: &RemoteItem,
        metadata: Option<FileEvidence>,
    ) -> Result<()> {
        self.cancel.check()?;
        self.count += 1;
        if local.components().count() > self.limits.depth {
            return Err(NetworkError::Limit.into());
        }
        if !item.directory {
            self.files += 1;
            self.bytes = self
                .bytes
                .zip(item.size)
                .map(|(total, size)| {
                    total
                        .checked_add(size)
                        .filter(|bytes| *bytes <= self.limits.bytes)
                        .ok_or(NetworkError::Limit)
                })
                .transpose()?;
        }
        let encoded = serde_json::to_vec(&(local, item, &metadata))?;
        self.hash.update((encoded.len() as u64).to_le_bytes());
        self.hash.update(encoded);
        if let Some(previous) = self.previous {
            if let Some(entry) = previous.get(self.count - 1) {
                verify_listing(&[&entry.item], &[item], self.phase)?;
                if entry.local != local || entry.evidence != metadata {
                    return Err(diagnostics::attach(
                        NetworkError::Changed,
                        self.phase,
                        Some(&item.name),
                        Reason::Network,
                    ));
                }
            } else {
                verify_listing(&[], &[item], self.phase)?;
            }
        } else {
            if !item.directory {
                if let Some(report) = &mut self.report_entry {
                    report.record(local, item.size);
                }
            }
            self.entries.push(Entry {
                local: local.into(),
                item: item.clone(),
                evidence: metadata,
                directory: item.directory,
            });
        }
        Ok(())
    }
}

fn evidence(
    listing: &DirectoryListing,
    index: usize,
    item: &RemoteItem,
    protocol: &wdeck_protocol::NetworkProtocol,
) -> Option<FileEvidence> {
    use wdeck_protocol::NetworkProtocol;
    if item.directory {
        return None;
    }
    let reported = listing.versions.get(index).and_then(Option::as_ref);
    let (version, birth) = match (protocol, reported) {
        (NetworkProtocol::Smb { .. }, Some(ListedVersion::Smb { changed, birth })) => (
            FileVersion::Smb {
                change: *changed,
                number: None,
            },
            *birth,
        ),
        (NetworkProtocol::Smb { .. }, _) => (
            FileVersion::Smb {
                change: None,
                number: None,
            },
            None,
        ),
        (NetworkProtocol::WebDav, Some(ListedVersion::WebDav { etag })) => {
            (FileVersion::WebDav { etag: etag.clone() }, None)
        }
        (NetworkProtocol::WebDav, _) => (FileVersion::WebDav { etag: None }, None),
        (_, Some(ListedVersion::Ftp { unique })) => (
            FileVersion::Ftp {
                unique: unique.clone(),
            },
            None,
        ),
        _ => (FileVersion::Ftp { unique: None }, None),
    };
    Some(FileEvidence {
        stamp: FileDetails {
            size: item.size,
            modified: item.modified,
            version,
        },
        birth,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unchanged_listing_cannot_hide_a_new_file_number_or_head_only_validator() -> Result<()> {
        let item = RemoteItem {
            name: "set.part2.rar".into(),
            directory: false,
            size: Some(42),
            modified: Some((321, 0)),
        };
        let plan = Plan {
            entries: vec![Entry {
                local: "archive.part2.rar".into(),
                item,
                directory: false,
                evidence: None,
            }],
            files: 1,
            total: Some(42),
            key: [0; 32],
        };
        let mut location = ConnectionInfo::default().root();
        location.parts.push("set.part2.rar".into());
        let source = RemoteSource {
            location,
            directory: false,
        };
        let sign = |version| {
            plan.archive_identity(
                &source,
                &[(
                    FileDetails {
                        size: Some(42),
                        modified: Some((321, 0)),
                        version,
                    },
                    false,
                )],
            )
        };
        let smb = |n| FileVersion::Smb {
            change: Some((321, 0)),
            number: std::num::NonZeroU64::new(n),
        };
        assert_ne!(sign(smb(8))?, sign(smb(9))?);
        let dav = |tag: &str| FileVersion::WebDav {
            etag: Some(tag.into()),
        };
        assert_ne!(sign(dav("one"))?, sign(dav("two"))?);
        Ok(())
    }

    #[test]
    fn selecting_a_nested_entry_preserves_checkpoint_numbers_and_the_plan() {
        let paths = [
            ("a", false),
            ("b", false),
            ("dir", true),
            ("dir/c", false),
            ("dir/run.exe", false),
            ("tail", false),
        ];
        let entries: Vec<_> = paths
            .iter()
            .map(|&(name, directory)| Entry {
                local: name.into(),
                item: RemoteItem {
                    name: name.into(),
                    directory,
                    size: None,
                    modified: None,
                },
                directory,
                evidence: None,
            })
            .collect();
        let preferred = crate::icons::Preferred::default();
        let mut next = order(&entries, Some(&preferred));
        assert_eq!(next.next(), Some((0, 0)));
        preferred.select(Some(Path::new("dir/run.exe")));
        assert_eq!(
            next.collect::<Vec<_>>(),
            [(2, 2), (4, 3), (1, 1), (3, 2), (5, 4)]
        );
        assert_eq!(
            order(&entries, None).collect::<Vec<_>>(),
            [(0, 0), (1, 1), (2, 2), (3, 2), (4, 3), (5, 4)]
        );
    }

    #[test]
    fn reserve_counts_unvisited_siblings_before_descending() {
        let cancel = Cancellation::default();
        let mut scan = Scan {
            entries: Vec::new(),
            bytes: Some(0),
            files: 0,
            count: 0,
            reserved_entries: 0,
            names: 0,
            hash: Sha256::new(),
            limits: storage::Limits {
                entries: 4,
                ..storage::Limits::default()
            },
            previous: None,
            phase: Phase::DirectoryScan,
            protocol: &wdeck_protocol::NetworkProtocol::default(),
            cancel: &cancel,
            report_entry: None,
        };
        let item = RemoteItem {
            name: "queued".into(),
            directory: false,
            size: Some(0),
            modified: None,
        };
        scan.reserve(Path::new(""), std::iter::repeat_n(&item, 3), 3)
            .unwrap();
        assert_eq!(scan.count, 0);
        assert!(scan
            .reserve(Path::new("nested"), std::iter::repeat_n(&item, 2), 2)
            .is_err());
    }

    #[test]
    fn birth_changes_compare_as_new_evidence_even_when_mtime_and_change_are_constant() {
        let item = RemoteItem {
            name: "test.bin".into(),
            directory: false,
            size: Some(1),
            modified: Some((100, 0)),
        };
        let mut listing = DirectoryListing::default();
        listing.versions.push(Some(ListedVersion::Smb {
            changed: Some((999, 0)),
            birth: Some((90, 0)),
        }));
        let protocol = wdeck_protocol::NetworkProtocol::default();
        let before = evidence(&listing, 0, &item, &protocol).unwrap();
        listing.versions[0] = Some(ListedVersion::Smb {
            changed: Some((999, 0)),
            birth: Some((91, 0)),
        });
        assert!(before != evidence(&listing, 0, &item, &protocol).unwrap());
    }
}
