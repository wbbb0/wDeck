use super::*;

fn entry(task: &str, run: Uuid) -> Entry {
    Entry {
        task: task.into(),
        title: "同名游戏".into(),
        action: TaskClose::EndGame {
            run: run.to_string(),
        },
        detail: "停止游戏，未保存的进度将丢失",
        proof: Proof::Local(run),
        nested: None,
    }
}

fn operation(entries: Vec<Entry>, stage: Stage) -> Operation {
    Operation {
        plan: Plan {
            entries,
            blockers: vec![],
        },
        permit: Permit {
            allowed: Arc::new(AtomicBool::new(true)),
            seat: crate::scene::SeatEvidence::new(false).power_seat().unwrap(),
            steam: None,
        },
        stage,
        cursor: 0,
        deadline: Instant::now() + CHECK_TIMEOUT,
        next_check: Instant::now(),
        completed: vec![],
        exited: HashSet::new(),
        settled_runs: HashSet::new(),
        rejected: None,
    }
}

#[test]
fn same_name_and_pid_cannot_substitute_another_game_run() {
    let run = Uuid::new_v4();
    let mut entries = vec![entry("first", run), entry("second", Uuid::new_v4())];
    disambiguate(&mut entries);
    assert_ne!(entries[0].title, entries[1].title);
    assert!(entries[0].same_target(&entry("first", run)));
    assert!(!entries[0].same_target(&entry("first", Uuid::new_v4())));
}

#[test]
fn local_process_freezer_nested_host_and_stop_offer_must_agree_on_the_run() {
    let run = Uuid::new_v4();
    let replaced = Uuid::new_v4();
    assert_eq!(local_run(Some(run), None, Some(run), Some(run)), Some(run));
    assert_eq!(local_run(None, Some(run), None, None), Some(run));
    assert_eq!(local_run(Some(run), Some(replaced), None, None), None);
    assert_eq!(local_run(Some(run), None, Some(replaced), None), None);
    assert_eq!(local_run(Some(run), None, None, Some(replaced)), None);
}

#[test]
fn stale_stop_and_player_settled_receipts_cannot_settle_the_current_request() {
    use wdeck_launcher::EndDelivery;
    let run = Uuid::new_v4();
    let stale = Uuid::new_v4();
    let deadline = Instant::now();
    let mut state = Execution {
        active: Some(operation(
            vec![entry("game", run)],
            Stage::Sent(Delivery::EndGame { deadline }),
        )),
        terminal: None,
    };
    state.end_delivery(
        "game",
        run,
        deadline + Duration::from_millis(1),
        &Ok(EndDelivery::Partial),
    );
    state.local_exited("game", stale);
    state.player_settled("game", stale, false);
    state.player_settled("game", run, false);
    let active = state.active.as_ref().unwrap();
    assert!(active.rejected.is_none());
    assert!(active.exited.is_empty());
    assert!(active.settled_runs.is_empty());

    state.local_exited("game", run);
    state.player_settled("game", run, false);
    assert!(state.active.as_ref().unwrap().settled_runs.contains(&run));

    state.end_delivery("game", run, deadline, &Ok(EndDelivery::Partial));
    assert_eq!(
        state.active.as_ref().unwrap().rejected,
        Some("部分游戏进程未能结束")
    );
}

#[test]
fn later_natural_exit_with_failed_player_settled_revokes_earlier_queued_work() {
    let first = Uuid::new_v4();
    let third = Uuid::new_v4();
    let deadline = Instant::now();
    let mut state = Execution {
        active: Some(operation(
            vec![
                entry("a", first),
                entry("b", Uuid::new_v4()),
                entry("c", third),
            ],
            Stage::Sent(Delivery::EndGame { deadline }),
        )),
        terminal: None,
    };
    let queued = state.active.as_ref().unwrap().permit.clone();
    state.local_exited("c", third);
    state.player_settled("c", third, true);
    assert!(!queued.current());
    state.end_delivery(
        "a",
        first,
        deadline,
        &Ok(wdeck_launcher::EndDelivery::Complete),
    );
    assert_eq!(
        state.active.as_ref().unwrap().rejected,
        Some("存档检查失败")
    );
    assert_eq!(state.active.as_ref().unwrap().cursor, 0);
}

#[test]
fn dropping_operation_revokes_all_queued_permits() {
    let operation = operation(vec![entry("game", Uuid::new_v4())], Stage::Thawing);
    let queued = operation.permit.clone();
    assert!(queued.current());
    drop(operation);
    assert!(!queued.current());
}

#[test]
fn desktop_handoff_rejects_duplicate_or_unbounded_identity_data() {
    let mut run = DesktopRun {
        desktop_id: "fixture.desktop".into(),
        token: Uuid::new_v4(),
        members: vec![ProcessIdentity {
            pid: 42,
            start_ticks: 800,
        }],
    };
    assert!(check_desktops([&run]).is_ok());
    let mut other = run.clone();
    other.desktop_id = "another.desktop".into();
    assert!(check_desktops([&run, &other]).is_err());

    other.token = Uuid::new_v4();
    assert!(check_desktops([&run, &other]).is_err());
    other.members[0].start_ticks += 1;
    assert!(check_desktops([&run, &other]).is_ok());

    run.desktop_id = "../fixture.desktop".into();
    assert!(check_desktops([&run]).is_err());
    other.members = (100..165)
        .map(|pid| ProcessIdentity {
            pid,
            start_ticks: 20,
        })
        .collect();
    assert!(check_desktops([&other]).is_err());
}
