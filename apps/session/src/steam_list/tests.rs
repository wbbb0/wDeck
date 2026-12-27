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

#[test]
fn late_ack_cannot_reopen_steam_and_client_changes_do_not_cancel_local_writes() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::new(temp.path());
    let handle = store
        .create("Fixture", &Content::empty(), &Permit::default())
        .unwrap();
    let mut state = State::new(temp.path(), temp.path().to_owned());
    let client = ProcessIdentity {
        pid: 42,
        start_ticks: 1,
    };
    state.client(Some(client));
    state.selected = Some(handle);
    let receipt = Receipt {
        serial: Uuid::new_v4(),
        app: 77,
        client,
    };
    state.screen = Screen::Install(receipt);
    let authorization = Permit::default();
    state.pending = Some(PendingInstall {
        receipt,
        permit: authorization.clone(),
        viewer: state.viewer(7),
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
