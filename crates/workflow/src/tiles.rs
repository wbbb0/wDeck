//! Read-only library projection. Only a real file job may occupy a tile.
//! A draft, edit, relocation or post-publication cleanup is never a game.
use crate::{
    model::{Step, Task},
    pages, Workflow,
};
use wdeck_protocol::{Game, GameTask, GameTaskKind};
use wdeck_storage::ImportMode;

impl Workflow {
    fn tile_source(&self, key: &str) -> Option<&Task> {
        let t = self.tasks.get(key)?;
        (self.has_card(key) && !self.operations.contains_key(key) && t.has_tile()).then_some(t)
    }

    pub fn import_tile(&self, key: &str) -> Option<Game> {
        let t = self.tile_source(key)?;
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
            task: Some(t.tile_task(self.storage_status(key, t))),
            ..Default::default()
        })
    }

    pub fn import_tile_task(&self, key: &str) -> Option<GameTask> {
        let t = self.tile_source(key)?;
        Some(t.tile_task(self.storage_status(key, t)))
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
                    | Step::Publishing
                    | Step::Review
            )
    }

    fn tile_task(&self, queued: Option<&str>) -> GameTask {
        let failed = self.import_failed() || self.step == Step::Review;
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
