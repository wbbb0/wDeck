use super::*;
use std::{
    collections::VecDeque,
    io::{self, Cursor, Seek, SeekFrom},
    os::unix::fs::FileExt,
};
use wdeck_storage::fs::{Dir, Stamp};

pub(super) fn format(file: &File) -> Result<Option<MediaType>> {
    let mut header = [0; 12];
    let n = file.read_at(&mut header, 0)?;
    let bytes = &header[..n];
    Ok(if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(MediaType::Png)
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some(MediaType::Jpeg)
    } else if bytes.get(4..8) == Some(b"ftyp") {
        Some(MediaType::Mp4)
    } else {
        None
    })
}

pub(super) fn suffix(kind: MediaType) -> &'static str {
    match kind {
        MediaType::Png => "png",
        MediaType::Jpeg => "jpg",
        MediaType::Mp4 => "mp4",
    }
}

impl Item {
    fn open(&self) -> Result<File> {
        self.entry.open().map_err(|_| Failure::Expired)
    }
    fn inspect(&self) -> Result<(u64, Option<MediaType>)> {
        let file = self.open()?;
        let size = file.metadata()?.len();
        let media =
            format(&file)?.filter(|ty| (*ty == MediaType::Mp4) == (self.entry.kind == Kind::Video));
        Ok((size, media))
    }
    fn label(&self) -> String {
        let seconds = self.entry.captured_ms.div_euclid(1000);
        let mut tm = std::mem::MaybeUninit::uninit();
        // localtime_r initializes tm on success and uses caller-owned storage.
        let date = if unsafe { libc::localtime_r(&seconds, tm.as_mut_ptr()) }.is_null() {
            self.entry.captured_ms.to_string()
        } else {
            let tm = unsafe { tm.assume_init() };
            format!(
                "{:04}-{:02}-{:02} {:02}-{:02}-{:02}",
                tm.tm_year + 1900,
                tm.tm_mon + 1,
                tm.tm_mday,
                tm.tm_hour,
                tm.tm_min,
                tm.tm_sec
            )
        };
        let kind = match self.entry.kind {
            Kind::Image => "图片",
            Kind::Video => "视频",
        };
        format!("{kind} {date}")
    }

    pub(super) fn row(&self, selection: bool) -> Value {
        let kind = match self.entry.kind {
            Kind::Image => "image",
            Kind::Video => "video",
        };
        let mut row = json!({"id":self.handle,"name":self.label(),"kind":kind,"actions":[]});
        if let Ok((size, media)) = self.inspect() {
            let mut actions = vec!["download"];
            if media.is_some() {
                actions.push("preview")
            }
            if !selection && self.entry.can_trash() {
                actions.push("trash")
            }
            if self.entry.width > 0 && self.entry.height > 0 {
                row["note"] = json!(format!("{} × {}", self.entry.width, self.entry.height));
            }
            row["size"] = json!(size);
            row["actions"] = json!(actions);
        } else {
            row["note"] = json!("文件已失效");
        }
        row
    }
    pub(super) fn original(
        self: Arc<Self>,
        cancel: &Cancellation,
        inline: bool,
    ) -> Result<Download> {
        let (len, content) = self.inspect()?;
        if inline && content.is_none() {
            return Err(Failure::Invalid);
        }
        let name = format!(
            "{}-{}.{}",
            self.label(),
            self.handle,
            content.map_or("bin", suffix)
        );
        live(cancel)?;
        Ok(Download {
            name,
            content,
            len,
            reader: Box::new(Original {
                item: self,
                cancel: cancel.clone(),
                opened: None,
            }),
        })
    }
}

// A ZIP holds every selected item but opens only its current member. Check
// pinned handles on each chunk without re-resolving the mount and full path.
struct Pinned {
    file: File,
    image: Stamp,
    package: Option<(Dir, Stamp)>,
}
impl Pinned {
    fn open(item: &Item) -> io::Result<Self> {
        let (file, dir) = item
            .entry
            .open_pinned()
            .map_err(|_| io::ErrorKind::InvalidData)?;
        let image = Stamp::of(&file.metadata()?);
        let package = if let Some(dir) = dir {
            let stamp = Stamp::of(&dir.metadata()?);
            Some((dir, stamp))
        } else {
            None
        };
        // The stamps above have to describe precisely the authorized version.
        item.entry.open().map_err(|_| io::ErrorKind::InvalidData)?;
        Ok(Self {
            file,
            image,
            package,
        })
    }
    fn check(&self, cancel: &Cancellation) -> io::Result<()> {
        if cancel.is_cancelled() {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        if Stamp::of(&self.file.metadata()?) != self.image {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if let Some((dir, stamp)) = &self.package {
            if Stamp::of(&dir.metadata()?) != *stamp {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        Ok(())
    }
}
struct Original {
    item: Arc<Item>,
    cancel: Cancellation,
    opened: Option<Box<Pinned>>,
}
impl Original {
    fn checked(&mut self) -> io::Result<&mut Pinned> {
        if self.cancel.is_cancelled() {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        if self.opened.is_none() {
            self.opened = Some(Box::new(Pinned::open(&self.item)?));
        }
        let current = self.opened.as_mut().ok_or(io::ErrorKind::InvalidData)?;
        current.check(&self.cancel)?;
        Ok(current)
    }
}
impl Read for Original {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.checked()?.file.read(buf)?;
        self.checked()?;
        Ok(n)
    }
}
impl Seek for Original {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.checked()?.file.seek(to)
    }
}

#[derive(Default)]
pub(super) struct Thumbs(VecDeque<(String, Arc<[u8]>)>);

struct Thumbnail {
    pinned: Pinned,
    cancel: Cancellation,
    jpeg: Cursor<Arc<[u8]>>,
}
impl Read for Thumbnail {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.pinned.check(&self.cancel)?;
        self.jpeg.read(buf)
    }
}
impl Seek for Thumbnail {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.pinned.check(&self.cancel)?;
        self.jpeg.seek(to)
    }
}

impl Media {
    pub(super) fn thumbnail(&self, item: Arc<Item>) -> Result<Download> {
        let mut thumbs = lock(&self.thumbs);
        live(&self.cancel)?;
        item.open()?;
        let jpeg = if let Some((_, bytes)) = thumbs.0.iter().find(|(id, _)| id == &item.handle) {
            bytes.clone()
        } else {
            let bytes = self.authority.thumbnail(&item.entry, &self.cancel)?;
            if bytes.len() > 384 * 1024 || !bytes.starts_with(b"\xff\xd8\xff") {
                return Err(Failure::Invalid);
            }
            live(&self.cancel)?;
            item.open()?;
            let jpeg: Arc<[u8]> = bytes.into();
            while thumbs.0.len() >= 24 {
                thumbs.0.pop_front();
            }
            thumbs.0.push_back((item.handle.clone(), jpeg.clone()));
            jpeg
        };
        Ok(Download {
            name: "thumbnail.jpg".into(),
            content: Some(MediaType::Jpeg),
            len: jpeg.len() as u64,
            reader: Box::new(Thumbnail {
                pinned: Pinned::open(&item)?,
                cancel: self.cancel.clone(),
                jpeg: Cursor::new(jpeg),
            }),
        })
    }
}
