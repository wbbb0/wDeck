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
        points: [(43, 16), (65, 26), (77, 38), (92, 100)],
        stop: true,
        h: 3,
        up: 1,
        down: 1,
    };
    let guards = vec![(77, 96), (80, 112), (84, 153), (90, 204), (96, 255)];
    let caps = Capabilities {
        board: "ayn,odin3".into(),
        stop: true,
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

fn database() -> Result<Connection> {
    let db = Connection::open_in_memory()?;
    db.execute_batch("CREATE TABLE preferences(name TEXT PRIMARY KEY, value TEXT NOT NULL);")?;
    Ok(db)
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
        json!({"version":1,"revision":1,"profiles":{"eco":c}})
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
    for v in ["0,49,16", "1,44,26", "2,77,37", "3,96,99", "4,60,90", ""] {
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
        state: Some(state),
    }
}

#[test]
fn coalescing_revoke_and_reconnect_never_replay_auditions() {
    let mut fan = fixture();
    let curve = fan.baseline().unwrap()[Eco];
    let now = now_ms().unwrap();
    fan.listen(Eco, curve, Some(12));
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
fn accepted_is_not_applied_and_feedback_tracks_the_actual_profile() {
    let mut fan = fixture();
    let mut editor = Editor::new(&fan).unwrap();
    editor.saved = Some(Balanced);
    fan.status.as_mut().unwrap().applied = None;
    assert!(fan.feedback(&editor, 1, false).text.contains("等待应用"));
    fan.status = Some(status());
    assert!(fan
        .feedback(&editor, 1, false)
        .text
        .contains("已保存并应用"));
    fan.status.as_mut().unwrap().profile = Some(Performance);
    assert!(fan
        .feedback(&editor, 1, false)
        .text
        .contains("切到均衡时生效"));
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn sidebar_actor_fan_page_rejects_old_edits_and_revokes_before_apply() -> Result<()> {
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
    let perf::Command::Fan(cancel) = commands.try_recv()? else {
        panic!("missing revocation")
    };
    assert_eq!(cancel.action, Action::Cancel);
    core.fan_reply(ack(cancel.ticket, 27, 4))?;
    let perf::Command::Fan(apply_req) = commands.try_recv()? else {
        panic!("missing policy")
    };
    assert!(matches!(apply_req.action, Action::Apply { rev: 1, .. }));
    core.fan_reply(Reply {
        ticket: apply_req.ticket,
        state: None,
    })?;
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
