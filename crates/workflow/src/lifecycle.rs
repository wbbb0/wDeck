//! Closing a view, dropping a draft and cancelling work have different
//! lifetimes. Only the workflow knows whether storage has crossed a safe point.
use super::*;
use wdeck_protocol::ImportClose;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct CancelTarget {
    id: Uuid,
    step: Step,
    job: Option<(u64, JobState)>,
    issue: Option<Issue>,
    submission: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClosePolicy {
    pub action: ImportClose,
    pub can_hide: bool,
    target: Option<CancelTarget>,
    draft_revision: Option<u64>,
    operation: Option<(Uuid, u64, bool)>,
}

impl Task {
    fn cancel_target(&self) -> CancelTarget {
        CancelTarget {
            id: self.id,
            step: self.step,
            job: self
                .prepared
                .as_ref()
                .map(|job| (job.generation, job.state)),
            issue: self.issue,
            submission: self.submission.as_ref().map(|s| s.revision),
        }
    }

    fn close_action(&self) -> ImportClose {
        if self.editor.frozen || self.sample_prompt {
            return ImportClose::CloseView;
        }
        if self.is_draft() || self.existing.is_some() && self.step != Step::Done {
            return ImportClose::DiscardDraft;
        }
        if self.can_cancel_import()
            || self.relocation.is_some()
                && matches!(
                    self.step,
                    Step::Creating | Step::Preparing | Step::Confirm | Step::MoveConfirm
                )
                && self.prepared.as_ref().is_none_or(|job| {
                    matches!(
                        job.state,
                        JobState::Pending | JobState::Waiting | JobState::Ready
                    )
                })
        {
            return ImportClose::CancelJob;
        }
        ImportClose::CloseView
    }
}

impl Workflow {
    pub(super) fn untouched(&self, key: &str, task: &Task) -> bool {
        task.is_draft()
            && task.source.is_none()
            && task.remote.is_none()
            && task.mode == ImportMode::Reference
            && !task.mode_explicit
            && task.name.is_empty()
            && task.maker.is_empty()
            && task.query.is_empty()
            && task.destination_name.is_empty()
            && task.plan_check.is_none()
            && task.pending_meta.is_none()
            && !self.pickers.contains_key(key)
            && !self.pending.iter().any(|(other, _)| other == key)
            && !self
                .active
                .iter()
                .chain(self.network.active.iter())
                .any(|a| a.key == key)
            && !self.metadata_workers.contains_key(key)
    }

    pub fn close_policy(&self, key: &str) -> Option<ClosePolicy> {
        if !self.has_card(key) {
            return None;
        }
        let task = self.tasks.get(key);
        let operation = self.operations.get(key).map(|view| {
            (
                view.intent.id(),
                view.intent.generation(),
                view.is_reviewing(),
            )
        });
        let action = if operation.is_some() {
            ImportClose::CloseView
        } else {
            task?.close_action()
        };
        Some(ClosePolicy {
            action,
            can_hide: operation.is_none()
                && task.is_some_and(|t| {
                    t.issue.is_none()
                        && !t.sample_prompt
                        && matches!(
                            t.step,
                            Step::Publishing | Step::Cancelling | Step::Trashing | Step::Done
                        )
                }),
            target: task.map(Task::cancel_target),
            draft_revision: task
                .filter(|_| action == ImportClose::DiscardDraft)
                .map(|t| t.revision),
            operation,
        })
    }

    pub fn card_keys(&self) -> impl Iterator<Item = &str> {
        self.tasks
            .keys()
            .filter(|k| !self.operations.contains_key(*k))
            .chain(self.operations.keys())
            .map(String::as_str)
            .filter(|key| self.has_card(key))
    }

    pub fn picking(&self, key: &str) -> bool {
        self.pickers.contains_key(key)
    }

    /// Bind local results to a still-live source or artwork step.
    pub fn local_picker(&self, key: &str) -> Option<(Pick, u64)> {
        let task = self.tasks.get(key)?;
        let purpose = *self.pickers.get(key)?;
        match purpose {
            Pick::Source if task.is_draft() => Some((purpose, task.revision)),
            Pick::Cover | Pick::Logo | Pick::Hero | Pick::Icon if task.in_gallery() => {
                Some((purpose, task.revision))
            }
            _ => None,
        }
    }

    pub fn dismiss_all_pickers(&mut self) {
        self.pickers.clear();
    }

    pub fn confirm_close(
        &mut self,
        db: &Connection,
        key: &str,
        expected: ClosePolicy,
    ) -> Result<Vec<Outcome>> {
        if self.close_policy(key) != Some(expected)
            || !matches!(
                expected.action,
                ImportClose::DiscardDraft | ImportClose::CancelJob
            )
        {
            return Ok(Vec::new());
        }
        self.cancel(db, key)
    }
}
