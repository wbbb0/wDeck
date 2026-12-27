//! A core-owned record and worker-owned filesystem proof for irreversible commits.
pub(crate) mod evidence;
mod persistence;
#[cfg(test)]
mod tests;
mod worker;

pub use persistence::{begin_operation, begin_restore, finish_operation, pending_operations};
pub(crate) use persistence::{has_pending, install_schema};
pub use worker::{
    execute_operation, execute_operation_with_progress, execute_restore, inspect_operation,
    prepare_publication, prepare_publication_protected, prepare_restore, prepare_retirement,
};

use crate::trash::PreparedTrash;
use crate::work::Rename;
use crate::{ImportPlan, Issue, Job, JobId, Limits, MoveRoots, Published};
use evidence::{Evidence, Location, TrashInfo};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::path::PathBuf;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationKind {
    Publish,
    Replace,
    Retire,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct OperationIntent {
    id: Uuid,
    job_id: JobId,
    generation: u64,
    plan: ImportPlan,
    kind: OperationKind,
    paths: Vec<PathBuf>,
    limits: Limits,
    publication: Option<Publication>,
    retirements: Vec<Retirement>,
    installed: Option<Installed>,
    previous_published: Option<Published>,
    restore_attempt: Option<Uuid>,
}

impl OperationIntent {
    pub fn id(&self) -> Uuid {
        self.id
    }
    pub fn job_id(&self) -> JobId {
        self.job_id
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn kind(&self) -> OperationKind {
        self.kind
    }
    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }
    pub fn restoring(&self) -> bool {
        self.restore_attempt.is_some()
    }
    pub fn previous_publication(&self) -> Option<&Published> {
        self.previous_published.as_ref()
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct Publication {
    from: Location,
    to: Option<Location>,
    evidence: Evidence,
    published: Published,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct Retirement {
    from: Location,
    to: Location,
    info: TrashInfo,
    evidence: Evidence,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct Installed {
    location: Location,
    evidence: Evidence,
}

pub struct PreparedOperation {
    job: Job,
    intent: OperationIntent,
    work: Work,
    info_files: Vec<File>,
    protected: Vec<PathBuf>,
}

impl PreparedOperation {
    pub fn intent(&self) -> &OperationIntent {
        &self.intent
    }
}

enum Work {
    Reference,
    Publish(Box<Rename>),
    Retire(Box<PreparedTrash>),
}

pub struct AuthorizedOperation(PreparedOperation);

pub struct PreparedRestore {
    intent: OperationIntent,
    roots: MoveRoots,
    /// Recheck the same protection snapshot before applying the confirmation.
    /// The caller's current authorization check invalidates changes to it.
    protected: Vec<PathBuf>,
}

pub struct AuthorizedRestore(PreparedRestore);

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OperationOutcome {
    Published(Published),
    Retired(PathBuf),
    Restored,
    Unchanged,
    Review,
}

#[derive(Clone, Debug)]
pub struct OperationReport {
    intent: OperationIntent,
    issue: Option<Issue>,
    locations: Vec<LocationReport>,
    outcome: OperationOutcome,
    can_restore: bool,
}

impl OperationReport {
    pub fn intent(&self) -> &OperationIntent {
        &self.intent
    }
    pub fn issue(&self) -> Option<Issue> {
        self.issue
    }
    pub fn locations(&self) -> &[LocationReport] {
        &self.locations
    }
    pub fn can_restore(&self) -> bool {
        self.can_restore
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocationReport {
    pub path: PathBuf,
    pub state: LocationState,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LocationState {
    Expected,
    Missing,
    Conflict,
    Unavailable,
}
