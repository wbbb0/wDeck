//! Gallery projections and authorization belong to this management instance.
use super::*;
use crossbeam_channel::{bounded, Receiver, Sender};
use std::{
    fs::File,
    os::unix::{fs::MetadataExt, io::AsRawFd},
    sync::Arc,
};
use wdeck_storage::{
    media::{Entry, Kind, Library, MAX_BATCH},
    Cancellation,
};

mod worker;
use worker::Signal as WatchEvent;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    Checking,
    Live,
    Static,
    Failed(&'static str),
}

const ROOT_CHANGED: &str = "媒体目录已变化";
const SCAN_FAILED: &str = "无法读取图库";

pub(crate) fn shared_thumbnail(e: &Entry, c: &Cancellation) -> Result<Vec<u8>> {
    let temp = tempfile::tempdir()?;
    let path = worker::thumbnail(e, &temp, c)
        .image
        .context("thumbnail unavailable")?;
    c.check()?;
    Ok(std::fs::read(&path)?)
}
pub(crate) fn verify_upload(
    f: &File,
    format: wdeck_share::MediaType,
    c: &Cancellation,
) -> Result<()> {
    use wdeck_share::MediaType;
    c.check()?;
    match format {
        MediaType::Mp4 => {
            wdeck_video::probe(f, &|| c.is_cancelled())?;
        }
        MediaType::Jpeg => {
            worker::decode(f, Some(image::ImageFormat::Jpeg))?;
        }
        MediaType::Png => {
            worker::decode(f, Some(image::ImageFormat::Png))?;
        }
    }
    c.check()?;
    Ok(())
}

const HALF: usize = 48;
const CAP: usize = 192;
const _: () = assert!(GALLERY_BATCH_LIMIT == MAX_BATCH);
#[derive(Clone, Copy, serde::Serialize, serde::Deserialize, Debug, PartialEq)]
struct Options {
    jpeg: bool,
    quality: u8,
}
impl Options {
    fn load(db: &rusqlite::Connection) -> Result<Self> {
        Ok(db::preference::<Self>(db, "capture")?
            .filter(|c| (1..=100).contains(&c.quality))
            .unwrap_or(Self {
                jpeg: false,
                quality: 100,
            }))
    }
    fn change(self, key: &str, value: &str) -> Option<Self> {
        match (key, value) {
            ("capture.format", "0" | "1") => Some(Self {
                jpeg: value == "1",
                ..self
            }),
            ("capture.quality", v) if self.jpeg => Some(Self {
                quality: v.parse::<u8>().ok().filter(|q| (1..=100).contains(q))?,
                ..self
            }),
            _ => None,
        }
    }
}
pub(crate) struct State {
    options: Options,
    library: Library,
    access: Access,
    watch_id: u64,
    cache: Arc<tempfile::TempDir>,
    pub(crate) reports: Receiver<Report>,
    send: Sender<Report>,
    scan: Option<Cancellation>,
    scan_id: u64,
    work: Option<Cancellation>,
    registrar: worker::Registrar,
    listener: Option<worker::Watch>,
    listing: Arc<Vec<Entry>>,
    thumbs: VecDeque<(Entry, Thumb)>,
    pending: VecDeque<Entry>,
    notify: VecDeque<Entry>,
    notice_public: bool,
    notice_pending: bool,
    snapshot: u64,
    serial: u64,
    center: usize,
    locate: Option<String>,
    jump: Option<usize>,
    confirm: Option<Review>,
    frozen: bool,
    failed: Option<GallerySelection>,
    batch: Option<HashSet<String>>,
    viewer: Option<(File, GalleryViewer)>,
    viewing: Option<String>,
    message: String,
    visible: bool,
    dirty: bool,
    progress: Option<String>,
}
struct Review {
    items: Vec<Entry>,
    note: String,
    allowed: bool,
}
#[derive(Default)]
pub(crate) struct Thumb {
    image: Option<tempfile::TempPath>,
    duration: u64,
    problem: String,
}
impl Thumb {
    fn path(&self) -> String {
        self.image
            .as_ref()
            .map_or_else(String::new, |p| p.to_string_lossy().into_owned())
    }
}
pub(crate) enum Report {
    List(u64, Result<Vec<Entry>, &'static str>),
    Watch(u64, WatchEvent),
    Thumb(Box<Entry>, Thumb),
    Open(Box<Entry>, Result<(File, GalleryViewer)>),
}
fn pictures(paths: &Paths) -> PathBuf {
    if crate::enabled("WDECK_TRIAL") {
        return paths.data.with_file_name("Pictures").join("wDeck");
    }
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| paths.home.join(".config"));
    let configured = fs::read_to_string(config.join("user-dirs.dirs"))
        .ok()
        .and_then(|s| {
            s.lines().find_map(|l| {
                let v = l
                    .trim()
                    .strip_prefix("XDG_PICTURES_DIR=\"")?
                    .strip_suffix('"')?;
                let dir = v
                    .strip_prefix("$HOME/")
                    .map_or_else(|| PathBuf::from(v), |p| paths.home.join(p));
                (dir.is_absolute()
                    && dir != paths.home
                    && !dir.starts_with(&paths.data)
                    && !dir
                        .components()
                        .any(|c| c == std::path::Component::ParentDir))
                .then_some(dir)
            })
        });
    configured
        .unwrap_or_else(|| paths.home.join("Pictures"))
        .join("wDeck")
}
impl State {
    pub(crate) fn new(paths: &Paths, db: &rusqlite::Connection) -> Result<Self> {
        let root = pictures(paths);
        let library = Library::new(root, paths.data.clone());
        let (send, reports) = bounded(12);
        Ok(Self {
            library,
            access: Access::Checking,
            watch_id: 0,
            options: Options::load(db)?,
            cache: Arc::new(
                tempfile::Builder::new()
                    .prefix("gallery-")
                    .tempdir_in(&paths.runtime)?,
            ),
            send,
            reports,
            scan: None,
            scan_id: 0,
            work: None,
            registrar: worker::Registrar::default(),
            listener: None,
            listing: Arc::default(),
            thumbs: VecDeque::new(),
            pending: VecDeque::new(),
            notify: VecDeque::new(),
            notice_public: false,
            notice_pending: false,
            snapshot: 1,
            serial: 0,
            center: 0,
            locate: None,
            jump: None,
            confirm: None,
            frozen: false,
            failed: None,
            batch: None,
            viewer: None,
            viewing: None,
            message: String::new(),
            visible: false,
            dirty: true,
            progress: None,
        })
    }
    pub(super) fn close(&mut self) {
        self.pause();
        self.batch = None;
        self.progress = None;
        self.locate = None;
        self.serial = 0;
        self.center = 0;
        self.message.clear();
    }

    pub(crate) fn can_share(&self) -> bool {
        self.visible && self.access == Access::Live
    }

    fn can_browse(&self) -> bool {
        self.visible && matches!(self.access, Access::Live | Access::Static)
    }

    fn activate(&mut self) {
        self.visible = true;
        self.dirty = true;
        self.watch_id += 1;
        self.listener = self
            .registrar
            .start(self.library.clone(), self.watch_id, self.send.clone())
            .ok();
        self.access = if self.listener.is_some() {
            Access::Checking
        } else {
            Access::Static
        };
    }

    fn pause(&mut self) {
        self.visible = false;
        self.listener = None;
        self.access = Access::Checking;
        self.dirty = true;
        // Keep each worker's slot until its terminal reply, even across a quick
        // re-entry. A cancelled reply can never consume a newer job's slot.
        for token in [&self.scan, &self.work].into_iter().flatten() {
            token.cancel();
        }
        self.pending.clear();
        self.viewing = None;
        self.viewer = None;
        self.confirm = None;
        self.failed = None;
        self.frozen = false;
        self.jump = None;
        self.listing = Arc::default();
        self.snapshot += 1;
        self.thumbs
            .retain(|(e, _)| self.notify.iter().any(|n| n.matches(e)));
    }

    fn bounds(&self) -> std::ops::Range<usize> {
        let start = self
            .center
            .saturating_sub(HALF)
            .min(self.listing.len().saturating_sub(HALF * 2));
        start..(start + HALF * 2).min(self.listing.len())
    }
    fn thumb(&self, e: &Entry) -> Option<&Thumb> {
        self.thumbs
            .iter()
            .rev()
            .find(|(entry, _)| entry.matches(e))
            .map(|(_, t)| t)
    }
    fn fill(&mut self) {
        self.pending.clear();
        if !self.visible {
            return;
        }
        for e in &self.listing[self.bounds()] {
            if self.thumb(e).is_none() {
                self.pending.push_back(e.clone());
            }
        }
    }
    fn next_thumbnail(&mut self) -> Option<Entry> {
        if self.notice_pending {
            if let Some(e) = self.notify.iter().find(|e| self.thumb(e).is_none()) {
                return Some(e.clone());
            }
            self.notice_pending = false;
        }
        while let Some(e) = self.pending.pop_front() {
            if self.thumb(&e).is_none() {
                return Some(e);
            }
        }
        None
    }
    fn selection(&self, sel: GallerySelection) -> Review {
        let except: HashSet<_> = sel.exceptions.into_iter().collect();
        let mut items = vec![];
        let mut size = 0u64;
        let mut blocked = 0;
        let mut names = vec![];
        let mut total = 0;
        for item in self.listing.iter() {
            if sel.all != except.contains(&item.id) {
                total += 1;
                if !item.can_trash() {
                    blocked += 1;
                    if names.len() < 3 {
                        names.push(item.title.chars().take(32).collect::<String>());
                    }
                }
                size = size.saturating_add(item.bytes);
                if items.len() < MAX_BATCH {
                    items.push(item.clone())
                }
            }
        }
        let allowed = total > 0 && total <= MAX_BATCH && blocked == 0;
        let note = if total > MAX_BATCH {
            format!("已选 {total} 项，每次最多回收 {MAX_BATCH} 项，请分批选择。")
        } else if blocked > 0 {
            format!(
                "{blocked} 项内容已变更或不完整，请检查后重选。\n{}",
                names.join("、")
            )
        } else {
            format!(
                "{total} 项，共 {:.1} MB。可从文件管理的操作记录中核对撤销。",
                size as f64 / 1048576.
            )
        };
        Review {
            items,
            note,
            allowed,
        }
    }
    fn project(&mut self) -> Page {
        let mut page = Page::new("gallery", "截图库");
        if let Access::Failed(reason) = self.access {
            page = Page::new("gallery.retry", reason)
                .style(Style::Confirm)
                .note("请检查原媒体目录，恢复后重试。")
                .fields([
                    Field::new("cancel", "返回").cancel(),
                    Field::new("retry", "重试").confirm(Emphasis::Primary),
                ]);
        } else if let Some(check) = &self.confirm {
            page = Page::new("gallery.trash", "移到回收站？")
                .style(Style::Confirm)
                .note(&check.note)
                .fields([
                    Field::new("cancel", "取消").cancel(),
                    Field::new("trash", "移到回收站")
                        .confirm(Emphasis::Danger)
                        .off(!check.allowed),
                ]);
        }
        let items = self.listing[self.bounds()]
            .iter()
            .map(|e| {
                let t = self.thumb(e);
                GalleryItem {
                    id: e.id.clone(),
                    title: e.title.clone(),
                    bytes: e.bytes,
                    can_trash: e.can_trash(),
                    time: local_time(Some(e.captured_ms)),
                    video: e.kind == Kind::Video,
                    thumbnail: t.map_or_else(String::new, Thumb::path),
                    duration_ms: t.map_or(0, |v| v.duration),
                    error: t.map_or_else(String::new, |v| v.problem.clone()),
                }
            })
            .collect();
        page.gallery = Some(Box::new(GalleryWindow {
            snapshot: self.snapshot,
            serial: self.serial,
            frozen: self.frozen,
            start: self.bounds().start,
            total: self.listing.len(),
            items,
            cursor: self.jump.take(),
            locate: self.locate.clone().filter(|_| {
                self.frozen || self.confirm.is_some() || (!self.dirty && self.scan.is_none())
            }),
            failed: self.failed.take(),
            note: self.progress.clone().unwrap_or_else(|| {
                if self.message.is_empty() && self.access == Access::Static {
                    "目录监听受限，暂时无法分享".into()
                } else {
                    self.message.clone()
                }
            }),
            viewer: self.viewer.as_ref().map(|(_, v)| v.clone()),
            opening: self.viewing.clone(),
            busy: self.batch.is_some(),
        }));
        page
    }
}
impl Core {
    pub(crate) fn gallery_busy(&self) -> bool {
        self.gallery.batch.is_some() || self.media_trash_progress().is_some()
    }
    pub(crate) fn share_selection(
        &self,
        revision: u64,
        snapshot: u64,
        selection: GallerySelection,
    ) -> Option<(Arc<Vec<Entry>>, GallerySelection)> {
        let permit = self.pages.permits.get(&GALLERY)?;
        let g = &self.gallery;
        if !self.focus.valid(self.focus.epoch, GALLERY)
            || !g.can_share()
            || permit.view != View::Gallery
            || permit.wire.revision != revision
            || snapshot != g.snapshot
            || g.confirm.is_some()
            || g.batch.is_some()
            || g.viewing.is_some()
            || g.locate.is_some()
        {
            return None;
        }
        if let Some((_, v)) = &g.viewer {
            if selection.all || selection.exceptions.as_slice() != std::slice::from_ref(&v.id) {
                return None;
            }
        } else if !g.frozen {
            return None;
        }
        Some((g.listing.clone(), selection))
    }
    pub(crate) fn media_library(&self) -> Library {
        self.gallery.library.clone()
    }
    pub(crate) fn capture_options(&self) -> (bool, u8) {
        (self.gallery.options.jpeg, self.gallery.options.quality)
    }
    pub(super) fn capture_fields(&self) -> Vec<Field> {
        let opts = self.gallery.options;
        let mut v = vec![Field::new("capture.format", "截图格式")
            .choice(["PNG", "JPEG"], usize::from(opts.jpeg))];
        if opts.jpeg {
            v.push(Field::new("capture.quality", "JPEG 质量").range(
                1,
                100,
                1,
                opts.quality.into(),
            ));
        }
        v
    }
    pub(super) fn capture_field(&mut self, key: &str, value: &str) -> Result<()> {
        if let Some(next) = self.gallery.options.change(key, value) {
            let save = db::set(&self.db, "capture", &next).and_then(|_| Options::load(&self.db));
            if save.is_ok_and(|stored| stored == next) {
                self.gallery.options = next;
            } else {
                self.inform("截图设置未保存");
            }
        }
        self.render_page(SETTINGS)
    }
    pub(super) fn gallery_page(&mut self) -> Page {
        self.gallery.project()
    }
    pub(super) fn open_gallery(&mut self, locate: Option<String>) -> Result<()> {
        if locate.is_some() && self.media_trash_progress().is_some() {
            self.inform("正在回收，请稍后再试");
            return Ok(());
        }
        if self.gallery.visible && matches!(self.gallery.access, Access::Failed(_)) {
            self.gallery.activate();
        }
        self.gallery.locate = locate;
        self.gallery.dirty = true;
        let first = self.pages.view(GALLERY).is_none().then_some(View::Gallery);
        self.open_management(ManagementKind::Gallery, None, first)
    }
    pub(super) fn gallery_back(&mut self) -> Result<()> {
        if self.gallery.confirm.take().is_some() {
            return self.render_page(GALLERY);
        }
        if self.gallery.batch.is_some() {
            self.cancel_media_trash();
            return Ok(());
        }
        if self.gallery.viewer.take().is_some() || self.gallery.viewing.take().is_some() {
            return self.render_page(GALLERY);
        }
        self.pop_back(GALLERY)
    }
    pub(super) fn gallery_field(&mut self, key: &str) -> Result<()> {
        if matches!(self.gallery.access, Access::Failed(_)) {
            if key == "retry" {
                self.gallery.activate();
                return self.render_page(GALLERY);
            }
            return self.gallery_back();
        }
        if !self.gallery.can_browse() {
            return Ok(());
        }
        let Some(review) = self.gallery.confirm.take() else {
            return Ok(());
        };
        if key == "trash" && review.allowed {
            let ids = review.items.iter().map(|i| i.id.clone()).collect();
            match self.trash_media(review.items) {
                Ok(()) => {
                    self.gallery.batch = Some(ids);
                    self.gallery.progress = self.media_trash_progress();
                }
                Err(e) => self.gallery.message = e.to_string(),
            }
        }
        self.render_page(GALLERY)
    }
    pub(crate) fn media_files_changed(&mut self, removed: Vec<String>) -> Result<()> {
        self.notices.invalidate_media(&removed);
        self.gallery.notify.retain(|e| !removed.contains(&e.id));
        if let Some(mut ids) = self.gallery.batch.take() {
            for id in &removed {
                ids.remove(id);
            }
            let failed = ids.len();
            self.gallery.message = format!("已回收 {} 项，剩余 {failed} 项", removed.len());
            self.gallery.failed = Some(GallerySelection {
                all: false,
                exceptions: ids.into_iter().collect(),
            });
            self.gallery.frozen = failed > 0 && !self.gallery.listing.is_empty();
            Arc::make_mut(&mut self.gallery.listing).retain(|e| !removed.contains(&e.id));
            self.gallery.center = self
                .gallery
                .center
                .min(self.gallery.listing.len().saturating_sub(1));
            self.gallery.snapshot += 1;
            self.gallery.progress = None;
        }
        self.gallery.dirty = true;
        self.update_notices()?;
        self.repaint_gallery()
    }
    fn repaint_gallery(&mut self) -> Result<()> {
        if self.pages.view_ref(GALLERY) == Some(&View::Gallery) && self.gallery.visible {
            self.render_page(GALLERY)?;
        }
        Ok(())
    }
    pub(crate) fn gallery_request(&mut self, req: GalleryCommand) -> Result<()> {
        if !self.focus.valid(self.focus.epoch, GALLERY)
            || self.pages.view_ref(GALLERY) != Some(&View::Gallery)
        {
            return Ok(());
        }
        let Some(permit) = self.pages.permits.get(&GALLERY) else {
            return Ok(());
        };
        let g = &mut self.gallery;
        if permit.view != View::Gallery
            || permit.wire.revision != req.revision
            || req.serial <= g.serial
            || req.snapshot != g.snapshot
        {
            return self.repaint_gallery();
        }
        g.serial = req.serial;
        if g.batch.is_some() {
            if matches!(req.action, GalleryAction::CancelTrash) {
                self.cancel_media_trash();
            }
            return self.repaint_gallery();
        }
        if !g.can_browse() {
            return self.repaint_gallery();
        }
        if g.locate.is_some() && !matches!(req.action, GalleryAction::Locate(_)) {
            return self.repaint_gallery();
        }
        if g.confirm.is_some()
            && !matches!(
                req.action,
                GalleryAction::Locate(_) | GalleryAction::ConfirmTrash(false)
            )
        {
            return Ok(());
        }
        match req.action {
            GalleryAction::Window(i) if i < g.listing.len() => {
                g.center = i;
                g.fill();
            }
            GalleryAction::Restore { id, index }
                if !g.listing.is_empty()
                    && !g.frozen
                    && g.viewer.is_none()
                    && g.viewing.is_none() =>
            {
                g.center = g
                    .listing
                    .iter()
                    .position(|entry| entry.id == id)
                    .unwrap_or_else(|| index.min(g.listing.len() - 1));
                g.jump = Some(g.center);
                g.fill();
            }
            GalleryAction::Freeze(frozen) => {
                g.frozen = frozen;
                if !frozen {
                    g.dirty = true;
                }
            }
            GalleryAction::Trash(s) if g.viewer.is_none() && g.viewing.is_none() => {
                let review = g.selection(s);
                if !review.items.is_empty() {
                    g.confirm = Some(review);
                }
            }
            GalleryAction::ConfirmTrash(false) => {
                g.confirm = None;
            }
            GalleryAction::Locate(yes) => {
                if let Some(id) = g.locate.take().filter(|_| yes) {
                    let rescan = g.frozen || g.confirm.is_some();
                    g.frozen = false;
                    g.confirm = None;
                    g.failed = Some(GallerySelection::default());
                    g.viewer = None;
                    g.viewing = None;
                    if rescan {
                        g.dirty = true;
                        g.locate = Some(id);
                        return self.repaint_gallery();
                    }
                    if let Some(i) = g.listing.iter().position(|e| e.id == id) {
                        g.center = i;
                        g.jump = Some(i);
                        g.fill();
                    } else {
                        g.message = "截图已不可用".into();
                    }
                }
            }
            GalleryAction::View(id) if !g.frozen => {
                if let Some(i) = g.bounds().find(|i| g.listing[*i].id == id) {
                    g.center = i;
                    g.viewing = Some(id);
                    g.viewer = None;
                    if let Some(c) = &g.work {
                        c.cancel();
                    }
                }
            }
            GalleryAction::CloseView => {
                g.viewer = None;
                g.viewing = None;
                if let Some(c) = &g.work {
                    c.cancel();
                }
            }
            _ => {}
        }
        self.repaint_gallery()
    }

    pub(crate) fn screenshot_saved(&mut self, entry: Entry, current: bool) -> Result<()> {
        let body = format!("{} · {}", entry.title, local_time(Some(entry.captured_ms)));
        let toast = self.notices.media(&entry.id, body);
        if current && self.overlays.live().is_none() {
            self.toast(toast);
        }
        self.gallery.notify.push_front(entry);
        self.gallery.notice_pending = true;
        if self.gallery.notify.len() > 32 {
            let retired = self.gallery.notify.pop_back().unwrap();
            self.notices.media_thumbnail(&retired.id, String::new());
        }
        self.gallery.dirty = true;
        self.update_notices()
    }

    pub(crate) fn gallery_tick(&mut self) -> Result<()> {
        // A sidebar covers the instance without retiring its selection or
        // share. Keep the watch across the focus handoff to the same base.
        let displayed = self
            .focus
            .displayed_base()
            .is_some_and(|b| b.role == Some(GALLERY));
        let returning = self.gallery.visible
            && self
                .focus
                .target
                .as_ref()
                .is_some_and(|s| s.base.role == Some(GALLERY));
        let visible =
            (displayed || returning) && self.pages.view_ref(GALLERY) == Some(&View::Gallery);
        let mut refresh = false;
        if !self.gallery.notify.is_empty() {
            let public = self.allows_notice_thumbnail();
            if self.gallery.notice_public != public {
                self.gallery.notice_public = public;
                self.gallery_notices()?;
            }
        }
        let progress = if visible && self.gallery.batch.is_some() {
            self.media_trash_progress()
        } else {
            None
        };
        if self.gallery.visible != visible {
            if visible {
                self.gallery.activate();
                refresh = true;
            } else {
                self.gallery.pause();
                self.check_share();
            }
        }
        let g = &mut self.gallery;
        if g.progress != progress {
            g.progress = progress;
            refresh = true;
        }
        let foreground = self.focus.valid(self.focus.epoch, GALLERY);
        if foreground
            && g.can_browse()
            && g.dirty
            && !g.frozen
            && g.batch.is_none()
            && g.confirm.is_none()
            && g.scan.is_none()
            && g.viewing.is_none()
        {
            let retain = self
                .files_tasks
                .media_retention(&self.db)
                .unwrap_or_default();
            g.scan_id += 1;
            let c = Cancellation::default();
            let (tx, lib, snapshot, token) =
                (g.send.clone(), g.library.clone(), g.scan_id, c.clone());
            g.scan = Some(c);
            g.dirty = false;
            if thread::Builder::new()
                .name("gallery-index".into())
                .spawn(move || {
                    let list = lib.scan_retaining(&token, retain.as_ref()).map_err(|_| {
                        if !token.is_cancelled() && lib.open_root().is_err() {
                            ROOT_CHANGED
                        } else {
                            SCAN_FAILED
                        }
                    });
                    let _ = tx.send(Report::List(snapshot, list));
                })
                .is_err()
            {
                g.scan = None;
                return self.gallery_unavailable(SCAN_FAILED);
            }
        }
        if g.work.is_none() && (!g.visible || (foreground && g.can_browse())) {
            let open = g
                .viewing
                .as_ref()
                .and_then(|id| g.listing.get(g.center).filter(|e| e.id == *id))
                .cloned();
            let viewing = open.is_some();
            if let Some(entry) = open.or_else(|| g.next_thumbnail()) {
                let c = Cancellation::default();
                let (tx, token, cache) = (g.send.clone(), c.clone(), g.cache.clone());
                if thread::Builder::new()
                    .name("gallery-reader".into())
                    .spawn(move || {
                        let result = if viewing {
                            let grant = worker::grant(&entry, &token);
                            Report::Open(Box::new(entry), grant)
                        } else {
                            let thumb = worker::thumbnail(&entry, &cache, &token);
                            Report::Thumb(Box::new(entry), thumb)
                        };
                        let _ = tx.send(result);
                    })
                    .is_ok()
                {
                    g.work = Some(c)
                } else {
                    g.viewing = None;
                    g.message = "无法打开媒体".into();
                    refresh = true;
                }
            }
        }
        if refresh {
            self.repaint_gallery()?
        }
        Ok(())
    }
    fn gallery_notices(&mut self) -> Result<()> {
        let g = &mut self.gallery;
        g.notify.retain(|e| self.notices.contains_media(&e.id));
        let mut changed = false;
        let mut popup = None;
        for e in &g.notify {
            let thumb = if g.notice_public {
                g.thumb(e).map(Thumb::path).unwrap_or_default()
            } else {
                String::new()
            };
            if let Some(t) = self.notices.media_thumbnail(&e.id, thumb) {
                if self
                    .overlays
                    .live()
                    .is_some_and(|b| b.id == t.id && b.generation == t.generation)
                {
                    popup = Some(t);
                }
                changed = true;
            }
        }
        if let Some(t) = popup {
            self.toast(t);
        }
        if changed {
            self.update_notices()?;
        }
        Ok(())
    }
    fn gallery_unavailable(&mut self, reason: &'static str) -> Result<()> {
        if self.gallery.batch.take().is_some() {
            self.cancel_media_trash();
        }
        let g = &mut self.gallery;
        g.pause();
        g.visible = true;
        g.access = Access::Failed(reason);
        g.progress = None;
        g.message.clear();
        g.thumbs.clear();
        g.notice_pending = false;
        self.check_share();
        self.gallery_notices()?;
        self.repaint_gallery()
    }

    pub(crate) fn gallery_report(&mut self, report: Report) -> Result<()> {
        let mut notices_changed = false;
        let g = &mut self.gallery;
        match report {
            Report::Watch(id, event) => {
                let Some(watch) = g.listener.as_ref().filter(|_| id == g.watch_id) else {
                    return Ok(());
                };
                match event {
                    WatchEvent::Ready => g.access = Access::Live,
                    WatchEvent::Changed => watch.acknowledge(),
                    WatchEvent::Overflow => (),
                    WatchEvent::Invalid => return self.gallery_unavailable(ROOT_CHANGED),
                    WatchEvent::Partial | WatchEvent::Stopped => {
                        if event == WatchEvent::Stopped {
                            g.listener = None;
                        }
                        g.access = Access::Static;
                        g.dirty = true;
                        self.check_share();
                        return self.repaint_gallery();
                    }
                }
                g.dirty = true;
                return Ok(());
            }
            Report::List(snapshot, list) => {
                if g.scan_id != snapshot
                    || g.scan.take().is_none_or(|t| t.is_cancelled())
                    || !g.can_browse()
                {
                    return Ok(());
                }
                match list {
                    Ok(entries) => {
                        if g.frozen
                            || g.confirm.is_some()
                            || g.batch.is_some()
                            || g.viewing.is_some()
                        {
                            g.dirty = true;
                            return Ok(());
                        }
                        // A capture can be published after this scan read the directory.
                        // Only reconcile its notification against a settled listing.
                        if !g.dirty && !g.notify.is_empty() {
                            g.notice_pending = true;
                        }
                        if !g.dirty && self.notices.media_ids().next().is_some() {
                            let ids: HashSet<_> = entries.iter().map(|e| &e.id).collect();
                            let gone: Vec<_> = self
                                .notices
                                .media_ids()
                                .filter(|id| !ids.contains(id))
                                .cloned()
                                .collect();
                            if !gone.is_empty() {
                                self.notices.invalidate_media(&gone);
                                g.notify.retain(|e| !gone.contains(&e.id));
                                notices_changed = true;
                            }
                        }
                        if *g.listing != entries {
                            let old = g.listing.get(g.center);
                            if g.viewer.is_some()
                                && !old.is_some_and(|e| entries.iter().any(|n| n.matches(e)))
                            {
                                g.viewer = None;
                                g.message = "媒体已变更".into();
                            }
                            g.center = old
                                .map(|e| e.id.clone())
                                .and_then(|id| entries.iter().position(|e| e.id == id))
                                .unwrap_or(g.center)
                                .min(entries.len().saturating_sub(1));
                            g.listing = Arc::new(entries);
                            g.snapshot += 1;
                            g.fill();
                        }
                    }
                    Err(reason) => return self.gallery_unavailable(reason),
                }
            }
            Report::Open(entry, result) => {
                let stale = g.work.take().is_none_or(|c| c.is_cancelled());
                if stale || g.viewing.as_ref() != Some(&entry.id) || !g.visible {
                    return Ok(());
                }
                g.viewing = None;
                if let Ok(grant) = result {
                    g.viewer = Some(grant);
                    g.message.clear();
                } else {
                    g.message = "无法打开，文件可能已变更".into();
                    g.dirty = true;
                }
            }
            Report::Thumb(e, thumb) => {
                if g.work.take().is_none_or(|c| c.is_cancelled()) {
                    return Ok(());
                }
                let notice = g.notify.iter().any(|n| n.matches(&e));
                let shown = g.listing[g.bounds()].iter().any(|n| n.matches(&e));
                if !notice && !shown {
                    return Ok(());
                }
                let delta = shown.then(|| Event::GalleryThumb {
                    snapshot: g.snapshot,
                    id: e.id.clone(),
                    thumbnail: thumb.path(),
                    duration_ms: thumb.duration,
                    error: thumb.problem.clone(),
                });
                g.thumbs.push_back((*e, thumb));
                while g.thumbs.len() > CAP {
                    let index = g
                        .thumbs
                        .iter()
                        .position(|(n, _)| {
                            !g.notify.iter().any(|e| e.matches(n))
                                && !g.listing[g.bounds()].iter().any(|e| e.matches(n))
                        })
                        .unwrap_or(0);
                    g.thumbs.remove(index);
                }
                if notice {
                    self.gallery_notices()?;
                }
                if let Some(event) = delta {
                    self.emit_page(GALLERY, event);
                }
                return Ok(());
            }
        }
        if notices_changed {
            self.update_notices()?;
        }
        self.repaint_gallery()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn drain(c: &mut Core) -> Result<()> {
        c.gallery_tick()?;
        let deadline = Instant::now() + Duration::from_secs(6);
        while c.gallery.scan.is_some()
            || c.gallery.work.is_some()
            || c.gallery.visible && c.gallery.access == Access::Checking
        {
            let report = c.gallery.reports.recv_deadline(deadline)?;
            c.gallery_report(report)?;
            c.gallery_tick()?;
        }
        Ok(())
    }
    fn request(c: &mut Core, action: GalleryAction) -> Result<()> {
        let cmd = GalleryCommand {
            serial: c.gallery.serial + 1,
            snapshot: c.gallery.snapshot,
            revision: c.pages.permits[&GALLERY].wire.revision,
            action,
        };
        c.gallery_request(cmd)
    }
    fn registration_and_overflow(c: &mut Core, root: &std::path::Path) -> Result<()> {
        c.gallery_tick()?;
        assert!(c.gallery.access == Access::Checking && c.gallery.scan.is_none());
        let ready = c.gallery.reports.recv_timeout(Duration::from_secs(3))?;
        assert!(matches!(ready, Report::Watch(_, WatchEvent::Ready)));
        // A write after registration but before the first scan is visible
        // even if the inotify wake follows the first listing.
        image::RgbImage::new(8, 8).save(root.join("early.png"))?;
        c.gallery_report(ready)?;
        drain(c)?;
        assert_eq!(c.gallery.listing.len(), 2);
        fs::remove_file(root.join("early.png"))?;
        while c.gallery.listing.len() != 1 {
            let report = c.gallery.reports.recv_timeout(Duration::from_secs(3))?;
            c.gallery_report(report)?;
            drain(c)?;
        }
        let watch = c.gallery.watch_id;
        let start = c.gallery.scan_id;
        c.gallery_report(Report::Watch(watch, WatchEvent::Overflow))?;
        c.gallery_tick()?;
        assert!(c.gallery.scan.is_some());
        for _ in 0..64 {
            c.gallery_report(Report::Watch(watch, WatchEvent::Changed))?;
        }
        drain(c)?;
        assert_eq!(c.gallery.scan_id, start + 2);
        assert_eq!(c.gallery.watch_id, watch);
        assert_eq!(c.gallery.listing.len(), 1);
        // Hold a completed scan until after the session publishes a capture.
        c.gallery_report(Report::Watch(watch, WatchEvent::Changed))?;
        c.gallery_tick()?;
        let earlier = c.gallery.reports.recv_timeout(Duration::from_secs(3))?;
        assert!(matches!(earlier, Report::List(_, Ok(_))));
        let published = root.join("published.png");
        image::RgbImage::new(9, 9).save(&published)?;
        let entry = c
            .gallery
            .library
            .scan(&Cancellation::default())?
            .into_iter()
            .find(|e| e.id != c.gallery.listing[0].id)
            .context("new capture missing")?;
        c.screenshot_saved(entry.clone(), false)?;
        c.gallery_report(earlier)?;
        assert!(c.notices.contains_media(&entry.id));
        drain(c)?;
        assert!(c.notices.contains_media(&entry.id));
        fs::remove_file(published)?;
        while c.notices.contains_media(&entry.id) {
            let report = c.gallery.reports.recv_timeout(Duration::from_secs(3))?;
            c.gallery_report(report)?;
            drain(c)?;
        }
        Ok(())
    }

    fn replacement_and_retry(
        c: &mut Core,
        tmp: &tempfile::TempDir,
        root: &std::path::Path,
        e: &Entry,
    ) -> Result<()> {
        let watch = c.gallery.watch_id;
        c.screenshot_saved(e.clone(), false)?;
        let original = tmp.path().join("original");
        let binding = c.paths.data.join("media-index/origin");
        let identity = fs::read(&binding)?;
        fs::rename(root, &original)?;
        fs::create_dir(root)?;
        image::RgbImage::new(32, 32).save(root.join("foreign.png"))?;
        let event = c.gallery.reports.recv_timeout(Duration::from_secs(3))?;
        c.gallery_report(event)?;
        drain(c)?;
        assert!(c.gallery.confirm.is_none() && c.gallery.listing.is_empty());
        assert!(c.gallery.access == Access::Failed(ROOT_CHANGED));
        assert!(c.gallery.listener.is_none() && !c.gallery.frozen);
        assert!(c.notices.contains_media(&e.id));
        let error = c.gallery_page();
        assert!(!error.accepts(error.revision, "trash", ""));
        assert!(error.accepts(error.revision, "retry", ""));
        c.gallery.locate = Some(e.id.clone());
        c.gallery_field("retry")?;
        drain(c)?;
        assert!(c.gallery.access == Access::Failed(ROOT_CHANGED));
        assert_eq!(identity, fs::read(&binding)?);
        assert!(c.notices.contains_media(&e.id));
        fs::rename(root, tmp.path().join("foreign"))?;
        fs::rename(&original, root)?;
        c.gallery_field("retry")?;
        drain(c)?;
        assert_eq!(c.gallery.listing.as_slice(), std::slice::from_ref(e));
        assert_eq!(
            c.gallery_page().gallery.unwrap().locate.as_ref(),
            Some(&e.id)
        );
        request(c, GalleryAction::Locate(true))?;
        assert!(c.gallery.locate.is_none());
        for signal in [
            WatchEvent::Changed,
            WatchEvent::Invalid,
            WatchEvent::Stopped,
        ] {
            c.gallery_report(Report::Watch(watch, signal))?;
        }
        assert!(!c.gallery.dirty && c.gallery.listener.is_some());
        Ok(())
    }

    fn revoke_share_and_viewer(c: &mut Core, root: &std::path::Path, e: &Entry) -> Result<()> {
        let pictures = root.parent().unwrap();
        let original = pictures.with_file_name("moved");
        // Exercise an admitted selection in the private network namespace.
        request(c, GalleryAction::View(e.id.clone()))?;
        drain(c)?;
        c.ui.start(&c.paths.bin, GALLERY, &c.theme, &c.status)?;
        let epoch = c.ui.epoch(GALLERY).context("missing gallery client")?;
        let revision = c.pages.permits[&GALLERY].wire.revision;
        let snapshot = c.gallery.snapshot;
        let selection = GallerySelection {
            all: false,
            exceptions: vec![e.id.clone()],
        };
        c.share_command(
            GALLERY,
            epoch,
            ShareCommand::Gallery {
                id: 1,
                revision,
                snapshot,
                selection: selection.clone(),
            },
        )?;
        assert!(c.share.sharing_window(GALLERY, epoch));
        use std::io::Read;
        let (server, mut file) = c.share.test_gallery_transfer(e.clone())?;
        file.reader.read_exact(&mut [0; 1])?;
        // Exercise revocation of a pinned playback grant without a decoder.
        let (_, grant) = c.gallery.viewer.as_mut().unwrap();
        grant.video = true;
        grant.duration_ms = 4000;
        let source = grant.source.clone();
        let original_id = (grant.dev, grant.ino);
        fs::rename(pictures, &original)?;
        fs::create_dir_all(root)?;
        let event = c.gallery.reports.recv_timeout(Duration::from_secs(3))?;
        c.gallery_report(event)?;
        assert!(!c.share.sharing_window(GALLERY, epoch));
        assert!(!server.running() && file.reader.read(&mut [0; 1]).is_err());
        assert!(c.share_selection(revision, snapshot, selection).is_none());
        assert!(c.gallery.viewer.is_none() && c.gallery_page().gallery.unwrap().viewer.is_none());
        assert_ne!(
            fs::metadata(source).ok().map(|m| (m.dev(), m.ino())),
            Some(original_id)
        );
        fs::rename(pictures, pictures.with_file_name("other"))?;
        fs::rename(&original, pictures)?;
        c.gallery_field("retry")?;
        drain(c)?;
        Ok(())
    }

    fn pause_during_transfer(c: &mut Core, e: &Entry) -> Result<()> {
        use std::io::Read;
        c.ui.start(&c.paths.bin, GALLERY, &c.theme, &c.status)?;
        let epoch = c.ui.epoch(GALLERY).unwrap();
        for loss in [Some(WatchEvent::Stopped), Some(WatchEvent::Partial), None] {
            request(c, GalleryAction::Freeze(true))?;
            let selection = GallerySelection {
                all: true,
                exceptions: vec![],
            };
            c.share_command(
                GALLERY,
                epoch,
                ShareCommand::Gallery {
                    id: 2,
                    revision: c.pages.permits[&GALLERY].wire.revision,
                    snapshot: c.gallery.snapshot,
                    selection: selection.clone(),
                },
            )?;
            let (server, mut file) = c.share.test_gallery_transfer(e.clone())?;
            file.reader.read_exact(&mut [0; 1])?;
            if let Some(event) = loss {
                c.gallery_report(Report::Watch(c.gallery.watch_id, event))?;
                assert!(c.gallery.can_browse() && !c.gallery.can_share());
                assert!(c
                    .share_selection(
                        c.pages.permits[&GALLERY].wire.revision,
                        c.gallery.snapshot,
                        selection
                    )
                    .is_none());
            } else {
                c.focus.request(focus::Scene {
                    base: focus::Target::ui(
                        Role::Home,
                        Role::Home.app_id(),
                        Role::Home.task().into(),
                    ),
                    layer: None,
                });
                c.check_share();
                assert!(server.running());
                c.gallery_tick()?;
            }
            assert!(!server.running() && !c.share.sharing_window(GALLERY, epoch));
            assert!(file.reader.read(&mut [0; 1]).is_err());
            let deadline = Instant::now() + Duration::from_secs(3);
            while c.share.busy() {
                c.share.events.recv_deadline(deadline)?(c);
            }
            c.gallery.pause();
            c.focus.target = None;
            c.focus.phase = focus::Phase::Idle;
            c.focus.confirmed = true;
            drain(c)?;
        }
        Ok(())
    }

    fn restore_across_windows(c: &mut Core, entry: &Entry) -> Result<()> {
        let mut entries = Vec::new();
        for i in 0..210 {
            let mut item = entry.clone();
            item.id = format!("media-{i}");
            entries.push(item);
        }
        // One hundred new items precede the old tenth item.
        c.gallery.scan_id += 1;
        c.gallery.scan = Some(Cancellation::default());
        c.gallery_report(Report::List(c.gallery.scan_id, Ok(entries)))?;
        assert!(!c.gallery.bounds().contains(&109));
        request(
            c,
            GalleryAction::Restore {
                id: "media-109".into(),
                index: 9,
            },
        )?;
        let page = c.pages.permits[&GALLERY].wire.gallery.as_ref().unwrap();
        assert_eq!(page.cursor, Some(109));
        assert_eq!(page.items[109 - page.start].id, "media-109");
        assert!(page.viewer.is_none() && page.opening.is_none() && !page.frozen);
        request(
            c,
            GalleryAction::Restore {
                id: "removed".into(),
                index: usize::MAX,
            },
        )?;
        assert_eq!(c.gallery.center, 209);
        Ok(())
    }

    fn static_refresh_and_late_readers(c: &mut Core, e: &Entry) -> Result<()> {
        let id = c.gallery.watch_id;
        c.gallery_report(Report::Watch(id, WatchEvent::Stopped))?;
        drain(c)?;
        assert!(c.gallery.access == Access::Static && c.gallery.listener.is_none());
        let scan = c.gallery.scan_id;
        for _ in 0..10 {
            c.gallery_tick()?;
        }
        assert_eq!(scan, c.gallery.scan_id);
        assert_eq!(id, c.gallery.watch_id);
        c.media_files_changed(vec![])?;
        drain(c)?;
        assert_eq!(scan + 1, c.gallery.scan_id);
        assert_eq!(c.gallery.listing.len(), 1);
        request(c, GalleryAction::View(e.id.clone()))?;
        c.gallery_tick()?;
        let old_grant = c.gallery.reports.recv_timeout(Duration::from_secs(3))?;
        assert!(matches!(old_grant, Report::Open(_, Ok(_))));
        c.gallery.pause();
        c.gallery_tick()?;
        c.gallery_report(old_grant)?;
        assert!(c.gallery.viewer.is_none());
        drain(c)?;
        assert!(c.gallery.listener.is_some());
        c.gallery.thumbs.clear();
        c.gallery.fill();
        c.gallery_tick()?;
        let late = c.gallery.reports.recv_timeout(Duration::from_secs(3))?;
        assert!(matches!(late, Report::Thumb(_, _)));
        c.gallery.pause();
        c.gallery_tick()?;
        c.gallery_report(late)?;
        assert!(c.gallery.thumbs.is_empty());
        drain(c)?;
        assert!(c.gallery.thumb(e).unwrap().image.is_some());
        Ok(())
    }

    #[test]
    #[ignore = "needs isolated Xvfb and built management clients"]
    fn frame_actor_gallery_activation_view_trash_and_stale_replies() -> Result<()> {
        ensure!(enabled("WD_ISOLATED"));
        let tmp = tempfile::tempdir()?;
        let (tx, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut c = Core::create(fixture_paths(tmp.path())?, false, tx, updates)?;
        let root = tmp.path().join("Pictures/wDeck");
        c.gallery.library = Library::new(root.clone(), c.paths.data.clone());
        present_actor(&mut c, Role::Home)?;
        assert!(c.gallery.library.scan(&Cancellation::default())?.is_empty());
        let path = root.join("one.png");
        image::RgbImage::new(32, 32).save(&path)?;
        c.open(Role::Home, Route::Gallery)?;
        let task = present_actor(&mut c, GALLERY)?;
        registration_and_overflow(&mut c, &root)?;
        let e = c.gallery.listing[0].clone();
        assert!(c.gallery.thumb(&e).unwrap().image.is_some());
        assert!(!c.gallery.notice_pending);
        assert!(c.gallery.next_thumbnail().is_none());
        request(&mut c, GalleryAction::View(e.id.clone()))?;
        drain(&mut c)?;
        assert_eq!(c.gallery.viewer.as_ref().unwrap().1.width, 32);
        request(&mut c, GalleryAction::CloseView)?;
        request(&mut c, GalleryAction::Freeze(true))?;
        request(
            &mut c,
            GalleryAction::Trash(GallerySelection {
                all: true,
                exceptions: vec![],
            }),
        )?;
        assert!(c.gallery.confirm.as_ref().unwrap().allowed);
        replacement_and_retry(&mut c, &tmp, &root, &e)?;
        pause_during_transfer(&mut c, &e)?;
        revoke_share_and_viewer(&mut c, &root, &e)?;
        request(&mut c, GalleryAction::Freeze(true))?;
        request(
            &mut c,
            GalleryAction::Trash(GallerySelection {
                all: true,
                exceptions: vec![],
            }),
        )?;
        c.gallery_back()?;
        assert!(c.gallery.frozen && c.gallery.confirm.is_none() && path.exists());
        request(&mut c, GalleryAction::Freeze(false))?;
        c.gallery_tick()?;
        let old = c.gallery.scan_id;
        c.gallery.pause();
        c.gallery_tick()?;
        while c.gallery.scan_id == old {
            let report = c.gallery.reports.recv_timeout(Duration::from_secs(3))?;
            c.gallery_report(report)?;
            c.gallery_tick()?;
        }
        c.gallery_report(Report::List(old, Ok(vec![])))?;
        assert!(c.gallery.scan.is_some());
        drain(&mut c)?;
        assert_eq!(c.gallery.listing.len(), 1);
        static_refresh_and_late_readers(&mut c, &e)?;
        restore_across_windows(&mut c, &e)?;
        c.gallery_back()?;
        present_actor(&mut c, Role::Home)?;
        assert!(!c.known_task(&task));
        c.gallery.batch = Some(HashSet::from([e.id.clone()]));
        c.gallery.close();
        c.media_files_changed(vec![])?;
        assert!(!c.gallery.frozen && c.gallery.failed.is_none());
        for n in 0..33 {
            let mut item = e.clone();
            item.id = n.to_string();
            c.screenshot_saved(item, false)?;
            if n == 0 {
                c.notices.media_thumbnail("0", "initial.jpg".into());
            }
        }
        assert!(c.notices.contains_media("0"));
        assert!(c.notices.media_thumbnail("0", String::new()).is_none());
        c.gallery.listing = (0..10000)
            .map(|n| {
                let mut item = e.clone();
                item.id = n.to_string();
                item
            })
            .collect::<Vec<_>>()
            .into();
        c.gallery.center = 9989;
        assert_eq!(c.gallery.bounds(), 9904..10000);
        let selection = c.gallery.selection(GallerySelection {
            all: true,
            exceptions: vec![],
        });
        assert!(!selection.allowed && selection.note.contains("10000"));
        let selection = c.gallery.selection(GallerySelection {
            all: false,
            exceptions: vec!["0".into(), "9999".into()],
        });
        assert!(selection.allowed && selection.items.len() == 2);
        Ok(())
    }
    #[test]
    fn settings_survive_reopen() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("capture.db");
        let db = rusqlite::Connection::open(&path)?;
        db.execute(
            "CREATE TABLE preferences(name TEXT PRIMARY KEY,value TEXT)",
            [],
        )?;
        let old = Options::load(&db)?;
        assert!(!old.jpeg && old.quality == 100);
        let next = old
            .change("capture.format", "1")
            .unwrap()
            .change("capture.quality", "42")
            .unwrap()
            .change("capture.format", "0")
            .unwrap();
        db::set(&db, "capture", &next)?;
        drop(db);
        assert_eq!(Options::load(&rusqlite::Connection::open(path)?)?, next);
        Ok(())
    }
    #[test]
    fn jpeg_quality_is_retained_but_hidden_values_cannot_be_changed() {
        let png = Options {
            jpeg: false,
            quality: 100,
        };
        assert_eq!(png.change("capture.quality", "4"), None);
        let jpeg = png.change("capture.format", "1").unwrap();
        for bad in ["0", "101", "300", "-1"] {
            assert_eq!(jpeg.change("capture.quality", bad), None);
        }
        let png = jpeg
            .change("capture.quality", "77")
            .unwrap()
            .change("capture.format", "0")
            .unwrap();
        assert_eq!(png.change("capture.format", "1").unwrap().quality, 77);
    }
}
