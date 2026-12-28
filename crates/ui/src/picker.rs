//! A picker borrows its owner's window, never its commands. Session keeps
//! the listing and selection. UI sends an index only against the painted ticket.
mod games;
#[cfg(test)]
mod tests;
use super::*;
use games::Grid;

#[derive(Default)]
pub(super) struct Picker {
    view: PatchPicker,
    rows: Panel,
    games: Grid,
}

#[derive(Debug, PartialEq)]
enum Intent {
    Send(PatchAction),
    Menu,
}

impl Picker {
    fn same_games(&self, next: &PatchPicker) -> bool {
        self.view.ticket.request == next.ticket.request
            && self.view.ticket.step == next.ticket.step
            && matches!(
                (&self.view.content, &next.content),
                (PatchContent::Games { query: a, .. }, PatchContent::Games { query: b, .. }) if a == b
            )
    }

    fn new(view: PatchPicker) -> Self {
        let mut this = Self {
            view,
            ..Default::default()
        };
        match &this.view.content {
            PatchContent::Games { .. } => this.games.grid.index = this.view.cursor,
            PatchContent::Rows {
                mode,
                rows,
                current,
                ..
            } => {
                let mut page = Page::new("patch.rows", "").style(Style::Browser);
                if *current && *mode != PatchMode::Members {
                    page.push(Field::new("current", "选择此目录").glyph("folder").action());
                }
                for (index, item) in rows.iter().enumerate() {
                    let key = (this.view.start + index).to_string();
                    let field =
                        browser::entry_field(key, &item.name, item.directory, item.detail.clone());
                    page.push(if item.selectable {
                        field.toggle(item.selected)
                    } else {
                        field.off(!item.directory)
                    });
                }
                browser::page_links(&mut page, this.view.start, rows.len(), this.view.total);
                if page.fields.is_empty() {
                    page.push(Field::new("empty", "这里没有可显示的文件").readonly());
                }
                this.rows = Panel::new(page);
                this.rows.picker = Some(*mode);
                this.rows.locate(&this.view.cursor.to_string());
            }
        }
        this
    }

    fn choice(&self, select: bool) -> Option<PatchAction> {
        let PatchContent::Rows {
            rows,
            current,
            mode,
            ..
        } = &self.view.content
        else {
            return self.games.select(&self.view);
        };
        let key = self.rows.field()?.key.as_str();
        let start = self.view.start;
        match key {
            "current" if *current && *mode != PatchMode::Members => Some(PatchAction::Current),
            "previous-page" if !select && start > 0 => Some(PatchAction::Page(start - 1)),
            "next-page" if !select && start + rows.len() < self.view.total => {
                Some(PatchAction::Page(start + rows.len()))
            }
            _ => {
                let index = key.parse::<usize>().ok()?;
                let row = rows.get(index.checked_sub(start)?)?;
                if row.directory && !select {
                    Some(PatchAction::Open(index))
                } else {
                    row.selectable.then_some(PatchAction::Select(index))
                }
            }
        }
    }

    fn intent(&self, nav: Nav) -> Option<Intent> {
        use PatchAction as Op;
        use PatchContent::*;
        let action = match (nav, &self.view.content) {
            (Nav::Select | Nav::Close, _) => Op::Cancel,
            (Nav::B, Games { query, .. }) if !query.text.is_empty() || query.favorites => {
                Op::Query(PatchQuery {
                    sort: query.sort,
                    ..Default::default()
                })
            }
            (Nav::B, _) => Op::Back,
            (Nav::A, _) => self.choice(false)?,
            (Nav::Y, Rows { .. }) => self.choice(true)?,
            (
                Nav::X,
                Rows {
                    mode: PatchMode::Members,
                    done,
                    ..
                },
            ) => done.then_some(Op::Done)?,
            (Nav::X, _) => return Some(Intent::Menu),
            (
                Nav::Rb,
                Rows {
                    mode: PatchMode::Members,
                    select_all: true,
                    ..
                },
            ) => Op::SelectAll,
            _ => return None,
        };
        Some(Intent::Send(action))
    }

    fn hints(&self) -> Vec<Hint> {
        let mut actions = Vec::new();
        let mut add =
            |nav, label, tone| actions.push(hint(nav, label, tone, self.intent(nav).is_none()));
        let normal = Emphasis::Normal;
        match &self.view.content {
            PatchContent::Games { query, .. } => {
                if !query.text.is_empty() || query.favorites {
                    add(Nav::Select, "取消", normal);
                    add(Nav::B, "清除条件", normal);
                } else {
                    add(Nav::B, "取消", normal);
                }
                add(Nav::X, "搜索与筛选", normal);
                add(Nav::A, "选择", Emphasis::Primary);
            }
            PatchContent::Rows {
                mode, all_selected, ..
            } => {
                add(Nav::Select, "取消", normal);
                add(Nav::B, "返回", normal);
                let members = *mode == PatchMode::Members;
                if members {
                    add(Nav::Rb, if *all_selected { "清空" } else { "全选" }, normal);
                    add(Nav::X, "完成选择", Emphasis::Primary);
                } else {
                    add(Nav::X, "浏览菜单", normal);
                }
                add(Nav::Y, if members { "切换勾选" } else { "选择" }, normal);
                let label = match self.choice(false) {
                    Some(PatchAction::Open(_)) => "打开",
                    Some(PatchAction::Page(_)) => "翻页",
                    Some(PatchAction::Select(_)) if members => "切换勾选",
                    _ => "选择",
                };
                add(Nav::A, label, normal);
            }
        }
        if self.view.total > 0 {
            actions.push(hint(Nav::Lt, "回到顶部", normal, false));
            actions.push(hint(Nav::Rt, "下翻", normal, false));
        }
        actions
    }

    fn menu(&self) -> Page {
        let page = Page::new("patch.options", "浏览菜单").style(Style::Dialog);
        match &self.view.content {
            PatchContent::Games { query, .. } => page.fields([
                Field::new("patch.search", "搜索游戏")
                    .glyph("search")
                    .value(&query.text)
                    .action(),
                Field::new("patch.favorites", "仅看收藏").toggle(query.favorites),
                Field::new("patch.sort", "排序")
                    .glyph("sort")
                    .choice(["最后访问", "游戏名称", "最近添加"], query.sort as usize),
                Field::new("patch.clear", "清除搜索与筛选")
                    .action()
                    .off(query.text.is_empty() && !query.favorites),
            ]),
            PatchContent::Rows { hidden, .. } => page.fields([
                Field::new("patch.hidden", "显示隐藏文件").toggle(*hidden),
                Field::new("patch.refresh", "重新读取").action(),
                Field::new("patch.cancel", "取消选择").action(),
            ]),
        }
    }

    fn change(&self, c: &mut Context, key: &str, value: String) -> Option<PatchAction> {
        match &self.view.content {
            PatchContent::Games { query, .. } => {
                let mut next = query.clone();
                match key {
                    "patch.search" => {
                        c.edit("patch.query", "搜索游戏", &query.text, 120, false);
                        return None;
                    }
                    "patch.query" => next.text = value.trim().to_owned(),
                    "patch.sort" => {
                        next.sort = *[PatchSort::Recent, PatchSort::Name, PatchSort::Added]
                            .get(value.parse::<usize>().ok()?)?
                    }
                    "patch.favorites" => next.favorites = !query.favorites,
                    "patch.clear" => {
                        next.text.clear();
                        next.favorites = false;
                    }
                    _ => return None,
                }
                (next != *query).then_some(PatchAction::Query(next))
            }
            PatchContent::Rows { hidden, mode, .. } if *mode != PatchMode::Members => match key {
                "patch.hidden" => Some(PatchAction::Hidden(!hidden)),
                "patch.refresh" => Some(PatchAction::Hidden(*hidden)),
                "patch.cancel" => Some(PatchAction::Cancel),
                _ => None,
            },
            _ => None,
        }
    }

    fn event(&mut self, c: &mut Context, event: Action) -> Option<PatchAction> {
        if let Action::Change(key, value) = event {
            return self.change(c, &key, value);
        }
        let nav = match event {
            Action::Nav(Nav::Search) if self.rows.picker.is_none() => {
                return self.change(c, "patch.search", String::new())
            }
            Action::Nav(n) => n,
            Action::Click(ref key) | Action::Context(ref key) if self.rows.picker.is_some() => {
                if !self.rows.locate(key) {
                    return None;
                }
                if matches!(event, Action::Context(_)) {
                    Nav::Y
                } else {
                    Nav::A
                }
            }
            Action::Wheel(_, dy) if self.rows.picker.is_some() => {
                self.rows.pan(-dy, false);
                return None;
            }
            Action::Gesture(op, x, y) => return self.games.gesture(c, &self.view, &op, x, y),
            Action::Wheel(_, dy) => {
                self.games.grid.wheel(self.view.total, dy);
                return self.games.load(&self.view);
            }
            _ => return None,
        };
        if matches!(
            nav,
            Nav::Up | Nav::Down | Nav::Left | Nav::Right | Nav::Lt | Nav::Rt
        ) {
            if self.rows.picker.is_some() {
                self.rows.step(nav);
                return None;
            }
            return self.games.navigate(&self.view, nav);
        }
        match self.intent(nav)? {
            Intent::Menu => {
                c.show(self.menu());
                None
            }
            Intent::Send(action) => Some(action),
        }
    }
}

impl Context {
    pub(super) fn set_picker(&mut self, next: Option<Box<PatchPicker>>) {
        if next.is_none() && self.picker.is_none() {
            return;
        }
        if let (Some(old), Some(next)) = (&self.picker, &next) {
            if old.view.ticket.request == next.ticket.request
                && old.view.ticket.step == next.ticket.step
                && old.view.ticket.revision >= next.ticket.revision
            {
                return;
            }
        }
        // A prefetched grid page does not end a search or invalidate its
        // sort/filter dialog. The fresh ticket still cancels all grid presses.
        let keep_query = self.active
            && self.role == Role::Files
            && self
                .picker
                .as_ref()
                .zip(next.as_deref())
                .is_some_and(|(old, next)| old.same_games(next))
            && self.pending_secret.is_none()
            && self
                .edit
                .as_ref()
                .is_none_or(|edit| matches!(edit, Edit::Custom(key) if key == "patch.query"))
            && self.local.as_ref().is_none_or(|menu| {
                let parent = menu
                    .choice
                    .as_ref()
                    .and_then(|choice| choice.local_parent.as_deref());
                parent.unwrap_or(menu).page.id == "patch.options"
            });
        if !keep_query {
            self.clear();
        }
        self.invalidate_dialog_press();
        self.w
            .set_footer_context(self.w.get_footer_context().wrapping_add(1));
        self.cancel_scroll(Surface::Sheet);
        self.cancel_scroll(Surface::LibraryGrid);
        self.w.set_painted_picker(Default::default());
        let old = self.picker.take();
        self.picker = next.map(|view| {
            let mut picker = Picker::new(*view);
            if let Some(old) = old {
                if old.view.ticket.request == picker.view.ticket.request
                    && old.view.ticket.step == picker.view.ticket.step
                {
                    if old.rows.picker == Some(PatchMode::Members)
                        && old.view.start == picker.view.start
                        && old.rows.index == picker.rows.index
                        && old.rows.keeps_scroll_layout(&picker.rows.page)
                    {
                        if let Some(offset) = old.rows.anchor() {
                            picker.rows.restore_anchor(offset);
                        }
                    }
                    picker.games.restore(old.games, &old.view, &picker.view);
                }
            }
            Box::new(picker)
        });
        if self.picker.is_none() {
            self.w.set_picker(false);
            self.w.set_picker_games(false);
            self.w.set_picker_data(Default::default());
            self.w.set_picker_hints(Default::default());
            self.w.set_picker_subtitle("".into());
            self.w.set_picker_detail("".into());
            if self.role == Role::Files {
                self.w.set_grid(Default::default());
            }
        }
    }

    pub(super) fn cancel_picker_press(&mut self) {
        if let Some(picker) = &mut self.picker {
            picker.games.cancel();
            self.w.set_painted_picker(Default::default());
        }
    }

    pub(super) fn scroll_picker(&mut self, surface: Surface, delta: f32) -> bool {
        let Some(picker) = &mut self.picker else {
            return false;
        };
        match surface {
            Surface::Sheet if picker.rows.picker.is_some() => picker.rows.pan(delta, true),
            Surface::LibraryGrid if picker.rows.picker.is_none() => {
                let moved = picker.games.grid.scroll_by(picker.view.total, delta);
                if let Some(action) = picker.games.load(&picker.view) {
                    let ticket = picker.view.ticket;
                    self.send(Command::Patch(PatchCommand::Act { ticket, action }));
                }
                moved
            }
            _ => false,
        }
    }

    pub(super) fn picker_input(&mut self, event: Action) {
        if self.remote_suspended() || !self.active {
            return;
        }
        let Some(mut picker) = self.picker.take() else {
            return;
        };
        if !matches!(event, Action::Gesture(..)) {
            picker.games.cancel();
        }
        let action = picker.event(self, event);
        let ticket = picker.view.ticket;
        self.picker = Some(picker);
        if let Some(action) = action {
            self.send(Command::Patch(PatchCommand::Act { ticket, action }));
        }
    }

    pub(super) fn render_picker(&mut self) {
        let Some(mut picker) = self.picker.take() else {
            return;
        };
        let games = picker.rows.picker.is_none();
        self.w.set_picker(true);
        self.w.set_picker_games(games);
        self.w.set_picker_title(picker.view.title.as_str().into());
        let mut labels = vec![picker.view.subtitle.as_str(), picker.view.note.as_str()];
        if let PatchContent::Games { query, .. } = &picker.view.content {
            if query.favorites {
                labels.push("仅看收藏");
            }
            labels.push(&query.text);
        }
        labels.retain(|s| !s.is_empty());
        let subtitle = labels.join("   ·   ");
        self.w.set_picker_subtitle(subtitle.into());
        if games {
            picker.games.render(self, &picker.view);
        } else {
            let data = self.render_panel(&mut picker.rows, true);
            self.w.set_picker_data(data);
        }
        sync_rows(self.w.get_picker_hints(), picker.hints(), |hints| {
            self.w.set_picker_hints(hints)
        });
        self.picker = Some(picker);
    }
}
