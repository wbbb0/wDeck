//! One feed shared by both sidebar hosts. Painting a page and accepting its
//! actions are separate capabilities. Only clear-all may use a superseded snapshot.
use super::*;

const HEADER: &str = "notices.open.";
const SNAPSHOTS: usize = 16;

struct Snapshot {
    revision: u64,
    cutoff: u64,
    painted_at: Option<Instant>,
    selected_at: Option<Instant>,
    clearable: bool,
}

#[derive(Default)]
pub(super) struct Feed {
    boundary: u64,
    presented: Option<u64>,
    cleared: HashSet<u64>,
    selected: Option<u64>,
    expanded: Option<u64>,
    promoted: Option<u64>,
    banner: u64,
    // Keep the original rows stationary. Later arrivals append below them
    // until the user explicitly asks to see the latest item.
    top: Option<u64>,
    cursor: Option<u64>,
    cursor_request: u64,
    epoch: u64,
    grants: VecDeque<Snapshot>,
}

impl Feed {
    fn last_paint(&self) -> Option<usize> {
        self.grants.iter().rposition(|s| s.painted_at.is_some())
    }

    fn is_new(&self, arrival: u64) -> bool {
        arrival > self.boundary && !self.cleared.contains(&arrival)
    }

    fn focus(&mut self, arrival: u64) {
        self.cursor = Some(arrival);
        self.cursor_request += 1;
    }

    pub(super) fn protects(&self, arrival: u64) -> bool {
        self.expanded == Some(arrival) || self.selected == Some(arrival)
    }

    pub(super) fn forget(&mut self, arrival: u64) {
        self.cleared.remove(&arrival);
        for slot in [
            &mut self.expanded,
            &mut self.selected,
            &mut self.promoted,
            &mut self.cursor,
        ] {
            if *slot == Some(arrival) {
                *slot = None;
            }
        }
    }
}

impl Notices {
    pub(crate) fn close_shelf(&mut self) {
        self.feed = Feed {
            boundary: self.feed.presented.unwrap_or(self.feed.boundary),
            ..Feed::default()
        };
    }

    pub(crate) fn revoke_feed(&mut self) {
        self.feed.grants.clear();
    }

    pub(crate) fn issued(&mut self, epoch: u64, revision: u64) {
        if self.feed.epoch != epoch {
            self.revoke_feed();
            self.feed.epoch = epoch;
        }
        let clearable = self.can_clear();
        if self.feed.grants.len() == SNAPSHOTS {
            // Keep the current paint even during a burst of undrawn updates.
            // Retired paints are bounded evidence for queued pad presses only.
            let evict = usize::from(self.feed.last_paint().unwrap_or(0) == 0);
            self.feed.grants.remove(evict);
        }
        self.feed.grants.push_back(Snapshot {
            revision,
            cutoff: self.serial,
            painted_at: None,
            selected_at: None,
            clearable,
        });
    }

    pub(crate) fn issued_here(&self, epoch: u64, revision: u64) -> bool {
        self.snapshot(epoch, revision).is_some()
    }

    fn snapshot(&self, epoch: u64, revision: u64) -> Option<usize> {
        if self.feed.epoch != epoch {
            return None;
        }
        let first = self.feed.last_paint().unwrap_or(0);
        self.feed
            .grants
            .iter()
            .enumerate()
            .skip(first)
            .find_map(|(index, s)| (s.revision == revision).then_some(index))
    }

    /// A newly issued page need not have been painted yet. A later paint
    /// supersedes earlier selection receipts, including on host handoff.
    pub(crate) fn presented(&mut self, epoch: u64, revision: u64, key: &str) -> bool {
        self.presented_at(epoch, revision, key, Instant::now())
    }

    pub(super) fn presented_at(
        &mut self,
        epoch: u64,
        revision: u64,
        key: &str,
        now: Instant,
    ) -> bool {
        let Some(index) = self.snapshot(epoch, revision) else {
            return false;
        };
        let cutoff = self.feed.grants[index].cutoff;
        let selected = if key.is_empty() {
            None
        } else {
            let Some(item) = key.strip_prefix(HEADER).and_then(|id| self.get(id)) else {
                return false;
            };
            if item.arrival > cutoff {
                return false;
            }
            Some(item.arrival)
        };
        // Y binds to the first paint. X additionally needs the same selection
        // throughout the wait, including when the cursor moves away and back.
        let snapshot = &mut self.feed.grants[index];
        if snapshot.painted_at.is_none() || self.feed.selected != selected {
            snapshot.selected_at = Some(now);
        }
        snapshot.painted_at.get_or_insert(now);
        self.feed.presented = Some(cutoff);
        self.feed.top.get_or_insert(cutoff);
        self.feed.selected = selected;
        // A replay or host migration must not start the entry animation again.
        self.feed.banner = 0;
        if let Some(arrival) = selected.filter(|&a| self.feed.is_new(a)) {
            self.feed.cleared.insert(arrival);
        }
        true
    }

    pub(crate) fn promote(&mut self, id: &str, generation: u64) -> bool {
        let Some(item) = self
            .get(id)
            .filter(|n| n.toast.generation == generation && n.active(self.owned()))
        else {
            return false;
        };
        let arrival = item.arrival;
        self.feed.promoted = Some(arrival);
        self.feed.banner = generation;
        self.feed.expanded = Some(arrival);
        self.feed.focus(arrival);
        true
    }

    fn expanded(&self) -> Option<&Notice> {
        let arrival = self.feed.expanded?;
        self.history.iter().find(|n| n.arrival == arrival)
    }

    pub(crate) fn expanded_task(&self) -> Option<&str> {
        match &self.expanded()?.source {
            Source::Task(task) => task.as_deref(),
            _ => None,
        }
    }

    fn can_clear(&self) -> bool {
        self.history.iter().any(|item| {
            !matches!(&item.source, Source::System(n)
            if n.clear_queued || n.pending.is_some_and(|request| request.remove))
        })
    }

    pub(crate) fn page(&self, task_live: bool) -> Page {
        let mut page = Page::new("notices", "通知").style(Style::Feed);
        // Identical captions may mask a change of native generation or keys.
        page.revision = self.serial;
        if self.history.is_empty() {
            return page.note("暂无通知");
        }
        let top = self.feed.top.unwrap_or(self.serial);
        let promoted = self.feed.promoted;
        let pinned = self.history.iter().filter(|n| Some(n.arrival) == promoted);
        let existing = self
            .history
            .iter()
            .rev()
            .filter(|n| n.arrival <= top && Some(n.arrival) != promoted);
        let later = self
            .history
            .iter()
            .filter(|n| n.arrival > top && Some(n.arrival) != promoted);
        for item in pinned.chain(existing).chain(later) {
            let mut field = Field::new(format!("{HEADER}{}", item.toast.id), &item.toast.title)
                .value(item.source_label())
                .note(concise_text(&item.toast.body, 52))
                .action();
            field.timestamp = item.received.clone();
            field.notice_new = self.feed.is_new(item.arrival);
            if self.feed.cursor == Some(item.arrival) {
                page.cursor.clone_from(&field.key);
                page.cursor_request = self.feed.cursor_request;
            }
            let expanded = self.feed.expanded == Some(item.arrival);
            if expanded {
                page.notice_expanded.clone_from(&field.key);
                if promoted == Some(item.arrival) && self.feed.banner == item.toast.generation {
                    page.notice_banner = self.feed.banner;
                }
            }
            page.push(field);
            if expanded {
                item.append_actions(&mut page, task_live, self.owned());
            }
        }
        page.push(
            Field::new("notices.dismiss", "消除")
                .action()
                .footer(Nav::X, Emphasis::Normal)
                .off(self.history.iter().all(Notice::pending)),
        );
        page.push(
            Field::new("notices.clear", "清除全部")
                .action()
                .footer(Nav::Y, Emphasis::Normal)
                .off(!self.can_clear()),
        );
        if self.history.len() > 1 {
            page.push(
                Field::new("notices.latest", "回到最新")
                    .action()
                    .footer(Nav::Lt, Emphasis::Normal),
            );
        }
        page
    }

    pub(crate) fn action(&mut self, original: u64, key: &str) -> Result<Effect> {
        ensure!(original == self.serial, "通知已更新");
        if key == "notices.latest" {
            let latest = self
                .history
                .back()
                .ok_or_else(|| anyhow!("暂无通知"))?
                .arrival;
            self.feed.promoted = None;
            self.feed.banner = 0;
            self.feed.top = Some(self.serial);
            self.feed.focus(latest);
            return Ok(Effect::List);
        }
        if let Some(id) = key.strip_prefix(HEADER) {
            let arrival = self
                .get(id)
                .ok_or_else(|| anyhow!("这条通知已不在历史中"))?
                .arrival;
            if self.feed.expanded != Some(arrival) {
                self.feed.expanded = Some(arrival);
                self.feed.banner = 0;
                self.feed.focus(arrival);
            }
            return Ok(Effect::List);
        }
        let index = self
            .history
            .iter()
            .position(|n| self.feed.expanded == Some(n.arrival))
            .ok_or_else(|| anyhow!("这条通知已不在历史中"))?;
        if key == "notices.gallery" {
            if let Source::Media(Some(id)) = &self.history[index].source {
                return Ok(Effect::Gallery(id.clone()));
            }
            return Ok(Effect::List);
        }
        if key == "notices.task" {
            let task = self
                .expanded_task()
                .ok_or_else(|| anyhow!("通知没有关联任务"))?;
            return Ok(Effect::Task(task.to_owned()));
        }
        ensure!(!self.history[index].pending(), "正在等待通知来源处理");
        if key == "notices.close" {
            self.dismiss(index)?;
        } else {
            let action = key
                .strip_prefix("notices.action.")
                .and_then(|s| s.parse::<usize>().ok())
                .ok_or_else(|| anyhow!("通知操作不可用"))?;
            if let Source::Download(buttons) = &self.history[index].source {
                ensure!(!self.history[index].closed, "下载操作已失效");
                let button = buttons
                    .get(action)
                    .ok_or_else(|| anyhow!("下载操作已失效"))?;
                return Ok(Effect::Download(button.clone()));
            }
            self.send_native(index, Some(action))?;
        }
        Ok(Effect::List)
    }

    fn current_paint(&self, epoch: u64) -> Option<&Snapshot> {
        self.feed.grants.back().filter(|s| {
            self.feed.epoch == epoch && s.painted_at.is_some() && s.cutoff == self.serial
        })
    }

    // Resolve a queued X only against the still-current painted projection.
    // Its selection time starts afresh even if a replacement reused the ID.
    pub(crate) fn dismiss_target(&self, epoch: u64, at: Instant) -> Option<(u64, String)> {
        let snapshot = self.current_paint(epoch)?;
        if at > Instant::now() || at < snapshot.selected_at? {
            return None;
        }
        let selected = self.feed.selected?;
        let item = self.history.iter().find(|n| n.arrival == selected)?;
        Some((snapshot.revision, format!("{HEADER}{}", item.toast.id)))
    }

    // X follows the selected card, which can differ from the expanded one.
    pub(crate) fn dismiss_selected(
        &mut self,
        epoch: u64,
        revision: u64,
        key: &str,
    ) -> Result<bool> {
        if self
            .current_paint(epoch)
            .is_none_or(|s| s.revision != revision)
        {
            return Ok(false);
        }
        let Some(id) = key.strip_prefix(HEADER) else {
            return Ok(false);
        };
        let Some(index) = self.history.iter().position(|item| {
            self.feed.selected == Some(item.arrival) && item.toast.id == id && !item.pending()
        }) else {
            return Ok(false);
        };
        self.dismiss(index)?;
        Ok(true)
    }

    fn dismiss(&mut self, index: usize) -> Result<()> {
        if self.history[index].live_native(self.owned()) {
            self.send_native(index, None)
        } else {
            self.remove(index);
            Ok(())
        }
    }

    /// Y is scoped to the last acknowledged paint at press time. Later native
    /// replacements need their own close, even when their public ID matches.
    pub(crate) fn clear_snapshot(&mut self, epoch: u64, source: Clear) -> bool {
        if self.feed.epoch != epoch {
            return false;
        }
        let target = match source {
            Clear::Ui(revision) => self.snapshot(epoch, revision),
            Clear::Pad(at) if at <= Instant::now() => self
                .feed
                .grants
                .iter()
                .rposition(|s| s.painted_at.is_some_and(|paint| paint <= at)),
            Clear::Pad(_) => None,
        };
        let Some(index) = target else { return false };
        let snapshot = &self.feed.grants[index];
        if snapshot.painted_at.is_none() || !snapshot.clearable {
            return false;
        }
        let cutoff = snapshot.cutoff;
        for old in self.feed.grants.iter_mut().take(index + 1) {
            old.clearable = false;
        }
        let owned = self.owned();
        for index in (0..self.history.len()).rev() {
            let item = &mut self.history[index];
            if item.arrival > cutoff {
                continue;
            }
            if let Source::System(n) = &mut item.source {
                if item.toast.generation > cutoff || n.pending.is_some_and(|p| p.remove) {
                    continue;
                }
                if n.pending.is_some() || (owned && !item.closed && n.active()) {
                    n.clear_queued = true;
                    continue;
                }
            }
            self.remove(index);
        }
        self.pump_clear();
        true
    }

    /// Pump bounded batches as acknowledgements arrive. Never block the
    /// session on the bridge or turn an in-flight action into a close result.
    pub(super) fn pump_clear(&mut self) {
        let mut pending = self
            .history
            .iter()
            .filter(|item| matches!(&item.source, Source::System(n) if n.pending.is_some()))
            .count();
        for index in (0..self.history.len()).rev() {
            if pending >= COMMAND_LIMIT {
                break;
            }
            let item = &self.history[index];
            if !matches!(&item.source, Source::System(n) if n.clear_queued && n.pending.is_none()) {
                continue;
            }
            if !item.live_native(self.owned()) {
                self.remove(index);
            } else if self.send_native(index, None).is_ok() {
                pending += 1;
            } else if let Source::System(n) = &mut self.history[index].source {
                n.clear_queued = false;
                n.error = Some("系统通知服务暂时无法移除此通知");
            }
        }
    }

    fn send_native(&mut self, index: usize, action: Option<usize>) -> Result<()> {
        let owned = self.owned();
        let item = &mut self.history[index];
        ensure!(item.live_native(owned), "来源已关闭此通知");
        let Source::System(native) = &mut item.source else {
            bail!("通知操作不可用")
        };
        let request = self
            .request
            .checked_add(1)
            .ok_or_else(|| anyhow!("通知操作不可用"))?;
        let mut command = json!({
            "command": if action.is_some() { "invoke" } else { "close" },
            "instance": native.instance, "id": native.id,
            "generation": native.generation, "request": request,
        });
        if let Some(index) = action {
            let selected = native
                .actions
                .get(index)
                .ok_or_else(|| anyhow!("通知操作不可用"))?;
            command["key"] = json!(selected.key);
        }
        self.bridge
            .as_ref()
            .ok_or_else(|| anyhow!("系统通知服务不可用"))?
            .send(command)?;
        self.request = request;
        native.clear_queued = false;
        native.pending = Some(Pending {
            request,
            remove: action.is_none(),
        });
        native.error = None;
        Ok(())
    }
}

impl Notice {
    fn pending(&self) -> bool {
        matches!(&self.source, Source::System(n) if n.pending.is_some() || n.clear_queued)
    }

    fn append_actions(&self, page: &mut Page, task_live: bool, owned: bool) {
        page.body.clone_from(&self.toast.body);
        let pending = self.pending();
        match &self.source {
            Source::Task(Some(task)) if task_live => {
                let label = match task.as_str() {
                    "home" => "查看游戏库",
                    "files" => "打开文件管理",
                    id if id.starts_with("import:") => "查看详情",
                    id if id.starts_with("save-sync:") => "存档管理",
                    _ => "查看任务",
                };
                page.push(Field::new("notices.task", label).jump());
            }
            Source::Media(target) => {
                page.notice_thumbnail.clone_from(&self.toast.thumbnail);
                page.push(
                    Field::new("notices.gallery", "在图库中查看")
                        .jump()
                        .off(target.is_none()),
                );
            }
            Source::Download(buttons) if !self.closed => {
                for (index, button) in buttons.iter().enumerate() {
                    let field = Field::new(format!("notices.action.{index}"), button.label());
                    let mut field = match button {
                        DownloadAction::Pause(_) => field.action(),
                        DownloadAction::Open
                        | DownloadAction::Firefox(_)
                        | DownloadAction::Browser(..)
                        | DownloadAction::Completed(_)
                        | DownloadAction::Details(_)
                        | DownloadAction::Locate(_) => field.jump(),
                    };
                    field.edit_generation = self.arrival;
                    page.push(field);
                }
            }
            Source::Local | Source::Task(_) | Source::Download(_) => {}
            Source::System(native) => {
                if let Some(error) = native.error {
                    page.error = error.to_owned();
                }
                if self.live_native(owned) {
                    for (index, action) in native.actions.iter().enumerate() {
                        let mut field =
                            Field::new(format!("notices.action.{index}"), &action.label)
                                .action()
                                .off(pending);
                        // Only the presentation version crosses IPC. The
                        // sender's action key remains in the bridge adapter.
                        field.edit_generation = native.action_generation;
                        page.push(field);
                    }
                }
            }
        }
        page.push(Field::new("notices.close", "消除").action().off(pending));
    }
}
