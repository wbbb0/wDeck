use super::*;
impl Core {
    pub(crate) fn show_download(&mut self, id: Option<Uuid>) -> Result<()> {
        let first = self.pages.view(DOWNLOADS).is_none();
        if first && self.downloads.busy() && !self.downloads.live {
            self.inform("正在保存下载进度，请稍后再试");
            return Ok(());
        }
        // A notice must not discard an editor, a confirmation, or its file
        // delegation. Resume that work just as a normal task activation would.
        if id.is_some()
            && !first
            && (self
                .pages
                .contains_view(DOWNLOADS, &View::Download(Screen::Add))
                || !matches!(
                    self.pages.view_ref(DOWNLOADS),
                    Some(View::Download(
                        Screen::List | Screen::Detail(_) | Screen::Menu(_) | Screen::More
                    ))
                ))
        {
            self.inform("请先处理下载管理中的当前操作");
            return self.open_management(ManagementKind::Downloads, None, None);
        }
        if let Some(id) = id {
            let Some(done) = self
                .downloads
                .get(id)
                .map(Task::done)
                .or_else(|| {
                    self.browser_downloads
                        .tasks()
                        .iter()
                        .find(|t| t.id == id)
                        .map(firefox::finished)
                })
                .or_else(|| {
                    self.browser_downloads
                        .intents()
                        .iter()
                        .any(|i| i.id == id)
                        .then_some(false)
                })
            else {
                self.inform("下载记录已移除");
                return Ok(());
            };
            self.download_ui.completed = done;
            self.reset_download_form();
            self.focus_download(id);
        } else if first {
            self.download_ui.completed = self.browser_downloads.intents().is_empty()
                && (!self.downloads.tasks.is_empty() || !self.browser_downloads.tasks().is_empty())
                && self.downloads.tasks.iter().all(Task::done)
                && self.browser_downloads.tasks().iter().all(firefox::finished);
        }
        let view = id.map(|_| View::Download(Screen::List));
        self.open_management(ManagementKind::Downloads, None, view)
    }
    pub(crate) fn download_retired(&mut self) {
        self.close_browser_offers();
        self.downloads.close();
        self.download_ui = Ui::default();
    }
    fn focus_download(&mut self, id: Uuid) {
        self.download_ui.focus = Some(id);
        self.download_ui.focus_serial = self.download_ui.focus_serial.saturating_add(1);
    }
    pub(crate) fn browser_form(&mut self, url: String) -> Result<()> {
        self.show_list()?;
        self.start_form(url, true, None)
    }
    pub(crate) fn browser_intent_form(&mut self, id: Uuid, url: String) -> Result<()> {
        ensure!(self.pages.view_ref(DOWNLOADS) == Some(&View::Download(Screen::Intent(id))));
        self.start_form(url, false, Some(id))
    }
    fn start_form(&mut self, url: String, once: bool, handoff: Option<Uuid>) -> Result<()> {
        let directory = self.downloads.config.directory.clone();
        if directory.is_none() {
            match self.downloads.directory(None) {
                Ok(token) => self.download_ui.location = Some((token, Screen::Add)),
                Err(_) => self.inform("请选择下载目录"),
            }
        }
        self.download_ui.draft = Draft {
            url,
            once,
            directory,
            handoff,
            ..Default::default()
        };
        self.push(DOWNLOADS, View::Download(Screen::Add))
    }
    fn reset_download_form(&mut self) {
        self.pages.browser_rule_drafts.remove(&DOWNLOADS);
        // A replacement can enter Add again before the file provider's next tick.
        self.withdraw_file_view(DOWNLOADS, &View::Download(Screen::Add));
        self.withdraw_file_view(DOWNLOADS, &View::Download(Screen::Settings));
        self.download_ui.location = None;
        self.download_ui.draft = Draft::default();
    }
    pub(super) fn show_list(&mut self) -> Result<()> {
        self.reset_download_form();
        self.push(DOWNLOADS, View::Download(Screen::List))
    }
    // A task opened from the duplicate prompt sits above an unfinished Add.
    // Completing a task action must not consume that separate draft.
    fn finish_task_action(&mut self) -> Result<()> {
        if self
            .pages
            .contains_view(DOWNLOADS, &View::Download(Screen::Add))
        {
            self.download_ui.draft.replacement = None;
            self.push(DOWNLOADS, View::Download(Screen::Add))
        } else {
            self.show_list()
        }
    }
    pub(crate) fn finish_download_return(&mut self) -> Result<()> {
        if self.pages.view_ref(DOWNLOADS) == Some(&View::Download(Screen::Add)) {
            self.show_list()?;
        }
        Ok(())
    }
    pub(crate) fn download_back(&mut self, role: Role, s: Screen) -> Result<()> {
        if s == Screen::ReviewRule {
            self.pages.browser_rule_drafts.remove(&role);
        }
        if role == SETTINGS {
            if self.at_management_landing(role) {
                return self.request_settings_back();
            }
            if let Some((parent, _)) = s.settings_parent() {
                return self.navigate_settings(View::Download(parent), SettingsMove::Back);
            }
        }
        if role == DOWNLOADS {
            // A direct Firefox offer keeps the draft until its caller has
            // actually presented. An interrupted return can then be retried.
            if s == Screen::Add && self.at_management_landing(role) {
                return self.return_from_management(role);
            }
            self.download_ui
                .location
                .take_if(|(_, source)| *source == s);
        }
        if s == Screen::List && self.downloads.count() > 0 {
            if self.at_management_landing(role) {
                return self.return_from_management(role);
            }
            return self.push(DOWNLOADS, View::Download(Screen::Close));
        }
        if s == Screen::Add {
            self.download_ui.draft = Draft::default();
        } else if matches!(s, Screen::Link(_)) {
            self.download_ui.draft.replacement = None;
        }
        self.pop_back(role)
    }
    fn choose_link(&mut self, id: Uuid) -> Result<()> {
        self.download_ui.draft.replacement = None;
        self.push(DOWNLOADS, View::Download(Screen::Link(id)))
    }
    fn quick_download(&mut self, id: Uuid) -> Result<()> {
        let Some(t) = self.downloads.get(id) else {
            return self.finish_task_action();
        };
        match quick(t) {
            None => return Ok(()),
            Some(Quick::Locate) => return self.download_file(id, DownloadAction::Locate),
            Some(Quick::Pause) => self.downloads.pause(Some(id)),
            Some(Quick::Link) => return self.choose_link(id),
            Some(Quick::Restart) => {
                return self.push(DOWNLOADS, View::Download(Screen::Restart(id)))
            }
            Some(Quick::Retry | Quick::Resume) => {
                self.downloads.resume(Some(id));
            }
        }
        self.refresh_downloads(true)
    }
    fn add_download(&mut self, copy: bool) -> Result<()> {
        let draft = &self.download_ui.draft;
        let dest = draft.directory.clone().context("请选择保存目录")?;
        if !copy {
            if let Some(id) = self.downloads.duplicate(&draft.url, &dest)? {
                return self.push(DOWNLOADS, View::Download(Screen::Duplicate(id)));
            }
        }
        let id = if let Some(request) = draft.handoff {
            // Returning to the list, losing the window or a failed write
            // must leave the original intent available for manual recovery.
            let id = self.downloads.add_owned(
                &self.db,
                &draft.url,
                &draft.name,
                dest,
                !draft.once,
                Some(request),
            )?;
            self.finish_intent(request);
            id
        } else {
            self.downloads
                .add(&self.db, &draft.url, &draft.name, dest, !draft.once)?
        };
        self.download_ui.completed = false;
        self.focus_download(id);
        self.downloads.schedule(&self.db);
        self.show_list()
    }
    pub(crate) fn selected_download_directory(&mut self, role: Role, path: PathBuf) -> Result<()> {
        let Some(screen) = self.download_directory_screen(role) else {
            return Ok(());
        };
        let token = self.downloads.directory(Some(path))?;
        if role == SETTINGS {
            self.pages.settings_download_location = Some(token);
        } else {
            self.download_ui.location = Some((token, screen));
        }
        Ok(())
    }
    pub(crate) fn download_file(&mut self, id: Uuid, action: DownloadAction) -> Result<()> {
        if self.download_ui.action.is_none() {
            let token = self.downloads.verify(id)?;
            self.download_ui.action = Some((
                token,
                id,
                action,
                self.focus.epoch,
                self.pages.view(DOWNLOADS),
            ));
        }
        Ok(())
    }
    pub(crate) fn download_field(
        &mut self,
        role: Role,
        s: Screen,
        key: &str,
        value: &str,
    ) -> Result<()> {
        if self.ending_session() {
            return Ok(());
        }
        if key == "back" {
            return self.download_back(role, s);
        }
        let next = match (s, key) {
            (Screen::List, "downloads.add") => return self.start_form(String::new(), false, None),
            (Screen::List, "downloads.more") => Screen::More,
            (Screen::List, key) => {
                if let Some(index) =
                    game::tab_index(usize::from(self.download_ui.completed), 2, key)
                {
                    self.download_ui.completed = index == 1;
                    self.download_ui.focus = None;
                    self.download_ui.completed_hint = false;
                    return self.render_page(DOWNLOADS);
                }
                let Some(attempt) = self
                    .pages
                    .permits
                    .get(&role)
                    .and_then(|p| p.wire.field(key))
                    .map(|f| f.control_generation)
                else {
                    return Ok(());
                };
                let Some(id) = key.strip_prefix("file.") else {
                    return self.browser_row_field(key, value, attempt);
                };
                let id = Uuid::parse_str(id)?;
                if !self.downloads.get(id).is_some_and(|t| {
                    t.record.attempt == attempt && t.done() == self.download_ui.completed
                }) {
                    return self.render_page(DOWNLOADS);
                }
                match value {
                    "quick" => return self.quick_download(id),
                    "menu" => Screen::Menu(id),
                    "" => Screen::Detail(id),
                    _ => return Ok(()),
                }
            }
            (Screen::Close, "keep") => {
                self.show_list()?;
                return self.go(Role::Home.task());
            }
            (Screen::Close, "close") => {
                self.show_list()?;
                return self.back_from_app(DOWNLOADS);
            }
            (Screen::Link(id), "url") => {
                let url = value.trim();
                self.download_ui.draft.replacement = (!url.is_empty()).then(|| (id, url.into()));
                return self.render_page(role);
            }
            (Screen::Add, "url") => {
                self.download_ui.draft.url = value.trim().into();
                return self.render_page(role);
            }
            (Screen::Add, "name") => {
                self.download_ui.draft.name = value.into();
                return self.render_page(role);
            }
            (Screen::Add, "once") => {
                self.download_ui.draft.once = value == "1";
                return self.render_page(role);
            }
            (Screen::Add | Screen::Settings, "directory") => {
                return self.choose_download_directory(role)
            }
            (Screen::Add, "start") => return self.add_download(false),
            (Screen::Duplicate(_), "copy") => return self.add_download(true),
            (Screen::Duplicate(id), "show") => Screen::Detail(id),
            (Screen::More, "pause") => {
                self.downloads.pause(None);
                return self.show_list();
            }
            (Screen::More, "resume") => {
                let skipped = self.downloads.resume(None);
                if skipped > 0 {
                    self.inform(format!("已跳过 {skipped} 项需单独处理的下载"))
                }
                return self.show_list();
            }
            (Screen::More, "clear") => Screen::Clear,
            (Screen::More, "settings") => Screen::Settings,
            (Screen::Settings, "browser") => Screen::Browser,
            (
                Screen::Browser
                | Screen::DisableBrowser
                | Screen::Rules
                | Screen::ReviewRule
                | Screen::Rule(_),
                _,
            ) => return self.browser_setting_field(role, s, key, value),
            (Screen::Firefox(id, generation, revision, page), _) => {
                return self.firefox_field(id, generation, revision, page, key)
            }
            (Screen::Intent(id) | Screen::Discard(id), _) => {
                return self.browser_intent_field(id, s, key)
            }
            (Screen::Settings, "count" | "rate") => {
                let mut config = self.downloads.config.clone();
                if key == "count" {
                    config.simultaneous = value.parse::<usize>()?.saturating_add(1);
                } else {
                    config.limit_mib = value.parse()?;
                }
                self.downloads.update_config(&self.db, config)?;
                return self.render_page(role);
            }
            (Screen::Clear, "ok") => {
                self.downloads.clear_history(&self.db, None)?;
                return self.show_list();
            }
            (Screen::Forget(id), "ok") => {
                self.downloads.clear_history(&self.db, Some(id))?;
                return self.finish_task_action();
            }
            (Screen::Link(id), "apply") => {
                let link = Link::parse(
                    self.download_ui
                        .draft
                        .replacement_url(id)
                        .context("请填写新链接")?,
                )?;
                if self
                    .downloads
                    .get(id)
                    .is_some_and(|t| t.record.source == link.source && !t.needs_reset())
                {
                    self.downloads.restart(&self.db, id, Some(&link.url))?;
                    return self.finish_task_action();
                }
                Screen::Restart(id)
            }
            (Screen::Restart(id), "ok") => {
                self.downloads
                    .restart(&self.db, id, self.download_ui.draft.replacement_url(id))?;
                return self.finish_task_action();
            }
            (Screen::Cancel(id), "ok") => {
                self.downloads.remove(&self.db, id)?;
                return self.finish_task_action();
            }
            (Screen::Detail(id) | Screen::Menu(id), k) => match k {
                "quick" => return self.quick_download(id),
                "storage" | "proxy" => {
                    if matches!(s, Screen::Menu(_)) {
                        self.pop(role)?;
                    }
                    return if k == "storage" {
                        self.open_management(ManagementKind::Storage, None, Some(View::Storage))
                    } else {
                        self.open_management(ManagementKind::Settings, None, Some(View::Proxy))
                    };
                }
                "first" => {
                    self.downloads.prioritize(id);
                    return self.finish_task_action();
                }
                "cancel" => Screen::Cancel(id),
                "forget" => Screen::Forget(id),
                "link" => return self.choose_link(id),
                "locate" => return self.download_file(id, DownloadAction::Locate),
                "import" => return self.download_file(id, DownloadAction::Import),
                "patch" => return self.download_file(id, DownloadAction::Patch),
                _ => return Ok(()),
            },
            _ => return Ok(()),
        };
        self.push(role, View::Download(next))
    }
}
