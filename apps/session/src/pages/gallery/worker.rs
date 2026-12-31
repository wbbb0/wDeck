use super::*;
use image::{DynamicImage, ImageFormat, ImageReader, Limits};
use std::{
    ffi::CString,
    io::{self, Read},
    os::unix::{ffi::OsStrExt, io::FromRawFd, net::UnixStream},
    sync::atomic::{AtomicBool, Ordering},
};

pub(super) fn grant(e: &Entry, token: &Cancellation) -> Result<(File, GalleryViewer)> {
    let file = e.open()?;
    let m = file.metadata()?;
    let (width, height, duration_ms) = if e.kind == Kind::Video {
        let info = wdeck_video::probe(&file, &|| token.is_cancelled())?;
        (info.width, info.height, info.duration_ms)
    } else {
        (e.width, e.height, 0)
    };
    token.check()?;
    let v = GalleryViewer {
        id: e.id.clone(),
        source: format!("/proc/{}/fd/{}", std::process::id(), file.as_raw_fd()),
        dev: m.dev(),
        ino: m.ino(),
        size: m.size(),
        ctime: m.ctime(),
        ctime_ns: m.ctime_nsec(),
        width,
        height,
        duration_ms,
        video: e.kind == Kind::Video,
    };
    Ok((file, v))
}

pub(super) fn decode(f: &File, expected: Option<ImageFormat>) -> Result<DynamicImage> {
    ensure!(f.metadata()?.len() <= 64 * 1024 * 1024);
    let mut reader = ImageReader::new(std::io::BufReader::new(f)).with_guessed_format()?;
    ensure!(matches!(
        reader.format(),
        Some(ImageFormat::Png | ImageFormat::Jpeg)
    ));
    ensure!(expected.is_none() || reader.format() == expected);
    let mut lim = Limits::default();
    lim.max_image_width = Some(8192);
    lim.max_image_height = Some(8192);
    lim.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(lim);
    use image::ImageDecoder;
    let mut decoder = reader.into_decoder()?;
    let (w, h) = decoder.dimensions();
    ensure!(u64::from(w) * u64::from(h) <= 16_777_216);
    let orientation = decoder.orientation()?;
    let mut img = DynamicImage::from_decoder(decoder)?;
    img.apply_orientation(orientation);
    Ok(img)
}

pub(super) fn thumbnail(e: &Entry, cache: &tempfile::TempDir, c: &Cancellation) -> Thumb {
    fn render(e: &Entry, cache: &tempfile::TempDir, c: &Cancellation) -> Result<Thumb> {
        let f = e.open()?;
        let (img, duration) = match e.kind {
            Kind::Video => {
                let stop = || c.is_cancelled();
                let info = wdeck_video::probe(&f, &stop)?;
                let mut image = None;
                wdeck_video::decode(&f, info, 0, false, true, &stop, |v, _| {
                    image = image::RgbImage::from_raw(v.width, v.height, v.rgb);
                })?;
                (
                    DynamicImage::ImageRgb8(image.context("无法读取封面")?),
                    info.duration_ms,
                )
            }
            Kind::Image => {
                let img = decode(&f, None)?;
                (img.thumbnail(384, 216), 0)
            }
        };
        c.check()?;
        e.open()?;
        let mut temp = tempfile::Builder::new()
            .suffix(".jpg")
            .tempfile_in(cache.path())?;
        image::codecs::jpeg::JpegEncoder::new_with_quality(temp.as_file_mut(), 88)
            .encode_image(&img.to_rgb8())?;
        ensure!(temp.as_file().metadata()?.len() <= 384 * 1024);
        Ok(Thumb {
            image: Some(temp.into_temp_path()),
            duration,
            problem: String::new(),
        })
    }
    render(e, cache, c).unwrap_or_else(|_| Thumb {
        problem: "无法读取此媒体".into(),
        ..Default::default()
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Signal {
    Ready,
    Changed,
    Overflow,
    Invalid,
    Stopped,
}

// Dropping both endpoints interrupts either poll or a send to a full actor queue.
pub(super) struct Watch {
    _stop: UnixStream,
    _cancel: Sender<()>,
    pending: Arc<AtomicBool>,
}

impl Watch {
    pub(super) fn start(lib: Library, id: u64, tx: Sender<Report>) -> Result<Self> {
        let (stop, receiver) = UnixStream::pair()?;
        let (cancel, cancelled) = bounded(0);
        let pending = Arc::new(AtomicBool::new(false));
        let queued = pending.clone();
        thread::Builder::new()
            .name("gallery-watch".into())
            .spawn(move || {
                let send = |event| {
                    crossbeam_channel::select_biased! {
                        recv(cancelled) -> _ => false,
                        send(tx, Report::Watch(id, event)) -> result => result.is_ok(),
                    }
                };
                let terminal =
                    std::panic::catch_unwind(|| match listen(&lib, &receiver, &queued, &send) {
                        Ok(Some(Signal::Stopped)) | Err(_) => Some(if lib.open_root().is_ok() {
                            Signal::Stopped
                        } else {
                            Signal::Invalid
                        }),
                        Ok(event) => event,
                    })
                    .unwrap_or(Some(Signal::Stopped));
                if let Some(event) = terminal {
                    send(event);
                }
            })?;
        Ok(Self {
            _stop: stop,
            _cancel: cancel,
            pending,
        })
    }

    pub(super) fn acknowledge(&self) {
        self.pending.store(false, Ordering::Release);
    }
}

fn listen(
    library: &Library,
    stop: &UnixStream,
    queued: &AtomicBool,
    send: &impl Fn(Signal) -> bool,
) -> io::Result<Option<Signal>> {
    let Ok(root) = library.open_root() else {
        return Ok(Some(Signal::Invalid));
    };
    let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut file = unsafe { File::from_raw_fd(raw) };
    // Follow only our own pinned descriptor, never reopen the configured name.
    let name = CString::new(root.descriptor_location().as_os_str().as_bytes())?;
    let mask = libc::IN_CLOSE_WRITE
        | libc::IN_MOVED_TO
        | libc::IN_MOVED_FROM
        | libc::IN_DELETE
        | libc::IN_DELETE_SELF
        | libc::IN_MOVE_SELF
        | libc::IN_ONLYDIR;
    if unsafe { libc::inotify_add_watch(raw, name.as_ptr(), mask) } < 0 {
        return Err(io::Error::last_os_error());
    }
    drop(root);
    if !send(Signal::Ready) {
        return Ok(None);
    }
    let mut poll = [stop.as_raw_fd(), raw].map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    let mut buf = [0u8; 16384];
    loop {
        if unsafe { libc::poll(poll.as_mut_ptr(), 2, -1) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if poll[0].revents != 0 {
            return Ok(None);
        }
        if poll[1].revents != libc::POLLIN {
            return Ok(Some(Signal::Stopped));
        }
        let n = match file.read(&mut buf) {
            Ok(0) => return Ok(Some(Signal::Stopped)),
            Ok(n) => n,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) =>
            {
                continue
            }
            Err(e) => return Err(e),
        };
        let event = classify(&buf[..n]);
        match event {
            Signal::Invalid | Signal::Stopped => return Ok(Some(event)),
            Signal::Overflow if library.open_root().is_err() => return Ok(Some(Signal::Invalid)),
            Signal::Changed if queued.swap(true, Ordering::AcqRel) => continue,
            _ => (),
        }
        if !send(event) {
            return Ok(None);
        }
    }
}

fn classify(mut bytes: &[u8]) -> Signal {
    let mut mask = 0;
    while !bytes.is_empty() {
        let size = std::mem::size_of::<libc::inotify_event>();
        if bytes.len() < size {
            return Signal::Stopped;
        }
        // The kernel appends a variable length padded name to each header.
        let event = unsafe {
            bytes
                .as_ptr()
                .cast::<libc::inotify_event>()
                .read_unaligned()
        };
        mask |= event.mask;
        let Some(rest) = bytes[size..].get(event.len as usize..) else {
            return Signal::Stopped;
        };
        bytes = rest;
    }
    if mask & (libc::IN_MOVE_SELF | libc::IN_DELETE_SELF | libc::IN_UNMOUNT) != 0 {
        Signal::Invalid
    } else if mask & libc::IN_IGNORED != 0 {
        Signal::Stopped
    } else if mask & libc::IN_Q_OVERFLOW != 0 {
        Signal::Overflow
    } else {
        Signal::Changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn inotify_batch_includes_padded_names_and_late_invalidation() {
        let mut batch = vec![];
        for (mask, len, expected) in [
            (libc::IN_CLOSE_WRITE, 16u32, Signal::Changed),
            (libc::IN_MOVED_TO, 48, Signal::Changed),
            (libc::IN_Q_OVERFLOW, 0, Signal::Overflow),
            (libc::IN_IGNORED, 0, Signal::Stopped),
            (libc::IN_MOVE_SELF, 0, Signal::Invalid),
        ] {
            for value in [0, mask, 0, len] {
                batch.extend(value.to_ne_bytes());
            }
            batch.resize(batch.len() + len as usize, 0);
            assert_eq!(classify(&batch), expected);
        }
        assert_eq!(classify(&batch[..20]), Signal::Stopped);
    }

    fn setup() -> Result<(tempfile::TempDir, Library, PathBuf)> {
        let tmp = tempfile::tempdir()?;
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;
        let root = tmp.path().join("Pictures/wDeck");
        let lib = Library::new(root.clone(), tmp.path().to_owned());
        Ok((tmp, lib, root))
    }

    fn event(rx: &Receiver<Report>, id: u64, expected: Signal) -> Result<()> {
        let Report::Watch(actual, signal) = rx.recv_timeout(Duration::from_secs(3))? else {
            anyhow::bail!("unexpected reply");
        };
        assert_eq!((actual, signal), (id, expected));
        Ok(())
    }

    #[test]
    fn ready_precedes_scan_and_bursts_coalesce_until_acknowledged() -> Result<()> {
        let (tmp, lib, root) = setup()?;
        let (tx, rx) = bounded(12);
        let watch = Watch::start(lib.clone(), 1, tx.clone())?;
        event(&rx, 1, Signal::Ready)?;
        image::RgbImage::new(4, 8).save(root.join("early.png"))?;
        for i in 0..64 {
            fs::write(root.join(format!("{i}.tmp")), [])?;
        }
        event(&rx, 1, Signal::Changed)?;
        assert_eq!(lib.scan(&Cancellation::default())?.len(), 1);
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
        watch.acknowledge();
        fs::remove_file(root.join("early.png"))?;
        event(&rx, 1, Signal::Changed)?;
        let moved = tmp.path().join("old");
        fs::rename(&root, &moved)?;
        event(&rx, 1, Signal::Invalid)?;
        fs::create_dir(&root)?;
        let _rejected = Watch::start(lib.clone(), 2, tx.clone())?;
        event(&rx, 2, Signal::Invalid)?;
        assert!(lib.open_root().is_err());
        fs::write(moved.join("late.tmp"), [])?;
        fs::rename(&root, tmp.path().join("replacement"))?;
        fs::rename(moved, &root)?;
        let _restored = Watch::start(lib, 3, tx)?;
        event(&rx, 3, Signal::Ready)?;
        fs::write(root.join("new.tmp"), [])?;
        event(&rx, 3, Signal::Changed)?;
        Ok(())
    }

    #[test]
    fn rapid_retirement_interrupts_poll_and_full_queue() -> Result<()> {
        let (_tmp, lib, _root) = setup()?;
        let counts = || -> Result<(usize, usize)> {
            Ok((
                fs::read_dir("/proc/self/task")?.count(),
                fs::read_dir("/proc/self/fd")?.count(),
            ))
        };
        let before = counts()?;
        for id in 0..64 {
            let (tx, rx) = bounded(1);
            if id % 2 == 0 {
                tx.send(Report::Watch(0, Signal::Stopped))?;
            }
            let watch = Watch::start(lib.clone(), id, tx)?;
            if id % 2 == 1 {
                event(&rx, id, Signal::Ready)?;
            }
            drop(watch);
            if id % 2 == 0 {
                event(&rx, 0, Signal::Stopped)?;
            }
            assert!(matches!(
                rx.recv_timeout(Duration::from_secs(3)),
                Err(crossbeam_channel::RecvTimeoutError::Disconnected)
            ));
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        while before.0 == 2 && counts()? != before && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        eprintln!(
            "gallery watch cycles=64 threads/fds {:?} -> {:?}",
            before,
            counts()?
        );
        Ok(())
    }
}
