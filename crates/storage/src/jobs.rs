use crate::names::target_key;
use crate::work::{publication, recovered_publication, validate_plan, Prepared, Verified};
use crate::{
    inspect_recovery, problem, verify_for_publish, Cancellation, ImportMode, ImportPlan, Issue,
    Job, JobId, JobState, Published, Result, RootIdentity, SourceKind,
};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::path::Path;
use uuid::Uuid;

/// Install into the actor's existing database. The owner should choose a
/// durable synchronous mode and keep the database on locally durable storage.
pub fn install_schema(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS storage_jobs (
            id              TEXT PRIMARY KEY NOT NULL,
            generation      INTEGER NOT NULL,
            state           TEXT NOT NULL,
            plan            TEXT NOT NULL,
            prepared        TEXT,
            published       TEXT,
            issue           TEXT,
            target_root     TEXT
        );
        CREATE TABLE IF NOT EXISTS current_directory_proofs (
            installation TEXT PRIMARY KEY NOT NULL,
            position INTEGER NOT NULL,
            data TEXT NOT NULL
        );",
    )?;
    let mut columns = db.prepare("PRAGMA table_info(storage_jobs)")?;
    let columns_have_root = columns
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .contains(&"target_root".to_owned());
    drop(columns);
    if !columns_have_root {
        db.execute("ALTER TABLE storage_jobs ADD COLUMN target_root TEXT", [])?;
    }
    crate::operations::install_schema(db)?;
    Ok(())
}

pub fn create(db: &Connection, plan: &ImportPlan) -> Result<Job> {
    create_idempotent(db, Uuid::new_v4(), plan)
}

pub fn create_idempotent(db: &Connection, id: JobId, plan: &ImportPlan) -> Result<Job> {
    create_with_move(db, id, plan, false)
}

pub fn create_move_idempotent(
    db: &Connection,
    id: JobId,
    plan: &ImportPlan,
    roots: &crate::MoveRoots,
) -> Result<Job> {
    if plan.mode != ImportMode::Move || !roots.allows(&plan.source) {
        return Err(problem(Issue::UnsafePath, "move source is not approved"));
    }
    create_with_move(db, id, plan, true)
}

fn create_with_move(
    db: &Connection,
    id: JobId,
    plan: &ImportPlan,
    allow_move: bool,
) -> Result<Job> {
    validate_plan(plan, allow_move)?;
    if let Some(job) = load(db, id)? {
        if &job.plan != plan {
            return Err(problem(
                Issue::Conflict,
                "job identity already belongs to another plan",
            ));
        }
        return Ok(job);
    }
    create_prepared_idempotent(db, id, capture_creation(plan.clone(), None)?)
}

/// Preserve the existing plan JSON layout while binding newer selections.
#[derive(Serialize, Deserialize)]
struct StoredPlan {
    #[serde(flatten)]
    plan: ImportPlan,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_kind: Option<SourceKind>,
}

pub struct PreparedJobCreation {
    plan: ImportPlan,
    target_root: Option<RootIdentity>,
    source_kind: Option<SourceKind>,
}

impl PreparedJobCreation {
    pub fn source_kind(&self) -> Option<SourceKind> {
        self.source_kind
    }
}

/// Resolve the target root on the storage worker before handing the plan to SQLite.
pub fn prepare_job_creation(
    plan: ImportPlan,
    roots: Option<&crate::MoveRoots>,
) -> Result<PreparedJobCreation> {
    prepare_job_creation_with_source_kind(plan, roots, None)
}

pub fn prepare_job_creation_with_source_kind(
    plan: ImportPlan,
    roots: Option<&crate::MoveRoots>,
    expected: Option<SourceKind>,
) -> Result<PreparedJobCreation> {
    let approved = roots.is_some_and(|roots| roots.allows(&plan.source));
    validate_plan(&plan, approved)?;
    capture_creation(plan, expected)
}

fn capture_creation(
    plan: ImportPlan,
    source_kind: Option<SourceKind>,
) -> Result<PreparedJobCreation> {
    let target_root = plan
        .library_root
        .as_deref()
        .map(RootIdentity::capture)
        .transpose()?;
    Ok(PreparedJobCreation {
        plan,
        target_root,
        source_kind,
    })
}

pub fn create_prepared_idempotent(
    db: &Connection,
    id: JobId,
    value: PreparedJobCreation,
) -> Result<Job> {
    let PreparedJobCreation {
        plan,
        target_root,
        source_kind,
    } = value;
    if let Some(job) = load(db, id)? {
        if job.plan != plan {
            return Err(problem(
                Issue::Conflict,
                "job identity already belongs to another plan",
            ));
        }
        return match source_kind {
            Some(expected) => bind_source_kind(db, id, expected),
            None => Ok(job),
        };
    }
    db.execute(
        "INSERT INTO storage_jobs (id, generation, state, plan, target_root) VALUES (?1, 1, ?2, ?3, ?4)",
        params![
            id.to_string(),
            serde_json::to_string(&JobState::Pending)?,
            serde_json::to_string(&StoredPlan { plan, source_kind })?,
            target_root.as_ref().map(serde_json::to_string).transpose()?,
        ],
    )?;
    require_job(db, id)
}

/// Apply a source choice still present in a legacy draft before retrying I/O.
/// A recorded choice and a prepared source are immutable for this job identity.
pub fn bind_source_kind(db: &Connection, id: JobId, expected: SourceKind) -> Result<Job> {
    let mut job = require_job(db, id)?;
    if let Some(kind) = job.source_kind {
        kind.check(expected == SourceKind::Directory)?;
        return Ok(job);
    }
    if let Some(prepared) = &job.prepared {
        expected.check(prepared.source_is_directory())?;
    }
    if !matches!(
        job.state,
        JobState::Pending | JobState::Waiting | JobState::Ready
    ) || crate::operations::has_pending(db, id)?
    {
        return Err(problem(
            Issue::Busy,
            "source scope cannot change in this job state",
        ));
    }
    job.source_kind = Some(expected);
    store_plan(db, &job)?;
    Ok(job)
}

fn store_plan(db: &Connection, job: &Job) -> Result<()> {
    let plan = StoredPlan {
        plan: job.plan.clone(),
        source_kind: job.source_kind,
    };
    db.execute(
        "UPDATE storage_jobs SET plan = ?2 WHERE id = ?1",
        params![job.id.to_string(), serde_json::to_string(&plan)?],
    )?;
    Ok(())
}

fn decode<T: DeserializeOwned>(index: usize, value: &str) -> rusqlite::Result<T> {
    serde_json::from_str(value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

fn job_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Job> {
    let id = Uuid::parse_str(&row.get::<_, String>(0)?).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
    })?;
    let StoredPlan { plan, source_kind } = decode(3, &row.get::<_, String>(3)?)?;
    Ok(Job {
        id,
        generation: u64::try_from(row.get::<_, i64>(1)?)
            .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(1, -1))?,
        state: decode(2, &row.get::<_, String>(2)?)?,
        plan,
        source_kind,
        prepared: row
            .get::<_, Option<String>>(4)?
            .map(|data| decode(4, &data))
            .transpose()?,
        published: row
            .get::<_, Option<String>>(5)?
            .map(|data| decode(5, &data))
            .transpose()?,
        issue: row
            .get::<_, Option<String>>(6)?
            .map(|data| decode(6, &data))
            .transpose()?,
        target_root: row
            .get::<_, Option<String>>(7)?
            .map(|data| decode(7, &data))
            .transpose()?,
    })
}

pub fn load(db: &Connection, id: JobId) -> Result<Option<Job>> {
    Ok(db.query_row(
        "SELECT id, generation, state, plan, prepared, published, issue, target_root FROM storage_jobs WHERE id = ?1",
        [id.to_string()],
        job_row,
    ).optional()?)
}

/// A later verified location supersedes the original publication. Keep
/// historical jobs immutable, including the scope of file-only imports.
pub fn current_directory_proof(db: &Connection, id: Uuid) -> Result<Option<(u64, RootIdentity)>> {
    Ok(db
        .query_row(
            "SELECT position,data FROM current_directory_proofs WHERE installation=?1",
            [id.to_string()],
            |row| {
                let position: i64 = row.get(0)?;
                Ok((
                    u64::try_from(position)
                        .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, position))?,
                    decode(1, &row.get::<_, String>(1)?)?,
                ))
            },
        )
        .optional()?)
}

/// Read registration scope without deserializing a large prepared manifest on
/// the session actor. Old records without publication evidence stay restricted.
pub fn directory_registration(db: &Connection, id: JobId, origin: &RootIdentity) -> Result<bool> {
    let state = serde_json::to_string(&JobState::Published)?;
    let published_origin: Option<String> = db
        .query_row(
            "SELECT json_extract(published,'$.origin') FROM storage_jobs
             WHERE id=?1 AND state=?2 AND prepared IS NOT NULL
               AND (json_extract(plan,'$.mode') IN ('copy','move','extract_rar')
                    OR (json_extract(plan,'$.mode')='reference'
                        AND json_extract(prepared,'$.source.directory')=1))",
            params![id.to_string(), state],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    Ok(published_origin
        .as_deref()
        .map(serde_json::from_str::<RootIdentity>)
        .transpose()?
        .as_ref()
        == Some(origin))
}

pub fn list(db: &Connection) -> Result<Vec<Job>> {
    let mut statement = db.prepare(
        "SELECT id, generation, state, plan, prepared, published, issue, target_root FROM storage_jobs ORDER BY rowid",
    )?;
    let rows = statement.query_map([], job_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn require_job(db: &Connection, id: JobId) -> Result<Job> {
    load(db, id)?.ok_or_else(|| problem(Issue::Review, "unknown import job"))
}

fn reviewed_move(job: &Job) -> Result<()> {
    validate_plan(&job.plan, true)?;
    let prepared = crate::work::need_prepared(job)?;
    if job.state != JobState::Review
        || job.plan.mode != ImportMode::Move
        || job.plan.destination.is_none()
        || job.published.is_some()
        || !crate::work::approved_move(prepared)
        || prepared.job_id != job.id
        || prepared.generation != job.generation
        || prepared.origin == RootIdentity::default()
        || !prepared.source_is_directory()
        || prepared.source != prepared.artifact
    {
        return Err(problem(
            Issue::Review,
            "expected an approved move under review",
        ));
    }
    Ok(())
}

/// Resume reconciliation only. Never executes or authorizes another rename.
pub fn recheck_move(db: &Connection, id: JobId) -> Result<Job> {
    let mut job = require_job(db, id)?;
    reviewed_move(&job)?;
    if crate::operations::has_pending(db, id)? {
        return Err(problem(
            Issue::Busy,
            "operation already has a recovery intent",
        ));
    }
    set_state(db, id, JobState::Publishing, None)?;
    job.state = JobState::Publishing;
    job.issue = None;
    Ok(job)
}

/// Dismiss a review only when the approved original is still at its old
/// location and the target is provably absent or unrelated. No cleanup.
pub fn abandon_unmoved(db: &Connection, id: JobId) -> Result<()> {
    let job = require_job(db, id)?;
    finish_abandon_unmoved(db, check_abandon_unmoved(&job)?)
}

pub struct AbandonProof(Job);

pub fn check_abandon_unmoved(job: &Job) -> Result<AbandonProof> {
    reviewed_move(job)?;
    let prepared = crate::work::need_prepared(job)?;
    let original = &prepared.origin;
    let uncertain = || {
        problem(
            Issue::Review,
            "could not establish that the original is still in place",
        )
    };
    if RootIdentity::capture(&job.plan.source)? != *original {
        return Err(uncertain());
    }
    let library = crate::work::open_library(job)?;
    let target = job.plan.destination.as_deref().ok_or_else(uncertain)?;
    match library.read_path(target) {
        Ok(file) if file.metadata()?.is_dir() => {
            if RootIdentity::from_dir(&crate::fs::Dir::from_file(file)?)? == *original {
                return Err(uncertain());
            }
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    if RootIdentity::capture(&job.plan.source)? != *original {
        return Err(uncertain());
    }
    Ok(AbandonProof(job.clone()))
}

pub fn finish_abandon_unmoved(db: &Connection, proof: AbandonProof) -> Result<()> {
    let job = require_job(db, proof.0.id)?;
    if job != proof.0 || crate::operations::has_pending(db, job.id)? {
        return Err(problem(
            Issue::Busy,
            "move review changed during verification",
        ));
    }
    set_state(db, job.id, JobState::Cancelled, Some(Issue::Cancelled))
}

pub(crate) fn set_state(
    db: &Connection,
    id: JobId,
    state: JobState,
    issue: Option<Issue>,
) -> Result<()> {
    db.execute(
        "UPDATE storage_jobs SET state = ?2, issue = ?3 WHERE id = ?1",
        params![
            id.to_string(),
            serde_json::to_string(&state)?,
            issue.as_ref().map(serde_json::to_string).transpose()?
        ],
    )?;
    Ok(())
}

pub fn set_destination(db: &Connection, id: JobId, relative: &Path) -> Result<Job> {
    target_key(relative)?;
    let mut job = require_job(db, id)?;
    if job.plan.mode == ImportMode::Reference
        || !matches!(
            job.state,
            JobState::Pending | JobState::Ready | JobState::Waiting
        )
    {
        return Err(problem(Issue::Busy, "job cannot change its destination"));
    }
    job.plan.destination = Some(relative.into());
    store_plan(db, &job)?;
    Ok(job)
}

/// Advance the generation before sending a new attempt to an I/O worker.
pub fn begin_attempt(db: &Connection, id: JobId) -> Result<Job> {
    let mut job = require_job(db, id)?;
    if !matches!(job.state, JobState::Waiting | JobState::Pending) {
        return Err(problem(
            Issue::Busy,
            "only pending or waiting jobs can retry",
        ));
    }
    job.generation = job
        .generation
        .checked_add(1)
        .ok_or_else(|| problem(Issue::Limit, "job generation exhausted"))?;
    job.state = JobState::Pending;
    job.issue = None;
    db.execute(
        "UPDATE storage_jobs SET generation = ?2, state = ?3, issue = NULL WHERE id = ?1",
        params![
            id.to_string(),
            i64::try_from(job.generation)?,
            serde_json::to_string(&job.state)?
        ],
    )?;
    Ok(job)
}

pub fn record_prepared(db: &Connection, id: JobId, prepared: &Prepared) -> Result<Job> {
    let mut job = require_job(db, id)?;
    if id != prepared.job_id
        || job.generation != prepared.generation
        || !matches!(job.state, JobState::Pending | JobState::Waiting)
    {
        return Err(problem(Issue::Busy, "prepared result is stale"));
    }
    if let Some(expected) = job.source_kind {
        expected.check(prepared.source_is_directory())?;
    }
    job.state = JobState::Ready;
    job.issue = None;
    db.execute(
        "UPDATE storage_jobs SET state = ?2, prepared = ?3, issue = NULL WHERE id = ?1",
        params![
            id.to_string(),
            serde_json::to_string(&job.state)?,
            serde_json::to_string(prepared)?
        ],
    )?;
    job.prepared = Some(prepared.clone());
    Ok(job)
}

pub fn record_failure(db: &Connection, id: JobId, generation: u64, issue: Issue) -> Result<Job> {
    let job = require_job(db, id)?;
    if job.generation != generation
        || !matches!(
            job.state,
            JobState::Pending | JobState::Waiting | JobState::Ready
        )
    {
        return Err(problem(Issue::Busy, "worker failure is stale"));
    }
    let state = if job.state == JobState::Ready {
        JobState::Ready
    } else {
        JobState::Waiting
    };
    set_state(db, id, state, Some(issue))?;
    require_job(db, id)
}

pub fn request_cancel(db: &Connection, id: JobId) -> Result<Job> {
    let job = require_job(db, id)?;
    match job.state {
        JobState::Pending | JobState::Ready | JobState::Waiting => {
            db.execute(
                "UPDATE storage_jobs SET state = ?2, generation = generation + 1, issue = NULL WHERE id = ?1",
                params![id.to_string(), serde_json::to_string(&JobState::CancelPending)?],
            )?;
            require_job(db, id)
        }
        JobState::Publishing => Err(problem(
            Issue::Busy,
            "reconcile publication before cancelling",
        )),
        _ => Ok(job),
    }
}

pub fn finish_cleanup(db: &Connection, id: JobId, generation: u64) -> Result<Job> {
    let job = require_job(db, id)?;
    if job.generation != generation {
        return Err(problem(Issue::Busy, "cleanup result is stale"));
    }
    if job.state == JobState::CancelPending {
        set_state(db, id, JobState::Cancelled, None)?;
        return require_job(db, id);
    }
    if matches!(job.state, JobState::Published | JobState::Cancelled) {
        return Ok(job);
    }
    Err(problem(Issue::Busy, "unexpected cleanup result"))
}

fn register<F>(db: &Connection, published: &Published, register_installation: F) -> Result<()>
where
    F: FnOnce(&Transaction<'_>, &Published) -> Result<()>,
{
    let transaction = db.unchecked_transaction()?;
    register_installation(&transaction, published)?;
    set_published(&transaction, published)?;
    transaction.commit()?;
    Ok(())
}

pub(crate) fn set_published(db: &Connection, published: &Published) -> Result<()> {
    db.execute(
        "UPDATE storage_jobs SET state = ?2, published = ?3, issue = NULL WHERE id = ?1",
        params![
            published.job_id.to_string(),
            serde_json::to_string(&JobState::Published)?,
            serde_json::to_string(published)?
        ],
    )?;
    Ok(())
}

/// Convenience API for callers which can afford blocking on file scanning.
/// Interactive callers run verification on a worker and use publish_verified.
pub fn publish<F>(db: &Connection, id: JobId, register_installation: F) -> Result<Published>
where
    F: FnOnce(&Transaction<'_>, &Published) -> Result<()>,
{
    let job = require_job(db, id)?;
    if let Some(published) = job.published {
        return Ok(published);
    }
    let verified = verify_for_publish(&job, &Cancellation::default())?;
    publish_verified(db, id, verified, register_installation)
}

pub fn publish_verified<F>(
    db: &Connection,
    id: JobId,
    verified: Verified,
    register_installation: F,
) -> Result<Published>
where
    F: FnOnce(&Transaction<'_>, &Published) -> Result<()>,
{
    if crate::operations::has_pending(db, id)? {
        return Err(problem(
            Issue::Busy,
            "publication already has a recovery intent",
        ));
    }
    let job = require_job(db, id)?;
    if let Some(published) = job.published {
        return Ok(published);
    }
    let (published, rename) = publication(&job, verified)?;
    if let Some(rename) = rename {
        set_state(db, id, JobState::Publishing, None)?;
        if let Err(error) = rename.apply() {
            // If the database is also out of space, the durable intent will
            // survive and reconciliation can distinguish the failed rename.
            let _ = set_state(db, id, JobState::Ready, Some(crate::issue(&error)));
            return Err(error);
        }
        rename.sync()?;
        if RootIdentity::capture(&published.path)? != published.origin {
            return Err(problem(
                Issue::Review,
                "installation path changed during publication",
            ));
        }
    }
    register(db, &published, register_installation)?;
    Ok(published)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecoveryCheck {
    Unchanged,
    Register,
    Retry,
    Review,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Recovery {
    Unchanged(JobState),
    Ready,
    Published(Published),
    Review,
}

/// Read-only proof for the old job format. Only the worker can construct it.
pub struct LegacyRecovery {
    previous: Job,
    check: RecoveryCheck,
    published: Option<Published>,
}

pub fn check_legacy_recovery(job: &Job, cancel: &Cancellation) -> Result<LegacyRecovery> {
    let mut check = inspect_recovery(job, cancel)?;
    let published = if check == RecoveryCheck::Register {
        let published = recovered_publication(job, cancel)?;
        if published.is_none() {
            check = RecoveryCheck::Review;
        }
        published
    } else {
        None
    };
    Ok(LegacyRecovery {
        previous: job.clone(),
        check,
        published,
    })
}

pub fn finish_legacy_recovery<F>(
    db: &Connection,
    proof: LegacyRecovery,
    register_installation: F,
) -> Result<Recovery>
where
    F: FnOnce(&Transaction<'_>, &Published) -> Result<()>,
{
    let job = require_job(db, proof.previous.id)?;
    if let Some(published) = &job.published {
        return Ok(Recovery::Published(published.clone()));
    }
    if job != proof.previous || crate::operations::has_pending(db, job.id)? {
        return Err(problem(Issue::Busy, "legacy recovery result is stale"));
    }
    match proof.check {
        RecoveryCheck::Register => {
            let published = proof
                .published
                .ok_or_else(|| problem(Issue::Review, "publication proof missing"))?;
            register(db, &published, register_installation)?;
            Ok(Recovery::Published(published))
        }
        RecoveryCheck::Retry => {
            set_state(db, job.id, JobState::Ready, None)?;
            Ok(Recovery::Ready)
        }
        RecoveryCheck::Review => {
            set_state(db, job.id, JobState::Review, Some(Issue::Review))?;
            Ok(Recovery::Review)
        }
        RecoveryCheck::Unchanged => Ok(Recovery::Unchanged(job.state)),
    }
}

pub fn recover<F>(db: &Connection, id: JobId, register_installation: F) -> Result<Recovery>
where
    F: FnOnce(&Transaction<'_>, &Published) -> Result<()>,
{
    if crate::operations::has_pending(db, id)? {
        return Err(problem(
            Issue::Busy,
            "publication requires its operation proof",
        ));
    }
    let job = require_job(db, id)?;
    let check = inspect_recovery(&job, &Cancellation::default())?;
    finish_recovery(db, &job, check, register_installation)
}

pub fn finish_recovery<F>(
    db: &Connection,
    previous: &Job,
    check: RecoveryCheck,
    register_installation: F,
) -> Result<Recovery>
where
    F: FnOnce(&Transaction<'_>, &Published) -> Result<()>,
{
    if crate::operations::has_pending(db, previous.id)? {
        return Err(problem(
            Issue::Busy,
            "publication requires its operation proof",
        ));
    }
    let job = require_job(db, previous.id)?;
    if let Some(published) = job.published {
        return Ok(Recovery::Published(published));
    }
    if job.plan != previous.plan
        || job.state != previous.state
        || job.generation != previous.generation
    {
        return Err(problem(Issue::Busy, "recovery result is stale"));
    }
    if job.state != JobState::Publishing {
        return Ok(Recovery::Unchanged(job.state));
    }
    match check {
        RecoveryCheck::Register => {
            let Some(published) = recovered_publication(&job, &Cancellation::default())? else {
                set_state(db, job.id, JobState::Review, Some(Issue::Review))?;
                return Ok(Recovery::Review);
            };
            register(db, &published, register_installation)?;
            Ok(Recovery::Published(published))
        }
        RecoveryCheck::Retry => {
            set_state(db, job.id, JobState::Ready, None)?;
            Ok(Recovery::Ready)
        }
        RecoveryCheck::Review => {
            set_state(db, job.id, JobState::Review, Some(Issue::Review))?;
            Ok(Recovery::Review)
        }
        RecoveryCheck::Unchanged => Ok(Recovery::Unchanged(job.state)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    #[test]
    fn old_move_intent_without_explicit_approval_stays_in_review() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let downloads = fixture.path().join("Downloads");
        let source = downloads.join("game");
        let library = fixture.path().join("Games");
        fs::create_dir(&downloads)?;
        fs::create_dir(&source)?;
        fs::create_dir(&library)?;
        fs::write(source.join("fixture.exe"), b"original fixture")?;
        let db = Connection::open_in_memory()?;
        install_schema(&db)?;
        let roots = crate::MoveRoots::new(vec![downloads, library.clone()])?;
        let job = create_move_idempotent(
            &db,
            Uuid::new_v4(),
            &ImportPlan {
                source: source.clone(),
                library_root: Some(library.clone()),
                destination: Some(PathBuf::from("target")),
                mode: ImportMode::Move,
            },
            &roots,
        )?;
        let prepared = crate::prepare_move(
            &job,
            &crate::WorkOptions::default(),
            &Cancellation::default(),
            &[],
            &roots,
        )?;
        let mut legacy = serde_json::to_value(prepared)?;
        legacy.as_object_mut().unwrap().remove("approved_move");
        db.execute(
            "UPDATE storage_jobs SET state = ?1, prepared = ?2 WHERE id = ?3",
            params![
                serde_json::to_string(&JobState::Publishing)?,
                serde_json::to_string(&legacy)?,
                job.id.to_string()
            ],
        )?;
        assert_eq!(
            recover(&db, job.id, |_, _| panic!("registered legacy move"))?,
            Recovery::Review
        );
        assert_eq!(fs::read(source.join("fixture.exe"))?, b"original fixture");
        assert!(recheck_move(&db, job.id).is_err());
        assert!(abandon_unmoved(&db, job.id).is_err());
        assert!(!library.join("target").exists());
        Ok(())
    }
}
