use super::*;
use std::collections::HashSet;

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
    for device in [DeviceKind::PocketDs, DeviceKind::Odin3, DeviceKind::Generic] {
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
                face == Face::Rear && device != DeviceKind::Odin3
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
    for id in ["Home", "QuickAccess", "BackLeft", "BackRight"] {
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
