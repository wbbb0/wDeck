//! Picker authority never leaves Session. Global offsets resolve only against
//! the one visible window. A different listing or query retires that window.
use super::*;

pub(super) struct Grid {
    pub(super) origin: FileRow,
    pub(super) ticket: PatchTicket,
    pub(super) epoch: u64,
    source: Check,
    query: PatchQuery,
    cursor: usize,
    pending: Option<PatchTicket>,
    listed: Option<Games>,
    error: String,
}

fn title(check: &Check) -> String {
    check
        .path()
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

impl Grid {
    fn picker(&self) -> PatchPicker {
        let listed = self.listed.as_ref();
        let total = listed.map_or(0, |g| g.total);
        let note = if !self.error.is_empty() {
            self.error.as_str()
        } else if self.pending.is_some() {
            "正在检查 Steam 游戏…"
        } else if total != 0 {
            ""
        } else if self.query.favorites || !self.query.text.is_empty() {
            "没有符合条件的游戏，请清除搜索或筛选"
        } else {
            "暂无可用的 Steam 游戏"
        };
        PatchPicker {
            ticket: self.ticket,
            title: "选择游戏".into(),
            subtitle: title(&self.source),
            note: note.into(),
            start: listed.map_or(0, |g| g.start),
            total,
            cursor: self.cursor.min(total.saturating_sub(1)),
            content: PatchContent::Games {
                query: self.query.clone(),
                games: listed
                    .map(|g| g.games.iter().map(|(_, game)| game.clone()).collect())
                    .unwrap_or_default(),
            },
        }
    }
}

impl Core {
    pub(crate) fn begin_file_patch(
        &mut self,
        browser: u64,
        serial: u64,
        row: usize,
        source: Check,
    ) -> Result<()> {
        if self.patches.files.is_some()
            || source.remote
            || self.focus.page_receiver(self.focus.epoch, Role::Files) != Some(Role::Files)
            || !self.patch_tab_live(browser, serial)
        {
            return Ok(());
        }
        let ticket = self.patches.request()?;
        self.patches.files = Some(Grid {
            origin: FileRow {
                client: self.ui.epoch(Role::Files).context("missing Files owner")?,
                browser,
                serial,
                row,
            },
            source,
            ticket,
            epoch: self.focus.epoch,
            query: Default::default(),
            cursor: 0,
            pending: Some(ticket),
            listed: None,
            error: String::new(),
        });
        self.load_patch_games(ticket, Default::default(), 0)
    }

    fn load_patch_games(
        &mut self,
        ticket: PatchTicket,
        query: PatchQuery,
        cursor: usize,
    ) -> Result<()> {
        if self
            .patches
            .files
            .as_ref()
            .is_some_and(|g| g.listed.is_none())
        {
            self.show_patch_games();
        }
        if let Err(error) = self.query_patch_games(ticket, query, cursor) {
            self.patch_games_ready(ticket, Err(error))?;
        }
        Ok(())
    }

    pub(super) fn show_patch_games(&self) {
        if self.focus.page_receiver(self.focus.epoch, Role::Files) == Some(Role::Files) {
            self.emit_page(
                Role::Files,
                Event::Patch(
                    self.patches
                        .files
                        .as_ref()
                        .map(|grid| Box::new(grid.picker())),
                ),
            );
        }
    }

    pub(crate) fn patch_games_ready(
        &mut self,
        ticket: PatchTicket,
        result: Result<Games>,
    ) -> Result<()> {
        let Some(grid) = self
            .patches
            .files
            .as_mut()
            .filter(|g| g.pending == Some(ticket))
        else {
            return Ok(());
        };
        grid.pending = None;
        revise(&mut grid.ticket);
        match result {
            Ok(games) => {
                grid.cursor = grid.cursor.min(games.total.saturating_sub(1));
                grid.listed = Some(games);
            }
            Err(e) => grid.error = jobs::message(&e),
        }
        self.show_patch_games();
        Ok(())
    }

    pub(crate) fn forget_file_patch(&mut self) {
        self.patches.files = None;
    }

    fn grid_action(&mut self, action: PatchAction) -> Result<()> {
        let Some(grid) = self.patches.files.as_ref() else {
            return Ok(());
        };
        if !self.patch_tab_live(grid.origin.browser, grid.origin.serial)
            || matches!(action, PatchAction::Back | PatchAction::Cancel)
        {
            self.forget_file_patch();
            self.show_patch_games();
            return Ok(());
        }
        let grid = self.patches.files.as_mut().expect("active grid");
        match action {
            PatchAction::Query(query) => {
                grid.query = query;
                grid.cursor = 0;
                grid.listed = None;
                revise(&mut grid.ticket);
            }
            PatchAction::Page(i)
                if grid.pending.is_none() && grid.listed.as_ref().is_some_and(|g| i < g.total) =>
            {
                // Keep the existing grid and inertial scroll alive. Only the
                // result replaces the window. Selection waits for that reply.
                grid.cursor = i;
            }
            PatchAction::Open(i) | PatchAction::Select(i) if grid.pending.is_none() => {
                let Some((install, game)) = grid
                    .listed
                    .as_ref()
                    .and_then(|g| g.games.get(i.checked_sub(g.start)?))
                else {
                    return Ok(());
                };
                if !game.unavailable.is_empty() {
                    let reason = game.unavailable.clone();
                    self.inform(reason);
                    return Ok(());
                }
                grid.cursor = i;
                let (install, row, source) = (*install, grid.origin, grid.source.clone());
                return self.enter_patch(install, Some((row, source)));
            }
            _ => return Ok(()),
        }
        grid.error.clear();
        grid.pending = Some(grid.ticket);
        let (ticket, query, cursor) = (grid.ticket, grid.query.clone(), grid.cursor);
        self.load_patch_games(ticket, query, cursor)
    }

    pub(crate) fn patch_action(&mut self, ticket: PatchTicket, action: PatchAction) -> Result<()> {
        if self.focus.page_receiver(self.focus.epoch, Role::Files) == Some(Role::Files)
            && self.patch_picker_ticket(Role::Files) == Some(ticket)
        {
            return self.grid_action(action);
        }
        let Some(install) = self.management_install(GAME) else {
            return Ok(());
        };
        if self.patch_picker_ticket(GAME) != Some(ticket)
            || !self
                .patches
                .drafts
                .get(&install)
                .is_some_and(|d| self.patch_active(d))
        {
            return Ok(());
        }
        self.with_patch(install, |core, d| {
            if matches!(action, PatchAction::Back | PatchAction::Cancel) {
                return d.back(core, matches!(action, PatchAction::Cancel));
            }
            if matches!(d.screen, Screen::Members) {
                if action == PatchAction::Done {
                    return d.preview(core);
                }
                let source = d.source.as_ref().context("missing patch source")?;
                if d.members.act(source.index(), action)? {
                    d.error.clear();
                    return Ok(Next::Show);
                }
                return Ok(Next::Ignore);
            }
            d.browse_action(core, action)
        })
    }
}

#[derive(Default)]
pub(super) struct Browser {
    // The location survives a failed read. Only rows grant authority to
    // enter or select an item, including the explicit current-directory row.
    location: Location,
    rows: Option<Rows>,
    cursor: usize,
    history: Vec<(Location, usize)>,
    hidden: bool,
    pending: Option<PatchTicket>,
}

impl Browser {
    pub(super) fn picker(&self, ticket: PatchTicket, name: &str, mode: PatchMode) -> PatchPicker {
        let rows = self.rows.as_ref();
        let total = rows.map_or(0, |r| r.total);
        let subtitle = if self.location.path.as_os_str().is_empty() {
            name.to_owned()
        } else {
            format!("{name} · {}", self.location.path.display())
        };
        PatchPicker {
            ticket,
            title: if mode == PatchMode::Target {
                "选择安装目录"
            } else {
                "选择游戏补丁"
            }
            .into(),
            subtitle,
            start: rows.map_or(0, |r| r.start),
            total,
            cursor: self.cursor.min(total.saturating_sub(1)),
            note: if self.pending.is_some() {
                "正在读取…"
            } else if total == 0 {
                "此目录为空"
            } else {
                ""
            }
            .into(),
            content: PatchContent::Rows {
                mode,
                rows: rows
                    .map(|r| r.entries.iter().map(|e| e.row.clone()).collect())
                    .unwrap_or_default(),
                current: rows.is_some_and(|r| r.current.is_some()),
                select_all: false,
                all_selected: false,
                done: false,
                hidden: self.hidden,
            },
        }
    }
}

impl Draft {
    fn browser(&mut self) -> &mut Browser {
        if matches!(self.screen, Screen::Target) {
            &mut self.destination
        } else {
            &mut self.browse
        }
    }

    pub(super) fn list(
        &mut self,
        core: &mut Core,
        location: Location,
        cursor: usize,
    ) -> Result<Next> {
        let target = if matches!(self.screen, Screen::Target) {
            Some(self.target.clone().context("missing checked target")?)
        } else {
            None
        };
        self.error.clear();
        let ticket = self.ticket;
        let browser = self.browser();
        browser.location = location.clone();
        browser.rows = None;
        browser.cursor = cursor;
        browser.pending = Some(ticket);
        if let Err(e) = core.query_patch_rows(ticket, location, target, browser.hidden, cursor) {
            browser.pending = None;
            return Err(e);
        }
        Ok(Next::Show)
    }

    pub(super) fn relist(&mut self, core: &mut Core, error: &anyhow::Error) -> Result<Next> {
        let browser = self.browser();
        let (location, cursor) = (browser.location.clone(), browser.cursor);
        let next = self.list(core, location, cursor)?;
        self.error = jobs::message(error);
        Ok(next)
    }

    pub(super) fn browse_back(&mut self, core: &mut Core, cancel: bool) -> Result<Next> {
        let browser = self.browser();
        browser.pending = None;
        if !cancel {
            if let Some((location, cursor)) = browser.history.pop() {
                return self.list(core, location, cursor);
            }
        }
        if matches!(self.screen, Screen::Target) {
            self.step(Screen::Preview);
            Ok(Next::Show)
        } else {
            Ok(Next::Leave)
        }
    }

    fn browse_action(&mut self, core: &mut Core, action: PatchAction) -> Result<Next> {
        let browser = self.browser();
        if let PatchAction::Hidden(value) = action {
            if browser.pending.is_some() {
                return Ok(Next::Ignore);
            }
            let cursor = if browser.hidden == value {
                browser.cursor
            } else {
                0
            };
            browser.hidden = value;
            let location = browser.location.clone();
            self.ticket.step += 1;
            return self.list(core, location, cursor);
        }
        let Some(rows) = browser.rows.as_ref() else {
            return Ok(Next::Ignore);
        };
        let check = match action {
            PatchAction::Open(i) | PatchAction::Select(i) => {
                let Some(entry) = i.checked_sub(rows.start).and_then(|j| rows.entries.get(j))
                else {
                    return Ok(Next::Ignore);
                };
                if matches!(action, PatchAction::Open(_)) && entry.row.directory {
                    ensure!(browser.history.len() < 128, "目录层级过深");
                    let next = entry.location.clone();
                    browser.history.push((browser.location.clone(), i));
                    return self.list(core, next, 0);
                }
                if !entry.row.selectable {
                    return Ok(Next::Ignore);
                }
                browser.cursor = i;
                entry.location.check.clone()
            }
            PatchAction::Current => rows.current.clone(),
            PatchAction::Page(cursor) if cursor < rows.total => {
                let location = browser.location.clone();
                return self.list(core, location, cursor);
            }
            _ => return Ok(Next::Ignore),
        };
        let Some(check) = check.filter(|c| !c.remote) else {
            return Ok(Next::Ignore);
        };
        if matches!(self.screen, Screen::Target) {
            let ticket = self.ticket;
            core.choose_patch_target(
                ticket,
                self.target.clone().context("missing checked target")?,
                check,
            )?;
            self.step(Screen::VerifyingTarget(ticket));
        } else {
            self.check = Some(check);
            self.scan(core, None)?;
        }
        Ok(Next::Show)
    }
}

impl Core {
    pub(crate) fn patch_rows_ready(
        &mut self,
        ticket: PatchTicket,
        result: Result<Rows>,
    ) -> Result<()> {
        let Some(install) = self
            .patches
            .drafts
            .values()
            .find(|d| match d.screen {
                Screen::Source => d.browse.pending == Some(ticket),
                Screen::Target => d.destination.pending == Some(ticket),
                _ => false,
            })
            .map(|d| d.install)
        else {
            return Ok(());
        };
        self.with_patch(install, |_, d| {
            let browser = d.browser();
            browser.pending = None;
            let rows = result?;
            ensure!(rows.path == browser.location.path, "目录已变化，请重新选择");
            browser.location.check = rows.current.clone();
            browser.cursor = browser.cursor.min(rows.total.saturating_sub(1));
            browser.rows = Some(rows);
            Ok(Next::Show)
        })
    }

    pub(crate) fn patch_target_ready(
        &mut self,
        ticket: PatchTicket,
        result: Result<Option<(PathBuf, RootIdentity)>>,
    ) -> Result<()> {
        let Some(install) = self
            .patches
            .drafts
            .values()
            .find(|d| matches!(d.screen, Screen::VerifyingTarget(t) if t == ticket))
            .map(|d| d.install)
        else {
            return Ok(());
        };
        self.with_patch(install, |core, d| {
            d.step(Screen::Target);
            d.subdirectory = match result {
                Ok(target) => target,
                Err(error) => return d.relist(core, &error),
            };
            d.approved = None;
            d.step(Screen::Members);
            d.preview(core)
        })
    }
}
