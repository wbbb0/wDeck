use super::*;
use image::{DynamicImage, ImageFormat, ImageReader, Limits};
use std::{
    ffi::CString,
    os::unix::{ffi::OsStrExt, io::FromRawFd, net::UnixStream},
    path::Path,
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
                ensure!(f.metadata()?.len() <= 64 * 1024 * 1024);
                let mut reader =
                    ImageReader::new(std::io::BufReader::new(f)).with_guessed_format()?;
                ensure!(matches!(
                    reader.format(),
                    Some(ImageFormat::Png | ImageFormat::Jpeg)
                ));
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

// Closing the socket wakes the watcher without a timer or an idle directory scan.
pub(super) struct Watch {
    _stop: UnixStream,
}
impl Watch {
    pub(super) fn start(root: &Path, tx: Sender<Report>) -> Result<Self> {
        let name = CString::new(root.as_os_str().as_bytes())?;
        let (stop, receiver) = UnixStream::pair()?;
        thread::Builder::new()
            .name("gallery-watch".into())
            .spawn(move || {
                let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
                if raw < 0 {
                    return;
                }
                let _file = unsafe { File::from_raw_fd(raw) };
                let mask = libc::IN_CLOSE_WRITE
                    | libc::IN_MOVED_TO
                    | libc::IN_MOVED_FROM
                    | libc::IN_DELETE
                    | libc::IN_DELETE_SELF
                    | libc::IN_MOVE_SELF
                    | libc::IN_ONLYDIR
                    | libc::IN_DONT_FOLLOW;
                if unsafe { libc::inotify_add_watch(raw, name.as_ptr(), mask) } < 0 {
                    return;
                }
                let mut poll = [receiver.as_raw_fd(), raw].map(|fd| libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                });
                let mut buf = [0u8; 16384];
                while unsafe { libc::poll(poll.as_mut_ptr(), 2, -1) } > 0 {
                    if poll[0].revents != 0 {
                        break;
                    }
                    if unsafe { libc::read(raw, buf.as_mut_ptr().cast(), buf.len()) } <= 0 {
                        break;
                    }
                    if tx.send(Report::Changed).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self { _stop: stop })
    }
}
