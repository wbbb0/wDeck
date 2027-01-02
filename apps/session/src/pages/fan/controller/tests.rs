use super::*;
use perf::fan::State;
use perf::Profile::{Balanced, Eco, Performance};
use rusqlite::Connection;
use serde_json::json;

fn status() -> Status {
    Status {
        profile: Some(Balanced),
        accepted: Some(0),
        applied: Some(0),
        temp_mc: Some(41600),
        pwm: Some(40),
        target: Some(40),
        preview: None,
        reason: Reason::Normal,
        epoch: 2,
    }
}

fn fixture() -> Controller {
    let curve = Curve {
        hot: None,
        points: [(43, 16), (65, 26), (77, 38), (92, 100)],
        stop: true,
        boost: Boost::default(),
        h: 3,
        up: 1,
        down: 1,
    };
    let guards = vec![(77, 96), (80, 112), (84, 153), (90, 204), (96, 255)];
    let caps = Capabilities {
        board: "ayn,odin3".into(),
        stop: true,
        boost: true,
        linked: true,
        hot: false,
        fixed: None,
        min_pwm: 40,
        quantum: 8,
        max_restart: 51,
        defaults: Profiles {
            eco: curve,
            balanced: curve,
            performance: curve,
        },
        guards: Profiles {
            eco: guards.clone(),
            balanced: guards.clone(),
            performance: guards,
        },
    };
    Controller {
        enabled: true,
        lease: 27,
        caps: Some(Box::new(caps)),
        status: Some(status()),
        poll: u64::MAX,
        ..Default::default()
    }
}

#[test]
fn service_summary_is_passive_and_independent_of_the_saved_curve() {
    assert_eq!(Controller::default().service_status(), None);
    let mut fan = fixture();
    fan.compatibility = Compatibility::Rejected;
    assert_eq!(fan.service_status(), Some("可用"));
    fan.disconnect(false);
    fan.failure = Some(Failure::Unavailable);
    assert_eq!(fan.service_status(), Some("暂时无法确认"));
    assert!(fan.waiting.is_none() && !fan.hello);
    fan.failure = Some(Failure::Incompatible);
    assert_eq!(fan.service_status(), Some("需要更新"));
    fan.hello = true;
    assert_eq!(fan.service_status(), Some("正在连接"));
}

fn hot_fixture(pocket: bool) -> Controller {
    let mut fan = fixture();
    let caps = fan.caps.as_mut().unwrap();
    fan.pocket = pocket;
    caps.hot = true;
    if pocket {
        caps.board = "ayaneo,pocketds".into();
        caps.stop = false;
        caps.boost = false;
        caps.min_pwm = 32;
        let fixed = vec![
            (44, 32),
            (53, 48),
            (60, 56),
            (70, 64),
            (75, 80),
            (78, 104),
            (84, 153),
            (90, 204),
        ];
        caps.fixed = Some(Profiles {
            eco: fixed.clone(),
            balanced: fixed.clone(),
            performance: fixed,
        });
    }
    for &p in Profile::ALL {
        let curve = &mut caps.defaults[p];
        curve.hot = Some(100);
        if pocket {
            curve.points = Default::default();
            curve.stop = false;
            curve.h = 0;
        } else {
            curve.points[3] = (90, 80);
        }
    }
    fan
}

fn database() -> Result<Connection> {
    let db = Connection::open_in_memory()?;
    db.execute_batch("CREATE TABLE preferences(name TEXT PRIMARY KEY, value TEXT NOT NULL);")?;
    Ok(db)
}

#[test]
fn linked_endpoint_is_a_single_bounded_edit_and_roundtrips_across_old_assistants() -> Result<()> {
    let db = database()?;
    let mut fan = hot_fixture(false);
    let caps = fan.caps.clone().unwrap();
    let mut editor = Editor::new(&fan).unwrap();
    editor.drafts[Balanced].points[3].1 = 99;
    let page = editor.page(&fan, &caps);
    assert!(page.valid_layout());
    let field = page.field("curve").unwrap();
    for bad in ["3,95,80", "4,94,80", "4,96,81", "4,95,101", "4,95,79"] {
        assert!(!field.preview_checked(bad));
        assert!(editor.changed(field, bad, &caps).is_none());
    }
    let mut new = editor.changed(field, "4,95,82", &caps).unwrap();
    assert_eq!(new.points[3], (90, 82));
    assert_eq!(new.hot, Some(82));
    let before = editor.changed(field, "1,92,100", &caps).unwrap();
    assert_eq!(before.points[3], (94, 100));
    assert_eq!(before.hot, Some(100));
    fan.listen_at(Balanced, new, Some(16), now_ms().unwrap());
    assert_eq!(fan.audition.as_ref().unwrap().curve, new);
    fan.save(&db, Balanced, Some(new))?;
    assert!(fan.audition.is_none());
    let row = db::preference::<serde_json::Value>(&db, KEY)?.unwrap();
    assert!(row["profiles"]["balanced"].get("hot").is_none());
    let mut old = fixture().caps.unwrap();
    old.hot = false;
    old.linked = false;
    old.stop = false;
    old.boost = false;
    for &p in Profile::ALL {
        old.defaults[p].stop = false;
    }
    let projection = fan.saved.resolve(&old).unwrap();
    assert_eq!(projection[Balanced].hot, None);
    assert!(old.allows(Balanced, &projection[Balanced]));
    let mut draft = projection[Balanced];
    draft.up = 2;
    fan.saved.commit(&db, Balanced, Some(draft), &old)?;
    new.up = 2;
    assert_eq!(
        Saved::read(&db, false)?.resolve(&caps).unwrap()[Balanced],
        new
    );
    editor.drafts = projection;
    editor.drafts[Balanced].up = 2;
    assert!(!editor.rebase(projection, fan.saved.resolve(&caps).unwrap(), &caps));
    assert_eq!(editor.drafts[Balanced], new);
    // A legacy lease can still edit X beyond the new endpoint. Saving
    // that edit must not invalidate the whole group on upgrade.
    draft.points[3] = (96, 100);
    fan.saved.commit(&db, Balanced, Some(draft), &old)?;
    let upgraded = Saved::read(&db, false)?.resolve(&caps).unwrap();
    assert_eq!(upgraded[Balanced].points[3], (94, 100));
    assert_eq!(upgraded[Balanced].hot, Some(100));
    assert_eq!(
        fan.saved.resolve(&old).unwrap()[Balanced].points[3],
        (96, 100)
    );
    assert_eq!(upgraded[Eco], caps.defaults[Eco]);
    fan.save(&db, Balanced, None)?;
    assert_eq!(fan.baseline().unwrap(), caps.defaults);
    Ok(())
}

#[test]
fn four_point_overrides_are_projected_in_memory_and_not_rewritten_on_load() -> Result<()> {
    let db = database()?;
    let mut prior = fixture();
    let mut old = prior.baseline().unwrap()[Eco];
    old.stop = false;
    old.points = [(96, 5), (97, 10), (98, 15), (100, 20)];
    old.boost.duration_ms = 200;
    prior.save(&db, Eco, Some(old))?;
    let snapshot = Saved::read(&db, false)?;
    let mut current = hot_fixture(false);
    current.saved = snapshot.clone();
    let actual = current.baseline().unwrap()[Eco];
    assert_eq!(actual.hot, Some(100));
    assert_eq!(actual.points, [(91, 5), (92, 10), (93, 15), (94, 20)]);
    assert_eq!(actual.boost, old.boost);
    assert_eq!(snapshot, Saved::read(&db, false)?);
    current.save(&db, Balanced, Some(current.baseline().unwrap()[Balanced]))?;
    assert_eq!(Saved::read(&db, false)?.curve(Eco), Some(old));
    Ok(())
}

#[test]
fn pocket_has_only_the_editable_endpoint_and_isolated_per_board_storage() -> Result<()> {
    let db = database()?;
    let mut odin = hot_fixture(false);
    odin.save(&db, Eco, Some(odin.baseline().unwrap()[Eco]))?;
    let mut fan = hot_fixture(true);
    assert_eq!(fan.saved, Saved::read(&db, true)?);
    let caps = fan.caps.clone().unwrap();
    let editor = Editor::new(&fan).unwrap();
    let page = editor.page(&fan, &caps);
    assert!(page.valid_layout());
    for key in ["stop", "gap", "boost", "strength", "duration", "up", "down"] {
        assert!(page.field(key).is_none());
    }
    let field = page.field("curve").unwrap();
    for bad in ["0,44,13", "1,53,22", "7,90,80", "8,94,100", "8,95,79"] {
        assert!(editor.changed(field, bad, &caps).is_none());
    }
    let low = editor.changed(field, "8,95,80", &caps).unwrap();
    assert_eq!(low.hot, Some(80));
    assert!(!low.stop);
    let wire = serde_json::to_value(low)?;
    assert_eq!(wire, json!({"hot":80,"h":0,"stop":false,"up":1,"down":1}));
    fan.save(&db, Balanced, Some(low))?;
    let mut high = low;
    high.hot = Some(95);
    fan.save(&db, Performance, Some(high))?;
    let stored = Saved::read(&db, true)?;
    assert_eq!(stored.resolve(&caps).unwrap()[Balanced], low);
    assert_eq!(stored.resolve(&caps).unwrap()[Performance], high);
    fan.save(&db, Balanced, None)?;
    assert_eq!(fan.baseline().unwrap()[Balanced].hot, Some(100));
    assert_eq!(fan.baseline().unwrap()[Performance], high);
    assert_eq!(Saved::read(&db, false)?, odin.saved);
    fan.disconnect(false);
    fan.hello = true;
    let request = fan.next(0, false).unwrap();
    let mut reply = ack(request.ticket, 48, 1);
    reply.state.as_mut().unwrap().caps = odin.caps;
    assert!(fan.receive(reply));
    assert!(!fan.connected());
    assert!(fan.next(10, false).is_none());
    Ok(())
}

#[test]
fn only_the_selected_override_is_written_and_newer_or_failed_writes_are_preserved() -> Result<()> {
    let db = database()?;
    let mut fan = fixture();
    let mut c = fan.baseline().unwrap()[Eco];
    c.up = 2;
    fan.save(&db, Eco, Some(c))?;
    let stored = db::preference::<serde_json::Value>(&db, KEY)?.unwrap();
    assert_eq!(
        stored,
        json!({"version":1,"revision":1,"profiles":{"eco":fan.caps.as_ref().unwrap().legacy(Eco,c)}})
    );
    let mut stale = fixture();
    assert!(stale.save(&db, Balanced, Some(c)).is_err());
    assert_eq!(stale.saved.revision, 0);
    fan.save(&db, Performance, Some(c))?;
    fan.save(&db, Eco, None)?;
    assert_eq!(fan.baseline().unwrap()[Performance], c);
    assert_eq!(fan.baseline().unwrap()[Eco].up, 1);
    let before = fan.saved.clone();
    db.execute_batch("PRAGMA query_only=ON")?;
    assert!(fan.save(&db, Performance, None).is_err());
    assert_eq!(fan.saved, before);
    db.execute_batch("PRAGMA query_only=OFF")?;
    let unknown = json!({"version":2,"revision":5,"profiles":{}});
    db::set(&db, KEY, &unknown)?;
    let unsupported = db::preference::<Saved>(&db, KEY)?.unwrap();
    assert!(unsupported.resolve(fan.caps.as_ref().unwrap()).is_none());
    assert!(fan.save(&db, Balanced, Some(c)).is_err());
    assert_eq!(
        db::preference::<serde_json::Value>(&db, KEY)?,
        Some(unknown)
    );
    Ok(())
}

#[test]
fn saved_boost_survives_legacy_edits_and_profiles_restore_independently() -> Result<()> {
    let db = database()?;
    let mut fan = fixture();
    let defaults = fan.baseline().unwrap();
    let caps = fan.caps.clone().unwrap();
    let mut eco = defaults[Eco];
    eco.boost.strength = 75;
    eco.boost.duration_ms = 200;
    let mut fast = defaults[Performance];
    fast.stop = false;
    fast.boost = Boost {
        enabled: false,
        strength: 90,
        duration_ms: 3000,
    };
    fan.save(&db, Eco, Some(eco))?;
    fan.save(&db, Performance, Some(fast))?;
    // A core with strict v1 decoding can still read and rewrite the main row.
    let mut main = db::preference::<serde_json::Value>(&db, KEY)?.unwrap();
    assert_eq!(
        main["profiles"]["eco"],
        json!(caps.legacy(Eco, defaults[Eco]))
    );
    assert_eq!(main["profiles"]["performance"]["stop"], false);
    assert!(main["profiles"]["performance"].get("boost").is_none());
    main["profiles"]["balanced"] = json!(caps.legacy(Balanced, defaults[Balanced]));
    main["profiles"]["balanced"]["up"] = 2.into();
    main["revision"] = 3.into();
    db::set(&db, KEY, &main)?;
    assert!(fan.save(&db, Eco, None).is_err());
    fan.saved = Saved::read(&db, false)?;
    let actual = fan.baseline().unwrap();
    assert_eq!(actual[Eco], eco);
    assert_eq!(actual[Performance], fast);
    assert_eq!(actual[Balanced].up, 2);
    assert!(actual[Balanced].boost.is_default());
    fan.save(&db, Performance, None)?;
    assert_eq!(fan.baseline().unwrap()[Performance], defaults[Performance]);
    assert_eq!(
        db::preference::<serde_json::Value>(&db, EXTENDED_KEY)?.unwrap(),
        json!({"original":{"eco":eco},"projected":{"eco":caps.legacy(Eco,eco)}})
    );
    let mut stale = fan.saved.clone();
    main = db::preference::<serde_json::Value>(&db, KEY)?.unwrap();
    let mut other = fan.saved.extended.clone();
    other.original.eco = Some(fast);
    db::set(&db, EXTENDED_KEY, &other)?;
    assert!(stale
        .commit(&db, Eco, None, fan.caps.as_ref().unwrap())
        .is_err());
    assert_eq!(
        db::preference::<serde_json::Value>(&db, KEY)?.unwrap(),
        main
    );
    // An old core restoring Eco leaves a stale extension, never a new override.
    main["profiles"].as_object_mut().unwrap().remove("eco");
    main["revision"] = 5.into();
    db::set(&db, KEY, &main)?;
    fan.saved = Saved::read(&db, false)?;
    assert_eq!(fan.baseline().unwrap()[Eco], defaults[Eco]);
    main["profiles"]["eco"] = json!(caps.legacy(Eco, eco));
    main["profiles"]["eco"]["up"] = 2.into();
    main["revision"] = 6.into();
    db::set(&db, KEY, &main)?;
    fan.saved = Saved::read(&db, false)?;
    assert!(fan.baseline().unwrap()[Eco].boost.is_default());
    assert!(!fan.baseline().unwrap()[Eco].stop);
    fan.save(&db, Balanced, None)?;
    assert!(db::preference::<serde_json::Value>(&db, EXTENDED_KEY)?.is_none());
    fan.save(&db, Eco, None)?;
    assert_eq!(fan.baseline().unwrap(), defaults);
    Ok(())
}

#[test]
fn legacy_lease_projects_only_unsupported_fields_and_reconnect_restores_them() -> Result<()> {
    let db = database()?;
    let mut fan = fixture();
    let current = fan.caps.clone().unwrap();
    let mut old = current.clone();
    old.boost = false;
    old.linked = false;
    old.stop = false;
    for &p in Profile::ALL {
        old.defaults[p].stop = false;
    }
    let mut c = current.defaults[Balanced];
    c.boost.strength = 95;
    c.boost.duration_ms = 1600;
    c.down = 2;
    fan.save(&db, Balanced, Some(c))?;
    let mut other = current.defaults[Performance];
    other.stop = false;
    other.up = 0;
    fan.save(&db, Performance, Some(other))?;
    let reconnect = |fan: &mut Controller, caps, lease| {
        fan.disconnect(false);
        fan.hello = true;
        let hello = fan.next(0, false).unwrap();
        let mut reply = ack(hello.ticket, lease, 1);
        reply.state.as_mut().unwrap().caps = Some(caps);
        assert!(fan.receive(reply));
        assert!(!fan.incompatible());
        let Action::Apply { profiles, .. } = fan.next(1, false).unwrap().action else {
            panic!()
        };
        profiles
    };
    let projected = reconnect(&mut fan, old, 28);
    assert_eq!(projected[Performance], other);
    assert!(!projected[Balanced].stop);
    assert_eq!(projected[Balanced].down, 2);
    assert!(projected[Balanced].boost.is_default());
    let mut editor = Editor::new(&fan).unwrap();
    let page = editor.page(&fan, fan.caps.as_ref().unwrap());
    for key in ["stop", "boost", "strength", "duration"] {
        assert!(page.field(key).unwrap().disabled);
    }
    editor.drafts[Balanced].up = 2;
    let mut edit = projected[Balanced];
    edit.up = 2;
    fan.save(&db, Balanced, Some(edit))?;
    assert_eq!(fan.saved, Saved::read(&db, false)?);
    c.up = 2;
    let active = reconnect(&mut fan, current, 29);
    assert_eq!(active[Performance], other);
    assert_eq!(active[Balanced], c);
    assert!(active[Eco].stop);
    assert!(!editor.rebase(projected, active, fan.caps.as_ref().unwrap()));
    assert_eq!(editor.drafts[Balanced], c);
    fan.save(&db, Balanced, Some(editor.drafts[Balanced]))?;
    assert_eq!(Saved::read(&db, false)?.curve(Balanced), Some(c));
    Ok(())
}

#[test]
fn linked_edits_project_once_and_keep_the_saved_request_across_legacy_leases() -> Result<()> {
    let db = database()?;
    let mut fan = fixture();
    let caps = fan.caps.clone().unwrap();
    let mut editor = Editor::new(&fan).unwrap();
    let p = Balanced;
    let page = editor.page(&fan, &caps);
    let field = page.field("curve").unwrap();
    for (value, expected) in [
        ("3,23,0", [(20, 0), (21, 0), (22, 0), (23, 0)]),
        ("1,98,100", [(43, 16), (98, 100), (99, 100), (100, 100)]),
        ("2,78,5", [(43, 5), (65, 5), (78, 5), (92, 100)]),
        ("0,48,100", [(48, 100), (65, 100), (77, 100), (92, 100)]),
        ("1,65,26", editor.drafts[p].points),
    ] {
        assert!(field.preview_checked(value));
        assert_eq!(
            editor.changed(field, value, &caps).unwrap().points,
            expected
        );
    }
    let changed = editor.changed(field, "3,23,0", &caps).unwrap();
    assert!(editor.changed(field, "3,22,0", &caps).is_none());
    fan.save(&db, p, Some(changed))?;
    let Action::Apply { profiles, .. } = fan.next(0, false).unwrap().action else {
        panic!()
    };
    assert_eq!(profiles[p], changed);
    let stored = Saved::read(&db, false)?;
    let mut old = caps.clone();
    old.stop = false;
    old.linked = false;
    old.boost = false;
    for &profile in Profile::ALL {
        old.defaults[profile].stop = false;
    }
    let projected = stored.resolve(&old).unwrap();
    assert_eq!(
        projected[p].points,
        [(30, 16), (33, 16), (36, 16), (39, 16)]
    );
    assert_eq!(stored.profiles.value(p), Some(projected[p]));
    assert!(!projected[p].stop);
    let mut legacy_edit = projected[p];
    legacy_edit.down = 0;
    fan.saved.commit(&db, p, Some(legacy_edit), &old)?;
    let active = Saved::read(&db, false)?.resolve(&caps).unwrap();
    assert_eq!(active[p].points, changed.points);
    assert!(active[p].stop);
    assert_eq!(active[p].down, 0);
    editor.drafts = projected;
    editor.drafts[p].up = 0;
    assert!(!editor.rebase(projected, active, &caps));
    assert_eq!(editor.drafts[p].points, changed.points);
    assert_eq!(editor.drafts[p].up, 0);
    Ok(())
}

#[test]
fn enabling_stop_repositions_only_the_first_point_and_allows_the_full_graph_again() {
    let fan = fixture();
    let caps = fan.caps.as_ref().unwrap();
    let mut editor = Editor::new(&fan).unwrap();
    for h in 0..=5 {
        let c = &mut editor.drafts[Balanced];
        c.stop = false;
        c.h = h;
        c.points = [(97, 0), (98, 0), (99, 0), (100, 0)];
        let page = editor.page(&fan, caps);
        assert!(page.valid_layout());
        assert!(page.field("gap").unwrap().disabled);
        let updated = editor
            .changed(page.field("stop").unwrap(), "true", caps)
            .unwrap();
        assert_eq!(updated.points, [(51 - h, 0), (98, 0), (99, 0), (100, 0)]);
        editor.drafts[Balanced] = updated;
        let page = editor.page(&fan, caps);
        assert!(page.valid_layout());
        assert_eq!(page.field("gap").unwrap().disabled, h == 0);
        assert!(!page.field("curve").unwrap().preview_checked("0,97,0"));
        editor.drafts[Balanced] = editor
            .changed(page.field("stop").unwrap(), "false", caps)
            .unwrap();
        assert!(editor
            .page(&fan, caps)
            .field("curve")
            .unwrap()
            .preview_checked("0,97,0"));
    }
}

#[test]
fn boost_strength_is_a_deferred_percentage_and_preserved_when_disabled() {
    let fan = fixture();
    let caps = fan.caps.as_ref().unwrap();
    let mut editor = Editor::new(&fan).unwrap();
    editor.drafts[Balanced].stop = false;
    let page = editor.page(&fan, caps);
    let strength = page.field("strength").unwrap();
    assert!(strength.preview_checked("20"));
    assert!(strength.preview_checked("100"));
    assert!(!strength.preview_checked("21"));
    assert!(!strength.preview_checked("15"));
    editor.drafts[Balanced] = editor.changed(strength, "75", caps).unwrap();
    let duration = page.field("duration").unwrap();
    assert!(duration.preview_checked("200"));
    assert!(duration.preview_checked("3000"));
    for value in ["100", "250", "3001", "1.5"] {
        assert!(!duration.preview_checked(value));
    }
    editor.drafts[Balanced] = editor.changed(duration, "700", caps).unwrap();
    editor.drafts[Balanced] = editor
        .changed(page.field("boost").unwrap(), "false", caps)
        .unwrap();
    let page = editor.page(&fan, caps);
    assert!(!page.field("strength").unwrap().preview_checked("50"));
    assert_eq!(editor.drafts[Balanced].boost.strength, 75);
    assert_eq!(editor.drafts[Balanced].boost.duration_ms, 700);
    assert!(!page.field("duration").unwrap().preview_checked("200"));
    assert!(page.field("boost").unwrap().checked("true"));
    assert!(page.field("fan.save").unwrap().checked(""));
}

#[test]
fn power_entry_and_permit_cover_only_managed_profiles_and_atomic_edits() {
    assert!(Controller::default().entry().is_none());
    let mut fan = fixture();
    let mut editor = Editor::new(&fan).unwrap();
    assert_eq!(editor.profile, Balanced);
    let mut pages = Pages::default();
    pages.stacks.insert(SETTINGS, vec![View::FanCurve]);
    let page = pages.grant(
        SETTINGS,
        View::FanCurve,
        editor.page(&fan, fan.caps.as_ref().unwrap()),
    );
    assert!(page.valid_layout());
    assert!(page.accepts(page.revision, "curve", "0,48,16"));
    for v in ["0,49,16", "1,20,26", "2,77,101", "3,101,99", "4,60,90", ""] {
        assert!(!page.accepts(page.revision, "curve", v));
    }
    assert!(page.field("preview_input").unwrap().preview_checked("17"));
    assert!(!page.accepts(page.revision, "preview_input", "17"));
    assert!(!page.accepts(page.revision, "fan.save", ""));
    editor.drafts[Balanced].h = 5;
    editor.profile = Performance;
    pages.permits.remove(&SETTINGS);
    let updated = pages.grant(
        SETTINGS,
        View::FanCurve,
        editor.page(&fan, fan.caps.as_ref().unwrap()),
    );
    assert!(updated.steps[1].contains('*'));
    assert!(pages
        .authorize(SETTINGS, page.revision, "gap", "1")
        .is_none());
    assert!(pages
        .authorize(SETTINGS, updated.revision, "gap", "1")
        .is_some());
    assert!(!View::FanCurve.accepts_data_host(Role::Shell));
    editor.dialog = Some(Dialog::Discard);
    let dialog = editor.page(&fan, fan.caps.as_ref().unwrap());
    assert_eq!(dialog.cursor, "cancel");
    assert!(dialog.note.contains("均衡"));
    assert!(!dialog.accepts(dialog.revision, "step-0", ""));
    fan.disconnect(false);
    assert!(fan.entry().unwrap().disabled);
    editor.dialog = None;
    let disconnected = editor.page(&fan, fan.caps.as_ref().unwrap());
    assert!(disconnected.field("fan.retry").unwrap().checked(""));
    assert!(disconnected.field("preview_input").unwrap().disabled);
}

fn ack(ticket: u64, lease: u64, epoch: u64) -> Reply {
    let state: State = serde_json::from_value(json!({"ok":true,"v":1,"lease":lease,"seq":ticket,
        "status":{"profile":"balanced","accepted":0,"applied":0,"temp_mc":42000,"pwm":48,
        "target":104,"preview":"eco","reason":"preview","epoch":epoch}}))
    .unwrap();
    Reply {
        ticket,
        state: Ok(state),
    }
}

#[test]
fn coalescing_revoke_and_reconnect_never_replay_auditions() {
    let mut fan = fixture();
    let curve = fan.baseline().unwrap()[Eco];
    let now = now_ms().unwrap();
    fan.listen_at(Eco, curve, Some(12), now);
    let first = fan.next(now, true).unwrap();
    assert!(matches!(
        first.action,
        Action::Preview {
            step: 12,
            epoch: 2,
            ..
        }
    ));
    for step in 0..=17 {
        fan.listen(Eco, curve, Some(step));
    }
    assert!(fan.next(now, true).is_none());
    assert!(!fan.receive(ack(first.ticket + 1, 27, 2)));
    assert!(fan.revoke());
    assert!(fan.receive(ack(first.ticket, 27, 2)));
    assert_eq!(fan.next(now, true).unwrap().action, Action::Cancel);
    let stale = fan.waiting.unwrap();
    assert!(fan.receive(ack(stale.ticket, 55, 3)));
    assert!(!fan.connected());
    assert!(fan.audition.is_none());
    assert_eq!(fan.next(now + 10_000, false).unwrap().action, Action::Hello);
}

#[test]
fn same_tick_end_and_first_new_tab_input_survive_old_cancel() {
    let mut fan = fixture();
    let c = fan.baseline().unwrap()[Eco];
    fan.listen_at(Eco, c, Some(12), 500);
    let first = fan.next(500, true).unwrap();
    fan.listen_at(Eco, c, Some(17), 500);
    assert!(fan.receive(ack(first.ticket, 27, 2)));
    assert!(fan.next(500, true).is_none());
    assert_eq!(fan.ticket, first.ticket);
    let last = fan.next(501, true).unwrap();
    assert!(matches!(
        last.action,
        Action::Preview {
            at_ms: 501,
            step: 17,
            ..
        }
    ));
    assert!(fan.revoke());
    assert!(fan.receive(ack(last.ticket, 27, 2)));
    let cancel = fan.next(501, true).unwrap();
    assert_eq!(cancel.action, Action::Cancel);
    fan.listen_at(Performance, c, Some(0), 501);
    assert!(fan.next(502, true).is_none());
    let mut cancelled = ack(cancel.ticket, 27, 3);
    cancelled.state.as_mut().unwrap().status.preview = None;
    assert!(fan.receive(cancelled));
    let new = fan.next(502, true).unwrap();
    assert!(matches!(
        new.action,
        Action::Preview {
            profile: Performance,
            at_ms: 502,
            epoch: 3,
            step: 0,
            ..
        }
    ));
    fan.revoke();
    assert!(fan.receive(ack(new.ticket, 27, 3)));
    let cancel = fan.next(503, true).unwrap();
    fan.listen_at(Eco, c, Some(4), 503);
    fan.revoke();
    assert!(fan.receive(ack(cancel.ticket, 27, 4)));
    assert!(fan.next(504, true).is_none());
}

#[test]
fn refusal_requires_explicit_retry_and_bad_preferences_remain_protected() -> Result<()> {
    let db = database()?;
    let mut fan = Controller {
        enabled: true,
        ..Default::default()
    };
    for reason in [Failure::Incompatible, Failure::Unsupported] {
        fan.hello = true;
        let hello = fan.next(0, false).unwrap();
        assert!(fan.receive(Reply {
            ticket: hello.ticket,
            state: Err(reason)
        }));
        assert_eq!(fan.failure, Some(reason));
        assert!(fan.next(u64::MAX, true).is_none());
    }
    for unknown in [true, false] {
        if unknown {
            fan.saved.version = 9;
            fan.saved.revision = 43;
        } else {
            fan.saved = Saved::default();
            fan.compatibility = Compatibility::Unreadable;
        }
        for lease in 1..=2 {
            fan.disconnect(false);
            fan.hello = true;
            let ticket = fan.next(0, false).unwrap().ticket;
            let mut response = ack(ticket, lease, 1);
            response.state.as_mut().unwrap().caps = fixture().caps;
            assert!(fan.receive(response));
            assert!(fan.incompatible());
            assert!(matches!(
                fan.next(0, false).unwrap().action,
                Action::Apply { rev: 0, .. }
            ));
            assert!(fan.save(&db, Performance, None).is_err());
            if unknown {
                assert_eq!(fan.saved.revision, 43);
            }
        }
    }
    Ok(())
}

#[test]
fn first_hello_retries_without_an_open_editor_and_rejects_late_replies() {
    let mut fan = Controller {
        enabled: true,
        hello: true,
        ..Default::default()
    };
    let first = fan.next(0, false).unwrap();
    assert!(fan.receive(Reply {
        ticket: first.ticket,
        state: Err(Failure::Unavailable)
    }));
    let due = fan.retry.unwrap();
    assert!(fan.next(due - 1, false).is_none());
    let second = fan.next(due, false).unwrap();
    assert!(!fan.receive(ack(first.ticket, 1, 1)));
    let mut reply = ack(second.ticket, 2, 1);
    reply.state.as_mut().unwrap().caps = fixture().caps;
    assert!(fan.receive(reply));
    assert!(fan.connected() && fan.retry.is_none());
    assert!(matches!(
        fan.next(due, false).unwrap().action,
        Action::Apply { rev: 0, .. }
    ));
}

#[test]
fn incompatible_lease_keeps_the_original_and_recovers_without_reading_the_db() -> Result<()> {
    let mut fan = fixture();
    let db = database()?;
    let supported = fan.caps.clone().unwrap();
    let mut curve = supported.defaults[Performance];
    curve.up = (curve.up + 1) % 3;
    fan.save(&db, Performance, Some(curve))?;
    let mut limited = supported.clone();
    limited.linked = false;
    limited.guards[Performance][0] = (77, 104);
    limited.defaults[Performance].points[2] = (77, 41);
    for (caps, lease, revision) in [(limited, 28, 0), (supported, 29, 1)] {
        fan.disconnect(false);
        fan.hello = true;
        let hello = fan.next(0, false).unwrap();
        let mut greeting = ack(hello.ticket, lease, 1);
        greeting.state.as_mut().unwrap().caps = Some(caps);
        assert!(fan.receive(greeting));
        let req = fan.next(0, false).unwrap();
        let Action::Apply { profiles, rev } = req.action else {
            panic!()
        };
        assert_eq!(rev, revision);
        assert_eq!(fan.saved, Saved::read(&db, false)?);
        if rev == 1 {
            assert_eq!(profiles[Performance], curve);
        }
        let mut answer = ack(req.ticket, lease, 2);
        let status = &mut answer.state.as_mut().unwrap().status;
        status.accepted = Some(rev);
        status.applied = Some(rev);
        status.preview = None;
        assert!(fan.receive(answer));
        assert!(fan.applied());
        assert!(fan.next(u64::MAX, false).is_none());
    }
    Ok(())
}

#[test]
fn idle_disconnect_retries_are_bounded_and_never_restore_preview() {
    let mut fan = fixture();
    let c = fan.baseline().unwrap()[Eco];
    fan.listen_at(Eco, c, Some(8), 500);
    fan.disconnect(true);
    for attempt in 1..=4 {
        let due = fan.retry.unwrap();
        assert_eq!(fan.attempts, attempt);
        assert!(fan.next(due - 1, false).is_none());
        let hello = fan.next(due, false).unwrap();
        assert_eq!(hello.action, Action::Hello);
        assert!(fan.receive(Reply {
            ticket: hello.ticket,
            state: Err(Failure::Unavailable)
        }));
        assert!(fan.audition.is_none());
    }
    assert!(fan.retry.is_none());
}

#[test]
fn renew_does_not_extend_user_activity_and_profile_epoch_resets_preview() {
    let mut fan = fixture();
    let mut editor = Editor::new(&fan).unwrap();
    editor.profile = Eco;
    let curve = editor.drafts[Eco];
    fan.listen(Eco, curve, Some(17));
    let start = fan.audition.as_ref().unwrap().at_ms;
    let first = fan.next(start, true).unwrap();
    assert!(fan.receive(ack(first.ticket, 27, 2)));
    let feedback = fan.feedback(&editor, 3, false);
    assert_eq!(feedback.active, Some(Balanced as usize));
    assert_eq!(feedback.marker, Some((100, 41)));
    assert!(fan.next(start + 699, true).is_none());
    let renew = fan.next(start + 700, true).unwrap();
    assert_eq!(renew.action, Action::Renew { epoch: 2 });
    assert_eq!(fan.audition.as_ref().unwrap().at_ms, start);
    assert!(fan.receive(ack(renew.ticket, 27, 3)));
    assert!(fan.audition.is_none());
    assert_eq!(fan.next(start + 800, true).unwrap().action, Action::Cancel);
}

#[test]
fn filtered_readout_and_marker_do_not_round_up_to_the_thermal_endpoint() {
    let mut fan = hot_fixture(true);
    let editor = Editor::new(&fan).unwrap();
    for (mc, degree, label) in [
        (94_900, 94, "滤波 94.9°C"),
        (94_999, 94, "滤波 94.9°C"),
        (95_000, 95, "滤波 95.0°C"),
        (95_100, 95, "滤波 95.1°C"),
    ] {
        let status = fan.status.as_mut().unwrap();
        status.temp_mc = Some(mc);
        // A real hotspot can trigger even before the filtered mean catches up.
        status.reason = Reason::Hot;
        let state = fan.feedback(&editor, 1, false);
        assert_eq!(state.marker.unwrap().0, degree);
        assert!(state.text.contains(label));
        assert!(state.text.contains("高温保护"));
    }
    fan.status.as_mut().unwrap().temp_mc = None;
    let state = fan.feedback(&editor, 1, false);
    assert!(state.text.contains("滤波 —"));
    assert!(state.marker.is_none());
}

#[test]
fn accepted_is_not_applied_and_feedback_tracks_the_actual_profile() {
    let mut fan = fixture();
    let mut editor = Editor::new(&fan).unwrap();
    editor.saved = Some((Balanced, 0));
    fan.status.as_mut().unwrap().applied = None;
    assert!(fan.feedback(&editor, 1, false).text.contains("等待应用"));
    fan.status = Some(status());
    assert!(fan
        .feedback(&editor, 1, false)
        .text
        .contains("已保存并应用"));
    editor.saved = Some((Balanced, 42));
    assert!(!fan.feedback(&editor, 1, false).text.contains("已保存"));
    editor.saved = Some((Balanced, 0));
    fan.status.as_mut().unwrap().profile = Some(Performance);
    assert!(fan
        .feedback(&editor, 1, false)
        .text
        .contains("切到均衡时生效"));
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn sidebar_actor_fan_page_rejects_old_edits_and_revokes_on_apply() -> Result<()> {
    use crate::focus::{Scene, Target};
    ensure!(enabled("WD_ISOLATED"), "isolated checks only");
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
    let (power, commands) = mpsc::channel();
    core.services.power = power;
    core.focus.current = Some(Scene {
        base: Target::ui(SETTINGS, 1, SETTINGS.task().into()),
        layer: None,
    });
    core.focus.confirmed = true;
    core.control.fan = fixture();
    core.navigate_settings(View::System(SettingsCategory::Power), SettingsMove::Open)?;
    let rev = |core: &Core| core.pages.permits[&SETTINGS].wire.revision;
    let apply = |core: &mut Core, key: &str, value: &str| {
        core.field(SETTINGS, rev(core), key, value.into())
    };
    apply(&mut core, "fan.curve", "")?;
    assert_eq!(core.pages.view(SETTINGS), Some(View::FanCurve));
    let perf::Command::Fan(read) = commands.try_recv()? else {
        panic!("missing entry read")
    };
    assert_eq!(read.action, Action::Status);
    core.fan_reply(ack(read.ticket, 27, 2))?;
    let initial = rev(&core);
    let generation = core.pages.permits[&SETTINGS]
        .wire
        .field("gap")
        .unwrap()
        .control_generation;
    core.adjust_range(SETTINGS, initial, generation, "gap", "2".into())?;
    assert_eq!(rev(&core), initial);
    core.fan_preview(initial, 1, "preview_input", "12", PreviewPhase::End);
    let perf::Command::Fan(preview) = commands.try_recv()? else {
        panic!("missing preview")
    };
    assert!(matches!(
        preview.action,
        Action::Preview {
            profile: Balanced,
            step: 12,
            ..
        }
    ));
    assert!(!core.fan_has_edits());
    core.fan_preview(initial, 1, "preview_input", "17", PreviewPhase::Update);
    assert_eq!(core.control.fan.audition.as_ref().unwrap().step, 12);
    apply(&mut core, "curve", "0,44,16")?;
    assert!(core.fan_has_edits());
    assert_ne!(rev(&core), initial);
    apply(&mut core, "tab-next", "")?;
    assert_eq!(core.pages.fan.as_ref().unwrap().profile, Performance);
    core.field(SETTINGS, initial, "curve", "0,41,16".into())?;
    core.fan_preview(initial, 2, "preview_input", "17", PreviewPhase::Update);
    assert!(core.control.fan.audition.is_none());
    assert_eq!(
        core.pages.fan.as_ref().unwrap().drafts[Performance].points[0].0,
        43
    );
    core.fan_reply(ack(preview.ticket, 27, 2))?;
    let perf::Command::Fan(cancel) = commands.try_recv()? else {
        panic!("missing cancel")
    };
    assert_eq!(cancel.action, Action::Cancel);
    core.fan_reply(ack(cancel.ticket, 27, 3))?;
    thread::sleep(Duration::from_millis(2));
    apply(&mut core, "up", "2")?;
    let perf::Command::Fan(preview) = commands.try_recv()? else {
        panic!("missing parameter preview")
    };
    assert!(matches!(
        preview.action,
        Action::Preview {
            profile: Performance,
            step: 0,
            ..
        }
    ));
    apply(&mut core, "fan.save", "")?;
    assert_eq!(core.control.fan.saved.revision, 1);
    assert_eq!(core.control.fan.baseline().unwrap()[Performance].up, 2);
    assert_eq!(
        core.control.fan.baseline().unwrap()[Balanced].points[0].0,
        43
    );
    assert!(core.fan_has_edits());
    assert!(commands.try_recv().is_err());
    core.fan_reply(ack(preview.ticket, 27, 3))?;
    // One Apply cancels the audition without an intervening return to zero.
    let perf::Command::Fan(apply_req) = commands.try_recv()? else {
        panic!("missing policy")
    };
    assert!(matches!(apply_req.action, Action::Apply { rev: 1, .. }));
    core.fan_reply(Reply {
        ticket: apply_req.ticket,
        state: Err(Failure::Unavailable),
    })?;
    // The new helper rejects the previous override. Its default rev 0
    // acknowledgement cannot confirm the user's saved rev 1.
    let disk = db::preference::<Saved>(&core.db, KEY)?.unwrap();
    assert_eq!(
        core.pages.fan.as_ref().unwrap().saved,
        Some((Performance, 1))
    );
    core.retry_fan();
    let perf::Command::Fan(hello) = commands.try_recv()? else {
        panic!()
    };
    assert_eq!(hello.action, Action::Hello);
    let mut caps = core.control.fan.caps.clone().unwrap();
    caps.linked = false;
    caps.guards[Performance][0] = (77, 104);
    caps.defaults[Performance].points[2] = (77, 41);
    let mut reply = ack(hello.ticket, 28, 1);
    let state = reply.state.as_mut().unwrap();
    state.caps = Some(caps);
    state.status.profile = Some(Performance);
    state.status.preview = None;
    state.status.accepted = None;
    state.status.applied = None;
    core.fan_reply(reply)?;
    let perf::Command::Fan(defaults) = commands.try_recv()? else {
        panic!()
    };
    assert!(matches!(defaults.action, Action::Apply { rev: 0, .. }));
    let mut applied = ack(defaults.ticket, 28, 2);
    let state = applied.state.as_mut().unwrap();
    state.status.profile = Some(Performance);
    state.status.preview = None;
    state.status.reason = Reason::Normal;
    core.fan_reply(applied)?;
    let editor = core.pages.fan.as_ref().unwrap();
    assert!(core.control.fan.incompatible());
    assert_eq!(editor.saved, None);
    assert!(!core
        .control
        .fan
        .feedback(editor, rev(&core), false)
        .text
        .contains("已保存"));
    assert_eq!(db::preference::<Saved>(&core.db, KEY)?.unwrap(), disk);
    core.back(SETTINGS)?;
    assert_eq!(core.pages.permits[&SETTINGS].wire.id, "fan.leave");
    apply(&mut core, "cancel", "")?;
    assert!(core.fan_has_edits());
    apply(&mut core, "back", "")?;
    apply(&mut core, "fan.discard", "")?;
    core.settings_return(rev(&core), SettingsRoute::FanCurve.parent())?;
    assert!(core.pages.fan.is_none());
    assert_eq!(
        core.pages.view(SETTINGS),
        Some(View::System(SettingsCategory::Power))
    );
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn sidebar_actor_fan_revocation_discards_delayed_input_and_recovers_back() -> Result<()> {
    use crate::focus::{Scene, Target};
    ensure!(enabled("WD_ISOLATED"), "isolated checks only");
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
    let (power, commands) = mpsc::channel();
    core.services.power = power;
    core.focus.current = Some(Scene {
        base: Target::ui(SETTINGS, 1, SETTINGS.task().into()),
        layer: None,
    });
    core.focus.confirmed = true;
    core.control.fan = fixture();
    core.navigate_settings(View::System(SettingsCategory::Power), SettingsMove::Open)?;
    let rev = |core: &Core| core.pages.permits[&SETTINGS].wire.revision;
    core.open_fan()?;
    let perf::Command::Fan(read) = commands.try_recv()? else {
        panic!()
    };
    assert_eq!(core.pages.permits[&SETTINGS].wire.id, "fan.read");
    let mut latest = ack(read.ticket, 27, 2);
    latest.state.as_mut().unwrap().status.profile = Some(Eco);
    core.fan_reply(latest)?;
    assert_eq!(core.pages.fan.as_ref().unwrap().profile, Eco);
    let start = rev(&core);
    core.fan_preview(start, 1, "preview_input", "12", PreviewPhase::End);
    let perf::Command::Fan(listen) = commands.try_recv()? else {
        panic!()
    };
    let mut reply = ack(listen.ticket, 27, 2);
    reply.state.as_mut().unwrap().status.profile = Some(Eco);
    core.fan_reply(reply)?;
    core.control.fan.audition.as_mut().unwrap().at_ms = 0;
    core.fan_tick();
    assert_ne!(rev(&core), start);
    let perf::Command::Fan(cancel) = commands.try_recv()? else {
        panic!()
    };
    assert_eq!(cancel.action, Action::Cancel);
    core.fan_reply(ack(cancel.ticket, 27, 3))?;
    core.fan_preview(start, 2, "preview_input", "16", PreviewPhase::Update);
    core.field(SETTINGS, start, "curve", "0,44,16".into())?;
    assert!(!core.fan_has_edits());
    assert!(commands.try_recv().is_err());
    let current = rev(&core);
    let field = wdeck_protocol::Request {
        generation: core.focus.epoch,
        seq: 4,
        command: Command::Field {
            revision: current,
            key: "curve".into(),
            value: "0,44,16".into(),
        },
    };
    let receipt = core.fan_receipt(&field).unwrap();
    core.finish_fan_receipt(receipt);
    assert_ne!(rev(&core), current);
    assert!(!core.fan_has_edits());
    core.request_settings_back()?;
    let back = rev(&core);
    let command = wdeck_protocol::Request {
        generation: core.focus.epoch,
        seq: 5,
        command: Command::SettingsReturn {
            revision: back,
            target: SettingsRoute::FanCurve.parent(),
        },
    };
    let receipt = core.fan_receipt(&command).unwrap();
    core.finish_fan_receipt(receipt);
    assert!(core.pages.settings_back.is_none());
    core.settings_return(back, SettingsRoute::FanCurve.parent())?;
    assert_eq!(core.pages.view(SETTINGS), Some(View::FanCurve));
    thread::sleep(Duration::from_millis(2));
    core.field(SETTINGS, rev(&core), "stop", "false".into())?;
    let perf::Command::Fan(toggle) = commands.try_recv()? else {
        panic!()
    };
    assert!(matches!(toggle.action, Action::Preview { .. }));
    assert!(
        core.pages.permits[&SETTINGS]
            .wire
            .field("gap")
            .unwrap()
            .disabled
    );
    let current = rev(&core);
    core.fan_preview(current, 1, "", "", PreviewPhase::Cancel);
    assert_ne!(rev(&core), current);
    assert!(core.control.fan.audition.is_none());
    core.fan_reply(ack(toggle.ticket, 27, 3))?;
    let perf::Command::Fan(cancel) = commands.try_recv()? else {
        panic!()
    };
    assert_eq!(cancel.action, Action::Cancel);
    core.fan_closed(28)?;
    assert!(core.control.fan.connected());
    let prior = rev(&core);
    core.suspend_fan();
    assert!(!core.pages.permits.contains_key(&SETTINGS));
    assert!(core.fan_has_edits());
    core.resume_settings_page()?;
    assert_ne!(rev(&core), prior);
    assert_eq!(core.pages.fan.as_ref().unwrap().serial, 0);
    core.field(SETTINGS, prior, "up", "2".into())?;
    assert_eq!(core.pages.fan.as_ref().unwrap().drafts[Eco].up, 1);
    // A deep link must not bypass the suspended draft's new grant.
    for (generation, target) in [
        (21, View::System(SettingsCategory::Network)),
        (22, View::System(SettingsCategory::Display)),
        (23, View::Proxy),
    ] {
        let previous = rev(&core);
        core.suspend_fan();
        core.pages.begin_settings_frame(generation);
        core.enter_management_page(SETTINGS, target)?;
        assert!(core.pages.settings_projection_ready(generation));
        assert_eq!(core.pages.view(SETTINGS), Some(View::FanCurve));
        assert_ne!(rev(&core), previous);
        core.field(SETTINGS, previous, "up", "2".into())?;
        assert_eq!(core.pages.fan.as_ref().unwrap().drafts[Eco].up, 1);
        assert!(!core.pages.fan.as_ref().unwrap().drafts[Eco].stop);
        core.pages.finish_settings_frame(generation, true);
    }
    assert!(commands.try_recv().is_err());
    core.fan_closed(27)?;
    assert!(!core.control.fan.connected());
    assert!(core.control.fan.retry.is_some());
    assert!(core.fan_has_edits());
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn sidebar_actor_fan_simulation_tracks_availability_without_losing_drafts() -> Result<()> {
    use crate::focus::{Scene, Target};
    ensure!(enabled("WD_ISOLATED"), "isolated checks only");
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
    let (power, commands) = mpsc::channel();
    core.services.power = power;
    core.focus.current = Some(Scene {
        base: Target::ui(SETTINGS, 1, SETTINGS.task().into()),
        layer: None,
    });
    core.focus.confirmed = true;
    core.control.fan = fixture();
    core.navigate_settings(View::System(SettingsCategory::Power), SettingsMove::Open)?;
    core.open_fan()?;
    let rev = |core: &Core| core.pages.permits[&SETTINGS].wire.revision;
    let answer = |core: &mut Core, reason: Reason| -> Result<()> {
        let perf::Command::Fan(read) = commands.try_recv()? else {
            panic!()
        };
        assert_eq!(read.action, Action::Status);
        let mut response = ack(read.ticket, 27, 2);
        let status = &mut response.state.as_mut().unwrap().status;
        status.preview = None;
        status.reason = reason;
        core.fan_reply(response)
    };
    answer(&mut core, Reason::Normal)?;
    let normal = rev(&core);
    core.control.fan.poll = 0;
    core.fan_tick();
    answer(&mut core, Reason::Sensor)?;
    assert_ne!(rev(&core), normal);
    assert!(
        core.pages.permits[&SETTINGS]
            .wire
            .field("preview_input")
            .unwrap()
            .disabled
    );
    core.field(SETTINGS, rev(&core), "up", "2".into())?;
    assert!(core.fan_has_edits());
    let blocked = rev(&core);
    for reason in [Reason::Sensor, Reason::Power, Reason::Sleep, Reason::Fault] {
        core.control.fan.poll = 0;
        core.fan_tick();
        answer(&mut core, reason)?;
        assert_eq!(rev(&core), blocked);
        core.fan_preview(blocked, 1, "preview_input", "17", PreviewPhase::End);
        assert!(core.control.fan.audition.is_none());
        assert!(commands.try_recv().is_err());
    }
    core.control.fan.poll = 0;
    core.fan_tick();
    answer(&mut core, Reason::Normal)?;
    assert_ne!(rev(&core), blocked);
    assert!(core.pages.permits[&SETTINGS]
        .wire
        .field("preview_input")
        .unwrap()
        .preview_checked("17"));
    assert_eq!(core.pages.fan.as_ref().unwrap().drafts[Balanced].up, 2);
    core.fan_preview(blocked, 2, "preview_input", "17", PreviewPhase::End);
    core.field(SETTINGS, rev(&core), "down", "0".into())?;
    let perf::Command::Fan(listen) = commands.try_recv()? else {
        panic!()
    };
    assert!(matches!(listen.action, Action::Preview { step: 0, .. }));
    Ok(())
}
