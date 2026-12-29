//! Read-only library projection. Only a real file job may occupy a tile.
//! A draft, edit, relocation or post-publication cleanup is never a game.
use crate::{
    model::{Step, Task},
    pages, Workflow,
};
use wdeck_protocol::{Game, GameTask, GameTaskKind};
use wdeck_storage::{Issue, OperationKind};

impl Workflow {
    fn tile_source(&self, key: &str) -> Option<(&Task, GameTask)> {
        let t = self.tasks.get(key)?;
        if !self.has_card(key) || !t.new_import() {
            return None;
        }
        // The operation owns the page from authorization through registration
        // and any retry. After a restart even a retirement can be in Review.
        let state = if let Some(view) = self.operations.get(key) {
            if view.intent.kind() == OperationKind::Retire {
                return None;
            }
            GameTask {
                kind: if view.is_reviewing() {
                    GameTaskKind::ImportPending
                } else {
                    GameTaskKind::Importing
                },
                detail: view.subtitle().into(),
                percent: None,
            }
        } else {
            // Pre-confirmation rows can still own a file transaction from
            // an older release. Never mistake an ordinary transfer for one.
            if !t.submitted() && !matches!(t.step, Step::Publishing | Step::Review) {
                return None;
            }
            if matches!(t.step, Step::Done | Step::Trashing | Step::TrashConfirm) {
                return None;
            }
            t.tile_task(self.storage_status(key, t))
        };
        Some((t, state))
    }

    pub fn import_tile(&self, key: &str) -> Option<Game> {
        let (t, state) = self.tile_source(key)?;
        Some(Game {
            // Publication commits the same UUID. No command uses it to launch
            // until the real installation is registered.
            id: t.id.to_string(),
            name: if t.name.trim().is_empty() {
                t.title()
            } else {
                t.name.trim().to_owned()
            },
            developer: t.maker.clone(),
            runner: t.runner,
            category: t.category.clone(),
            art: t.art.clone(),
            task: Some(state),
            ..Default::default()
        })
    }

    pub fn import_tile_task(&self, key: &str) -> Option<GameTask> {
        self.tile_source(key).map(|(_, state)| state)
    }
}

impl Task {
    fn tile_task(&self, queued: Option<&str>) -> GameTask {
        use GameTaskKind::{ImportFailed, ImportPending, Importing};
        let status = |kind, detail: &str| GameTask {
            kind,
            detail: detail.into(),
            percent: None,
        };
        if self.step == Step::Cancelling {
            return status(Importing, pages::status(self));
        }
        if let Some(issue) = self.issue {
            let kind = match issue {
                Issue::InvalidArchive
                | Issue::Io
                | Issue::Limit
                | Issue::UnsafePath
                | Issue::Unsupported
                | Issue::BackendUnavailable => ImportFailed,
                Issue::SourceUnavailable
                    if self.network_error.is_some_and(|e| {
                        matches!(
                            e,
                            wdeck_protocol::NetworkError::Timeout
                                | wdeck_protocol::NetworkError::Offline
                        )
                    }) =>
                {
                    ImportFailed
                }
                _ => ImportPending,
            };
            return status(kind, pages::task_issue(self, issue));
        }
        if matches!(
            self.step,
            Step::Review
                | Step::ReplaceConfirm
                | Step::MoveConfirm
                | Step::Entry
                | Step::Source
                | Step::Metadata
                | Step::Artwork
                | Step::Confirm
        ) {
            return status(ImportPending, pages::status(self));
        }
        let h = self.header(queued);
        let percent = h
            .done
            .zip(h.total)
            .filter(|(_, total)| queued.is_none() && *total > 0)
            .map(|(done, total)| ((done as u128 * 100 / total as u128).min(100)) as u8);
        GameTask {
            kind: Importing,
            detail: h.phase,
            percent,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task_key;
    use wdeck_storage::ImportMode;

    #[test]
    fn unconfirmed_tasks_never_become_games_even_if_preparation_failed() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("library");
        let db = rusqlite::Connection::open_in_memory()?;
        let mut w = Workflow::open(&db, root.clone(), dir.path().join("art"))?;
        for mode in [
            ImportMode::Reference,
            ImportMode::Move,
            ImportMode::Copy,
            ImportMode::ExtractRar,
        ] {
            let mut task = Task::new(root.clone());
            task.mode = mode;
            let key = task_key(task.id);
            w.tasks.insert(key.clone(), task);
            for step in [
                Step::Creating,
                Step::Preparing,
                Step::Entry,
                Step::Metadata,
                Step::Confirm,
                Step::ReplaceConfirm,
                Step::Cancelling,
            ] {
                w.tasks.get_mut(&key).unwrap().step = step;
                assert!(w.has_card(&key));
                assert!(w.import_tile(&key).is_none());
                w.tasks.get_mut(&key).unwrap().issue = Some(Issue::Io);
                assert!(w.import_tile_task(&key).is_none());
                w.tasks.get_mut(&key).unwrap().clear_issue();
            }
        }
        Ok(())
    }

    #[test]
    fn only_actual_failures_use_the_error_badge() {
        let mut task = Task::new("/library".into());
        task.step = Step::Preparing;
        for (issue, kind) in [
            (Issue::NeedPassword, GameTaskKind::ImportPending),
            (Issue::BadPassword, GameTaskKind::ImportPending),
            (Issue::NoSpace, GameTaskKind::ImportPending),
            (Issue::MissingVolume, GameTaskKind::ImportPending),
            (Issue::Io, GameTaskKind::ImportFailed),
            (Issue::InvalidArchive, GameTaskKind::ImportFailed),
        ] {
            task.issue = Some(issue);
            let badge = task.tile_task(None);
            assert_eq!(badge.kind, kind);
            assert!(badge.importing());
            assert_eq!(badge.detail, pages::task_issue(&task, issue));
            assert_eq!(badge.percent, None);
        }
        task.clear_issue();
        task.step = Step::ReplaceConfirm;
        let badge = task.tile_task(None);
        assert_eq!(badge.kind, GameTaskKind::ImportPending);
        assert_eq!(badge.detail, "目标已存在");
        task.step = Step::Cancelling;
        assert_eq!(task.tile_task(None).kind, GameTaskKind::Importing);
    }
}
