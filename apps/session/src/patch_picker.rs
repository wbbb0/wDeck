//! Read-only projections for application-local patch pickers. A protocol index
//! only names an item in a page sent by Session. It never names a system path.
mod directories;
mod games;

use super::*;
use crate::{
    file_requests::{Check, PickPage},
    patch_jobs::Checked,
};
use directories::{Browser, Directory};
use games::Candidates;
use std::{path::Path, sync::Arc};
use uuid::Uuid;
use wdeck_storage::{patch_archive, RootIdentity};

const LIMIT: usize = 4;
const DEADLINE: Duration = Duration::from_secs(15);

#[derive(Clone)]
pub(super) struct Games {
    pub start: usize,
    pub total: usize,
    pub games: Vec<(Uuid, PatchGame)>,
}

#[derive(Clone, Default)]
pub(super) struct Location {
    pub path: PathBuf,
    pub check: Option<Check>,
}

#[derive(Clone)]
pub(super) struct Entry {
    pub row: PatchRow,
    pub location: Location,
}

#[derive(Clone)]
pub(super) struct Rows {
    pub path: PathBuf,
    pub start: usize,
    pub total: usize,
    pub entries: Vec<Entry>,
    pub current: Option<Check>,
}

fn usable(check: &Check) -> bool {
    !check.remote && (check.directory() || patch_archive::available(&check.path()))
}

pub(super) fn offer(page: &mut Listing, proof: &PickPage) {
    page.patch_rows = (0..page.entries.len())
        .filter(|&row| {
            proof
                .choice(FileChoice::Row(row))
                .is_some_and(|item| usable(&item))
        })
        .collect();
}

type Destination = Option<(PathBuf, RootIdentity)>;
enum Read {
    Games(Arc<Candidates>, PatchQuery, usize),
    Rows(Directory),
    Target(Arc<Checked>, Check),
}

enum Reply {
    Games(Result<Games>),
    Rows(Result<Rows>),
    Target(Result<Destination>),
}

struct Query {
    ticket: PatchTicket,
    expires: Instant,
    live: Arc<AtomicBool>,
    read: Read,
}

pub(super) struct Report(PatchTicket, Arc<AtomicBool>, Reply);

struct Pending {
    ticket: PatchTicket,
    expires: Instant,
    live: Arc<AtomicBool>,
    timeout: fn(anyhow::Error) -> Reply,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.live.store(false, Ordering::Release);
    }
}

pub(super) struct Service {
    tx: Sender<Query>,
    pub(super) reports: Receiver<Report>,
    pending: Vec<Pending>,
    games: Option<(u64, Arc<Candidates>)>,
}

impl Service {
    #[cfg(test)]
    pub(super) fn reading(&self) -> bool {
        !self.pending.is_empty()
    }

    pub(super) fn start() -> Result<Self> {
        let (tx, rx) = bounded::<Query>(LIMIT);
        let (send, reports) = bounded(LIMIT);
        thread::Builder::new()
            .name("patch-picker".into())
            .spawn(move || {
                let mut browser = Browser::default();
                loop {
                    let job = match rx.recv_timeout(DEADLINE) {
                        Ok(job) => job,
                        Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                        Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                            browser = Browser::default();
                            continue;
                        }
                    };
                    let live = || job.live.load(Ordering::Acquire) && Instant::now() < job.expires;
                    if !live() {
                        continue;
                    }
                    let result = match job.read {
                        Read::Games(games, query, cursor) => {
                            Reply::Games(games.page(&query, cursor, &live))
                        }
                        Read::Rows(request) => {
                            Reply::Rows(browser.page(job.ticket, request, &live))
                        }
                        Read::Target(target, check) => {
                            Reply::Target(directories::choose(&target, check))
                        }
                    };
                    if live() && send.send(Report(job.ticket, job.live, result)).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            tx,
            reports,
            pending: Vec::new(),
            games: None,
        })
    }

    pub(super) fn invalidate_games(&mut self) {
        self.games = None;
    }

    fn submit(&mut self, ticket: PatchTicket, read: Read) -> Result<()> {
        // Coalesce queries per wizard, but keep different application instances independent.
        let pending = Pending {
            ticket,
            expires: Instant::now() + DEADLINE,
            live: Arc::new(AtomicBool::new(true)),
            timeout: match &read {
                Read::Games(..) => |e| Reply::Games(Err(e)),
                Read::Rows(_) => |e| Reply::Rows(Err(e)),
                Read::Target(..) => |e| Reply::Target(Err(e)),
            },
        };
        let replaces = |p: &Pending| p.ticket.request == ticket.request;
        ensure!(
            self.pending.len() < LIMIT || self.pending.iter().any(replaces),
            "请稍后再试"
        );
        self.tx
            .try_send(Query {
                ticket,
                live: pending.live.clone(),
                expires: pending.expires,
                read,
            })
            .map_err(|_| anyhow::anyhow!("补丁选择器正忙，请稍后重试"))?;
        self.pending.retain(|p| !replaces(p));
        self.pending.push(pending);
        Ok(())
    }
}

impl Core {
    pub(super) fn patch_reserves(&self, record: &db::Record) -> bool {
        self.patch_jobs.conflicts(
            record.steam.as_deref().unwrap_or_default(),
            &record.install.root,
        )
    }

    pub(super) fn patch_tab_live(&self, browser: u64, serial: u64) -> bool {
        self.ui.epoch(Role::Files).is_some_and(|epoch| {
            self.local_sources
                .patch_page(epoch, browser, serial)
                .is_some()
        })
    }

    pub(super) fn patch_command(
        &mut self,
        role: Role,
        epoch: u64,
        command: PatchCommand,
    ) -> Result<()> {
        let active = self.patch_picker_ticket(role);
        match command {
            PatchCommand::FromFiles {
                browser,
                serial,
                row,
            } if role == Role::Files && active.is_none() => {
                let Some(source) = self
                    .local_sources
                    .patch_page(epoch, browser, serial)
                    .filter(|_| self.files_tasks.can_pick_patch(epoch, browser, serial))
                    .and_then(|p| p.choice(FileChoice::Row(row)))
                    .filter(usable)
                else {
                    self.inform("文件列表已变化或有操作未结束，请重新选择");
                    return Ok(());
                };
                self.begin_file_patch(browser, serial, row, source)
            }
            PatchCommand::Act { ticket, action } if Some(ticket) == active => {
                if let PatchAction::Query(query) = &action {
                    if query.text.chars().count() > 120 || query.text.chars().any(char::is_control)
                    {
                        return Ok(());
                    }
                }
                if role == crate::pages::SAVES {
                    let Some(owner) = self.pages.archive.filter(|&o| self.archive_visible(o))
                    else {
                        return Ok(());
                    };
                    let id = owner.install.to_string();
                    if !matches!(action, PatchAction::Back | PatchAction::Cancel)
                        && (!self.archive_available(&id)?
                            || !self.archive_binding_matches(&id)?
                            || !self.archive_write_ready(&id)
                            || !self.admit_task())
                    {
                        self.inform("游戏或文件操作状态已变化，请重新核对");
                        let out = self.archives.back(owner);
                        return self.save_result(out);
                    }
                    let out = self.archives.pick(owner, ticket, action);
                    return self.save_result(out);
                }
                self.patch_action(ticket, action)
            }
            _ => Ok(()),
        }
    }

    pub(super) fn query_patch_games(
        &mut self,
        ticket: PatchTicket,
        query: PatchQuery,
        cursor: usize,
    ) -> Result<()> {
        let candidates = match &self.patch_picker.games {
            Some((request, items)) if *request == ticket.request => items.clone(),
            _ => {
                let items = Arc::new(Candidates::capture(self));
                self.patch_picker.games = Some((ticket.request, items.clone()));
                items
            }
        };
        self.patch_picker
            .submit(ticket, Read::Games(candidates, query, cursor))
    }

    pub(super) fn query_patch_rows(
        &mut self,
        ticket: PatchTicket,
        location: Location,
        target: Option<Arc<Checked>>,
        hidden: bool,
        cursor: usize,
    ) -> Result<()> {
        self.patch_picker.submit(
            ticket,
            Read::Rows(Directory {
                location,
                target,
                hidden,
                cursor,
                home: self.paths.home.clone(),
                root: self.workflow.root().to_path_buf(),
                libraries: self.workers.steam_locations(),
            }),
        )
    }

    pub(super) fn choose_patch_target(
        &mut self,
        ticket: PatchTicket,
        target: Arc<Checked>,
        check: Check,
    ) -> Result<()> {
        self.patch_picker
            .submit(ticket, Read::Target(target, check))
    }

    fn finish_patch_read(&mut self, ticket: PatchTicket, reply: Reply) -> Result<()> {
        match reply {
            Reply::Games(result) => self.patch_games_ready(ticket, result),
            Reply::Rows(result) => self.patch_rows_ready(ticket, result),
            Reply::Target(result) => self.patch_target_ready(ticket, result),
        }
    }

    pub(super) fn patch_query_result(&mut self, Report(ticket, live, reply): Report) -> Result<()> {
        let Some(index) = self
            .patch_picker
            .pending
            .iter()
            .position(|p| Arc::ptr_eq(&live, &p.live))
        else {
            return Ok(());
        };
        let pending = self.patch_picker.pending.swap_remove(index);
        if Instant::now() >= pending.expires {
            return self.finish_patch_read(
                ticket,
                (pending.timeout)(anyhow::anyhow!("补丁列表读取超时")),
            );
        }
        self.finish_patch_read(ticket, reply)
    }

    pub(super) fn expire_patch_queries(&mut self) -> Result<()> {
        let now = Instant::now();
        while let Some(index) = self
            .patch_picker
            .pending
            .iter()
            .position(|p| now >= p.expires)
        {
            let pending = self.patch_picker.pending.swap_remove(index);
            self.finish_patch_read(
                pending.ticket,
                (pending.timeout)(anyhow::anyhow!("补丁列表读取超时")),
            )?;
        }
        if self.patch_picker.games.is_some() && self.patch_picker_ticket(Role::Files).is_none() {
            self.patch_picker.invalidate_games();
        }
        Ok(())
    }
}
