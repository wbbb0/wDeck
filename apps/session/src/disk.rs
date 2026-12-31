//! Storage pages and their I/O lifetimes belong to the session actor.
mod actions;
mod index;
mod pages;
mod transaction;

use super::*;
use crate::{
    db::Record,
    pages::{View, STORAGE},
};
use actions::Completion;
use index::{Report, Resource};
use std::sync::Arc;
use transaction::Uninstall;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Part {
    Body,
    Prefix,
    Saves,
}

impl Part {
    fn key(self) -> &'static str {
        match self {
            Self::Body => "games",
            Self::Prefix => "prefix",
            Self::Saves => "saves",
        }
    }
    fn title(self) -> &'static str {
        match self {
            Self::Body => "游戏本体",
            Self::Prefix => "Proton 前缀",
            Self::Saves => "玩家存档",
        }
    }
    fn resource(self, id: Uuid) -> String {
        format!("{}:{id}", self.key())
    }
}

const PARTS: [Part; 3] = [Part::Body, Part::Prefix, Part::Saves];

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Screen {
    Overview,
    Category(Part, usize),
    Other,
    Game(Uuid),
    Body(Uuid),
    Prefix(Uuid),
    Detached(usize),
    Unmeasured(usize),
    Candidates(Uuid, usize),
    Confirm(Box<Intent>),
    Info(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Intent {
    Remove(Box<Record>),
    Attach(Box<Record>, Box<Record>),
    Retry,
}

pub(super) struct State {
    pub scan: Receiver<Report>,
    pub work: Receiver<Completion>,
    scanner: index::Scanner,
    cancel: Option<Arc<AtomicBool>>,
    report: Report,
    volume: String,
    full: bool,
    pub(super) active: bool,
    retained: Vec<Record>,
    running: Option<Box<Intent>>,
    pending: Vec<(Uninstall, bool)>,
    retry: Vec<(Uninstall, bool)>,
    message: String,
}

impl Default for State {
    fn default() -> Self {
        Self {
            scan: crossbeam_channel::never(),
            work: crossbeam_channel::never(),
            scanner: index::Scanner::default(),
            cancel: None,
            report: Report::default(),
            volume: String::new(),
            full: false,
            active: false,
            retained: Vec::new(),
            running: None,
            pending: Vec::new(),
            retry: Vec::new(),
            message: String::new(),
        }
    }
}

impl State {
    fn stop_scan(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        self.scan = crossbeam_channel::never();
    }
    pub(super) fn leave(&mut self) {
        self.stop_scan();
        self.active = false;
        self.report = Report::default();
        self.retained.clear();
        self.full = false;
        self.volume.clear();
    }
    pub(super) fn busy(&self) -> bool {
        self.running.is_some()
    }
    pub(super) fn blocks(&self, id: Uuid) -> bool {
        self.pending
            .iter()
            .any(|(op, _)| op.record.install.id == id)
            || match self.running.as_deref() {
                Some(Intent::Remove(r)) => r.install.id == id,
                Some(Intent::Attach(old, new)) => old.install.id == id || new.install.id == id,
                _ => false,
            }
    }
    fn selected(&self) -> Option<&index::Volume> {
        self.report.volumes.iter().find(|v| v.key == self.volume)
    }
    fn size(&self, key: &str) -> Option<u64> {
        self.report
            .sizes
            .get(key)
            .filter(|(volume, _)| volume == &self.volume)
            .map(|(_, n)| *n)
    }
}

impl Drop for State {
    fn drop(&mut self) {
        self.stop_scan();
    }
}

fn resources(
    db: &rusqlite::Connection,
    paths: &Paths,
    games: &[Record],
    retained: &[Record],
) -> Result<Vec<Resource>> {
    let mut roots = vec![];
    for part in [Part::Saves, Part::Prefix, Part::Body] {
        for r in games
            .iter()
            .chain(retained.iter().filter(|_| part != Part::Body))
        {
            let i = &r.install;
            if roots.len() > index::MAX_RESOURCES {
                return Ok(roots);
            }
            let path = match part {
                Part::Saves if r.steam.is_none() => r
                    .roots(paths)
                    .emulator
                    .unwrap_or_else(|| paths.saves.join(r.id()).join("player")),
                Part::Prefix if i.runner == Runner::Proton => paths.prefixes.join(r.id()),
                Part::Body if r.available => {
                    // Without a directory proof, account for the entry only.
                    let directory = r.steam.is_some()
                        || i.managed_location()
                        || i.origin
                            .as_ref()
                            .map(|origin| db::directory_registration(db, i.id, origin))
                            .transpose()?
                            .unwrap_or(false);
                    if directory && i.root.file_name().is_some() && !paths.home.starts_with(&i.root)
                    {
                        i.root.clone()
                    } else if let Ok(relative) = i.relative_entry() {
                        i.root.join(relative)
                    } else {
                        continue;
                    }
                }
                _ => continue,
            };
            roots.push(Resource {
                key: part.resource(i.id),
                path,
            });
        }
    }
    roots.extend([
        Resource {
            key: "downloads".into(),
            path: paths.home.join("Downloads"),
        },
        Resource {
            key: "art".into(),
            path: paths.art.clone(),
        },
    ]);
    Ok(roots)
}

impl Core {
    pub(super) fn scan_disk(&mut self, force: bool) -> Result<()> {
        self.disk.stop_scan();
        self.disk.retained = db::detached(&self.db)?;
        let roots = resources(&self.db, &self.paths, &self.games, &self.disk.retained)?;
        // Replacing the receiver revokes all earlier workers, including an
        // already queued final result. No polling while the page is closed.
        let (tx, rx) = bounded(2);
        self.disk.cancel =
            Some(
                self.disk
                    .scanner
                    .start(&self.db, &self.paths.home, roots, force, tx)?,
            );
        self.disk.scan = rx;
        self.disk.active = true;
        self.disk.report.finished = false;
        Ok(())
    }

    pub(super) fn disk_report(&mut self, report: Option<Report>) -> Result<()> {
        let report = report.unwrap_or_else(Report::failed);
        if report.finished {
            self.disk.stop_scan();
            if index::accept(&self.db, &report).is_err() {
                self.inform("无法缓存本次统计");
            }
        }
        self.disk.report = report;
        if self.disk.selected().is_none() {
            self.disk.volume = self
                .disk
                .report
                .volumes
                .first()
                .map(|v| v.key.clone())
                .unwrap_or_default();
        }
        self.refresh_disk()
    }

    fn refresh_disk(&mut self) -> Result<()> {
        if matches!(self.pages.view(STORAGE), Some(View::Disk(_))) {
            self.render_page(STORAGE)?;
        }
        Ok(())
    }

    fn clear_usage(db: &rusqlite::Connection, id: Uuid) -> Result<()> {
        for part in PARTS {
            index::invalidate(db, &part.resource(id))?;
        }
        Ok(())
    }

    // Save settlement cannot wait behind a database writer. Cache entries
    // also expire independently when storage is temporarily unavailable.
    pub(super) fn try_invalidate_save_usage(&mut self, id: Uuid) -> Result<bool> {
        let clear = (|| -> Result<()> {
            let tx = db::try_write(&self.db)?;
            Self::clear_usage(&tx, id)?;
            tx.commit()?;
            Ok(())
        })();
        if clear.as_ref().is_err_and(db::storage_unavailable) {
            return Ok(false);
        }
        clear?;
        if self.disk.active {
            self.scan_disk(true)?;
        }
        Ok(true)
    }

    pub(super) fn invalidate_usage(&mut self, id: Uuid) -> Result<()> {
        Self::clear_usage(&self.db, id)?;
        if self.disk.active {
            self.scan_disk(true)?;
        }
        Ok(())
    }

    pub(super) fn archive_available(&self, id: &str) -> Result<bool> {
        let uuid = Uuid::parse_str(id)?;
        if self.disk.blocks(uuid) || self.transfers.blocks(uuid) || self.repairing(uuid) {
            return Ok(false);
        }
        if let Ok(game) = self.game(id) {
            return Ok(game.steam.is_none() && !self.workflow.reserves_install(&game.install));
        }
        Ok(db::detached_get(&self.db, id)?.is_some())
    }

    pub(super) fn archive_visible(&self, owner: wdeck_archive_ui::ViewRef) -> bool {
        self.management_install(crate::pages::SAVES) == Some(owner.install)
            && self.pages.archive == Some(owner)
            && self.archives.view_ref(owner.install) == Some(owner)
            && self.pages.view(crate::pages::SAVES) == Some(View::Saves(owner.install.to_string()))
    }

    pub(super) fn archive_binding_matches(&self, id: &str) -> Result<bool> {
        Ok(if let Ok(game) = self.game(id) {
            self.archives.binding_matches(
                game.install.id,
                Some(&game.roots(&self.paths)),
                game.install.origin.as_ref(),
                game.install.position_version,
            )
        } else {
            self.archives
                .binding_matches(Uuid::parse_str(id)?, None, None, 0)
        })
    }

    pub(super) fn archive_write_ready(&self, id: &str) -> bool {
        !Uuid::parse_str(id).is_ok_and(|game| self.sync.locks_player(game))
            && !self.tasks.present(id)
            && !self.pending_launch.contains_key(id)
            && !self.dispatched.contains(id)
            && !self.pending_player.contains_key(id)
            && !self.updater.prevent_sleep()
            && !self.workflow.busy()
    }

    pub(super) fn archive_page(&mut self, id: &str) -> Result<Page> {
        let ready = self.archive_write_ready(id);
        let attached = self.game(id).ok().map(|game| {
            (
                game.roots(&self.paths),
                game.install.origin.clone(),
                game.install.position_version,
            )
        });
        let install = Uuid::parse_str(id)?;
        self.archives.view(install, attached, ready);
        let candidate = self
            .shared_candidates()?
            .into_iter()
            .find(|item| item.install == install)
            .map(|item| wdeck_archive_ui::SharedCandidate {
                id: item.id,
                title: item.title,
                changes: item
                    .changes
                    .into_iter()
                    .map(|change| wdeck_archive_ui::SharedChange {
                        before: change.before(),
                        after: change.after(),
                        name: change.name,
                    })
                    .collect(),
            });
        self.archives
            .shared_candidate(install, candidate, self.share.saves.busy_for(install));
        self.archives.page(install).context("missing save page")
    }
}
