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
    Ok(())
}
