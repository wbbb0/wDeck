use super::*;
use crate::jobs::{load, set_published, set_state};
use crate::{lexical_overlap, problem, ImportMode, JobState, Result};
use rusqlite::{params, Connection, OptionalExtension, Transaction};

pub(crate) fn install_schema(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS storage_operation_intents (
            id         TEXT PRIMARY KEY NOT NULL,
            job_id     TEXT NOT NULL,
            generation INTEGER NOT NULL,
            record     TEXT NOT NULL,
            UNIQUE(job_id, generation)
        );",
    )?;
    Ok(())
}

pub(crate) fn has_pending(db: &Connection, job_id: JobId) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM storage_operation_intents WHERE job_id = ?1)",
        [job_id.to_string()],
        |row| row.get(0),
    )?)
}

pub fn pending_operations(db: &Connection) -> Result<Vec<OperationIntent>> {
    let mut stmt = db.prepare("SELECT record FROM storage_operation_intents ORDER BY rowid")?;
    let mut rows = stmt.query([])?;
    let mut intents = Vec::new();
    while let Some(row) = rows.next()? {
        intents.push(serde_json::from_str(&row.get::<_, String>(0)?)?);
    }
    Ok(intents)
}

fn load_intent(db: &Connection, id: Uuid) -> Result<Option<OperationIntent>> {
    let record: Option<String> = db
        .query_row(
            "SELECT record FROM storage_operation_intents WHERE id = ?1",
            [id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    Ok(record.as_deref().map(serde_json::from_str).transpose()?)
}

fn require_full(db: &Connection) -> Result<()> {
    let synchronous: i64 = db.pragma_query_value(None, "synchronous", |row| row.get(0))?;
    if synchronous < 2 {
        return Err(problem(
            Issue::Review,
            "storage operation requires durable SQLite commits",
        ));
    }
    Ok(())
}

pub fn begin_operation(db: &Connection, value: PreparedOperation) -> Result<AuthorizedOperation> {
    require_full(db)?;
    let tx = db.unchecked_transaction()?;
    let intent = &value.intent;
    if load(&tx, value.job.id)?.as_ref() != Some(&value.job) {
        return Err(problem(Issue::Busy, "prepared operation is stale"));
    }
    for other in pending_operations(&tx)? {
        if other.job_id == intent.job_id
            || intent.paths.iter().any(|path| {
                other
                    .paths
                    .iter()
                    .any(|reserved| lexical_overlap(path, reserved))
            })
        {
            return Err(problem(
                Issue::Busy,
                "storage operation overlaps a pending intent",
            ));
        }
    }
    tx.execute(
        "INSERT INTO storage_operation_intents (id, job_id, generation, record) VALUES (?1, ?2, ?3, ?4)",
        params![intent.id.to_string(), intent.job_id.to_string(), i64::try_from(intent.generation)?, serde_json::to_string(intent)?],
    )?;
    if intent.kind != OperationKind::Retire {
        set_state(&tx, intent.job_id, JobState::Publishing, None)?;
    }
    tx.commit()?;
    Ok(AuthorizedOperation(value))
}

pub fn begin_restore(db: &Connection, mut value: PreparedRestore) -> Result<AuthorizedRestore> {
    require_full(db)?;
    let tx = db.unchecked_transaction()?;
    if load_intent(&tx, value.intent.id)?.as_ref() != Some(&value.intent) {
        return Err(problem(Issue::Busy, "restore confirmation is stale"));
    }
    value.intent.restore_attempt = Some(Uuid::new_v4());
    tx.execute(
        "UPDATE storage_operation_intents SET record = ?2 WHERE id = ?1",
        params![
            value.intent.id.to_string(),
            serde_json::to_string(&value.intent)?
        ],
    )?;
    tx.commit()?;
    Ok(AuthorizedRestore(value))
}

pub fn finish_operation(
    db: &Connection,
    report: &OperationReport,
    register: impl FnOnce(&Transaction<'_>, &Published) -> Result<()>,
) -> Result<OperationOutcome> {
    require_full(db)?;
    let tx = db.unchecked_transaction()?;
    let intent = &report.intent;
    if load_intent(&tx, intent.id)?.as_ref() != Some(intent) {
        return Err(problem(Issue::Busy, "operation report is stale"));
    }
    if report.outcome == OperationOutcome::Review {
        return Ok(OperationOutcome::Review);
    }
    let job = load(&tx, intent.job_id)?;
    if let Some(job) = &job {
        let expected_state = if intent.kind == OperationKind::Retire {
            JobState::Published
        } else {
            JobState::Publishing
        };
        if job.state != expected_state
            || job.plan != intent.plan
            || job.generation != intent.generation
            || job.published != intent.previous_published
        {
            return Err(problem(
                Issue::Busy,
                "job changed before operation completion",
            ));
        }
    } else if report.outcome != OperationOutcome::Restored
        && !(intent.plan.mode == ImportMode::Reference
            && report.outcome == OperationOutcome::Unchanged)
    {
        return Ok(OperationOutcome::Review);
    }
    match &report.outcome {
        OperationOutcome::Published(published) => {
            register(&tx, published)?;
            set_published(&tx, published)?;
        }
        OperationOutcome::Retired(_) => {
            let mut published = job
                .and_then(|job| job.published)
                .ok_or_else(|| problem(Issue::Review, "retired job is missing its installation"))?;
            published.source_retained = false;
            set_published(&tx, &published)?;
        }
        OperationOutcome::Restored | OperationOutcome::Unchanged => {
            if job.is_some() && intent.kind != OperationKind::Retire {
                set_state(&tx, intent.job_id, JobState::Ready, report.issue)?;
            }
        }
        OperationOutcome::Review => unreachable!(),
    }
    tx.execute(
        "DELETE FROM storage_operation_intents WHERE id = ?1",
        [intent.id.to_string()],
    )?;
    tx.commit()?;
    Ok(report.outcome.clone())
}
