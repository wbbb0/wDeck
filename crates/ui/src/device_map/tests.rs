use super::*;
use std::collections::HashSet;

#[test]
fn library_summary_prioritizes_motion_and_face_buttons_in_physical_order() {
    for device in [
        DeviceKind::PocketDs,
        DeviceKind::Odin3,
        DeviceKind::Ally,
        DeviceKind::Generic,
    ] {
        let page = editor(device);
        let preset = LayoutPreview {
            bindings: page
                .fields
                .iter()
                .rev()
                .map(|field| LayoutBinding {
                    key: field.key.clone(),
                    value: field.key.clone(),
                    fn_value: field.key.ends_with("South").then(|| "Esc".into()),
                })
                .collect(),
            ..Default::default()
        };
        let summary = library::summary(device, &preset);
        let labels = summary
            .iter()
            .take(6)
            .map(|b| b.label.as_str())
            .collect::<Vec<_>>();
        assert_eq!(labels, ["左摇杆", "右摇杆", "A", "B", "X", "Y"]);
        assert_eq!(summary[0].value, "layout.stick.left");
        assert_eq!(summary[1].value, "layout.stick.right");
        assert_eq!(summary[2].fn_value, "Esc");
        assert!(summary[1].fn_value.is_empty());
        assert_eq!(summary.len(), preset.bindings.len());
    }
}

fn editor(device: DeviceKind) -> Page {
    let mut page = Page::new("layout.editor", "测试");
    let mut map = DeviceMap {
        device,
        ..Default::default()
    };
    for p in [Face::Front, Face::Top, Face::Rear]
        .into_iter()
        .flat_map(|face| parts(device, face))
    {
        if p.id.is_empty() {
            continue;
        }
        assert!(page.field(p.id).is_none(), "{}", p.id);
        page.push(Field::new(p.id, p.label).action());
        map.items.push(MapItem {
            key: p.id.to_owned(),
            ..Default::default()
        });
    }
    page.device_map = Some(map);
    page
}

#[test]
fn every_editable_part_is_reachable_from_every_other_part() {
    for device in [
        DeviceKind::PocketDs,
        DeviceKind::Odin3,
        DeviceKind::Ally,
        DeviceKind::Generic,
    ] {
        let page = editor(device);
        let mut pos = MapFocus {
            device,
            ..Default::default()
        };
        for face in [Face::Front, Face::Top, Face::Rear] {
            pos.face = face;
            let all = pos.selectable(&page, face).collect::<Vec<_>>();
            assert_eq!(
                all.is_empty(),
                face == Face::Rear && !matches!(device, DeviceKind::Odin3 | DeviceKind::Ally)
            );
            for start in &all {
                let mut seen = HashSet::new();
                let mut todo = vec![*start];
                while let Some(key) = todo.pop() {
                    if !seen.insert(key.id) {
                        continue;
                    }
                    for dir in [Nav::Left, Nav::Right, Nav::Up, Nav::Down] {
                        pos.select(key);
                        pos.move_cursor(&page, dir);
                        todo.push(pos.current(&page).unwrap());
                    }
                }
                let missing = all
                    .iter()
                    .filter(|p| !seen.contains(p.id))
                    .map(|p| p.id)
                    .collect::<Vec<_>>();
                assert!(
                    missing.is_empty(),
                    "{device:?} {face:?} {} cannot reach {missing:?}",
                    start.id
                );
            }
        }
    }
}

#[test]
fn view_memory_and_inert_controls() {
    let page = editor(DeviceKind::PocketDs);
    let mut pos = MapFocus {
        device: DeviceKind::PocketDs,
        ..Default::default()
    };
    for id in [
        "Home",
        "QuickAccess",
        "Power",
        "VolumeUp",
        "VolumeDown",
        "BackLeft",
        "BackRight",
    ] {
        assert_eq!(
            pos.action(&page, &Action::Click(format!("map:layout.button.{id}"))),
            None
        );
    }
    let click = Action::Click("map:layout.button.Dots".into());
    assert_eq!(pos.action(&page, &click).unwrap(), "layout.button.Dots");
    pos.cycle(&page);
    assert_eq!(pos.face, Face::Top);
    assert_eq!(pos.action(&page, &click), None);
    assert!(pos.selectable(&page, Face::Top).any(|p| p.label == "LC"));
    pos.cycle(&page);
    assert_eq!(pos.current(&page).unwrap().id, "layout.button.Dots");
    assert_eq!(
        pos.action(&page, &Action::Click("map-edit:layout.button.South".into())),
        None
    );
}

#[test]
fn callouts_leave_all_physical_controls_and_other_tags_clear() {
    for device in [
        DeviceKind::PocketDs,
        DeviceKind::Odin3,
        DeviceKind::Ally,
        DeviceKind::Generic,
    ] {
        for face in Face::ALL {
            let height = 0.079 / face.aspect(device);
            for tag in parts(device, face) {
                let Some((x, y, w)) = tag.callout else {
                    continue;
                };
                assert!(!tag.id.is_empty());
                for other in parts(device, face) {
                    let clear = |ox: f32, oy: f32, ow: f32, oh: f32| {
                        (x - ox).abs() >= (w + ow) * 0.5 || (y - oy).abs() >= (height + oh) * 0.5
                    };
                    assert!(
                        clear(other.x, other.y, other.w, other.h),
                        "{device:?} {} overlaps physical {}",
                        tag.id,
                        other.label
                    );
                    if let Some((ox, oy, ow)) = other.callout {
                        if other.id != tag.id {
                            assert!(
                                clear(ox, oy, ow, height),
                                "{device:?} {} overlaps tag {}",
                                tag.id,
                                other.id
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn direct_switches_only_accept_available_views_and_a_different_layer() {
    let mut page = editor(DeviceKind::PocketDs);
    let mut focus = MapFocus {
        device: DeviceKind::PocketDs,
        ..Default::default()
    };
    let click = |name: &str| Action::Click(name.to_string());
    focus.action(&page, &click("map-face:rear"));
    assert_eq!(focus.face, Face::Front);
    focus.action(&page, &click("map-face:top"));
    assert_eq!(focus.face, Face::Top);
    assert_eq!(focus.action(&page, &click("map-layer:fn")), None);
    page.push(Field::new("layout.layer", "层").action());
    assert_eq!(focus.action(&page, &click("map-layer:base")), None);
    assert_eq!(
        focus.action(&page, &click("map-layer:fn")).as_deref(),
        Some("layout.layer")
    );
    page.device_map.as_mut().unwrap().fn_layer = true;
    assert_eq!(focus.action(&page, &click("map-layer:fn")), None);
}
