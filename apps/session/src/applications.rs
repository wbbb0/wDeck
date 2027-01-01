//! Session owns desktop preferences and the confirmed foreground history.
//! Home can reorder the frequent subset without requesting another scan.
use super::*;
use rusqlite::Connection;
use std::collections::BTreeSet;
use wdeck_browse::DesktopApp;

#[cfg(test)]
#[path = "application_tests.rs"]
mod tests;

const FREQUENT: &str = "frequent_apps";
const DEFAULTS: [&str; 3] = [
    STEAM_APP_ID,
    "org.mozilla.firefox.desktop",
    wdeck_protocol::SYSTEM_MONITOR_ID,
];
// Cover a full scan (12,000 desktop files), with room for removed apps.
const HISTORY: usize = 16_384;
const WRITE_BATCH: usize = 128;

pub(super) fn install_schema(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS application_visits (
             id TEXT PRIMARY KEY NOT NULL, at INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS application_recency ON application_visits(at, id);",
    )
}

pub(super) struct Preferences {
    frequent: HashSet<String>,
    visits: HashMap<String, i64>,
    newest: i64,
    pending: BTreeSet<String>,
    evicted_through: Option<(i64, String)>,
    deferred: bool,
}

impl Preferences {
    pub(super) fn load(db: &Connection) -> Result<Self> {
        // Keep legacy pins intact for rollback. Some(empty) is an explicit opt-out.
        let frequent = match db::preference(db, FREQUENT)? {
            Some(saved) => saved,
            None => {
                let mut ids: HashSet<String> = db::preference(db, "pins")?.unwrap_or_default();
                ids.extend(DEFAULTS.map(String::from));
                ids
            }
        };
        let mut query =
            db.prepare("SELECT id, at FROM application_visits ORDER BY at DESC, id DESC LIMIT ?1")?;
        let visits: HashMap<String, i64> = query
            .query_map([HISTORY as i64], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let newest = visits.values().copied().max().unwrap_or_default();
        Ok(Self {
            frequent,
            visits,
            newest,
            pending: BTreeSet::new(),
            evicted_through: None,
            deferred: false,
        })
    }

    fn set(&mut self, db: &Connection, id: &str, show: bool) -> Result<bool> {
        if self.frequent.contains(id) == show {
            return Ok(true);
        }
        let mut next = self.frequent.clone();
        if show {
            next.insert(id.to_owned());
        } else {
            next.remove(id);
        }
        let saved = db::save_preference(db, FREQUENT, &next)?;
        if saved {
            self.frequent = next;
        }
        Ok(saved)
    }

    pub(super) fn project(
        &self,
        apps: &[DesktopApp],
        steam_icon: Option<&str>,
        tasks: &Tasks,
    ) -> Vec<Application> {
        let entry = |id: &str, title: &str, icon: &str, summary: &str, task: &str| Application {
            id: id.into(),
            title: title.into(),
            icon: icon.into(),
            summary: summary.into(),
            frequent: self.frequent.contains(id),
            last_access: self.visits.get(id).copied().unwrap_or_default(),
            running: tasks.present(task),
        };
        let mut rows: Vec<_> = apps
            .iter()
            .map(|a| entry(&a.id, &a.title, &a.icon, &a.comment, &task_id(&a.id)))
            .collect();
        if let Some(icon) = steam_icon {
            let pos = steam_position(apps);
            rows.insert(pos, entry(STEAM_APP_ID, "Steam", icon, "", "steam"));
        }
        rows.sort_by_key(|app| !app.frequent);
        rows
    }

    fn visit(&mut self, db: &Connection, id: &str) -> i64 {
        if self.visits.len() == HISTORY && !self.visits.contains_key(id) {
            if let Some((oldest, &at)) = self.visits.iter().min_by_key(|(id, at)| (*at, *id)) {
                let oldest = oldest.clone();
                self.evicted_through = Some((at, oldest.clone()));
                self.visits.remove(&oldest);
                self.pending.remove(&oldest);
            }
        }
        self.newest = db::access_time(db::now(), self.newest);
        self.visits.insert(id.to_owned(), self.newest);
        self.pending.insert(id.to_owned());
        self.flush(db);
        self.newest
    }

    fn persist(&self, db: &Connection) -> rusqlite::Result<()> {
        let tx = db::try_write(db)?;
        {
            let mut write = tx.prepare_cached(
                "INSERT INTO application_visits(id,at) VALUES(?1,?2)
                 ON CONFLICT(id) DO UPDATE SET at=excluded.at",
            )?;
            for id in self.pending.iter().take(WRITE_BATCH) {
                write.execute((id, self.visits[id]))?;
            }
        }
        if let Some((at, id)) = &self.evicted_through {
            tx.execute(
                "DELETE FROM application_visits WHERE (at,id) <= (?1,?2)",
                (at, id),
            )?;
        }
        tx.commit()
    }

    pub(super) fn finish(&mut self, db: &Connection) {
        while !self.pending.is_empty() {
            self.flush(db);
            if self.deferred {
                break;
            }
        }
    }

    pub(super) fn flush(&mut self, db: &Connection) {
        if self.pending.is_empty() {
            return;
        }
        if self.persist(db).is_ok() {
            for _ in 0..self.pending.len().min(WRITE_BATCH) {
                self.pending.pop_first();
            }
            self.evicted_through = None;
            self.deferred = false;
        } else if !self.deferred {
            self.deferred = true;
            eprintln!("wDeck application visit write deferred");
        }
    }
}

/// The scanner already orders by lowercase title, then desktop ID.
pub(super) fn steam_position(apps: &[DesktopApp]) -> usize {
    apps.partition_point(|app| {
        (app.title.to_lowercase().as_str(), app.id.as_str()) < ("steam", STEAM_APP_ID)
    })
}

pub(super) fn application_id(task: &str) -> Option<&str> {
    if task == "steam" {
        Some(STEAM_APP_ID)
    } else {
        task.strip_prefix("app:")
            .filter(|id| !id.is_empty() && *id != STEAM_APP_ID)
    }
}

pub(super) fn task_id(id: &str) -> String {
    if id == STEAM_APP_ID {
        "steam".into()
    } else {
        format!("app:{id}")
    }
}

impl Core {
    pub(super) fn has_application(&self, id: &str) -> bool {
        if id == STEAM_APP_ID {
            self.steam_icon.is_some()
        } else {
            self.apps.iter().any(|app| app.id == id)
        }
    }

    pub(super) fn show_in_frequent(&mut self, id: &str, show: bool) -> Result<()> {
        ensure!(self.has_application(id), "找不到应用");
        if !self.app_preferences.set(&self.db, id, show)? {
            self.inform("未能保存常用应用");
        }
        self.emit_applications();
        Ok(())
    }

    pub(super) fn visit_application(&mut self, id: &str) {
        if self.has_application(id) {
            let at = self.app_preferences.visit(&self.db, id);
            self.ui
                .emit(Role::Home, Event::ApplicationVisited { id: id.into(), at });
        }
    }
}
