use super::*;
use publication::Record;
use sha2::{Digest, Sha256};
use std::io::{BufReader, Seek, SeekFrom};

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};

/// The actor invalidates a retention snapshot before admitting any new
/// filesystem mutation. An obsolete scan can still display its results but
/// cannot erase an index entry needed by a newer operation.
pub struct Retention {
    keys: HashSet<String>,
    epoch: Arc<AtomicU64>,
    serial: u64,
}

impl Retention {
    pub fn new(keys: HashSet<String>, epoch: Arc<AtomicU64>) -> Self {
        Self {
            keys,
            serial: epoch.load(Ordering::Acquire),
            epoch,
        }
    }
    fn current(&self) -> bool {
        self.epoch.load(Ordering::Acquire) == self.serial
    }
}

impl Library {
    pub fn scan(&self, cancel: &Cancellation) -> Result<Vec<Entry>> {
        self.scan_retaining(cancel, None)
    }

    pub fn scan_retaining(
        &self,
        cancel: &Cancellation,
        retention: Option<&Retention>,
    ) -> Result<Vec<Entry>> {
        cancel.check()?;
        let store = self.open()?;
        store.recover(cancel)?;
        let mut result = Vec::new();
        let before = Stamp::of(&store.dir.metadata()?);
        let mut names = store.dir.entries(MAX_INDEX + 1)?;
        names.retain(|n| n != ".wdeck-staging");
        ensure!(names.len() <= MAX_INDEX, "media directory exceeds limit");
        for name in &names {
            cancel.check()?;
            let Some(name) = name.to_str() else { continue };
            if name.chars().any(char::is_control) || name.starts_with('.') {
                continue;
            }
            let ext = Path::new(name)
                .extension()
                .and_then(OsStr::to_str)
                .unwrap_or_default()
                .to_ascii_lowercase();
            let entry = match ext.as_str() {
                "png" | "jpeg" | "jpg" => store.external(name, Kind::Image),
                "mp4" => store.external(name, Kind::Video),
                _ if name.starts_with("wDeck-") && name.len() == 38 => {
                    let Ok(record) = read_record::<Record>(&store.index, name) else {
                        continue;
                    };
                    if record.name() != name {
                        continue;
                    }
                    store.owned(&record)
                }
                _ => continue,
            };
            if let Ok(entry) = entry {
                result.push(entry);
            }
        }
        store.root.open()?;
        if let Some(retention) = retention.filter(|r| r.current()) {
            if before == Stamp::of(&store.dir.metadata()?) {
                store.prune(&names, retention, cancel)?;
            }
        }
        result.sort_unstable_by(|a, b| {
            b.captured_ms
                .cmp(&a.captured_ms)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(result)
    }
}

impl OpenLibrary {
    fn prune(
        &self,
        names: &[std::ffi::OsString],
        retention: &Retention,
        cancel: &Cancellation,
    ) -> Result<()> {
        let mut changed = false;
        for item in self.index.read_dir()? {
            cancel.check()?;
            let leaf = item?.file_name();
            let Some(key) = leaf.to_str().and_then(|s| s.strip_prefix("wDeck-")) else {
                continue;
            };
            if key.len() != 32 || retention.keys.contains(key) || names.binary_search(&leaf).is_ok()
            {
                continue;
            }
            let name = leaf.to_str().context("invalid media index")?;
            let Ok(record) = read_record::<Record>(&self.index, name) else {
                continue;
            };
            if record.name() != name || self.pending.has_name(&leaf)? || self.dir.has_name(&leaf)? {
                continue;
            }
            self.root.open()?;
            if !retention.current() {
                break;
            }
            self.index.unlink(&leaf, false)?;
            changed = true;
        }
        if changed {
            self.index.sync()?;
        }
        Ok(())
    }

    pub(super) fn owned(&self, record: &Record) -> Result<Entry> {
        let folder = record.name();
        let dir = self.dir.child(OsStr::new(&folder))?;
        let folder_stamp = Stamp::of(&dir.metadata()?);
        ensure!(
            folder_stamp.object().1 == record.folder.object().1,
            "media package replaced"
        );
        let name = record.image();
        let image = regular(&dir, &name)?;
        let meta = image.metadata()?;
        let stamp = Stamp::of(&meta);
        ensure!(stamp.same_after_remount(record.image), "media replaced");
        let json = record.json();
        let sidecar = regular(&dir, &json).and_then(|f| Ok(f.metadata()?)).ok();
        let trashable = folder_stamp.same_after_rename(record.folder)
            && pair(&dir, &name, &json)
            && sidecar
                .as_ref()
                .is_some_and(|m| Stamp::of(m).same_after_remount(record.json));
        // The durable index keeps the original display data even after an
        // external JSON deletion. The missing file never authorizes recycling.
        let md = &record.metadata;
        Ok(Entry {
            id: md.uuid.simple().to_string(),
            root: self.root.clone(),
            kind: Kind::Image,
            title: md
                .shot
                .game
                .as_ref()
                .map_or_else(|| "系统".into(), |g| g.title.clone()),
            captured_ms: md.shot.captured_ms,
            width: md.width,
            height: md.height,
            bytes: meta.len()
                + sidecar
                    .as_ref()
                    .filter(|_| trashable)
                    .map_or(0, |m| m.len()),
            name,
            image: stamp,
            package: Some(Box::new(Package {
                folder,
                folder_stamp,
                json: sidecar.as_ref().map_or(record.json, Stamp::of),
            })),
            trashable,
        })
    }

    fn external(&self, name: &str, kind: Kind) -> Result<Entry> {
        let mut file = regular(&self.dir, name)?;
        let meta = file.metadata()?;
        let stamp = Stamp::of(&meta);
        let mut hash = Sha256::new();
        // Device numbers can change after a reboot. Bind the permanent
        // local root and file revision, leaving transient mount checks to open.
        hash.update(serde_json::to_vec(&(
            &self.root.identity,
            name,
            meta.ino(),
            meta.ctime(),
            meta.ctime_nsec(),
            meta.mtime(),
            meta.mtime_nsec(),
            meta.len(),
        ))?);
        let mut id = [0; 16];
        id.copy_from_slice(&hash.finalize()[..16]);
        let modified = meta
            .mtime()
            .saturating_mul(1000)
            .saturating_add(meta.mtime_nsec() / 1_000_000);
        let (width, height, recorded) = match kind {
            Kind::Video => movie_info(&mut file).unwrap_or_default(),
            Kind::Image => {
                let mut bytes = Vec::with_capacity(4096);
                (&file).take(4096).read_to_end(&mut bytes)?;
                let size = if bytes.starts_with(b"\x89PNG\r\n\x1a\n")
                    && bytes.get(12..16) == Some(b"IHDR")
                {
                    bytes
                        .get(16..24)
                        .map(|v| {
                            (
                                u32::from_be_bytes([v[0], v[1], v[2], v[3]]),
                                u32::from_be_bytes([v[4], v[5], v[6], v[7]]),
                            )
                        })
                        .filter(|(w, h)| (1..=32_768).contains(w) && (1..=32_768).contains(h))
                } else {
                    dimensions(&bytes).or_else(|| {
                        if !bytes.starts_with(&[0xff, 0xd8]) {
                            return None;
                        }
                        (&file).take(64 * 1024).read_to_end(&mut bytes).ok()?;
                        dimensions(&bytes)
                    })
                };
                let (w, h) = size.unwrap_or_default();
                (w, h, embedded_time(&bytes))
            }
        };
        ensure!(Stamp::of(&file.metadata()?) == stamp, "media changed");
        Ok(Entry {
            id: Uuid::from_bytes(id).simple().to_string(),
            kind,
            title: name.to_owned(),
            captured_ms: recorded.unwrap_or(modified),
            width,
            height,
            bytes: meta.len(),
            root: self.root.clone(),
            name: name.to_owned(),
            image: stamp,
            package: None,
            trashable: relocation::owned(&meta).is_ok()
                && crate::names::component_key(name).is_ok(),
        })
    }
}

fn dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    let format = image::guess_format(bytes).ok()?;
    if !matches!(format, image::ImageFormat::Png | image::ImageFormat::Jpeg) {
        return None;
    }
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(32_768);
    limits.max_image_height = Some(32_768);
    limits.max_alloc = Some(1024 * 1024);
    reader.limits(limits);
    reader.into_dimensions().ok()
}

fn valid_time(ms: i64) -> Option<i64> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis();
    (ms > 0 && ms as u128 <= now + 86_400_000).then_some(ms)
}

// Only accept our bounded XMP timestamp as display data. Never consume an
// embedded UUID, path, installation or accompanying file indication.
fn embedded_time(bytes: &[u8]) -> Option<i64> {
    let needle = b"urn:wdeck:capture:1";
    let start = bytes.windows(needle.len()).position(|s| s == needle)?;
    let slice = &bytes[start..bytes.len().min(start + 256)];
    let end = slice.iter().position(|b| *b == b'>')?;
    let text = std::str::from_utf8(&slice[..end]).ok()?;
    valid_time(
        text.split_once("wd:capturedMs=\"")?
            .1
            .split_once('"')?
            .0
            .parse()
            .ok()?,
    )
}

// Skip media data by length. The number of visited boxes is bounded even
// for a malformed container. Decoding is exclusively the player's job.
fn movie_info(file: &mut File) -> Option<(u32, u32, Option<i64>)> {
    let size = file.metadata().ok()?.len();
    let mut reader = BufReader::new(file);
    let mut regions = vec![(0, size, 0)];
    let mut remaining = 256usize;
    let mut time = None;
    let mut width = 0;
    let mut height = 0;
    while let Some((mut pos, end, level)) = regions.pop() {
        while end.checked_sub(pos)? >= 8 {
            remaining = remaining.checked_sub(1)?;
            reader.seek(SeekFrom::Start(pos)).ok()?;
            let mut header = [0; 8];
            reader.read_exact(&mut header).ok()?;
            let length = u32::from_be_bytes(header[..4].try_into().ok()?);
            let length = match length {
                0 => end - pos,
                1 => {
                    let mut ext = [0; 8];
                    reader.read_exact(&mut ext).ok()?;
                    u64::from_be_bytes(ext)
                }
                n => u64::from(n),
            };
            let from = reader.stream_position().ok()?;
            pos = pos.checked_add(length)?;
            if pos < from || pos > end {
                return None;
            }
            match (&header[4..], level) {
                (b"moov", 0) | (b"trak", 1) => regions.push((from, pos, level + 1)),
                (b"mvhd", 1) if pos - from >= 12 => {
                    let mut buf = [0; 12];
                    reader.read_exact(&mut buf).ok()?;
                    let created = match buf[0] {
                        0 => i64::from(u32::from_be_bytes(buf[4..8].try_into().ok()?)),
                        1 => i64::from_be_bytes(buf[4..].try_into().ok()?),
                        _ => continue,
                    };
                    time = created
                        .checked_sub(2_082_844_800)
                        .and_then(|s| s.checked_mul(1000))
                        .and_then(valid_time);
                }
                (b"tkhd", 2) if pos - from >= 84 => {
                    reader.seek(SeekFrom::Start(pos - 8)).ok()?;
                    let mut buf = [0; 8];
                    reader.read_exact(&mut buf).ok()?;
                    let w = u32::from(u16::from_be_bytes([buf[0], buf[1]]));
                    let h = u32::from(u16::from_be_bytes([buf[4], buf[5]]));
                    if w * h > width * height {
                        (width, height) = (w, h);
                    }
                }
                _ => {}
            }
        }
    }
    Some((width, height, time))
}
