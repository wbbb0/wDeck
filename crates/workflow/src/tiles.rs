//! Read-only library projection. Only a real file job may occupy a tile.
//! A draft, edit, relocation or post-publication cleanup is never a game.
use crate::{
    model::{Step, Task},
    pages, Workflow,
};
use wdeck_protocol::{Game, GameTask, GameTaskKind};
use wdeck_storage::{ImportMode, OperationKind};

impl Workflow {
    fn tile_source(&self, key: &str) -> Option<(&Task, GameTask)> {
        let t = self.tasks.get(key)?;
        if !self.has_card(key) || !t.has_tile() {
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
                    GameTaskKind::ImportFailed
                } else {
                    GameTaskKind::Importing
                },
                detail: view.subtitle().into(),
                percent: None,
            }
        } else {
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
    fn has_tile(&self) -> bool {
        self.new_import()
            && matches!(self.mode, ImportMode::Copy | ImportMode::ExtractRar)
            && matches!(
                self.step,
                Step::Creating
                    | Step::Preparing
                    | Step::Entry
                    | Step::Metadata
                    | Step::Artwork
                    | Step::Confirm
                    | Step::ReplaceConfirm
                    | Step::Publishing
                    | Step::Review
            )
    }

    fn tile_task(&self, queued: Option<&str>) -> GameTask {
        let failed =
            self.import_failed() || matches!(self.step, Step::Review | Step::ReplaceConfirm);
        let mut percent = None;
        let detail = if failed {
            self.issue
                .map_or_else(
                    || pages::status(self),
                    |issue| pages::task_issue(self, issue),
                )
                .to_owned()
        } else if matches!(
            self.step,
            Step::Entry | Step::Metadata | Step::Artwork | Step::Confirm
        ) {
            "文件就绪 · 等待确认".to_owned()
        } else {
            let h = self.header(queued);
            if queued.is_none() {
                percent = h
                    .done
                    .zip(h.total)
                    .filter(|(_, total)| *total > 0)
                    .map(|(done, total)| ((done as u128 * 100 / total as u128).min(100)) as u8);
            }
            h.phase
        };
        GameTask {
            kind: if failed {
                GameTaskKind::ImportFailed
            } else {
                GameTaskKind::Importing
            },
            detail,
            percent,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task_key;
    use wdeck_protocol::GameAction;

    #[test]
    fn replacement_confirmation_stays_on_the_original_import() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("library");
        let db = rusqlite::Connection::open_in_memory()?;
        let mut w = Workflow::open(&db, root.clone(), dir.path().join("art"))?;
        for mode in [ImportMode::Copy, ImportMode::ExtractRar] {
            let mut task = Task::new(root.clone());
            task.mode = mode;
            task.step = Step::ReplaceConfirm;
            let key = task_key(task.id);
            w.tasks.insert(key.clone(), task);
            let tile = w.import_tile(&key).unwrap();
            assert_eq!(tile.primary_action(), GameAction::ImportTask);
            let status = tile.task.unwrap();
            assert_eq!(status.kind, GameTaskKind::ImportFailed);
            assert_eq!(status.detail, "目标已存在");
            assert_eq!(status.percent, None);
            assert_eq!(w.page(&key).unwrap().title, "替换整个目标目录？");
            w.back(&db, &key)?;
            assert_eq!(w.tasks[&key].step, Step::Confirm);
            assert_eq!(w.import_tile(&key).unwrap().id, tile.id);
        }
        Ok(())
    }
}
