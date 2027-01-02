use super::*;

fn state() -> State {
    State {
        settings: Some(Settings::default()),
        ..State::default()
    }
}

fn enter(state: &mut State, key: &str, value: &str) {
    let page = state.page();
    assert!(
        page.accepts(page.revision, key, value),
        "{key} on {}",
        page.id
    );
    assert!(state.act(key, value).unwrap().is_none());
}

fn save(state: &mut State, key: &str, value: &str) {
    let page = state.page();
    assert!(page.accepts(page.revision, key, value));
    let Some(Request::Save(change)) = state.act(key, value).unwrap() else {
        panic!("expected write")
    };
    assert_eq!(Some(&change.original), state.settings.as_ref());
    state.pending = Some(9);
    assert!(!state.page().accepts(0, key, value));
    assert_eq!(state.complete(8, Reply::Error("late")), Completion::Stale);
    assert_eq!(
        state.complete(9, Reply::Saved(change.next)),
        Completion::Current
    );
}

#[test]
fn closing_a_slow_save_drops_the_draft_and_approval_but_settles_its_ticket() {
    for mode in 0..3 {
        let mut current = state();
        enter(&mut current, "profiles", "");
        enter(&mut current, "add", "");
        enter(&mut current, "name", "Old instance");
        enter(&mut current, "host-address", "old.example");
        enter(&mut current, "port", "80");
        let Some(Request::Save(change)) = current.act("save", "").unwrap() else {
            panic!("expected a pending save")
        };
        current.pending = Some(7);
        current.release();
        current.release();
        assert!(!current.idle());
        assert!(!current.needs_load());
        assert!(current.page().field("host-address").is_none());
        assert!(current.settings.is_none());
        assert!(!current.exclusive());
        assert_eq!(current.complete(6, Reply::Error("late")), Completion::Stale);
        let reply = match mode {
            0 => Reply::Saved(change.next),
            1 => Reply::Confirm(change),
            _ => Reply::Error("保存失败"),
        };
        let Completion::Released(message) = current.complete(7, reply) else {
            panic!("a closed instance must not receive its old reply")
        };
        assert_eq!(message.is_some(), mode != 0);
        assert!(current.needs_load());
        assert!(current.settings.is_none() && !current.exclusive());
        assert!(current.page().field("yes").is_none());
        current.pending = Some(8);
        assert_eq!(
            current.complete(7, Reply::Error("stale")),
            Completion::Stale
        );
        assert_eq!(
            current.complete(8, Reply::Loaded(Settings::default(), Box::default())),
            Completion::Current
        );
        assert!(current.page().field("profiles").is_some());
        assert!(current.page().field("host-address").is_none());
    }
}

fn network() -> Network {
    Network {
        local: None,
        kind: Kind::Saved,
        uuid: "da56e6f9-3097-4da2-92d7-238c93120a21".into(),
        name: "Studio".into(),
        medium: "wifi".into(),
        bus: "test".into(),
        owner: ":1.7".into(),
        active: "/active".into(),
        path: "/profile".into(),
        binding: "revision".into(),
    }
}

#[test]
fn chooser_and_feature_toggles_are_independent_and_follow_ids() {
    let mut state = state();
    assert!(state.page().field("current").unwrap().disabled);
    state.facts.primary = Primary::Known(network());
    enter(&mut state, "profiles", "");
    for (name, url) in [("Z", "http://z.example:80"), ("A", "http://a.example:81")] {
        enter(&mut state, "add", "");
        enter(&mut state, "name", name);
        let (host, port) = url
            .strip_prefix("http://")
            .unwrap()
            .rsplit_once(':')
            .unwrap();
        enter(&mut state, "host-address", host);
        enter(&mut state, "port", port);
        save(&mut state, "save", "");
    }
    let key = state.page().cursor;
    let id = key.strip_prefix("profile.").unwrap().to_owned();
    assert_eq!(state.page().field(&key).unwrap().label, "A");
    assert_eq!(state.page().field(&key).unwrap().control, Control::Link);
    assert_eq!(state.page().field("add").unwrap().control, Control::Link);
    assert!(state.back());
    for (_, field, _) in ASSIGNMENTS {
        assert!(matches!(
            state.page().field(field).unwrap().control,
            Control::Toggle(false)
        ));
    }
    save(&mut state, "proxy.wdeck", "true");
    enter(&mut state, "current", "");
    save(&mut state, &format!("use.{id}"), "");
    assert!(state.back());
    assert_eq!(state.page().field("current").unwrap().value, "A");
    save(&mut state, "proxy.wdeck", "false");
    assert_eq!(state.page().field("current").unwrap().value, "A");
    enter(&mut state, "profiles", "");
    enter(&mut state, &key, "");
    enter(&mut state, "host-address", "zz.example");
    enter(&mut state, "port", "82");
    save(&mut state, "save", "");
    assert_eq!(state.page().cursor, key);
    enter(&mut state, &key, "");
    enter(&mut state, "delete", "");
    assert!(state.page().field("ref.0").is_some());
    enter(&mut state, "direct", "");
    enter(&mut state, "cancel", "");
    assert!(state.page().field("name").is_some());
    enter(&mut state, "delete", "");
    let alternate = state.settings.as_ref().unwrap().profiles()[0].id.clone();
    enter(&mut state, &format!("use.{alternate}"), "");
    save(&mut state, "yes", "");
    assert!(state.page().field(&key).is_none());
    assert_eq!(
        state
            .settings
            .as_ref()
            .unwrap()
            .selected_network(&NetworkKey::from(&network())),
        Some(alternate.as_str())
    );
}

#[test]
fn add_and_use_is_one_change_and_cancel_returns_to_selector() {
    let mut state = state();
    state.facts.primary = Primary::Known(network());
    assert_eq!(
        state.page().field("current").unwrap().control,
        Control::Menu
    );
    assert_eq!(
        state.page().field("profiles").unwrap().control,
        Control::Link
    );
    enter(&mut state, "current", "");
    assert_eq!(state.page().field("add").unwrap().control, Control::Link);
    assert_eq!(
        state.page().field("direct").unwrap().control,
        Control::Action
    );
    enter(&mut state, "add", "");
    assert_eq!(state.page().field("save").unwrap().label, "保存并使用");
    assert!(state.back());
    assert_eq!(state.panel, Panel::Choose);
    enter(&mut state, "add", "");
    enter(&mut state, "name", "Local");
    enter(&mut state, "host-address", "localhost");
    enter(&mut state, "port", "8080");
    save(&mut state, "save", "");
    let stored = state.settings.as_ref().unwrap();
    assert_eq!(
        stored.selected_network(&NetworkKey::from(&network())),
        Some(stored.profiles()[0].id.as_str())
    );
    assert!(!stored.managed(Scope::System));
    assert!(state.back());
    enter(&mut state, "bindings", "");
    enter(&mut state, "unlink.0", "");
    save(&mut state, "yes", "");
    assert!(state.settings.as_ref().unwrap().saved_bindings().is_empty());
}

#[test]
fn primary_aba_and_replaced_profile_do_not_reauthorize_a_selector() {
    use std::sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    };
    let source = Arc::new(AtomicU64::new(1));
    let mut target = Target {
        network: network(),
        primary: true,
        epoch: Some(Epoch::new(source.clone())),
    };
    let mut snapshot = wdeck_proxy::network::Snapshot {
        primary: Primary::Known(network()),
        active: vec![],
        profile: Some(network()),
        bus: "test".into(),
        owner: ":1.7".into(),
        active_paths: None,
    };
    assert!(target.matches(&snapshot));
    source.fetch_add(2, Ordering::Release);
    assert!(!target.matches(&snapshot));
    target.primary = false;
    assert!(target.matches(&snapshot));
    snapshot.profile.as_mut().unwrap().binding = "new".into();
    assert!(!target.matches(&snapshot));
}

#[test]
fn migration_cancel_and_takeover_cancel_keep_the_original_settings() {
    let mut old = Settings::legacy();
    let profile = old
        .put_profile(None, "Legacy", "http://proxy.test:8080")
        .unwrap();
    old.assign(Scope::Wdeck, Some(&profile)).unwrap();
    let mut state = State {
        settings: Some(old.clone()),
        panel: Panel::Migrate,
        ..State::default()
    };
    state.facts.primary = Primary::Known(network());
    assert!(state.page().field("later").is_some());
    assert!(state.act("later", "").unwrap().is_none());
    assert_eq!(state.settings, Some(old.clone()));
    let Some(Request::Save(mut change)) = state.act("migrate", "").unwrap() else {
        panic!("expected migration")
    };
    assert_eq!(change.original, old);
    assert!(!change.next.managed(Scope::System));
    change.approval = Some(integration::Plan::default());
    state.approval = Some(change);
    assert!(state.back());
    assert!(state.approval.is_none());
    assert_eq!(state.panel, Panel::Migrate);
    assert!(!state.back());
    assert_eq!(state.settings, Some(old));
    assert!(state.idle());
}

#[test]
fn migration_requires_a_saved_network_and_preserves_old_choices_until_accepted() {
    let mut old = Settings::legacy();
    let profile = old
        .put_profile(None, "Legacy", "http://proxy.test:8080")
        .unwrap();
    old.assign(Scope::Wdeck, Some(&profile)).unwrap();
    let mut state = State {
        pending: Some(1),
        ..State::default()
    };
    let mut temp = network();
    temp.kind = Kind::Temporary;
    let facts = Networks {
        primary: Primary::Known(temp),
        ..Default::default()
    };
    state.complete(1, Reply::Loaded(old.clone(), Box::new(facts)));
    assert!(state.page().field("migrate").unwrap().disabled);
    assert_eq!(state.settings.as_ref(), Some(&old));
    state.facts.profiles.push(network());
    save(&mut state, "migrate", "");
    let result = state.settings.unwrap();
    assert!(result.is_per_network());
    assert!(result.enabled(Scope::Wdeck));
    assert_eq!(
        result.selected_network(&NetworkKey::from(&network())),
        Some(profile.as_str())
    );
}

#[test]
fn bypass_draft_discard_and_failed_save_never_publish() {
    let mut state = state();
    enter(&mut state, "profiles", "");
    enter(&mut state, "bypass", "");
    enter(&mut state, "add", "");
    enter(&mut state, "address", "example.test");
    assert!(state.back());
    assert_eq!(state.settings, Some(Settings::default()));
    enter(&mut state, "add", "");
    enter(&mut state, "address", "example.test");
    let Some(Request::Save(change)) = state.act("save", "").unwrap() else {
        panic!()
    };
    for (scope, _, _) in ASSIGNMENTS {
        let route = change.next.route(scope).unwrap();
        assert!(route.endpoint().is_none() && route.no_proxy().contains("example.test"));
    }
    state.pending = Some(3);
    assert_eq!(
        state.complete(3, Reply::Error("保存失败")),
        Completion::Current
    );
    assert_eq!(state.page().field("address").unwrap().value, "example.test");
    assert_eq!(state.settings, Some(Settings::default()));
    save(&mut state, "save", "");
    let rule = state.page().cursor;
    enter(&mut state, &rule, "");
    enter(&mut state, "delete", "");
    save(&mut state, "yes", "");
    assert!(state.page().field(&rule).is_none());
}

#[test]
fn ally_proxy_hides_vendor_assignment_and_explains_legacy_profile_protection() {
    const CASE: &str = "WDECK_TEST_ALLY_PROXY_PAGE";
    if std::env::var_os(CASE).is_none() {
        let home = tempfile::tempdir().unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "pages::proxy::tests::ally_proxy_hides_vendor_assignment_and_explains_legacy_profile_protection",
            ])
            .env(CASE, "1")
            .env("WDECK_PLATFORM", "gamescope-x86_64")
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path().join("config"))
            .env("XDG_DATA_HOME", home.path().join("share"))
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
        assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
        return;
    }

    let path = std::path::PathBuf::from(std::env::var_os("XDG_CONFIG_HOME").unwrap())
        .join("wdeck/proxy.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut legacy = Settings::default();
    let id = legacy
        .put_profile(None, "Imported", "http://proxy.test:8080")
        .unwrap();
    let mut wire = serde_json::to_value(&legacy).unwrap();
    wire["armada_update_profile"] = serde_json::json!(&id);
    std::fs::write(path, serde_json::to_vec(&wire).unwrap()).unwrap();

    let mut state = State {
        settings: Some(Settings::load().unwrap()),
        ..State::default()
    };
    let page = state.page();
    assert!(page.field("proxy.armada").is_none());
    assert_eq!(
        page.field("proxy.system").unwrap().label,
        "wDeck 启动的应用代理"
    );
    assert!(page
        .field("proxy.system")
        .unwrap()
        .detail
        .contains("仅适用于"));
    assert!(page.field("proxy.steam").unwrap().detail.contains("仅用于"));
    assert!(page.field("proxy.wdeck").is_some());
    assert!(state.act("proxy.armada", "0").unwrap().is_none());

    let Some(Request::Save(change)) = state.act("proxy.system", "true").unwrap() else {
        panic!("local app proxy must be configurable");
    };
    let Reply::Saved(saved) = Request::Save(change).run() else {
        panic!("local app proxy must save without desktop hook approval");
    };
    assert!(saved.managed(Scope::System));
    assert_eq!(saved.selected(Scope::Armada), Some(id.as_str()));
    state.settings = Some(saved);
    enter(&mut state, "profiles", "");
    enter(&mut state, &format!("profile.{id}"), "");
    let page = state.page();
    let delete = page.field("delete").unwrap();
    assert!(delete.disabled);
    assert_eq!(delete.unavailable, LEGACY_ARMADA_REFERENCE);
}

#[test]
fn invalid_values_stay_out_of_the_saved_catalog() {
    let mut state = state();
    enter(&mut state, "profiles", "");
    enter(&mut state, "add", "");
    assert!(state
        .act("host-address", "http://name:secret@host:80")
        .is_err());
    assert!(state.page().field("host-address").unwrap().value.is_empty());
    assert!(state.act("save", "").is_err());
    assert!(state.back());
    assert!(state.settings.unwrap().profiles().is_empty());
}

#[test]
fn host_modes_keep_separate_drafts_name_and_port_and_omit_gateway_address() {
    let mut state = state();
    enter(&mut state, "profiles", "");
    enter(&mut state, "add", "");
    enter(&mut state, "name", "我的代理");
    enter(&mut state, "host-address", "example.test");
    enter(&mut state, "port", "3128");
    enter(&mut state, "host-kind", "1");
    assert_eq!(state.page().field("host-address").unwrap().value, "");
    enter(&mut state, "host-address", "02:00:00:00:00:01");
    enter(&mut state, "host-kind", "2");
    assert!(state.page().field("host-address").is_none());
    assert!(!state.page().candidate_action("host-pick"));
    assert_eq!(state.page().field("name").unwrap().value, "我的代理");
    assert_eq!(state.page().field("port").unwrap().value, "3128");
    enter(&mut state, "host-kind", "0");
    assert_eq!(
        state.page().field("host-address").unwrap().value,
        "example.test"
    );
    enter(&mut state, "host-kind", "1");
    assert_eq!(
        state.page().field("host-address").unwrap().value,
        "02:00:00:00:00:01"
    );
    save(&mut state, "save", "");
    let saved = &state.settings.as_ref().unwrap().profiles()[0];
    assert!(matches!(saved.endpoint.host(), wdeck_proxy::Host::Mac(_)));
    assert_eq!(saved.endpoint.port(), 3128);
}

#[test]
fn split_port_rejects_invalid_values_without_altering_catalog() {
    let mut state = state();
    enter(&mut state, "profiles", "");
    enter(&mut state, "add", "");
    enter(&mut state, "name", "IPv6");
    enter(&mut state, "host-address", "2001:db8::1");
    for value in ["0", "65536", "x", ""] {
        enter(&mut state, "port", value);
        assert!(state.act("save", "").is_err());
        assert!(state.settings.as_ref().unwrap().profiles().is_empty());
    }
    enter(&mut state, "port", "65535");
    save(&mut state, "save", "");
    let saved = &state.settings.as_ref().unwrap().profiles()[0];
    assert_eq!(saved.endpoint.port(), 65535);
}

#[test]
fn device_candidates_are_typed_cancelable_and_reject_expired_network() {
    let mut state = state();
    let mut network = network();
    network.local = Some(Box::new(
        serde_json::from_value(serde_json::json!({
            "interface":"example0", "index":1, "addresses":["192.0.2.10"], "gateway":"192.0.2.1",
            "neighbors":[
                {"ip":"192.0.2.1","name":"设备","mac":"02:00:00:00:00:01","valid":true},
                {"ip":"192.0.2.2","name":"设备","mac":"02:00:00:00:00:02","valid":true},
                {"ip":"192.0.2.3","name":"","mac":null,"valid":true}
            ]
        }))
        .unwrap(),
    ));
    state.facts.primary = Primary::Known(network);
    enter(&mut state, "profiles", "");
    enter(&mut state, "add", "");
    let fixed = state.host_candidates();
    assert_eq!(fixed.len(), 3);
    assert!(fixed[0].1.contains("192.0.2.1") && fixed[0].1.ends_with("（网关）"));
    assert_eq!(fixed[2].1, "192.0.2.3");
    enter(&mut state, "host-address", "manual.test");
    enter(&mut state, "host-pick", "");
    assert!(state.back());
    assert_eq!(
        state.page().field("host-address").unwrap().value,
        "manual.test"
    );
    enter(&mut state, "host-kind", "1");
    assert_eq!(state.host_candidates().len(), 2);
    enter(&mut state, "host-pick", "");
    enter(&mut state, "host-choice-0", "");
    assert_eq!(
        state.page().field("host-address").unwrap().value,
        "02:00:00:00:00:01"
    );
    enter(&mut state, "host-pick", "");
    state.refresh_due = true;
    assert!(state.act("host-choice-1", "").unwrap().is_none());
    assert_eq!(
        state.page().field("host-address").unwrap().value,
        "02:00:00:00:00:01"
    );
}
