use super::*;
#[test]
fn daily_and_weekly_are_not_repeated_on_startup() {
    let stamp = 50 * DAY;
    for first in [true, false] {
        assert!(!Schedule::Off.due(0, stamp, first));
        assert_eq!(Schedule::Startup.due(0, stamp, first), first);
        assert!(!Schedule::Daily.due(stamp - DAY + 1, stamp, first));
        assert!(Schedule::Daily.due(stamp - DAY, stamp, first));
        assert!(!Schedule::Weekly.due(stamp - DAY, stamp, first));
        assert!(Schedule::Weekly.due(stamp - 7 * DAY, stamp, first));
        assert!(Schedule::Weekly.due(stamp + 1, stamp, first));
    }
}
fn report(key: &str, online: Result<Option<u64>, String>) -> Report<u64, u64> {
    Report {
        local: Some(1),
        key: key.into(),
        online,
    }
}
#[test]
fn stale_query_does_not_repopulate_the_cache_or_keep_the_action() {
    let mut source = Source::default();
    let mut cache = None;
    assert!(source.begin(Request::Check));
    assert!(!source.begin(Request::Check));
    source.invalidate();
    assert!(!source.accept(&mut cache, report("old", Ok(Some(5)))));
    assert_eq!(source.retry.take(), Some(Request::Local));
    assert!(cache.is_none() && source.local.is_none());
    assert!(source.begin(Request::Local));
    assert!(!source.begin(Request::Check));
    assert!(!source.accept(&mut cache, report("new", Ok(None))));
    assert_eq!(source.retry.take(), Some(Request::Check));
    assert!(source.begin(Request::Check));
    assert!(source.accept(&mut cache, report("new", Ok(Some(5)))));
    assert_eq!(cache.as_ref().unwrap().result, 5);
    assert!(source.begin(Request::Check));
    assert!(!source.accept(&mut cache, report("new", Err("断网".into()))));
    assert_eq!(source.error, "断网");
    assert!(source.begin(Request::Local));
    assert!(!source.accept(&mut cache, report("other", Ok(None))));
    assert!(cache.is_none());
}
#[test]
fn cache_is_bound_to_route_channel_and_build_without_storing_proxy_text() {
    let mut s = Settings::default();
    let id = s
        .put_profile(None, "OS", "http://example.com:3128")
        .unwrap();
    let direct = s.route(Scope::Armada).unwrap();
    s.assign(Scope::Armada, Some(&id)).unwrap();
    let proxy = s.route(Scope::Armada).unwrap();
    let k = identity("beta|1", &proxy);
    assert_ne!(k, identity("beta|1", &direct));
    assert_ne!(k, identity("beta|2", &proxy));
    assert_ne!(k, identity("stable|1", &proxy));
    assert!(!k.contains("example.com"));
}
#[test]
fn status_poll_and_sleep_guards_follow_the_task_not_the_visible_page() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    let mut c = Center::new(&db, false);
    assert!(!c.writable);
    assert!(!c.active());
    c.expected = Some("ticket".into());
    assert!(c.active() && c.prevent_sleep());
    c.expected = None;
    c.job = Some(os::Job {
        id: "ticket".into(),
        action: "install".into(),
        progress: Some(71),
        state: "running".into(),
        error: None,
    });
    assert!(c.system_status().unwrap().contains("71%"));
    c.job.as_mut().unwrap().state = "done".into();
    assert!(!c.prevent_sleep());
    c.phase = Some(Phase::Installing);
    assert!(c.prevent_sleep());
    c.phase = Some(Phase::Pending);
    assert!(!c.prevent_sleep());
}

fn job(id: &str, state: &str, action: &str) -> Result<Option<os::Job>, String> {
    Ok(Some(os::Job {
        id: id.into(),
        action: action.into(),
        state: state.into(),
        progress: None,
        error: None,
    }))
}
#[test]
fn only_the_accepted_receipt_can_complete_or_refresh_the_channel() {
    use jobs::Change;
    let db = rusqlite::Connection::open_in_memory().unwrap();
    let mut c = Center::new(&db, false);
    c.expected = Some("new".into());
    assert_eq!(
        c.observe_job(job("old", "done", "channel"), false),
        Change::Progress
    );
    assert!(c.active());
    assert_eq!(
        c.observe_job(job("new", "running", "channel"), false),
        Change::Progress
    );
    assert!(c.active());
    assert!(matches!(
        c.observe_job(job("new", "done", "channel"), false),
        Change::Finished {
            refresh: Request::Check,
            ..
        }
    ));
    assert!(!c.active() && c.next_job.is_none());
    assert_eq!(
        c.observe_job(job("new", "done", "channel"), false),
        Change::None
    );
}
#[test]
fn recovering_a_running_task_waits_for_independent_service_verification() {
    use jobs::Change;
    let db = rusqlite::Connection::open_in_memory().unwrap();
    let mut c = Center::new(&db, false);
    c.observe_job(job("session-a", "running", "install"), false);
    assert!(c.active());
    c.observe_job(Ok(None), false);
    assert!(c.prevent_sleep());
    assert!(matches!(
        c.observe_job(job("session-a", "running", "install"), true),
        Change::Finished {
            refresh: Request::Local,
            ..
        }
    ));
    assert!(!c.active() && !c.job_error.is_empty());
    c.observe_job(job("session-a", "running", "install"), true);
    assert!(!c.active() && c.next_job.is_none());
}
