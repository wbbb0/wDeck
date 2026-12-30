//! Decode only visible artwork. Use a bounded queue and a per-process LRU.
use crossbeam_channel::bounded;
use image::{GenericImageView, ImageReader, Limits};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::Read,
    path::Path,
    sync::{Arc, Condvar, Mutex},
};
use wdeck_browse::icons::Resolver;
use wdeck_protocol::Artwork;

mod backdrop;
mod logo;

#[derive(Clone, Copy, Eq, PartialEq, Hash, Debug)]
pub enum Size {
    Thumbnail,
    Cover,
    Wide,
    Backdrop,
    Icon,
    Desktop { revision: u64, steam: bool },
    Detail,
    Logo(uuid::Uuid),
}

type Key = (String, Size);
type Decoded = SharedPixelBuffer<Rgba8Pixel>;
type Job = (u64, Key);
type Completion = (Job, Option<ArtworkFrame<Decoded>>);
type DesktopTheme = Mutex<Option<(u64, Arc<Resolver>)>>;
const MAX_WAITING: usize = 52;

#[derive(Default)]
struct Jobs {
    waiting: VecDeque<Key>,
    active: HashMap<Key, u64>,
    sequence: u64,
    closed: bool,
}

impl Jobs {
    fn take(&mut self) -> Option<Job> {
        let key = self.waiting.pop_front()?;
        self.sequence = self.sequence.wrapping_add(1);
        self.active.insert(key.clone(), self.sequence);
        Some((self.sequence, key))
    }

    fn prioritize(&mut self, key: Key) {
        if self.active.contains_key(&key) {
            return;
        }
        if let Some(index) = self.waiting.iter().position(|queued| *queued == key) {
            self.waiting.remove(index);
        } else if self.waiting.len() == MAX_WAITING {
            self.waiting.pop_back();
        }
        self.waiting.push_front(key);
    }

    fn complete(&mut self, sequence: u64, key: &Key) -> bool {
        if self.active.get(key) != Some(&sequence) {
            return false;
        }
        self.active.remove(key);
        true
    }
}

#[derive(Default)]
struct DecodeQueue {
    jobs: Mutex<Jobs>,
    available: Condvar,
}

impl DecodeQueue {
    fn next(&self) -> Option<Job> {
        let mut jobs = self.jobs.lock().unwrap();
        while jobs.waiting.is_empty() && !jobs.closed {
            jobs = self.available.wait(jobs).unwrap();
        }
        jobs.take()
    }

    fn replace(&self, requested: &mut VecDeque<Key>) {
        let mut jobs = self.jobs.lock().unwrap();
        requested.retain(|key| !jobs.active.contains_key(key));
        std::mem::swap(&mut jobs.waiting, requested);
        if !jobs.waiting.is_empty() {
            self.available.notify_all();
        }
    }

    fn prioritize(&self, key: Key) {
        self.jobs.lock().unwrap().prioritize(key);
        self.available.notify_one();
    }

    fn retain(&self, keep: impl Fn(&Key) -> bool) {
        let mut jobs = self.jobs.lock().unwrap();
        jobs.waiting.retain(&keep);
        jobs.active.retain(|key, _| keep(key));
    }
}

struct Pixels {
    w: u32,
    h: u32,
    rgba: Vec<u8>,
}
#[derive(Default, Clone, Debug)]
struct ArtworkFrame<T> {
    image: T,
    shades: [Option<T>; 2],
}
struct Entry {
    used: u64,
    frame: ArtworkFrame<Image>,
    bytes: usize,
}
pub(crate) struct Cache {
    pub(super) icon_revision: u64,
    logos: Option<logo::assets::Store>,
    ready: HashMap<Key, Entry>,
    work: Arc<DecodeQueue>,
    requested: VecDeque<Key>,
    collecting: bool,
    index: u64,
    bytes: usize,
    completed: crossbeam_channel::Receiver<Completion>,
}
const MAX_BYTES: usize = 60 * 1024 * 1024;

impl Drop for Cache {
    fn drop(&mut self) {
        let mut jobs = self.work.jobs.lock().unwrap();
        jobs.waiting.clear();
        jobs.closed = true;
        self.work.available.notify_all();
    }
}

impl super::Context {
    pub fn desktop_icon(&mut self, name: &str, steam: bool) -> Image {
        self.art.desktop(name, steam)
    }

    pub fn task_icon(&mut self, card: &wdeck_protocol::Card) -> Option<Image> {
        let revision = card.icon_revision?;
        self.art.request(
            &card.art,
            Size::Desktop {
                revision,
                steam: card.id == "steam",
            },
        )
    }

    pub fn sync_logo_assets(&mut self, games: &[wdeck_protocol::Game]) {
        if let Some(store) = &self.art.logos {
            store.sync(games);
        }
    }
    pub fn game_logo(&mut self, game: &wdeck_protocol::Game) -> (Image, Image) {
        self.art
            .game_logo(&game.id, &game.art.logo, self.theme.light)
    }

    /// Pending work leaves the current frame in place for a single crossfade.
    /// Missing or failed artwork resolves to an empty image, clearing stale art.
    pub fn backdrop(&mut self, art: &Artwork) -> Option<Image> {
        self.art.backdrop(art)
    }
}

impl Cache {
    pub(super) fn desktop(&mut self, name: &str, steam: bool) -> Image {
        self.get(
            name,
            Size::Desktop {
                revision: self.icon_revision,
                steam,
            },
        )
    }

    pub(super) fn task_art(&mut self, name: &str, task: &str, fallback: Size) -> Image {
        if task == "steam" || task.starts_with("app:") {
            self.desktop(name, task == "steam")
        } else {
            self.get(name, fallback)
        }
    }

    pub(super) fn backdrop(&mut self, art: &Artwork) -> Option<Image> {
        if !art.hero.is_empty() {
            let image = self.request(&art.hero, Size::Wide)?;
            if image.size().width > 0 {
                return Some(image);
            }
        }
        self.request(&art.cover, Size::Backdrop)
    }
}

fn refresh_logos(changed: Vec<uuid::Uuid>) {
    let ids: HashSet<_> = changed.into_iter().collect();
    super::RT.with(|slot| {
        if let Some(rt) = slot.borrow_mut().as_mut() {
            let cache = &mut rt.c.art;
            let stale = |key: &Key| matches!(key.1,Size::Logo(id) if ids.contains(&id));
            cache.work.retain(|k| !stale(k));
            cache.ready.retain(|k, v| {
                if stale(k) {
                    cache.bytes -= v.bytes;
                    false
                } else {
                    true
                }
            });
            if rt.c.active || rt.c.renders_underlay() {
                rt.render();
            }
        }
    });
}

impl Cache {
    pub(super) fn game_logo(&mut self, id: &str, path: &str, light_theme: bool) -> (Image, Image) {
        let id = id.parse().unwrap_or_default();
        let frame = self.request_frame(path, Size::Logo(id)).unwrap_or_default();
        let [dark, light] = frame.shades;
        (
            frame.image,
            if light_theme { light } else { dark }.unwrap_or_default(),
        )
    }

    pub(crate) fn new() -> Self {
        let work = Arc::new(DecodeQueue::default());
        let (writer, completed) = bounded(5);
        let theme = Arc::new(DesktopTheme::default());
        for _ in 0..2 {
            let (work, writer) = (work.clone(), writer.clone());
            let theme = theme.clone();
            std::thread::spawn(move || {
                while let Some(job) = work.next() {
                    let (_, key) = &job;
                    let result = decode_job(key, &theme).map(|pixels| {
                        let shades = if let Size::Logo(id) = key.1 {
                            logo::shades(id, &key.0, &pixels)
                        } else {
                            [None, None]
                        };
                        ArtworkFrame {
                            image: Decoded::clone_from_slice(&pixels.rgba, pixels.w, pixels.h),
                            shades,
                        }
                    });
                    if writer.send((job, result)).is_err() {
                        break;
                    }
                    if slint::invoke_from_event_loop(super::images_ready).is_err() {
                        break;
                    }
                }
            });
        }
        Self {
            icon_revision: 0,
            logos: logo::assets::directory().map(logo::assets::Store::start),
            ready: HashMap::new(),
            work,
            requested: VecDeque::new(),
            collecting: false,
            completed,
            index: 0,
            bytes: 0,
        }
    }
    pub(crate) fn step(&mut self) -> bool {
        let mut changed = false;
        while let Ok(((sequence, key), image)) = self.completed.try_recv() {
            if !self.work.jobs.lock().unwrap().complete(sequence, &key) {
                continue;
            }
            let (bytes, frame) = if let Some(decoded) = image {
                let bytes = decoded.image.as_bytes().len()
                    + decoded
                        .shades
                        .iter()
                        .flatten()
                        .map(|buf| buf.as_bytes().len())
                        .sum::<usize>();
                (
                    bytes,
                    ArtworkFrame {
                        image: Image::from_rgba8(decoded.image),
                        shades: decoded.shades.map(|shade| shade.map(Image::from_rgba8)),
                    },
                )
            } else {
                (0, ArtworkFrame::default())
            };
            while self.bytes + bytes > MAX_BYTES || self.ready.len() >= 220 {
                let Some(old) = self
                    .ready
                    .iter()
                    .min_by_key(|(_, e)| e.used)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                self.bytes -= self.ready.remove(&old).unwrap().bytes;
            }
            self.bytes += bytes;
            self.ready.insert(
                key,
                Entry {
                    frame,
                    used: self.index,
                    bytes,
                },
            );
            changed = true;
        }
        changed
    }
    pub(crate) fn begin_frame(&mut self) {
        self.collecting = true;
    }

    pub(crate) fn end_frame(&mut self, visible: bool) {
        // The last frame's work can be discarded before it reaches a decoder.
        // Two jobs that already started may still finish and populate the LRU.
        if visible {
            self.work.replace(&mut self.requested);
        }
        self.requested.clear();
        self.collecting = false;
    }

    pub(crate) fn suspend(&mut self) {
        self.work.retain(|_| false);
    }

    pub(crate) fn clear(&mut self) {
        self.suspend();
        self.ready.clear();
        self.bytes = 0;
    }
    pub(crate) fn get(&mut self, path: &str, size: Size) -> Image {
        self.request(path, size).unwrap_or_default()
    }
    fn request(&mut self, path: &str, size: Size) -> Option<Image> {
        self.request_frame(path, size).map(|v| v.image)
    }
    fn request_frame(&mut self, path: &str, size: Size) -> Option<ArtworkFrame<Image>> {
        if path.is_empty() {
            return Some(ArtworkFrame::default());
        }
        let key = (path.to_owned(), size);
        self.index += 1;
        if let Some(item) = self.ready.get_mut(&key) {
            item.used = self.index;
            return Some(item.frame.clone());
        }
        if self.collecting {
            if self.requested.len() < MAX_WAITING && !self.requested.contains(&key) {
                self.requested.push_back(key);
            }
        } else {
            // Transition messages can request artwork without a full render.
            self.work.prioritize(key);
        }
        None
    }
}

fn decode_job(key: &Key, theme: &DesktopTheme) -> Option<Pixels> {
    if let Size::Desktop { revision, steam } = key.1 {
        // Workers share theme discovery only. File reads and decoding run independently.
        let resolver = {
            let mut slot = theme.lock().ok()?;
            if slot
                .as_ref()
                .is_none_or(|(generation, _)| *generation != revision)
            {
                *slot = Some((revision, Arc::new(Resolver::environment())));
            }
            slot.as_ref()?.1.clone()
        };
        let image = resolver.load(&key.0, steam).ok()?;
        return Some(Pixels {
            w: image.width(),
            h: image.height(),
            rgba: image.into_raw(),
        });
    }
    decode(Path::new(&key.0), key.1)
}

fn decode(p: &Path, size: Size) -> Option<Pixels> {
    use std::os::unix::fs::OpenOptionsExt;
    const LIMIT: u64 = 24 * 1024 * 1024;
    if !p.is_absolute() {
        return None;
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(p)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > LIMIT {
        return None;
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take(LIMIT + 1).read_to_end(&mut buf).ok()?;
    if buf.len() > LIMIT as usize {
        return None;
    }
    let mut reader = ImageReader::new(std::io::Cursor::new(buf))
        .with_guessed_format()
        .ok()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(100 * 1024 * 1024);
    reader.limits(limits);
    let source = reader.decode().ok()?;
    let (max_w, max_h) = match size {
        Size::Thumbnail => (480, 270),
        Size::Cover => (288, 424),
        Size::Wide if source.width() <= source.height() => return backdrop::render(&source),
        Size::Backdrop => return backdrop::render(&source),
        Size::Wide => (1920, 1080),
        Size::Icon => (112, 112),
        Size::Desktop { .. } => unreachable!(),
        Size::Detail | Size::Logo(_) => (720, 850),
    };
    let (w, h) = source.dimensions();
    let scaled = if w > max_w || h > max_h {
        source.thumbnail(max_w, max_h)
    } else {
        source
    };
    let (w, h) = scaled.dimensions();
    Some(Pixels {
        w,
        h,
        rgba: scaled.into_rgba8().into_raw(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queue_only_cache() -> (Cache, crossbeam_channel::Sender<Completion>) {
        let (tx, completed) = bounded(5);
        (
            Cache {
                icon_revision: 0,
                logos: None,
                ready: HashMap::new(),
                work: Arc::new(DecodeQueue::default()),
                requested: VecDeque::new(),
                collecting: false,
                index: 0,
                bytes: 0,
                completed,
            },
            tx,
        )
    }

    #[test]
    fn a_late_completion_cannot_replace_a_fresh_request_after_hiding() {
        let (mut cache, tx) = queue_only_cache();
        let get = |cache: &mut Cache| cache.request("/cover", Size::Cover);
        assert!(get(&mut cache).is_none());
        let old = cache.work.jobs.lock().unwrap().take().unwrap();
        cache.request("/other", Size::Cover);
        cache.suspend();
        assert!(cache.work.jobs.lock().unwrap().waiting.is_empty());
        assert!(get(&mut cache).is_none());
        let fresh = cache.work.jobs.lock().unwrap().take().unwrap();
        tx.send((old, None)).unwrap();
        assert!(!cache.step());
        assert!(get(&mut cache).is_none());
        tx.send((
            fresh,
            Some(ArtworkFrame {
                image: Decoded::new(3, 5),
                shades: [Some(Decoded::new(2, 2)), Some(Decoded::new(1, 1))],
            }),
        ))
        .unwrap();
        assert!(cache.step());
        assert_eq!(cache.bytes, (3 * 5 + 4 + 1) * 4);
        cache.suspend();
        assert_eq!(get(&mut cache).unwrap().size().width, 3);
        assert!(cache.work.jobs.lock().unwrap().waiting.is_empty());
        cache.clear();
        assert_eq!(cache.bytes, 0);
    }

    #[test]
    fn replacing_a_full_viewport_decodes_only_started_and_current_images() {
        let (mut cache, tx) = queue_only_cache();
        let directory = tempfile::tempdir().unwrap();
        let create = |name: &str| {
            let path = directory.path().join(name);
            image::RgbaImage::new(3, 5).save(&path).unwrap();
            path.into_os_string().into_string().unwrap()
        };
        let past = create("started.png");
        let current = [create("current.png"), create("neighbor.png")];
        let return_to = create("return.png");
        cache.begin_frame();
        cache.request(&past, Size::Cover);
        cache.request(&return_to, Size::Cover);
        for index in 2..MAX_WAITING {
            cache.request(&format!("/old-{index}"), Size::Cover);
        }
        cache.end_frame(true);
        assert_eq!(cache.work.jobs.lock().unwrap().waiting.len(), MAX_WAITING);
        let started = cache.work.jobs.lock().unwrap().take().unwrap();
        cache.begin_frame();
        for path in &current {
            cache.request(path, Size::Cover);
        }
        cache.request(&current[0], Size::Cover);
        cache.end_frame(true);

        let mut attempts = Vec::new();
        let mut run_job = |job: Job| {
            let key = &job.1;
            attempts.push(key.0.clone());
            let pixels = decode(Path::new(&key.0), key.1).unwrap();
            let image = Decoded::clone_from_slice(&pixels.rgba, pixels.w, pixels.h);
            tx.send((
                job,
                Some(ArtworkFrame {
                    image,
                    shades: [None, None],
                }),
            ))
            .unwrap();
        };
        run_job(started);
        loop {
            let next = cache.work.jobs.lock().unwrap().take();
            let Some(job) = next else { break };
            run_job(job);
        }
        assert!(cache.step());
        assert_eq!(
            attempts,
            [past.clone(), current[0].clone(), current[1].clone()]
        );
        assert!(cache.request(&past, Size::Cover).is_some());
        assert!(cache.request(&current[0], Size::Cover).is_some());

        cache.begin_frame();
        assert!(cache.request(&return_to, Size::Cover).is_none());
        cache.end_frame(true);
        let (_, (path, _)) = cache.work.jobs.lock().unwrap().take().unwrap();
        assert_eq!(path, return_to);
    }
}
