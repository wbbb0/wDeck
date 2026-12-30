//! Network selection is separate from the local picker. The storage job
//! always refers to its own local artifact, including during recovery.
use super::*;
use crate::diagnostics::{self, EntryChange, EntryMetadata, Phase, Reason};
use sha2::{Digest, Sha256};
use std::borrow::Borrow;
use wdeck_protocol::{ConnectionInfo, NetworkError, NetworkProtocol, RemoteItem, RemoteSource};
use wdeck_remote::{Client, DirectoryListing, FileDetails, FileVersion, LoginRevision, Pool};

mod plan;

/// The preview and both download checks must agree about the selected family,
/// including a blocked final volume that would otherwise look like a shorter set.
pub fn remote_volume_family<'a>(
    listing: &'a DirectoryListing,
    name: &str,
) -> wdeck_remote::Result<Vec<&'a wdeck_protocol::RemoteItem>> {
    let group = storage::source_volume_group(Path::new(name)).ok_or(NetworkError::Invalid)?;
    let belongs = |candidate: &str| {
        storage::source_volume_group(Path::new(candidate)).as_ref() == Some(&group)
    };
    if listing.omitted.iter().any(|entry| belongs(&entry.name)) {
        return Err(NetworkError::UnsupportedEntry);
    }
    Ok(listing
        .items
        .iter()
        .filter(|entry| {
            !entry.directory
                && (belongs(&entry.name) || storage::recovery_volume_for(name, &entry.name))
        })
        .collect())
}

#[derive(Default)]
pub(super) struct Network {
    pub pool: Pool,
    pub connections: Vec<ConnectionInfo>,
    pub credentials: HashMap<String, String>,
    pub sampled: HashMap<String, (u64, RemoteSource, LoginRevision)>,
    pub active: Option<Active>,
}
pub(super) struct Download {
    pub source: RemoteSource,
    protocol: NetworkProtocol,
    client: Option<Client>,
    password: Option<String>,
    sample: Option<LoginRevision>,
}
impl Workflow {
    pub fn set_connections(&mut self, pool: Pool, connections: Vec<ConnectionInfo>) {
        self.network.pool = pool;
        self.network.connections = connections;
    }
    /// Invalidate typed retries which have not acquired their transfer slot yet.
    /// Running work already holds a revocable Client owned by the shared pool.
    pub fn revoke_network_login(&mut self, connection: &str) {
        self.revoke_remote_discovery(connection);
        self.revoke_early_icons(Some(connection));
        self.network
            .sampled
            .retain(|_, (_, source, _)| source.location.key != connection);
        self.network.credentials.retain(|id, _| {
            self.tasks
                .get(id)
                .and_then(|task| task.remote.as_ref())
                .is_some_and(|source| source.location.key != connection)
        });
    }
    pub fn transferring(&self, key: &str) -> bool {
        self.tasks.values().any(|t| {
            t.remote.as_ref().is_some_and(|r| r.location.key == key)
                && matches!(t.step, Step::Creating | Step::Preparing)
                && t.issue.is_none()
        })
    }
    pub fn picking_network_source(&self, key: &str) -> bool {
        self.is_draft(key) && self.pickers.get(key) == Some(&Pick::Source)
    }
    /// A picker can outlive a foreground handoff, but not a changed draft.
    pub fn network_source_revision(&self, key: &str) -> Option<u64> {
        self.picking_network_source(key)
            .then(|| self.tasks[key].revision)
    }

    pub fn network_source(
        &mut self,
        db: &Connection,
        picker: Option<&str>,
        source: RemoteSource,
        summary: Option<String>,
    ) -> Result<Vec<Outcome>> {
        self.network_source_with_hint(db, picker, source, summary, None)
    }

    pub fn network_source_with_hint(
        &mut self,
        db: &Connection,
        picker: Option<&str>,
        source: RemoteSource,
        summary: Option<String>,
        entry_hint: Option<PathBuf>,
    ) -> Result<Vec<Outcome>> {
        wdeck_remote::check_parts(&source.location.parts)?;
        if let Some(entry) = &entry_hint {
            ensure!(
                source.directory && valid_entry_hint(entry),
                "启动文件提示无效"
            );
        }
        let valid = self
            .network
            .connections
            .iter()
            .any(|i| i.can_import(&source.location));
        ensure!(valid, "连接已更改");
        let mut draft = match picker {
            Some(key) => {
                ensure!(self.picking_network_source(key), "来源选择已结束");
                self.tasks[key].clone()
            }
            None => Task::new(self.root.clone()),
        };
        if draft.remote.as_ref().is_some_and(|old| old != &source) {
            draft.entry = None;
            draft.reset_probe();
            draft.runner = Runner::default();
        }
        let path = source.location.parts.iter().collect::<PathBuf>();
        choose_source(
            &mut draft,
            PickedPath {
                entry_hint,
                path,
                directory: source.directory,
            },
        );
        draft.remote = Some(source);
        draft.remote_summary = summary;
        draft.bump();
        initial_plan(&draft)?;
        let key = self.store_draft(db, draft)?;
        Ok(vec![Outcome::Show(key)])
    }
    pub(super) fn can_sample(&self, task: &Task) -> bool {
        task.remote.as_ref().is_some_and(|source| {
            self.network
                .connections
                .iter()
                .any(|item| item.can_import(&source.location) && item.endpoint.protocol.is_smb())
        })
    }

    pub(super) fn download(&mut self, key: &str) -> Option<Download> {
        let task = self.tasks.get(key)?;
        let source = task.remote.clone()?;
        let sample = self
            .network
            .sampled
            .remove(key)
            .and_then(|(generation, approved, login)| {
                (approved == source
                    && task
                        .prepared
                        .as_ref()
                        .is_some_and(|job| job.generation == generation))
                .then_some(login)
            });
        let info = self
            .network
            .connections
            .iter()
            .find(|i| i.can_import(&source.location));
        Some(Download {
            source,
            protocol: info
                .map(|item| item.endpoint.protocol.clone())
                .unwrap_or_default(),
            client: info.map(|i| self.network.pool.access(i)),
            password: self.network.credentials.remove(key),
            sample,
        })
    }
}
impl Download {
    pub fn prepare(
        &mut self,
        job: &Job,
        options: &storage::WorkOptions,
        cancel: &Cancellation,
        protected: &[PathBuf],
        report_entry: &mut crate::discovery::Reporter,
        preferred: &crate::icons::Preferred,
    ) -> Result<storage::Prepared> {
        let parts = &self.source.location.parts;
        wdeck_remote::check_parts(parts)?;
        let (name, parent) = parts.split_last().ok_or(NetworkError::Invalid)?;
        let root = &job.plan.library_root;
        ensure!(
            storage::download::matches_input(job, root, self.source.directory, name)?,
            "wrong job input"
        );
        let mut authorized = None;
        storage::download::prepare_recoverable(job, options, cancel, protected, |sink| {
            let client = self.client.as_ref().ok_or_else(|| {
                diagnostics::attach(
                    NetworkError::Changed,
                    Phase::Connection,
                    None,
                    Reason::ConnectionChanged,
                )
            })?;
            ensure!(
                client.matches(&self.source.location),
                diagnostics::attach(
                    NetworkError::Password,
                    Phase::Connection,
                    None,
                    Reason::LoginRevoked
                )
            );
            let result =
                client.transfer(self.password.take(), &|| cancel.is_cancelled(), |reader| {
                    if sink.recovering()
                        && authorized
                            .as_ref()
                            .is_some_and(|login| !reader.same_login(login))
                    {
                        return Err(diagnostics::attach(
                            NetworkError::Password,
                            Phase::Connection,
                            None,
                            Reason::LoginRevoked,
                        ));
                    }
                    let current = client.login_revision();
                    ensure!(reader.same_login(&current), NetworkError::Cancelled);
                    authorized = Some(current);
                    let sample = self
                        .sample
                        .as_ref()
                        .is_some_and(|login| reader.same_login(login));
                    let plan = plan::Plan::read(
                        reader,
                        &self.source,
                        &self.protocol,
                        plan::Selection::new(job.plan.mode, sink.recovery_volumes())
                            .report_entries(report_entry),
                        options.limits,
                        None,
                        cancel,
                    );
                    if job.plan.mode == ImportMode::Copy {
                        report_entry.flush(true);
                    }
                    let plan = plan?;
                    if !sink.recovering() {
                        report_entry.plan(plan.key);
                    }
                    // Bind the seal to the metadata observed when opening files,
                    // including SMB object numbers and HEAD-only DAV validators.
                    // A second plan containing additions must prove the sealed
                    // subset before a single extra body may be transferred.
                    let archive = if job.plan.mode == ImportMode::ExtractRar {
                        let mut observed = Vec::with_capacity(plan.entries.len());
                        for entry in &plan.entries {
                            cancel.check()?;
                            let path = source_parts(parts, parent, entry, false)?;
                            let listed =
                                &entry.evidence.as_ref().ok_or(NetworkError::Invalid)?.stamp;
                            observed.push(open_versions(reader, &path, listed, &self.protocol)?);
                        }
                        sink.archive_identity(plan.archive_identity(&self.source, &observed)?)?;
                        Some(observed)
                    } else {
                        None
                    };
                    if !sink.recovering() {
                        sink.begin_resume(plan.key, plan.files, plan.total)?;
                    }
                    let mut reused = Vec::new();
                    let priority = (archive.is_none() && !sink.recovering()).then_some(preferred);
                    for (index, file_index) in plan::order(&plan.entries, priority) {
                        let entry = &plan.entries[index];
                        cancel.check()?;
                        if sink.sealed(&entry.local) {
                            continue;
                        }
                        if sink.recovery_volumes()
                            && entry.local.extension().is_none_or(|e| e != "rev")
                        {
                            return Err(NetworkError::Changed.into());
                        }
                        if entry.directory {
                            sink.directory(&entry.local)?;
                            continue;
                        }
                        let source = source_parts(parts, parent, entry, self.source.directory)?;
                        let listed = entry
                            .evidence
                            .as_ref()
                            .map(|e| &e.stamp)
                            .ok_or(NetworkError::Invalid)?;
                        // Non-resumable SMB files need only one open. Compare the
                        // listing with the live handle before consuming its first byte.
                        let fresh =
                            archive.is_none() && !sink.recovering() && fresh_smb_file(listed);
                        let (expected, verified) = if let Some(opened) = archive.as_ref() {
                            opened[index].clone()
                        } else if fresh {
                            (listed.clone(), false)
                        } else {
                            open_versions(reader, &source, listed, &self.protocol)?
                        };
                        if sink.recovering() {
                            sink.file(&entry.local, |out| {
                                let complete = reader
                                    .read(
                                        &source,
                                        Some(expected.clone()),
                                        0,
                                        &[],
                                        options.limits.bytes,
                                        out,
                                    )
                                    .map_err(|error| {
                                        diagnostics::track(
                                            error,
                                            Phase::FileRead,
                                            Some(&entry.item.name),
                                        )
                                    })?;
                                ensure!(complete, NetworkError::Changed);
                                Ok(())
                            })?;
                            continue;
                        }
                        let version = if verified || self.protocol.is_smb() {
                            Some(
                                Sha256::digest(serde_json::to_vec(&(
                                    &source,
                                    &expected,
                                    &entry.evidence,
                                ))?)
                                .into(),
                            )
                        } else {
                            None
                        };
                        let reuse = if verified {
                            storage::download::Reuse::Verified
                        } else if !fresh && sample && smb_metadata_agrees(listed, &expected) {
                            // SMB attributes expose some changes but do not
                            // establish an independent content version.
                            storage::download::Reuse::Sampled
                        } else {
                            storage::download::Reuse::Disabled
                        };
                        let retained = sink.remote_file(
                            &entry.local,
                            storage::download::RemoteFile {
                                index: file_index,
                                size: expected.size,
                                version,
                                reuse,
                            },
                            |offset, boundary, out| {
                                let read = if fresh {
                                    ensure!(
                                        offset == 0 && boundary.is_empty(),
                                        NetworkError::Invalid
                                    );
                                    reader.read_fresh(
                                        &source,
                                        options.limits.bytes,
                                        |opened| live_smb_matches(listed, opened),
                                        out,
                                    )
                                } else {
                                    reader.read(
                                        &source,
                                        Some(expected.clone()),
                                        offset,
                                        boundary,
                                        options.limits.bytes,
                                        out,
                                    )
                                };
                                read.map_err(|error| {
                                    diagnostics::track(
                                        error,
                                        Phase::FileRead,
                                        Some(&entry.item.name),
                                    )
                                })
                            },
                        )?;
                        if retained && archive.is_none() {
                            reused.push((index, expected));
                        }
                    }
                    let after = plan::Plan::read(
                        reader,
                        &self.source,
                        &self.protocol,
                        plan::Selection::new(job.plan.mode, sink.recovery_volumes()),
                        options.limits,
                        Some(&plan.entries),
                        cancel,
                    )?;
                    let phase = if job.plan.mode == ImportMode::ExtractRar {
                        Phase::ArchiveRecheck
                    } else {
                        Phase::DirectoryRecheck
                    };
                    if plan.key != after.key {
                        return Err(diagnostics::attach(
                            NetworkError::Changed,
                            phase,
                            Some(name),
                            Reason::Network,
                        ));
                    }
                    if let Some(observed) = archive {
                        for (entry, expected) in plan.entries.iter().zip(observed) {
                            cancel.check()?;
                            let path = source_parts(parts, parent, entry, false)?;
                            let listed =
                                &entry.evidence.as_ref().ok_or(NetworkError::Invalid)?.stamp;
                            if open_versions(reader, &path, listed, &self.protocol)? != expected {
                                return Err(diagnostics::attach(
                                    NetworkError::Changed,
                                    phase,
                                    Some(&entry.item.name),
                                    Reason::Network,
                                ));
                            }
                        }
                    }
                    for (index, expected) in reused {
                        let source = source_parts(
                            parts,
                            parent,
                            &plan.entries[index],
                            self.source.directory,
                        )?;
                        if reader.stat(&source).map_err(|error| {
                            diagnostics::track(error, phase, source.last().map(String::as_str))
                        })? != expected
                        {
                            return Err(diagnostics::attach(
                                NetworkError::Changed,
                                phase,
                                source.last().map(String::as_str),
                                Reason::Network,
                            ));
                        }
                    }
                    Ok(())
                });
            if result.as_ref().err().is_some_and(|e| {
                e.is::<plan::ChangedVolumeFamily>()
                    || e.downcast_ref::<NetworkError>().is_some_and(|e| {
                        matches!(
                            e,
                            NetworkError::Changed
                                | NetworkError::Missing
                                | NetworkError::UnsupportedEntry
                        )
                    })
            }) {
                sink.invalidate_resume()?;
            }
            if !cancel.is_cancelled()
                && result
                    .as_ref()
                    .err()
                    .and_then(|e: &anyhow::Error| e.downcast_ref::<NetworkError>())
                    == Some(&NetworkError::Cancelled)
            {
                return Err(diagnostics::attach(
                    NetworkError::Password,
                    Phase::Connection,
                    None,
                    Reason::LoginRevoked,
                ));
            }
            result
        })
    }
}

fn volume_family<'a>(
    listing: &'a DirectoryListing,
    name: &str,
    phase: Phase,
) -> Result<Vec<&'a RemoteItem>> {
    remote_volume_family(listing, name)
        .map_err(|error| diagnostics::attach(error, phase, Some(name), Reason::Network))
}

fn open_versions(
    reader: &mut wdeck_remote::Reader,
    source: &[String],
    listed: &FileDetails,
    protocol: &NetworkProtocol,
) -> Result<(FileDetails, bool)> {
    // MLSD already supplied this file's metadata from the
    // plan's directory snapshot. Avoid re-listing per file.
    let mut expected = if matches!(
        protocol,
        NetworkProtocol::Ftps | NetworkProtocol::Ftp { .. }
    ) {
        listed.clone()
    } else {
        reader.stat(source).map_err(|error| {
            diagnostics::track(error, Phase::FileRead, source.last().map(String::as_str))
        })?
    };
    let verified = expected.is_webdav_strong();
    if let (FileVersion::WebDav { etag: advertised }, FileVersion::WebDav { etag }) =
        (&listed.version, &mut expected.version)
    {
        if etag.is_none() {
            // Carry the collection's validator into a
            // conditional full read when stat cannot
            // provide one. It does not authorize reuse.
            etag.clone_from(advertised);
        }
    }
    if !compatible_metadata(listed, &expected) {
        return Err(diagnostics::attach(
            NetworkError::Changed,
            Phase::FileRead,
            source.last().map(String::as_str),
            Reason::Network,
        ));
    }
    // Missing HEAD or Range metadata does not erase a
    // length already supplied by the selected collection.
    // The fallback bounds a full read; it cannot enable
    // retained bytes without a fresh strong version.
    expected.size = expected.size.or(listed.size);

    Ok((expected, verified))
}

fn fresh_smb_file(listed: &FileDetails) -> bool {
    matches!(listed.version, FileVersion::Smb { .. })
        && listed
            .size
            .is_some_and(|bytes| !storage::download::can_sample(bytes))
        && listed.modified.is_some()
}

fn live_smb_matches(listed: &FileDetails, opened: &FileDetails) -> bool {
    matches!(opened.version, FileVersion::Smb { .. })
        && opened.size.is_some()
        && opened.modified.is_some()
        && compatible_metadata(listed, opened)
}

fn compatible_metadata(listed: &FileDetails, opened: &FileDetails) -> bool {
    if matches!(listed.version, FileVersion::Smb { .. }) {
        listed
            .size
            .zip(opened.size)
            .is_none_or(|(listed, opened)| listed == opened)
            && listed
                .modified
                .zip(opened.modified)
                .is_none_or(|(listed, opened)| {
                    listed == opened || (listed.0 == opened.0 && (listed.1 == 0 || opened.1 == 0))
                })
    } else {
        listed.permits(opened)
    }
}

fn smb_metadata_agrees(listed: &FileDetails, opened: &FileDetails) -> bool {
    listed.modified == opened.modified
        && matches!(
            (&listed.version, &opened.version),
            (FileVersion::Smb { change: a, .. }, FileVersion::Smb { change: b, .. }) if a == b
        )
}

fn source_parts(
    directory_parts: &[String],
    parent: &[String],
    entry: &plan::Entry,
    directory: bool,
) -> Result<Vec<String>> {
    if directory {
        let mut source = directory_parts.to_vec();
        for part in &entry.local {
            source.push(part.to_str().ok_or(NetworkError::Invalid)?.to_owned());
        }
        Ok(source)
    } else {
        let mut source = parent.to_vec();
        source.push(entry.item.name.clone());
        Ok(source)
    }
}

fn verify_listing<T: Borrow<RemoteItem> + PartialEq>(
    before: &[T],
    after: &[T],
    phase: Phase,
) -> Result<()> {
    if before == after {
        return Ok(());
    }
    // The reader has rejected ambiguous or duplicate names. An SMB server may
    // enumerate equivalent sort keys in a different order, so match exact names.
    let changed = |name: &str, change| {
        diagnostics::attach(
            NetworkError::Changed,
            phase,
            Some(name),
            Reason::Listing {
                before: before.len(),
                after: after.len(),
                change,
            },
        )
    };
    let mut current: HashMap<_, _> = after
        .iter()
        .map(|item| {
            let item = item.borrow();
            (item.name.as_str(), item)
        })
        .collect();
    for previous in before {
        let previous = previous.borrow();
        let name = previous.name.as_str();
        let Some(item) = current.remove(name) else {
            return Err(changed(name, EntryChange::Removed));
        };
        if previous.directory != item.directory {
            return Err(changed(
                name,
                EntryChange::Type {
                    before: previous.directory,
                    after: item.directory,
                },
            ));
        }
        let before = EntryMetadata::from(previous);
        let after = EntryMetadata::from(item);
        if before != after {
            return Err(changed(name, EntryChange::Metadata { before, after }));
        }
    }
    if let Some(item) = after
        .iter()
        .map(Borrow::borrow)
        .find(|item| current.contains_key(item.name.as_str()))
    {
        return Err(changed(&item.name, EntryChange::Added));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_open_only_for_small_unambiguous_smb_reads() {
        let mut listed = FileDetails {
            size: Some(256 * 1024),
            modified: Some((12, 0)),
            version: FileVersion::Smb {
                change: None,
                number: None,
            },
        };
        let mut opened = listed.clone();
        opened.modified = Some((12, 10));
        assert!(fresh_smb_file(&listed));
        assert!(live_smb_matches(&listed, &opened));
        opened.modified = Some((13, 10));
        assert!(!live_smb_matches(&listed, &opened));
        opened.modified = listed.modified;
        opened.size = Some(1);
        assert!(!live_smb_matches(&listed, &opened));
        listed.size = Some(256 * 1024 + 1);
        assert!(!fresh_smb_file(&listed));
        listed.size = None;
        assert!(!fresh_smb_file(&listed));
        listed.size = Some(1);
        listed.version = FileVersion::Ftp { unique: None };
        assert!(!fresh_smb_file(&listed));
        assert!(!live_smb_matches(&opened, &listed));
    }

    fn item(name: &str) -> RemoteItem {
        RemoteItem {
            name: name.into(),
            directory: false,
            size: Some(4),
            modified: Some((10, 2)),
        }
    }

    #[test]
    fn recheck_accepts_a_permutation_of_the_same_exact_entries() -> Result<()> {
        let a = item("Game.exe");
        let b = item("game.exe");
        verify_listing(&[&a, &b], &[&b, &a], Phase::ArchiveRecheck)
    }

    #[test]
    fn recheck_reports_the_first_actual_difference_in_exact_names_and_metadata() {
        let original = item("Game.exe");
        let changed = |after: &[RemoteItem], text: &str| {
            let error = verify_listing(
                std::slice::from_ref(&original),
                after,
                Phase::DirectoryRecheck,
            )
            .unwrap_err();
            assert_eq!(
                error.downcast_ref::<NetworkError>(),
                Some(&NetworkError::Changed)
            );
            assert!(diagnostics::detail(&error).unwrap().contains(text));
        };
        changed(
            &[item("game.exe")],
            "「Game.exe」。传输开始时存在的条目已消失",
        );
        changed(
            &[original.clone(), item("extra.dll")],
            "「extra.dll」。发现传输开始后新增的条目",
        );
        changed(
            &[RemoteItem {
                directory: true,
                ..original.clone()
            }],
            "类型从文件变为目录",
        );
        changed(
            &[RemoteItem {
                size: Some(5),
                ..original.clone()
            }],
            "4 字节 变为 5 字节",
        );
        changed(
            &[RemoteItem {
                modified: Some((10, 3)),
                ..original.clone()
            }],
            "10.000000002 变为 10.000000003",
        );
    }

    #[test]
    fn blocked_volume_is_scoped_to_the_selected_archive() {
        use wdeck_remote::{Omission, OmittedEntry};
        for (selected, blocked) in [("A.part01.rar", "a.PART02.RAR"), ("B.rar", "b.r00")] {
            let listing = DirectoryListing {
                versions: vec![],
                items: vec![wdeck_protocol::RemoteItem {
                    name: selected.into(),
                    directory: false,
                    size: None,
                    modified: None,
                }],
                omitted: vec![OmittedEntry {
                    name: blocked.into(),
                    reason: Omission::UnsupportedType,
                }],
            };
            assert_eq!(
                remote_volume_family(&listing, selected),
                Err(NetworkError::UnsupportedEntry)
            );
            assert!(remote_volume_family(&listing, "other.rar")
                .unwrap()
                .is_empty());
            let mut unrelated = listing;
            unrelated.omitted[0].name = "other.rar".into();
            assert_eq!(remote_volume_family(&unrelated, selected).unwrap().len(), 1);
        }
    }
    #[test]
    fn queued_password_is_not_resubmitted_after_forgetting_connection() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = Connection::open_in_memory()?;
        let mut w = Workflow::open(&db, tmp.path().join("games"), tmp.path().join("art"))?;
        let mut items = Vec::new();
        for id in ["busy", "queued", "also-queued"] {
            let mut task = Task::new(w.root.clone());
            let key = if id == "busy" { "a" } else { "b" };
            task.remote = Some(RemoteSource {
                location: wdeck_protocol::RemotePath {
                    key: key.into(),
                    revision: 1,
                    parts: vec!["Library".into(), "run.exe".into()],
                },
                directory: false,
            });
            w.tasks.insert(id.into(), task);
            w.network.credentials.insert(id.into(), "test-only".into());
            items.push(ConnectionInfo {
                key: key.into(),
                revision: 1,
                ..Default::default()
            });
        }
        w.set_connections(Pool::default(), items);
        w.network.active = Some(Active {
            key: "busy".into(),
            cancel: Cancellation::default(),
            epoch: 1,
            preferred: Default::default(),
            staging_pass: Some(0),
        });
        w.revoke_network_login("b");
        w.network.active = None;
        for id in ["queued", "also-queued"] {
            assert!(w.download(id).unwrap().password.is_none());
        }
        assert!(w.download("busy").unwrap().password.is_some());
        Ok(())
    }
    #[test]
    fn recovering_a_remote_volume_accepts_only_its_current_or_first_staged_name() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = Connection::open_in_memory()?;
        let root = tmp.path().join("games");
        let art = tmp.path().join("art");
        std::fs::create_dir(&root)?;
        drop(Workflow::open(&db, root.clone(), art.clone())?);
        let mut expected = Vec::new();
        for (staged, valid) in [
            ("archive.part02.rar", true),
            ("archive.part01.rar", true),
            ("archive.part03.rar", false),
            ("archive.part1.rar", false),
            ("archive.rar", false),
        ] {
            let mut task = Task::new(root.clone());
            task.remote = Some(RemoteSource {
                location: wdeck_protocol::RemotePath {
                    key: "files".into(),
                    revision: 1,
                    parts: vec!["Library".into(), "title.part02.rar".into()],
                },
                directory: false,
            });
            task.source = Some("Library/title.part02.rar".into());
            task.source_directory = Some(false);
            task.reset_source_mode();
            task.step = Step::Preparing;
            let mut plan = initial_plan(&task)?;
            assert!(plan.source.ends_with("archive.part02.rar"));
            plan.source.set_file_name(staged);
            let creation = storage::prepare_job_creation_with_source_kind(
                plan,
                None,
                Some(storage::SourceKind::File),
            )?;
            let job = storage::create_prepared_idempotent(&db, task.id, creation)?;
            let key = task_key(task.id);
            save(&db, &key, &task)?;
            expected.push((key, job, valid));
        }
        let w = Workflow::open(&db, root, art)?;
        assert!(!w.busy());
        for (key, job, valid) in expected {
            let task = &w.tasks[&key];
            assert_eq!(task.check_job(&job).is_ok(), valid);
            assert_eq!(
                task.issue,
                Some(if valid {
                    Issue::SourceUnavailable
                } else {
                    Issue::SourceChanged
                })
            );
            assert_eq!(storage::load(&db, task.id)?.unwrap().plan, job.plan);
        }
        Ok(())
    }

    #[test]
    fn archive_password_follows_source_not_staging_or_basename() {
        let mut a = Task::new("/games".into());
        a.source = Some("game.rar".into());
        a.remote = Some(RemoteSource {
            location: wdeck_protocol::RemotePath {
                key: "one".into(),
                revision: 1,
                parts: vec!["Library".into(), "game.rar".into()],
            },
            directory: false,
        });
        let mut b = a.clone();
        b.id = Uuid::new_v4();
        assert!(ArchiveKey::of(&a) == ArchiveKey::of(&b));
        b.remote.as_mut().unwrap().location.key = "two".into();
        assert!(ArchiveKey::of(&a) != ArchiveKey::of(&b));
        b.remote = None;
        assert!(ArchiveKey::of(&a) != ArchiveKey::of(&b));
    }
}
