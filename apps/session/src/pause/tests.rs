use super::*;

impl Core {
    pub(crate) fn fixture_paused_game(&mut self, task: &str, id: Uuid) {
        let mut run = Run {
            id,
            ..Default::default()
        };
        run.intent.request(true, &self.pause.worker);
        assert!(run.accept(&worker::Reply {
            run: id,
            revision: run.intent.revision(),
            state: Actual::Paused,
        }));
        self.pause.runs.insert(task.into(), run);
    }

    pub(crate) fn fixture_thaw_reply(&mut self, task: &str, complete: bool) -> Result<()> {
        let run = &self.pause.runs[task];
        assert!(!run.intent.wants_pause(), "expected a thaw request");
        self.pause_reply(worker::Reply {
            run: run.id,
            revision: run.intent.revision(),
            state: if complete {
                Actual::Running
            } else {
                Actual::Recovering
            },
        })
    }
}

#[test]
fn playtime_only_resumes_after_acknowledged_thaw() {
    let mut s = State::new(PauseMode::Auto);
    assert!(s.awake("game"));
    s.runs.insert("game".into(), Run::default());
    s.runs["game"].intent.request(true, &s.worker);
    assert!(!s.awake("game"));
    s.runs["game"].intent.request(false, &s.worker);
    assert!(!s.awake("game"));
    let r = s.runs.get_mut("game").unwrap();
    assert!(r.accept(&worker::Reply {
        run: r.id,
        revision: r.intent.revision(),
        state: Actual::Running,
    }));
    assert!(s.awake("game"));
}

#[test]
fn only_registered_games_can_inherit_automatic_freezing() {
    assert_eq!(policy(&[], PauseMode::Auto, "home"), None);
    assert_eq!(
        policy(&[], PauseMode::Auto, &Uuid::new_v4().to_string()),
        None
    );
}

#[test]
fn only_a_committed_departure_arms_the_timer() {
    let start = Instant::now();
    let mut s = State::new(PauseMode::Auto);
    let mut r = Run::default();
    r.scene(false, start, true, false);
    assert!(!r.visited && r.due.is_none());
    for _ in 0..3 {
        r.scene(true, start, true, false);
        assert!(r.visited && r.due.is_none());
    }
    r.scene(false, start, true, false);
    s.runs.insert("game".into(), r);
    s.members_changed("game", &Tasks::default());
    let r = s.runs.get_mut("game").unwrap();
    assert_eq!(r.due, Some(start + GRACE));
    r.scene(false, start + GRACE, true, false);
    assert_eq!(r.due, Some(start + GRACE));
    r.prepare(&s.worker);
    assert!(r.due.is_none());
    r.scene(true, start, true, false);
    r.close = Some((start + WAIT, Close::Terminate));
    r.scene(false, start, true, false);
    assert!(r.due.is_none());
    assert!(s.awaiting_close("game"));
    s.forget("game");
    assert!(!s.awaiting_close("game"));
}

#[test]
fn delayed_process_update_does_not_cancel_a_valid_freeze() {
    let mut tasks = Tasks::default();
    let owner = wdeck_launcher::ProcessIdentity {
        pid: 23,
        start_ticks: 100,
    };
    tasks.windows.push(wdeck_platform::WindowInfo {
        window: 123,
        pid: owner.pid,
        lifetime: 0,
        pid_verified: true,
        start_time: Some(owner.start_ticks),
        app_id: 0,
        class: String::new(),
        title: String::new(),
        transient_for: None,
        kind: wdeck_platform::WindowKind::Normal,
        override_redirect: false,
        modal: false,
        mapped: true,
        supports_delete: false,
        overlay: false,
    });
    for reply_first in [false, true] {
        let mut state = State::new(PauseMode::Auto);
        let mut run = Run {
            id: Uuid::new_v4(),
            ..Default::default()
        };
        let now = Instant::now();
        run.scene(true, now, true, false);
        run.scene(false, now, true, false);
        assert_eq!(run.due.take(), Some(now + GRACE));
        run.intent.request(true, &state.worker);
        let reply = worker::Reply {
            run: run.id,
            revision: run.intent.revision(),
            state: Actual::Paused,
        };
        if reply_first {
            assert!(run.accept(&reply));
        }
        state.runs.insert("game".into(), run);
        assert!(state.accepts_processes("game", Some(reply.run)));
        assert!(!state.accepts_processes("game", Some(Uuid::new_v4())));
        assert!(!state.accepts_processes("game", None));

        // The freeze verified these members. Only the short-lived helper changed.
        tasks.groups.insert(
            "game".into(),
            vec![
                owner,
                wdeck_launcher::ProcessIdentity {
                    pid: 34,
                    start_ticks: 110,
                },
            ],
        );
        state.members_changed("game", &tasks);
        let run = state.runs.get_mut("game").unwrap();
        if !reply_first {
            assert!(run.accept(&reply));
        }
        assert!(run.intent.wants_pause());
        assert!(run.paused);

        tasks.groups.clear();
        state.members_changed("game", &tasks);
        let run = state.runs.get_mut("game").unwrap();
        assert!(!run.intent.wants_pause());
        assert!(!run.accept(&reply));
    }
}

#[test]
fn delayed_pause_cannot_overwrite_a_wake_or_a_new_instance() {
    let worker = worker::Worker::new();
    let mut run = Run {
        id: Uuid::new_v4(),
        ..Default::default()
    };
    run.intent.request(true, &worker);
    let mut reply = worker::Reply {
        run: run.id,
        revision: run.intent.revision(),
        state: Actual::Paused,
    };
    assert!(!run.awake());
    run.prepare(&worker);
    assert!(!run.accept(&reply));
    assert!(!run.awake());
    reply.revision += 1;
    reply.state = Actual::Recovering;
    assert!(run.accept(&reply));
    assert!(!run.awake());
    reply.state = Actual::Running;
    assert!(run.accept(&reply));
    assert!(run.awake());
    run.id = Uuid::new_v4();
    assert!(!run.accept(&reply));
}

#[test]
fn interrupted_return_rearms_but_explicit_resume_and_lost_window_do_not() {
    let mut s = State::new(PauseMode::Manual);
    let mut r = Run {
        manual: true,
        ..Default::default()
    };
    let now = Instant::now();
    r.intent.request(true, &s.worker);
    r.prepare(&s.worker);
    r.scene(false, now, false, false);
    assert_eq!(r.due, Some(now + GRACE));
    assert!(r.manual);
    r.wake(&s.worker);
    r.scene(false, now, true, false);
    assert!(r.due.is_none());
    r.intent.request(true, &s.worker);
    s.runs.insert("test".into(), r);
    s.verify_windows(&Tasks::default());
    assert!(!s.runs["test"].intent.wants_pause());
}

#[test]
fn only_the_requested_cold_home_continuation_inherits_manual_pause() {
    let mut s = State::new(PauseMode::Manual);
    let id = Uuid::new_v4();
    let pending = || ManualPause {
        run: id,
        epoch: 7,
        switcher: 77,
    };
    let mut scene = focus::Scene {
        base: focus::Target::ui(Role::Home, 21, "home".into()),
        layer: Some(focus::Layer::new(Role::Switcher, 77, false)),
    };
    s.pending = Some(pending());
    assert!(!s.waiting_for_home(8, Some(77)));
    assert!(!s.waiting_for_home(7, Some(78)));
    assert!(s.waiting_for_home(7, Some(77)));
    s.continue_home(8);
    assert_eq!(s.take_manual(8, &scene), Some(id));
    assert_eq!(s.take_manual(8, &scene), None);
    s.pending = Some(pending());
    assert_eq!(s.take_manual(8, &scene), None);
    s.pending = Some(pending());
    assert_eq!(s.take_manual(7, &scene.with_sidebar(true).unwrap()), None);
    s.pending = Some(pending());
    scene.layer = None;
    assert_eq!(s.take_manual(7, &scene), None);
}

#[test]
fn explicit_pause_is_due_on_commit_and_background_resume_sticks() {
    let now = Instant::now();
    let mut r = Run::default();
    r.scene(true, now, false, false);
    r.scene(false, now, true, true);
    assert!(r.manual);
    assert_eq!(r.due, Some(now));
    r.wake(&worker::Worker::new());
    r.scene(false, now, true, false);
    assert!(r.due.is_none());
}
