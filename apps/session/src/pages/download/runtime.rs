use super::*;
use crate::downloads::transfer::Event as Transfer;

impl Core {
    pub(crate) fn refresh_browser_downloads(&mut self) -> Result<()> {
        // The first frame can already contain the old connection state before
        // focus is confirmed. Refresh its projection without granting input.
        if self.focus.displayed_page().is_some_and(|target| {
            target.role == Some(DOWNLOADS)
                && self.pages.management_task(DOWNLOADS) == Some(&target.task)
        }) && matches!(
            self.pages.view_ref(DOWNLOADS),
            Some(View::Download(
                Screen::List
                    | Screen::More
                    | Screen::Browser
                    | Screen::DisableBrowser
                    | Screen::Rules
                    | Screen::ReviewRule
                    | Screen::Rule(_)
                    | Screen::Firefox(..)
                    | Screen::Intent(_)
                    | Screen::Discard(_)
            ))
        ) {
            self.render_page(DOWNLOADS)?;
        }
        Ok(())
    }

    pub(crate) fn download_event(&mut self, event: Transfer) -> Result<()> {
        let terminal = matches!(&event, Transfer::Finished { .. });
        self.downloads.receive(&self.db, event);
        self.refresh_downloads(terminal)
    }
    pub(crate) fn download_io(&mut self, report: downloads::work::Report) -> Result<()> {
        let token = report.token;
        let file = if let Finish::Verified(path) = &report.result {
            Some(path.clone())
        } else {
            None
        };
        let done = matches!(report.result, Finish::Published(_));
        if let Finish::Location(result) = report.result {
            self.downloads.locations = self.downloads.locations.saturating_sub(1);
            let (r, s) = if self.pages.settings_download_location == Some(token) {
                self.pages.settings_download_location = None;
                (SETTINGS, Screen::Settings)
            } else if let Some((_, screen)) =
                self.download_ui.location.take_if(|(n, _)| *n == token)
            {
                (DOWNLOADS, screen)
            } else {
                return Ok(());
            };
            if self.pages.view(r) != Some(View::Download(s)) {
                return Ok(());
            }
            match result {
                Ok(dest) if s == Screen::Add => self.download_ui.draft.directory = Some(dest),
                Ok(dest) => {
                    let mut c = self.downloads.config.clone();
                    c.directory = Some(dest);
                    if self.downloads.update_config(&self.db, c).is_err() {
                        self.inform("保存下载目录失败");
                    }
                }
                Err(_) => self.inform("目录不可用，请选择其他位置"),
            }
            return self.render_page(r);
        }
        if self.downloads.io_done(&self.db, report).is_err() {
            self.inform("下载记录未能保存，请检查存储空间");
        }
        if done {
            self.download_ui.completed_hint = true;
        }
        if let Some((_, id, action, epoch, view)) =
            self.download_ui.action.take_if(|(n, ..)| *n == token)
        {
            if epoch == self.focus.epoch
                && view == self.pages.view(DOWNLOADS)
                && self.downloads.get(id).is_some()
            {
                if let Some(path) = file {
                    self.open_download_file(path, action)?;
                } else {
                    self.inform("文件已移动或删除");
                }
            }
        }
        self.refresh_downloads(true)
    }
    pub(crate) fn download_tick(&mut self) -> Result<()> {
        if self.download_ui.count == 0
            && self.downloads.resting()
            && !self.download_notices.pending(self.downloads.live)
            && !(self.download_ui.changed && self.focus.valid(self.focus.epoch, DOWNLOADS))
            && !self.downloads.closing
        {
            return Ok(());
        }
        self.downloads.closing = self.download_leaving() || self.ending_session();
        self.downloads
            .sleep(self.control.idle.sleep_in_progress(Instant::now()));
        self.downloads.schedule(&self.db);
        self.refresh_downloads(false)?;
        self.refresh_download_notices()
    }
    pub(super) fn refresh_downloads(&mut self, terminal: bool) -> Result<()> {
        if terminal {
            self.downloads.schedule(&self.db);
        }
        let count = self.downloads.count();
        if count != self.download_ui.count {
            self.download_ui.count = count;
            if self.ui.alive(Role::Switcher) {
                self.ui.emit(Role::Switcher, Event::Tasks(self.card_list()));
            }
        }
        self.download_ui.changed |= self.downloads.take_change();
        if self.download_ui.changed
            && self.focus.valid(self.focus.epoch, DOWNLOADS)
            && (terminal
                || self
                    .download_ui
                    .last
                    .is_none_or(|a| a.elapsed() >= Duration::from_millis(250)))
            && matches!(
                self.pages.view_ref(DOWNLOADS),
                Some(View::Download(
                    Screen::List
                        | Screen::Close
                        | Screen::Detail(_)
                        | Screen::Menu(_)
                        | Screen::More
                ))
            )
        {
            self.download_ui.last = Some(Instant::now());
            self.download_ui.changed = false;
            self.render_page(DOWNLOADS)?;
        }
        if terminal {
            self.refresh_download_notices()?;
        }
        Ok(())
    }
}
