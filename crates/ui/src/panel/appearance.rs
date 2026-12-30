use super::*;
use crate::Palette;
use slint::platform::{
    software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    Key, Platform, PointerEventButton, WindowAdapter, WindowEvent,
};
use slint::{LogicalPosition, Model, Rgb8Pixel};
use std::{cell::RefCell, rc::Rc};
use wdeck_protocol::Theme;

fn page(selected: u8, light: bool) -> Page {
    let mut p = Page::new("appearance", "主题")
        .style(Style::Appearance)
        .fields([Field::new("preview", "外观预览").readonly()])
        .primary_fields(&["preview"]);
    for (i, name) in Theme::ACCENTS.iter().enumerate() {
        let mut f = Field::new(format!("tint:{i}"), *name);
        f.control = Control::Color(i as u8);
        if i as u8 == Theme::display_accent(selected) {
            f.value = "selected".into();
        }
        p.push(f);
    }
    p.push(
        Field::new("mode", "外观")
            .choice_with_values([("dark", "深色"), ("light", "浅色")], usize::from(light)),
    );
    p
}

#[test]
fn a_truncated_appearance_page_never_targets_a_missing_swatch() {
    let mut broken = page(0, false);
    broken.fields.truncate(1);
    let mut panel = Panel::new(broken);
    assert!(panel.field().is_none());
    assert!(!panel.locate("preview"));
    for nav in [Nav::Down, Nav::Up, Nav::Left, Nav::Right, Nav::Lt] {
        assert!(!panel.step(nav));
    }
    let mut recovered = page(0, false);
    recovered.fields[1].disabled = true;
    panel.replace(recovered);
    assert_eq!(panel.field().unwrap().key, "tint:1");
}

#[test]
fn preview_is_outside_navigation_and_remains_visible_when_controls_scroll() {
    let mut panel = Panel::new(page(15, false));
    assert_eq!(panel.index, 16);
    assert!(!panel.locate("preview"));
    for (width, view, stacked) in [
        (960., 422., false),
        (1280., 606., false),
        (380., 440., true),
        (960., 1100., true),
    ] {
        let mut m = Metrics::new(&panel.page, width, false, true);
        m.measure_primary(&panel.page, view);
        panel.flow.build(&panel.page, m);
        let flow = &mut panel.flow;
        assert_eq!(m.inset == 0., stacked);
        assert_eq!(m.fixed >= 190., stacked);
        assert_eq!(flow.rows.len(), 5);
        assert_eq!(flow.rows[4].fields, 17..18);
        for i in 1..=16 {
            assert_eq!(flow.target(i, Nav::Down), (i + 4).min(17));
            assert_eq!(flow.target(i, Nav::Up), if i > 4 { i - 4 } else { i });
            assert_eq!(
                flow.target(i, Nav::Left),
                if i % 4 == 1 { i } else { i - 1 }
            );
            assert_eq!(
                flow.target(i, Nav::Right),
                if i % 4 == 0 { i } else { i + 1 }
            );
        }
        assert_eq!(flow.target(17, Nav::Lt), 1);
        assert_eq!(flow.target(17, Nav::Up), 14);
        let available = view - m.fixed;
        flow.reveal(17, &mut 0, available);
        assert!(flow.rows[4].y + flow.rows[4].height - flow.scroll <= available);
        assert_eq!(flow.scroll > 0., width == 380.);
        assert_ne!(flow.pan(17, -1000., true), 0);
    }
}

struct Software(Rc<MinimalSoftwareWindow>);
impl Platform for Software {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
}

#[test]
fn swatch_focus_hover_and_mode_candidates_only_recolor_the_sample() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
    slint::platform::set_platform(Box::new(Software(window.clone()))).unwrap();
    let w = Deck::new().unwrap();
    w.window().set_size(slint::PhysicalSize::new(960, 536));
    w.set_role("settings".into());
    w.set_active(true);
    w.set_page(true);
    w.set_subpage(true);
    w.show().unwrap();
    let palette = w.global::<Palette>();
    let clicks = Rc::new(RefCell::new(Vec::new()));
    let recorded = clicks.clone();
    w.on_click(move |id| recorded.borrow_mut().push(id.to_string()));
    let mut pixels = vec![Rgb8Pixel::default(); 960 * 536];
    let mut paint = |tint: i32, light: bool| {
        slint::platform::update_timers_and_animations();
        window.draw_if_needed(|renderer| {
            renderer.render(&mut pixels, 960);
        });
        let colors = palette.invoke_colors(tint, light);
        let rgb = |color: slint::Color| Rgb8Pixel::new(color.red(), color.green(), color.blue());
        let rows = pixels.as_chunks::<960>().0;
        // The picture and its frame are centered in the space above the controls.
        let edge = rgb(colors.accent_edge);
        let mid = &rows[218][40..540];
        let left = mid.iter().position(|p| *p == edge).unwrap();
        let right = mid.iter().rposition(|p| *p == edge).unwrap();
        assert!((160..=168).contains(&(right - left)));
        assert!((499..=505).contains(&(left + right)));
        for row in &rows[110..330] {
            assert!(row[45..200]
                .iter()
                .chain(&row[385..535])
                .all(|p| *p == rgb(colors.bg)));
        }
        // Both sample controls still follow the candidate, not the saved theme.
        for span in [190..252, 280..525] {
            assert!(rows[380..435]
                .iter()
                .any(|row| row[span.clone()].contains(&rgb(colors.accent))));
        }
    };
    let mut cache = Cache::new();
    for light in [true, false] {
        crate::window::theme(
            &w,
            &Theme {
                accent: 255,
                light,
                reduced: true,
                ..Default::default()
            },
        );
        let mut p = Panel::new(page(255, light));
        for tint in 0..16 {
            assert!(p.locate(&format!("tint:{tint}")));
            let view = p.render(&mut cache, &w, false, true, 1);
            assert_eq!(view.offset, 1);
            assert_eq!(view.lines.row_count(), 17);
            assert_eq!(view.lines.iter().filter(|row| row.on).count(), 1);
            assert!(view.lines.row_data(0).unwrap().on);
            w.set_data(view);
            paint(tint, light);
            assert_eq!(palette.get_tint(), 0);
            assert_eq!(palette.get_light(), light);
        }
    }
    let mut p = Panel::new(page(0, false));
    w.set_data(p.render(&mut cache, &w, false, true, 1));
    paint(0, false);
    let position = LogicalPosition::new(785., 104.);
    w.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    paint(2, false);
    assert!(p.step(Nav::Right));
    w.set_data(p.render(&mut cache, &w, false, true, 1));
    paint(1, false);
    // A stationary pointer cannot reclaim the preview. Actual movement
    // inside the same tile can, without an exit/re-entry or a click.
    w.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    paint(1, false);
    w.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(786., 104.),
    });
    paint(2, false);
    let button = PointerEventButton::Left;
    w.window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
    let drag = LogicalPosition::new(785., 129.);
    w.window()
        .dispatch_event(WindowEvent::PointerMoved { position: drag });
    paint(1, false);
    w.window().dispatch_event(WindowEvent::PointerReleased {
        position: drag,
        button,
    });
    paint(1, false);
    assert!(p.locate("mode"));
    w.set_data(p.render(&mut cache, &w, false, true, 1));
    let mut menu = Panel::dropdown(p.field().unwrap(), 1, &mut None).unwrap();
    w.set_dropdown(true);
    w.set_dropdown_data(menu.render(&mut cache, &w, false, true, 1));
    paint(0, false);
    w.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(751., 352.),
    });
    paint(0, true);
    w.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(751., 305.),
    });
    paint(0, false);
    assert!(menu.step(Nav::Down));
    assert_eq!(menu.field().unwrap().key, "light");
    w.set_dropdown_data(menu.render(&mut cache, &w, false, true, 1));
    paint(0, true);
    w.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(751., 306.),
    });
    paint(0, false);
    // The popup is already gone by the time the backend repeats Escape.
    // Only a fresh press may go back through the settings history.
    let actions = Rc::new(RefCell::new(Vec::new()));
    let received = actions.clone();
    w.on_action(move |action| received.borrow_mut().push(action.to_string()));
    let hold = |key: Key| {
        w.window()
            .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
        w.set_dropdown(false);
        w.window()
            .dispatch_event(WindowEvent::KeyPressRepeated { text: key.into() });
        w.window()
            .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
    };
    hold(Key::Escape);
    assert_eq!(*actions.borrow(), ["B"]);
    hold(Key::Escape);
    hold(Key::DownArrow);
    assert_eq!(*actions.borrow(), ["B", "B", "Down", "Down"]);
    paint(0, false);
    assert!(!palette.get_light());
    for position in [LogicalPosition::new(310., 268.), position] {
        w.window()
            .dispatch_event(WindowEvent::PointerPressed { position, button });
        w.window()
            .dispatch_event(WindowEvent::PointerReleased { position, button });
    }
    assert_eq!(*clicks.borrow(), ["tint:2"]);

    // Force a narrow logical viewport even though Deck normally scales the
    // complete interface down. The sample stays above the scrolling controls.
    w.window().set_size(slint::PhysicalSize::new(380, 536));
    slint::platform::update_timers_and_animations();
    palette.set_u(1.);
    let mut narrow = vec![Rgb8Pixel::default(); 380 * 536];
    let mut sample = |p: &mut Panel| {
        w.set_data(p.render(&mut cache, &w, false, true, 1));
        slint::platform::update_timers_and_animations();
        window.draw_if_needed(|renderer| {
            renderer.render(&mut narrow, 380);
        });
        narrow[80 * 380..245 * 380].to_vec()
    };
    assert!(p.locate("tint:0"));
    let committed = sample(&mut p);
    let row = &committed.as_chunks::<380>().0[50];
    let edge = palette.invoke_colors(0, false).accent_edge;
    let edge = Rgb8Pixel::new(edge.red(), edge.green(), edge.blue());
    assert!(row[155..165].contains(&edge) && row[215..225].contains(&edge));
    assert!(row[20..150]
        .iter()
        .chain(&row[230..360])
        .all(|p| *p == row[25]));
    w.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(145., 291.),
    });
    assert!(committed != sample(&mut p));
    assert!(p.pan(7., true));
    assert_eq!(p.index, 1);
    assert!(committed == sample(&mut p));
    assert!(p.locate("mode"));
    assert!(committed == sample(&mut p));
    let position = LogicalPosition::new(145., 438.);
    w.window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
    w.window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
    assert_eq!(*clicks.borrow(), ["tint:2", "mode"]);
}
