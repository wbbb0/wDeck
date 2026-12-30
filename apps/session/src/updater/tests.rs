use super::*;

impl Center {
    pub(crate) fn without_armada_fixture(db: &rusqlite::Connection) -> Self {
        Self::for_platform(db, false, false)
    }

    pub(crate) fn expected_deployment_fixture(&mut self, digest: Option<&str>) {
        self.prefs.deployment = digest.map(str::to_owned);
    }
}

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
        proxy: None,
    }
}
#[test]
fn local_probe_does_not_consult_the_network() {
    let r = probe(
        || Ok(42),
        || panic!(),
        |_| panic!(),
        Request::Local,
        |_, _| (Ok(()), None),
    );
    assert_eq!(r.local, Some(42));
    assert!(matches!(r.online, Ok(None)));
}

#[test]
fn stale_query_does_not_repopulate_the_cache_or_keep_the_action() {
    let mut source = Source::default();
    let mut cache = None;
    assert!(source.begin(Request::Check));
    assert!(!source.begin(Request::Check));
    let attempted = source.last_attempt;
    source.invalidate();
    assert_eq!(source.last_attempt, attempted);
    assert!(!source.accept(&mut cache, report("old", Ok(Some(5)))).0);
    assert_eq!(source.retry.take(), Some(Request::Recheck));
    assert!(cache.is_none() && source.local.is_none());
    assert!(source.begin(Request::Recheck));
    source.invalidate();
    assert!(
        !source
            .accept(&mut cache, report("first-retry", Ok(Some(5))))
            .0
    );
    assert_eq!(source.retry.take(), Some(Request::Local));
    assert!(source.begin(Request::Local));
    assert!(!source.begin(Request::Check));
    source.invalidate();
    assert!(!source.begin(Request::Automatic));
    assert!(!source.accept(&mut cache, report("new", Ok(None))).0);
    assert_eq!(source.retry.take(), Some(Request::Check));
    assert!(source.begin(Request::Check));
    assert!(source.accept(&mut cache, report("new", Ok(Some(5)))).0);
    assert_eq!(cache.as_ref().unwrap().result, 5);
    assert!(source.begin(Request::Check));
    assert!(
        !source
            .accept(&mut cache, report("new", Err("断网".into())))
            .0
    );
    assert_eq!(source.error, "断网");
    assert!(source.begin(Request::Local));
    assert!(!source.accept(&mut cache, report("other", Ok(None))).0);
    assert!(cache.is_none());
}
#[test]
fn late_network_reply_is_rejected_before_the_change_signal_is_dequeued() {
    let mut source = Source::default();
    let mut cache = None;
    assert!(source.begin(Request::Check));
    source.epoch.fetch_add(2, Ordering::AcqRel);
    assert!(!source.accept(&mut cache, report("same", Ok(Some(9)))).0);
    assert!(cache.is_none());
    assert_eq!(source.retry, Some(Request::Recheck));
}

#[test]
fn transport_evidence_requires_the_same_source_route_and_generation() {
    use std::cell::Cell;
    let proxied = |host: &str| NetworkRoute::Http {
        endpoint: format!("http://{host}:8080").parse().unwrap(),
        no_proxy: String::new(),
    };
    let first = proxied("first.test");
    let second = proxied("second.test");
    let changed = Cell::new(false);
    let reply = probe(
        || Ok(1_u64),
        || {
            Ok(if changed.get() {
                second.clone()
            } else {
                first.clone()
            })
        },
        u64::to_string,
        Request::Check,
        |_, _| {
            if changed.replace(true) {
                (Ok(2_u64), Some(true))
            } else {
                (Err("first".into()), Some(false))
            }
        },
    );
    let mut source = Source::default();
    let mut cache = None;
    assert!(source.begin(Request::Check));
    assert_eq!(
        source.accept(&mut cache, reply),
        (true, Some(("second.test:8080".into(), true)))
    );
    for stale in [false, true] {
        assert!(source.begin(Request::Automatic));
        let mut receipt = report("same", Err("failed".into()));
        receipt.proxy = Some(("second.test:8080".into(), false));
        if stale {
            source.epoch.fetch_add(2, Ordering::AcqRel);
        }
        let expected = (!stale).then(|| ("second.test:8080".into(), false));
        assert_eq!(source.accept(&mut cache, receipt), (false, expected));
    }
    let version = Cell::new(1_u64);
    let rejected = probe(
        || Ok(version.get()),
        || Ok(first.clone()),
        u64::to_string,
        Request::Automatic,
        |_, _| {
            version.set(2);
            (Ok(3_u64), Some(true))
        },
    );
    assert!(rejected.proxy.is_none());
}

#[test]
fn restored_route_reuses_only_the_matching_persisted_result() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    let mut center = Center::for_platform(&db, false, true);
    let now = db::now();
    center.prefs.client = Some(Cache {
        key: "home".into(),
        at: now,
        result: 42,
    });
    center.client.last_attempt = now;
    let keys = |revision, epoch, key: &str| Keys {
        revision,
        epoch,
        client: Some(key.into()),
        system: None,
    };
    center.restore_keys(keys(0, 0, "home"));
    assert_eq!(center.latest(), Some(42));
    center.invalidate(false, true);
    center.restore_keys(keys(1, 0, "away"));
    assert_eq!(center.latest(), None);
    center.invalidate(false, true);
    center.restore_keys(keys(2, 0, "home"));
    assert_eq!(center.latest(), Some(42));
    assert_eq!(center.client.last_attempt, now);
    assert!(!center.client.busy());
}

#[test]
fn cache_is_bound_to_route_channel_and_build_without_storing_proxy_text() {
    let mut s = wdeck_proxy::Settings::legacy();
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
fn check_retries_once_when_its_source_changes() {
    use std::cell::Cell;
    let version = Cell::new(1);
    let checks = Cell::new(0);
    let read = || Ok(version.get());
    let network = || {
        Ok(NetworkRoute::Direct {
            no_proxy: String::new(),
        })
    };
    let key = |v: &u64| v.to_string();
    let checked = probe(read, network, key, Request::Check, |current, _| {
        checks.set(checks.get() + 1);
        version.set(2);
        (Ok(*current + 10), None)
    });
    assert_eq!(checks.get(), 2);
    assert_eq!(checked.local, Some(2));
    assert_eq!(checked.online, Ok(Some(12)));
    assert_eq!(checked.key, identity("2", &network().unwrap()));

    let checked = probe(read, network, key, Request::Check, |current, _| {
        version.set(current + 1);
        (Ok(*current + 10), None)
    });
    assert_eq!(version.get(), 4);
    assert_eq!(checked.local, Some(4));
    assert!(checked.online.is_err());
    assert!(checked.key.is_empty());

    let checked = probe(read, network, key, Request::Automatic, |current, _| {
        version.set(current + 1);
        (Ok(*current + 10), None)
    });
    assert_eq!(version.get(), 5);
    assert!(checked.online.is_err());
}
#[test]
fn status_poll_and_sleep_guards_follow_the_task_not_the_visible_page() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    let mut c = Center::for_platform(&db, false, true);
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
    assert_eq!(c.system_progress().unwrap().units, Some((71, 100)));
    assert_eq!(c.system_progress().unwrap().label, "正在下载并安装");
    c.job.as_mut().unwrap().state = "done".into();
    assert!(!c.prevent_sleep());
    c.phase = Some(Phase::Installing);
    assert!(c.prevent_sleep());
    c.phase = Some(Phase::Pending);
    assert!(!c.prevent_sleep());
}

#[test]
fn ally_never_probes_armada_while_managed_steam_checks_and_guards_continue() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    let home = tempfile::tempdir().unwrap();
    let mut center = Center::for_platform(&db, true, false);
    center.writable = true;
    assert!(!center.armada_supported());
    assert!(center.next_job.is_none());
    center.prefs.deployment = Some("an old Armada target".into());
    let local = os::Local {
        current: "1".into(),
        digest: "current".into(),
        channel: "stable".into(),
        previous: Some("0".into()),
        previous_checksum: Some("previous".into()),
        pending: None,
        pending_digest: None,
        rollback: false,
        channels: vec!["stable".into(), "preview".into()],
        repository: "fixture".into(),
        helper: true,
    };
    center.system.local = Some(local.clone());
    center.system.key = "fixture".into();
    center.os_probe(Request::Check);
    center.submit(Proposal {
        local,
        action: os::Action::Rollback,
        key: "fixture".into(),
    });
    assert!(center.system.pending.is_none());
    assert!(!center.submitting);
    assert!(center.job_error.is_empty());
    assert!(center.rx.try_recv().is_err());

    center.next_auto = Instant::now();
    center.next_job = Some(Instant::now());
    center.maintain(home.path());
    assert!(!center.warmup);
    assert!(!center.polling);
    assert!(center.system.pending.is_none());
    assert!(matches!(
        center.rx.recv_timeout(Duration::from_secs(3)).unwrap(),
        Reply::Steam(_)
    ));
    assert!(center.rx.try_recv().is_err());
    assert!(!center.prevent_sleep());
    center.phase = Some(Phase::Installing);
    assert!(center.prevent_sleep());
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
    let mut c = Center::for_platform(&db, false, true);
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
fn armada_card_follows_one_run_and_never_reopens_a_later_job() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    let mut c = Center::for_platform(&db, false, true);
    c.observe_job(job("first", "running", "install"), false);
    let id = c.work_card().unwrap().id;
    let entry = c.work_target(&id).unwrap();
    c.job.as_mut().unwrap().progress = Some(82);
    assert_eq!(c.work_card().unwrap().id, id);
    assert_eq!(c.work_target(&id), Some(entry));
    c.observe_job(job("first", "done", "install"), false);
    assert!(c.work_card().is_none());
    assert!(c.work_target(&id).is_none());
    c.observe_job(job("second", "running", "install"), false);
    assert_ne!(c.work_card().unwrap().id, id);
    assert!(c.work_target(&id).is_none());
    assert!(!c.current_target(entry));
}

#[test]
fn recovering_a_running_task_waits_for_independent_service_verification() {
    use jobs::Change;
    let db = rusqlite::Connection::open_in_memory().unwrap();
    let mut c = Center::for_platform(&db, false, true);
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
