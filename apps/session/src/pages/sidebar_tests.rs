//! Exercise the sidebar against a disposable library, window and process identity.
use super::*;
use crate::focus::{Layer, Scene, Target};
use wdeck_launcher::ProcessIdentity;

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn sidebar_actor_uses_the_verified_application_and_keeps_overrides_separate() -> Result<()> {
    use perf::Profile::{Balanced, Eco, Performance};
    use wdeck_layouts::BuiltinLayout::{Desktop, Xbox};
    ensure!(enabled("WD_ISOLATED"), "isolated checks only");
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
    let record = super::disk_tests::publish(&mut core)?;
    let game = record.id();
    let shell = Role::Shell;
    core.focus.current = Some(Scene {
        base: Target::ui(Role::Home, 1, "home".into()),
        layer: Some(Layer::new(shell, 2, false)),
    });
    core.focus.confirmed = true;
    core.control.capabilities.profiles = vec![Eco, Balanced, Performance];
    core.pages.shelf = ShelfTab::System;
    core.open_shelf(None)?;
    let page = &core.pages.permits[&shell].wire;
    assert_eq!(
        page.fields
            .iter()
            .map(|f| f.label.as_str())
            .collect::<Vec<_>>(),
        ["输入布局", "性能预设", "打开应用设置", "声音设置"]
    );
    assert!(page.fields[2].disabled);
    assert!(page.fields[3].checked(""));
    let first = page.revision;
    core.field(shell, first, "layout-override", "1".into())?;
    for role in [
        Role::Home,
        Role::Shell,
        Role::Import,
        Role::Files,
        Role::Switcher,
    ] {
        assert_eq!(core.control.manual_layout(Some(role), Some(&game)), None);
    }
    assert_eq!(core.control.manual_layout(None, Some(&game)), Some(Xbox));
    assert_eq!(core.control.manual_layout(None, None), None);
    core.field(shell, first, "layout-override", "2".into())?;
    assert_eq!(core.control.layout_override, Some(Xbox));

    core.focus.current.as_mut().unwrap().base = Target {
        task: game.clone(),
        role: None,
        window: 50,
        app_id: 100,
    };
    core.focus.epoch += 1;
    let stale = core.pages.permits[&shell].wire.revision;
    core.field(shell, stale, "profile", "1".into())?;
    assert_eq!(core.control.profile_override, None);
    assert!(core.pages.permits[&shell].wire.fields[2].disabled);
    core.tasks.groups.insert(
        game.clone(),
        vec![ProcessIdentity {
            pid: 10,
            start_ticks: 20,
        }],
    );
    core.tasks.windows.push(platform::WindowInfo {
        window: 50,
        pid: 10,
        app_id: 100,
        class: String::new(),
        title: String::new(),
        transient_for: None,
        kind: platform::WindowKind::Normal,
        override_redirect: false,
        modal: false,
        mapped: true,
        supports_delete: true,
        start_time: Some(20),
        pid_verified: true,
        overlay: false,
    });
    let index = core.games.iter().position(|r| r.id() == game).unwrap();
    core.games[index].options.performance.profile = Some(Eco);
    let saved = core.layouts.summary(&core.db, Some(&game))?.name;
    // A nested candidate must render the game underneath without granting
    // that candidate permission to change the game or its settings.
    let phase = core.focus.phase;
    let mut grid = core.focus.current.clone().unwrap();
    grid.layer = Some(Layer::new(Role::Switcher, 77, false));
    let target = core.focus.target.replace(grid.with_sidebar(true).unwrap());
    core.focus.phase = crate::focus::Phase::Frame;
    core.focus.confirmed = false;
    core.render_page(shell)?;
    let candidate = &core.pages.permits[&shell].wire;
    assert!(candidate.fields[2].checked(""));
    assert!(
        matches!(&candidate.fields[1].control, Control::Choice { items, .. }
        if items[0] == "跟随应用设置（节能）")
    );
    assert!(core.focused_install().is_none());
    assert!(core
        .focus
        .page_receiver(core.focus.epoch, Role::Switcher)
        .is_none());
    core.focus.target = target;
    core.focus.phase = phase;
    core.focus.confirmed = true;
    core.render_page(shell)?;
    let page = &core.pages.permits[&shell].wire;
    assert!(page.fields[2].checked(""));
    assert!(
        matches!(&page.fields[1].control, Control::Choice { items, .. }
        if items == &["跟随应用设置（节能）", "节能", "均衡", "性能"])
    );
    for (key, value) in [("layout-override", "2"), ("profile", "3")] {
        core.field(
            shell,
            core.pages.permits[&shell].wire.revision,
            key,
            value.into(),
        )?;
    }
    assert_eq!(core.control.manual_layout(None, None), Some(Desktop));
    assert_eq!(core.control.profile_override, Some(Performance));
    for key in ["layout-override", "profile"] {
        core.field(
            shell,
            core.pages.permits[&shell].wire.revision,
            key,
            "0".into(),
        )?;
    }
    assert_eq!(core.control.layout_override, None);
    assert_eq!(core.control.profile_override, None);
    assert_eq!(core.games[index].options.performance.profile, Some(Eco));
    assert_eq!(core.layouts.summary(&core.db, Some(&game))?.name, saved);
    core.tasks.windows[0].start_time = Some(21);
    core.render_page(shell)?;
    assert!(core.pages.permits[&shell].wire.fields[2].disabled);
    core.tasks.windows[0].start_time = Some(20);
    core.games.remove(index);
    core.render_page(shell)?;
    assert!(core.pages.permits[&shell].wire.fields[2].disabled);
    core.reload()?;
    assert!(core.pages.permits[&shell].wire.fields[2].checked(""));

    // The optional control is session-wide. The previously issued permit
    // cannot authorize it, and selection tracks the worker's readback.
    let index = core.games.iter().position(|r| r.id() == game).unwrap();
    core.games[index].options.performance.profile = Some(Eco);
    core.games[index].options.performance.frame_limit = Some(40);
    let game_settings = core.games[index].options.performance;
    let stale = core.pages.permits[&shell].wire.revision;
    let (sender, receiver) = std::sync::mpsc::channel();
    let power = std::mem::replace(&mut core.services.power, sender);
    core.managed = true;
    core.control.capabilities.cpu_acceleration = Some(perf::CpuAcceleration::Auto);
    core.render_page(shell)?;
    let key = "cpu-acceleration";
    let page = &core.pages.permits[&shell].wire;
    let revision = page.revision;
    assert!(matches!(&page.field(key).unwrap().control,
        Control::Choice { items, index: 1 } if items == &["关闭", "自动", "持续"]));
    core.field(shell, stale, key, "2".into())?;
    core.field(shell, revision, key, "3".into())?;
    assert!(receiver.try_recv().is_err());
    core.field(shell, revision, key, "2".into())?;
    assert_eq!(
        receiver.try_recv()?,
        perf::Command::CpuAcceleration(perf::CpuAcceleration::Sustained)
    );
    assert!(core.pages.permits[&shell].wire.field(key).unwrap().disabled);
    core.power(perf::Event::CpuAcceleration(Some(
        perf::CpuAcceleration::Sustained,
    )))?;
    let page = &core.pages.permits[&shell].wire;
    assert!(matches!(
        page.field(key).unwrap().control,
        Control::Choice { index: 2, .. }
    ));
    core.field(shell, page.revision, key, "0".into())?;
    assert_eq!(
        receiver.try_recv()?,
        perf::Command::CpuAcceleration(perf::CpuAcceleration::Off)
    );
    core.power(perf::Event::CpuAcceleration(None))?;
    assert!(core.pages.permits[&shell].wire.field(key).is_none());
    assert_eq!(core.control.profile_override, None);
    assert_eq!(core.games[index].options.performance, game_settings);
    core.services.power = power;
    core.managed = false;
    Ok(())
}
