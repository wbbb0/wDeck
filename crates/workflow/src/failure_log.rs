//! The journal is shared outside the importer. Only emit closed enums, UUIDs
//! and fixed storage diagnostics. Never format a plan, path, message or error chain.
use crate::{diagnostics, model::Task, worker::Completion};
use wdeck_protocol::NetworkError;
use wdeck_storage::{self as storage, Issue};

fn summary(task: &Task) -> String {
    format!("wDeck import task={} generation={} revision={} stage={:?} mode={:?} remote={} issue={:?} network={:?}",
        task.id, task.prepared.as_ref().map_or(0, |j| j.generation), task.revision, task.step, task.mode,
        task.remote.is_some(), task.issue, task.network_error)
}

pub(crate) fn task(task: &Task) {
    if task.issue != Some(Issue::Cancelled) {
        eprintln!("{}", summary(task));
    }
}

pub(crate) fn worker(task: &Task, result: &Completion) {
    let (stage, error) = match result {
        Completion::Create(_, Err(e)) => ("create", e),
        Completion::Prepare(_, _, Err(e)) => ("prepare", e),
        Completion::Publication(Err(e)) => ("verify", e),
        Completion::Recover(_, Err(e)) => ("recover", e),
        Completion::Retirement(Err(e)) => ("retire", e),
        Completion::Abandon(Err(e)) => ("abandon", e),
        Completion::RestorePrepared(Err(e)) => ("restore", e),
        Completion::Operation(report) => {
            if let Some(issue) = report.issue().filter(|i| *i != Issue::Cancelled) {
                let intent = report.intent();
                eprintln!(
                    "wDeck import task={} generation={} stage=operation kind={:?} issue={issue:?}",
                    intent.job_id(),
                    intent.generation(),
                    intent.kind()
                );
            }
            return;
        }
        _ => return,
    };
    let network = error.downcast_ref::<NetworkError>().copied();
    let issue = if network.is_some() {
        Issue::SourceUnavailable
    } else {
        storage::issue(error)
    };
    if issue == Issue::Cancelled || network == Some(NetworkError::Cancelled) {
        return;
    }
    let generation = task.prepared.as_ref().map_or(0, |job| job.generation);
    let errno = error
        .downcast_ref::<std::io::Error>()
        .and_then(std::io::Error::raw_os_error);
    let reason = storage::diagnostic(error);
    eprintln!("wDeck import task={} generation={generation} stage={stage} mode={:?} issue={issue:?} network={network:?} errno={errno:?} reason={reason:?}",task.id,task.mode);
    diagnostics::log_detail(task.id, generation, error);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn journal_excludes_task_text_and_paths() {
        let mut task = Task::new("/private-host/game-secret".into());
        task.name = "game-secret".into();
        task.message = "password-secret".into();
        task.network_error = Some(NetworkError::Changed);
        let line = summary(&task);
        assert!(line.contains("Changed") && line.contains(&task.id.to_string()));
        assert!(!line.contains("secret") && !line.contains("private-host"));
    }
}
