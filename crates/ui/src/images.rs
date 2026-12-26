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
    Logo,
}

type Key = (String, Size);
type Decoded = SharedPixelBuffer<Rgba8Pixel>;
type Job = (u64, Key);
struct Pixels {
    w: u32,
    h: u32,
    rgba: Vec<u8>,
}
struct Entry {
    used: u64,
    image: Image,
    contrast: f32,
    bytes: usize,
}
pub(crate) struct Cache {
    ready: HashMap<Key, Entry>,
    pending: HashSet<Key>,
    work: Sender<Job>,
    epoch: u64,
    backpressured: bool,
    index: u64,
    bytes: usize,
    completed: crossbeam_channel::Receiver<(Job, Option<(Decoded, f32)>)>,
}
const MAX_BYTES: usize = 60 * 1024 * 1024;

// Signed strength of the local backing. Transparent margins contribute
// nothing; alpha squared reduces the influence of soft drop shadows.
fn logo_contrast(rgba: &[u8]) -> f32 {
    let (mut total, mut sum) = (0u64, 0u64);
    for pixel in rgba
        .as_chunks::<4>()
        .0
        .iter()
        .step_by((rgba.len() / 4).div_ceil(8192).max(1))
    {
        let [r, g, b, a] = pixel.map(u64::from);
        let weight = a * a;
        total += weight;
        sum += weight * (54 * r + 183 * g + 19 * b);
    }
    if total == 0 {
        return 0.0;
    }
    let luma = sum as f32 / total as f32 / 256.0;
    ((122.0 - luma) / 62.0).clamp(-1.0, 1.0)
}

impl super::Context {
    pub fn game_logo(&mut self, path: &str) -> (Image, f32) {
        self.art
            .request_with_contrast(path, Size::Logo)
            .unwrap_or_default()
    }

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
        let (work, rx) = bounded::<Job>(52);
        let (writer, completed) = bounded(5);
        let rx = Arc::new(rx);
        for _ in 0..2 {
            let (rx, writer) = (rx.clone(), writer.clone());
            std::thread::spawn(move || {
                while let Ok(job) = rx.recv() {
                    let (_, key) = &job;
                    let result = decode(Path::new(&key.0), key.1).map(|pixels| {
                        (
                            Decoded::clone_from_slice(pixels.rgba.as_slice(), pixels.w, pixels.h),
                            if key.1 == Size::Logo {
                                logo_contrast(&pixels.rgba)
                            } else {
                                0.0
                            },
                        )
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
            ready: HashMap::new(),
            pending: HashSet::new(),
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
            if epoch != self.epoch || !self.pending.remove(&key) {
                continue;
            }
            let (bytes, image, contrast) = if let Some((buf, contrast)) = image {
                (buf.as_bytes().len(), Image::from_rgba8(buf), contrast)
            } else {
                (0, Image::default(), 0.0)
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
                    contrast,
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
        self.request_with_contrast(path, size).map(|v| v.0)
    }
    fn request_with_contrast(&mut self, path: &str, size: Size) -> Option<(Image, f32)> {
        if path.is_empty() {
            return Some((Image::default(), 0.0));
        }
        let key = (path.to_owned(), size);
        self.index += 1;
        if let Some(item) = self.ready.get_mut(&key) {
            item.used = self.index;
            return Some((item.image.clone(), item.contrast));
        }
        if !self.pending.contains(&key) {
            if self.work.try_send((self.epoch, key.clone())).is_ok() {
                self.pending.insert(key);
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
        Size::Detail | Size::Logo => (720, 850),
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
    fn logo_contrast_ignores_padding_and_faint_shadows() {
        assert_eq!(logo_contrast(&[0, 0, 0, 0]), 0.0);
        assert_eq!(logo_contrast(&[255, 255, 255, 0, 35, 18, 12, 255]), 1.0);
        assert_eq!(logo_contrast(&[0, 0, 0, 50, 240, 236, 230, 255]), -1.0);
        assert!(logo_contrast(&[122, 122, 122, 255]).abs() < 0.01);
    }
    #[test]
    fn a_late_completion_cannot_replace_a_fresh_request_or_stall_a_full_queue() {
        let (work, rx) = bounded(1);
        let (tx, completed) = bounded(2);
        let mut cache = Cache {
            ready: HashMap::new(),
            pending: HashSet::new(),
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
        tx.send((rx.try_recv().unwrap(), Some((Decoded::new(3, 5), 0.0))))
            .unwrap();
        assert!(cache.step());
        assert_eq!(cache.bytes, 3 * 5 * 4);
        assert_eq!(get(&mut cache).unwrap().size().width, 3);
        assert!(cache.pending.is_empty());
        cache.clear();
        assert_eq!(cache.bytes, 0);
    }
}
