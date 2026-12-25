use std::{
    collections::VecDeque,
    sync::mpsc,
    time::{Duration, Instant},
};
use wdeck_platform::PreviewPixels;
use wdeck_protocol::{Card, WindowPreview};
use wdeck_ui::slint::{self, Image, Rgba8Pixel, SharedPixelBuffer};

// Do this once in the capture worker. Only the finished thumbnail crosses
// the channel. Keep the original aspect ratio even for very narrow windows.
#[cfg(any(unix, test))]
fn prepare(pixels: PreviewPixels, blurred: bool) -> Option<PreviewPixels> {
    use image::{imageops, RgbaImage};
    if !blurred {
        return Some(pixels);
    }
    let PreviewPixels {
        width,
        height,
        rgba,
    } = pixels;
    if width == 0 || height == 0 {
        return None;
    }
    let original = RgbaImage::from_raw(width, height, rgba)?;
    let longest = width.max(height);
    let scale = |n: u32| ((n * longest.min(32) + longest / 2) / longest).max(1);
    let small = imageops::thumbnail(&original, scale(width), scale(height));
    let soft = imageops::blur(&small, 1.8);
    Some(PreviewPixels {
        width,
        height,
        rgba: imageops::resize(&soft, width, height, imageops::FilterType::Triangle).into_raw(),
    })
}

#[derive(Clone, PartialEq)]
struct Source(String, WindowPreview);
impl Source {
    fn matches(&self, card: &Card) -> bool {
        card.id == self.0 && card.preview.as_ref() == Some(&self.1)
    }
}
#[derive(Default)]
pub(super) struct Previews {
    // At most one outstanding request. Dropping the receiver on deactivation
    // discards late replies, even when the same game is reopened immediately.
    request: Option<(Source, mpsc::Receiver<PreviewPixels>)>,
    cache: VecDeque<(Source, Image)>,
    armed: bool,
    deadline: Option<Instant>,
    busy: std::sync::Arc<std::sync::atomic::AtomicBool>,
}
impl Previews {
    pub fn activate(&mut self, active: bool) {
        self.request = None;
        self.deadline = None;
        self.armed = active;
    }
    pub fn reconcile(&mut self, cards: &[Card]) {
        let live = |key: &Source| cards.iter().any(|c| key.matches(c));
        self.cache.retain(|(key, _)| live(key));
        if self.request.as_ref().is_some_and(|(key, _)| !live(key)) {
            self.request = None;
        }
        if !std::mem::take(&mut self.armed) {
            return;
        }
        let Some(card) = cards.iter().find(|c| c.foreground && c.preview.is_some()) else {
            return;
        };
        let Some(src) = card.preview.clone() else {
            return;
        };
        #[cfg(unix)]
        {
            use std::sync::atomic::Ordering;
            if self.busy.swap(true, Ordering::AcqRel) {
                return;
            }
            let busy = self.busy.clone();
            let (send, recv) = mpsc::sync_channel(1);
            self.request = Some((Source(card.id.clone(), src.clone()), recv));
            self.deadline = Some(Instant::now() + Duration::from_millis(550));
            if std::thread::Builder::new()
                .name("task-preview".into())
                .spawn(move || {
                    let pixels =
                        wdeck_platform::capture_preview(src.window, src.pid, src.start_time)
                            .and_then(|pixels| prepare(pixels, src.blurred));
                    busy.store(false, Ordering::Release);
                    if pixels.is_some_and(|p| send.send(p).is_ok()) {
                        let _ = slint::invoke_from_event_loop(wdeck_ui::request_render);
                    }
                })
                .is_err()
            {
                self.busy.store(false, Ordering::Release);
                self.request = None;
            }
        }
    }
    pub fn update(&mut self) -> Option<String> {
        let (key, recv) = self.request.as_ref()?;
        if self.deadline.is_none_or(|t| Instant::now() >= t) {
            self.request = None;
            return None;
        }
        let pixels = match recv.try_recv() {
            Ok(p) => p,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(_) => {
                self.request = None;
                return None;
            }
        };
        let image = Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
            &pixels.rgba,
            pixels.width,
            pixels.height,
        ));
        let first = (!self.cache.iter().any(|(k, _)| k == key)).then(|| key.0.clone());
        self.cache.retain(|(k, _)| k != key);
        self.cache.push_front((key.clone(), image));
        self.cache.truncate(8);
        self.request = None;
        first
    }
    pub fn image(&self, card: &Card) -> Option<Image> {
        self.cache
            .iter()
            .find(|(k, _)| k.matches(card))
            .map(|(_, i)| i.clone())
    }
}

#[test]
fn never_reuse_a_frame_after_process_or_window_change() {
    let mut card = Card {
        id: "g".into(),
        preview: Some(WindowPreview {
            window: 1,
            pid: 2,
            start_time: 3,
            blurred: false,
        }),
        ..Default::default()
    };
    let src = Source(card.id.clone(), card.preview.clone().unwrap());
    let mut previews = Previews::default();
    previews.cache.push_back((src, Image::default()));
    previews.reconcile(&[card.clone()]);
    assert!(previews.image(&card).is_some());
    card.preview.as_mut().unwrap().start_time += 1;
    assert!(previews.image(&card).is_none());
    previews.reconcile(&[card]);
    assert!(previews.cache.is_empty());
}

#[test]
fn late_frame_is_discarded_even_when_the_task_is_still_live() {
    let (tx, rx) = mpsc::channel();
    tx.send(wdeck_platform::PreviewPixels {
        width: 1,
        height: 1,
        rgba: vec![0; 4],
    })
    .unwrap();
    let mut previews = Previews {
        request: Some((Source("a".into(), WindowPreview::default()), rx)),
        deadline: Some(Instant::now()),
        ..Default::default()
    };
    assert!(previews.update().is_none());
    assert!(previews.request.is_none() && previews.cache.is_empty());
}

#[test]
fn fades_only_the_first_frame_for_a_source() {
    let card = Card {
        id: "app".into(),
        preview: Some(WindowPreview::default()),
        ..Default::default()
    };
    let source = Source(card.id.clone(), card.preview.clone().unwrap());
    let mut previews = Previews::default();
    for (value, first) in [(1, Some("app")), (2, None)] {
        let (tx, rx) = mpsc::channel();
        tx.send(PreviewPixels {
            width: 1,
            height: 1,
            rgba: vec![value; 4],
        })
        .unwrap();
        previews.request = Some((source.clone(), rx));
        previews.deadline = Some(Instant::now() + Duration::from_secs(1));
        assert_eq!(previews.update().as_deref(), first);
        assert_eq!(previews.cache.len(), 1);
        assert!(previews.image(&card).is_some());
        assert!(previews.update().is_none());
        previews.activate(false);
        assert!(previews.image(&card).is_some());
    }
}

#[test]
fn blur_removes_detail_before_delivery_but_retains_color_and_shape() {
    for (width, height) in [(640, 360), (9, 127), (640, 1), (1, 480)] {
        let frame = || PreviewPixels {
            width,
            height,
            rgba: (0..width * height)
                .flat_map(|i| [if i % 2 == 0 { 255 } else { 0 }, 80, 150, 255])
                .collect(),
        };
        assert_eq!(prepare(frame(), false).unwrap().rgba, frame().rgba);
        let result = prepare(frame(), true).unwrap();
        assert_eq!((result.width, result.height), (width, height));
        assert!(result
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| (80..180).contains(&p[0]) && p[1..] == [80, 150, 255]));
    }
    assert!(prepare(
        PreviewPixels {
            width: 1,
            height: 1,
            rgba: vec![]
        },
        true
    )
    .is_none());
}

#[test]
fn policy_changes_invalidate_cached_and_in_flight_frames() {
    for blurred in [false, true] {
        let src = Source(
            "app".into(),
            WindowPreview {
                blurred,
                ..Default::default()
            },
        );
        let (tx, rx) = mpsc::channel();
        let mut previews = Previews {
            request: Some((src.clone(), rx)),
            ..Default::default()
        };
        previews.cache.push_back((src, Image::default()));
        let card = Card {
            id: "app".into(),
            preview: Some(WindowPreview {
                blurred: !blurred,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(previews.image(&card).is_none());
        previews.reconcile(&[card]);
        assert!(previews.request.is_none() && previews.cache.is_empty());
        assert!(tx
            .send(PreviewPixels {
                width: 1,
                height: 1,
                rgba: vec![255; 4]
            })
            .is_err());
    }
}
