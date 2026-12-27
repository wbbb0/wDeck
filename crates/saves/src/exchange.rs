mod format;
mod scope;
mod state;
mod transport;

pub use format::{short_code, Area, Generation, Source, Target};
pub use scope::Scope;
pub use state::Receipt;
pub(crate) use state::PROVENANCE as PROVENANCE_RECORD;

pub(crate) fn recover_receipt(store: &SaveStore, lock: &crate::InstallGuard) -> Result<()> {
    State::recover_existing(store, lock)
}
pub use transport::Directory;

use crate::restore::{self, RestoreEvidence};
use crate::snapshot::{self, Content, Roots};
use crate::{
    check_cancel, fail, Cancellation, Result, RootIdentity, SaveIssue, SaveSelection, SaveStore,
    Snapshot, SnapshotKind, SnapshotReview,
};
use format::{Header, Package};
use state::{Pair, Published, State};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use transport::{changed, sync_name, Stage};
use uuid::Uuid;

pub struct ExportReview {
    install: Uuid,
    data: ExportData,
    previous: Option<Published>,
}

enum ExportData {
    Live(Box<scope::Capture>),
    Pending(Box<PendingExport>),
}

struct PendingExport {
    header: Header,
    intent: Published,
}

impl ExportReview {
    fn entries(&self) -> impl ExactSizeIterator<Item = &format::Entry> {
        match &self.data {
            ExportData::Live(local) => Box::new(local.files.iter().map(|(entry, _)| entry))
                as Box<dyn ExactSizeIterator<Item = &format::Entry>>,
            ExportData::Pending(pending) => Box::new(pending.header.entries.iter()),
        }
    }

    pub fn targets(&self) -> impl ExactSizeIterator<Item = &Target> {
        self.entries().map(|entry| &entry.target)
    }

    pub fn bytes(&self) -> u64 {
        self.entries().map(|entry| entry.content.bytes).sum()
    }

    pub fn retrying(&self) -> bool {
        matches!(self.data, ExportData::Pending(_))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Comparison {
    NoCommonVersion,
    Equal,
    LocalChanged,
    PeerChanged,
    BothChanged,
}

#[derive(Debug)]
pub struct Candidate {
    pub origin: Uuid,
    pub sequence: u64,
    name: String,
}

pub struct SyncDirectory {
    pub directory: Directory,
    pub id: Uuid,
    pub previous: Option<Source>,
    pub candidates: Vec<Candidate>,
    pub switch_directory: bool,
}

pub struct Incoming {
    stage: Stage,
    package: Package,
    sync: Option<Uuid>,
}

impl Incoming {
    pub fn source(&self) -> &Source {
        &self.package.header.source
    }

    pub fn source_time(&self) -> u64 {
        self.package.header.time
    }

    pub fn bytes(&self) -> u64 {
        self.package
            .header
            .entries
            .iter()
            .map(|entry| entry.content.bytes)
            .sum()
    }

    pub fn targets(&self) -> impl ExactSizeIterator<Item = &Target> {
        self.package
            .header
            .entries
            .iter()
            .map(|entry| &entry.target)
    }
}

#[derive(Clone, Copy)]
pub struct Association {
    pub origin: Uuid,
    pub install: Uuid,
    pub directory: Uuid,
}

impl From<&Pair> for Association {
    fn from(pair: &Pair) -> Self {
        Self {
            origin: pair.origin,
            install: pair.install,
            directory: pair.directory,
        }
    }
}

pub struct ImportReview {
    incoming: Incoming,
    local_targets: Vec<SaveSelection>,
    roots: Roots,
    paired: Option<Pair>,
    expected_pair: Option<Pair>,
    pub comparison: Option<Comparison>,
    pub already_saved: Option<bool>,
    existing: Option<Uuid>,
    pub source_changed: bool,
}

impl ImportReview {
    pub fn package(&self) -> &Incoming {
        &self.incoming
    }

    pub fn targets(&self) -> &[SaveSelection] {
        &self.local_targets
    }

    pub fn existing_snapshot(&self) -> Option<Uuid> {
        self.existing.filter(|_| self.already_saved == Some(true))
    }

    pub fn needs_pairing(&self) -> bool {
        self.paired != self.expected_pair
    }

    pub fn association_change(&self) -> Option<(Option<Association>, Association)> {
        self.paired
            .as_ref()
            .filter(|_| self.needs_pairing())
            .map(|pair| {
                (
                    self.expected_pair.as_ref().map(Association::from),
                    Association::from(pair),
                )
            })
    }
}

pub struct ReceivedReview {
    snapshot: SnapshotReview,
    roots: Roots,
    targets: Vec<SaveSelection>,
    before: Vec<Option<Content>>,
    retained: Vec<SaveSelection>,
    pub receipt: Receipt,
}

impl ReceivedReview {
    pub fn retained(&self) -> &[SaveSelection] {
        &self.retained
    }

    pub fn snapshot(&self) -> &SnapshotReview {
        &self.snapshot
    }

    pub fn targets(&self) -> impl ExactSizeIterator<Item = (&SaveSelection, bool)> {
        self.targets
            .iter()
            .zip(&self.before)
            .map(|(target, before)| (target, before.is_some()))
    }
}

pub struct ReceiveResult {
    pub snapshot: Option<Snapshot>,
    pub already_received: bool,
}

pub struct Outgoing {
    install: Uuid,
    stage: Stage,
    destination: String,
    fingerprint: [u8; 32],
    intent: Option<Published>,
}

impl Outgoing {
    pub fn filename(&self) -> &str {
        &self.destination
    }
}

fn current_time() -> Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_millis()
        .try_into()?)
}

impl SaveStore {
    pub fn review_export(
        &self,
        id: Uuid,
        scope: &Scope<'_>,
        origin: Option<&RootIdentity>,
        directory: Option<Uuid>,
        cancel: &Cancellation,
    ) -> Result<ExportReview> {
        scope::validated_local_roots(&scope.roots.game, scope.roots.prefix.as_deref())?;
        let lock = self.lock_for(id, scope.roots, origin)?;
        restore::require_clean(&lock)?;
        let state = State::open(self, &lock)?;
        let data = if let Some(intent) = state.outgoing.filter(|_| directory.is_some()) {
            if directory != Some(intent.generation.directory) {
                return Err(changed());
            }
            let package = Stage::reopen(self, intent.stage)?.package(cancel)?;
            if package.fingerprint != intent.fingerprint {
                return Err(changed());
            }
            ExportData::Pending(Box::new(PendingExport {
                header: package.header,
                intent,
            }))
        } else {
            let local = scope::capture(scope, &lock, cancel)?;
            if local.files.is_empty() {
                return Err(fail(
                    SaveIssue::Unavailable,
                    "there are no files in the selected save paths",
                ));
            }
            ExportData::Live(Box::new(local))
        };
        Ok(ExportReview {
            install: id,
            data,
            previous: state.last_published,
        })
    }

    pub fn prepare_export(
        &self,
        scope: &Scope<'_>,
        origin: Option<&RootIdentity>,
        review: &ExportReview,
        labels: (&str, &str),
        directory: Option<Uuid>,
        cancel: &Cancellation,
    ) -> Result<Outgoing> {
        let id = review.install;
        let lock = self.lock_for(id, scope.roots, origin)?;
        restore::require_clean(&lock)?;
        let mut state = State::open(self, &lock)?;
        let local = match &review.data {
            ExportData::Pending(pending) => {
                let PendingExport { header, intent } = pending.as_ref();
                if state.outgoing.as_ref() != Some(intent)
                    || Some(intent.generation.directory) != directory
                {
                    return Err(changed());
                }
                let stage = Stage::reopen(self, intent.stage)?;
                let package = stage.package(cancel)?;
                if package.header != *header || package.fingerprint != intent.fingerprint {
                    return Err(changed());
                }
                return Ok(Outgoing {
                    install: id,
                    stage,
                    destination: intent.name.clone(),
                    fingerprint: intent.fingerprint,
                    intent: Some(intent.clone()),
                });
            }
            ExportData::Live(local) => local,
        };
        if directory.is_some() && state.outgoing.is_some() {
            return Err(changed());
        }
        local.recheck(scope, &lock, cancel)?;
        let generation = if let Some(directory) = directory {
            let sequence = state.sequence.checked_add(1).ok_or_else(changed)?;
            Some(Generation {
                directory,
                sequence,
            })
        } else {
            None
        };
        let header = Header {
            id: Uuid::new_v4(),
            source: Source {
                origin: state.origin,
                install: id,
                game: clean_label(labels.0),
                device: clean_label(labels.1),
            },
            time: current_time()?,
            generation,
            selections: local.selections.clone(),
            entries: local.files.iter().map(|(entry, _)| entry.clone()).collect(),
        };
        let (mut stage, mut file) = Stage::create(self, directory.map(|_| id))?;
        let uploaded = format::write(
            &mut file,
            &header,
            |index| snapshot::open_file(&local.roots, &local.files[index].1)?.ok_or_else(changed),
            cancel,
        )?;
        local.recheck(scope, &lock, cancel)?;
        let name = generation
            .map(|generation| sync_name(state.origin, generation.sequence))
            .unwrap_or_else(|| format!("wdeck-{}.wdsave", header.id));
        let intent = if let Some(generation) = generation {
            let intent = Published {
                stage: stage.id(),
                name: name.clone(),
                id: header.id,
                generation,
                fingerprint: uploaded,
                version: header.version()?,
            };
            stage.retain()?;
            state.sequence = generation.sequence;
            state.outgoing = Some(intent.clone());
            state.save(&lock)?;
            Some(intent)
        } else {
            None
        };
        Ok(Outgoing {
            install: id,
            stage,
            destination: name,
            fingerprint: uploaded,
            intent,
        })
    }

    pub fn reuse_publication(
        &self,
        directory: &Directory,
        review: &ExportReview,
        scope: &Scope<'_>,
        origin: Option<&RootIdentity>,
        cancel: &Cancellation,
    ) -> Result<Option<String>> {
        let ExportData::Live(local) = &review.data else {
            return Ok(None);
        };
        let Some(previous) = review
            .previous
            .as_ref()
            .filter(|p| Some(p.generation.directory) == directory.id())
        else {
            return Ok(None);
        };
        let entries = local
            .files
            .iter()
            .map(|(entry, _)| entry)
            .collect::<Vec<_>>();
        let current: [u8; 32] =
            sha2::Sha256::digest(serde_json::to_vec(&(&local.selections, entries))?).into();
        if current != previous.version {
            return Ok(None);
        }
        let check_local = || {
            let lock = self.lock_for(review.install, scope.roots, origin)?;
            restore::require_clean(&lock)?;
            let state = State::open(self, &lock)?;
            if state.last_published.as_ref() != Some(previous) || state.outgoing.is_some() {
                return Err(changed());
            }
            local.recheck(scope, &lock, cancel)
        };
        check_local()?;
        match directory.verify_published(&previous.name, previous.fingerprint, cancel) {
            Ok(()) => {
                check_local()?;
                Ok(Some(previous.name.clone()))
            }
            Err(error) if crate::issue(&error) == SaveIssue::Unavailable => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn publish_exchange(
        &self,
        directory: Directory,
        mut outgoing: Outgoing,
        protected: &[PathBuf],
        cancel: &Cancellation,
    ) -> Result<String> {
        directory.recheck(protected, cancel)?;
        if outgoing
            .intent
            .as_ref()
            .is_some_and(|intent| directory.id() != Some(intent.generation.directory))
        {
            return Err(changed());
        }
        // No InstallGuard may be held around a shared-filesystem syscall.
        directory.publish(
            &outgoing.stage,
            &outgoing.destination,
            outgoing.fingerprint,
            cancel,
        )?;
        if let Some(intent) = outgoing.intent.take() {
            let lock = match self.lock(outgoing.install) {
                Ok(lock) => lock,
                Err(error) if crate::issue(&error) == SaveIssue::Busy => {
                    return Ok(outgoing.destination)
                }
                Err(error) => return Err(error),
            };
            let mut state = State::open(self, &lock)?;
            if state.outgoing.as_ref() != Some(&intent) {
                return Err(changed());
            }
            state.outgoing = None;
            state.last_published = Some(intent);
            state.save(&lock)?;
            outgoing.stage.release();
        }
        Ok(outgoing.destination)
    }

    pub fn abandon_publication(&self, id: Uuid) -> Result<bool> {
        let lock = self.lock(id)?;
        let mut state = State::open(self, &lock)?;
        let Some(pending) = state.outgoing.take() else {
            return Ok(false);
        };
        state.save(&lock)?;
        if let Ok(mut stage) = Stage::reopen(self, pending.stage) {
            stage.release();
        }
        Ok(true)
    }

    pub fn unlink_sync_source(&self, id: Uuid) -> Result<bool> {
        let lock = self.lock(id)?;
        let mut state = State::open(self, &lock)?;
        if state.pair.take().is_none() {
            return Ok(false);
        }
        state.save(&lock)?;
        Ok(true)
    }

    pub fn sync_directory(
        &self,
        id: Uuid,
        path: &Path,
        protected: &[PathBuf],
        cancel: &Cancellation,
    ) -> Result<SyncDirectory> {
        let state = {
            let lock = self.lock(id)?;
            State::open(self, &lock)?
        };
        let directory = Directory::sync(path, protected, cancel)?;
        if state
            .outgoing
            .as_ref()
            .is_some_and(|pending| directory.id() != Some(pending.generation.directory))
        {
            return Err(changed());
        }
        let directory_id = directory.id().unwrap_or_else(Uuid::new_v4);
        let switch_directory = state
            .pair
            .as_ref()
            .is_some_and(|pair| pair.directory != directory_id);
        let associated = state
            .pair
            .as_ref()
            .filter(|pair| pair.directory == directory_id)
            .map(|pair| pair.origin);
        let mut candidates = std::collections::BTreeMap::new();
        for (origin, sequence, name) in directory.list(cancel)? {
            if origin != state.origin && associated.is_none_or(|found| found == origin) {
                let result = candidates.entry(origin).or_insert_with(|| Candidate {
                    origin,
                    sequence,
                    name: name.clone(),
                });
                if sequence > result.sequence {
                    *result = Candidate {
                        origin,
                        sequence,
                        name,
                    };
                }
            }
        }
        Ok(SyncDirectory {
            directory,
            id: directory_id,
            previous: associated.map(|origin| {
                let pair = state.pair.unwrap();
                Source {
                    origin,
                    install: pair.install,
                    game: String::new(),
                    device: String::new(),
                }
            }),
            candidates: candidates.into_values().collect(),
            switch_directory,
        })
    }

    pub fn read_sync_package(
        &self,
        directory: &SyncDirectory,
        index: usize,
        protected: &[PathBuf],
        cancel: &Cancellation,
    ) -> Result<Incoming> {
        let candidate = directory.candidates.get(index).ok_or_else(changed)?;
        directory.directory.recheck(protected, cancel)?;
        let stage = directory.directory.receive(self, &candidate.name, cancel)?;
        let package = stage.package(cancel)?;
        if package.header.source.origin != candidate.origin
            || package.header.generation
                != Some(Generation {
                    directory: directory.id,
                    sequence: candidate.sequence,
                })
        {
            return Err(changed());
        }
        Ok(Incoming {
            stage,
            package,
            sync: Some(directory.id),
        })
    }

    pub fn read_save_package(
        &self,
        path: &Path,
        protected: &[PathBuf],
        cancel: &Cancellation,
    ) -> Result<Incoming> {
        let stage = transport::receive(self, path, protected, cancel)?;
        let package = stage.package(cancel)?;
        Ok(Incoming {
            stage,
            package,
            sync: None,
        })
    }

    fn received_targets_fit(&self, header: &Header, targets: &[SaveSelection]) -> Result<()> {
        if targets.len() > self.limits.max_files
            || header.validate()? > self.limits.max_bytes
            || targets
                .iter()
                .any(|target| target.relative.components().count() > self.limits.max_depth)
        {
            return Err(fail(
                SaveIssue::Limit,
                "save package exceeds local snapshot limits",
            ));
        }
        Ok(())
    }

    pub fn review_import(
        &self,
        id: Uuid,
        scope: &Scope<'_>,
        origin: Option<&RootIdentity>,
        incoming: Incoming,
        cancel: &Cancellation,
    ) -> Result<ImportReview> {
        scope::validated_local_roots(&scope.roots.game, scope.roots.prefix.as_deref())?;
        let lock = self.lock_for(id, scope.roots, origin)?;
        restore::require_clean(&lock)?;
        let state = State::open(self, &lock)?;
        let header = &incoming.package.header;
        let existing = state
            .check(header, incoming.package.fingerprint)?
            .map(|receipt| receipt.snapshot);
        let already_saved = existing
            .map(|snapshot| {
                snapshot::store_dir(&lock).and_then(|root| {
                    Ok(root.has_name(std::ffi::OsStr::new(&snapshot.to_string()))?)
                })
            })
            .transpose()?;
        let (roots, local_targets) = scope::resolve(
            scope,
            &lock,
            header.entries.iter().map(|e| e.target.clone()),
            cancel,
        )?;
        self.received_targets_fit(header, &local_targets)?;
        let expected_pair = state.pair.clone();
        let source = &header.source;
        let source_changed = expected_pair
            .as_ref()
            .is_some_and(|pair| pair.origin != source.origin || pair.install != source.install);
        let (paired, comparison) = if let Some(directory) = incoming.sync {
            if source.origin == state.origin {
                return Err(changed());
            }
            let local = scope::capture(scope, &lock, cancel)?;
            let entries = local
                .files
                .iter()
                .map(|(entry, _)| entry)
                .collect::<Vec<_>>();
            let current: [u8; 32] =
                sha2::Sha256::digest(serde_json::to_vec(&(&local.selections, entries))?).into();
            let peer = header.version()?;
            let known = expected_pair
                .as_ref()
                .filter(|pair| {
                    pair.origin == source.origin
                        && pair.install == source.install
                        && pair.directory == directory
                })
                .and_then(|pair| pair.common);
            let comparison = if current == peer {
                Comparison::Equal
            } else if known == Some(current) {
                Comparison::PeerChanged
            } else if known == Some(peer) {
                Comparison::LocalChanged
            } else if known.is_some() {
                Comparison::BothChanged
            } else {
                Comparison::NoCommonVersion
            };
            (
                Some(Pair {
                    directory,
                    origin: source.origin,
                    install: source.install,
                    common: known,
                }),
                Some(comparison),
            )
        } else {
            (expected_pair.clone(), None)
        };
        Ok(ImportReview {
            incoming,
            local_targets,
            roots,
            paired,
            expected_pair,
            comparison,
            already_saved,
            existing,
            source_changed,
        })
    }

    pub fn confirm_import(
        &self,
        id: Uuid,
        scope: &Scope<'_>,
        origin: Option<&RootIdentity>,
        review: &ImportReview,
        cancel: &Cancellation,
    ) -> Result<ReceiveResult> {
        let lock = self.lock_for(id, scope.roots, origin)?;
        restore::require_clean(&lock)?;
        let mut state = State::open(self, &lock)?;
        let header = &review.incoming.package.header;
        let fingerprint = review.incoming.package.fingerprint;
        let (roots, targets) = scope::resolve(
            scope,
            &lock,
            header.entries.iter().map(|e| e.target.clone()),
            cancel,
        )?;
        self.received_targets_fit(header, &targets)?;
        if targets != review.local_targets
            || roots.identity()? != review.roots.identity()?
            || state.pair != review.expected_pair
        {
            return Err(changed());
        }
        let mut pair = review.paired.clone();
        if let Some(pair) = pair.as_mut() {
            if review.incoming.sync.is_some() && review.comparison == Some(Comparison::Equal) {
                let local = scope::capture(scope, &lock, cancel)?;
                let entries = local
                    .files
                    .iter()
                    .map(|(entry, _)| entry)
                    .collect::<Vec<_>>();
                let current: [u8; 32] =
                    sha2::Sha256::digest(serde_json::to_vec(&(&local.selections, entries))?).into();
                if current != header.version()? {
                    return Err(changed());
                }
                pair.common = Some(current);
            }
        }
        if state.check(header, fingerprint)?.is_some() {
            check_cancel(cancel)?;
            state.pair = pair;
            state.save(&lock)?;
            return Ok(ReceiveResult {
                snapshot: None,
                already_received: true,
            });
        }
        let snapshot_id = Uuid::new_v4();
        let receipt = Receipt {
            id: header.id,
            snapshot: snapshot_id,
            source: header.source.clone(),
            source_time: header.time,
            generation: header.generation,
            fingerprint,
        };
        state.pending = Some(receipt.clone());
        state.pending_pair = pair;
        state.save(&lock)?;
        let builder = snapshot::Builder::open_as(&lock, snapshot_id)?;
        let package = format::read(
            &mut review.incoming.stage.open()?,
            |index| {
                Ok(Some(builder.dir.create_file(
                    std::ffi::OsStr::new(&snapshot::blob_name(index)),
                    0o600,
                )?))
            },
            cancel,
        )?;
        if package.header != *header || package.fingerprint != fingerprint {
            return Err(changed());
        }
        snapshot::write_record(&builder.dir, state::PROVENANCE, &receipt)?;
        check_cancel(cancel)?;
        let entries = targets
            .into_iter()
            .zip(&header.entries)
            .map(|(target, entry)| snapshot::Entry {
                target,
                content: Some(entry.content),
            })
            .collect();
        let snapshot = builder.commit(&lock, SnapshotKind::Received, entries, 0)?;
        state.record(&lock, receipt)?;
        Ok(ReceiveResult {
            snapshot: Some(snapshot),
            already_received: false,
        })
    }

    pub fn review_received(
        &self,
        id: Uuid,
        scope: &Scope<'_>,
        origin: Option<&RootIdentity>,
        snapshot_id: Uuid,
        cancel: &Cancellation,
    ) -> Result<ReceivedReview> {
        scope::validated_local_roots(&scope.roots.game, scope.roots.prefix.as_deref())?;
        let lock = self.lock_for(id, scope.roots, origin)?;
        restore::require_clean(&lock)?;
        recover_receipt(self, &lock)?;
        let (dir, manifest) = snapshot::open_snapshot(self, &lock, snapshot_id)?;
        if manifest.summary.kind != SnapshotKind::Received {
            return Err(format::invalid());
        }
        let receipt: Receipt = snapshot::read_record(&dir, state::PROVENANCE)?;
        if receipt.snapshot != snapshot_id {
            return Err(format::invalid());
        }
        snapshot::verify_payload(&dir, &manifest, cancel)?;
        let wires = manifest
            .entries
            .iter()
            .map(|entry| scope::wire(&entry.target))
            .collect::<Result<Vec<_>>>()?;
        let (_, targets) = scope::resolve(scope, &lock, wires, cancel)?;
        if !targets
            .iter()
            .eq(manifest.entries.iter().map(|entry| &entry.target))
        {
            return Err(changed());
        }
        let roots = Roots::open(scope.roots, &targets, &lock)?;
        let before = scope::evidence(&roots, &targets, cancel)?;
        let local = scope::capture(scope, &lock, cancel)?;
        let retained = retained_files(&local, &targets);
        Ok(ReceivedReview {
            snapshot: SnapshotReview(manifest),
            roots,
            targets,
            before,
            retained,
            receipt,
        })
    }

    pub fn restore_received(
        &self,
        id: Uuid,
        scope: &Scope<'_>,
        origin: Option<&RootIdentity>,
        review: &ReceivedReview,
        cancel: &Cancellation,
    ) -> Result<()> {
        let lock = self.lock_for(id, scope.roots, origin)?;
        restore::require_clean(&lock)?;
        recover_receipt(self, &lock)?;
        let wires = review
            .targets
            .iter()
            .map(scope::wire)
            .collect::<Result<Vec<_>>>()?;
        let (_, targets) = scope::resolve(scope, &lock, wires, cancel)?;
        let current_roots = Roots::open(scope.roots, &targets, &lock)?;
        if targets != review.targets
            || current_roots.identity()? != review.roots.identity()?
            || scope::evidence(&current_roots, &targets, cancel)? != review.before
        {
            return Err(changed());
        }
        let existing = scope::capture(scope, &lock, cancel)?;
        if retained_files(&existing, &targets) != review.retained {
            return Err(changed());
        }
        if !existing.files.is_empty() {
            let snapshot = snapshot::capture_complete(
                self,
                &lock,
                scope.roots,
                &existing.live_paths,
                SnapshotKind::Manual,
                cancel,
            )?
            .ok_or_else(changed)?;
            snapshot::verify_complete(
                self,
                &lock,
                scope.roots,
                (&existing.live_paths, Some(&existing.inventory)),
                snapshot.id,
                cancel,
            )?;
        }
        let verify = || {
            let wires = targets
                .iter()
                .map(scope::wire)
                .collect::<Result<Vec<_>>>()?;
            let (_, resolved) = scope::resolve(scope, &lock, wires, cancel)?;
            if resolved != targets {
                return Err(changed());
            }
            Ok(())
        };
        restore::restore_received(
            self,
            &lock,
            scope.roots,
            &review.snapshot.0,
            RestoreEvidence {
                roots: review.roots.identity()?,
                before: &review.before,
                verify: &verify,
            },
            cancel,
        )?;
        Ok(())
    }
}

fn retained_files(local: &scope::Capture, targets: &[SaveSelection]) -> Vec<SaveSelection> {
    let write = targets.iter().collect::<std::collections::BTreeSet<_>>();
    local
        .files
        .iter()
        .filter(|(_, target)| !write.contains(target))
        .map(|(_, target)| target.clone())
        .collect()
}

use sha2::Digest as _;

fn clean_label(value: &str) -> String {
    let mut output = String::new();
    for ch in value.chars().filter(|ch| {
        !ch.is_control() && !matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    }) {
        if output.len() + ch.len_utf8() > 256 {
            break;
        }
        output.push(ch);
    }
    output
}

#[cfg(test)]
mod tests;
