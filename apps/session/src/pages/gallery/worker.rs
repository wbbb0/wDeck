use super::*;
use image::{DynamicImage, ImageFormat, ImageReader, Limits};
use std::{
    ffi::CString,
    io::{self, Read},
    os::unix::{ffi::OsStrExt, io::FromRawFd, net::UnixStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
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
    Partial,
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

// Only the last activation needs registration if opening a previous root
// is still blocked. The worker exits as soon as there is no successor.
#[derive(Default)]
pub(super) struct Registrar(Arc<Mutex<Slot>>);

#[derive(Default)]
struct Slot {
    running: bool,
    next: Option<Box<dyn FnOnce() + Send>>,
}

impl Registrar {
    pub(super) fn start(&self, lib: Library, id: u64, tx: Sender<Report>) -> Result<Watch> {
        let (stop, receiver) = UnixStream::pair()?;
        let (cancel, cancelled) = bounded(0);
        let pending = Arc::new(AtomicBool::new(false));
        let queued = pending.clone();
        self.schedule(Box::new(move || {
            if cancelled.try_recv() == Err(crossbeam_channel::TryRecvError::Disconnected) {
                return;
            }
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
        }))?;
        Ok(Watch {
            _stop: stop,
            _cancel: cancel,
            pending,
        })
    }

    fn schedule(&self, job: Box<dyn FnOnce() + Send>) -> io::Result<()> {
        let mut slot = self.0.lock().unwrap();
        if slot.running {
            slot.next = Some(job);
        } else {
            let shared = self.0.clone();
            thread::Builder::new()
                .name("gallery-watch".into())
                .spawn(move || {
                    let mut current = job;
                    loop {
                        current();
                        let mut slot = shared.lock().unwrap();
                        let Some(next) = slot.next.take() else {
                            slot.running = false;
                            return;
                        };
                        current = next;
                    }
                })?;
            slot.running = true;
        }
        Ok(())
    }
}

impl Watch {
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
    // Moving an ancestor does not generate IN_MOVE_SELF on its children.
    // Climb from the pinned descriptor and observe only the ancestors
    // themselves. Sibling activity must not trigger gallery scans.
    let identity = (root.identity()?, root.mount_id()?);
    let mut dir = root;
    let mut coverage = Signal::Ready;
    let mut mask = libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO | libc::IN_MOVED_FROM | libc::IN_DELETE;
    loop {
        let descriptor = dir.descriptor_location();
        let name = CString::new(descriptor.as_os_str().as_bytes())?;
        let flags =
            mask | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_ONLYDIR | libc::IN_MASK_ADD;
        if unsafe { libc::inotify_add_watch(raw, name.as_ptr(), flags) } < 0 {
            if mask != 0 {
                return Err(io::Error::last_os_error());
            }
            // Traversal does not imply permission to watch. Keep the root
            // and other successful marks, but never grant a lasting share.
            coverage = Signal::Partial;
        }
        use std::os::unix::fs::OpenOptionsExt;
        let parent = File::options()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY)
            .open(descriptor.join(".."))
            .and_then(wdeck_storage::fs::Dir::from_file);
        let Ok(parent) = parent else {
            coverage = Signal::Partial;
            break;
        };
        if parent.identity()? == dir.identity()? && parent.mount_id()? == dir.mount_id()? {
            break;
        }
        dir = parent;
        mask = 0;
    }
    drop(dir);
    let Ok(verified) = library.open_root() else {
        return Ok(Some(Signal::Invalid));
    };
    if (verified.identity()?, verified.mount_id()?) != identity {
        return Ok(Some(Signal::Invalid));
    }
    drop(verified);
    if !send(coverage) {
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
        let registrar = Registrar::default();
        let watch = registrar.start(lib.clone(), 1, tx.clone())?;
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
        let _rejected = registrar.start(lib.clone(), 2, tx.clone())?;
        event(&rx, 2, Signal::Invalid)?;
        assert!(lib.open_root().is_err());
        fs::write(moved.join("late.tmp"), [])?;
        fs::rename(&root, tmp.path().join("replacement"))?;
        fs::rename(moved, &root)?;
        let _restored = registrar.start(lib, 3, tx)?;
        event(&rx, 3, Signal::Ready)?;
        fs::write(root.join("new.tmp"), [])?;
        event(&rx, 3, Signal::Changed)?;
        Ok(())
    }

    #[test]
    fn moving_an_ancestor_retires_the_bound_watch_even_without_child_writes() -> Result<()> {
        let (tmp, lib, root) = setup()?;
        let (tx, rx) = bounded(12);
        let registrar = Registrar::default();
        let _watch = registrar.start(lib.clone(), 1, tx.clone())?;
        event(&rx, 1, Signal::Ready)?;
        let pictures = root.parent().unwrap();
        let moved = tmp.path().join("old-pictures");
        fs::rename(pictures, &moved)?;
        fs::create_dir_all(&root)?;
        event(&rx, 1, Signal::Invalid)?;
        assert!(lib.open_root().is_err());
        fs::rename(pictures, tmp.path().join("replacement"))?;
        fs::rename(moved, pictures)?;
        let _restored = registrar.start(lib, 2, tx)?;
        event(&rx, 2, Signal::Ready)?;
        fs::write(pictures.join("unrelated"), [])?;
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
        fs::write(root.join("inside"), [])?;
        event(&rx, 2, Signal::Changed)?;
        Ok(())
    }

    #[test]
    fn traverse_only_parent_keeps_child_events_without_full_coverage() -> Result<()> {
        let (tmp, lib, root) = setup()?;
        lib.open_root()?;
        let pictures = root.parent().unwrap();
        fs::set_permissions(pictures, fs::Permissions::from_mode(0o100))?;
        if File::open(pictures).is_ok() {
            // Run the permission check without the root process's DAC bypass.
            fs::set_permissions(pictures, fs::Permissions::from_mode(0o700))?;
            ensure!(
                !crate::enabled("WD_GALLERY_NO_DAC"),
                "requires ordinary directory permissions"
            );
            let status = std::process::Command::new("setpriv")
                .env("WD_GALLERY_NO_DAC", "1")
                .arg("--bounding-set=-dac_override,-dac_read_search")
                .arg(std::env::current_exe()?)
                .args(["--exact", thread::current().name().unwrap(), "--nocapture"])
                .status()?;
            ensure!(status.success());
            return Ok(());
        }
        let (tx, rx) = bounded(12);
        let registrar = Registrar::default();
        let _watch = registrar.start(lib.clone(), 1, tx)?;
        lib.open_root()?;
        assert!(lib.scan(&Cancellation::default())?.is_empty());
        let ready = rx.recv_timeout(Duration::from_secs(3))?;
        fs::write(root.join("late"), [])?;
        fs::set_permissions(pictures, fs::Permissions::from_mode(0o700))?;
        assert!(matches!(ready, Report::Watch(1, Signal::Partial)));
        event(&rx, 1, Signal::Changed)?;
        fs::rename(&root, tmp.path().join("old"))?;
        event(&rx, 1, Signal::Invalid)?;
        Ok(())
    }

    #[test]
    fn rapid_retirement_interrupts_poll_and_full_queue() -> Result<()> {
        // Process-wide counts are meaningful only without sibling tests.
        if !std::env::args().any(|arg| arg == "--exact") {
            let status = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", thread::current().name().unwrap(), "--nocapture"])
                .status()?;
            ensure!(status.success());
            return Ok(());
        }
        let (_tmp, lib, _root) = setup()?;
        let counts = || -> Result<(usize, usize)> {
            Ok((
                fs::read_dir("/proc/self/task")?.count(),
                fs::read_dir("/proc/self/fd")?.count(),
            ))
        };
        let before = counts()?;
        let registrar = Registrar::default();
        let (release, blocked) = bounded(0);
        registrar.schedule(Box::new(move || {
            let _ = blocked.recv();
        }))?;
        let (tx, rx) = bounded(1);
        for id in 0..64 {
            let watch = registrar.start(lib.clone(), id, tx.clone())?;
            let (threads, fds) = counts()?;
            assert!(threads <= before.0 + 1 && fds <= before.1 + 2);
            drop(watch);
        }
        let last = registrar.start(lib.clone(), 64, tx)?;
        let blocked_counts = counts()?;
        release.send(())?;
        event(&rx, 64, Signal::Ready)?;
        drop(last);
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(3)),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected)
        ));
        for id in 0..64 {
            let (tx, rx) = bounded(1);
            if id % 2 == 0 {
                tx.send(Report::Watch(0, Signal::Stopped))?;
            }
            let watch = registrar.start(lib.clone(), id, tx)?;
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
        while counts()? != before && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        eprintln!(
            "gallery watch cycles=64 blocked + 64 poll/send, threads/fds {before:?} -> {blocked_counts:?} -> {:?}",
            counts()?
        );
        assert_eq!(counts()?, before);
        Ok(())
    }
}
