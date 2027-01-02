use super::*;
use slint::Model;

fn view(layout: HudLayout) -> HudView {
    HudView {
        layout,
        items: HudItem::ALL.to_vec(),
        dock: HudDock::TopLeft,
        transparency: wdeck_protocol::HudConfig::default_transparency(),
        keyboard: None,
        sample: HudSample::default(),
    }
}

#[test]
fn templates_use_protocol_capacity_order_and_independent_missing_values() {
    for layout in HudLayout::ALL {
        let mut v = view(layout);
        v.items.reverse();
        let data = project(&v);
        assert_eq!(data.rows.row_count(), layout.capacity());
        for (row, item) in data.rows.iter().zip(&v.items) {
            assert_eq!(row.label.as_str(), item.label());
            assert_eq!(row.value.as_str(), "-");
        }
        assert_eq!(
            data.columns,
            match layout {
                HudLayout::Horizontal => 4,
                HudLayout::Compact => 2,
                HudLayout::Vertical => 1,
            }
        );
    }
    let mut v = view(HudLayout::Vertical);
    v.sample = HudSample {
        fps_tenths: Some(599),
        frame_us: Some(16_667),
        gpu_percent: Some(0),
        gpu_frame_us: Some(0),
        cpu_percent: None,
        queue_ms_per_sec: Some(0),
        temperature_tenths_c: Some(-4),
        battery_percent: Some(0),
        cpu_temperature_tenths_c: Some(516),
        gpu_temperature_tenths_c: None,
        intervals_us: vec![],
    };
    let data = project(&v);
    assert_eq!(
        data.rows
            .iter()
            .map(|row| row.value.to_string())
            .collect::<Vec<_>>(),
        ["59.9 FPS", "16.7 ms", "0%", "0.0 ms", "-", "0 ms/s", "-0.4 °C", "0%", "51.6 °C", "-"]
    );
    assert_eq!(data.scale_label.as_str(), "-");
}

#[test]
fn the_editor_and_overlay_share_geometry_but_never_supply_each_others_readings() {
    for layout in HudLayout::ALL {
        let mut v = view(layout);
        v.items = vec![
            HudItem::Temperature,
            HudItem::CpuTemperature,
            HudItem::GpuTemperature,
        ];
        v.transparency = 75;
        let demo = preview(&HudEditor {
            layout,
            items: v.items.clone(),
            transparency: v.transparency,
        });
        let live = project(&v);
        assert_eq!(demo.background_alpha, 0.25);
        assert_eq!(live.background_alpha, demo.background_alpha);
        assert_eq!(
            (demo.width, demo.height, demo.columns),
            (live.width, live.height, live.columns)
        );
        assert_eq!(demo.rows.row_count(), live.rows.row_count());
        for (example, missing) in demo.rows.iter().zip(live.rows.iter()) {
            assert_eq!(example.label, missing.label);
            assert!(example.available && !missing.available);
            assert_eq!(missing.value.as_str(), "-");
        }
        assert_eq!(demo.curve.size().width > 0, layout == HudLayout::Vertical);
        assert_eq!(live.curve.size().width, 0);
    }
}

#[test]
fn changing_only_background_transparency_keeps_readings_and_layout() {
    let original = view(HudLayout::Vertical);
    let data = project(&original);
    assert_eq!(data.background_alpha, 0.9);
    for (transparency, alpha) in [(0, 1.), (50, 0.5), (100, 0.), (u8::MAX, 0.)] {
        let mut changed = original.clone();
        changed.transparency = transparency;
        assert!(!same_display(&original, &changed));
        assert!(same_readings(&original, &changed));
        let result = project(&changed);
        assert_eq!(result.background_alpha, alpha);
        assert_eq!((result.width, result.height), (data.width, data.height));
    }
}

#[test]
fn curve_keeps_time_order_bounds_and_breaks_after_a_gap() {
    let mut v = view(HudLayout::Vertical);
    v.sample.frame_us = Some(12_000);
    v.sample.fps_tenths = Some(833);
    v.sample.intervals_us = vec![2_000, 17_000, 4_000];
    assert_eq!(history(&v), &[2_000, 17_000, 4_000]);
    let (graph, _) = curve(history(&v));
    let size = graph.size();
    assert!(size.width > 0 && size.height > 0);
    v.sample.intervals_us = vec![u32::MAX; HudSample::MAX_INTERVALS + 1];
    v.sample.intervals_us[0] = 0;
    assert_eq!(history(&v).len(), HudSample::MAX_INTERVALS);
    assert!(history(&v).iter().all(|&i| i == u32::MAX));
    v.sample.frame_us = None;
    assert!(history(&v).is_empty());
    v.sample.frame_us = Some(8_000);
    v.sample.intervals_us.clear();
    assert_eq!(project(&v).curve.size().width, 0);
    v.sample.intervals_us = vec![1_000, 2_000];
    v.layout = HudLayout::Compact;
    assert!(history(&v).is_empty());
}

#[test]
fn directions_are_passive_and_use_the_painted_hud_bounds() {
    let hint = DirectionHint {
        rows: vec![wdeck_protocol::DirectionRow {
            title: "主屏键盘".into(),
            steps: vec![DirectionStep::Up, DirectionStep::Left, DirectionStep::Up],
        }],
        entered: 2,
        mistake: false,
    };
    for event in [
        wdeck_protocol::Event::DirectionHint(Some(hint.clone())),
        wdeck_protocol::Event::DirectionHint(None),
    ] {
        assert_eq!(event.frame_content(42), 42);
    }
    let data = direction_data(hint);
    assert_eq!(data.entered, 2);
    assert_eq!(data.rows.row_count(), 1);
    let row = data.rows.row_data(0).unwrap();
    assert_eq!(row.steps.row_data(1).unwrap(), "←");
    assert!(direction_data(DirectionHint::default()).shown);
    assert!(!DirectionData::default().shown);

    let area = HudArea {
        width: 960.,
        height: 536.,
        notice: HudRect {
            x: 552.,
            y: 0.,
            width: 408.,
            height: 104.,
        },
        volume: HudRect {
            x: 18.,
            y: 18.,
            width: 220.,
            height: 44.,
        },
        ..Default::default()
    };
    for i in 0..=32 {
        let hud = HudRect {
            x: 8. + 22. * i as f32,
            y: 70.,
            width: 214.,
            height: 216.,
        };
        let panel = place_directions(
            area.clone(),
            HudPlacement {
                hud: hud.clone(),
                ..Default::default()
            },
            228.,
            240.,
        );
        assert_eq!((panel.width, panel.height), (228., 240.));
        for obstacle in [&area.notice, &area.volume, &hud] {
            assert!(!intersects(&panel, obstacle));
        }
    }
}

#[test]
fn hidden_metrics_do_not_refresh_the_panel() {
    let mut v = view(HudLayout::Horizontal);
    v.items = vec![HudItem::Fps];
    let mut next = v.clone();
    next.sample.battery_percent = Some(0);
    next.sample.gpu_temperature_tenths_c = Some(571);
    next.sample.intervals_us = vec![8_300, 9_100];
    assert!(same_display(&v, &next));
    next.sample.fps_tenths = Some(0);
    assert!(!same_display(&v, &next));
    next.sample.fps_tenths = None;
    next.dock = HudDock::BottomRight;
    assert!(!same_display(&v, &next));
    for event in [
        wdeck_protocol::Event::Hud(Some(Box::new(next))),
        wdeck_protocol::Event::Hud(None),
    ] {
        assert_eq!(event.frame_content(42), 42);
    }
}

#[test]
fn changing_only_the_underlying_keyboard_moves_the_panel_without_changing_the_sample() {
    let mut v = view(HudLayout::Vertical);
    let mut last = v.clone();
    for edge in [Some(KeyboardEdge::Bottom), Some(KeyboardEdge::Top), None] {
        v.keyboard = edge;
        assert!(!same_display(&last, &v));
        assert!(same_readings(&last, &v));
        assert_eq!(history(&last), history(&v));
        let panel = project(&v);
        assert_eq!(panel.editor_visible, edge.is_some());
        assert_eq!(panel.editor_top, edge == Some(KeyboardEdge::Top));
        last = v.clone();
    }
}

#[test]
fn requested_dock_returns_after_temporary_obstacles_disappear() {
    let screen = HudRect {
        x: 0.,
        y: 0.,
        width: 960.,
        height: 536.,
    };
    let sidebar = HudRect {
        x: 558.,
        width: 402.,
        ..screen
    };
    let keyboard = HudRect {
        y: 260.,
        height: 276.,
        ..screen
    };
    let banner = HudRect {
        x: 552.,
        y: 18.,
        width: 390.,
        height: 86.,
    };
    let volume = HudRect {
        x: 18.,
        y: 18.,
        width: 220.,
        height: 44.,
    };
    let dialog = HudRect {
        x: 247.,
        y: 12.,
        width: 466.,
        height: 512.,
    };
    let footer = HudRect {
        y: 482.,
        height: 54.,
        ..screen
    };
    let middle = HudRect {
        y: 120.5,
        height: 54.,
        ..screen
    };
    let partial = HudRect {
        y: 361.5,
        height: 54.,
        ..screen
    };
    for layout in HudLayout::ALL {
        let mut v = view(layout);
        for dock in [
            HudDock::TopLeft,
            HudDock::TopRight,
            HudDock::BottomLeft,
            HudDock::BottomRight,
        ] {
            v.dock = dock;
            let data = project(&v);
            let area = HudArea {
                width: screen.width,
                height: screen.height,
                panel_width: data.width,
                panel_height: data.height,
                right: data.right,
                bottom: data.bottom,
                ..Default::default()
            };
            let original = place(area.clone());
            assert_eq!(original.width, data.width);
            assert_eq!(original.height, data.height);
            assert_eq!(original.x > 100., data.right);
            assert_eq!(original.y > 100., data.bottom);
            for bounds in [
                vec![banner.clone(), volume.clone()],
                vec![footer.clone(), middle.clone(), partial.clone()],
                vec![sidebar.clone(), keyboard.clone(), volume.clone()],
                vec![sidebar.clone(), dialog.clone(), footer.clone()],
                vec![
                    footer.clone(),
                    volume.clone(),
                    banner.clone(),
                    dialog.clone(),
                ],
            ] {
                let result = solve(&area, &bounds, &[], None);
                assert!(result.width > 0. && result.height > 0.);
                assert!(result.x >= 0. && result.y >= 0.);
                assert!(result.x + result.width <= screen.width);
                assert!(result.y + result.height <= screen.height);
                assert!(bounds.iter().all(|b| !intersects(&result, b)));
                assert_eq!(place(area.clone()), original);
            }
        }
    }
}

#[test]
fn both_tracks_follow_the_visible_edges_on_reversal_during_corner_travel() {
    for layout in HudLayout::ALL {
        let panel = project(&view(layout));
        let mut area = HudArea {
            width: 960.,
            height: 540.,
            right: true,
            bottom: true,
            panel_width: panel.width,
            panel_height: panel.height,
            ..Default::default()
        };
        let original = place(area.clone());
        for amount in [0., 0.25, 0.6, 0.45, 0.9, 1., 0.55, 0.] {
            area.side = amount * 402.;
            let frame = place(area.clone());
            assert!((frame.x + frame.width + area.side + GAP - area.width).abs() < 0.001);
            assert!((frame.y + frame.height + GAP - area.height).abs() < 0.001);
            let scale = ((area.width - area.side - 2. * GAP) / panel.width).min(1.);
            assert!((frame.height - panel.height * scale).abs() < 0.001);
            let keyboard = HudRect {
                x: 0.,
                y: area.height * (1. - 0.51 * amount),
                width: area.width,
                height: area.height * 0.51,
            };
            for local in [true, false] {
                let mut moving = area.clone();
                if local {
                    moving.keyboard = keyboard.clone();
                } else {
                    moving.editor = keyboard.clone();
                }
                let above = place(moving.clone());
                assert!((above.y + above.height + GAP - keyboard.y).abs() < 0.001);
                moving.origin = original.clone();
                moving.remaining = 0.9;
                moving.bottom = false;
                moving.right = false;
                let pose = place(moving);
                assert!(pose.x + pose.width + GAP <= area.width - area.side + 0.001);
                assert!(pose.y + pose.height + GAP <= keyboard.y + 0.001);
                assert!(pose.width > 0. && pose.height > 0.);
            }
        }
        assert_eq!(place(area), original);
    }
}

#[test]
fn interrupted_travel_continues_at_the_current_pose_and_avoids_partial_rows() {
    let mut area = HudArea {
        width: 960.,
        height: 540.,
        panel_width: 415.,
        panel_height: 32.,
        ..Default::default()
    };
    area.origin = place(area.clone());
    area.right = true;
    area.bottom = true;
    area.remaining = 0.75;
    let current = place(area.clone());
    assert!(current.x > GAP && current.x < 200.);
    assert!(current.y > GAP && current.y < 150.);
    area.origin = current.clone();
    area.remaining = 1.;
    area.right = false;
    area.bottom = false;
    assert_eq!(place(area.clone()), current);
    area.controls = HudRect {
        x: 0.,
        y: -32.,
        width: 960.,
        height: 51.,
    };
    area.pitch = 243.;
    area.close_mask = 0b001_001_001;
    area.footer = 54.;
    area.bottom = true;
    for step in 0..=100 {
        area.remaining = step as f32 / 100.;
        let pose = place(area.clone());
        assert!(pose.y + pose.height <= area.height - area.footer);
        for i in 0..3 {
            let strip = HudRect {
                y: area.controls.y + i as f32 * area.pitch,
                ..area.controls
            };
            assert!(!intersects(&pose, &strip));
        }
    }
}

fn upper_right() -> HudArea {
    HudArea {
        width: 960.,
        height: 540.,
        right: true,
        rail: 65.,
        panel_width: 415.,
        panel_height: 32.,
        ..Default::default()
    }
}

#[test]
fn sidebar_turns_the_corner_before_the_volume_gap_closes() {
    let mut area = HudArea {
        volume: HudRect {
            x: 18.,
            y: 18.,
            width: 220.,
            height: 44.,
        },
        ..upper_right()
    };
    let mut previous = place(area.clone());
    assert_eq!(previous.y, GAP);
    for pixel in (0..=402).chain((0..402).rev()) {
        area.side = pixel as f32;
        let pose = place(area.clone());
        assert!(!intersects(&pose, &area.volume));
        assert_eq!(pose.x + pose.width + GAP, area.width - area.side);
        assert!(
            (pose.y - previous.y).abs() <= 1.001,
            "{pixel} {previous:?} {pose:?}"
        );
        if pixel >= 291 {
            assert_eq!(pose.y, 70.);
        }
        previous = pose;
    }
    assert_eq!(previous.y, GAP);
}

#[test]
fn scroll_only_avoids_the_visible_close_buttons() {
    let mut area = HudArea {
        width: 960.,
        height: 540.,
        panel_width: 214.,
        panel_height: 216.,
        footer: 54.,
        controls: HudRect {
            x: 275.,
            y: 13.,
            width: 38.,
            height: 38.,
        },
        pitch: 243.,
        column_pitch: 304.,
        close_mask: 0b001_111_111,
        ..Default::default()
    };
    for scroll in (0..=243).chain((0..243).rev()) {
        area.controls.y = 13. - scroll as f32;
        let frame = place(area.clone());
        assert_eq!(
            (frame.x, frame.y, frame.width, frame.height),
            (8., 8., 214., 216.),
            "{scroll}"
        );
    }
    area.right = true;
    area.controls.y = 13.;
    area.close_mask = 0b011;
    assert_eq!(place(area.clone()).y, GAP);
    area.close_mask = 0b111;
    let frame = place(area);
    assert!(frame.y >= 59. || frame.x + frame.width <= 875.);
}

#[test]
fn entering_and_reversing_notice_use_its_moving_bounds() {
    let mut area = upper_right();
    let mut previous = 112.;
    for pixel in (0..=402).chain((0..402).rev()) {
        area.side = pixel as f32;
        let t = area.side / 402.;
        area.landing = HudRect {
            x: 552. + 83. * t,
            y: 18. + 36. * t,
            width: 390. - 77. * t,
            height: 86.,
        };
        let pose = place(area.clone());
        assert!(!intersects(&pose, &area.landing), "{pixel} {pose:?}");
        assert!(
            (pose.y - previous).abs() < 3.,
            "{pixel} {previous} {pose:?}"
        );
        if pixel == 201 {
            assert_eq!(pose.y, 130.);
        }
        if pixel == 402 {
            assert_eq!(pose.y, GAP);
        }
        previous = pose.y;
        let travel = place(HudArea {
            origin: HudRect {
                x: 537.,
                y: 8.,
                width: 415.,
                height: 32.,
            },
            remaining: 0.7,
            ..area.clone()
        });
        assert!(!intersects(&travel, &area.landing));
    }
}

#[test]
fn sidebar_releases_inactive_close_targets_and_clears_popups_from_all_corners() {
    // Include the default six-reading graph, the full graph and the
    // four-reading horizontal panel that just reaches the moving banner.
    for (width, height) in [
        (214., 216.),
        (214., 282.),
        (214., 304.),
        (280., 120.),
        (280., 54.),
        (550., 32.),
        (415., 32.),
    ] {
        for (right, bottom) in [(false, false), (true, false), (false, true), (true, true)] {
            for mask in [0, 0b010, 0b010_010, 0b001_100, 0b111_111] {
                for (notice, volume, feedback) in [
                    (false, false, false),
                    (true, false, false),
                    (false, true, false),
                    (true, true, false),
                    (false, false, true),
                    (false, true, true),
                    (true, false, true),
                    (true, true, true),
                ] {
                    let mut area = HudArea {
                        panel_width: width,
                        panel_height: height,
                        right,
                        bottom,
                        footer: if mask == 0 { 0. } else { 54. },
                        close_mask: mask,
                        controls: HudRect {
                            x: 275.,
                            y: 13.,
                            width: 38.,
                            height: 38.,
                        },
                        pitch: 243.,
                        column_pitch: 304.,
                        ..upper_right()
                    };
                    if volume {
                        area.volume = HudRect {
                            x: if mask == 0 { 18. } else { 370. },
                            y: 18.,
                            width: 220.,
                            height: 44.,
                        };
                    }
                    if notice {
                        area.notice = HudRect {
                            x: 552.,
                            y: 0.,
                            width: 408.,
                            height: 104.,
                        };
                    }
                    if feedback {
                        area.feedback = HudRect {
                            x: 552.,
                            y: 421.,
                            width: 408.,
                            height: 56.,
                        };
                    }
                    let start = place(area.clone());
                    let mut last = start.clone();
                    for step in (0..=402).chain((0..402).rev()) {
                        let t = step as f32 / 402.;
                        area.side = step as f32;
                        area.sidebar_progress = t;
                        if notice && step > 0 {
                            area.landing = HudRect {
                                x: 552. + 83. * t,
                                y: 18. + 36. * t,
                                width: 390. - 77. * t,
                                height: 86.,
                            };
                        } else {
                            area.landing = HudRect::default();
                        }
                        let frame = place(area.clone());
                        assert!(frame.width > 0. && frame.height > 0.);
                        if feedback && mask == 0 && bottom && height == 32. {
                            assert!((frame.y + frame.height + GAP - area.height).abs() < 0.001);
                        }
                        assert!(frame.x + frame.width + area.side + GAP <= area.width + 0.001);
                        assert!(frame.y + frame.height + area.footer + GAP <= area.height + 0.001);
                        assert!(
                            !intersects(&frame, &area.volume)
                                && !intersects(&frame, &area.landing)
                                && !intersects(&frame, &area.feedback)
                        );
                        assert!(
                            (frame.x - last.x).abs() < 3.
                                && (frame.y - last.y).abs() < 3.
                                && (frame.width - last.width).abs() < 3.
                                && (frame.height - last.height).abs() < 3.,
                            "{area:?}: {last:?} -> {frame:?}"
                        );
                        last = frame;
                    }
                    assert_eq!(last, start);
                }
            }
        }
    }
}

#[test]
fn two_docks_have_one_order_and_never_overlap_the_nine_live_close_buttons() {
    for i in 0..16 {
        let mut area = HudArea {
            badge: true,
            right: i & 1 != 0,
            bottom: i & 2 != 0,
            badge_right: i & 4 != 0,
            badge_bottom: i & 8 != 0,
            ..upper_right()
        };
        let pair = layout(area.clone());
        let same = i % 4 == i / 4;
        assert_eq!(
            pair.hud,
            place(HudArea {
                badge: false,
                ..area.clone()
            })
        );
        assert!(!intersects(&pair.hud, &pair.badge));
        if same {
            assert_eq!(
                pair.hud.y - pair.badge.y,
                if area.bottom { 40. } else { -40. }
            );
        }
        let single = layout(HudArea {
            panel_width: 0.,
            panel_height: 0.,
            ..area.clone()
        });
        assert_eq!(single.badge.x, if area.badge_right { 840. } else { 8. });
        assert_eq!(single.badge.y, if area.badge_bottom { 500. } else { 8. });
        area.controls = HudRect {
            x: 274.,
            y: 12.,
            width: 38.,
            height: 38.,
        };
        area.pitch = 237.;
        area.column_pitch = 304.;
        area.close_mask = 511;
        let grid = layout(area.clone());
        for n in 0..9 {
            let button = HudRect {
                x: 274. + (n % 3) as f32 * 304.,
                y: 12. + (n / 3) as f32 * 237.,
                ..area.controls
            };
            for panel in [&grid.hud, &grid.badge] {
                assert!(panel.width > 0. && !intersects(panel, &button));
            }
        }
        let direction = place_directions(area, grid.clone(), 220., 216.);
        assert!(!intersects(&direction, &grid.hud) && !intersects(&direction, &grid.badge));
    }
}

#[test]
fn badge_never_shrinks_below_the_compact_icon_and_splits_on_narrow_surfaces() {
    let mut area = HudArea {
        badge: true,
        badge_right: true,
        panel_width: 550.,
        ..upper_right()
    };
    let mut motion = Vec::new();
    for x in 0..=402 {
        area.side = x as f32;
        area.sidebar_progress = area.side / 402.;
        let pair = layout(area.clone());
        assert!(!intersects(&pair.hud, &pair.badge));
        assert_eq!(pair.badge.width, 112.);
        assert!(pair.badge.x + pair.badge.width <= 960. - area.side - GAP);
        motion.push(pair);
    }
    assert_eq!(motion.last().unwrap().hud.width, 542.);
    for pair in motion.into_iter().rev() {
        area.sidebar_progress = area.side / 402.;
        assert_eq!(layout(area.clone()), pair);
        area.side -= 1.;
    }
    let mut area = HudArea {
        badge: true,
        badge_right: true,
        bottom: true,
        badge_bottom: true,
        feedback: HudRect {
            x: 552.,
            y: 421.,
            width: 408.,
            height: 56.,
        },
        ..upper_right()
    };
    let pair = layout(area.clone());
    assert_eq!(pair.hud.y, 500.);
    assert!(pair.badge.y + pair.badge.height <= area.feedback.y - GAP);
    area.panel_width = 0.;
    area.panel_height = 0.;
    area.side = 890.;
    assert_eq!(layout(area.clone()).badge.width, 38.);
    area.side = 910.;
    assert_eq!(layout(area).badge.width, 0.);
}
