use super::*;
use std::collections::BTreeMap;

impl Core {
    /// Unlike a Library event this never replaces the grid, its hit targets,
    /// or the activation frame. Only send changes in display precision.
    pub(crate) fn set_home_task(&self, id: &str, task: Option<GameTask>) {
        if self.ui.alive(Role::Home) {
            self.ui.emit(
                Role::Home,
                Event::GameTask {
                    id: id.into(),
                    task,
                },
            );
        }
    }

    pub(super) fn import_tile_progress(&mut self, key: &str) {
        let Some(game) = self.monitor.home_imports.get_mut(key) else {
            return;
        };
        let Some(task) = self.workflow.import_tile_task(key) else {
            return;
        };
        if game.task.as_ref() != Some(&task) {
            game.task = Some(task.clone());
            let id = game.id.clone();
            self.set_home_task(&id, Some(task));
        }
    }

    // Keep the sort key stable for the life of the job, independent of
    // byte counters and editor steps. The workflow remains the sole owner.
    pub(super) fn refresh_import_tiles(&mut self) -> bool {
        let old = &self.monitor.home_imports;
        let mut next = BTreeMap::<String, Game>::new();
        for key in self.workflow.card_keys() {
            let Some(mut game) = self.workflow.import_tile(key) else {
                continue;
            };
            // A recovering operation can outlive its registration. Leave
            // maintenance in the switcher, never duplicate a real game.
            // db::list orders canonical UUIDs by id. Avoid rescanning a
            // large catalog for every task when their stages change.
            if uuid::Uuid::parse_str(&game.id).is_ok_and(|id| {
                self.games
                    .binary_search_by_key(&id, |r| r.install.id)
                    .is_ok()
            }) {
                continue;
            }
            game.added = old.get(key).map_or_else(db::now, |old| old.added);
            next.insert(key.into(), game);
        }
        if old == &next {
            return false;
        }
        let deltas_only = old.len() == next.len()
            && next.iter().all(|(key, game)| {
                old.get(key).is_some_and(|prior| {
                    prior.id == game.id
                        && prior.name == game.name
                        && prior.developer == game.developer
                        && prior.runner == game.runner
                        && prior.category == game.category
                        && prior.art == game.art
                })
            });
        if deltas_only {
            for (key, game) in &next {
                if old[key].task != game.task {
                    self.set_home_task(&game.id, game.task.clone());
                }
            }
        }
        self.monitor.home_imports = next;
        !deltas_only
    }

    pub(super) fn open_import_tile(&mut self, id: &str) -> Result<()> {
        let Ok(install) = uuid::Uuid::parse_str(id) else {
            return Ok(());
        };
        let key = wdeck_workflow::task_key(install);
        if self
            .monitor
            .home_imports
            .get(&key)
            .is_some_and(|game| game.id == id)
            && self.workflow.import_tile_task(&key).is_some()
            && !self.games.iter().any(|r| r.install.id == install)
        {
            self.open_import_view(&key, true)?;
        }
        Ok(())
    }

    pub(crate) fn prefetch_selection(&mut self, id: &str) {
        let Ok(install) = uuid::Uuid::parse_str(id) else {
            return;
        };
        if install.to_string() == id
            && !self.tasks.present(id)
            && !self.pending_launch.contains_key(id)
            && self
                .games
                .iter()
                .any(|r| r.install.id == install && r.available && !r.hidden && r.steam.is_none())
        {
            self.prefetch_game(install);
        }
    }
}
