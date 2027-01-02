use super::*;

impl Center {
    pub(crate) fn check_pending_timeout(
        home: &std::path::Path,
        lease: &wdeck_launcher::SteamClientLease,
        watch: &steam::Watch,
    ) {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        let mut center = Center::for_platform(&db, false, true);
        center.steam_lease(Some(lease), home);
        assert!(center.observe_steam(0, Some((Phase::Pending, Box::new(watch.clone()))), home));
        assert!(!center.observe_steam(0, None, home));
        assert_eq!(center.phase, Some(Phase::Pending));
        assert!(!center.observe_steam(1, None, home));
        // A local read after timeout can re-offer the same update without
        // Steam having to append another pending log record.
        let Reply::Steam(generation, first) =
            center.rx.recv_timeout(Duration::from_secs(2)).unwrap()
        else {
            panic!("missing initial read")
        };
        assert_eq!(
            center
                .client
                .accept(generation, &mut center.prefs.client, first.report),
            ProbeResult::Retry(Request::Local)
        );
        center.client_probe(home, Request::Local);
        let Reply::Steam(_, latest) = center.rx.recv_timeout(Duration::from_secs(2)).unwrap()
        else {
            panic!("missing refreshed read")
        };
        assert!(latest.restart.is_some());
        center.observation.restart = latest.restart;
        // A late close failure may follow expiry of the original ticket.
        center.steam_close_failed(home);
        assert!(center.observation.restart.is_none());
        center.stop_watching();
        assert_eq!(center.phase, None);
        assert!(!center.observe_steam(0, Some((Phase::Pending, Box::new(watch.clone()))), home));
    }

    pub(crate) fn without_armada_fixture(db: &rusqlite::Connection) -> Self {
        Self::for_platform(db, false, false)
    }

    pub(crate) fn expected_deployment_fixture(&mut self, digest: Option<&str>) {
        self.prefs.deployment = digest.map(str::to_owned);
    }
}

#[test]
fn setup_is_offered_once_only_after_activation_and_does_not_grant_an_action() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute_batch("CREATE TABLE preferences(name TEXT PRIMARY KEY,value TEXT NOT NULL)")
        .unwrap();
    let mut c = Center::for_platform(&db, true, true);
    c.writable = true;
    c.frontend.status = Some(
        serde_json::from_value(serde_json::json!({
            "selected": "B", "active": "A", "channel": "stable",
            "maintenance": {"armada-update":"setup", "power":"review", "desktop_kit":false}
        }))
        .unwrap(),
    );
    assert!(!c.offer_setup());
    c.frontend.status.as_mut().unwrap().active = Some("B".into());
    assert!(c.offer_setup());
    assert!(!c.offer_setup());
    db::set(&db, "update_center", &c.prefs).unwrap();
    let mut reopened = Center::for_platform(&db, true, true);
    reopened.writable = true;
    reopened.frontend.status = c.frontend.status;
    assert!(!reopened.offer_setup());
    assert_eq!(
        Destination::component(SETUP, true),
        Some(Destination::Components)
    );
    assert!(Destination::component(SETUP, false).is_none());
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
#[ignore = "requires isolated X11 and a temporary home"]
fn armada_update_center_local_and_online_requests_share_only_their_own_workers() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"), "isolated checks only");
    let temp = tempfile::tempdir()?;
    let paths = pages::fixture_paths(temp.path())?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(paths, false, tx, updates)?;
    core.updater = Center::for_platform(&core.db, false, true);

    // Hold the system worker while the client reports a missing installation.
    // The test must not need an Armada service or a live remote.
    assert!(core.updater.system.begin(Request::Check));
    let system_id = core.updater.system.generation;
    core.updater.job_error = "old confirmation".into();
    core.updater.expected = Some(pending("active", "install"));
    core.check_updates(&Screen::Armada);
    assert_eq!(core.updater.job_error, "old confirmation");
    core.updater.expected = None;
    core.check_updates(&Screen::Armada);
    assert!(core.updater.job_error.is_empty());
    core.updater
        .observe_job(0, Err("old poll".into()), jobs::Activity::Busy);
    assert_eq!(core.updater.job_error, "old poll");
    assert!(core.can_refresh_updates(&Screen::Components));
    assert!(!core.shortcut_supported());
    core.probe_updates(&Screen::Components);
    assert!(!core.updater.client.busy());
    core.refresh_update_screen(&Screen::Steam);
    assert!(!core.updater.client.checking());
    for _ in 0..3 {
        core.check_updates(&Screen::Hub);
        core.refresh_update_screen(&Screen::Hub);
    }
    assert!(core.update_checking());
    assert!(core.updater.job_error.is_empty());
    assert_eq!(core.updater.client.retry, Some(Request::Check));
    let stop = Instant::now() + Duration::from_secs(5);
    while core.updater.client.busy() {
        ensure!(Instant::now() < stop, "client probe timed out");
        core.update_tick()?;
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(core.updater.client.generation, 2);
    assert!(core.updater.client.error.is_empty());
    assert_eq!(core.updater.steam_status, steam::Status::Absent);
    assert_eq!(core.updater.system.generation, system_id);
    assert!(core.updater.system.checking());
    assert!(core.updater.prefs.client.is_none());
    assert!(!core.updater.frontend.busy() && !core.updater.banana.busy());
    let failure = |id| {
        Reply::System(
            id,
            os::Service::default(),
            Box::new(Report {
                local: None,
                key: String::new(),
                online: Err("system unavailable".into()),
                proxy: None,
            }),
        )
    };
    core.updater.tx.send(failure(system_id - 1))?;
    core.update_tick()?;
    assert!(core.update_checking() && core.updater.system.error.is_empty());
    core.updater.tx.send(failure(system_id))?;
    core.update_tick()?;
    assert!(!core.update_checking());
    assert_eq!(core.updater.system.error, "system unavailable");
    Ok(())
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
    assert_eq!(
        source.accept(source.generation, &mut cache, report("old", Ok(Some(5)))),
        ProbeResult::Retry(Request::Recheck)
    );
    assert!(cache.is_none() && source.local.is_none());
    assert!(source.begin(Request::Recheck));
    source.invalidate();
    assert_eq!(
        source.accept(
            source.generation,
            &mut cache,
            report("first-retry", Ok(Some(5)))
        ),
        ProbeResult::Retry(Request::Local)
    );
    assert!(source.begin(Request::Local));
    assert!(!source.begin(Request::Check));
    source.invalidate();
    assert!(!source.begin(Request::Automatic));
    assert!(source.checking());
    assert_eq!(
        source.accept(source.generation, &mut cache, report("new", Ok(None))),
        ProbeResult::Retry(Request::Check)
    );
    assert!(source.begin(Request::Check));
    assert_eq!(
        source.accept(source.generation, &mut cache, report("new", Ok(Some(5)))),
        ProbeResult::Applied {
            save: true,
            proxy: None
        }
    );
    assert_eq!(cache.as_ref().unwrap().result, 5);
    assert!(source.begin(Request::Check));
    assert_eq!(
        source.accept(
            source.generation,
            &mut cache,
            report("new", Err("断网".into()))
        ),
        ProbeResult::Applied {
            save: false,
            proxy: None
        }
    );
    assert_eq!(source.error, "断网");
    assert!(source.begin(Request::Local));
    assert_eq!(
        source.accept(source.generation, &mut cache, report("other", Ok(None))),
        ProbeResult::Applied {
            save: false,
            proxy: None
        }
    );
    assert!(cache.is_none());
}
#[test]
fn late_network_reply_is_rejected_before_the_change_signal_is_dequeued() {
    let mut source = Source::default();
    let mut cache = None;
    assert!(source.begin(Request::Check));
    source.epoch.fetch_add(2, Ordering::AcqRel);
    assert_eq!(
        source.accept(source.generation, &mut cache, report("same", Ok(Some(9)))),
        ProbeResult::Retry(Request::Recheck)
    );
    assert!(cache.is_none());
}

#[test]
fn duplicate_and_late_replies_do_not_consume_the_current_request() {
    let mut source = Source::default();
    let mut cache = None;
    assert!(source.begin(Request::Local));
    let old = source.generation;
    let stale = || report("stale", Ok(Some(90)));
    source.accept(old, &mut cache, report("", Ok(None)));
    assert_eq!(source.accept(old, &mut cache, stale()), ProbeResult::Ignore);
    assert!(source.begin(Request::Check));
    assert_eq!(source.accept(old, &mut cache, stale()), ProbeResult::Ignore);
    assert!(source.checking());
    assert!(cache.is_none());
    source.accept(
        source.generation,
        &mut cache,
        report("current", Ok(Some(1))),
    );
    assert_eq!(cache.unwrap().result, 1);
}

#[test]
fn a_local_read_retires_a_local_failure_but_keeps_an_online_failure_for_the_same_target() {
    let mut source = Source::default();
    let mut cache = None;
    let mut failed = report("", Err("local".into()));
    failed.local = None;
    assert!(source.begin(Request::Local));
    source.accept(source.generation, &mut cache, failed);
    assert_eq!(source.error, "local");
    assert!(source.begin(Request::Local));
    source.accept(source.generation, &mut cache, report("", Ok(None)));
    assert!(source.error.is_empty());
    assert!(source.begin(Request::Check));
    source.accept(
        source.generation,
        &mut cache,
        report("key", Err("offline".into())),
    );
    assert!(source.begin(Request::Local));
    source.accept(source.generation, &mut cache, report("", Ok(None)));
    assert_eq!(source.error, "offline");
    let mut changed = report("", Ok(None));
    changed.local = Some(2);
    assert!(source.begin(Request::Local));
    source.accept(source.generation, &mut cache, changed);
    assert!(source.error.is_empty() && source.key.is_empty());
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
        source.accept(source.generation, &mut cache, reply),
        ProbeResult::Applied {
            save: true,
            proxy: Some(("second.test:8080".into(), true))
        }
    );
    for stale in [false, true] {
        assert!(source.begin(Request::Automatic));
        let mut receipt = report("same", Err("failed".into()));
        receipt.proxy = Some(("second.test:8080".into(), false));
        if stale {
            source.epoch.fetch_add(2, Ordering::AcqRel);
        }
        let expected = if stale {
            ProbeResult::Retry(Request::Local)
        } else {
            ProbeResult::Applied {
                save: false,
                proxy: Some(("second.test:8080".into(), false)),
            }
        };
        assert_eq!(
            source.accept(source.generation, &mut cache, receipt),
            expected
        );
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

pub(crate) fn native_fixture() -> bool {
    if enabled("WD_STEAM_UPDATE_FIXTURE") {
        return true;
    }
    let test = thread::current().name().unwrap().to_owned();
    let temp = tempfile::tempdir().unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &test])
        .env("WD_STEAM_UPDATE_FIXTURE", "1")
        .env("WDECK_PLATFORM", "gamescope-x86_64")
        .env("HOME", temp.path())
        .env_remove("XDG_DATA_HOME")
        .status()
        .unwrap();
    assert!(status.success());
    false
}
pub(crate) fn local_client() -> steam::Local {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join(".local/share/Steam");
    let package = root.join("package");
    fs::create_dir_all(&package).unwrap();
    fs::create_dir(root.join("steamapps")).unwrap();
    let (name, platform) = ("steam_client_ubuntu12", "ubuntu12");
    fs::write(package.join(format!("{name}.installed")), "VERSION=3").unwrap();
    fs::write(
        package.join(format!("{name}.manifest")),
        format!(r#""{platform}" {{ "version" "41" }}"#),
    )
    .unwrap();
    steam::inspect(home.path(), None, None).unwrap()
}

#[test]
fn restored_route_reuses_only_the_matching_persisted_result() {
    if !super::native_fixture() {
        return;
    }
    let db = rusqlite::Connection::open_in_memory().unwrap();
    let mut center = Center::for_platform(&db, false, true);
    center.client.local = Some(super::local_client());
    let now = db::now();
    center.prefs.client = Some(Cache {
        key: "home".into(),
        at: now,
        result: 42,
    });
    center.client.last_attempt = now;
    let keys = |generation, key: &str| Keys {
        revision: 0,
        epoch: 0,
        client: Some((generation, key.into())),
        system: None,
    };
    center.restore_keys(keys(0, "home"));
    assert_eq!(center.latest(), Some(42));
    center.client.invalidate();
    center.restore_keys(keys(0, "home"));
    assert_eq!(center.latest(), None);
    center.restore_keys(keys(1, "away"));
    assert_eq!(center.latest(), None);
    center.restore_keys(keys(1, "home"));
    assert_eq!(center.latest(), Some(42));
    assert_eq!(center.client.last_attempt, now);
    assert!(!center.client.busy());
    center.client.key.clear();
    center.client.error = "offline".into();
    center.restore_keys(keys(1, "home"));
    assert_eq!(center.last(false), Some(now));
    assert_eq!(center.client.error, "offline");
    let peer = center.client.local.as_mut().unwrap();
    let key = client_key(peer);
    assert_eq!(key, "steam_client_ubuntu12|41");
    peer.channel = "另一个显示名称".into();
    assert_eq!(key, client_key(peer));
    center.stop_watching();
    assert!(center.client.local.is_none());
    assert_eq!(center.steam_status, steam::Status::Unread);
    assert_eq!(center.latest(), None);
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
    c.expected = Some(pending("ticket", "install"));
    assert!(c.active() && c.prevent_sleep());
    c.expected = None;
    c.job = Some(os::Job {
        id: "ticket".into(),
        target: "target".into(),
        action: "install".into(),
        progress: Some(71),
        state: "running".into(),
        error: None,
    });
    assert!(c.system_status().unwrap().contains("71%"));
    assert_eq!(c.system_progress().unwrap().units, Some((71, 100)));
    assert_eq!(c.system_progress().unwrap().label, "外部系统更新");
    c.job.as_mut().unwrap().state = "done".into();
    assert!(!c.prevent_sleep());
    c.phase = Some(Phase::Installing);
    assert!(c.prevent_sleep());
    c.phase = Some(Phase::Pending);
    assert!(!c.prevent_sleep());
}

fn system_fixture() -> os::Local {
    os::Local {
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
        helper: os::Service {
            registration: os::Registration::Enabled,
            health: os::Health::Ready,
            desktop_available: false,
        },
        checksum: "source".into(),
        boot_id: Some("boot".into()),
        pending_checksum: None,
    }
}

fn install_fixture() -> (Center, Proposal) {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute(
        "CREATE TABLE preferences(name TEXT PRIMARY KEY,value TEXT NOT NULL)",
        [],
    )
    .unwrap();
    let mut c = Center::for_platform(&db, true, true);
    c.writable = true;
    let local = system_fixture();
    let candidate = os::Candidate {
        version: "2".into(),
        digest: "B".into(),
        channel: local.channel.clone(),
        repository: local.repository.clone(),
        booted: local.digest.clone(),
        download_bytes: Some(50),
        free_bytes: Some(100),
        enough_space: Some(true),
        available: true,
    };
    let key = identity(&system_key(&local), &NetworkRoute::default());
    c.system.local = Some(local.clone());
    c.system.key.clone_from(&key);
    c.prefs.system = Some(Cache {
        key: key.clone(),
        at: db::now(),
        result: candidate.clone(),
    });
    (
        c,
        Proposal {
            local,
            key,
            action: os::Action::Install(candidate),
        },
    )
}

#[test]
fn stale_route_key_cannot_rebind_another_local_snapshot() {
    if !super::native_fixture() {
        return;
    }
    let peer = local_client();
    for current in [
        None,
        Some(os::Local {
            digest: "other".into(),
            ..system_fixture()
        }),
        Some(system_fixture()),
    ] {
        let (mut c, proposal) = install_fixture();
        c.system.key.clear();
        c.client.local = Some(peer.clone());
        c.prefs.client = Some(Cache {
            key: "peer".into(),
            at: db::now(),
            result: 42,
        });
        let keys = Keys {
            revision: 0,
            epoch: 0,
            system: Some((c.system.generation, proposal.key)),
            client: Some((c.client.generation, "peer".into())),
        };
        assert!(c.system.begin(Request::Check));
        c.system.accept(
            c.system.generation,
            &mut c.prefs.system,
            Report {
                local: current,
                key: String::new(),
                online: Err("source unavailable".into()),
                proxy: None,
            },
        );
        c.restore_keys(keys);
        assert_eq!(c.latest(), Some(42));
        assert!(c.candidate().is_none());
        assert!(c.system.key.is_empty());
        assert!(c.prefs.system.is_some());
    }
}

#[test]
fn a_failed_install_is_not_a_missed_boot() {
    for running in [false, true] {
        let (mut c, _) = install_fixture();
        c.expected = Some(pending("ours", "install"));
        if running {
            c.observe_job(
                c.work_epoch,
                job("ours", "running", "install"),
                jobs::Activity::Busy,
            );
        }
        let mut failed = job("ours", "failed", "install").unwrap().unwrap();
        failed.error = Some("disk full".into());
        c.observe_job(c.work_epoch, Ok(Some(failed)), jobs::Activity::Busy);
        assert!(!c.active());
        assert!(!c.review_deployment(&mut None));
        assert_eq!(c.job_error, "disk full");
        assert!(c.prefs.deployment.is_none() && c.missed_boot.is_none());
    }
    let (mut c, _) = install_fixture();
    c.prefs.deployment = Some("prior".into());
    c.observe_job(
        c.work_epoch,
        job("external", "running", "install"),
        jobs::Activity::Busy,
    );
    c.observe_job(
        c.work_epoch,
        job("external", "failed", "install"),
        jobs::Activity::Busy,
    );
    assert_eq!(c.prefs.deployment.as_deref(), Some("prior"));
}

#[test]
fn a_missed_boot_is_rechecked_without_replaying_the_persistent_receipt() {
    let (mut c, _) = install_fixture();
    let mut notice = None;
    c.prefs.deployment = Some("target".into());
    c.system.local.as_mut().unwrap().pending = Some("other".into());
    assert!(!c.review_deployment(&mut notice));
    assert!(c.unverified_deployment() && !c.job_error.is_empty());
    c.system.local.as_mut().unwrap().pending = None;
    assert!(c.review_deployment(&mut notice));
    assert!(c.prefs.deployment.is_none() && c.missed_boot.is_some());
    assert!(!c.review_deployment(&mut notice));
    assert!(!c.job_error.is_empty() && notice.is_none());
    c.system.local.as_mut().unwrap().digest = "target".into();
    assert!(!c.review_deployment(&mut notice));
    assert!(c.missed_boot.is_none() && c.job_error.is_empty() && notice.is_none());
}

#[test]
fn stale_confirmation_requires_the_current_install_offer() {
    let (mut c, proposal) = install_fixture();
    assert!(c.proposal_current(&proposal));
    c.prefs.system.as_mut().unwrap().result.digest = "C".into();
    assert!(!c.proposal_current(&proposal));
    c.submit(&rusqlite::Connection::open_in_memory().unwrap(), proposal);
    assert!(!c.submitting && !c.job_error.is_empty());
    assert!(c.rx.try_recv().is_err());
    let (mut c, proposal) = install_fixture();
    c.prefs.system.as_mut().unwrap().result.enough_space = Some(false);
    assert!(!c.proposal_current(&proposal));
    let mut denied = proposal.clone();
    denied.action = os::Action::Install(c.candidate().unwrap().clone());
    assert!(!c.proposal_current(&denied));
    let (mut c, proposal) = install_fixture();
    c.system.error = "offline".into();
    assert!(!c.proposal_current(&proposal));
    c.system.error.clear();
    c.prefs.system = None;
    assert!(!c.proposal_current(&proposal));
}

#[test]
fn stale_job_poll_cannot_finish_a_later_submission() {
    let (mut c, _) = install_fixture();
    c.polling = true;
    let old = c.work_epoch;
    c.work_epoch += 1;
    c.expected = Some(pending("new", "install"));
    let due = Some(Instant::now());
    c.next_job = due;
    let card = c.work_card().unwrap().id;
    assert_eq!(
        c.observe_job(old, job("old", "running", "install"), jobs::Activity::Idle),
        jobs::Change::None
    );
    assert!(!c.polling);
    assert_eq!(c.next_job, due);
    assert_eq!(
        c.expected.as_ref().map(|p| p.operation.id.as_str()),
        Some("new")
    );
    assert_eq!(c.work_card().unwrap().id, card);
    assert!(c.prevent_sleep() && c.job_error.is_empty());
    assert_eq!(
        c.observe_job(
            c.work_epoch,
            job("new", "running", "install"),
            jobs::Activity::Busy
        ),
        jobs::Change::Progress
    );
    assert_eq!(c.job.as_ref().unwrap().id, "new");
    assert!(c.prevent_sleep());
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
    let local = system_fixture();
    center.system.local = Some(local.clone());
    center.system.key = "fixture".into();
    center.os_probe(Request::Check);
    center.submit(
        &db,
        Proposal {
            local,
            action: os::Action::Rollback,
            key: "fixture".into(),
        },
    );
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
        Reply::Steam(..)
    ));
    assert!(center.rx.try_recv().is_err());
    assert!(!center.prevent_sleep());
    center.phase = Some(Phase::Installing);
    assert!(center.prevent_sleep());
}

fn pending(id: &str, action: &str) -> jobs::Pending {
    serde_json::from_value(serde_json::json!({
        "operation":{"id":id,"action":action,"target":if action=="channel" {"preview"} else {"target"}},
        "boot":"boot", "checksum":"source", "digest":"current", "repository":"fixture", "channel":"stable"
    })).unwrap()
}
fn job(id: &str, state: &str, action: &str) -> Result<Option<os::Job>, String> {
    Ok(Some(os::Job {
        id: id.into(),
        action: action.into(),
        target: if action == "channel" {
            "preview"
        } else {
            "target"
        }
        .into(),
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
    c.expected = Some(pending("new", "channel"));
    assert_eq!(
        c.observe_job(
            c.work_epoch,
            job("old", "done", "channel"),
            jobs::Activity::Busy
        ),
        Change::Progress
    );
    assert!(c.active());
    assert_eq!(
        c.observe_job(
            c.work_epoch,
            job("new", "running", "channel"),
            jobs::Activity::Busy
        ),
        Change::Progress
    );
    assert!(c.active());
    assert!(matches!(
        c.observe_job(
            c.work_epoch,
            job("new", "done", "channel"),
            jobs::Activity::Busy
        ),
        Change::Finished {
            refresh: Request::Local,
            ..
        }
    ));
    assert!(!c.active() && c.next_job.is_none());
    assert_eq!(
        c.observe_job(
            c.work_epoch,
            job("new", "done", "channel"),
            jobs::Activity::Busy
        ),
        Change::None
    );
}
#[test]
fn armada_card_follows_one_run_and_never_reopens_a_later_job() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    let mut c = Center::for_platform(&db, false, true);
    c.observe_job(
        c.work_epoch,
        job("first", "running", "install"),
        jobs::Activity::Busy,
    );
    let id = c.work_card().unwrap().id;
    let entry = c.work_target(&id).unwrap();
    c.job.as_mut().unwrap().progress = Some(82);
    assert_eq!(c.work_card().unwrap().id, id);
    assert_eq!(c.work_target(&id), Some(entry));
    c.observe_job(
        c.work_epoch,
        job("first", "done", "install"),
        jobs::Activity::Busy,
    );
    assert!(c.work_card().is_none());
    assert!(c.work_target(&id).is_none());
    c.observe_job(
        c.work_epoch,
        job("second", "running", "install"),
        jobs::Activity::Busy,
    );
    assert_ne!(c.work_card().unwrap().id, id);
    assert!(c.work_target(&id).is_none());
    assert!(!c.current_target(entry));
}

#[test]
fn recovering_a_running_task_waits_for_independent_service_verification() {
    use jobs::Change;
    let db = rusqlite::Connection::open_in_memory().unwrap();
    let mut c = Center::for_platform(&db, false, true);
    c.observe_job(
        c.work_epoch,
        job("session-a", "running", "install"),
        jobs::Activity::Busy,
    );
    assert!(c.active());
    c.observe_job(c.work_epoch, Ok(None), jobs::Activity::Busy);
    assert!(c.prevent_sleep());
    assert!(matches!(
        c.observe_job(
            c.work_epoch,
            job("session-a", "running", "install"),
            jobs::Activity::Idle
        ),
        Change::Finished {
            refresh: Request::Local,
            ..
        }
    ));
    assert!(!c.active() && !c.job_error.is_empty());
    c.observe_job(
        c.work_epoch,
        job("session-a", "running", "install"),
        jobs::Activity::Idle,
    );
    assert!(!c.active() && c.next_job.is_none());
}

fn transaction_proposal(action: &str) -> Proposal {
    let mut local = system_fixture();
    local.repository = "ghcr.io/armada-os/armada".into();
    local.digest = format!("sha256:{}", "c".repeat(64));
    local.checksum = "a".repeat(64);
    local.previous_checksum = Some("b".repeat(64));
    local.boot_id = Some("1".repeat(32));
    let action = match action {
        "install" => os::Action::Install(os::Candidate {
            version: "V".into(),
            digest: format!("sha256:{}", "d".repeat(64)),
            channel: local.channel.clone(),
            repository: local.repository.clone(),
            booted: local.digest.clone(),
            download_bytes: None,
            free_bytes: None,
            enough_space: None,
            available: true,
        }),
        "rollback" => os::Action::Rollback,
        _ => os::Action::Channel("preview".into()),
    };
    Proposal {
        local,
        action,
        key: String::new(),
    }
}

fn journal() -> rusqlite::Connection {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute(
        "CREATE TABLE preferences(name TEXT PRIMARY KEY,value TEXT NOT NULL)",
        [],
    )
    .unwrap();
    db
}

#[test]
fn durable_identity_and_first_terminal_require_both_receipt_and_real_deployment() {
    for action in ["install", "rollback", "channel"] {
        let db = journal();
        let proposal = transaction_proposal(action);
        let intent = jobs::Pending::new(&proposal).unwrap();
        let expected = intent.operation.clone();
        assert!(expected.valid());
        let mut before = Center::for_platform(&db, true, true);
        assert!(before.record(&db, Some(intent)));
        drop(before);
        let mut c = Center::for_platform(&db, true, true);
        assert!(c.active());
        assert_eq!(c.expected.as_ref().unwrap().operation, expected);
        let mut local = proposal.local;
        match action {
            "channel" => local.channel = expected.target.clone(),
            "rollback" => {
                local.rollback = true;
                local.pending = local.previous.clone();
                local.pending_digest = Some(format!("sha256:{}", "e".repeat(64)));
                local.pending_checksum = local.previous_checksum.clone();
            }
            _ => {
                local.pending = Some("V".into());
                local.pending_digest = Some(expected.target.clone());
                local.pending_checksum = Some("e".repeat(64));
            }
        }
        c.system.local = Some(local.clone());
        let terminal = os::Job {
            id: expected.id.clone(),
            action: action.into(),
            target: expected.target.clone(),
            state: "done".into(),
            error: None,
            progress: Some(100),
        };
        for key in ["id", "action", "target"] {
            let mut foreign = terminal.clone();
            match key {
                "id" => foreign.id = "0".repeat(32),
                "action" => foreign.action = "other".into(),
                _ => foreign.target = "other".into(),
            }
            c.observe_job(0, Ok(Some(foreign)), jobs::Activity::Idle);
            assert!(c.armada_locked() && !c.active());
            assert!(!c.review_deployment(&mut None));
            assert!(!c.proposal_current(&transaction_proposal("rollback")));
            assert!(c.prefs.deployment.is_none());
        }
        let change = c.observe_job(0, Ok(Some(terminal)), jobs::Activity::Idle);
        assert!(matches!(change,jobs::Change::Finished{message,..} if message.is_empty()));
        assert!(c.armada_locked());
        let mut notice = None;
        let mut mismatch = local.clone();
        mismatch.checksum = "f".repeat(64);
        c.system.local = Some(mismatch);
        assert!(!c.review_deployment(&mut notice));
        assert!(notice.is_none() && c.armada_locked());
        let mut mismatch = local.clone();
        match action {
            "channel" => mismatch.channel = "stable".into(),
            "rollback" => mismatch.pending_checksum = Some("f".repeat(64)),
            _ => mismatch.pending_digest = Some("wrong".into()),
        }
        c.system.local = Some(mismatch);
        assert!(!c.review_deployment(&mut notice));
        assert!(notice.is_none() && c.armada_locked());
        c.system.local = Some(local);
        assert!(c.review_deployment(&mut notice));
        assert!(notice.is_some() && !c.armada_locked());
        assert_eq!(
            c.prefs.deployment,
            (action != "channel").then_some(expected.target)
        );
        assert!(c.record(&db, None));
        let restored = Center::for_platform(&db, true, true);
        assert!(!restored.armada_locked());
        assert_eq!(restored.prefs.deployment, c.prefs.deployment);
    }
}

#[test]
fn failed_journal_does_not_spawn_and_a_lost_reply_never_authorizes_retry() {
    let db = journal();
    let proposal = transaction_proposal("rollback");
    let mut c = Center::for_platform(&db, true, true);
    c.system.local = Some(proposal.local.clone());
    db.execute_batch("CREATE TRIGGER ignore_armada BEFORE INSERT ON preferences WHEN NEW.name='armada_operation' BEGIN SELECT RAISE(IGNORE); END;").unwrap();
    assert!(c.proposal_current(&proposal));
    c.submit(&db, proposal.clone());
    assert!(c.rx.is_empty() && !c.submitting && c.expected.is_none());
    db.execute_batch("DROP TRIGGER ignore_armada").unwrap();
    assert!(c.record(&db, Some(jobs::Pending::new(&proposal).unwrap())));
    let mut c = Center::for_platform(&db, true, true);
    c.observe_job(0, Ok(None), jobs::Activity::Idle);
    assert!(c.armada_locked() && !c.active() && !c.prevent_sleep());
    c.system.local = Some(proposal.local.clone());
    assert!(!c.review_deployment(&mut None));
    c.submit(&db, proposal.clone());
    assert!(c.rx.is_empty() && !c.submitting && c.expected.is_some());
    let mut local = proposal.local;
    local.boot_id = Some("2".repeat(32));
    local.checksum = local.previous_checksum.take().unwrap();
    c.system.local = Some(local);
    let mut notice = None;
    assert!(c.review_deployment(&mut notice));
    assert!(notice.unwrap().1.contains("无法确认"));
    assert!(!c.armada_locked());
}

#[test]
fn external_vendor_work_has_no_local_receipt_and_ends_with_a_read_only_probe() {
    let db = journal();
    let mut c = Center::for_platform(&db, true, true);
    assert_eq!(
        c.observe_job(0, Ok(None), jobs::Activity::Vendor),
        jobs::Change::Progress
    );
    assert!(c.active() && c.expected.is_none());
    assert!(c.system_status().unwrap().contains("外部"));
    assert!(matches!(
        c.observe_job(c.work_epoch, Ok(None), jobs::Activity::Idle),
        jobs::Change::Finished {
            refresh: Request::Local,
            ..
        }
    ));
    assert!(!c.active() && c.next_job.is_none());
    assert!(c.prefs.deployment.is_none());
}

#[test]
fn an_unclaimed_request_gets_one_delayed_reconciliation_and_no_resubmit() {
    let db = journal();
    let mut c = Center::for_platform(&db, true, true);
    let proposal = transaction_proposal("channel");
    let intent = jobs::Pending::new(&proposal).unwrap();
    assert!(c.record(&db, Some(intent)));
    c.observe_job(0, Ok(None), jobs::Activity::Unclaimed);
    let now = Instant::now();
    assert!(!c.handoff.due(now + Duration::from_secs(25)));
    assert!(c.handoff.due(now + Duration::from_secs(26)));
    assert!(!c.handoff.due(now + Duration::from_secs(60)));
    c.observe_job(0, Ok(None), jobs::Activity::Unclaimed);
    assert!(c.armada_locked() && !c.active());
    assert!(!c.proposal_current(&proposal));
}

#[test]
fn expired_foreign_handoff_blocks_writes_but_does_not_hold_the_power_menu() {
    let db = journal();
    let mut c = Center::for_platform(&db, true, true);
    c.observe_job(0, Ok(None), jobs::Activity::Unclaimed);
    assert!(c.active() && c.armada_locked());
    assert!(c.handoff.due(Instant::now() + Duration::from_secs(27)));
    c.observe_job(c.work_epoch, Ok(None), jobs::Activity::Unclaimed);
    assert!(c.armada_locked() && !c.active());
    assert!(!c.prevent_sleep() && c.expected.is_none());
    c.observe_job(c.work_epoch, Ok(None), jobs::Activity::Idle);
    assert!(!c.armada_locked());
}

#[test]
fn missing_unit_query_can_still_reconcile_an_earlier_boot_without_resubmission() {
    let db = journal();
    let mut c = Center::for_platform(&db, true, true);
    let proposal = transaction_proposal("install");
    assert!(c.record(&db, Some(jobs::Pending::new(&proposal).unwrap())));
    assert!(matches!(
        c.observe_job(0, Ok(None), jobs::Activity::Unknown),
        jobs::Change::Finished {
            refresh: Request::Local,
            ..
        }
    ));
    assert!(c.armada_locked() && !c.active());
    let mut local = proposal.local;
    local.boot_id = Some("2".repeat(32));
    c.system.local = Some(local);
    let mut notice = None;
    assert!(c.review_deployment(&mut notice));
    assert!(notice.unwrap().1.contains("无法确认"));
    assert!(!c.armada_locked());
}

#[test]
fn explicit_refresh_only_rechecks_the_same_expired_handoff_once() {
    let db = journal();
    let mut c = Center::for_platform(&db, true, true);
    let proposal = transaction_proposal("channel");
    let intent = jobs::Pending::new(&proposal).unwrap();
    let operation = intent.operation.clone();
    assert!(c.record(&db, Some(intent)));
    c.observe_job(0, Ok(None), jobs::Activity::Unclaimed);
    c.refresh_handoff();
    let now = Instant::now();
    assert!(!c.handoff.due(now));
    assert!(c.handoff.due(now + Duration::from_secs(27)));
    // The lock was still held or the authorization precheck was inconclusive.
    c.observe_job(0, Ok(None), jobs::Activity::Unclaimed);
    assert!(c.armada_locked() && !c.active());
    assert!(!c.handoff.due(now + Duration::from_secs(300)));
    for _ in 0..2 {
        c.refresh_handoff();
        c.refresh_handoff();
        assert!(c.next_job.is_some() && c.handoff.due(now));
        assert!(!c.handoff.due(now));
        c.polling = true;
        c.refresh_handoff();
        assert!(!c.handoff.due(now));
        c.observe_job(0, Ok(None), jobs::Activity::Unclaimed);
        assert!(!c.handoff.due(now + Duration::from_secs(300)));
        assert_eq!(c.expected.as_ref().unwrap().operation, operation);
        assert!(!c.proposal_current(&proposal));
        assert!(c.rx.is_empty() && !c.submitting);
    }
    let failed = os::Job {
        id: operation.id,
        action: operation.action,
        target: operation.target,
        state: "failed".into(),
        progress: None,
        error: Some("interrupted".into()),
    };
    c.observe_job(0, Ok(Some(failed)), jobs::Activity::Idle);
    assert!(c.record(&db, None));
    c.refresh_handoff();
    assert!(!c.handoff.due(now) && !c.armada_locked());
}
