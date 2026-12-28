//! Storage pages and their I/O lifetimes belong to the session actor.
mod actions;
mod index;
mod pages;
mod transaction;

use super::*;
use crate::{db::Record, pages::View};
use actions::Completion;
use index::{Report, Resource};
use std::sync::Arc;
use transaction::Uninstall;
use uuid::Uuid;
use wdeck_archive_ui::Policy;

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
            Self::Saves => "存档备份",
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
    Remove(Box<Record>, Policy),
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
                Some(Intent::Remove(r, _)) => r.install.id == id,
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
                Part::Saves if r.steam.is_none() => paths.saves.join(r.id()).join("snapshots"),
                Part::Prefix if i.runner == Runner::Proton => paths.prefixes.join(r.id()),
                Part::Body if r.available => {
                    // A single-file reference does not grant inventory of its parent.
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
        if matches!(self.pages.view(Role::Home), Some(View::Disk(_))) {
            self.render_page(Role::Home)?;
        }
        Ok(())
    }

    pub(super) fn invalidate_usage(&mut self, id: Uuid) -> Result<()> {
        for part in PARTS {
            index::invalidate(&self.db, &part.resource(id))?;
        }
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

    pub(super) fn clear_scope(&self, g: &Record) -> Result<Option<wdeck_archive_ui::Clearance>> {
        let origin = g
            .install
            .origin
            .as_ref()
            .context("旧版条目缺少目录标识，请确认文件并重新添加")?;
        if !g.install.managed_location()
            && !db::directory_registration(&self.db, g.install.id, origin)?
        {
            return Ok(None);
        }
        let mut protected = self.workflow.repair_protected_paths(&g.install);
        protected.sort_unstable();
        protected.dedup();
        Ok(Some(wdeck_archive_ui::Clearance {
            protected,
            entry: g.install.root.join(g.install.relative_entry()?),
        }))
    }

    pub(super) fn exchange_focus_to(&mut self, role: Option<Role>) -> Result<()> {
        let picker = self
            .pending_files
            .as_ref()
            .and_then(|(pick, _)| pick.filter(|pick| pick.is_local()));
        if self.steam_list_focus(role, picker) {
            self.render_page(Role::Home)?;
        }
        if picker.is_some_and(|pick| {
            self.archives.picker_owner(pick).is_none()
                && !self.transfers.match_picker(pick)
                && !self.steam_list_picker_matches(pick)
        }) {
            self.pending_files = None;
        }
        Ok(())
    }

    pub(super) fn archive_visible(&self, owner: wdeck_archive_ui::ViewRef) -> bool {
        self.pages.archive == Some(owner)
            && self.pages.view(Role::Home)
                == Some(crate::pages::View::Saves(owner.install.to_string()))
    }

    pub(super) fn archive_selection(
        &mut self,
        purpose: Pick,
        selection: Option<PickedPath>,
    ) -> Result<()> {
        let Some(owner) = self.archives.picker_owner(purpose) else {
            return Ok(());
        };
        let ready = selection.is_none()
            || (self.exchange_ready(&owner.install.to_string())? && self.admit_task());
        let outputs = self
            .archives
            .exchange_picked(purpose, selection.filter(|_| ready));
        self.save_result(outputs)?;
        if self.archive_visible(owner) {
            self.go("home")?;
        }
        if !ready {
            self.inform("游戏或文件操作状态已变化，请重新选择");
        }
        Ok(())
    }

    pub(super) fn cancel_storage_pickers(&mut self) -> Result<()> {
        if self
            .pending_files
            .as_ref()
            .and_then(|(pick, _)| *pick)
            .is_some_and(|pick| {
                pick.is_repair()
                    || self.transfers.match_picker(pick)
                    || self.archives.picker_owner(pick).is_some()
            })
        {
            self.pending_files = None;
        }
        self.repair.cancel_pickers();
        self.transfers.cancel_pickers();
        let outcomes = self.archives.cancel_pickers();
        self.save_result(outcomes)
    }

    fn exchange_protected(&self, g: &Record) -> Vec<PathBuf> {
        let mut paths = self.workflow.repair_protected_paths(&g.install);
        paths.push(g.install.root.clone());
        paths.push(self.workflow.root().to_path_buf());
        paths.sort_unstable();
        paths.dedup();
        paths
    }

    pub(super) fn archive_binding_matches(&self, id: &str) -> Result<bool> {
        if let Ok(game) = self.game(id) {
            self.archives.binding_matches(
                &self.db,
                game.install.id,
                Some(&game.roots(&self.paths)),
                game.install.origin.as_ref(),
                game.install.position_version,
            )
        } else {
            self.archives
                .binding_matches(&self.db, Uuid::parse_str(id)?, None, None, 0)
        }
    }

    pub(super) fn exchange_ready(&self, id: &str) -> Result<bool> {
        if !self.archive_available(id)?
            || !self.archive_binding_matches(id)?
            || self.tasks.present(id)
            || self.pending_launch.contains_key(id)
            || self.dispatched.contains(id)
            || self.pending_backups.contains(id)
            || self.updater.prevent_sleep()
            || self.workflow.busy()
        {
            return Ok(false);
        }
        let Ok(game) = self.game(id) else {
            return Ok(false);
        };
        let scope = self.clear_scope(&game)?;
        Ok(self.archives.exchange_scope_matches(
            game.install.id,
            scope.as_ref(),
            &self.exchange_protected(&game),
        ))
    }

    pub(super) fn archive_page(&mut self, id: &str) -> Result<Page> {
        if let Ok(g) = self.game(id) {
            let clearance = self.clear_scope(&g)?;
            let page = self.archives.view_with_clearance(
                &self.db,
                g.install.id,
                g.roots(&self.paths),
                g.install.origin.clone(),
                clearance,
                g.install.position_version,
            )?;
            let protected = self.exchange_protected(&g);
            Ok(self
                .archives
                .exchange_context(g.install.name, protected)
                .unwrap_or(page))
        } else {
            self.archives.detached_view(&self.db, Uuid::parse_str(id)?)
        }
    }
}
