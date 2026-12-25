use std::{
    collections::VecDeque,
    sync::mpsc,
    time::{Duration, Instant},
};
use wdeck_protocol::{Card, WindowPreview};
use wdeck_ui::slint::{self, Image, Rgba8Pixel, SharedPixelBuffer};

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
    request: Option<(Source, mpsc::Receiver<wdeck_platform::PreviewPixels>)>,
    cache: VecDeque<(Source, Image)>,
    armed: bool,
    deferred: bool,
    deadline: Option<Instant>,
    busy: std::sync::Arc<std::sync::atomic::AtomicBool>,
}
impl Previews {
    pub fn activate(&mut self, active: bool) {
        self.request = None;
        self.deadline = None;
        self.armed = active;
        self.deferred = false;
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
                        wdeck_platform::capture_preview(src.window, src.pid, src.start_time);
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
    pub fn update(&mut self, moving: bool) {
        let Some((key, recv)) = self.request.as_ref() else {
            return;
        };
        if self.deadline.is_none_or(|t| Instant::now() >= t) {
            self.request = None;
            return;
        }
        if moving {
            if !self.deferred {
                self.deferred = true;
                slint::Timer::single_shot(Duration::from_millis(270), wdeck_ui::request_render);
            }
            return;
        }
        let pixels = match recv.try_recv() {
            Ok(p) => p,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(_) => {
                self.request = None;
                return;
            }
        };
        let image = Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
            &pixels.rgba,
            pixels.width,
            pixels.height,
        ));
        self.cache.retain(|(k, _)| k != key);
        self.cache.push_front((key.clone(), image));
        self.cache.truncate(8);
        self.request = None;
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
    previews.update(false);
    assert!(previews.request.is_none() && previews.cache.is_empty());
}
