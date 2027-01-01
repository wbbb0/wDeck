//! Exercise the sidebar against a disposable library, window and process identity.
use super::*;
use crate::focus::{Layer, Scene, Target};
use wdeck_launcher::ProcessIdentity;

fn profiles(generation: u64, profiles: Vec<perf::Profile>) -> perf::Event {
    perf::Event::Profiles {
        generation,
        status: perf::ProfileStatus::Ready {
            profiles,
            current: perf::Profile::Balanced,
        },
        reapply: true,
    }
}

fn unavailable(generation: u64) -> perf::Event {
    perf::Event::Profiles {
        generation,
        status: perf::ProfileStatus::Unavailable,
        reapply: false,
    }
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn sidebar_actor_rejects_a_profile_index_after_rediscovery() -> Result<()> {
    use perf::Profile::{Balanced, Eco, Performance};
    ensure!(enabled("WD_ISOLATED"), "isolated checks only");
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
    let game = super::disk_tests::publish(&mut core)?.id();
    present_actor(&mut core, Role::Home)?;
    core.game_action(&game, GameAction::Settings)?;
    present_actor(&mut core, GAME)?;
    let run = core.game_permit_for_test().clone();
    let mut java = core.game(&game)?;
    java.install.runner = Runner::Java;
    let java_run = core.game_page(&java, GameTab::Run);
    core.power(unavailable(1))?;
    let next = core.game_permit_for_test();
    for key in ["args", "cwd"] {
        assert!(run.preserves_edit(next, key));
        assert!(core.game_editor_allowed(next.revision, key));
        assert!(!core.game_editor_allowed(run.revision, key));
    }
    assert!(java_run.preserves_edit(&core.game_page(&java, GameTab::Run), "java"));
    let field = core.game_permit_for_test().field("profile").unwrap();
    assert!(field.disabled && field.value == "暂不可用");
    core.power(profiles(2, vec![Eco, Balanced]))?;
    let stale = core.game_permit_for_test().revision;
    assert!(core.game_permit_for_test().accepts(stale, "profile", "0"));
    core.power(profiles(3, vec![Performance, Balanced]))?;
    core.field(GAME, stale, "profile", "0".into())?;
    assert_eq!(core.game(&game)?.options.performance.profile, None);
    let stale = core.game_permit_for_test().revision;
    core.power(profiles(4, vec![Performance, Balanced]))?;
    core.field(GAME, stale, "profile", "0".into())?;
    assert_eq!(core.game(&game)?.options.performance.profile, None);
    // Confirm was already in flight when the owner changed. Text is
    // independent of the profile list, but a changed original revokes it.
    core.field(GAME, stale, "args", "--first".into())?;
    core.field(GAME, stale, "args", "--replay".into())?;
    assert_eq!(core.game(&game)?.options.args, "--first");
    let revision = core.game_permit_for_test().revision;
    core.field(GAME, revision, "profile", "0".into())?;
    assert_eq!(
        core.game(&game)?.options.performance.profile,
        Some(Performance)
    );

    core.open(Role::Home, Route::Updates)?;
    present_actor(&mut core, UPDATES)?;
    core.push(UPDATES, View::Diagnostics)?;
    let check = |core: &Core, expected: &str| {
        assert_eq!(
            core.pages.permits[&UPDATES]
                .wire
                .field("profiles")
                .unwrap()
                .value,
            expected
        );
    };
    check(&core, "可用");
    core.power(unavailable(5))?;
    check(&core, "暂不可用");
    core.power(profiles(4, vec![Eco, Balanced]))?;
    check(&core, "暂不可用");
    core.power(profiles(6, vec![Performance, Balanced]))?;
    check(&core, "可用");
    core.power(perf::Event::Profiles {
        generation: 7,
        status: perf::ProfileStatus::Unsupported,
        reapply: false,
    })?;
    check(&core, "不支持");
    core.reload()?;
    assert_eq!(
        core.game(&game)?.options.performance.profile,
        Some(Performance)
    );
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn sidebar_actor_distinguishes_a_suspended_xbox_layout_from_manual_recovery() -> Result<()> {
    use wdeck_layouts::{BuiltinLayout, LayoutError, LayoutSource, Layouts};
    ensure!(enabled("WD_ISOLATED"), "isolated checks only");
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
    let game = super::disk_tests::publish(&mut core)?.id();
    core.managed = true;
    core.layouts = Layouts::new(false).with_native(true);
    for node in ["inputplumber:keyboard", "inputplumber:xb360"] {
        core.monitor.controller_nodes.insert(node.into(), 1);
    }
    let window = crate::tasks::tests::window();
    core.tasks.groups.insert(
        game.clone(),
        vec![ProcessIdentity {
            pid: window.pid,
            start_ticks: window.start_time.unwrap(),
        }],
    );
    core.tasks.windows.push(window.clone());
    let scene = Scene {
        base: Target {
            task: game.clone(),
            role: None,
            window: window.window,
            app_id: window.app_id,
        },
        layer: None,
    };
    let focus = |core: &mut Core| -> Result<()> {
        let epoch = core.focus.request(scene.clone());
        core.focus.commands();
        let generation = core.focus.compositor;
        core.display(platform::Event::Focused {
            generation,
            window: window.window,
        })?;
        assert_eq!(core.focus.output_ready(epoch), Some(generation));
        let scene = core.focus.commit(generation).unwrap();
        core.activated(scene)?;
        core.remember_game_input();
        Ok(())
    };
    let field = |core: &mut Core| core.sidebar_system_page().fields.remove(0);
    let base = wdeck_layouts::copy(&core.db, "xbox", "Fixture", false)?;
    let edit = |core: &mut Core, mut page: Page, steps: &[(&str, &str)]| -> Result<()> {
        for &(key, value) in steps {
            page = core
                .layouts
                .edit(&core.db, page.revision, key, value)?
                .page
                .unwrap();
        }
        Ok(())
    };
    let page = core.layouts.open(&core.db, Some(&game))?.page.unwrap();
    let Control::Choice { items, .. } = &page.field("layout.assign").unwrap().control else {
        panic!("expected layout choices");
    };
    let index = items
        .iter()
        .position(|item| item == "Fixture")
        .unwrap()
        .to_string();
    edit(
        &mut core,
        page,
        &[
            ("layout.assign", &index),
            ("layout.owner_edit", ""),
            ("layout.stick.left", ""),
            ("layout.stick.xbox-adjusted", "true"),
            ("layout.back", ""),
            ("layout.save", ""),
        ],
    )?;
    let swap = |core: &mut Core, target: &str| -> Result<()> {
        let page = core.layouts.open(&core.db, None)?.page.unwrap();
        edit(
            core,
            page,
            &[
                ("layout.library", ""),
                (&format!("layout.preset.{base}"), ""),
                ("layout.edit", ""),
                ("layout.stick.left", ""),
                ("layout.stick.xbox-target", target),
                ("layout.back", ""),
                ("layout.save", ""),
            ],
        )
    };
    focus(&mut core)?;
    assert_eq!(
        core.monitor.route.source(core.focus.epoch),
        Some(LayoutSource::Installation)
    );
    // The game override fixed left -> left. The edited base now maps right -> left too.
    swap(&mut core, "1")?;
    assert!(matches!(
        core.layouts.summary(&core.db, Some(&game)),
        Err(LayoutError::InvalidBinding)
    ));
    assert!(!field(&mut core).detail.contains("输入已暂停"));
    focus(&mut core)?;
    assert_eq!(core.monitor.route.epoch(), None);
    let broken = field(&mut core);
    assert!(
        matches!(&broken.control, Control::Choice { items, index: 0 }
        if items == &["跟随应用设置（布局不可用）", "Xbox 手柄", "键鼠"])
    );
    assert_eq!(broken.detail, "Xbox 输入已暂停");
    core.tasks.windows[0].start_time = Some(49);
    assert!(!field(&mut core).detail.contains("输入已暂停"));
    core.tasks.windows[0].start_time = window.start_time;
    for builtin in [BuiltinLayout::Xbox, BuiltinLayout::Desktop] {
        core.control.layout_override = Some(builtin);
        assert!(!field(&mut core).detail.contains("输入已暂停"));
        focus(&mut core)?;
        assert_eq!(
            core.monitor.route.source(core.focus.epoch),
            (builtin == BuiltinLayout::Xbox).then_some(LayoutSource::Manual(builtin))
        );
    }
    core.control.layout_override = None;
    focus(&mut core)?;
    assert!(field(&mut core).detail.contains("输入已暂停"));
    swap(&mut core, "0")?;
    focus(&mut core)?;
    assert_eq!(
        core.monitor.route.source(core.focus.epoch),
        Some(LayoutSource::Installation)
    );
    let restored = field(&mut core);
    assert!(!restored.detail.contains("输入已暂停"));
    assert!(
        matches!(&restored.control, Control::Choice { items, index: 0 }
        if items[0] == "跟随应用设置（Fixture）")
    );
    core.db.execute(
        "ALTER TABLE wdeck_layout_choices RENAME TO missing_choices",
        [],
    )?;
    focus(&mut core)?;
    assert_eq!(core.monitor.route.epoch(), None);
    assert!(!field(&mut core).detail.contains("输入已暂停"));
    Ok(())
}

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
    core.power(profiles(1, vec![Eco, Balanced, Performance]))?;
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
    // A sentinel change to the layout is only picked up on the next system
    // refresh. Hardware observations must not resolve input layouts.
    core.control.layout_override = Some(Desktop);
    for event in [
        crate::workers::Update::Local(Instant::now(), Default::default()),
        crate::workers::Update::Radio(Default::default()),
        crate::workers::Update::Main(None),
        crate::workers::Update::Audio(Default::default()),
    ] {
        core.work(event)?;
        assert_eq!(core.pages.permits[&shell].wire.revision, first);
    }
    core.update_quick()?;
    assert_ne!(core.pages.permits[&shell].wire.revision, first);
    core.control.layout_override = None;
    core.update_quick()?;
    let first = core.pages.permits[&shell].wire.revision;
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
        lifetime: 0,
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

    verify_profile_recovery(&mut core, &receiver)?;
    assert_eq!(core.games[index].options.performance, game_settings);
    core.services.power = power;
    core.managed = false;
    Ok(())
}

fn verify_profile_recovery(
    core: &mut Core,
    receiver: &std::sync::mpsc::Receiver<perf::Command>,
) -> Result<()> {
    use perf::Profile::{Balanced, Eco, Performance};
    let shell = Role::Shell;
    // Reprobe must resolve the *current* game, while an explicit sidebar
    // choice takes precedence and survives disconnection. Neither path
    // should clear a confirmed limiter or replay a stale policy.
    let command = |profile, profile_generation| -> Result<u64> {
        let perf::Command::Apply {
            generation,
            profile_generation: authority,
            target,
            settings,
        } = receiver.try_recv()?
        else {
            anyhow::bail!("missing performance command")
        };
        assert_eq!(authority, profile_generation);
        assert_eq!(settings.profile, profile);
        assert_eq!(settings.frame_limit, Some(40));
        assert_eq!(target, Some(perf::GameTarget { app_id: 100 }));
        Ok(generation)
    };
    let applied = |generation, profile| perf::Event::Applied {
        generation,
        state: perf::State {
            profile,
            requested_fps: Some(40),
            limiter_active: Some(true),
        },
    };
    core.power(perf::Event::Capabilities(perf::Capabilities {
        frame_limits: vec![40],
        ..Default::default()
    }))?;
    let pending = command(Some(Eco), Some(1))?;
    let stale = core.pages.permits[&shell].wire.revision;
    core.power(profiles(2, vec![Eco, Balanced, Performance]))?;
    let fresh = command(Some(Eco), Some(2))?;
    core.power(applied(pending, Some(Eco)))?;
    assert_eq!(core.control.applying.as_ref().unwrap().0, fresh);
    core.power(applied(fresh, Some(Eco)))?;
    core.field(shell, stale, "profile", "3".into())?;
    assert_eq!(core.control.profile_override, None);
    core.power(profiles(3, vec![Eco, Balanced, Performance]))?;
    let fresh = command(Some(Eco), Some(3))?;
    core.power(applied(fresh, Some(Eco)))?;
    let revision = core.pages.permits[&shell].wire.revision;
    core.field(shell, revision, "profile", "3".into())?;
    let superseded = command(Some(Performance), Some(3))?;
    core.power(unavailable(4))?;
    let frames = command(None, None)?;
    core.power(perf::Event::Error {
        generation: Some(superseded),
        message: "late".into(),
    })?;
    assert!(!core.monitor.errors.contains("perf"));
    assert_eq!(core.control.applying.as_ref().unwrap().0, frames);
    core.power(applied(frames, None))?;
    core.power(profiles(3, vec![Balanced]))?;
    assert_eq!(core.control.profile_override, Some(Performance));
    assert!(receiver.try_recv().is_err());
    core.focus.confirmed = false;
    core.power(profiles(5, vec![Eco, Balanced, Performance]))?;
    assert!(receiver.try_recv().is_err());
    core.focus.confirmed = true;
    core.update_performance()?;
    let restored = command(Some(Performance), Some(5))?;
    core.power(applied(restored, Some(Performance)))?;
    // Re-selecting the already displayed override or Follow is sufficient
    // to resume after an external change, with a fresh grant each time.
    for (generation, index, expected) in [(6, 3, Performance), (7, 0, Eco), (8, 0, Eco)] {
        let stale = core.pages.permits[&shell].wire.revision;
        core.power(perf::Event::Profiles {
            generation,
            status: perf::ProfileStatus::Ready {
                profiles: vec![Eco, Balanced, Performance],
                current: Balanced,
            },
            reapply: false,
        })?;
        core.update_performance()?;
        core.field(shell, stale, "profile", index.to_string())?;
        assert!(receiver.try_recv().is_err());
        let page = &core.pages.permits[&shell].wire;
        let field = page.field("profile").unwrap();
        if generation != 7 {
            assert!(matches!(field.control, Control::Choice { index: i, .. } if i == index));
        }
        core.field(shell, page.revision, "profile", index.to_string())?;
        let request = command(Some(expected), Some(generation))?;
        core.power(applied(request, Some(expected)))?;
    }
    let revision = core.pages.permits[&shell].wire.revision;
    core.field(shell, revision, "profile", "3".into())?;
    let request = command(Some(Performance), Some(8))?;
    core.power(applied(request, Some(Balanced)))?;
    assert!(core.control.applied.is_none());
    // A failure for the active command is reported before its discovery
    // update retires the old owner. Only that command may notify the game.
    core.update_performance()?;
    let failed = command(Some(Performance), Some(8))?;
    core.focus.current.as_mut().unwrap().layer = None;
    let error = || perf::Event::Error {
        generation: Some(failed),
        message: "readback failed".into(),
    };
    core.power(error())?;
    assert!(core.control.applying.is_none() && core.control.applied.is_none());
    assert!(core.monitor.errors.contains("perf"));
    let notice = core.notices.page(false);
    assert!(notice
        .fields
        .iter()
        .any(|f| f.detail.contains("性能设置未完全生效")));
    core.power(unavailable(9))?;
    let frames = command(None, None)?;
    core.power(error())?;
    assert_eq!(core.notices.page(false), notice);
    assert_eq!(core.control.applying.as_ref().unwrap().0, frames);
    core.power(applied(frames, None))?;
    Ok(())
}

// The isolated preview cannot provide a real access point or writable audio
// endpoint. Supply only device replies here. All page grants, commands,
// target matching and invalidation still go through the Session actor.
#[test]
#[ignore = "requires isolated X11 and built Home and Files"]
fn sidebar_actor_settings_deep_link_is_one_shot_and_never_selects_a_replacement() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"), "isolated checks only");
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
    // Simulate a committed Files scene in place of the initial Home handoff.
    core.waiting = None;
    core.ui
        .start(&core.paths.bin, Role::Files, &core.theme, &core.status)?;
    let selected = "device.wifi.network.wlan0:74657374:2:1:1:1";
    let other = "device.wifi.network.wlan1:74657374:2:1:1:1";
    let list = |target: &str| {
        Page::new("device.network", "Wi-Fi").fields([
            Field::new("device.wifi.scan", "刷新").action(),
            Field::new(target, "Test network").action(),
        ])
    };
    let mut instance = None;
    for nested in [false, true] {
        let host = if nested { Role::Switcher } else { Role::Shell };
        let scene = Scene {
            base: Target::ui(Role::Files, 1, "files".into()),
            layer: Some(Layer::new(host, 2, false)),
        };
        core.focus.current = Some(if nested {
            scene.with_sidebar(true).unwrap()
        } else {
            scene
        });
        core.focus.confirmed = true;
        core.focus.phase = crate::focus::Phase::Idle;
        let role = core.focus.page_receiver(core.focus.epoch, host).unwrap();
        assert_eq!(role, Role::Shell);
        let origin = View::Device("display".into());
        let read_display = |core: &mut Core| {
            let ticket = core.pages.device[&SETTINGS];
            core.device_page(
                SETTINGS,
                ticket,
                Ok(Page::new("device.display", "显示")),
                None,
                false,
            )
        };
        core.navigate_settings(origin.clone(), SettingsMove::Open)?;
        if core.pages.device.contains_key(&SETTINGS) {
            read_display(&mut core)?;
        }
        let wifi = View::Device("wifi".into());
        core.pages.stacks.insert(role, vec![wifi.clone()]);
        core.pages.scopes.entry(role).or_default();
        let menu = Page::new(format!("{selected}.actions"), "Test network")
            .style(Style::Menu)
            .fields([Field::new("device.wifi.password", "密码")
                .password()
                .value("fixture-only")]);
        core.present(role, wifi.clone(), menu);
        let page = &core.pages.permits[&role].wire;
        let key = "sidebar.settings.open.0";
        assert!(page.field("device.wifi.password").is_none());
        assert!(page.field(key).unwrap().value.is_empty());
        let revision = page.revision;
        core.field(role, revision, key, "fixture-only".into())?;
        assert!(core.waiting.is_none());
        core.field(role, revision, key, String::new())?;
        let (destination, task, _, _) = core.waiting.take().unwrap();
        assert_eq!(destination, SETTINGS);
        assert!(core.pages.authorize(role, revision, key, "").is_none());
        let original = instance.get_or_insert_with(|| task.clone());
        assert_eq!(original.as_str(), task.as_str());
        assert_eq!(core.management_cards().count(), 1);
        assert!(core.management_cards().all(|card| card.preview.is_none()));
        core.focus.current = Some(Scene {
            base: Target::ui(SETTINGS, 3, task.clone()),
            layer: None,
        });
        core.focus.phase = crate::focus::Phase::Idle;
        core.focus.confirmed = true;
        core.present_management(SETTINGS, &task)?;
        assert_eq!(core.pages.view(SETTINGS), Some(wifi));
        let ticket = core.pages.device[&SETTINGS];
        core.settings_category(SETTINGS, SettingsCategory::Audio)?;
        assert_eq!(core.pages.device[&SETTINGS], ticket);
        core.device_page(SETTINGS, ticket, Ok(list(selected)), None, false)?;
        // This fixture supplies its own window. Mirror the successful frame
        // commit which makes Files the return target in the real session.
        core.management.commit(&task, Some("files"));
        let first = &core.pages.permits[&SETTINGS].wire;
        assert_eq!(first.cursor, selected);
        assert_eq!(first.cursor_request, ticket);
        assert!(first.field("device.wifi.password").is_none());
        let old = first.revision;

        // Refresh after the jump. A later list never repeats that cursor
        // request, even when the same row is still present.
        let refresh = core.pages.next();
        core.pages.device.insert(SETTINGS, refresh);
        core.device_page(SETTINGS, refresh, Ok(list(selected)), None, false)?;
        let refreshed = &core.pages.permits[&SETTINGS].wire;
        assert!(refreshed.cursor.is_empty());
        assert_eq!(refreshed.cursor_request, 0);
        assert!(core.pages.authorize(SETTINGS, old, selected, "").is_none());

        // Settings owns history. Exercise the exact parent / retained route
        // replies before asking Session to return to the original Files task.
        for category in [SettingsCategory::Network, SettingsCategory::Display] {
            let revision = core.pages.permits[&SETTINGS].wire.revision;
            core.request_settings_back()?;
            core.settings_return(revision, Some(SettingsRoute::Category(category)))?;
            if category == SettingsCategory::Display {
                assert_eq!(core.pages.view(SETTINGS), Some(origin.clone()));
                read_display(&mut core)?;
            } else {
                assert_eq!(core.pages.view(SETTINGS), Some(View::System(category)));
            }
        }

        // Replace the adapter at the same index with the same display name.
        // Its new identity cannot inherit a cursor, a permit or a password.
        core.navigate_settings(
            View::SettingsTarget {
                device: SettingsDevice::Wifi,
                cursor: Some(selected.into()),
                menu_cursor: None,
            },
            SettingsMove::Open,
        )?;
        let next = core.pages.device[&SETTINGS];
        core.device_page(SETTINGS, ticket, Ok(list(selected)), None, false)?;
        assert_eq!(core.pages.device.get(&SETTINGS), Some(&next));
        core.device_page(SETTINGS, next, Ok(list(other)), None, false)?;
        assert_eq!(core.pages.view(SETTINGS), Some(View::Device("wifi".into())));
        let restored = &core.pages.permits[&SETTINGS].wire;
        assert!(restored.cursor.is_empty() && restored.field(selected).is_none());
        assert!(restored.error.contains("网络已变化"));
        assert!(core.pages.authorize(SETTINGS, old, selected, "").is_none());
        assert!(core.pages.pending_settings.is_none());
        let revision = restored.revision;
        core.request_settings_back()?;
        core.settings_return(
            revision,
            Some(SettingsRoute::Category(SettingsCategory::Display)),
        )?;
        assert_eq!(core.pages.view(SETTINGS), Some(origin));
        read_display(&mut core)?;
        let restored = &core.pages.permits[&SETTINGS].wire;
        assert!(restored.field(other).is_none());
        let revision = restored.revision;
        core.request_settings_back()?;
        core.settings_return(revision, None)?;
        let (destination, task, _, _) = core.waiting.take().unwrap();
        assert_eq!((destination, task.as_str()), (Role::Files, "files"));
    }
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn sidebar_actor_settings_and_sidebar_ignore_an_older_volume_reply() -> Result<()> {
    use wdeck_device::{AudioLevel, AudioReading};
    ensure!(enabled("WD_ISOLATED"), "isolated checks only");
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
    let output = "device.audio.output.volume";
    let reading = |percent| AudioReading {
        target: audio::tests::target(47),
        level: AudioLevel {
            percent,
            muted: false,
        },
    };
    core.control.snapshot.output_volume = Some(reading(40));
    let grant = |core: &mut Core, role| {
        let view = View::Device("audio".into());
        core.pages.stacks.insert(role, vec![view.clone()]);
        core.pages.scopes.entry(role).or_default();
        let audio = core.audio_snapshot();
        core.pages.audio.insert(role, audio);
        core.present(
            role,
            view,
            Page::new("device.audio", "声音")
                .fields([Field::new(output, "音量").range(0, 100, 1, 40)]),
        );
        core.pages.permits[&role].wire.revision
    };
    let old = grant(&mut core, SETTINGS);
    let settings = core.pages.scope(SETTINGS).unwrap().clone();
    let issue = |core: &mut Core, ticket, scope, level| {
        let target = audio::Target {
            device: audio::tests::target(47),
            scope,
        };
        core.control.audio.request(ticket, target, level, |write| {
            assert_eq!(write.take().2, level);
            true
        })
    };
    assert!(issue(&mut core, 101, settings.clone(), 45));
    core.pages.suspend_device(SETTINGS);
    assert!(!settings.live());
    let shell_revision = grant(&mut core, Role::Shell);
    let shell = core.pages.scope(Role::Shell).unwrap().clone();
    assert!(issue(&mut core, 102, shell.clone(), 65));
    core.update_audio_views()?;
    // A continuous gesture retains its own old revision, never that of a
    // covered Settings page. No physical volume command leaves this fixture.
    assert!(core
        .pages
        .authorize(Role::Shell, shell_revision, output, "70")
        .is_some());
    assert!(core.pages.authorize(SETTINGS, old, output, "70").is_none());
    assert!(issue(&mut core, 103, shell.clone(), 70));
    let reply = |ticket, scope, percent| {
        workers::Update::Volume(audio::Readback {
            input: false,
            ticket: Some(ticket),
            scope: Some(scope),
            reading: Some(reading(percent)),
            error: None,
            output_stepped: false,
        })
    };
    core.work(reply(102, shell.clone(), 65))?;
    assert_eq!(core.control.audio.displayed(&reading(65), &shell), 70);
    core.work(reply(103, shell, 70))?;
    grant(&mut core, SETTINGS);
    core.update_audio_views()?;
    core.work(reply(101, settings, 45))?;
    assert_eq!(
        core.control
            .snapshot
            .output_volume
            .as_ref()
            .unwrap()
            .level
            .percent,
        70
    );
    for role in [SETTINGS, Role::Shell] {
        let field = core.pages.permits[&role].wire.field(output).unwrap();
        assert!(matches!(field.control, Control::Range { value: 70, .. }));
    }
    Ok(())
}
