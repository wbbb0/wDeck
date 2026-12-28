//! Session owns the authorization decision even if an old worker sample is queued.
use super::*;
use crate::focus::{Layer, Scene, Target};
use wdeck_input::{Axis, Button, DeviceInfo, DeviceSample, Observation};

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn sidebar_actor_retires_observation_before_focus_handoff_without_losing_the_draft() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"), "isolated checks only");
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
    let home = Role::Home;
    let base = Target::ui(home, 1, "home".into());
    core.focus.current = Some(Scene {
        base: base.clone(),
        layer: None,
    });
    core.focus.confirmed = true;
    core.focus.epoch = 7;
    core.focus.phase = focus::Phase::Idle;
    core.waiting = None;
    core.input(InputEvent::DeviceAdded(DeviceInfo {
        id: 22,
        name: "Fixture".into(),
        path: "inputplumber:xb360".into(),
        buttons: vec![Button::South],
        axes: vec![Axis::LeftX],
    }))?;
    let press = |core: &mut Core, key: &str, value: &str| {
        let revision = core.pages.permits[&home].wire.revision;
        core.field(home, revision, key, value.into())
    };
    let device = "layout.device.22";
    core.push(home, View::Layout(None))?;
    press(&mut core, "layout.devices", "")?;
    press(&mut core, device, "")?;
    assert!(core.layouts.observing_device());
    assert!(core.focus.banner(2, true).is_some());
    assert_eq!(core.focus.ack_banner(core.focus.compositor, 1), Some(true));
    assert!(core.layout_observation_allowed());
    press(&mut core, "layout.test.axis.LeftX", "")?;
    assert_eq!(core.pages.permits[&home].wire.id, "layout.calibration");
    let stale = core.pages.permits[&home].wire.revision;
    let side = Scene {
        base: base.clone(),
        layer: Some(Layer::new(Role::Shell, 2, false)),
    };
    core.request_focus(side)?;
    assert!(!core.layouts.observing_device());
    assert_eq!(core.pages.permits[&home].wire.id, "layout.devices");
    core.field(home, stale, "layout.cal.neutral", String::new())?;
    core.map()?;
    assert_eq!(core.pages.view(home), Some(View::Layout(None)));
    // Complete a return to Home without waiting for a real compositor.
    core.focus.current = Some(Scene { base, layer: None });
    core.focus.target = None;
    core.focus.phase = focus::Phase::Idle;
    core.focus.confirmed = true;
    core.render_page(home)?;
    assert_eq!(core.pages.permits[&home].wire.id, "layout.devices");
    assert!(!core.layouts.observing_device());
    press(&mut core, device, "")?;
    assert!(core.layouts.observing_device());
    core.control.idle.begin_explicit_sleep();
    core.input(InputEvent::Observed {
        observation: Observation {
            device: 22,
            generation: 1,
        },
        sample: DeviceSample::Axis {
            axis: Axis::LeftX,
            raw: 999,
            normalized: 1.0,
        },
    })?;
    assert!(!core.layouts.observing_device());
    core.control.idle.finish_explicit_sleep(false);
    press(&mut core, device, "")?;
    assert!(core.layouts.observing_device());
    core.editor_target(home, 8, true)?;
    assert!(!core.layouts.observing_device());
    core.editor_target(home, 0, false)?;
    core.back(home)?;
    press(&mut core, "layout.temporary_edit", "")?;
    press(&mut core, "layout.button.South", "")?;
    press(&mut core, "layout.binding.keys", "Tab")?;
    let editor = core.pages.permits[&home].wire.clone();
    assert!(core
        .layouts
        .retained_page(Some("other-installation"), false)
        .is_none());
    assert!(core.layouts.retained_page(None, true).is_none());
    assert_eq!(editor.id, "layout.editor");
    core.push(home, View::Theme)?;
    core.pop(home)?;
    assert_eq!(core.pages.permits[&home].wire.fields, editor.fields);
    press(&mut core, "layout.save", "")?;
    assert_eq!(
        core.layouts.preset(&core.db, None)?.binding(Button::South),
        wdeck_input::Binding::Key {
            key: wdeck_input::Key::Tab
        }
    );
    Ok(())
}
