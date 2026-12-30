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
    root: PathBuf,
    cache: Arc<tempfile::TempDir>,
    pub(crate) reports: Receiver<Report>,
    send: Sender<Report>,
    scan: Option<Cancellation>,
    scan_id: u64,
    work: Option<Cancellation>,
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
    List(u64, Result<Vec<Entry>>),
    Changed,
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
        let library = Library::new(root.clone(), paths.data.clone());
        let (send, reports) = bounded(12);
        Ok(Self {
            library,
            root,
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
        self.confirm = None;
        self.locate = None;
        self.failed = None;
        self.frozen = false;
        self.jump = None;
        self.serial = 0;
        self.center = 0;
        self.viewer = None;
        self.message.clear();
        self.listing = Arc::default();
        self.snapshot += 1;
        self.thumbs
            .retain(|(e, _)| self.notify.iter().any(|n| n.id == e.id));
    }
    fn pause(&mut self) {
        self.visible = false;
        self.listener = None;
        self.dirty = true;
        if let Some(c) = self.scan.take() {
            c.cancel();
        }
        if let Some(c) = &self.work {
            c.cancel();
        }
        self.pending.clear();
        self.viewing = None;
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
        if let Some(check) = &self.confirm {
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
            note: self
                .progress
                .clone()
                .unwrap_or_else(|| self.message.clone()),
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
            self.gallery.frozen = failed > 0;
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
        let visible = self.focus.valid(self.focus.epoch, GALLERY)
            && self.pages.view_ref(GALLERY) == Some(&View::Gallery);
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
        let g = &mut self.gallery;
        if g.visible != visible {
            if visible {
                g.visible = true;
                g.dirty = true;
                g.fill();
                refresh = true;
            } else {
                g.pause();
            }
        }
        if g.progress != progress {
            g.progress = progress;
            refresh = true;
        }
        if g.visible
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
                    let list = lib.scan_retaining(&token, retain.as_ref());
                    if !token.is_cancelled() {
                        let _ = tx.send(Report::List(snapshot, list));
                    }
                })
                .is_err()
            {
                g.scan = None;
                g.message = "无法读取图库".into();
                refresh = true;
            }
        }
        if g.work.is_none() {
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
    pub(crate) fn gallery_report(&mut self, report: Report) -> Result<()> {
        let mut notices_changed = false;
        let g = &mut self.gallery;
        match report {
            Report::Changed => {
                g.dirty = true;
                return Ok(());
            }
            Report::List(snapshot, list) => {
                if g.scan_id != snapshot || g.scan.take().is_none() || !g.visible {
                    return Ok(());
                }
                if g.frozen || g.confirm.is_some() || g.batch.is_some() || g.viewing.is_some() {
                    g.dirty = true;
                    return Ok(());
                }
                match list {
                    Ok(entries) => {
                        if g.listener.is_none() {
                            g.listener = worker::Watch::start(&g.root, g.send.clone()).ok();
                        }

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
                    Err(_) => {
                        g.locate = None;
                        g.message = "无法读取图库，请检查媒体目录".into();
                    }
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
        c.gallery.root = root.clone();
        present_actor(&mut c, Role::Home)?;
        assert!(c.gallery.library.scan(&Cancellation::default())?.is_empty());
        let path = root.join("one.png");
        image::RgbImage::new(32, 32).save(&path)?;
        c.open(Role::Home, Route::Gallery)?;
        let task = present_actor(&mut c, GALLERY)?;
        let drain = |c: &mut Core| -> Result<()> {
            c.gallery_tick()?;
            let deadline = Instant::now() + Duration::from_secs(6);
            while c.gallery.scan.is_some() || c.gallery.work.is_some() {
                let report = c.gallery.reports.recv_deadline(deadline)?;
                c.gallery_report(report)?;
                c.gallery_tick()?;
            }
            Ok(())
        };
        drain(&mut c)?;
        assert_eq!(c.gallery.listing.len(), 1);
        let e = c.gallery.listing[0].clone();
        assert!(c.gallery.thumb(&e).unwrap().image.is_some());
        assert!(!c.gallery.notice_pending);
        assert!(c.gallery.next_thumbnail().is_none());
        let request = |c: &mut Core, action| {
            let cmd = GalleryCommand {
                serial: c.gallery.serial + 1,
                snapshot: c.gallery.snapshot,
                revision: c.pages.permits[&GALLERY].wire.revision,
                action,
            };
            c.gallery_request(cmd)
        };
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
        c.gallery_back()?;
        assert!(c.gallery.frozen && c.gallery.confirm.is_none() && path.exists());
        request(&mut c, GalleryAction::Freeze(false))?;
        c.gallery_tick()?;
        let old = c.gallery.scan_id;
        c.gallery.pause();
        c.gallery_tick()?;
        c.gallery_report(Report::List(old, Ok(vec![])))?;
        assert!(c.gallery.scan.is_some());
        drain(&mut c)?;
        assert_eq!(c.gallery.listing.len(), 1);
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
