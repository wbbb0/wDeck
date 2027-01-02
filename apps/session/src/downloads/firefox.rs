//! Browser tasks stay in Firefox. A menu can offer a draft or commit a
//! separately authorized, durable handoff through the normal download queue.
use super::Link;
use crate::{
    notices::DownloadAction,
    pages::{
        self,
        download::{Draft, Screen},
        View,
    },
    Core,
};
use anyhow::Result;
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub(crate) mod bridge;
mod capture;
pub(crate) mod model;
mod native;
mod receive;
mod selection;
mod session;
mod transport;
mod wire;
use receive::{Inbox, Request};
use wdeck_protocol::ManagementKind;

struct FileLock(std::fs::File);

impl FileLock {
    fn acquire(file: std::fs::File) -> Result<Self> {
        file.try_lock()?;
        Ok(Self(file))
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        // A concurrent fork may hold a duplicate until exec, even after close.
        let _ = self.0.unlock();
    }
}

struct Candidate {
    id: Uuid,
    url: String,
    until: u64,
    notice: String,
    generation: u64,
    task: Option<String>,
    entry: Option<u64>,
    draft: Draft,
    approved: bool,
}

#[derive(Default)]
pub(crate) struct State {
    pub inbox: Inbox,
    listener_dir: Option<PathBuf>,
    service: session::Service,
    candidate: Option<Candidate>,
    seen: VecDeque<Decision>,
    closed_at: u64,
}

struct Decision {
    id: Uuid,
    source: [u8; 32],
    created: u64,
    until: u64,
    accepted: bool,
}

pub(crate) const APP: &str = "org.mozilla.firefox.desktop";
const SECOND: u64 = 1_000_000_000;

// Same suspend-aware clock as the local native host.
pub(crate) fn now_ns() -> u64 {
    crate::idle::clock_time(libc::CLOCK_BOOTTIME).map_or(u64::MAX, |v| v.as_nanos() as u64)
}
impl State {
    fn new(managed: bool, runtime: &Path) -> Self {
        let listener_dir = runtime
            .parent()
            .filter(|_| managed && !crate::enabled("WDECK_TRIAL"));
        Self {
            inbox: listener_dir
                .and_then(|p| Inbox::listen(p).ok())
                .unwrap_or_default(),
            listener_dir: listener_dir.map(Path::to_owned),
            ..Default::default()
        }
    }
    fn listener_lost(&mut self) {
        self.inbox = Inbox::default();
        self.service.stop();
    }
    fn matches(&self, id: Uuid) -> bool {
        self.candidate
            .as_ref()
            .is_some_and(|c| c.id == id && c.until > now_ns())
    }
}

impl Core {
    fn browser_request(&mut self, request: Request) -> Result<()> {
        let accepted = request.is_live()
            && self.receive_browser_link(request.id, request.created, &request.url);
        request.reply(accepted);
        if accepted {
            self.update_notices()?
        }
        Ok(())
    }
    pub(crate) fn receive_browser_link(&mut self, id: Uuid, created: u64, url: &str) -> bool {
        let now = now_ns();
        if self.ending_session()
            || !self.browser_downloads.service.manual_offer_allowed()
            || now == u64::MAX
            || created <= self.browser_downloads.closed_at
            || created > now
        {
            return false;
        }
        let Ok(link) = Link::parse(url) else {
            return false;
        };
        let state = &mut self.browser_downloads;
        state.seen.retain(|d| d.until > now);
        if let Some(d) = state.seen.iter().find(|d| d.id == id) {
            return d.accepted && d.source == link.source && d.created == created;
        }
        if now - created > 10 * SECOND || state.seen.len() >= 64 {
            return false;
        }
        let until = now.saturating_add(90 * SECOND);
        let accepted = state.candidate.is_none()
            && !self.pages.reviewing_download_rule()
            && !self.download_leaving()
            && !self.downloads.closing
            && (self.downloads.live || !self.downloads.busy());
        self.browser_downloads.seen.push_back(Decision {
            id,
            source: link.source,
            created,
            until,
            accepted,
        });
        if !accepted {
            return false;
        }
        let role = pages::DOWNLOADS;
        let task = self.pages.management_task(role).map(str::to_owned);
        let draft = self.download_ui.draft.clone();
        let replace = self.pages.contains_view(role, &View::Download(Screen::Add))
            || matches!(
                self.pages.view_ref(role),
                Some(View::Download(Screen::Link(_) | Screen::Restart(_)))
            );
        let body = if replace {
            format!("{} · 替换尚未提交的下载？", link.site)
        } else {
            format!("{} · 确认添加后仍需手动开始", link.site)
        };
        let notice = self.notices.download(
            "Firefox 发来一个链接",
            &body,
            vec![DownloadAction::Browser(id, replace)],
        );
        self.browser_downloads.candidate = Some(Candidate {
            id,
            url: link.url,
            until,
            notice: notice.id.clone(),
            generation: notice.generation,
            task,
            entry: self.pages.tool_entry(role),
            draft,
            approved: false,
        });
        self.toast(notice);
        true
    }
    pub(crate) fn browser_tick(&mut self) -> Result<()> {
        self.poll_firefox()?;
        if self
            .browser_downloads
            .candidate
            .as_ref()
            .is_some_and(|c| c.until <= now_ns() || !self.notices.active(&c.notice, c.generation))
        {
            if let Some(c) = self.browser_downloads.candidate.take() {
                if self.notices.retire_browser(c.id) {
                    self.update_notices()?;
                }
            }
        }
        Ok(())
    }
    pub(crate) fn check_browser_handoffs(&self) -> Result<()> {
        // Reservation and queue insertion are synchronous transactions on
        // this actor. A lost browser reply must remain queryable on reconnect.
        let saved = capture::Capture::load(&self.db)?;
        anyhow::ensure!(saved.intents.iter().map(|i| i.id).eq(self
            .browser_downloads
            .intents()
            .iter()
            .map(|i| i.id)));
        Ok(())
    }
    pub(crate) fn close_browser_offers(&mut self) {
        self.browser_downloads.closed_at = now_ns();
        let service = &mut self.browser_downloads.service;
        service.capture.invalidate();
        service.ready = false;
        service.lease = Uuid::new_v4();
        service.broadcast();
        if let Some(c) = self.browser_downloads.candidate.take() {
            self.notices.retire_browser(c.id);
        }
    }
    pub(crate) fn open_browser_offer(&mut self, id: Uuid) -> Result<()> {
        self.browser_tick()?;
        if !self.browser_downloads.matches(id) || self.download_leaving() || self.downloads.closing
        {
            return Ok(());
        }
        let c = self.browser_downloads.candidate.as_mut().unwrap();
        if c.approved {
            return Ok(());
        }
        if self.pages.reviewing_download_rule()
            || c.task.as_deref() != self.pages.management_task(pages::DOWNLOADS)
            || c.entry != self.pages.tool_entry(pages::DOWNLOADS)
            || c.draft != self.download_ui.draft
        {
            self.browser_downloads.candidate = None;
            self.notices.retire_browser(id);
            self.inform("下载管理已变化，请重新发送链接");
            return self.update_notices();
        }
        c.approved = true;
        let result = self.open_management(
            ManagementKind::Downloads,
            None,
            Some(View::Download(Screen::Incoming(id))),
        );
        if result.is_err() {
            self.cancel_browser_offer(id);
        }
        result
    }
    pub(crate) fn cancel_browser_offer(&mut self, id: Uuid) {
        if self
            .browser_downloads
            .candidate
            .as_ref()
            .is_some_and(|c| c.id == id)
        {
            self.browser_downloads.candidate = None;
            self.notices.retire_browser(id);
        }
    }
    pub(crate) fn accept_browser_offer(&mut self, id: Uuid) -> Result<bool> {
        if !self.browser_downloads.matches(id) {
            return Ok(false);
        }
        let c = self.browser_downloads.candidate.take().unwrap();
        let active = self.notices.active(&c.notice, c.generation);
        self.notices.retire_browser(id);
        let accepted = c.approved
            && active
            && !self.pages.reviewing_download_rule()
            && self.downloads.accepting()
            && !self.download_leaving()
            && self.focus.valid(self.focus.epoch, pages::DOWNLOADS)
            && c.task
                .as_ref()
                .is_none_or(|s| Some(s.as_str()) == self.pages.management_task(pages::DOWNLOADS))
            && c.entry
                .is_none_or(|entry| self.pages.tool_entry(pages::DOWNLOADS) == Some(entry))
            && self.download_ui.draft == c.draft;
        if accepted {
            self.browser_form(c.url)?;
        }
        self.update_notices()?;
        Ok(accepted)
    }
}
