//! A patch picker is a temporary step of the installation's management task.
//! The Files grid owns no Game capabilities. The write outlives either host.
mod browse;
mod jobs;
mod members;
mod preview;
mod screens;
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::file_ticket;

use super::*;
use crate::{
    file_requests::Check,
    pages::{View, GAME},
    patch_jobs::{Checked, Event as JobEvent, Plan, Source},
    patch_picker::{Games, Location, Rows},
};
use anyhow::Context as _;
pub(crate) use screens::amount;
use std::sync::Arc;
use uuid::Uuid;
use wdeck_storage::{patch::Preview, Issue, RootIdentity, SessionPassword};

const DRAFT_LIMIT: usize = 4;

#[derive(Default)]
pub(super) struct Patches {
    next: u64,
    files: Option<browse::Grid>,
    drafts: HashMap<Uuid, Draft>,
}

impl Patches {
    pub(super) fn sources(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.drafts
            .values()
            .filter_map(|d| d.source.as_ref().map(|s| s.path().to_owned()))
    }
    fn request(&mut self) -> Result<PatchTicket> {
        self.next = self
            .next
            .checked_add(1)
            .context("patch request exhausted")?;
        Ok(PatchTicket {
            request: self.next,
            step: 1,
            revision: 1,
        })
    }

    pub(super) fn open_edits(&self) -> impl Iterator<Item = (PatchTicket, &str)> {
        self.drafts
            .values()
            .filter(|d| !matches!(d.screen, Screen::Success(_) | Screen::Finished))
            .map(|d| (d.ticket, d.name.as_str()))
    }

    pub(super) fn has_draft(&self, install: Uuid) -> bool {
        self.drafts.contains_key(&install)
    }

    pub(super) fn matches(&self, install: Uuid, request: u64) -> bool {
        self.drafts
            .get(&install)
            .is_some_and(|d| d.ticket.request == request)
    }
}

fn revise(ticket: &mut PatchTicket) {
    ticket.revision = ticket
        .revision
        .checked_add(1)
        .expect("patch revision exhausted");
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct FileRow {
    client: u64,
    browser: u64,
    serial: u64,
    row: usize,
}

enum Screen {
    Entering,
    Checking(Uuid),
    Source,
    Scanning(Uuid),
    Password,
    Members,
    ConfirmClear { exit: bool },
    Previewing(Uuid),
    Preview,
    Details(preview::Details),
    Target,
    VerifyingTarget(PatchTicket),
    Installing(Uuid),
    Review(Uuid),
    Success(String),
    Finished,
}

struct Draft {
    install: Uuid,
    name: String,
    ticket: PatchTicket,
    // No operation or permanent handoff before the receiving frame commits.
    task: Option<String>,
    caller: Option<FileRow>,
    from_management: bool,
    epoch: u64,
    screen: Screen,
    error: String,
    target: Option<Arc<Checked>>,
    check: Option<Check>,
    encrypted: bool,
    source: Option<Arc<Source>>,
    browse: browse::Browser,
    destination: browse::Browser,
    members: members::Members,
    subdirectory: Option<(PathBuf, RootIdentity)>,
    approved: Option<Arc<Preview>>,
}

impl Draft {
    fn step(&mut self, screen: Screen) {
        self.ticket.step = self
            .ticket
            .step
            .checked_add(1)
            .expect("patch step exhausted");
        self.screen = screen;
        self.error.clear();
        revise(&mut self.ticket);
    }

    fn read(&self) -> Option<Uuid> {
        match self.screen {
            Screen::Checking(id) | Screen::Scanning(id) | Screen::Previewing(id) => Some(id),
            _ => None,
        }
    }

    fn picker(&self) -> bool {
        matches!(
            self.screen,
            Screen::Source | Screen::Target | Screen::Members
        )
    }

    fn clear_source(&mut self) {
        self.approved = None;
        self.encrypted = false;
        self.source = None;
        self.members = Default::default();
        self.subdirectory = None;
    }

    fn back_to_source(&mut self) -> Next {
        if self.caller.is_some() {
            return Next::Leave;
        }
        self.clear_source();
        self.check = None;
        self.step(Screen::Source);
        Next::Show
    }
}

enum Next {
    Ignore,
    Show,
    Leave,
}

impl Core {
    pub(crate) fn open_game_patch(&mut self, install: Uuid) -> Result<()> {
        self.enter_patch(install, None)
    }

    fn enter_patch(&mut self, install: Uuid, from: Option<(FileRow, Check)>) -> Result<()> {
        let Some(game) = self.games.iter().find(|g| {
            g.install.id == install
                && !g.hidden
                && g.steam.is_some()
                && g.install.runner == Runner::Steam
        }) else {
            self.inform("请选择已安装的 Steam 游戏");
            return Ok(());
        };
        // Entering from the foreground installation needs no window handoff.
        // Keep the tab underneath and let Back return to its exact entry.
        let local = from.is_none()
            && !self.patches.has_draft(install)
            && self.management_install(GAME) == Some(install)
            && self.accepts_page_reply(GAME, self.focus.epoch)
            && self.pages.view(GAME)
                == Some(View::Game(install.to_string(), pages::GameTab::Install));
        let request = if let Some(old) = self.patches.drafts.get(&install) {
            if from.as_ref().is_some_and(|(row, check)| {
                Some(*row) != old.caller
                    || old
                        .check
                        .as_ref()
                        .is_none_or(|existing| existing.path() != check.path())
            }) {
                self.inform("此游戏已有补丁任务，请先从游戏菜单继续或退出");
                return Ok(());
            }
            old.ticket.request
        } else {
            if self.patches.drafts.len() >= DRAFT_LIMIT {
                self.inform("请先关闭一个补丁向导");
                return Ok(());
            }
            if self
                .management
                .by_install(GAME, install)
                .is_some_and(|task| !self.pages.accepts_patch(task))
            {
                self.inform("请先完成此游戏的其他管理操作");
                return Ok(());
            }
            let ticket = self.patches.request()?;
            self.patches.drafts.insert(
                install,
                Draft {
                    install,
                    name: game.install.name.clone(),
                    ticket,
                    task: None,
                    caller: from.as_ref().map(|(row, _)| *row),
                    from_management: local,
                    epoch: 0,
                    screen: Screen::Entering,
                    error: String::new(),
                    target: None,
                    check: from.map(|(_, check)| check),
                    encrypted: false,
                    source: None,
                    browse: Default::default(),
                    destination: Default::default(),
                    members: Default::default(),
                    subdirectory: None,
                    approved: None,
                },
            );
            ticket.request
        };
        let view = View::Patch(install, request);
        let result = if local {
            let task = self
                .pages
                .management_task(GAME)
                .context("missing game owner")?
                .to_owned();
            self.push(GAME, view)
                .and_then(|()| self.commit_patch_entry(&task))
        } else {
            self.open_game_view(install, view)
        };
        if result.is_err() {
            self.discard_patch_entry(request);
        }
        result
    }

    pub(crate) fn discard_patch_entry(&mut self, request: u64) {
        self.patches
            .drafts
            .retain(|_, d| d.ticket.request != request || d.task.is_some());
    }

    pub(crate) fn commit_patch_entry(&mut self, task: &str) -> Result<()> {
        let Some(install) = self.management.install(task) else {
            return Ok(());
        };
        let Some(d) = self.patches.drafts.get(&install) else {
            return Ok(());
        };
        if !self
            .pages
            .tool_top(GAME, task, &View::Patch(install, d.ticket.request))
        {
            return Ok(());
        }
        let resumed = d.task.is_some();
        let valid = d.caller.is_none_or(|row| {
            self.patches
                .files
                .as_ref()
                .is_some_and(|grid| grid.origin == row)
        });
        if d.caller.is_some() && valid {
            self.forget_file_patch();
            self.emit_page(Role::Files, Event::Patch(None));
        }
        if resumed {
            return Ok(());
        }
        self.with_patch(install, |core, d| {
            d.task = Some(task.to_owned());
            d.epoch = core.focus.epoch;
            if !valid {
                d.step(Screen::Finished);
                d.error = "文件管理器已关闭，请重新选择来源".into();
            } else if let Some(job) = core.patch_jobs.running(install) {
                d.step(Screen::Installing(job));
            } else if let Some(id) = core.patch_jobs.review(install) {
                d.step(Screen::Review(id));
            } else {
                d.start_check(core)?;
            }
            Ok(Next::Show)
        })
    }

    pub(crate) fn forget_patch(&mut self, task: &str) {
        self.patches.drafts.retain(|_, d| {
            if d.task.as_deref() != Some(task) {
                return true;
            }
            if let Some(id) = d.read() {
                self.patch_jobs.cancel(id);
            }
            false
        });
    }

    pub(crate) fn finish_patch_return(&mut self, task: &str) -> Result<bool> {
        let Some(d) = self
            .patches
            .drafts
            .values()
            .find(|d| d.task.as_deref() == Some(task))
        else {
            return Ok(false);
        };
        let view = View::Patch(d.install, d.ticket.request);
        let Some(close) = self.pages.finish_patch_step(task, &view) else {
            return Ok(false);
        };
        self.forget_patch(task);
        if close {
            self.close_management(task)?;
            self.cards();
        }
        Ok(true)
    }

    fn patch_active(&self, d: &Draft) -> bool {
        self.focus.page_receiver(self.focus.epoch, GAME) == Some(GAME)
            && self.pages.management_task(GAME) == d.task.as_deref()
            && self
                .focus
                .base()
                .is_some_and(|base| Some(&base.task) == d.task.as_ref())
            && self.pages.view(GAME) == Some(View::Patch(d.install, d.ticket.request))
    }

    pub(crate) fn patch_picker_ticket(&self, role: Role) -> Option<PatchTicket> {
        match role {
            crate::pages::SAVES => self
                .pages
                .archive
                .filter(|&owner| self.archive_visible(owner))
                .and_then(|owner| self.archives.picker_ticket(owner)),
            Role::Files => self.patches.files.as_ref().map(|g| g.ticket),
            GAME => {
                let d = self.patches.drafts.get(&self.management_install(GAME)?)?;
                (d.picker()
                    && self.pages.view(GAME) == Some(View::Patch(d.install, d.ticket.request)))
                .then_some(d.ticket)
            }
            _ => None,
        }
    }

    pub(crate) fn patch_focus_changed(&mut self) -> Result<()> {
        let mut refresh = false;
        let epoch = self.focus.epoch;
        let active = self
            .focus
            .page_receiver(epoch, GAME)
            .and_then(|_| self.pages.management_task(GAME));
        for d in self.patches.drafts.values_mut() {
            if d.task.is_none() {
                continue;
            }
            if d.task.as_deref() == active {
                if d.epoch != epoch {
                    d.epoch = epoch;
                    revise(&mut d.ticket);
                    refresh = true;
                }
            } else if d.encrypted {
                if let Some(job) = d.read() {
                    self.patch_jobs.cancel(job);
                }
                d.clear_source();
                d.step(Screen::Password);
            }
        }
        if refresh {
            self.render_page(GAME)?;
        }
        if self.focus.page_receiver(epoch, Role::Files) == Some(Role::Files) {
            if self
                .patches
                .files
                .as_ref()
                .is_some_and(|g| !self.patch_tab_live(g.origin.browser, g.origin.serial))
            {
                self.forget_file_patch();
                self.show_patch_games();
            }
            if let Some(grid) = self
                .patches
                .files
                .as_mut()
                .filter(|grid| grid.epoch != epoch)
            {
                grid.epoch = epoch;
                revise(&mut grid.ticket);
                self.show_patch_games();
            }
        }
        Ok(())
    }

    /// All mutations finish before navigation or emitting a page. A failed
    /// request cannot leave the draft borrowed by the caller or lose its step.
    fn with_patch(
        &mut self,
        install: Uuid,
        f: impl FnOnce(&mut Self, &mut Draft) -> Result<Next>,
    ) -> Result<()> {
        let Some(mut d) = self.patches.drafts.remove(&install) else {
            return Ok(());
        };
        let next = f(self, &mut d).unwrap_or_else(|error| {
            d.error = jobs::message(&error);
            Next::Show
        });
        if !matches!(next, Next::Ignore) {
            revise(&mut d.ticket);
        }
        let active = self.patch_active(&d);
        self.patches.drafts.insert(install, d);
        if !active {
            return Ok(());
        }
        match next {
            Next::Ignore => Ok(()),
            Next::Show => self.render_page(GAME),
            Next::Leave => {
                let draft = &self.patches.drafts[&install];
                let from = draft.task.clone().context("missing patch owner")?;
                if draft.from_management {
                    self.finish_patch_return(&from)?;
                    return self.render_page(GAME);
                }
                let target = if draft
                    .caller
                    .is_some_and(|row| self.ui.epoch(Role::Files) == Some(row.client))
                    && self.switchable_task(Role::Files.task())
                {
                    Role::Files.task()
                } else {
                    Role::Home.task()
                };
                let tab = draft.caller.map(|row| (row.client, row.browser));
                self.return_patch_to(&from, target, tab)
            }
        }
    }
}
