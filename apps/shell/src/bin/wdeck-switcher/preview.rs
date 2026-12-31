use std::{
    collections::VecDeque,
    sync::mpsc,
    time::{Duration, Instant},
};
use wdeck_platform::PreviewPixels;
use wdeck_protocol::{Card, PublicPresentation, WindowPreview};
use wdeck_ui::slint::{Image, Rgba8Pixel, SharedPixelBuffer};

const MAX_PENDING: usize = 16;
const MAX_IMAGES: usize = 32;
const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
const CAPTURE_DEADLINE: Duration = Duration::from_millis(550);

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

#[derive(PartialEq)]
struct Source {
    id: String,
    window: WindowPreview,
}
impl Source {
    fn matches(&self, card: &Card) -> bool {
        card.id == self.id && card.preview.as_ref() == Some(&self.window)
    }
    // Only completed, authorized pixels may outlive a refresh. A pending
    // read always needs the exact serial, including after A -> B -> A.
    fn reusable(&self, card: &Card) -> bool {
        let Some(current) = card.preview.as_ref() else {
            return false;
        };
        card.id == self.id
            && current.life == self.window.life
            && current.window == self.window.window
            && current.pid == self.window.pid
            && current.start_time == self.window.start_time
            && current.blurred == self.window.blurred
            && current.builtin.map(|f| f.client) == self.window.builtin.map(|f| f.client)
    }
    fn proof(&self) -> Option<PublicPresentation> {
        Some(PublicPresentation {
            window: self.window.window,
            frame: self.window.builtin?,
        })
    }
}

struct Request {
    source: Source,
    allow_implicit_normal: bool,
}

struct Capture {
    source: Source,
    revoked: bool,
    deadline: Instant,
}

struct Worker {
    send: mpsc::SyncSender<(WindowPreview, bool)>,
    receive: mpsc::Receiver<Option<PreviewPixels>>,
    capture: Option<Capture>,
    frozen: mpsc::Receiver<Review>,
    waiting: Option<Review>,
}

type Review = (PublicPresentation, mpsc::SyncSender<()>);

impl Worker {
    #[cfg(unix)]
    fn spawn() -> Option<Self> {
        let (send, requests) = mpsc::sync_channel::<(WindowPreview, bool)>(1);
        let (results, receive) = mpsc::sync_channel(1);
        let (check, frozen) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("task-preview".into())
            .spawn(move || {
                while let Ok((source, allow_implicit_normal)) = requests.recv() {
                    let check = &check;
                    let pixels = wdeck_platform::capture_preview(
                        source.window,
                        source.pid,
                        source.start_time,
                        allow_implicit_normal,
                        source.builtin.map(|frame| {
                            move || {
                                let (accept, wait) = mpsc::sync_channel(1);
                                let proof = PublicPresentation {
                                    window: source.window,
                                    frame,
                                };
                                check.try_send((proof, accept)).is_ok()
                                    && wdeck_ui::slint::invoke_from_event_loop(
                                        wdeck_ui::request_render,
                                    )
                                    .is_ok()
                                    && wait.recv_timeout(Duration::from_millis(160)).is_ok()
                            }
                        }),
                    )
                    .and_then(|pixels| prepare(pixels, source.blurred));
                    if results.send(pixels).is_err() {
                        break;
                    }
                    // A failed capture also releases the slot while hidden.
                    let _ = wdeck_ui::slint::invoke_from_event_loop(wdeck_ui::request_render);
                }
            })
            .ok()?;
        Some(Self {
            send,
            receive,
            capture: None,
            frozen,
            waiting: None,
        })
    }

    #[cfg(not(unix))]
    fn spawn() -> Option<Self> {
        None
    }
}

struct CachedImage {
    source: Source,
    image: Image,
    bytes: usize,
}

#[derive(Default)]
pub(super) struct Previews {
    worker: Option<Worker>,
    pending: VecDeque<Request>,
    cache: VecDeque<CachedImage>,
}

impl Previews {
    pub fn frozen(&mut self) -> Option<PublicPresentation> {
        let worker = self.worker.as_mut()?;
        let review = worker.frozen.try_recv().ok()?;
        let capture = worker.capture.as_ref()?;
        if capture.revoked
            || capture.source.proof() != Some(review.0)
            || Instant::now() >= capture.deadline
        {
            return None;
        }
        let proof = review.0;
        worker.waiting = Some(review);
        Some(proof)
    }

    pub fn authorize(&mut self, proof: PublicPresentation) {
        let Some(worker) = self.worker.as_mut() else {
            return;
        };
        if worker.waiting.as_ref().is_some_and(|r| r.0 == proof)
            && worker.capture.as_ref().is_some_and(|c| {
                !c.revoked && c.source.proof() == Some(proof) && Instant::now() < c.deadline
            })
        {
            if let Some((_, accept)) = worker.waiting.take() {
                let _ = accept.try_send(());
            }
        }
    }

    pub fn capture(
        &mut self,
        id: String,
        source: WindowPreview,
        allow_implicit_normal: bool,
        cards: &[Card],
    ) {
        let source = Source { id, window: source };
        // A builtin ticket must never wait behind an earlier foreground.
        if source.window.builtin.is_some()
            && self.worker.as_ref().is_some_and(|w| w.capture.is_some())
        {
            return;
        }
        if !cards.iter().any(|card| source.matches(card)) {
            return;
        }
        self.pending
            .retain(|pending| pending.source.id != source.id);
        self.pending.push_back(Request {
            source,
            allow_implicit_normal,
        });
        if self.pending.len() > MAX_PENDING {
            self.pending.pop_front();
        }
        self.start_next();
    }

    pub fn reconcile(&mut self, cards: &[Card]) {
        self.cache
            .retain(|entry| cards.iter().any(|card| entry.source.reusable(card)));
        self.retain_jobs(|source| cards.iter().any(|card| source.matches(card)));
    }

    pub fn forget(&mut self, id: &str) {
        self.cache
            .retain(|entry| !id.is_empty() && entry.source.id != id);
        self.retain_jobs(|source| !id.is_empty() && source.id != id);
    }

    pub fn capturing_files(&self) -> bool {
        self.worker
            .as_ref()
            .and_then(|worker| worker.capture.as_ref())
            .is_some_and(|capture| capture.source.id == "files")
    }

    fn retain_jobs(&mut self, keep: impl Fn(&Source) -> bool) {
        self.pending.retain(|request| keep(&request.source));
        if let Some(worker) = self.worker.as_mut() {
            let Some(capture) = worker.capture.as_mut() else {
                return;
            };
            // Reserve the slot until it replies. This job stays revoked if
            // the same source is authorized again while it is still running.
            capture.revoked |= !keep(&capture.source);
            if capture.revoked {
                worker.waiting = None;
            }
        }
    }

    fn start_next(&mut self) {
        if self
            .worker
            .as_ref()
            .is_some_and(|worker| worker.capture.is_some())
        {
            return;
        }
        // The latest request is most likely to still hold focus in X11.
        let Some(Request {
            source,
            allow_implicit_normal,
        }) = self.pending.pop_back()
        else {
            return;
        };
        if self.worker.is_none() {
            self.worker = Worker::spawn();
        }
        let Some(worker) = self.worker.as_mut() else {
            self.pending.clear();
            return;
        };
        if worker
            .send
            .try_send((source.window.clone(), allow_implicit_normal))
            .is_ok()
        {
            worker.capture = Some(Capture {
                source,
                revoked: false,
                deadline: Instant::now() + CAPTURE_DEADLINE,
            });
        } else {
            self.worker = None;
            self.pending.clear();
        }
    }

    /// A completed request may change an already rendered task row.
    pub fn update(&mut self, cards: &[Card]) -> bool {
        let Some(worker) = self.worker.as_mut() else {
            return false;
        };
        match worker.receive.try_recv() {
            Ok(pixels) => {
                worker.waiting = None;
                let source = worker
                    .capture
                    .take()
                    .filter(|capture| !capture.revoked && Instant::now() < capture.deadline)
                    .map(|capture| capture.source);
                if let Some((source, pixels)) = source.zip(pixels) {
                    self.store(source, pixels, cards);
                }
            }
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => self.worker = None,
        }
        self.start_next();
        true
    }

    fn store(&mut self, source: Source, pixels: PreviewPixels, cards: &[Card]) {
        let bytes = pixels.rgba.len();
        if bytes > MAX_IMAGE_BYTES || !cards.iter().any(|card| source.matches(card)) {
            return;
        }
        let image = Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
            &pixels.rgba,
            pixels.width,
            pixels.height,
        ));
        self.cache.retain(|entry| entry.source.id != source.id);
        self.cache.push_front(CachedImage {
            source,
            image,
            bytes,
        });
        let mut total = self.cache.iter().map(|entry| entry.bytes).sum::<usize>();
        while self.cache.len() > MAX_IMAGES || total > MAX_IMAGE_BYTES {
            // Walk oldest-first so equal priorities keep their newest frames.
            let oldest = self
                .cache
                .iter()
                .enumerate()
                .rev()
                .min_by_key(|(_, entry)| {
                    cards
                        .iter()
                        .find(|card| entry.source.reusable(card))
                        .map_or((false, false), |card| (card.foreground, card.paused))
                })
                .map(|(index, _)| index);
            let Some(removed) = oldest.and_then(|index| self.cache.remove(index)) else {
                break;
            };
            total -= removed.bytes;
        }
    }

    pub fn image(&self, card: &Card) -> Option<Image> {
        self.cache
            .iter()
            .find(|entry| entry.source.reusable(card))
            .map(|entry| entry.image.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::super::Switcher;
    use super::*;
    use wdeck_protocol::{MotionKind, TransitionSpec};

    fn card(id: &str, window: u32) -> Card {
        Card {
            id: id.into(),
            preview: Some(WindowPreview {
                life: 0,
                builtin: (id == "files").then_some(wdeck_protocol::PublicFrame {
                    client: 4,
                    generation: 5,
                    content: 6,
                    privacy: 0,
                }),
                window,
                pid: 2,
                start_time: 3,
                blurred: false,
            }),
            ..Default::default()
        }
    }

    fn pixels(width: u32, height: u32) -> PreviewPixels {
        PreviewPixels {
            width,
            height,
            rgba: vec![255; (width * height * 4) as usize],
        }
    }

    struct TestWorker {
        requests: mpsc::Receiver<(WindowPreview, bool)>,
        results: mpsc::SyncSender<Option<PreviewPixels>>,
    }

    impl TestWorker {
        fn previews() -> (Previews, Self) {
            let (send, requests) = mpsc::sync_channel(1);
            let (results, receive) = mpsc::sync_channel(1);
            let previews = Previews {
                worker: Some(Worker {
                    send,
                    receive,
                    capture: None,
                    frozen: mpsc::sync_channel(1).1,
                    waiting: None,
                }),
                ..Default::default()
            };
            (previews, Self { requests, results })
        }

        fn assert_started(&self, card: &Card) {
            assert_eq!(
                self.requests.try_recv().ok(),
                card.preview.clone().map(|p| (p, false))
            );
        }

        fn complete(&self, previews: &mut Previews, frame: Option<PreviewPixels>, cards: &[Card]) {
            assert!(self.results.try_send(frame).is_ok());
            previews.update(cards);
        }
    }

    fn capture(previews: &mut Previews, card: &Card, cards: &[Card]) {
        previews.capture(card.id.clone(), card.preview.clone().unwrap(), false, cards);
    }

    fn transition(kind: MotionKind, source: &str, anchor: Option<&str>) -> Option<TransitionSpec> {
        Some(TransitionSpec {
            kind,
            source: source.into(),
            anchor: anchor.map(str::to_owned),
            rect: None,
            art: String::new(),
            launch: None,
        })
    }

    #[test]
    fn hold_and_enter_share_the_frame_until_the_grid_settles() {
        let (previews, worker) = TestWorker::previews();
        let mut switcher = Switcher {
            previews,
            cards: vec![card("files", 1)],
            ..Default::default()
        };
        let card = switcher.cards[0].clone();
        capture(&mut switcher.previews, &card, &switcher.cards);
        worker.assert_started(&card);
        worker.complete(&mut switcher.previews, Some(pixels(1, 1)), &switcher.cards);
        switcher.set_transition(transition(MotionKind::HoldTask, "files", None));
        capture(&mut switcher.previews, &card, &switcher.cards);
        worker.assert_started(&card);
        worker.complete(&mut switcher.previews, Some(pixels(2, 1)), &switcher.cards);

        switcher.set_transition(transition(MotionKind::Enter, "files", Some("files")));
        let motion = switcher.transition.as_ref().unwrap();
        assert_eq!(motion.anchor.line.snapshot.size().width, 1);
        assert_eq!(switcher.with_preview(&card).snapshot.size().width, 1);
        switcher.set_transition(None);
        assert_eq!(switcher.with_preview(&card).snapshot.size().width, 2);
    }

    #[test]
    fn slide_target_survives_handoff_and_privacy_revokes_the_pinned_frame() {
        let (previews, worker) = TestWorker::previews();
        let mut switcher = Switcher {
            previews,
            cards: vec![card("files", 1), card("game", 2)],
            ..Default::default()
        };
        let game = switcher.cards[1].clone();
        capture(&mut switcher.previews, &game, &switcher.cards);
        worker.assert_started(&game);
        worker.complete(&mut switcher.previews, Some(pixels(2, 1)), &switcher.cards);
        switcher.set_transition(transition(MotionKind::Slide, "files", Some("game")));
        capture(&mut switcher.previews, &game, &switcher.cards);
        worker.assert_started(&game);
        worker.complete(&mut switcher.previews, Some(pixels(3, 1)), &switcher.cards);
        switcher.set_transition(transition(MotionKind::HoldTask, "game", None));
        assert_eq!(switcher.with_preview(&game).snapshot.size().width, 2);

        switcher.previews.forget("game");
        let motion = switcher.transition.as_mut().unwrap();
        motion.forget("game");
        assert_eq!(motion.source.line.snapshot.size().width, 0);
        assert_eq!(switcher.with_preview(&game).snapshot.size().width, 0);
    }

    #[test]
    fn background_completions_schedule_followups_and_failure_preserves_paused_frame() {
        let (mut previews, worker) = TestWorker::previews();
        let mut cards = [card("files", 1), card("game", 2), card("app", 3)];
        capture(&mut previews, &cards[0], &cards);
        worker.assert_started(&cards[0]);
        capture(&mut previews, &cards[1], &cards);
        capture(&mut previews, &cards[2], &cards);
        worker.complete(&mut previews, Some(pixels(1, 1)), &cards);
        worker.assert_started(&cards[2]);
        worker.complete(&mut previews, None, &cards);
        worker.assert_started(&cards[1]);
        worker.complete(&mut previews, Some(pixels(2, 1)), &cards);
        assert!(previews.image(&cards[0]).is_some());
        cards[1].paused = true;
        previews.reconcile(&cards);
        capture(&mut previews, &cards[1], &cards);
        worker.assert_started(&cards[1]);
        worker.complete(&mut previews, None, &cards);
        assert_eq!(previews.image(&cards[1]).unwrap().size().width, 2);
    }

    #[test]
    fn implicit_capture_keeps_its_permission_and_still_revokes_stale_results() {
        let (mut previews, worker) = TestWorker::previews();
        let card = card("game", 1);
        let source = card.preview.clone().unwrap();
        let cards = std::slice::from_ref(&card);
        previews.capture(card.id.clone(), source.clone(), true, cards);
        assert_eq!(worker.requests.try_recv().ok(), Some((source, true)));

        let mut next = card.clone();
        next.preview.as_mut().unwrap().start_time += 1;
        let cards = std::slice::from_ref(&next);
        previews.reconcile(cards);
        worker.complete(&mut previews, Some(pixels(1, 1)), cards);
        assert!(previews.image(&next).is_none());
    }

    #[test]
    fn a_revoked_capture_cannot_return_even_if_the_same_card_is_reauthorized() {
        let (mut previews, worker) = TestWorker::previews();
        let cards = [card("game", 1)];
        capture(&mut previews, &cards[0], &cards);
        worker.assert_started(&cards[0]);
        worker.complete(&mut previews, Some(pixels(1, 1)), &cards);
        capture(&mut previews, &cards[0], &cards);
        worker.assert_started(&cards[0]);
        capture(&mut previews, &cards[0], &cards);
        previews.forget("game");
        assert!(previews.pending.is_empty());
        assert!(previews.image(&cards[0]).is_none());

        capture(&mut previews, &cards[0], &cards);
        worker.complete(&mut previews, Some(pixels(2, 1)), &cards);
        assert!(previews.image(&cards[0]).is_none());
        worker.assert_started(&cards[0]);
        worker.complete(&mut previews, Some(pixels(3, 1)), &cards);
        assert_eq!(previews.image(&cards[0]).unwrap().size().width, 3);
        previews.forget("");
        assert!(previews.image(&cards[0]).is_none());
    }

    #[test]
    fn policy_window_and_process_changes_revoke_frames_and_pending_jobs() {
        let alter: [fn(&mut WindowPreview); 5] = [
            |source| source.life += 1,
            |source| source.blurred = true,
            |source| source.window += 1,
            |source| source.pid += 1,
            |source| source.start_time += 1,
        ];
        for alter in alter {
            let (mut previews, worker) = TestWorker::previews();
            let old = card("game", 1);
            let cards = std::slice::from_ref(&old);
            capture(&mut previews, &old, cards);
            worker.assert_started(&old);
            worker.complete(&mut previews, Some(pixels(1, 1)), cards);
            capture(&mut previews, &old, cards);
            worker.assert_started(&old);
            capture(&mut previews, &old, cards);
            let mut new = old.clone();
            alter(new.preview.as_mut().unwrap());
            previews.reconcile(std::slice::from_ref(&new));
            capture(&mut previews, &old, std::slice::from_ref(&new));
            assert!(previews.pending.is_empty());
            assert!(previews.image(&old).is_none());
            previews.reconcile(cards);
            worker.complete(&mut previews, Some(pixels(2, 1)), cards);
            assert!(previews.image(&old).is_none());
        }
    }

    #[test]
    fn completion_checks_live_cards_even_without_a_reconcile_pass() {
        let (mut previews, worker) = TestWorker::previews();
        let old = card("files", 1);
        capture(&mut previews, &old, std::slice::from_ref(&old));
        worker.assert_started(&old);
        let mut new = old.clone();
        new.preview.as_mut().unwrap().start_time += 1;
        worker.complete(&mut previews, Some(pixels(3, 2)), &[new]);
        assert!(previews.image(&old).is_none());
    }

    #[test]
    fn a_transition_pin_never_overrides_a_changed_or_private_source() {
        let (previews, worker) = TestWorker::previews();
        let mut switcher = Switcher {
            previews,
            cards: vec![card("files", 1)],
            ..Default::default()
        };
        let mut current = switcher.cards[0].clone();
        capture(&mut switcher.previews, &current, &switcher.cards);
        worker.assert_started(&current);
        worker.complete(&mut switcher.previews, Some(pixels(4, 3)), &switcher.cards);
        switcher.set_transition(transition(MotionKind::HoldTask, "files", None));
        assert_eq!(switcher.with_preview(&current).snapshot.size().width, 4);
        current.preview = None;
        assert_eq!(switcher.with_preview(&current).snapshot.size().width, 0);
    }

    #[test]
    #[ignore = "requires an isolated X11 display for the switcher model"]
    fn nested_background_reuses_live_rows_and_revokes_every_snapshot() {
        use super::super::Presentation;
        use wdeck_ui::slint::Model;
        let deck = wdeck_ui::Deck::new().unwrap();
        let (previews, worker) = TestWorker::previews();
        let files = card("files", 1);
        let mut switcher = Switcher {
            previews,
            cards: vec![files.clone()],
            ..Default::default()
        };
        let width = || {
            deck.get_switcher_data()
                .lines
                .row_data(0)
                .unwrap()
                .snapshot
                .size()
                .width
        };
        // Standby consumes the result before any task surface is presented.
        capture(&mut switcher.previews, &files, &switcher.cards);
        worker.assert_started(&files);
        worker.results.try_send(Some(pixels(2, 1))).unwrap();
        switcher.update_previews();
        switcher.presented = Presentation::Sidebar;
        switcher.sync_underlay(&deck, |_| panic!());
        assert_eq!(width(), 2);
        assert!(switcher.sidebar_synced);
        switcher.sync_underlay(&deck, |_| panic!());
        assert_eq!(width(), 2);
        capture(&mut switcher.previews, &files, &switcher.cards);
        worker.assert_started(&files);
        worker.results.try_send(Some(pixels(3, 1))).unwrap();
        switcher.update_previews();
        assert!(!switcher.sidebar_synced);
        switcher.sync_underlay(&deck, |_| panic!());
        assert_eq!(width(), 3);

        switcher.forget_preview("files");
        switcher.sync_underlay(&deck, |_| panic!());
        assert_eq!(width(), 0);
        switcher.cards[0] = files.clone();
        capture(&mut switcher.previews, &files, &switcher.cards);
        worker.assert_started(&files);
        worker.results.try_send(Some(pixels(4, 1))).unwrap();
        switcher.update_previews();
        switcher.presented = Presentation::Tasks;
        for kind in [MotionKind::Enter, MotionKind::ExpandTask, MotionKind::Enter] {
            switcher.set_transition(transition(kind, "files", Some("files")));
            switcher.sync_underlay(&deck, |_| panic!());
            assert_eq!(deck.get_origin_card().snapshot.size().width, 4);
            assert_eq!(deck.get_anchor_card().snapshot.size().width, 4);
        }
        capture(&mut switcher.previews, &files, &switcher.cards);
        worker.assert_started(&files);
        switcher.presented = Presentation::Hidden;
        switcher.forget_preview("");
        switcher.sync_underlay(&deck, |_| panic!());
        assert_eq!(width(), 0);
        assert_eq!(deck.get_origin_card().snapshot.size().width, 0);
        assert_eq!(deck.get_anchor_card().snapshot.size().width, 0);
        switcher.cards[0] = files;
        worker.results.try_send(Some(pixels(5, 1))).unwrap();
        switcher.update_previews();
        switcher.presented = Presentation::Sidebar;
        switcher.set_transition(None);
        switcher.sync_underlay(&deck, |_| panic!());
        assert_eq!(width(), 0);
        assert!(!switcher.previews.capturing_files());
    }

    #[test]
    fn shield_waits_for_the_inflight_capture_and_clears_both_motion_pins() {
        let (previews, worker) = TestWorker::previews();
        let mut switcher = Switcher {
            previews,
            cards: vec![card("files", 1)],
            ..Default::default()
        };
        let old = switcher.cards[0].clone();
        capture(&mut switcher.previews, &old, &switcher.cards);
        worker.assert_started(&old);
        worker.complete(&mut switcher.previews, Some(pixels(2, 1)), &switcher.cards);
        switcher.set_transition(transition(MotionKind::Enter, "files", Some("files")));
        capture(&mut switcher.previews, &old, &switcher.cards);
        worker.assert_started(&old);
        capture(&mut switcher.previews, &old, &switcher.cards);
        switcher.forget_preview("files");
        assert!(switcher.previews.capturing_files());
        assert!(switcher.previews.pending.is_empty());
        assert!(switcher.cards[0].preview.is_none());
        let pins = switcher.transition.as_ref().unwrap();
        assert_eq!(pins.source.line.snapshot.size().width, 0);
        assert_eq!(pins.anchor.line.snapshot.size().width, 0);
        let mut reused = old.clone();
        reused
            .preview
            .as_mut()
            .unwrap()
            .builtin
            .as_mut()
            .unwrap()
            .privacy += 1;
        switcher.cards[0] = reused.clone();
        worker.complete(&mut switcher.previews, Some(pixels(5, 3)), &switcher.cards);
        assert!(!switcher.previews.capturing_files());
        assert!(switcher.previews.image(&old).is_none());
        switcher.set_transition(transition(MotionKind::HoldTask, "files", None));
        assert_eq!(switcher.with_preview(&reused).snapshot.size().width, 0);
    }

    #[test]
    fn a_reused_window_needs_the_exact_current_public_frame() {
        let old = card("files", 1);
        let stamp = old.preview.as_ref().unwrap().builtin.unwrap();
        let mut replaced = old.clone();
        for field in 0..5 {
            let (mut previews, worker) = TestWorker::previews();
            capture(&mut previews, &old, std::slice::from_ref(&old));
            worker.assert_started(&old);
            let mut next = stamp;
            match field {
                0 => next.client += 1,
                1 => next.generation += 1,
                2 => next.content += 1,
                3 => next.privacy += 1,
                _ => {}
            }
            replaced.preview.as_mut().unwrap().builtin = (field < 4).then_some(next);
            let cards = std::slice::from_ref(&replaced);
            worker.complete(&mut previews, Some(pixels(4, 1)), cards);
            assert!(previews.cache.is_empty());
            capture(&mut previews, &old, cards);
            assert!(!previews.capturing_files());
        }
    }

    #[test]
    fn approved_images_remain_per_task_but_worker_reviews_are_single_use() {
        let (mut previews, worker) = TestWorker::previews();
        let (tx, frozen) = mpsc::sync_channel(1);
        previews.worker.as_mut().unwrap().frozen = frozen;
        let mut a = card("files", 1);
        a.id = "app:a".into();
        let mut b = a.clone();
        b.id = "app:b".into();
        b.preview
            .as_mut()
            .unwrap()
            .builtin
            .as_mut()
            .unwrap()
            .generation += 1;
        let mut cards = [a, b];
        capture(&mut previews, &cards[0], &cards);
        worker.assert_started(&cards[0]);
        capture(&mut previews, &cards[1], &cards);
        assert!(previews.pending.is_empty());
        let job = previews.worker.as_ref().unwrap().capture.as_ref().unwrap();
        let proof = job.source.proof().unwrap();
        let (accept, rx) = mpsc::sync_channel(1);
        tx.try_send((proof, accept)).unwrap();
        assert_eq!(previews.frozen(), Some(proof));
        previews.authorize(PublicPresentation { window: 2, ..proof });
        assert!(rx.try_recv().is_err());
        previews.authorize(proof);
        previews.authorize(proof);
        assert!(rx.try_recv().is_ok() && rx.try_recv().is_err());
        worker.complete(&mut previews, Some(pixels(4, 3)), &cards);
        assert!(previews.image(&cards[0]).is_some());
        assert!(previews.image(&cards[1]).is_none());
        capture(&mut previews, &cards[1], &cards);
        worker.assert_started(&cards[1]);
        worker.complete(&mut previews, Some(pixels(2, 1)), &cards);
        cards[0]
            .preview
            .as_mut()
            .unwrap()
            .builtin
            .as_mut()
            .unwrap()
            .generation += 2;
        previews.reconcile(&cards);
        assert_eq!(previews.image(&cards[0]).unwrap().size().width, 4);
        assert_eq!(previews.image(&cards[1]).unwrap().size().width, 2);
        capture(&mut previews, &cards[0], &cards);
        worker.assert_started(&cards[0]);
        let updated = previews
            .worker
            .as_ref()
            .unwrap()
            .capture
            .as_ref()
            .unwrap()
            .source
            .proof()
            .unwrap();
        let (accept, rx) = mpsc::sync_channel(1);
        tx.try_send((updated, accept)).unwrap();
        assert_eq!(previews.frozen(), Some(updated));
        previews.forget(&cards[0].id);
        previews.authorize(updated);
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        worker.complete(&mut previews, Some(pixels(8, 6)), &cards);
        assert!(previews.image(&cards[0]).is_none());
        assert!(previews.image(&cards[1]).is_some());
        cards[1]
            .preview
            .as_mut()
            .unwrap()
            .builtin
            .as_mut()
            .unwrap()
            .client += 1;
        assert!(previews.image(&cards[1]).is_none());
    }

    #[test]
    fn late_capture_does_not_replace_the_previous_frame() {
        let (mut previews, worker) = TestWorker::previews();
        let cards = [card("game", 1)];
        capture(&mut previews, &cards[0], &cards);
        worker.assert_started(&cards[0]);
        worker.complete(&mut previews, Some(pixels(1, 1)), &cards);
        capture(&mut previews, &cards[0], &cards);
        worker.assert_started(&cards[0]);
        let request = previews.worker.as_mut().unwrap().capture.as_mut().unwrap();
        request.deadline = Instant::now();
        worker.complete(&mut previews, Some(pixels(2, 1)), &cards);
        assert_eq!(previews.image(&cards[0]).unwrap().size().width, 1);
    }

    #[test]
    fn capture_requests_coalesce_and_cache_prefers_foreground_and_paused_under_both_bounds() {
        let (mut previews, worker) = TestWorker::previews();
        let mut cards: Vec<_> = (0..MAX_IMAGES + 2)
            .map(|i| card(&i.to_string(), i as u32))
            .collect();
        cards[0].foreground = true;
        cards[1].paused = true;
        capture(&mut previews, &cards[0], &cards);
        worker.assert_started(&cards[0]);
        for card in &cards[1..] {
            capture(&mut previews, card, &cards);
            capture(&mut previews, card, &cards);
        }
        assert_eq!(previews.pending.len(), MAX_PENDING);
        worker.complete(&mut previews, None, &cards);
        worker.assert_started(cards.last().unwrap());

        for (width, height, size) in [
            (1, 1, MAX_IMAGES),
            (640, 480, MAX_IMAGE_BYTES / (640 * 480 * 4)),
        ] {
            for card in &cards {
                let source = Source {
                    id: card.id.clone(),
                    window: card.preview.clone().unwrap(),
                };
                previews.store(source, pixels(width, height), &cards);
            }
            assert_eq!(previews.cache.len(), size);
            assert!(previews.image(&cards[0]).is_some());
            assert!(previews.image(&cards[1]).is_some());
            assert!(previews.image(&cards[2]).is_none());
            assert!(previews.image(cards.last().unwrap()).is_some());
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
}
