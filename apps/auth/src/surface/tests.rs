use super::*;
use slint::{
    platform::{PointerEventButton, WindowEvent},
    LogicalPosition, PhysicalSize,
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use std::time::{Duration, Instant};

#[test]
fn missing_display_never_needs_a_window_or_a_worker() {
    let request = Operation {
        id: [0; 16],
        target: [0; 32],
    };
    assert!(matches!(
        Surface::open(request, None, &Theme::default()),
        Err(Unavailable::Later)
    ));
}

#[test]
fn unsupported_messages_do_not_allow_partial_instructions() {
    assert!(!fits(""));
    assert!(!fits(&"字".repeat(35)));
    assert!(!fits("a\nb\nc"));
    assert!(fits("系统测试\n第二行提示"));
}

struct Fixture {
    surface: Surface,
    events: mpsc::SyncSender<Event>,
    inputs: mpsc::Receiver<Input>,
    result: mpsc::Sender<Status>,
    stop: Arc<AtomicBool>,
}

impl Fixture {
    fn new(width: u32, height: u32, light: bool) -> Self {
        let (send, events) = mpsc::sync_channel(crate::EVENT_CAPACITY);
        let (input, inputs) = mpsc::sync_channel(1);
        let (result, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let session = Session {
            events,
            input,
            stop: stop.clone(),
            worker: Some(std::thread::spawn(move || {
                Ok(rx
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap_or(Status::Unknown))
            })),
        };
        let w = AuthWindow::new().unwrap();
        w.window().set_size(PhysicalSize::new(width, height));
        w.show().unwrap();
        let surface = Surface::attach(
            w,
            session,
            &Theme {
                light,
                reduced: true,
                ..Default::default()
            },
            Change::Update,
            Components::Both,
        );
        Self {
            surface,
            events: send,
            inputs,
            result,
            stop,
        }
    }

    fn event(&self, event: Event) {
        self.events.send(event).unwrap();
        assert!(self.surface.poll().is_none());
    }

    fn press(&self, nav: Nav) {
        let turn = self.surface.turn();
        self.surface.pad(turn, nav, true);
        self.surface.pad(turn, nav, false);
    }

    fn pointer(&self, x: f32, y: f32, down: bool) {
        let window = self.surface.window.window();
        let factor = window.size().width as f32 / 1280.;
        let position = LogicalPosition::new(factor * x, factor * y);
        let button = PointerEventButton::Left;
        window.dispatch_event(if down {
            WindowEvent::PointerPressed { position, button }
        } else {
            WindowEvent::PointerReleased { position, button }
        });
    }

    fn tap(&self, x: f32, y: f32) {
        self.pointer(x, y, true);
        self.pointer(x, y, false);
    }

    fn finish(self, status: Status, expected: Result<Status, Unavailable>) {
        self.result.send(status).unwrap();
        let since = Instant::now();
        loop {
            if let Some(receipt) = self.surface.poll() {
                assert_eq!(receipt, expected);
                assert!(self.surface.poll().is_none());
                break;
            }
            assert!(since.elapsed() < Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(!self.surface.window.get_live());
        assert!(self.surface.window.get_display_value().is_empty());
    }
}

fn turn(step: u32) -> Turn {
    Turn {
        generation: 2,
        step,
    }
}
fn prompt(step: u32, echo_on: bool) -> Event {
    Event::Prompt {
        turn: turn(step),
        label: "测试提示".into(),
        echo_on,
    }
}

#[test]
#[ignore = "Run via apps/auth/check-surface under isolated Xvfb with synthetic events only"]
fn isolated() {
    assert_eq!(std::env::var("WDECK_AUTH_XVFB").as_deref(), Ok("fixture"));
    for (width, height) in [(1280, 720), (1920, 1080)] {
        for light in [false, true] {
            let f = Fixture::new(width, height, light);
            let w = &f.surface.window;
            f.event(Event::Choose {
                turn: turn(1),
                uids: vec![80001, 80002],
            });
            assert!(w.get_fixture());
            assert!(w.get_account().contains("80001"));
            f.tap(936., 406.);
            assert!(w.get_account().contains("80002"));
            f.press(Nav::A);
            assert_eq!(w.get_selected(), Control::Confirm);
            assert!(f.inputs.try_recv().is_err());
            f.press(Nav::A);
            assert!(matches!(f.inputs.try_recv(),Ok(Input::Choose(t,1)) if t==turn(1)));
            assert!(w.get_waiting());
            f.event(prompt(2, false));
            f.tap(640., 403.);
            assert_eq!(w.get_selected(), Control::Keyboard);
            // Printable events on the ordinary window channel have no editor.
            w.window()
                .dispatch_event(WindowEvent::KeyPressed { text: "z".into() });
            w.window()
                .dispatch_event(WindowEvent::KeyReleased { text: "z".into() });
            assert_eq!(w.get_display_value(), "│");
            let image = w.window().take_snapshot().unwrap();
            assert_eq!((image.width(), image.height()), (width, height));
            let pixels = image.as_bytes();
            assert_eq!(pixels[0] > 128, light);
            assert_ne!(
                &pixels[0..3],
                &pixels[(width as usize * 210 + width as usize / 2) * 4..][..3]
            );
            f.pointer(146., 430., true);
            f.pointer(240., 430., false);
            assert_eq!(w.get_display_value(), "│");
            f.tap(146., 430.);
            assert_eq!(w.get_display_value(), "•│");
            f.tap(76., 483.);
            assert_eq!(w.get_selected(), Control::Field);
            // A touch spanning a prompt change cannot approve the next round.
            f.pointer(899., 476., true);
            f.event(Event::Notice {
                text: "测试重试".into(),
                error: true,
            });
            f.event(prompt(3, true));
            f.pointer(899., 476., false);
            assert!(f.inputs.try_recv().is_err());
            assert_eq!(w.get_display_value(), "│");
            assert!(w.get_error());
            f.surface.pad(Some(turn(2)), Nav::A, true);
            f.surface.pad(Some(turn(2)), Nav::A, false);
            assert_eq!(w.get_selected(), Control::Field);
            f.press(Nav::A);
            f.press(Nav::Right);
            f.surface.pad(f.surface.turn(), Nav::A, true);
            f.surface.pad(f.surface.turn(), Nav::A, true);
            f.surface.pad(f.surface.turn(), Nav::A, false);
            assert_eq!(w.get_display_value(), "g│");
            f.tap(899., 310.);
            assert!(
                matches!(f.inputs.try_recv(),Ok(Input::Answer(t,a)) if t==turn(3) && a.0.as_slice()==b"g\0")
            );
            assert!(!w.get_live());
            assert!(w.get_display_value().is_empty());
            f.event(Event::Close);
            assert!(f.surface.poll().is_none());
            f.finish(Status::Denied, Ok(Status::Denied));
        }
    }
    for nav in [Nav::B, Nav::Home, Nav::Close] {
        let f = Fixture::new(1280, 720, false);
        f.event(Event::Selected(80001));
        f.event(prompt(1, false));
        f.press(Nav::A);
        f.press(Nav::A);
        f.press(nav);
        assert!(f.stop.load(Ordering::Acquire));
        assert!(f.surface.window.get_display_value().is_empty());
        f.event(prompt(2, false));
        assert!(f.surface.turn().is_none());
        f.finish(Status::Accepted, Ok(Status::Accepted));
    }
    let f = Fixture::new(1280, 720, false);
    f.event(Event::Selected(80001));
    f.event(prompt(1, false));
    f.press(Nav::A);
    f.press(Nav::A);
    let window = f.surface.window.window();
    window.dispatch_event(WindowEvent::WindowActiveChanged(true));
    window.dispatch_event(WindowEvent::WindowActiveChanged(false));
    assert!(f.stop.load(Ordering::Acquire));
    assert!(f.surface.window.get_display_value().is_empty());
    f.finish(Status::Cancelled, Ok(Status::Cancelled));
    let f = Fixture::new(1280, 720, false);
    f.event(prompt(1, false));
    assert!(f.stop.load(Ordering::Acquire));
    f.finish(Status::Cancelled, Err(Unavailable::Later));

    let f = Fixture::new(1280, 720, false);
    f.event(Event::Choose {
        turn: turn(1),
        uids: vec![80001, 80002],
    });
    f.press(Nav::Right);
    f.press(Nav::Down);
    f.press(Nav::A);
    // Keep the one-slot queue full. A failed submission is never retried.
    f.event(prompt(2, false));
    f.press(Nav::A);
    f.press(Nav::A);
    f.tap(899., 310.);
    assert!(f.stop.load(Ordering::Acquire));
    assert!(matches!(f.inputs.try_recv(),Ok(Input::Choose(t,1)) if t==turn(1)));
    assert!(f.inputs.try_recv().is_err());
    f.finish(Status::Cancelled, Err(Unavailable::Later));

    let f = Fixture::new(1280, 720, false);
    f.event(Event::Notice {
        text: "测试提示".into(),
        error: false,
    });
    f.tap(378., 422.);
    assert!(f.stop.load(Ordering::Acquire));
    assert!(f.surface.window.get_notice().is_empty());
    f.finish(Status::Complete, Ok(Status::Complete));
}
