//! A single interval can own foreground time. No game history or input log.
use crate::{
    clients::Clients,
    db::{self, Record},
    focus::{Focus, Target},
    scene, Core, Tasks,
};
use rusqlite::{Connection, OptionalExtension};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use uuid::Uuid;
use wdeck_protocol::{Field, Role, STEAM_APP_ID};

const INTERVAL: Duration = Duration::from_secs(60);
// Only reachable after sustained storage failures. Never evict an older interval.
const MAX_PENDING: usize = 128;

pub(super) fn install_schema(db: &Connection) -> rusqlite::Result<()> {
    // An uninstalled game may be reattached with its old ID. Do not cascade
    // changes from library records (which are also rewritten by older v5 clients).
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS local_playtime (
        installation TEXT PRIMARY KEY NOT NULL,
        elapsed_ns INTEGER NOT NULL CHECK(typeof(elapsed_ns)='integer' AND elapsed_ns>=0)
    )",
    )
}

#[derive(Clone, Copy)]
struct Interval {
    owner: Uuid,
    started: Instant,
    unpersisted_since: Instant,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Foreground {
    Game(Uuid),
    Other,
}

#[derive(Default)]
pub(super) struct Clock {
    active: Option<Interval>,
    // Completed foreground intervals for runs that can still be resumed.
    runs: HashMap<Uuid, Duration>,
    pending: HashMap<Uuid, Duration>,
    due: Option<Instant>,
    failed: bool,
    overflow_reported: bool,
    // Epoch changes on every foreground handoff. Invalidate also when the
    // window set or the runner's process membership changes within an epoch.
    verified: Option<(u64, u32, Option<Foreground>)>,
    // Loss of confirmation and overlays suspend accounting. Only a confirmed
    // handoff or the end of a run changes the last visited foreground game.
    last_visit: Option<Uuid>,
    last_application: Option<String>,
    steam_prompt_pending: bool,
    visits: HashMap<Uuid, i64>,
    visit_write_failed: bool,
}

fn covered_by_system(
    idle: &crate::idle::State,
    keyboard: &crate::osk::Keyboard,
    now: Instant,
) -> bool {
    keyboard.holds_surface() || idle.input_blocked() || idle.sleep_in_progress(now)
}

fn candidate(focus: &Focus, covered: bool) -> Option<&Target> {
    let scene = focus.current.as_ref()?;
    (!covered && focus.confirmed && scene.layer.as_ref().is_none_or(|layer| layer.passive()))
        .then_some(&scene.base)
}

fn application_id(task: &str) -> Option<&str> {
    if task == "steam" {
        Some(STEAM_APP_ID)
    } else {
        task.strip_prefix("app:")
            .filter(|id| !id.is_empty() && *id != STEAM_APP_ID)
    }
}

impl Core {
    pub(super) fn track_playtime(&mut self) {
        let now = Instant::now();
        let covered = !self.monitor.seat.active()
            || self.done
            || self.control.transition.is_some()
            || covered_by_system(&self.control.idle, &self.control.keyboard, now);
        let owner = candidate(&self.focus, covered).filter(|target| {
            let task = target.task.as_str();
            !self.monitor.game_launches.contains_key(task)
                && !self.activity.closing(task)
                && self.pause.awake(task)
        });
        let clock = &mut self.monitor.playtime;
        let foreground = owner.and_then(|target| {
            clock.verify(&self.ui, &self.tasks, &self.games, self.focus.epoch, target)
        });
        if self.managed {
            let id = match foreground {
                Some(Foreground::Game(id)) => Some(id),
                _ => None,
            };
            clock.observe(&self.db, id, now);
        }
        let application = clock.entered_application(&self.focus, owner, foreground);
        if let Some(id) = clock.entered(foreground) {
            let newest = self
                .games
                .iter()
                .map(Record::last_access)
                .chain(clock.visits.values().copied())
                .max()
                .unwrap_or_default();
            clock.queue_visit(id, db::access_time(db::now(), newest));
            self.write_game_visits();
        } else if let Some(id) = application {
            self.visit_application(&id);
        }
    }

    pub(super) fn write_game_visits(&mut self) {
        for (id, at) in self.monitor.playtime.write_visits(&self.db) {
            self.mark_played(id, at);
        }
    }
}

impl Clock {
    pub(super) fn recheck(&mut self) {
        self.verified = None;
    }

    pub(super) fn pause_for_seat(&mut self, db: &Connection, observed_at: Instant) {
        if let Some(interval) = self.active {
            let end = observed_at
                .min(Instant::now())
                .max(interval.unpersisted_since)
                .max(interval.started);
            self.observe(db, None, end);
        }
    }

    fn verify(
        &mut self,
        ui: &Clients,
        tasks: &Tasks,
        games: &[Record],
        epoch: u64,
        target: &Target,
    ) -> Option<Foreground> {
        if let Some(role) = target.role {
            return matches!(role, Role::Home | Role::Files | Role::Import)
                .then_some(Foreground::Other);
        }
        if let Some((generation, window, foreground)) = self.verified {
            if epoch == generation && target.window == window {
                return foreground;
            }
        }
        let game = Uuid::try_parse(&target.task)
            .ok()
            .and_then(|id| games.iter().find(|record| record.install.id == id));
        let local_game = game.is_some_and(|record| record.steam.is_none());
        let verified = tasks
            .windows
            .iter()
            .find(|window| window.window == target.window)
            .is_some_and(|window| window.previewable_with_implicit(local_game))
            && scene::owns_target(ui, tasks, target, &tasks.windows);
        let foreground = verified.then_some(game.map_or(Foreground::Other, |record| {
            Foreground::Game(record.install.id)
        }));
        self.verified = Some((epoch, target.window, foreground));
        foreground
    }

    fn entered(&mut self, foreground: Option<Foreground>) -> Option<Uuid> {
        let game = match foreground? {
            Foreground::Game(id) => Some(id),
            Foreground::Other => None,
        };
        if self.last_visit == game {
            return None;
        }
        self.last_visit = game;
        game
    }

    pub(super) fn steam_launch_prompt(&mut self) {
        self.steam_prompt_pending = true;
    }

    fn entered_application(
        &mut self,
        focus: &Focus,
        owner: Option<&Target>,
        foreground: Option<Foreground>,
    ) -> Option<String> {
        // A game may hand off to a normal Steam window as well as a dialog.
        // Only a committed handoff consumes that visit. A cancelled request
        // must leave the next intentional switch to Steam eligible.
        if self.steam_prompt_pending {
            if focus
                .current
                .as_ref()
                .is_some_and(|s| s.base.task == "steam")
            {
                self.last_application = Some(STEAM_APP_ID.into());
                self.steam_prompt_pending = false;
            } else if focus.target.as_ref().is_none_or(|s| s.base.task != "steam") {
                self.steam_prompt_pending = false;
            }
        }
        let target = owner?;
        // Management instances also use app: keys. A confirmed builtin ends
        // an app visit but can never supply a desktop ID.
        let id = match target.role {
            Some(role) if role.is_builtin_app() => None,
            Some(_) => return None,
            None => {
                foreground?;
                application_id(&target.task)
            }
        };
        if self.last_application.as_deref() == id {
            return None;
        }
        self.last_application = id.map(str::to_owned);
        self.last_application.clone()
    }

    fn queue_visit(&mut self, id: Uuid, at: i64) {
        if let Some(pending) = self.visits.get_mut(&id) {
            *pending = (*pending).max(at);
        } else if self.visits.len() < MAX_PENDING {
            self.visits.insert(id, at);
        }
    }

    fn write_visits(&mut self, db: &Connection) -> Vec<(Uuid, i64)> {
        if self.visits.is_empty() {
            return Vec::new();
        }
        match db::record_visits(db, self.visits.iter().map(|(&id, &at)| (id, at))) {
            Ok(written) => {
                self.visits.clear();
                self.visit_write_failed = false;
                written
            }
            Err(_) => {
                if !self.visit_write_failed {
                    eprintln!("wDeck game visit write deferred");
                    self.visit_write_failed = true;
                }
                Vec::new()
            }
        }
    }

    fn observe(&mut self, db: &Connection, owner: Option<Uuid>, now: Instant) {
        if self.active.map(|interval| interval.owner) == owner {
            return;
        }
        if let Some(interval) = self.active {
            let id = interval.owner;
            let elapsed = self.runs.entry(id).or_default();
            *elapsed = elapsed.saturating_add(now.saturating_duration_since(interval.started));
            let delta = now.saturating_duration_since(interval.unpersisted_since);
            if !delta.is_zero() {
                if self.pending.len() < MAX_PENDING || self.pending.contains_key(&id) {
                    let total = self.pending.entry(id).or_default();
                    *total = total.saturating_add(delta);
                } else {
                    // Preserve the current interval as an extra transaction row.
                    // The bound only becomes lossy if storage remains unavailable
                    // across more than MAX_PENDING different games.
                    if !self.failed || self.due.is_some_and(|t| now >= t) {
                        self.flush(db, now);
                    }
                    if self.failed && !self.overflow_reported {
                        eprintln!("wDeck playtime backlog full, interval lost");
                        self.overflow_reported = true;
                    }
                }
            }
        }
        self.active = owner.map(|id| {
            self.runs.entry(id).or_default();
            Interval {
                owner: id,
                started: now,
                unpersisted_since: now,
            }
        });
        if owner.is_some() {
            self.due.get_or_insert(now + INTERVAL);
        } else {
            self.recheck();
        }
    }

    pub(super) fn checkpoint(&mut self, db: &Connection, now: Instant) {
        self.recheck();
        if self.due.is_some_and(|deadline| now >= deadline) {
            self.flush(db, now);
        }
    }

    pub(super) fn closed(&mut self, db: &Connection, task: &str, now: Instant) {
        if let Some(id) = application_id(task) {
            if id == STEAM_APP_ID {
                self.steam_prompt_pending = false;
            }
            if self.last_application.as_deref() == Some(id) {
                self.last_application = None;
            }
            self.recheck();
            return;
        }
        let Ok(id) = Uuid::try_parse(task) else {
            return;
        };
        if self.last_visit == Some(id) {
            self.last_visit = None;
        }
        if self.active.is_some_and(|interval| interval.owner == id) {
            self.observe(db, None, now);
        }
        self.runs.remove(&id);
        if self.pending.contains_key(&id) && !self.failed {
            self.flush(db, now);
        }
    }

    pub(super) fn finish(&mut self, db: &Connection, now: Instant) {
        let _ = self.write_visits(db);
        self.flush(db, now);
        self.active = None;
        self.runs.clear();
        self.due = None;
    }

    fn flush(&mut self, db: &Connection, now: Instant) {
        let live = self
            .active
            .map(|interval| {
                (
                    interval.owner,
                    now.saturating_duration_since(interval.unpersisted_since),
                )
            })
            .filter(|(_, delta)| !delta.is_zero());
        if !self.pending.is_empty() || live.is_some() {
            if self.persist(db, live).is_ok() {
                self.pending.clear();
                self.failed = false;
                self.overflow_reported = false;
                if let Some(interval) = self.active.as_mut() {
                    interval.unpersisted_since = now;
                }
            } else if !self.failed {
                eprintln!("wDeck playtime write deferred");
                self.failed = true;
            }
        }
        self.due = (self.active.is_some() || !self.pending.is_empty()).then_some(now + INTERVAL);
    }

    fn persist(&self, db: &Connection, live: Option<(Uuid, Duration)>) -> rusqlite::Result<()> {
        let tx = db::try_write(db)?;
        {
            let mut add = tx.prepare_cached(
                "INSERT INTO local_playtime(installation, elapsed_ns) VALUES (?1, ?2)
                 ON CONFLICT(installation) DO UPDATE SET elapsed_ns =
                    min(9223372036854775807 - excluded.elapsed_ns, elapsed_ns) + excluded.elapsed_ns"
            )?;
            for (id, duration) in self.pending.iter().map(|(i, t)| (*i, *t)).chain(live) {
                let ns = i64::try_from(duration.as_nanos()).unwrap_or(i64::MAX);
                add.execute((id.to_string(), ns))?;
            }
        }
        tx.commit()
    }

    fn total(&self, db: &Connection, id: Uuid, now: Instant) -> rusqlite::Result<Duration> {
        let persisted: Option<i64> = db
            .query_row(
                "SELECT elapsed_ns FROM local_playtime WHERE installation=?1",
                [id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        let pending = self.pending.get(&id).copied().unwrap_or_default();
        let live = self
            .active
            .filter(|interval| interval.owner == id)
            .map(|interval| now.saturating_duration_since(interval.unpersisted_since))
            .unwrap_or_default();
        Ok(
            Duration::from_nanos(persisted.unwrap_or_default().max(0) as u64)
                .saturating_add(pending)
                .saturating_add(live),
        )
    }

    fn run_elapsed(&self, id: Uuid, now: Instant) -> Option<Duration> {
        let elapsed = self.runs.get(&id)?;
        let live = self
            .active
            .filter(|interval| interval.owner == id)
            .map(|interval| now.saturating_duration_since(interval.started))
            .unwrap_or_default();
        Some(elapsed.saturating_add(live))
    }

    pub(super) fn sidebar_minutes(&self, focus: &Focus, now: Instant) -> Option<u64> {
        let scene = focus.current.as_ref().filter(|_| focus.confirmed)?;
        if scene.sidebar_host().is_none() && !scene.sidebar_over_switcher() {
            return None;
        }
        if scene.base.role.is_some() {
            return None;
        }
        let id = Uuid::try_parse(&scene.base.task).ok()?;
        self.run_elapsed(id, now)
            .map(|elapsed| elapsed.as_secs() / 60)
    }

    pub(super) fn field(&self, db: &Connection, id: Uuid) -> Field {
        let label = self
            .total(db, id, Instant::now())
            .map(display)
            .unwrap_or_else(|_| "暂时无法读取".to_string());
        Field::new("playtime", "本机游玩").value(label).readonly()
    }
}

fn display(total: Duration) -> String {
    let minutes = total.as_secs() / 60;
    match (minutes / 60, minutes % 60) {
        (0, 0) if total.is_zero() => "暂无记录".into(),
        (0, 0) => "不到 1 分钟".into(),
        (0, m) => format!("{m} 分钟"),
        (h, 0) => format!("{h} 小时"),
        (h, m) => format!("{h} 小时 {m} 分钟"),
    }
}

#[cfg(test)]
mod tests;
