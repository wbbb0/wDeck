use super::*;
use crate::{images::Cache, layout::Metrics, Deck, Palette, ScrollInput};
use slint::{ComponentHandle, Model};
use wdeck_protocol::Curve;

fn page(tab: usize, revision: u64) -> Page {
    let axis = CurveAxis {
        min: 0,
        max: 100,
        step: 1,
        unit: "%".into(),
    };
    let graph = Curve {
        x: axis.clone(),
        y: axis,
        minimum: 5,
        gap: 2,
        monotone: true,
        points: vec![(10, 15), (12, 15), (55, 38), (80, 70)],
        limits: vec![(0, 100); 4],
        baseline: true,
        band: 4,
        lower_bound: vec![(70, 25), (90, 85)],
    };
    let mut p = Page::new("audio.response", "响应")
        .fields([
            Field::new("size", "大小").range(1, 5, 1, 2).deferred(),
            Field::new("test", "输入")
                .range(0, 2, 1, 0)
                .preview_ticks(vec!["实时".into(), "小".into(), "大".into()]),
            Field::new("shape", "曲线").curve(graph),
            Field::new("other", "其他").action(),
        ])
        .primary_fields(&["shape", "test"]);
    p.tab_bar(&["A", "B"], tab);
    p.revision = revision;
    p
}

fn input(p: &mut Panel, event: Action, out: &mut Vec<Command>) -> bool {
    let mut editor = p.editor.take().unwrap();
    let result = editor.input(p, 1, &event, out);
    p.editor = Some(editor);
    result
}

fn nav(p: &mut Panel, n: Nav, out: &mut Vec<Command>) {
    if !input(p, Action::Nav(n), out) {
        p.step(n);
    }
}

#[test]
fn directional_edit_coalesces_then_waits_for_a_new_authorization() {
    let mut p = Panel::new(page(0, 4));
    assert_eq!(p.field().unwrap().key, "shape");
    let now = Instant::now();
    let mut out = Vec::new();
    for n in [Nav::Right, Nav::A, Nav::Right, Nav::Up, Nav::Right] {
        nav(&mut p, n, &mut out);
        p.editor.as_mut().unwrap().update(&p.page, now, &mut out);
    }
    assert!(
        matches!(out.as_slice(),[Command::Preview{serial:1,value,phase:PreviewPhase::Update,..}] if value=="1,13,15")
    );
    for e in [
        Action::Nav(Nav::X),
        Action::Nav(Nav::Y),
        Action::Nav(Nav::Lb),
        Action::Click("step-1".into()),
        Action::Custom("PageX:input".into()),
    ] {
        assert!(input(&mut p, e, &mut out));
    }
    let e = p.editor.as_mut().unwrap();
    assert_eq!(
        e.update(&p.page, now + Duration::from_millis(99), &mut out),
        Some(Duration::from_millis(1))
    );
    e.update(&p.page, now + Duration::from_millis(100), &mut out);
    assert!(
        matches!(&out[1],Command::Preview{phase:PreviewPhase::Update,value,..} if value=="1,14,16")
    );
    nav(&mut p, Nav::B, &mut out);
    assert!(
        matches!(&out[2..],[Command::Preview{serial:3,value,phase:PreviewPhase::End,..},Command::Field{revision:4,key,value:last}] if key=="shape" && value==last && last=="1,14,16")
    );
    assert!(p.tune_busy());
    assert!(input(&mut p, Action::Nav(Nav::Y), &mut out));
    p.replace(page(0, 5));
    assert!(!p.tune_busy());
    p.replace(page(1, 6));
    assert_eq!(p.editor.as_ref().unwrap().point, 0);
    p.replace(page(0, 7));
    assert_eq!(p.editor.as_ref().unwrap().point, 1);
}

#[test]
fn simulated_input_is_ephemeral_and_stale_drag_does_not_commit() {
    let mut p = Panel::new(page(0, 5));
    let mut out = Vec::new();
    let drag = |p: &mut Panel, op: &str, x: f32, out: &mut Vec<Command>| {
        let token = p.range_token(&p.page.fields[1], 1).unwrap();
        input(p, Action::Gesture(format!("tune:{op}:{token}"), x, 0.), out)
    };
    drag(&mut p, "down", 0., &mut out);
    drag(&mut p, "up", 1., &mut out);
    assert!(
        matches!(out.as_slice(),[Command::Preview{phase:PreviewPhase::End,value,..}] if value=="2")
    );
    p.replace(page(0, 6));
    assert_eq!(
        p.editor.as_ref().unwrap().range(1, &p.page.fields[1]),
        Some(2)
    );
    drag(&mut p, "down", 0.8, &mut out);
    drag(&mut p, "move", 0.2, &mut out);
    assert!(!p.tune_preview(PreviewState {
        revision: 5,
        reset: true,
        ..Default::default()
    }));
    assert!(p.tune_busy());
    assert!(p.tune_preview(PreviewState {
        revision: 6,
        reset: true,
        ..Default::default()
    }));
    drag(&mut p, "up", 0., &mut out);
    assert_eq!(out.len(), 1);
    assert_eq!(p.editor.as_ref().unwrap().range(1, &p.page.fields[1]), None);
    assert!(!p.tune_busy());
    nav(&mut p, Nav::Right, &mut out);
    assert_eq!(p.field().unwrap().key, "size");
    for n in [Nav::A, Nav::Right, Nav::Right, Nav::A] {
        nav(&mut p, n, &mut out);
    }
    assert!(
        matches!(&out[1..],[Command::Preview{value,..}, Command::Field{key,value:last,..}] if key=="size" && value==last && last=="4")
    );
}

#[test]
fn each_focus_path_reaches_fine_tuning_and_all_enabled_parameters() {
    let mut pg = page(0, 1);
    pg.fields[0].disabled = true;
    let mut p = Panel::new(pg);
    let mut out = Vec::new();
    for n in [Nav::Right, Nav::Right, Nav::Right, Nav::Right] {
        nav(&mut p, n, &mut out);
    }
    assert_eq!(p.field().unwrap().key, "other");
    nav(&mut p, Nav::Left, &mut out);
    assert_eq!(p.index, 0);
    assert_eq!(p.editor.as_ref().unwrap().point, 3);
    for n in [Nav::Down, Nav::Right] {
        nav(&mut p, n, &mut out);
    }
    assert_eq!(p.editor.as_ref().unwrap().fine, Some(1));
    nav(&mut p, Nav::Down, &mut out);
    assert_eq!(p.index, 1);
    for n in [Nav::A, Nav::Right, Nav::B] {
        nav(&mut p, n, &mut out);
    }
    assert!(
        matches!(out.as_slice(),[Command::Preview{phase:PreviewPhase::End,value,..}] if value=="1")
    );
    nav(&mut p, Nav::Down, &mut out);
    assert_eq!(p.index, 3);
    nav(&mut p, Nav::Up, &mut out);
    nav(&mut p, Nav::Up, &mut out);
    assert_eq!(p.index, 0);
    assert_eq!(p.editor.as_ref().unwrap().fine, Some(0));
}

#[test]
fn hit_test_shares_graph_coordinates_and_cancel_revokes_the_preview() {
    let mut p = Panel::new(page(0, 1));
    let mut editor = p.editor.take().unwrap();
    let mut m = Metrics::new(&p.page, 1200., false, true);
    m.measure_primary(&p.page, 540.);
    let plot = editor.render(&p.page, m, Default::default());
    let a = plot.points.row_data(0).unwrap();
    let b = plot.points.row_data(1).unwrap();
    let Control::Curve(c) = &p.page.fields[0].control else {
        unreachable!()
    };
    assert_eq!(editor.plot.hit(c, b.x, b.y, 0), Some(1));
    assert_eq!(editor.plot.hit(c, (a.x + b.x) / 2., b.y, 1), Some(1));
    assert_eq!(editor.plot.hit(c, 10., 10., 1), None);
    let mut out = Vec::new();
    editor.touch(&mut p, 1, "down:shape", b.x, b.y, &mut out);
    editor.touch(&mut p, 1, "move:shape", 9999., -9999., &mut out);
    editor.update(&p.page, Instant::now(), &mut out);
    assert_eq!(editor.value(0), Some(Value::Point(1, 53, 38)));
    editor.touch(&mut p, 1, "cancel:shape", 0., 0., &mut out);
    editor.touch(&mut p, 1, "up:shape", a.x, a.y, &mut out);
    assert!(matches!(
        out.as_slice(),
        [
            Command::Preview {
                phase: PreviewPhase::Update,
                ..
            },
            Command::Preview {
                phase: PreviewPhase::Cancel,
                ..
            }
        ]
    ));
    assert_eq!(editor.value(0), None);
}

#[test]
fn real_sheet_captures_handles_and_scales_into_a_single_column() {
    use slint::platform::{
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
        Platform, WindowAdapter, WindowEvent,
    };
    use std::{cell::RefCell, rc::Rc};
    struct Software(Rc<MinimalSoftwareWindow>);
    impl Platform for Software {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
            Ok(self.0.clone())
        }
    }
    let window = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
    slint::platform::set_platform(Box::new(Software(window.clone()))).unwrap();
    let w = Deck::new().unwrap();
    w.window().set_size(slint::PhysicalSize::new(1200, 670));
    w.set_role("settings".into());
    w.set_active(true);
    w.set_page(true);
    w.global::<Palette>().set_reduced(true);
    w.show().unwrap();
    let u = w.global::<Palette>().get_u();
    assert_eq!(u, 1.25);
    let events = Rc::new(RefCell::new(Vec::new()));
    let list = events.clone();
    w.global::<ScrollInput>().on_tune(move |op, key, x, y| {
        list.borrow_mut()
            .push((op.to_string(), key.to_string(), x, y))
    });
    let mut pg = page(0, 1);
    pg.note = "编辑曲线".into();
    let mut p = Panel::new(pg);
    let mut cache = Cache::new();
    let view = p.render(&mut cache, &w, false, true, 1);
    let item = view.lines.row_data(0).unwrap();
    assert!(item.pinned);
    let b = view.curve.points.row_data(1).unwrap();
    let x = (view.pad + b.x) * u;
    let y = (60. + view.fixed + item.top + b.y) * u;
    let slider = view.lines.row_data(1).unwrap();
    let bar = slint::LogicalPosition::new(
        (view.pad + slider.width * 0.25) * u,
        (60. + view.fixed + slider.top + slider.height - 10.) * u,
    );
    w.set_data(view);
    let mut pixels = vec![slint::Rgb8Pixel::default(); 1200 * 670];
    window.draw_if_needed(|r| {
        r.render(&mut pixels, 1200);
    });
    let button = slint::platform::PointerEventButton::Left;
    let position = slint::LogicalPosition::new(x, y);
    w.window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
    let position = slint::LogicalPosition::new(x + 100., y - 55.);
    w.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    w.window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
    let inputs = events.borrow();
    assert!(
        matches!(inputs.as_slice(),[(start,key,..),..,(end,..)] if start=="down" && key=="shape" && end=="up"),
        "{inputs:?}"
    );
    drop(inputs);
    events.borrow_mut().clear();
    w.window().dispatch_event(WindowEvent::PointerPressed {
        position: bar,
        button,
    });
    let position = slint::LogicalPosition::new(bar.x + 235., bar.y);
    w.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    w.window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
    let inputs = events.borrow();
    assert!(
        matches!(inputs.as_slice(),[(a,key,..),(b,_,v,..),(c,_,last,..)] if a=="down" && key.ends_with(":test") && b=="move" && c=="up" && v==last && *last>0.5),
        "{inputs:?}"
    );
    for light in [true, false] {
        w.global::<Palette>().set_light(light);
        w.window().set_size(slint::PhysicalSize::new(600, 660));
        w.global::<Palette>().set_u(1.);
        let view = p.render(&mut cache, &w, false, true, 1);
        assert!(!view.lines.row_data(0).unwrap().pinned);
        assert!(view.lines.row_data(2).unwrap().top > view.lines.row_data(1).unwrap().top);
        w.set_data(view);
        window.draw_if_needed(|r| {
            r.render(&mut pixels, 600);
        });
    }
}
