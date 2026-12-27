//! A single interval can own foreground time. No game history or input log.
use crate::{
    clients::Clients,
    db::Record,
    focus::{Focus, Target},
    scene, Core, Tasks,
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use uuid::Uuid;
use wdeck_protocol::Field;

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
    verified: Option<(u64, u32, Option<Uuid>)>,
}

fn covered_by_system(
    idle: &crate::idle::State,
    keyboard: &crate::osk::Keyboard,
    now: Instant,
) -> bool {
    keyboard.holds_surface() || idle.input_blocked() || idle.sleep_in_progress(now)
}

fn candidate(focus: &Focus, covered: bool) -> Option<&Target> {
    if covered {
        return None;
    }
    focus.game_target(focus.epoch)
}

impl Core {
    pub(super) fn track_playtime(&mut self) {
        if !self.managed {
            return;
        }
        let now = Instant::now();
        let covered = !self.monitor.seat.active()
            || self.done
            || self.control.transition.is_some()
            || covered_by_system(&self.control.idle, &self.control.keyboard, now);
        let owner = candidate(&self.focus, covered).filter(|target| {
            let task = target.task.as_str();
            self.played.contains(task)
                && !self.monitor.game_launches.contains_key(task)
                && !self.activity.closing(task)
                && self.pause.awake(task)
        });
        let clock = &mut self.monitor.playtime;
        let id = owner.and_then(|target| {
            clock.verify(&self.ui, &self.tasks, &self.games, self.focus.epoch, target)
        });
        clock.observe(&self.db, id, now);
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
    ) -> Option<Uuid> {
        if let Some((generation, window, id)) = self.verified {
            if epoch == generation && target.window == window {
                return id;
            }
        }
        let id = Uuid::try_parse(&target.task).ok().filter(|id| {
            tasks
                .windows
                .iter()
                .find(|w| w.window == target.window)
                .is_some_and(|w| {
                    let local_game = w.kind == wdeck_platform::WindowKind::ImplicitNormal
                        && games
                            .iter()
                            .any(|r| r.install.id == *id && r.steam.is_none());
                    w.previewable_with_implicit(local_game)
                })
                && scene::owns_target(ui, tasks, target, &tasks.windows)
        });
        self.verified = Some((epoch, target.window, id));
        id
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
        let Ok(id) = Uuid::try_parse(task) else {
            return;
        };
        if self.active.is_some_and(|interval| interval.owner == id) {
            self.observe(db, None, now);
        }
        self.runs.remove(&id);
        if self.pending.contains_key(&id) && !self.failed {
            self.flush(db, now);
        }
    }

    pub(super) fn finish(&mut self, db: &Connection, now: Instant) {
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
        // The session owns this connection. A metric must never wait for
        // another SQLite writer. Restore the ordinary timeout even on BUSY.
        let wait: u32 = db.pragma_query_value(None, "busy_timeout", |row| row.get(0))?;
        db.busy_timeout(Duration::ZERO)?;
        let acquired = Transaction::new_unchecked(db, TransactionBehavior::Immediate);
        db.busy_timeout(Duration::from_millis(u64::from(wait)))?;
        let tx = acquired?;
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
