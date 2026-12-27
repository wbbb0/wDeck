//! Decode only visible artwork. Use a bounded queue and a per-process LRU.
use crossbeam_channel::{bounded, Sender};
use image::{GenericImageView, ImageReader, Limits};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use std::{
    collections::{HashMap, HashSet},
    io::Read,
    path::Path,
    sync::Arc,
};
use wdeck_protocol::Artwork;

mod backdrop;
mod logo;

#[derive(Clone, Copy, Eq, PartialEq, Hash, Debug)]
pub enum Size {
    Cover,
    Wide,
    Backdrop,
    Icon,
    Detail,
    Logo(uuid::Uuid),
}

type Key = (String, Size);
type Decoded = SharedPixelBuffer<Rgba8Pixel>;
type Job = (u64, Key);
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
    logos: Option<logo::assets::Store>,
    ready: HashMap<Key, Entry>,
    pending: HashMap<Key, u64>,
    work: Sender<Job>,
    epoch: u64,
    backpressured: bool,
    index: u64,
    bytes: usize,
    completed: crossbeam_channel::Receiver<(Job, Option<ArtworkFrame<Decoded>>)>,
}
const MAX_BYTES: usize = 60 * 1024 * 1024;

impl super::Context {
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
            cache.pending.retain(|k, _| !stale(k));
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
        let (work, rx) = bounded::<Job>(52);
        let (writer, completed) = bounded(5);
        let rx = Arc::new(rx);
        for _ in 0..2 {
            let (rx, writer) = (rx.clone(), writer.clone());
            std::thread::spawn(move || {
                while let Ok(job) = rx.recv() {
                    let (_, key) = &job;
                    let result = decode(Path::new(&key.0), key.1).map(|pixels| {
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
            logos: logo::assets::directory().map(logo::assets::Store::start),
            ready: HashMap::new(),
            pending: HashMap::new(),
            work,
            epoch: 0,
            backpressured: false,
            completed,
            index: 0,
            bytes: 0,
        }
    }
    pub(crate) fn step(&mut self) -> bool {
        let mut changed = false;
        while let Ok(((epoch, key), image)) = self.completed.try_recv() {
            // A full queue may contain only expired work when Home reopens.
            // In that case its next completion must also unblock visible requests.
            changed |= std::mem::take(&mut self.backpressured);
            if self.pending.get(&key) != Some(&epoch) {
                continue;
            }
            self.pending.remove(&key);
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
    pub(crate) fn clear(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.backpressured = false;
        self.pending.clear();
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
        if !self.pending.contains_key(&key) {
            self.epoch = self.epoch.wrapping_add(1);
            if self.work.try_send((self.epoch, key.clone())).is_ok() {
                self.pending.insert(key, self.epoch);
            } else {
                self.backpressured = true;
            }
        }
        None
    }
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
        Size::Cover => (288, 424),
        Size::Wide if source.width() <= source.height() => return backdrop::render(&source),
        Size::Backdrop => return backdrop::render(&source),
        Size::Wide => (1920, 1080),
        Size::Icon => (112, 112),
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

    #[test]
    fn a_late_completion_cannot_replace_a_fresh_request_or_stall_a_full_queue() {
        let (work, rx) = bounded(1);
        let (tx, completed) = bounded(2);
        let mut cache = Cache {
            logos: None,
            ready: HashMap::new(),
            pending: HashMap::new(),
            work,
            epoch: 0,
            backpressured: false,
            completed,
            index: 0,
            bytes: 0,
        };
        let get = |cache: &mut Cache| cache.request("/cover", Size::Cover);
        assert!(get(&mut cache).is_none());
        cache.clear();
        assert!(get(&mut cache).is_none());
        assert!(cache.pending.is_empty());
        tx.send((rx.try_recv().unwrap(), None)).unwrap();
        assert!(cache.step());
        assert!(get(&mut cache).is_none());
        let old = rx.try_recv().unwrap();
        cache.clear();
        assert!(get(&mut cache).is_none());
        tx.send((old, None)).unwrap();
        assert!(!cache.step());
        assert_eq!(cache.pending.len(), 1);
        assert!(get(&mut cache).is_none());
        tx.send((
            rx.try_recv().unwrap(),
            Some(ArtworkFrame {
                image: Decoded::new(3, 5),
                shades: [Some(Decoded::new(2, 2)), Some(Decoded::new(1, 1))],
            }),
        ))
        .unwrap();
        assert!(cache.step());
        assert_eq!(cache.bytes, (3 * 5 + 4 + 1) * 4);
        assert_eq!(get(&mut cache).unwrap().size().width, 3);
        assert!(cache.pending.is_empty());
        cache.clear();
        assert_eq!(cache.bytes, 0);
    }
}
