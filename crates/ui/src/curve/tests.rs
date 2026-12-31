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
        linked: false,
        points: vec![(10, 15), (12, 15), (55, 38), (80, 70)],
        limits: vec![(0, 100); 4],
        y_limits: vec![],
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
fn dense_handles_select_by_distance_and_taps_only_change_the_active_point() {
    let mut pg = page(0, 1);
    let Control::Curve(c) = &mut pg.fields[2].control else {
        unreachable!()
    };
    c.x.min = 20;
    c.gap = 3;
    c.limits.fill((20, 100));
    c.points = vec![(20, 15), (23, 15), (26, 15), (100, 100)];
    assert!(c.valid());
    let mut p = Panel::new(pg);
    let mut out = Vec::new();
    let mut m = Metrics::new(&p.page, 960., false, true);
    m.measure_primary(&p.page, 366.);
    let render = |p: &mut Panel| {
        p.editor
            .as_mut()
            .unwrap()
            .render(&p.page, m, Default::default())
    };
    let view = render(&mut p);
    let points = view.points.iter().collect::<Vec<_>>();
    assert_eq!(points[0].x, view.left);
    assert_eq!((points[3].x, points[3].y), (view.right, view.top));
    for pair in points[..3].windows(2) {
        let distance = pair[1].x - pair[0].x;
        assert!(distance < view.handle_size / 2.);
        assert!((pair[0].diameter + pair[1].diameter) / 2. <= distance);
    }
    for index in [3, 2, 0, 1] {
        let pos = &points[index];
        for op in ["down", "up"] {
            input(
                &mut p,
                Action::Gesture(format!("tune:{op}:shape"), pos.x, pos.y),
                &mut out,
            );
        }
        assert!(!p.tune_busy());
        assert_eq!(render(&mut p).selected, index as i32);
        assert!(out.is_empty());
    }
    nav(&mut p, Nav::A, &mut out);
    nav(&mut p, Nav::Right, &mut out);
    nav(&mut p, Nav::B, &mut out);
    assert!(out.is_empty()); // boxed in at minimum spacing
    nav(&mut p, Nav::Down, &mut out);
    nav(&mut p, Nav::Right, &mut out);
    assert_eq!(render(&mut p).fine, 1);
    nav(&mut p, Nav::Up, &mut out);
    assert_eq!(render(&mut p).fine, -1);
    assert_eq!(render(&mut p).selected, 1);
}

#[test]
fn compact_plot_tap_and_returning_drag_end_at_the_same_original_point() {
    let mut pg = page(0, 1);
    let Control::Curve(c) = &mut pg.fields[2].control else {
        unreachable!()
    };
    c.linked = true;
    c.gap = 1;
    c.points = vec![(10, 15), (11, 15), (12, 15), (13, 15)];
    let mut p = Panel::new(pg);
    let mut editor = p.editor.take().unwrap();
    let mut m = Metrics::new(&p.page, 600., false, true);
    m.measure_primary(&p.page, 250.);
    let view = editor.render(&p.page, m, Default::default());
    assert_eq!(view.bottom - view.top, 100.);
    let b = view.points.row_data(1).unwrap();
    for samples in [0, 1, 100] {
        let mut out = Vec::new();
        editor.touch(&mut p, 1, "down:shape", b.x, b.y, &mut out);
        for i in 1..=samples {
            let d = 120. * i as f32 / samples as f32;
            editor.touch(&mut p, 1, "move:shape", b.x + d, b.y - d, &mut out);
        }
        editor.update(&p.page, Instant::now(), &mut out);
        editor.touch(&mut p, 1, "up:shape", b.x, b.y - 1., &mut out);
        assert_eq!(editor.point, 1);
        assert!(!editor.adjusting());
        if samples == 0 {
            assert!(out.is_empty());
        } else {
            assert!(
                matches!(out.as_slice(), [
                    Command::Preview { phase: PreviewPhase::Update, .. },
                    Command::Preview { phase: PreviewPhase::End, value, .. }
                ] if value == "1,11,15"),
                "samples={samples}"
            );
        }
        assert_eq!(
            editor.render(&p.page, m, Default::default()).path,
            view.path
        );
    }
}

#[test]
fn held_point_keeps_axes_and_feedback_but_reprojects_neighbours_and_band() {
    let mut pg = page(0, 1);
    let Control::Curve(c) = &mut pg.fields[2].control else {
        unreachable!()
    };
    c.linked = true;
    c.x.unit = "°C".into();
    let mut p = Panel::new(pg);
    let mut editor = p.editor.take().unwrap();
    let mut m = Metrics::new(&p.page, 960., false, true);
    m.measure_primary(&p.page, 366.);
    let mut view = editor.render(&p.page, m, Default::default());
    let (x_ticks, y_ticks) = (view.x_ticks.clone(), view.y_ticks.clone());
    let first = view.points.row_data(0).unwrap();
    let mut out = Vec::new();
    editor.touch(&mut p, 1, "down:shape", first.x, first.y, &mut out);
    editor.state.marker = Some((62, 30));
    editor.state.text = "试听".into();
    editor.feedback(&p.page, &mut view);
    let marker = view.marker.clone();
    let now = Instant::now();
    for (i, dx) in [85., 90., 90., 0.].into_iter().enumerate() {
        editor.touch(
            &mut p,
            1,
            "move:shape",
            first.x + dx,
            first.y - dx,
            &mut out,
        );
        editor.update(
            &p.page,
            now + Duration::from_millis(i as u64 * 50),
            &mut out,
        );
        assert!(editor.drag_point(&p.page, 0, &mut view));
        assert_eq!(view.x_ticks, x_ticks);
        assert_eq!(view.y_ticks, y_ticks);
        assert_eq!(view.marker, marker);
        assert_eq!(view.status, "试听");
        let mut reference = Editor::default();
        assert!(reference.begin(&p.page, 0, None, None));
        reference.gesture.as_mut().unwrap().value = editor.value(0).unwrap();
        let expected = reference.render(&p.page, m, Default::default());
        assert_eq!(
            (view.path.as_str(), view.floor.as_str()),
            (expected.path.as_str(), expected.floor.as_str())
        );
        assert!(view.points.iter().eq(expected.points.iter()));
        assert!(view.values.iter().eq(expected.values.iter()));
        assert_eq!(view.band, expected.band);
    }
    editor.touch(&mut p, 1, "up:shape", first.x, first.y, &mut out);
    assert!(matches!(
        out.as_slice(),
        [
            Command::Preview {
                phase: PreviewPhase::Update,
                ..
            },
            Command::Preview {
                phase: PreviewPhase::Update,
                ..
            },
            Command::Preview {
                phase: PreviewPhase::End,
                ..
            },
        ]
    ));
    let Control::Curve(c) = &mut p.page.fields[0].control else {
        unreachable!()
    };
    c.x.max = 200;
    let m = Metrics::new(&p.page, 380., false, true);
    let fresh = editor.render(&p.page, m, Default::default());
    assert!(!editor.drag_point(&p.page, 0, &mut view));
    assert_ne!(fresh.right, view.right);
    assert_eq!(fresh.x_ticks.iter().last().unwrap(), "200°C");
}

#[test]
fn linked_drag_replays_from_the_grant_and_publishes_only_the_selected_target() {
    let mut pg = page(0, 1);
    let Control::Curve(c) = &mut pg.fields[2].control else {
        unreachable!()
    };
    c.linked = true;
    c.baseline = false;
    c.band = 0;
    c.gap = 1;
    let mut p = Panel::new(pg);
    let mut editor = p.editor.take().unwrap();
    let mut m = Metrics::new(&p.page, 960., false, true);
    m.measure_primary(&p.page, 366.);
    let initial = editor.render(&p.page, m, Default::default());
    let handle = initial.points.row_data(1).unwrap();
    let mut out = Vec::new();
    let action = |op: &str, x, y| Action::Gesture(format!("tune:{op}:shape"), x, y);
    let start = action("down", handle.x, handle.y);
    for samples in [1, 100] {
        editor.input(&mut p, 1, &start, &mut out);
        for i in 1..=samples {
            let delta = 900. * i as f32 / samples as f32;
            editor.input(
                &mut p,
                1,
                &action("move", handle.x + delta, handle.y - delta),
                &mut out,
            );
        }
        let view = editor.render(&p.page, m, Default::default());
        assert_eq!(editor.value(0), Some(Value::Point(1, 98, 100)));
        editor.update(&p.page, Instant::now(), &mut out);
        let Command::Preview { value, .. } = out.last().unwrap() else {
            unreachable!()
        };
        let Control::Curve(c) = &p.page.fields[0].control else {
            unreachable!()
        };
        let points = c.edited(value).unwrap();
        assert_eq!(points, [(10, 15), (98, 100), (99, 100), (100, 100)]);
        for ((x, y), handle) in points.into_iter().zip(view.points.iter()) {
            let center = editor.plot.point(c, x, y);
            assert_eq!((handle.x, handle.anchor_y), (center.x, center.y));
        }
        editor.input(&mut p, 1, &action("move", handle.x, handle.y), &mut out);
        let restored = editor.render(&p.page, m, Default::default());
        assert_eq!(restored.path, initial.path);
        assert_eq!(restored.floor, initial.floor);
        editor.input(&mut p, 1, &action("up", handle.x, handle.y), &mut out);
        assert!(!out.iter().any(|cmd| matches!(cmd, Command::Field { .. })));
        out.clear();
    }
    editor.input(&mut p, 1, &start, &mut out);
    editor.input(&mut p, 1, &action("up", -500., 900.), &mut out);
    assert!(
        matches!(&out[..], [Command::Preview { phase: PreviewPhase::End, value, .. },
        Command::Field { key, value: sent, .. }] if key=="shape" && value=="1,1,0" && sent==value)
    );
}

#[test]
fn linked_dense_handles_remain_distinct_and_fine_tuning_pushes_neighbors() {
    for y in [0, 50, 100] {
        let mut pg = page(0, 1);
        let Control::Curve(c) = &mut pg.fields[2].control else {
            unreachable!()
        };
        c.linked = true;
        c.gap = 1;
        c.x.min = 20;
        c.limits.fill((20, 100));
        c.points = (20..=23).map(|x| (x, y)).collect();
        let mut p = Panel::new(pg);
        let mut m = Metrics::new(&p.page, 960., false, true);
        m.measure_primary(&p.page, 366.);
        let mut out = Vec::new();
        let editor = p.editor.as_mut().unwrap();
        let view = editor.render(&p.page, m, Default::default());
        for (i, pos) in view.points.iter().enumerate() {
            assert!((view.top..=view.bottom).contains(&pos.y));
            assert_eq!(editor.plot.hit(pos.x, pos.y, 0), Some(i));
            assert_eq!(editor.plot.hit(pos.x + 4., pos.y, 0), Some(i));
            for prev in view.points.iter().take(i) {
                assert!(
                    (pos.x - prev.x).hypot(pos.y - prev.y) >= (pos.diameter + prev.diameter) / 2.
                );
            }
        }
        for n in [Nav::Down, Nav::A, Nav::Right, Nav::A] {
            nav(&mut p, n, &mut out);
        }
        let Command::Field { value, .. } = out.last().unwrap() else {
            unreachable!()
        };
        let Control::Curve(c) = &p.page.fields[0].control else {
            unreachable!()
        };
        assert_eq!(
            c.edited(value).unwrap(),
            [(21, y), (22, y), (23, y), (24, y)]
        );
    }
}

#[test]
fn staggered_numbers_fit_uneven_clusters_at_both_edges() {
    let mut pg = page(0, 1);
    let mut editor = Editor::default();
    let mut m = Metrics::new(&pg, 575., false, true);
    m.curve_height = 246.;
    let levels = [0, 1, 5, 6, 14, 25, 50, 75, 86, 94, 95, 99, 100];
    for a in levels {
        for b in levels.into_iter().filter(|&x| x >= a) {
            for d in levels.into_iter().filter(|&x| x >= b) {
                for e in levels.into_iter().filter(|&x| x >= d) {
                    let points = [(20, a), (21, b), (22, d), (23, e)];
                    let Control::Curve(c) = &mut pg.fields[2].control else {
                        unreachable!()
                    };
                    c.linked = true;
                    c.gap = 1;
                    c.points.copy_from_slice(&points);
                    let view = editor.render(&pg, m, Default::default());
                    for (i, p) in view.points.iter().enumerate() {
                        assert!((view.top..=view.bottom).contains(&p.y));
                        for q in view.points.iter().take(i) {
                            assert!((p.x - q.x).hypot(p.y - q.y) >= 14., "{points:?}");
                        }
                        for dx in [-4., 0., 4.] {
                            assert_eq!(editor.plot.hit(p.x + dx, p.y, 3), Some(i), "{points:?}");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn fixed_endpoint_keeps_a_vertical_edit_across_drag_fine_tuning_and_reentry() {
    let mut pg = page(0, 1);
    let Control::Curve(c) = &mut pg.fields[2].control else {
        unreachable!()
    };
    c.linked = true;
    c.gap = 1;
    c.x.unit = "°C".into();
    c.points = vec![(91, 12), (92, 38), (93, 64), (94, 90), (95, 95)];
    c.limits = vec![(0, 94); 5];
    c.limits[4] = (95, 95);
    c.y_limits = vec![(0, 100); 5];
    c.y_limits[4] = (80, 100);
    assert!(c.valid());
    let mut p = Panel::new(pg.clone());
    let mut m = Metrics::new(&p.page, 340., false, true);
    m.curve_height = 246.;
    let mut out = Vec::new();
    let mut editor = p.editor.take().unwrap();
    let view = editor.render(&p.page, m, Default::default());
    assert_eq!(view.fixed_end, "95°C 固定");
    for (i, pin) in view.points.iter().enumerate() {
        assert_eq!(pin.number, i as i32 + 1);
        assert!((view.top..=view.bottom).contains(&pin.y));
        for q in view.points.iter().take(i) {
            assert!((pin.x - q.x).hypot(pin.y - q.y) >= 14.);
        }
        assert_eq!(editor.plot.hit(pin.x, pin.y, 0), Some(i));
    }
    let pin = view.points.row_data(4).unwrap();
    editor.touch(&mut p, 1, "down:shape", pin.x, pin.y, &mut out);
    editor.touch(&mut p, 1, "move:shape", -500., pin.y, &mut out);
    assert_eq!(editor.value(0), Some(Value::Point(4, 95, 95)));
    editor.touch(&mut p, 1, "move:shape", -500., 500., &mut out);
    let drag = editor.render(&p.page, m, view);
    assert!(drag.lock_x && !drag.lock_y);
    assert_eq!(
        drag.points.row_data(3).unwrap().anchor_y,
        drag.points.row_data(4).unwrap().anchor_y
    );
    editor.touch(&mut p, 1, "up:shape", -500., 500., &mut out);
    assert!(matches!(out.pop(), Some(Command::Field { value, .. }) if value=="4,95,80"));
    out.clear();
    p.editor = Some(editor);
    p.replace(page(1, 2));
    pg.revision = 3;
    p.replace(pg);
    assert_eq!(p.editor.as_ref().unwrap().point, 4);
    input(
        &mut p,
        Action::Gesture("tune:step:shape".into(), 0., -1.),
        &mut out,
    );
    assert!(out.is_empty() && p.editor.as_ref().unwrap().fine.is_none());
    nav(&mut p, Nav::Down, &mut out);
    nav(&mut p, Nav::Left, &mut out);
    assert_eq!(p.editor.as_ref().unwrap().fine, Some(1));
    nav(&mut p, Nav::A, &mut out);
    assert_eq!(
        p.editor.as_ref().unwrap().pad_axes(&p.page),
        Some([false, true])
    );
    nav(&mut p, Nav::Up, &mut out);
    nav(&mut p, Nav::A, &mut out);
    assert!(matches!(out.pop(), Some(Command::Field { value, .. }) if value=="4,95,96"));
}

#[test]
fn fixed_prefix_is_drawn_but_never_intercepts_selection_or_navigation() {
    let mut pg = page(0, 1);
    pg.fields
        .retain(|f| matches!(f.key.as_str(), "test" | "shape"));
    for (nav, key) in [(Nav::X, "reset"), (Nav::Y, "save"), (Nav::B, "back")] {
        pg.push(
            Field::new(key, key)
                .action()
                .footer(nav, Default::default()),
        );
    }
    let Control::Curve(c) = &mut pg.fields[1].control else {
        unreachable!()
    };
    c.linked = true;
    c.baseline = false;
    c.band = 0;
    c.points = vec![
        (44, 13),
        (53, 19),
        (60, 22),
        (70, 25),
        (75, 31),
        (78, 41),
        (84, 60),
        (90, 80),
        (95, 93),
    ];
    c.limits = c.points.iter().map(|&(x, _)| (x, x)).collect();
    c.y_limits = c.points.iter().map(|&(_, y)| (y, y)).collect();
    c.y_limits[8] = (80, 100);
    c.lower_bound.clear();
    assert!(c.valid());
    let mut p = Panel::new(pg);
    assert_eq!(p.page.fields.len(), 2);
    let mut m = Metrics::new(&p.page, 960., false, true);
    m.measure_primary(&p.page, 400.);
    assert_eq!(m.split, 0.);
    let editor = p.editor.as_mut().unwrap();
    let view = editor.render(&p.page, m, Default::default());
    assert_eq!(view.selected, 8);
    assert_eq!(view.points.row_data(8).unwrap().number, 1);
    for pin in view.points.iter().take(8) {
        assert_eq!(pin.number, 0);
        assert!(editor.plot.hit(pin.x, pin.y, 8).is_none());
    }
    let mut out = Vec::new();
    for n in [Nav::Left, Nav::Down, Nav::Down] {
        nav(&mut p, n, &mut out);
    }
    assert_eq!(p.field().unwrap().key, "test");
    nav(&mut p, Nav::Up, &mut out);
    assert_eq!(p.editor.as_ref().unwrap().fine, Some(1));
    nav(&mut p, Nav::Up, &mut out);
    assert_eq!(p.editor.as_ref().unwrap().point, 8);
    for n in [Nav::A, Nav::Right, Nav::Left, Nav::A] {
        nav(&mut p, n, &mut out);
    }
    assert!(out.is_empty());
    input(
        &mut p,
        Action::Gesture("tune:step:shape".into(), 1., 1.),
        &mut out,
    );
    assert!(matches!(out.pop(),Some(Command::Field { value,.. }) if value=="8,95,94"));
}

#[test]
fn protection_lifts_zero_requests_after_start_and_covers_the_high_end() {
    let pg = page(0, 1);
    let Control::Curve(mut c) = pg.field("shape").unwrap().control.clone() else {
        unreachable!()
    };
    c.linked = true;
    c.points = vec![(30, 0), (33, 0), (36, 0), (39, 0)];
    let mut path = Vec::new();
    plot::envelope(&c, &c.points, |x, y| path.push((x, y)));
    assert!(path.windows(2).any(|w| w == [(30., 0.), (30., 5.)]));
    assert_eq!(path.last(), Some(&(100., 85.)));
    c.baseline = false;
    path.clear();
    plot::envelope(&c, &c.points, |x, y| path.push((x, y)));
    assert!(path.iter().all(|&(_, y)| y >= 5.));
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
    assert_eq!(editor.plot.hit(b.x, b.y, 0), Some(1));
    assert_eq!(editor.plot.hit((a.x + b.x) / 2., b.y, 1), Some(1));
    assert_eq!(editor.plot.hit(10., 10., 1), None);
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
fn envelope_jumps_at_first_bound_and_intersects_affine_segments() {
    let pg = page(0, 1);
    let Control::Curve(mut c) = pg.field("shape").unwrap().control.clone() else {
        unreachable!()
    };
    c.points = vec![(30, 16), (33, 16), (36, 16), (39, 16)];
    c.lower_bound = vec![(77, 38), (90, 64)];
    let mut path = Vec::new();
    plot::envelope(&c, &c.points, |x, y| path.push((x, y)));
    assert!(path.windows(2).any(|w| w == [(30., 0.), (30., 16.)]));
    assert!(path
        .windows(3)
        .any(|w| w == [(39., 16.), (77., 16.), (77., 38.)]));
    c.baseline = false;
    c.lower_bound = vec![(50, 6), (70, 36)];
    path.clear();
    plot::envelope(&c, &c.points, |x, y| path.push((x, y)));
    assert_eq!(path[0], (0., 16.));
    assert!(path
        .iter()
        .any(|&(x, y)| (x - 56.6666667).abs() < 1e-6 && y == 16.));
    c.points = vec![(20, 10), (80, 70)];
    c.lower_bound = vec![(30, 40), (70, 40)];
    path.clear();
    plot::envelope(&c, &c.points, |x, y| path.push((x, y)));
    assert!(path
        .windows(3)
        .any(|w| w == [(30., 20.), (30., 40.), (50., 40.)]));
    assert!(path.contains(&(70., 60.)));
}

#[test]
fn band_tracks_the_held_range_and_reverts_without_an_authoritative_edit() {
    let mut pg = page(0, 1);
    pg.fields[0] = Field::new("width", "").range(0, 5, 1, 4).deferred_band();
    let mut p = Panel::new(pg.clone());
    p.locate("width");
    let mut m = Metrics::new(&p.page, 960., false, true);
    m.measure_primary(&p.page, 366.);
    let band = |p: &mut Panel| {
        let chart = p
            .editor
            .as_mut()
            .unwrap()
            .render(&p.page, m, Default::default());
        (chart.band * 100. / (chart.right - chart.left)).round() as i32
    };
    assert_eq!(band(&mut p), 4);
    let mut out = Vec::new();
    nav(&mut p, Nav::A, &mut out);
    nav(&mut p, Nav::Left, &mut out);
    assert_eq!(band(&mut p), 3);
    nav(&mut p, Nav::B, &mut out);
    assert_eq!(band(&mut p), 3);
    assert!(p.tune_busy());
    p.replace(pg);
    assert_eq!(band(&mut p), 4);
    assert!(!p.tune_busy());
}

#[test]
fn discrete_changes_cancel_by_grant_even_after_the_original_control_disappears() {
    let mut pg = page(0, 3);
    pg.fields.push(Field::new("mode", "").toggle(false));
    let mut p = Panel::new(pg);
    p.tune_submitted(&Command::Field {
        key: "mode".into(),
        value: "true".into(),
        revision: 3,
    });
    assert!(p.tune_busy());
    p.replace(page(0, 4));
    assert!(!p.tune_busy());
    let editor = p.editor.as_mut().unwrap();
    assert!(
        matches!(editor.cancel(&p.page),Some(Command::Preview{revision:4,key,value,phase:PreviewPhase::Cancel,..}) if key.is_empty() && value.is_empty())
    );
    assert!(editor.cancel(&p.page).is_none());
}

#[test]
fn interrupt_cancels_both_sides_of_an_in_flight_handoff_only_once() {
    for blur in [true, false] {
        let mut draft = page(0, 5);
        let mut p = Panel::new(draft.clone());
        let mut out = Vec::new();
        for n in [Nav::A, Nav::Down, Nav::A] {
            nav(&mut p, n, &mut out);
        }
        assert!(p.tune_busy());
        let editor = p.editor.as_mut().unwrap();
        assert!(
            matches!(editor.interrupt(&p.page,blur),Some(Command::Preview{revision:5,phase:PreviewPhase::Cancel,key,..}) if key.is_empty())
        );
        assert_eq!(p.tune_busy(), !blur);
        assert_eq!(p.editor.as_ref().unwrap().value(0).is_none(), blur);
        let Control::Curve(c) = &mut draft.fields[2].control else {
            unreachable!()
        };
        c.points[0].1 = 14;
        draft.revision = 6;
        p.replace(draft);
        assert!(!p.tune_busy());
        assert!(matches!(
            p.take_transfer_cancel(),
            Some(Command::Preview {
                revision: 6,
                serial: 1,
                phase: PreviewPhase::Cancel,
                ..
            })
        ));
        assert!(p.take_transfer_cancel().is_none());
        nav(&mut p, Nav::A, &mut out);
        assert_eq!(
            p.editor.as_ref().unwrap().value(0),
            Some(Value::Point(0, 10, 14))
        );
    }
}

#[test]
fn a_late_reset_cannot_cancel_newer_input_and_new_grants_cannot_finish_old_drags() {
    let mut p = Panel::new(page(0, 7));
    let mut out = Vec::new();
    let token = p.range_token(&p.page.fields[1], 1).unwrap();
    let drag = |op: &str| Action::Gesture(format!("tune:{op}:{token}"), 1., 0.);
    input(&mut p, drag("down"), &mut out);
    input(&mut p, drag("move"), &mut out);
    p.editor
        .as_mut()
        .unwrap()
        .update(&p.page, Instant::now(), &mut out);
    assert!(!p.tune_preview(PreviewState {
        revision: 7,
        serial: 0,
        reset: true,
        ..Default::default()
    }));
    assert!(p.tune_busy());
    p.replace(page(0, 8));
    assert!(p.tune_preview(PreviewState {
        revision: 8,
        serial: 0,
        reset: true,
        ..Default::default()
    }));
    input(&mut p, drag("move"), &mut out);
    input(&mut p, drag("up"), &mut out);
    assert_eq!(out.len(), 1);
    assert!(!p.tune_busy());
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
    drop(inputs);
    events.borrow_mut().clear();
    let replay = |p: &mut Panel, out: &mut Vec<Command>| {
        for (op, key, x, y) in events.borrow_mut().drain(..) {
            let action = Action::Gesture(format!("tune:{op}:{key}"), x, y);
            assert!(input(p, action, out));
        }
    };
    // A settings rail leaves the form one narrow, scrollable column.
    let active = wdeck_protocol::SettingsCategory::Input;
    p.page.settings = Some(wdeck_protocol::SettingsPage {
        active,
        categories: vec![(active, Vec::new())],
    });
    w.set_settings_page(true);
    for (reduced, width, height, u) in [(true, 1200, 670, 1.25), (false, 960, 536, 1.)] {
        w.global::<Palette>().set_light(reduced);
        w.global::<Palette>().set_reduced(reduced);
        w.window().set_size(slint::PhysicalSize::new(width, height));
        w.global::<Palette>().set_u(u);
        let view = p.render(&mut cache, &w, false, true, 1);
        assert!(!view.lines.row_data(0).unwrap().pinned);
        assert!(view.lines.row_data(2).unwrap().top > view.lines.row_data(1).unwrap().top);
        assert!(p.pan(80., true));
        let view = p.render(&mut cache, &w, false, true, 1);
        let item = view.lines.row_data(0).unwrap();
        let b = view.curve.points.row_data(1).unwrap();
        let scroll = view.scroll;
        assert!(scroll > item.top && scroll < item.top + b.y);
        let position = slint::LogicalPosition::new(
            (w.get_category_width() + view.pad + b.x) * u,
            (60. + view.fixed + item.top + b.y - scroll) * u,
        );
        w.set_data(view);
        window.draw_if_needed(|r| {
            r.render(&mut pixels, width as usize);
        });
        let mut out = Vec::new();
        w.window()
            .dispatch_event(WindowEvent::PointerPressed { position, button });
        assert_eq!(events.borrow()[0].0, "down");
        replay(&mut p, &mut out);
        assert_eq!(p.index, 0);
        assert_eq!(p.editor.as_ref().unwrap().point, 1);
        assert!(p.editor.as_ref().unwrap().adjusting());
        let revealed = p.render(&mut cache, &w, false, true, 1);
        assert!(revealed.scroll < scroll);
        w.set_data(revealed);
        window.draw_if_needed(|r| {
            r.render(&mut pixels, width as usize);
        });
        w.window()
            .dispatch_event(WindowEvent::PointerReleased { position, button });
        replay(&mut p, &mut out);
        assert!(!p.editor.as_ref().unwrap().adjusting());
        assert!(out.is_empty(), "reduced={reduced}");

        // A contact that stops a fling must never become an edit.
        w.global::<ScrollInput>()
            .set_stopped_surface("sheet".into());
        let position = slint::LogicalPosition::new(position.x, position.y + scroll * u);
        w.window()
            .dispatch_event(WindowEvent::PointerPressed { position, button });
        assert_eq!(events.borrow()[0].0, "brake");
        w.window()
            .dispatch_event(WindowEvent::PointerReleased { position, button });
        replay(&mut p, &mut out);
        assert!(out.is_empty());
        w.global::<ScrollInput>()
            .set_stopped_surface(Default::default());
    }
}
