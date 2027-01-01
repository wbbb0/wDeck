//! Durable local import for wDeck. One core actor owns the SQLite connection;
//! workers only read, stage, and verify files. Work methods can block on I/O
//! and belong on worker threads.

#![cfg(target_os = "linux")]

pub mod downloads;
/// Descriptor-relative Linux filesystem operations shared with the save store.
pub mod file_actions;
pub mod fs;
pub mod media;
pub mod publication;
pub mod uninstall;
pub use fs::RootIdentity;
mod flush;
mod jobs;
mod names;
mod operations;
pub mod patch;
pub mod patch_archive;
mod preview;
mod protection;
mod rar;
mod relocation;
mod trash;
mod tree;
pub mod usage;
mod work;

pub use jobs::{
    abandon_unmoved, begin_attempt, bind_source_kind, check_abandon_unmoved, check_legacy_recovery,
    create, create_idempotent, create_move_idempotent, create_prepared_idempotent,
    current_directory_proof, directory_registration, finish_abandon_unmoved, finish_cleanup,
    finish_legacy_recovery, finish_recovery, install_schema, list, load, prepare_job_creation,
    prepare_job_creation_with_source_kind, publish, publish_verified, recheck_move, record_failure,
    record_prepared, recover, request_cancel, set_destination, AbandonProof, LegacyRecovery,
    PreparedJobCreation, Recovery, RecoveryCheck,
};
pub use names::{
    equivalent_destination, game_destination, game_folder, path_key as portable_path_key,
};
pub use operations::{
    begin_operation, begin_restore, execute_operation, execute_operation_with_progress,
    execute_restore, finish_operation, inspect_operation, pending_operations, prepare_publication,
    prepare_publication_protected, prepare_restore, prepare_retirement, AuthorizedOperation,
    AuthorizedRestore, LocationReport, LocationState, OperationIntent, OperationKind,
    OperationOutcome, OperationReport, PreparedOperation, PreparedRestore,
};
pub use preview::{preview_import, preview_import_with_source_kind, ImportPreview, PlanBlock};
pub use protection::{check_disjoint, lexical_overlap};
pub use rar::{
    archive_volumes, recovery_volume_for, source_volume_group, volume_names, ArchiveVolumes,
    RarBackend,
};
#[doc(hidden)]
pub use rar::{
    recovery_space, recovery_worker_entry, worker_entry, RecoveryStep, RECOVERY_MAX_VOLUMES,
};
pub use relocation::{MoveRoots, MoveSourceScope, PathWatch};
pub use trash::{
    cleanup_sources, replacement_candidate, trash_sources, verify_replacement, Replacement,
};
pub use tree::EntryPreview;
pub use work::download;
pub use work::{
    check_job_library, cleanup, cleanup_protected, inspect_recovery, open_installed_entry,
    open_preview, prepare, prepare_move, prepare_protected, suggest_game_folder,
    verify_for_publish, verify_move_for_publish, Prepared, SourceProof, Verified,
};

use serde::{Deserialize, Serialize};
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use uuid::Uuid;

pub type JobId = Uuid;
pub type Result<T> = anyhow::Result<T>;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportMode {
    Copy,
    Move,
    ExtractRar,
}

/// The source scope explicitly selected before a job's first filesystem scan.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    File,
    Directory,
}

impl SourceKind {
    pub fn from_directory(directory: bool) -> Self {
        if directory {
            Self::Directory
        } else {
            Self::File
        }
    }

    fn check(self, directory: bool) -> Result<()> {
        if self != Self::from_directory(directory) {
            return Err(problem(
                Issue::SourceChanged,
                "source type differs from the selected file or directory",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ImportPlan {
    pub source: PathBuf,
    pub library_root: PathBuf,
    /// Relative category and game folder, required before publication.
    pub destination: Option<PathBuf>,
    pub mode: ImportMode,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Pending,
    Waiting,
    Ready,
    Publishing,
    Published,
    CancelPending,
    Cancelled,
    Review,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Job {
    pub id: JobId,
    /// Invalidate stale worker results when cancellation or a new file result
    /// changes ownership. A metadata-only destination change keeps it stable.
    pub generation: u64,
    pub state: JobState,
    pub plan: ImportPlan,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_kind: Option<SourceKind>,
    pub prepared: Option<Prepared>,
    pub published: Option<Published>,
    pub issue: Option<Issue>,
    #[serde(default)]
    pub target_root: Option<RootIdentity>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    WindowsExe,
    NativeExecutable,
    JavaJar,
    Nup,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct EntryCandidate {
    /// Relative to the preparation's preview root.
    pub path: PathBuf,
    pub kind: EntryKind,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Published {
    pub job_id: JobId,
    /// Path to the published game directory.
    pub path: PathBuf,
    pub source_retained: bool,
    pub entries: Vec<EntryCandidate>,
    #[serde(default)]
    pub origin: RootIdentity,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Issue {
    Cancelled,
    Busy,
    Conflict,
    NoSpace,
    NeedPassword,
    BadPassword,
    MissingVolume,
    SourceUnavailable,
    SourceChanged,
    UnsafePath,
    Limit,
    BackendUnavailable,
    InvalidArchive,
    Unsupported,
    Review,
    Io,
}

#[derive(Debug)]
struct StorageError {
    issue: Issue,
    message: &'static str,
}

impl fmt::Display for StorageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message)
    }
}

impl std::error::Error for StorageError {}

fn problem(issue: Issue, message: &'static str) -> anyhow::Error {
    StorageError { issue, message }.into()
}

/// The closed set of fixed storage diagnostics. Never format caller context
/// here: it can contain user paths or details supplied by a remote service.
pub fn diagnostic(error: &anyhow::Error) -> Option<&'static str> {
    error
        .downcast_ref::<StorageError>()
        .map(|problem| problem.message)
}

/// Stable public classification for UI and persistent failure records.
pub fn issue(error: &anyhow::Error) -> Issue {
    if let Some(error) = error.downcast_ref::<StorageError>() {
        return error.issue;
    }
    if let Some(error) = error.downcast_ref::<io::Error>() {
        if error.kind() == io::ErrorKind::InvalidData {
            return Issue::UnsafePath;
        }
        if error.kind() == io::ErrorKind::Unsupported {
            return Issue::Unsupported;
        }
        match error.raw_os_error() {
            Some(libc::ENOSPC | libc::EDQUOT) => return Issue::NoSpace,
            Some(libc::ELOOP | libc::ENOTDIR) => return Issue::UnsafePath,
            Some(libc::ENOSYS | libc::EOPNOTSUPP | libc::EXDEV) => return Issue::Unsupported,
            Some(libc::EEXIST | libc::ENOTEMPTY) => return Issue::Conflict,
            Some(libc::ESTALE | libc::ENODEV | libc::ENXIO) => return Issue::SourceUnavailable,
            _ => {}
        }
    }
    if let Some(rusqlite::Error::SqliteFailure(error, _)) = error.downcast_ref::<rusqlite::Error>()
    {
        if error.code == rusqlite::ErrorCode::DiskFull {
            return Issue::NoSpace;
        }
    }
    Issue::Io
}

#[derive(Default, Clone)]
pub struct Cancellation {
    cancelled: Arc<AtomicBool>,
    progress: Option<ProgressSink>,
}

pub type ProgressSink = Arc<dyn Fn(Progress) + Send + Sync>;

impl Cancellation {
    /// Attach a reporter only to the worker's copy. The actor keeps the bare token.
    pub fn with_progress(mut self, progress: Option<ProgressSink>) -> Self {
        self.progress = progress;
        self
    }

    pub fn same_work(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.cancelled, &other.cancelled)
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            return Err(problem(Issue::Cancelled, "import cancelled"));
        }
        Ok(())
    }
}

/// A session-owned value. It intentionally has no serialization, Debug, or
/// Clone implementation. Clear the enclosing value when the session ends.
pub struct SessionPassword(Vec<u8>);

impl SessionPassword {
    pub fn new(password: String) -> Result<Self> {
        let password = Self(password.into_bytes());
        if password.0.is_empty() || password.0.len() > 508 || password.0.contains(&0) {
            return Err(problem(
                Issue::BadPassword,
                "invalid password length or encoding",
            ));
        }
        Ok(password)
    }
}

impl Drop for SessionPassword {
    fn drop(&mut self) {
        for byte in &mut self.0 {
            // Best-effort erasure of this owned buffer. The decoder runs in a
            // short-lived process and other callers may own separate copies.
            unsafe { std::ptr::write_volatile(byte, 0) };
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Limits {
    pub bytes: u64,
    pub entries: usize,
    pub depth: usize,
    pub keep_free_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            bytes: 512 * 1024 * 1024 * 1024,
            entries: 150_000,
            depth: 64,
            keep_free_bytes: 0,
        }
    }
}

impl Limits {
    fn validate(self) -> Result<()> {
        if self.bytes == 0
            || self.entries == 0
            || self.entries > 250_000
            || self.depth == 0
            || self.depth > 64
        {
            return Err(problem(Issue::Limit, "invalid import limits"));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkPhase {
    Scan,
    Copy,
    ReadVolumes,
    CheckRecovery,
    Recover,
    Reextract,
    Extract,
    VerifySource,
    Verify,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Reread {
    NoCheckpoint,
    Source,
    Local,
    Unverified,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct DownloadProgress {
    pub total: Option<u64>,
    pub retained: u64,
    pub downloaded: u64,
    pub durable: u64,
    pub restarted: Option<Reread>,
    #[serde(default)]
    pub completed: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Progress {
    pub phase: WorkPhase,
    /// Known byte count for this phase. Never require a second directory walk.
    pub total: Option<u64>,
    pub bytes: u64,
    pub entries: usize,
    pub download: Option<DownloadProgress>,
}

/// Maximum number of early candidates, independent of the final manifest.
pub const ENTRY_PREVIEW_LIMIT: usize = 32;

#[derive(Default)]
pub struct WorkOptions {
    pub limits: Limits,
    pub rar: Option<RarBackend>,
    pub password: Option<Arc<SessionPassword>>,
    pub progress: Option<ProgressSink>,
    pub on_entry: Option<Arc<dyn Fn(EntryPreview) + Send + Sync>>,
    /// An extraction attempt that exposed entries is about to be discarded.
    pub on_entry_reset: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl WorkOptions {
    fn download_progress(&self, value: DownloadProgress, entries: usize) {
        if let Some(progress) = &self.progress {
            progress(Progress {
                phase: WorkPhase::Copy,
                total: value.total,
                bytes: value.retained.saturating_add(value.downloaded),
                entries,
                download: Some(value),
            });
        }
    }

    fn progress(&self, phase: WorkPhase, bytes: u64, entries: usize) {
        self.progress_with_total(phase, bytes, entries, None);
    }

    fn progress_with_total(
        &self,
        phase: WorkPhase,
        bytes: u64,
        entries: usize,
        total: Option<u64>,
    ) {
        if let Some(progress) = &self.progress {
            progress(Progress {
                phase,
                total,
                bytes,
                entries,
                download: None,
            });
        }
    }
}
