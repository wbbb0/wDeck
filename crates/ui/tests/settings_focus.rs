//! Replay the real two-sheet Deck, including both animated scroll tracks.
use slint::platform::{
    software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    Platform, WindowAdapter,
};
use slint::{ComponentHandle, Rgb8Pixel};
use std::{cell::Cell, rc::Rc, time::Duration};
use wdeck_ui::{model, Deck, Line, Palette, SheetData};

struct Clock(Rc<MinimalSoftwareWindow>, Rc<Cell<Duration>>);
impl Platform for Clock {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
    fn duration_since_start(&self) -> Duration {
        self.1.get()
    }
}

fn sheet(top: f32, scroll: f32, height: f32) -> SheetData {
    SheetData {
        lines: model(vec![Line {
            id: "row".into(),
            top,
            height,
            columns: 1,
            ..Default::default()
        }]),
        total: 1,
        pad: 16.,
        extent: 410.,
        ease: true,
        scroll,
        ..Default::default()
    }
}

#[test]
fn settings_ring_crosses_from_the_painted_position() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
    let clock = Rc::new(Cell::default());
    slint::platform::set_platform(Box::new(Clock(window.clone(), clock.clone()))).unwrap();
    let deck = Deck::new().unwrap();
    deck.window().set_size(slint::PhysicalSize::new(1200, 670));
    deck.set_role("settings".into());
    deck.set_active(true);
    deck.set_page(true);
    deck.set_settings_page(true);
    deck.set_categories_focused(true);
    deck.set_category_data(sheet(92., 20., 44.));
    deck.set_data(sheet(300., 80., 60.));
    deck.show().unwrap();
    let mut pixels = vec![Rgb8Pixel::default(); 1200 * 670];
    let corner = Cell::new(0);
    let mut paint = |ms| {
        clock.set(Duration::from_millis(ms));
        slint::platform::update_timers_and_animations();
        window.draw_if_needed(|renderer| {
            renderer.render(&mut pixels, 1200);
        });
        // The fixture has no accent icons or persistent selection markers.
        let mut bounds = [1200, 670, 0, 0];
        let mut first = None;
        for (i, pixel) in pixels.iter().enumerate() {
            let (x, y) = (i % 1200, i / 1200);
            if (75..602).contains(&y) && pixel.g > 220 && pixel.r < 210 && pixel.b < 130 {
                first.get_or_insert(x);
                bounds = [
                    bounds[0].min(x),
                    bounds[1].min(y),
                    bounds[2].max(x),
                    bounds[3].max(y),
                ];
            }
        }
        // Inset of the first fully painted pixel on the rounded top edge.
        corner.set(first.unwrap_or(bounds[0]) - bounds[0]);
        bounds
    };
    paint(0);
    let left = paint(300);
    assert_eq!(left, [15, 160, 368, 224]);
    deck.set_settings_crossing(true);
    deck.set_categories_focused(false);
    assert_eq!(paint(300), left);
    let middle = paint(348);
    assert!(
        middle[0] > left[0] && middle[0] < 399 && middle[1] > 160 && middle[1] < 345,
        "{middle:?}"
    );
    deck.set_categories_focused(true);
    assert_eq!(paint(348), middle);
    let returning = paint(396);
    assert!(returning[0] < middle[0] && returning[0] > left[0]);
    assert_eq!(paint(493), left);
    deck.set_categories_focused(false);
    assert_eq!(paint(493), left);
    let right = paint(638);
    assert_eq!(right, [399, 345, 1184, 429]);
    assert_eq!(paint(800), right);
    deck.set_settings_crossing(false);
    deck.set_categories_focused(true);
    assert_eq!(paint(800), left);
    deck.set_settings_crossing(true);
    deck.global::<Palette>().set_reduced(true);
    deck.set_categories_focused(false);
    assert_eq!(paint(800), right);

    // Both tracks are moving. The source freezes at its painted position,
    // while the rail's scroll contributes once, weighted by navigation.
    deck.global::<Palette>().set_reduced(false);
    assert_eq!(paint(900), right);
    deck.set_category_data(sheet(92., 60., 44.));
    deck.set_data(sheet(300., 140., 60.));
    assert_eq!(paint(900), right);
    let departing = paint(920);
    assert!(departing[1] < right[1] && departing[1] > 270);
    deck.set_categories_focused(true);
    assert_eq!(paint(920), departing);
    let sliding = paint(968);
    let fraction = (399 - sliding[0]) as f32 / 384.;
    assert!((0.65..0.85).contains(&fraction));
    let end_y = 160. - 50. * navigation(68. / 125.);
    let expected = departing[1] as f32 * (1. - fraction) + end_y * fraction;
    assert!(
        (sliding[1] as f32 - expected).abs() < 2.,
        "{sliding:?} vs {expected}"
    );
    assert_eq!(paint(1065), [15, 110, 368, 174]);
    deck.set_categories_focused(false);
    paint(1100);
    let in_flight = paint(1125);
    deck.set_data(sheet(280., 140., 60.));
    assert_eq!(paint(1125), in_flight);
    assert_eq!(paint(1270), [399, 245, 1184, 329]);

    // The reading placeholder has no target. A late projection must appear
    // immediately without reviving the last visible rail-to-body transition.
    deck.set_categories_focused(true);
    paint(1300);
    deck.set_categories_focused(false);
    deck.set_data(SheetData::default());
    assert_eq!(paint(1320), [1200, 670, 0, 0]);
    deck.set_data(SheetData {
        ease: false,
        ..sheet(300., 80., 60.)
    });
    assert_eq!(paint(1320), right);
    deck.set_categories_focused(true);
    paint(1400);
    paint(1440);
    deck.set_scene_visible(true);
    deck.set_active(false);
    assert_eq!(paint(1440), [15, 110, 368, 174]);
    deck.set_active(true);
    assert_eq!(paint(1450), [15, 110, 368, 174]);

    let small = corner.get();
    deck.set_data(SheetData {
        style: "tiles".into(),
        ..sheet(300., 80., 60.)
    });
    deck.set_categories_focused(false);
    paint(1450);
    assert_eq!(corner.get(), small);
    paint(1475);
    let intermediate = corner.get();
    assert_eq!(paint(1595), right);
    let large = corner.get();
    assert!(
        small < intermediate && intermediate < large,
        "{small} {intermediate} {large}"
    );
    paint(1700);
    assert_eq!(corner.get(), large);
}

// Invert the time coordinate of Curves.navigation to check an intermediate
// track position independently of the cursor's own 145 ms clock.
fn navigation(time: f32) -> f32 {
    let cubic = |t: f32, a: f32, b: f32| 3. * (1. - t) * t * ((1. - t) * a + t * b) + t * t * t;
    let (mut lo, mut hi) = (0., 1.);
    for _ in 0..16 {
        let t = (lo + hi) * 0.5;
        if cubic(t, 0.22, 0.25) < time {
            lo = t;
        } else {
            hi = t;
        }
    }
    cubic(lo, 0.65, 1.)
}
