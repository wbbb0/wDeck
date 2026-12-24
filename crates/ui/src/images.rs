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

#[derive(Clone, Copy, Eq, PartialEq, Hash, Debug)]
pub enum Size {
    Cover,
    Wide,
    Backdrop,
    Icon,
    Detail,
}

type Key = (String, Size);
struct Pixels {
    w: u32,
    h: u32,
    rgba: Vec<u8>,
}
struct Entry {
    used: u64,
    image: Image,
    bytes: usize,
}
pub(crate) struct Cache {
    ready: HashMap<Key, Entry>,
    pending: HashSet<Key>,
    work: Sender<Key>,
    index: u64,
    bytes: usize,
    completed: crossbeam_channel::Receiver<(Key, Option<Pixels>)>,
}
const MAX_BYTES: usize = 60 * 1024 * 1024;

impl super::Context {
    /// Pending work leaves the current frame in place for a single crossfade.
    /// Missing or failed artwork resolves to an empty image, clearing stale art.
    pub fn backdrop(&mut self, art: &Artwork) -> Option<Image> {
        if !art.hero.is_empty() {
            let image = self.art.request(&art.hero, Size::Wide)?;
            if image.size().width > 0 {
                return Some(image);
            }
        }
        self.art.request(&art.cover, Size::Backdrop)
    }
}

impl Cache {
    pub(crate) fn new() -> Self {
        let (work, rx) = bounded::<Key>(52);
        let (writer, completed) = bounded(5);
        let rx = Arc::new(rx);
        for _ in 0..2 {
            let (rx, writer) = (rx.clone(), writer.clone());
            std::thread::spawn(move || {
                while let Ok(key) = rx.recv() {
                    let result = decode(Path::new(&key.0), key.1);
                    if writer.send((key, result)).is_err() {
                        break;
                    }
                    if slint::invoke_from_event_loop(super::images_ready).is_err() {
                        break;
                    }
                }
            });
        }
        Self {
            ready: HashMap::new(),
            pending: HashSet::new(),
            work,
            completed,
            index: 0,
            bytes: 0,
        }
    }
    pub(crate) fn step(&mut self) -> bool {
        let mut changed = false;
        while let Ok((key, image)) = self.completed.try_recv() {
            if !self.pending.remove(&key) {
                continue;
            }
            let (bytes, image) = if let Some(buf) = image {
                let bytes = buf.rgba.len();
                let data = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
                    buf.rgba.as_slice(),
                    buf.w,
                    buf.h,
                );
                (bytes, Image::from_rgba8(data))
            } else {
                (0, Image::default())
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
                    image,
                    used: self.index,
                    bytes,
                },
            );
            changed = true;
        }
        changed
    }
    pub(crate) fn clear(&mut self) {
        self.pending.clear();
        self.ready.clear();
        self.bytes = 0;
    }
    pub(crate) fn get(&mut self, path: &str, size: Size) -> Image {
        self.request(path, size).unwrap_or_default()
    }
    fn request(&mut self, path: &str, size: Size) -> Option<Image> {
        if path.is_empty() {
            return Some(Image::default());
        }
        let key = (path.to_owned(), size);
        self.index += 1;
        if let Some(item) = self.ready.get_mut(&key) {
            item.used = self.index;
            return Some(item.image.clone());
        }
        if !self.pending.contains(&key) && self.work.try_send(key.clone()).is_ok() {
            self.pending.insert(key);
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
        Size::Detail => (720, 850),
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
