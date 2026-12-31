//! One gallery instance. Session owns media versions and file operations.
//! Selection, position, gestures and playback stay local to the UI process.
use std::time::{Duration, Instant};
use wdeck_protocol::*;
mod viewer;
use crate::tiles::Slots;
use viewer::Viewer;
use wdeck_ui::game_grid::{Selection, TileGrid};
use wdeck_ui::scroll::{Drag, Pan, Surface};
use wdeck_ui::slint::{self, ComponentHandle, Model};
use wdeck_ui::{Action, Context, MediaTile, OperationHint, Size, ViewerData};

struct Press {
    item: Option<(usize, String)>,
    touch: bool,
    pan: Pan,
    offset: f32,
}

impl Press {
    fn activate(
        &self,
        now: Instant,
        hit: Option<&(usize, String)>,
        marking: bool,
        previous: Option<&(String, Instant)>,
    ) -> Option<(usize, bool)> {
        let (index, id) = self
            .item
            .as_ref()
            .filter(|target| self.pan.tap(now) && hit == Some(*target))?;
        let double = previous.is_some_and(|(old, at)| {
            old == id && now.duration_since(*at) < Duration::from_millis(400)
        });
        Some((*index, self.touch || marking || double))
    }
}

#[derive(Clone, Copy)]
enum Pending {
    Window,
    View,
    Freeze,
    Back,
    Closing,
    Other,
}

#[derive(Default)]
pub(super) struct Gallery {
    pub task: String,
    grid: TileGrid,
    resume: Option<Position>,
    view: Box<GalleryWindow>,
    revision: u64,
    serial: u64,
    pending: Option<Pending>,
    selection: Option<Selection>,
    press: Option<Press>,
    last: Option<(String, Instant)>,
    viewer: Viewer,
    offered: Option<String>,
    adjacent: Option<usize>,
    share: wdeck_ui::share::Share,
}

// The session drops the listing during revalidation. Retain only a local
// position, never an item, selection, thumbnail or viewer grant.
struct Position {
    id: String,
    index: usize,
    scroll: f32,
}

fn item(window: &GalleryWindow, index: usize) -> Option<&GalleryItem> {
    window.items.get(index.checked_sub(window.start)?)
}

fn anchor(old: &GalleryWindow, new: &GalleryWindow, index: usize) -> usize {
    new.cursor
        .or_else(|| {
            [Some(index), index.checked_add(1), index.checked_sub(1)]
                .into_iter()
                .flatten()
                .find_map(|i| {
                    let previous = item(old, i)?;
                    let offset = new.items.iter().position(|v| v.id == previous.id)?;
                    Some(new.start + offset)
                })
        })
        .unwrap_or(index)
        .min(new.total.saturating_sub(1))
}

impl Gallery {
    pub fn new(task: &str) -> Self {
        Self {
            task: task.into(),
            ..Self::default()
        }
    }

    fn interrupt(&mut self) {
        self.press = None;
        self.last = None;
        self.viewer.pause();
    }

    pub fn detach(&mut self, c: &mut Context) {
        self.share.close(c);
        self.interrupt();
        self.viewer.release(c);
        self.pending = None;
        self.adjacent = None;
        self.offered = None;
        self.revision = 0;
        c.w.set_gallery(false);
        c.w.set_gallery_items(Default::default());
        c.w.set_painted_gallery(Default::default());
    }

    pub fn finish(&mut self, c: &mut Context, committed: bool) {
        if !committed {
            self.detach(c);
        } else {
            // No local navigation, playback or reads while the new frame
            // is only staged. Resume once the session accepts that frame.
            slint::Timer::single_shot(Duration::ZERO, wdeck_ui::request_render);
        }
    }

    pub fn receive(&mut self, c: &mut Context) {
        let Some(panel) = &c.remote else { return };
        if panel.page.dialog() {
            self.interrupt();
        }
        if self.revision != panel.page.revision {
            self.press = None;
            self.last = None;
            self.viewer.cancel_gesture();
        }
        let resuming = self.revision == 0 || c.staging_management();
        self.revision = panel.page.revision;
        let Some(next) = panel.page.gallery.as_ref() else {
            return;
        };
        self.serial = self.serial.max(next.serial);
        let pending = self.pending.take();
        let same_snapshot = next.snapshot == self.view.snapshot;
        let back = same_snapshot
            && !panel.page.dialog()
            && !next.busy
            && next.locate.is_none()
            && (matches!(pending, Some(Pending::Back))
                // The worker can finish opening before CloseView reaches Session.
                || matches!(pending, Some(Pending::Closing)) && self.view.opening.as_ref().is_some_and(|id| next.viewer.as_ref().is_some_and(|grant| grant.id == *id)));
        if next.snapshot != self.view.snapshot
            || next.total != self.view.total
            || next.cursor.is_some()
        {
            c.w.set_painted_gallery(Default::default());
            self.press = None;
            self.last = None;
            if resuming && next.total == 0 && self.view.total != 0 {
                self.resume = item(&self.view, self.grid.index).map(|entry| Position {
                    id: entry.id.clone(),
                    index: self.grid.index,
                    scroll: self.grid.scroll,
                });
            }
            if next.cursor.is_some() || next.locate.is_some() {
                self.resume = None;
            }
            let focus = if let Some(position) = &self.resume {
                if let Some(offset) = next.items.iter().position(|entry| entry.id == position.id) {
                    self.grid.scroll = position.scroll;
                    self.resume = None;
                    next.start + offset
                } else {
                    // The previous item may now lie outside this window. Wait
                    // for Session to resolve the ID in the full new snapshot.
                    next.start
                }
            } else {
                anchor(&self.view, next, self.grid.index)
            };
            self.grid.focus(next.total, focus);
            self.adjacent = None;
        }
        // A Window request may move the page without changing the displayed
        // item. Commit navigation only for the ID authorized by Session.
        let displayed = next
            .opening
            .as_ref()
            .or_else(|| next.viewer.as_ref().map(|grant| &grant.id));
        if let Some(offset) =
            displayed.and_then(|id| next.items.iter().position(|media| media.id == *id))
        {
            self.grid.focus(next.total, next.start + offset);
        }
        // A select-all bit belongs to exactly one frozen order. A rejected
        // or superseded Freeze must not leave the client in the wrong mode.
        if !next.frozen {
            self.selection = None;
        } else if let Some(left) = &next.failed {
            self.selection = Some(Selection {
                all: left.all,
                exceptions: left.exceptions.iter().cloned().collect(),
            });
        } else if next.snapshot != self.view.snapshot || self.selection.is_none() {
            self.selection = Some(Selection::default());
        }
        if next.locate != self.view.locate {
            if self.offered.take().is_some() {
                c.local = None;
            }
            self.interrupt();
        }
        if self.view.viewer != next.viewer || self.view.opening != next.opening {
            self.viewer.release(c);
            self.viewer.reset();
            c.w.set_painted_gallery(Default::default());
            self.last = None;
            self.press = None;
        }
        self.view = next.clone();
        if back {
            if self.view.viewer.is_some() || self.view.opening.is_some() {
                self.send(c, GalleryAction::CloseView);
            } else if self.view.frozen {
                self.send(c, GalleryAction::Freeze(false));
            }
        }
    }

    fn send(&mut self, c: &mut Context, action: GalleryAction) {
        if !c.active || c.staging_management() || self.revision == 0 || self.task != c.task {
            return;
        }
        self.serial = self.serial.saturating_add(1);
        self.pending = Some(match action {
            GalleryAction::Window(_) => Pending::Window,
            GalleryAction::View(_) => Pending::View,
            GalleryAction::Freeze(true) => Pending::Freeze,
            GalleryAction::CloseView => Pending::Closing,
            _ => Pending::Other,
        });
        c.send(Command::Gallery(GalleryCommand {
            revision: self.revision,
            snapshot: self.view.snapshot,
            serial: self.serial,
            action,
        }));
    }

    fn locate(&mut self, c: &mut Context) {
        let Some(target) = &self.view.locate else {
            return;
        };
        if self.offered.is_some() || self.view.busy {
            return;
        }
        self.offered = Some(target.clone());
        if self.selection.is_some() || c.remote.as_ref().is_some_and(|p| p.page.dialog()) {
            self.interrupt();
            let mut page = Page::new("gallery.locate", "退出当前操作并查看截图？")
                .style(Style::Confirm)
                .fields([
                    Field::new("stay", "取消").cancel(),
                    Field::new("locate", "退出并查看").confirm(Emphasis::Primary),
                ]);
            page.cursor = "stay".into();
            c.show(page);
        } else {
            self.send(c, GalleryAction::Locate(true));
        }
    }

    fn window(&mut self, c: &mut Context) {
        if self.pending.is_some()
            || self.press.is_some()
            || self.view.total == 0
            || self.view.busy
            || self.view.opening.is_some()
        {
            return;
        }
        if let Some(position) = &self.resume {
            self.send(
                c,
                GalleryAction::Restore {
                    id: position.id.clone(),
                    index: position.index,
                },
            );
            return;
        }
        if let Some(index) = self.adjacent.take() {
            if let Some(target) = item(&self.view, index) {
                self.send(c, GalleryAction::View(target.id.clone()));
            }
            return;
        }
        let range = self.grid.window(self.view.total);
        if item(&self.view, range.start).is_none()
            || item(&self.view, range.end.saturating_sub(1)).is_none()
        {
            self.send(c, GalleryAction::Window(range.start + range.len() / 2));
        }
    }

    fn select(&mut self, c: &mut Context, enter: bool) {
        let Some(current) = item(&self.view, self.grid.index) else {
            return;
        };
        if let Some(selected) = &mut self.selection {
            selected.toggle(&current.id);
        } else if enter {
            let mut selected = Selection::default();
            selected.toggle(&current.id);
            self.selection = Some(selected);
            self.send(c, GalleryAction::Freeze(true));
        } else {
            self.send(c, GalleryAction::View(current.id.clone()));
        }
    }

    fn share(&mut self, c: &mut Context) {
        if self.pending.is_some() || self.view.busy || self.view.snapshot == 0 {
            return;
        }
        let selection = if let Some(grant) = &self.view.viewer {
            GallerySelection {
                all: false,
                exceptions: vec![grant.id.clone()],
            }
        } else if let Some(selected) = &self.selection {
            if selected.count(self.view.total) == 0 {
                return;
            }
            if selected
                .exceptions
                .iter()
                .map(|id| id.len() + 3)
                .sum::<usize>()
                > REQUEST_LIMIT - 1024
            {
                c.message("选择项过多，请分批下载");
                return;
            }
            GallerySelection {
                all: selected.all,
                exceptions: selected.exceptions.iter().cloned().collect(),
            }
        } else {
            return;
        };
        self.interrupt();
        self.share
            .gallery(c, self.revision, self.view.snapshot, selection);
    }

    fn trash(&mut self, c: &mut Context) {
        let selection = if let Some(selected) = &self.selection {
            let count = selected.count(self.view.total);
            if count == 0 {
                return;
            }
            if count > GALLERY_BATCH_LIMIT {
                c.message(&format!(
                    "一次最多回收 {GALLERY_BATCH_LIMIT} 项，请分批选择"
                ));
                return;
            }
            // Keep commands within the framing limit even for long IDs. The
            // server independently checks undo capacity for the actual batch.
            if selected
                .exceptions
                .iter()
                .map(|v| v.len() + 3)
                .sum::<usize>()
                > REQUEST_LIMIT - 1024
            {
                c.message("选择项过多，请分批移入回收站");
                return;
            }
            GallerySelection {
                all: selected.all,
                exceptions: selected.exceptions.iter().cloned().collect(),
            }
        } else if let Some(current) = item(&self.view, self.grid.index) {
            GallerySelection {
                all: false,
                exceptions: vec![current.id.clone()],
            }
        } else {
            return;
        };
        self.send(c, GalleryAction::Trash(selection));
    }

    fn hit(&self, c: &Context, x: f32, y: f32) -> Option<(usize, String)> {
        let (index, slot) = self
            .grid
            .hit(self.view.total, &c.w.get_painted_gallery(), x, y)?;
        let media = item(&self.view, index)?;
        let tile = c.w.get_gallery_items().row_data(slot)?;
        (tile.index == index as i32 && !media.id.is_empty() && tile.id == media.id.as_str())
            .then(|| (index, media.id.clone()))
    }

    fn gesture(&mut self, c: &mut Context, op: &str, x: f32, y: f32) {
        match op {
            "down" | "brake" => {
                let item = (op == "down").then(|| self.hit(c, x, y)).flatten();
                if item.is_none() {
                    self.last = None;
                }
                self.press = Some(Press {
                    item,
                    touch: c.w.get_gallery_touch(),
                    pan: Pan::new(x, y),
                    offset: self.grid.scroll * self.grid.line(),
                });
            }
            "move" | "up" => {
                let Some(mut press) = self.press.take() else {
                    return;
                };
                let now = Instant::now();
                if let Some(drag) = press.pan.update(x, y) {
                    self.last = None;
                    press.item = None;
                    if let Drag::Vertical(delta) = drag {
                        self.grid.drag_to(self.view.total, press.offset + delta);
                        self.grid.follow(self.view.total);
                        if op == "up" {
                            c.start_scroll(Surface::LibraryGrid, press.pan.velocity(now));
                        }
                    }
                }
                if op == "move" {
                    self.press = Some(press);
                    return;
                }
                let previous = self.last.take();
                let hit = self.hit(c, x, y);
                let Some((index, activate)) = press.activate(
                    now,
                    hit.as_ref(),
                    self.selection.is_some(),
                    previous.as_ref(),
                ) else {
                    return;
                };
                self.grid.focus(self.view.total, index);
                if activate {
                    self.select(c, false);
                } else {
                    self.last = hit.map(|(_, id)| (id, now));
                }
            }
            "context" => {
                self.press = None;
                self.last = None;
                if let Some((index, _)) = self.hit(c, x, y) {
                    self.grid.focus(self.view.total, index);
                    self.trash(c);
                }
            }
            _ => self.interrupt(),
        }
    }

    pub fn scroll(&mut self, surface: Surface, delta: f32) -> bool {
        surface == Surface::LibraryGrid
            && self.view.viewer.is_none()
            && self.view.opening.is_none()
            && matches!(self.pending, None | Some(Pending::Window))
            && self.grid.scroll_by(self.view.total, delta)
    }

    fn adjacent(&mut self, c: &mut Context, forward: bool) {
        let index = self.grid.index;
        let Some(next) = (if forward {
            index.checked_add(1)
        } else {
            index.checked_sub(1)
        })
        .filter(|i| *i < self.view.total) else {
            return;
        };
        if self.view.viewer.is_none() {
            self.grid.focus(self.view.total, next);
            return;
        }
        self.viewer.pause();
        if let Some(media) = item(&self.view, next) {
            self.send(c, GalleryAction::View(media.id.clone()));
        } else {
            self.adjacent = Some(next);
            self.send(c, GalleryAction::Window(next));
        }
    }

    pub fn handle(&mut self, c: &mut Context, event: Action) {
        if self.task != c.task {
            return;
        }
        if matches!(&event, Action::Receive(Event::SuspendPage { .. })) {
            self.share.close(c);
        }
        if self.share.handle(c, &event) {
            return;
        }
        match event {
            Action::Receive(Event::Activation { .. }) | Action::WindowBlur => {
                self.interrupt();
                self.pending = None;
                self.adjacent = None;
                if !c.active {
                    c.w.invoke_show_message("".into());
                    if !c.w.get_scene_visible() {
                        self.viewer.release(c);
                    }
                }
                return;
            }
            Action::Receive(Event::SuspendPage { .. }) => {
                self.interrupt();
                self.pending = None;
                self.adjacent = None;
                self.revision = 0;
                self.viewer.release(c);
                c.w.invoke_show_message("".into());
                return;
            }
            Action::Receive(Event::GalleryThumb {
                snapshot,
                id,
                thumbnail,
                duration_ms,
                error,
            }) => {
                if snapshot == self.view.snapshot {
                    if let Some(media) = self.view.items.iter_mut().find(|media| media.id == id) {
                        media.thumbnail = thumbnail;
                        media.duration_ms = duration_ms;
                        media.error = error;
                    }
                }
                return;
            }
            Action::Receive(_) | Action::Render => return,
            Action::Resize => {
                self.interrupt();
                c.w.set_painted_gallery(Default::default());
                return;
            }
            Action::Change(ref key, _) if self.offered.is_some() => {
                let accept = key == "locate";
                self.send(c, GalleryAction::Locate(accept));
                return;
            }
            Action::Dismiss if self.offered.is_some() => {
                self.send(c, GalleryAction::Locate(false));
                return;
            }
            _ => {}
        }
        if let Some(pending) = self.pending {
            // Opening and freezing both create a new page revision. A quick
            // Back closes that operation on its reply, never the parent page.
            if matches!(event, Action::Nav(Nav::B)) {
                if matches!(pending, Pending::View | Pending::Freeze)
                    || matches!(pending, Pending::Window)
                        && (self.view.viewer.is_some() || self.view.frozen)
                {
                    self.adjacent = None;
                    self.pending = Some(Pending::Back);
                } else if matches!(pending, Pending::Window) {
                    c.send(Command::Back);
                }
                return;
            }
            if !matches!(pending, Pending::Window)
                || self.view.viewer.is_some()
                || !matches!(
                    event,
                    Action::Wheel(..)
                        | Action::Nav(
                            Nav::Left | Nav::Right | Nav::Up | Nav::Down | Nav::Lt | Nav::Rt
                        )
                )
            {
                return;
            }
        }
        if self.resume.is_some() && self.view.total > 0 {
            return;
        }
        if self.view.busy {
            if matches!(event, Action::Nav(Nav::B)) {
                self.send(c, GalleryAction::CancelTrash);
            }
            return;
        }
        if self.view.locate.is_some() {
            return;
        }
        if self.view.opening.is_some() {
            if matches!(event, Action::Nav(Nav::B)) {
                self.send(c, GalleryAction::CloseView);
            }
            return;
        }
        if !matches!(event, Action::Gesture(..)) {
            self.press = None;
            self.last = None;
        }
        match event {
            Action::Custom(s) if s == "GalleryPrevious" || s == "GalleryNext" => {
                self.adjacent(c, s == "GalleryNext")
            }
            Action::Nav(Nav::B) if self.view.viewer.is_some() => {
                self.viewer.release(c);
                self.adjacent = None;
                self.send(c, GalleryAction::CloseView);
            }
            Action::Nav(Nav::B) if self.selection.take().is_some() => {
                self.send(c, GalleryAction::Freeze(false))
            }
            Action::Nav(Nav::B) => c.send(Command::Back),
            Action::Nav(Nav::Lb) if self.view.viewer.is_none() && self.selection.is_some() => {
                self.share(c)
            }
            Action::Nav(Nav::Y) if self.view.viewer.is_some() => self.share(c),
            Action::Nav(Nav::Y) if self.view.viewer.is_none() => self.trash(c),
            Action::Nav(nav @ (Nav::Lb | Nav::Rb)) if self.view.viewer.is_some() => {
                self.adjacent(c, nav == Nav::Rb)
            }
            event if self.view.viewer.is_some() => self.viewer.handle(c, event),
            Action::Nav(nav @ (Nav::A | Nav::X)) => self.select(c, nav == Nav::X),
            Action::Nav(Nav::Rb) => {
                if let Some(selected) = &mut self.selection {
                    selected.toggle_all(self.view.total);
                }
            }
            Action::Nav(Nav::Lt) => self.grid.focus(self.view.total, 0),
            Action::Nav(nav) => {
                self.grid.navigate(self.view.total, nav);
                self.grid.reveal(self.view.total);
            }
            Action::Wheel(_, dy) => self.grid.wheel(self.view.total, dy),
            Action::Gesture(op, x, y) => self.gesture(c, &op, x, y),
            _ => {}
        }
    }

    pub fn render(&mut self, c: &mut Context) {
        if self.task != c.task || c.remote.is_none() || self.revision == 0 {
            return;
        }
        let total = self.view.total;
        if self.grid.resize_media(c.w.get_view_w(), c.w.get_view_h()) {
            self.grid.focus(total, self.grid.index);
        }
        c.w.set_gallery(true);
        let dialog = c.remote.as_ref().is_some_and(|p| p.page.dialog());
        let active = c.active && !c.staging_management();
        if active && !self.share.active() {
            self.locate(c);
            if !dialog && self.view.locate.is_none() {
                self.window(c);
            }
        }
        let modal = dialog || c.local.is_some() || self.share.active();
        if self.view.opening.is_some() {
            c.w.set_viewer(ViewerData {
                open: true,
                message: "正在读取…".into(),
                ..Default::default()
            });
            c.set_base_hints(&[(Nav::B, "返回")]);
            return;
        }
        if let Some(grant) = &self.view.viewer {
            self.viewer.render(
                c,
                grant,
                active && !modal && self.pending.is_none() && !self.view.busy,
            );
            self.share.render(c);
            return;
        }
        let current = item(&self.view, self.grid.index);
        let selected = self.selection.as_ref();
        let count = selected.map_or(0, |set| set.count(total));
        let title = if selected.is_some() {
            format!("截图库   已选 {count} / {total}")
        } else {
            "截图库".to_owned()
        };
        c.w.set_gallery_title(title.into());
        c.w.set_gallery_marking(selected.is_some());
        let detail = if !self.view.note.is_empty() {
            self.view.note.clone()
        } else if let Some(media) = current {
            let label = if media.error.is_empty() {
                &media.time
            } else {
                &media.error
            };
            format!("{}    {}", media.title, label)
        } else {
            String::new()
        };
        c.w.set_gallery_detail(detail.into());
        c.w.set_gallery_note(self.view.note.as_str().into());
        let range = self.grid.window(total);
        c.w.set_library_grid_first(range.start as i32);
        c.w.set_columns(self.grid.cols() as i32);
        c.w.set_count(total as i32);
        c.w.set_current(self.grid.index as i32);
        c.w.set_scroll(self.grid.scroll);
        c.w.set_dragging(self.press.is_some() || c.scrolling(Surface::LibraryGrid));
        let w = c.w.clone_strong();
        Slots::Grid.sync(
            w.get_gallery_items(),
            range,
            |index, old| {
                let mut tile = MediaTile {
                    index: index as i32,
                    ..Default::default()
                };
                if let Some(media) = item(&self.view, index) {
                    let checked = selected.is_some_and(|set| set.contains(&media.id));
                    let pix = c.image(&media.thumbnail, Size::Thumbnail);
                    if old.is_some_and(|v| {
                        v.index == index as i32
                            && v.id == media.id.as_str()
                            && v.checked == checked
                            && v.pix == pix
                            && v.title == media.title.as_str()
                            && v.video == media.video
                            && v.problem == media.error.as_str()
                            && (!media.video || v.duration.is_empty() == (media.duration_ms == 0))
                    }) {
                        return None;
                    }
                    tile.id = media.id.as_str().into();
                    tile.checked = checked;
                    tile.title = media.title.as_str().into();
                    tile.pix = pix;
                    tile.video = media.video;
                    if media.video && media.duration_ms > 0 {
                        tile.duration = timestamp(media.duration_ms).into();
                    }
                    tile.problem = media.error.as_str().into();
                }
                Some(tile)
            },
            |items| w.set_gallery_items(items),
        );
        if modal {
            self.share.render(c);
            return;
        }
        let checked = current.is_some_and(|v| selected.is_some_and(|set| set.contains(&v.id)));
        let mut actions = vec![OperationHint::new(
            Nav::B,
            if self.view.busy {
                "取消"
            } else if selected.is_some() {
                "退出多选"
            } else {
                "返回"
            },
        )];
        if !self.view.busy && total != 0 {
            if selected.is_some() {
                let mut share = OperationHint::new(Nav::Lb, "扫码下载");
                share.disabled = count == 0;
                actions.push(share);
                actions.push(OperationHint::new(
                    Nav::Rb,
                    if count == total { "清空" } else { "全选" },
                ));
            } else {
                actions.push(OperationHint::new(Nav::X, "多选"));
            }
            let mut trash = OperationHint::new(Nav::Y, "移入回收站");
            trash.emphasis = Emphasis::Danger;
            trash.disabled = if selected.is_some() {
                count == 0
            } else {
                current.is_none()
            };
            actions.push(trash);
            actions.push(OperationHint::new(
                Nav::A,
                if checked {
                    "取消选择"
                } else if selected.is_some() {
                    "选择"
                } else {
                    "查看"
                },
            ));
        }
        wdeck_ui::operation_hints(&c.w, actions);
        self.share.render(c);
    }
}

fn timestamp(ms: u64) -> String {
    let seconds = ms / 1000;
    if seconds >= 3600 {
        format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            (seconds / 60) % 60,
            seconds % 60
        )
    } else {
        format!("{:02}:{:02}", seconds / 60, seconds % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(start: usize, ids: &[&str]) -> GalleryWindow {
        GalleryWindow {
            start,
            total: start + ids.len(),
            items: ids
                .iter()
                .map(|id| GalleryItem {
                    id: (*id).into(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn removal_anchors_by_id_then_next_then_previous() {
        let current = window(12, &["a", "b", "c"]);
        assert_eq!(anchor(&current, &window(10, &["x", "a", "b", "c"]), 13), 12);
        assert_eq!(anchor(&current, &window(9, &["a", "c"]), 13), 10);
        assert_eq!(anchor(&current, &window(9, &["a"]), 13), 9);
        assert_eq!(anchor(&current, &window(0, &[]), 13), 0);
    }

    #[test]
    fn touch_opens_once_but_drag_braking_and_reused_tiles_never_select() {
        let now = Instant::now();
        let item = (2, "image-2".to_owned());
        let mut press = Press {
            item: Some(item.clone()),
            touch: true,
            pan: Pan::new_at(18., 32., now),
            offset: 0.,
        };
        assert_eq!(
            press.activate(now, Some(&item), false, None),
            Some((2, true))
        );
        press.touch = false;
        assert_eq!(
            press.activate(now, Some(&item), false, None),
            Some((2, false))
        );
        assert_eq!(
            press.activate(now, Some(&item), false, Some(&(item.1.clone(), now))),
            Some((2, true))
        );
        assert_eq!(
            press.activate(now, Some(&item), true, None),
            Some((2, true))
        );
        assert_eq!(
            press.activate(now, Some(&(2, "new".into())), true, None),
            None
        );
        press.pan.update_at(18., 62., now);
        press.pan.update_at(18., 32., now);
        assert_eq!(press.activate(now, Some(&item), true, None), None);
        press.item = None;
        press.pan = Pan::new_at(18., 32., now);
        assert_eq!(press.activate(now, Some(&item), true, None), None);
    }

    #[test]
    fn video_time_includes_hours_only_when_needed() {
        assert_eq!(timestamp(999), "00:00");
        assert_eq!(timestamp(81_700), "01:21");
        assert_eq!(timestamp(3_601_000), "1:00:01");
    }
}
