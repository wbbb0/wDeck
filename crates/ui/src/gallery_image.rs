//! Open the session's short-lived descriptor on a single worker. Only the
//! newest request may leave a decoded original or a movie descriptor here.
use crossbeam_channel::{bounded, Sender};
use image::{ImageFormat, ImageReader, Limits};
use slint::{Rgba8Pixel, SharedPixelBuffer};
use std::fs::{File, OpenOptions};
use std::io::BufReader;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::sync::{Arc, Mutex};
use wdeck_protocol::GalleryViewer;

pub enum Media {
    Image(SharedPixelBuffer<Rgba8Pixel>),
    Video(File),
}

type Response = Result<Media, &'static str>;

#[derive(Default)]
struct State {
    generation: u64,
    pending: Option<GalleryViewer>,
    ready: Option<Response>,
}

pub struct Loader {
    state: Arc<Mutex<State>>,
    wake: Sender<()>,
}

impl Default for Loader {
    fn default() -> Self {
        let (wake, rx) = bounded(1);
        let state = Arc::new(Mutex::new(State::default()));
        let shared = state.clone();
        std::thread::spawn(move || {
            while rx.recv().is_ok() {
                let (generation, request) = {
                    let mut state = shared.lock().unwrap();
                    (state.generation, state.pending.take())
                };
                let Some(request) = request else { continue };
                let result = load(&request);
                {
                    let mut state = shared.lock().unwrap();
                    if state.generation != generation {
                        continue;
                    }
                    state.ready = Some(result);
                }
                if slint::invoke_from_event_loop(crate::request_render).is_err() {
                    break;
                }
            }
        });
        Self { state, wake }
    }
}

impl Loader {
    pub fn request(&self, viewer: Option<GalleryViewer>) {
        let mut state = self.state.lock().unwrap();
        state.generation = state.generation.wrapping_add(1);
        state.ready = None;
        state.pending = viewer;
        if state.pending.is_some() {
            let _ = self.wake.try_send(());
        }
    }

    pub fn take(&self) -> Option<Response> {
        self.state.lock().unwrap().ready.take()
    }
}

fn matches(file: &File, grant: &GalleryViewer) -> bool {
    file.metadata().is_ok_and(|m| {
        m.is_file()
            && m.dev() == grant.dev
            && m.ino() == grant.ino
            && m.len() == grant.size
            && m.ctime() == grant.ctime
            && m.ctime_nsec() == grant.ctime_ns
    })
}

fn load(grant: &GalleryViewer) -> Response {
    const CHANGED: &str = "文件已更改或不可用";
    const INVALID: &str = "图片已损坏或格式不支持";
    const LARGE: &str = "图片尺寸或文件过大";
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&grant.source)
        .map_err(|_| CHANGED)?;
    if !matches(&file, grant) {
        return Err(CHANGED);
    }
    if grant.video {
        return Ok(Media::Video(file));
    }
    if grant.size > 64 * 1024 * 1024 {
        return Err(LARGE);
    }
    let mut reader = ImageReader::new(BufReader::new(&file))
        .with_guessed_format()
        .map_err(|_| INVALID)?;
    if !matches!(reader.format(), Some(ImageFormat::Png | ImageFormat::Jpeg)) {
        return Err(INVALID);
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    use image::ImageDecoder;
    let mut decoder = reader.into_decoder().map_err(|_| INVALID)?;
    let (w, h) = decoder.dimensions();
    if u64::from(w) * u64::from(h) > 16_777_216 {
        return Err(LARGE);
    }
    let orientation = decoder.orientation().map_err(|_| INVALID)?;
    let mut image = image::DynamicImage::from_decoder(decoder).map_err(|_| INVALID)?;
    if !matches(&file, grant) {
        return Err(CHANGED);
    }
    image.apply_orientation(orientation);
    let rgba = image.into_rgba8();
    Ok(Media::Image(SharedPixelBuffer::clone_from_slice(
        rgba.as_raw(),
        rgba.width(),
        rgba.height(),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authorization_expires_even_when_the_same_name_still_opens() {
        let file = tempfile::NamedTempFile::new().unwrap();
        image::RgbaImage::new(8, 4)
            .save_with_format(file.path(), ImageFormat::Png)
            .unwrap();
        let m = file.as_file().metadata().unwrap();
        let mut grant = GalleryViewer {
            source: file.path().display().to_string(),
            dev: m.dev(),
            ino: m.ino(),
            size: m.len(),
            ctime: m.ctime(),
            ctime_ns: m.ctime_nsec(),
            ..Default::default()
        };
        assert!(matches!(load(&grant), Ok(Media::Image(p)) if (p.width(),p.height())==(8,4)));
        grant.video = true;
        assert!(matches!(load(&grant), Ok(Media::Video(_))));
        grant.ctime_ns += 1;
        assert!(load(&grant).is_err());
        grant.video = false;
        assert!(load(&grant).is_err());
    }
}
