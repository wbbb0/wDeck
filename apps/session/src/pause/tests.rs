use super::*;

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
    s.members_changed("game");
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
    s.to_home = Some((id, 7));
    s.continue_home(8, 9);
    assert_eq!(s.to_home, Some((id, 7)));
    s.continue_home(7, 8);
    assert_eq!(s.to_home, Some((id, 8)));
}
