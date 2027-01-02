use super::*;
use crate::steam_list::changes::Changes;

fn receive(state: &mut State) {
    let report = state.reports.recv_timeout(Duration::from_secs(8)).unwrap();
    state.report(report, true, true);
}

#[test]
fn creating_after_cancelled_deletion_never_replaces_unreadable_profile() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::new(temp.path());
    let original = store
        .create("Original", &Content::empty(), &Permit::default())
        .unwrap();
    let original_head = temp
        .path()
        .join("steam-lists")
        .join(original.id.to_string())
        .join("head.json");
    let before = std::fs::read(&original_head).unwrap();
    let mut state = State::new(temp.path(), temp.path().to_owned());
    state.selected = Some(original.clone());
    state.screen = Screen::RemoveList;
    state.show_contents();
    assert!(matches!(state.screen, Screen::Games));
    state.open();
    receive(&mut state);
    // Even a stale in-memory handle cannot authorize an operation with a new target.
    state.selected = Some(original.clone());
    state.act("list-new", "").unwrap();
    state.act("list-text", "New list").unwrap();
    state.act("list-draft-review", "").unwrap();
    state.act("list-draft-save", "").unwrap();
    assert!(state.blocks_power());
    receive(&mut state);
    assert!(!state.blocks_power());
    assert_ne!(state.selected.as_ref().unwrap().id, original.id);
    assert_eq!(std::fs::read(&original_head).unwrap(), before);

    state.selected = Some(original.clone());
    let data = input::parse(b"42", std::ffi::OsStr::new("txt")).unwrap();
    state.screen = Screen::Review(
        Arc::new(ImportReview::new(data, None)),
        Some("Imported".into()),
        0,
        false,
    );
    state.act("list-merge", "").unwrap();
    receive(&mut state);
    assert_ne!(state.selected.as_ref().unwrap().id, original.id);
    assert_eq!(std::fs::read(&original_head).unwrap(), before);
}

fn fixture_content() -> Content {
    let mut content = Content::empty();
    content.games.insert(
        77,
        Game {
            appid: 77,
            title: None,
            source: Source::Unknown,
            origin: Origin::Manual,
        },
    );
    content
}

#[test]
fn late_ack_cannot_reopen_steam_and_client_changes_do_not_cancel_local_writes() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::new(temp.path());
    let content = fixture_content();
    let handle = store
        .create("Fixture", &content, &Permit::default())
        .unwrap();
    let mut state = State::new(temp.path(), temp.path().to_owned());
    let client = ProcessIdentity {
        pid: 42,
        start_ticks: 1,
    };
    state.client(Some(client));
    state.content = Some(Arc::new(content));
    state.selected = Some(handle.clone());
    let receipt = Receipt {
        list: (handle.id, handle.revision),
        serial: Uuid::new_v4(),
        app: 77,
        client,
    };
    state.screen = Screen::Install(receipt);
    assert!(state.install_source(receipt).is_some());
    let authorization = Permit::default();
    state.pending = Some(PendingInstall {
        receipt,
        permit: authorization.clone(),
        viewer: Some(7),
    });
    assert!(authorization.claim());
    state.stop(); // B or focus loss after the worker already claimed the permit.
    state.screen = Screen::Install(receipt);
    assert!(state.install_pending());
    assert!(state.blocks_power());
    assert_eq!(state.finish_install(receipt, 7), Some(false));
    assert!(!state.install_pending());
    assert!(!state.blocks_power());

    let write = Permit::default();
    state.write_permit = Some(write.clone());
    let new_client = ProcessIdentity {
        pid: 42,
        start_ticks: 2,
    };
    assert!(state.client(Some(new_client)));
    assert!(write.live());
    assert!(matches!(state.screen, Screen::Detail(77)));
}

#[test]
#[ignore = "requires isolated Xvfb and disposable session storage"]
fn steam_list_actor_cover_revokes_dispatch_but_still_settles_the_right_task() -> Result<()> {
    install_dispatch(false)
}

#[test]
#[ignore = "requires isolated Xvfb and disposable session storage"]
fn steam_list_actor_retiring_the_client_revokes_unclaimed_install() -> Result<()> {
    install_dispatch(true)
}

fn install_dispatch(retire: bool) -> Result<()> {
    ensure!(crate::enabled("WD_ISOLATED"));
    let temp = tempfile::tempdir()?;
    let (signals, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(
        crate::pages::fixture_paths(temp.path())?,
        false,
        signals,
        updates,
    )?;
    let (send, requests) = crossbeam_channel::unbounded();
    core.run.requests = send;
    let root = temp.path().join("steam");
    std::fs::create_dir_all(root.join("steamapps"))?;
    std::fs::write(
        root.join("steamapps/libraryfolders.vdf"),
        format!(
            r#""libraryfolders" {{ "0" {{ "path" "{}" "apps" {{ }} }} }}"#,
            root.display()
        ),
    )?;
    let store = Store::new(&core.paths.data);
    let content = fixture_content();
    let handle = store.create("Games", &content, &Permit::default())?;
    let proof = presence::check(
        &root,
        &std::collections::BTreeSet::from([77]),
        &store.root()?,
        false,
        None,
    )?;
    let owner = ProcessIdentity {
        pid: 42,
        start_ticks: 1,
    };
    core.tasks.steam_ready = true;
    core.tasks.steam_census_current = true;
    core.open(Role::Home, wdeck_protocol::Route::SteamList)?;
    crate::pages::present_actor(&mut core, ROLE)?;
    let report = core
        .steam_list
        .reports
        .recv_timeout(Duration::from_secs(8))?;
    core.steam_list_report(report)?;
    core.steam_list.client(Some(owner));
    core.steam_list.selected = Some(handle.clone());
    core.steam_list.content = Some(Arc::new(content));
    core.steam_list.presence = Some(proof);
    core.steam_list.needs_scan = false;
    core.steam_list.screen = Screen::Detail(77);
    core.render_page(ROLE)?;
    core.tasks.groups.insert("steam".into(), vec![owner]);
    assert!(core.background_exit("steam").is_some());
    core.steam_list_field("list-install", "")?;
    core.steam_list_field("list-install-yes", "")?;
    let run::Start::SteamListInstall(request) = requests.try_recv()? else {
        anyhow::bail!("expected install request");
    };
    assert!(request.live());
    if retire {
        core.forget_page_client(Role::Home)?;
        assert!(
            request.live(),
            "Home retirement affected an independent list"
        );
        core.forget_page_client(ROLE)?;
        assert!(core.steam_list.content.is_none());
        assert!(core.steam_list.selected.is_none());
        core.exchange_focus_to(None)?;
        assert!(!request.live(), "retired client still authorizes dispatch");
        assert!(core.steam_list.blocks_power());
        core.steam_list_submitted(request.receipt, Some("cancelled"))?;
        assert!(!core.steam_list.blocks_power());
        return Ok(());
    }
    core.exchange_focus_to(Some(Role::Shell))?;
    assert!(
        !request.live(),
        "covered confirmation still authorizes dispatch"
    );
    assert!(core.steam_list.blocks_power());
    assert!(core.background_exit("steam").is_none());
    core.exchange_focus_to(Some(ROLE))?;
    let receipt = request.receipt;
    core.steam_list_submitted(
        Receipt {
            serial: Uuid::new_v4(),
            ..receipt
        },
        None,
    )?;
    assert!(core.steam_list.blocks_power());
    core.steam_list_submitted(receipt, Some("cancelled"))?;
    assert!(!core.steam_list.blocks_power());
    assert!(core.background_exit("steam").is_some());
    assert_eq!(core.pages.view(ROLE), Some(View::SteamList));
    assert_eq!(core.pages.view(Role::Home), None);
    assert!(core.focus.confirmed);

    core.steam_list.screen = Screen::Detail(77);
    core.steam_list_field("list-install", "")?;
    assert!(matches!(core.steam_list.screen, Screen::Install(_)));
    core.steam_list.selected.as_mut().unwrap().revision = Uuid::new_v4();
    core.steam_list_field("list-install-yes", "")?;
    assert!(requests.is_empty(), "confirmation crossed list revisions");

    core.tasks.windows.push(client_window(owner));
    let can_exit = |core: &Core| {
        core.card_list()
            .iter()
            .any(|card| card.close == Some(wdeck_protocol::TaskClose::Steam))
    };
    assert!(can_exit(&core));
    // A changed file on disk must also stop the launch worker, even before
    // the actor observes a new list. Keep the old handle deliberately.
    core.steam_list.selected = Some(handle.clone());
    core.steam_list.screen = Screen::Detail(77);
    core.steam_list_field("list-install", "")?;
    core.steam_list_field("list-install-yes", "")?;
    let run::Start::SteamListInstall(current) = requests.try_recv()? else {
        anyhow::bail!("expected a second request");
    };
    assert!(current.live() && current.listed());
    assert!(!can_exit(&core));
    store.update(
        &handle,
        "Games",
        &Content::empty(),
        Update::Edit,
        &Permit::default(),
    )?;
    assert!(!current.listed());
    assert!(current.claim().is_err());
    assert!(core.steam_list.blocks_power());
    let replacement = ProcessIdentity {
        start_ticks: 2,
        ..owner
    };
    core.steam_list_client(Some(replacement))?;
    core.tasks.windows[0].start_time = Some(replacement.start_ticks);
    core.tasks.groups.insert("steam".into(), vec![replacement]);
    assert_eq!(core.tasks.owned_window("steam").unwrap().window, 501);
    assert!(!current.live());
    core.steam_list_submitted(current.receipt, None)?;
    assert!(!core.steam_list.blocks_power() && core.focus.confirmed);
    assert!(can_exit(&core));
    Ok(())
}

#[test]
fn builds_large_change_index_with_a_bounded_page() {
    let content = Content {
        games: (1..=20_000)
            .map(|id| {
                (
                    id,
                    Game {
                        appid: id,
                        title: Some(format!("合成游戏 {id:05}")),
                        source: Source::Family,
                        origin: Origin::Manual,
                    },
                )
            })
            .collect(),
        last_import: None,
    };
    let start = Instant::now();
    let index = Index::new(&content, None);
    let changes = Changes::new(None, &content.games);
    let elapsed = start.elapsed();
    assert_eq!(index.0.len(), 20_000);
    assert_eq!(changes.len(), 20_000);
    assert_eq!(
        changes.rows().skip(19_960).take(PAGE_SIZE).count(),
        PAGE_SIZE
    );
    eprintln!("20,000 synthetic entries, stable search and change indexes in {elapsed:?}");
}

#[test]
fn catalogue_change_discards_inflight_absence_and_rescans_only_when_focused() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("steam");
    std::fs::create_dir_all(root.join("steamapps")).unwrap();
    std::fs::write(
        root.join("steamapps/libraryfolders.vdf"),
        format!(
            "\"libraryfolders\" {{ \"0\" {{ \"path\" \"{}\" \"apps\" {{ }} }} }}",
            root.display(),
        ),
    )
    .unwrap();
    let store = Store::new(temp.path());
    let content = fixture_content();
    let ids = std::collections::BTreeSet::from([77]);
    let stale = presence::check(&root, &ids, &store.root().unwrap(), false, None).unwrap();
    assert_eq!(stale.state(77), SteamPresenceKind::Absent);
    std::fs::create_dir_all(root.join("steamapps/downloading/77")).unwrap();

    for focused in [false, true] {
        let mut state = State::new(temp.path(), temp.path().to_owned());
        let (send, receive) = crossbeam_channel::bounded(1);
        state.send = send;
        state.serial = 7;
        state.busy = Some((7, BusyKind::Scan));
        state.content = Some(Arc::new(content.clone()));
        state.screen = Screen::Games;
        state.catalogue_changed();
        state.report(
            Report {
                serial: 7,
                kind: BusyKind::Scan,
                result: Ok(Output::Scan(stale.clone(), Index::default())),
            },
            true,
            focused,
        );
        assert_eq!(state.status(77), SteamPresenceKind::Unknown);
        if focused {
            assert!(matches!(receive.try_recv(), Ok((8, Job::Scan { .. }))));
        } else {
            assert!(receive.try_recv().is_err());
            assert!(state.needs_scan);
        }
    }
}

#[test]
fn closing_during_a_read_discards_the_reply_and_reopens_from_disk() {
    let temp = tempfile::tempdir().unwrap();
    let mut state = State::new(temp.path(), temp.path().to_owned());
    let (send, jobs) = crossbeam_channel::bounded(1);
    state.send = send;
    let cancel = Cancellation::default();
    state.reading = Some(cancel.clone());
    state.screen = Screen::PendingImport(Some("old".into()));
    state.busy = Some((7, BusyKind::Import));
    state.serial = 7;
    state.browse.insert(Uuid::new_v4(), Browse::default());
    state.close();
    assert!(cancel.is_cancelled());
    assert!(state.browse.is_empty());
    state.open();
    let preview = input::parse(b"42", std::ffi::OsStr::new("txt")).unwrap();
    assert!(state.report(
        Report {
            serial: 7,
            kind: BusyKind::Import,
            result: Ok(Output::Imported(Arc::new(ImportReview::new(preview, None)))),
        },
        true,
        true,
    ));
    assert!(matches!(state.screen, Screen::Lists));
    assert!(matches!(jobs.try_recv(), Ok((8, Job::List))));
}

fn client_window(owner: ProcessIdentity) -> wdeck_platform::WindowInfo {
    wdeck_platform::WindowInfo {
        window: 501,
        pid: owner.pid,
        lifetime: 0,
        pid_verified: true,
        start_time: Some(owner.start_ticks),
        transient_for: None,
        kind: wdeck_platform::WindowKind::Normal,
        override_redirect: false,
        modal: false,
        app_id: 769,
        class: "fixture".into(),
        title: "fixture".into(),
        mapped: true,
        overlay: false,
        supports_delete: true,
    }
}

#[test]
#[ignore = "requires isolated Xvfb and disposable session storage"]
fn steam_list_actor_resolves_the_current_entry_and_keeps_the_source() -> Result<()> {
    use wdeck_launcher::{SteamCatalog, SteamGame, SteamInstallState, SteamInstallation};
    ensure!(crate::enabled("WD_ISOLATED"));
    let temp = tempfile::tempdir()?;
    let (signals, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(
        crate::pages::fixture_paths(temp.path())?,
        false,
        signals,
        updates,
    )?;
    let (send, requests) = crossbeam_channel::unbounded();
    core.run.requests = send;
    let root = temp.path().join("steam");
    let installed = root.join("steamapps/common/Fixture");
    std::fs::create_dir_all(&installed)?;
    std::fs::write(
        root.join("steamapps/libraryfolders.vdf"),
        format!(
            r#""libraryfolders" {{ "0" {{ "path" "{}" "apps" {{ "77" "1" }} }} }}"#,
            root.display()
        ),
    )?;
    std::fs::write(
        root.join("steamapps/appmanifest_77.acf"),
        r#""AppState" { "appid" "77" "installdir" "Fixture" "StateFlags" "4" }"#,
    )?;
    let catalog = SteamCatalog {
        games: vec![SteamGame {
            app_id: "77".into(),
            title: "Fixture".into(),
            demo: false,
            artwork: Default::default(),
            installations: vec![SteamInstallation {
                library: root.clone(),
                path: installed,
                state: SteamInstallState::Ready,
                build_id: None,
            }],
        }],
        libraries: vec![],
        complete: true,
        unclassified: 0,
    };
    db::reconcile_roots(&core.db, &catalog, None, &core.games)?;
    core.games = db::list(&core.db)?;
    let store = Store::new(&core.paths.data);
    let content = fixture_content();
    let handle = store.create("Games", &content, &Permit::default())?;
    core.open(wdeck_protocol::Role::Home, wdeck_protocol::Route::SteamList)?;
    let task = core.management_cards().next().context("list instance")?.id;
    assert_eq!(crate::pages::present_actor(&mut core, ROLE)?, task);
    let report = core
        .steam_list
        .reports
        .recv_timeout(Duration::from_secs(8))?;
    core.steam_list_report(report)?;
    core.steam_list.selected = Some(handle);
    core.steam_list.content = Some(Arc::new(content));
    core.steam_list.presence = Some(presence::check(
        &root,
        &std::collections::BTreeSet::from([77]),
        &store.root()?,
        false,
        None,
    )?);
    core.steam_list.screen = Screen::Detail(77);
    core.render_page(ROLE)?;
    let detail = core.steam_list_page();
    for key in ["list-game-details", "list-client"] {
        assert_eq!(
            detail.field(key).unwrap().control,
            wdeck_protocol::Control::Jump
        );
    }
    assert_eq!(
        detail.field("list-edit").unwrap().control,
        wdeck_protocol::Control::Link
    );
    assert_eq!(
        detail.field("list-scan").unwrap().control,
        wdeck_protocol::Control::Action
    );

    core.steam_list_field("list-client", "")?;
    assert!(matches!(requests.try_recv()?, run::Start::SteamLibrary(_)));
    assert!(matches!(core.steam_list.screen, Screen::Detail(77)));
    let owner = ProcessIdentity {
        pid: 42,
        start_ticks: 1,
    };
    core.tasks.steam_ready = true;
    core.tasks.steam_census_current = true;
    core.steam_list.client = Some(owner);
    core.tasks.groups.insert("steam".into(), vec![owner]);
    assert!(!core.waiting_steam_library(), "no window");
    core.tasks.windows.push(client_window(owner));
    assert!(core.waiting_steam_library());
    core.tasks.windows[0].start_time = Some(2);
    assert!(!core.waiting_steam_library(), "reused XID");
    core.tasks.windows[0].start_time = Some(1);
    core.exchange_focus_to(Some(Role::Shell))?;
    core.exchange_focus_to(Some(ROLE))?;
    assert!(!core.waiting_steam_library(), "lost foreground intent");
    core.launch_focused("steam");

    // A stale installed row must not turn a known non-game into a Game entry.
    let proof = Arc::get_mut(core.steam_list.presence.as_mut().unwrap()).unwrap();
    proof.scan.products.insert(
        77,
        wdeck_launcher::SteamProduct {
            name: None,
            game: false,
        },
    );
    let non_game = core.steam_list_page();
    assert!(non_game.field("list-client").is_some());
    assert!(non_game.field("list-game-details").is_none());
    assert!(non_game.field("list-install").is_none());
    core.steam_list_field("list-game-details", "")?;
    assert_eq!(core.management_cards().count(), 1);
    let proof = Arc::get_mut(core.steam_list.presence.as_mut().unwrap()).unwrap();
    proof.scan.products.remove(&77);

    // The record may change after the page was granted.
    let id = db::steam_id("77").unwrap();
    let record = core.games.iter_mut().find(|r| r.install.id == id).unwrap();
    record.steam = None;
    core.steam_list_field("list-game-details", "")?;
    assert_eq!(core.management_cards().count(), 1);
    let record = core.games.iter_mut().find(|r| r.install.id == id).unwrap();
    record.steam = Some("77".into());
    record.hidden = true;
    core.render_page(ROLE)?;
    core.steam_list_field("list-game-details", "")?;
    assert_eq!(crate::pages::present_actor(&mut core, Role::Home)?, "home");
    assert_eq!(core.pages.view(Role::Home), Some(View::Hidden));
    assert_eq!(core.management_cards().count(), 1);
    assert!(matches!(core.steam_list.screen, Screen::Detail(77)));
    core.back(Role::Home)?;
    assert_eq!(crate::pages::present_actor(&mut core, ROLE)?, task);
    assert!(core.pages.view(Role::Home).is_none());
    assert!(matches!(core.steam_list.screen, Screen::Detail(77)));
    core.games
        .iter_mut()
        .find(|r| r.install.id == id)
        .unwrap()
        .hidden = false;
    core.steam_list_field("list-game-details", "")?;
    let role = Role::App(ManagementKind::Game);
    let game = core
        .management_cards()
        .find(|c| core.management.role(&c.id) == Some(role))
        .context("game instance")?
        .id;
    assert_eq!(crate::pages::present_actor(&mut core, role)?, game);
    assert_eq!(
        core.pages.view(role),
        Some(View::Game(id.to_string(), crate::pages::GameTab::Install))
    );
    assert!(core.pages.view(Role::Home).is_none());
    assert!(matches!(core.steam_list.screen, Screen::Detail(77)));
    assert_eq!(core.management.role(&task), Some(ROLE));
    core.return_from_management(role)?;
    assert!(matches!(&core.waiting, Some((ROLE, destination, ..)) if destination == &task));
    assert_eq!(crate::pages::present_actor(&mut core, ROLE)?, task);
    assert!(matches!(core.steam_list.screen, Screen::Detail(77)));
    Ok(())
}

#[test]
fn a_claimed_write_outlives_its_host_without_restoring_the_old_selection() {
    let temp = tempfile::tempdir().unwrap();
    let mut state = State::new(temp.path(), temp.path().to_owned());
    let (send, jobs) = crossbeam_channel::bounded(1);
    state.send = send;
    let content = Arc::new(Content::empty());
    state.write(
        None,
        "Saved".into(),
        WriteBody::Content(content.clone()),
        Update::Edit,
    );
    let (serial, Job::Write { permit, .. }) = jobs.try_recv().unwrap() else {
        panic!("missing write");
    };
    let saved = Store::new(temp.path())
        .create("Saved", &content, &permit)
        .unwrap();
    state.close();
    assert!(state.blocks_power());
    state.open();
    assert!(jobs.is_empty());
    assert!(state.report(
        Report {
            serial,
            kind: BusyKind::Write,
            result: Ok(Output::Written(
                None,
                Some(saved),
                content,
                Index::default()
            )),
        },
        true,
        true,
    ));
    assert!(!state.blocks_power());
    assert!(matches!(state.screen, Screen::Lists));
    assert!(state.selected.is_none() && state.content.is_none());
    assert!(matches!(jobs.try_recv(), Ok((_, Job::List))));
}
