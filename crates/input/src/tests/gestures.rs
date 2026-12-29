use super::*;

fn handheld(now: Instant, target: Target, preset: Preset) -> Engine {
    let mut engine = Engine::default();
    attach_at(&mut engine, 1, "inputplumber:xb360", vec![], [0.; 6], now);
    attach_at(
        &mut engine,
        2,
        "inputplumber:keyboard",
        vec![],
        [0.; 6],
        now,
    );
    focus(&mut engine, target, preset);
    engine.configure(
        InputCommand::RecordSidebarBanner {
            changed_at: now,
            banner: SidebarBanner::None,
        },
        now,
    );
    engine.effects.clear();
    engine
}

#[test]
fn paired_resync_cancels_sidebar_before_the_old_release() {
    let now = Instant::now();
    let mut engine = handheld(now, UI, Preset::desktop());
    engine.physical(
        PhysicalEvent::Timed {
            device: 2,
            at: at(now, 1),
            sample: DeviceSample::Button {
                button: Button::QuickAccess,
                pressed: true,
            },
        },
        at(now, 1),
    );
    engine.physical(
        PhysicalEvent::Resynchronized {
            device: 1,
            held: vec![],
            axes: [0.; 6],
        },
        at(now, 2),
    );
    button(&mut engine, 2, Button::QuickAccess, false, at(now, 3));
    assert!(take(&mut engine).0.is_empty());
}
