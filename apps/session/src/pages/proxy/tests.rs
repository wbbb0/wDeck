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
        enter(&mut current, "url", "http://old.example:80");
        let Some(Request::Save(change)) = current.act("save", "").unwrap() else {
            panic!("expected a pending save")
        };
        current.pending = Some(7);
        current.release();
        current.release();
        assert!(!current.idle());
        assert!(!current.needs_load());
        assert!(current.page().field("url").is_none());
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
            current.complete(8, Reply::Loaded(Settings::default())),
            Completion::Current
        );
        assert!(current.page().field("profiles").is_some());
        assert!(current.page().field("url").is_none());
    }
}

#[test]
fn proxy_assignment_uses_the_presented_url_order_and_stable_identity() {
    let mut state = state();
    assert_eq!(state.page().fields.len(), 5);
    enter(&mut state, "profiles", "");
    for (name, url) in [("Z", "http://z.example:80"), ("A", "http://a.example:81")] {
        assert!(state.page().list.is_none());
        enter(&mut state, "add", "");
        enter(&mut state, "name", name);
        enter(&mut state, "url", url);
        assert_eq!(
            state.page().field("save").unwrap().footer.unwrap().nav,
            Nav::Y
        );
        save(&mut state, "save", "");
    }
    let key = state.page().cursor;
    assert_eq!(state.page().field(&key).unwrap().label, "A");
    assert!(state.back());
    for (_, field, _) in ASSIGNMENTS {
        assert!(
            matches!(&state.page().field(field).unwrap().control,Control::Choice{items,index:0} if items==&["不启用代理","A","Z"])
        );
    }
    save(&mut state, "proxy.armada", "1");
    assert!(!state.settings.as_ref().unwrap().managed(Scope::System));
    save(&mut state, "proxy.armada", "0");
    save(&mut state, "proxy.wdeck", "1");
    assert!(!state.settings.as_ref().unwrap().managed(Scope::System));
    enter(&mut state, "profiles", "");
    enter(&mut state, &key, "");
    assert!(!state.page().field("delete").unwrap().checked(""));
    enter(&mut state, "url", "http://zz.example:82");
    save(&mut state, "save", "");
    assert_eq!(state.page().cursor, key);
    assert!(state.back());
    assert!(matches!(
        state.page().field("proxy.wdeck").unwrap().control,
        Control::Choice { index: 2, .. }
    ));
    save(&mut state, "proxy.wdeck", "0");
    enter(&mut state, "profiles", "");
    enter(&mut state, &key, "");
    enter(&mut state, "delete", "");
    assert!(state.page().dialog());
    enter(&mut state, "cancel", "");
    assert!(state.page().field("name").is_some());
    enter(&mut state, "delete", "");
    save(&mut state, "yes", "");
    assert!(state.page().field(&key).is_none());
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

    let Some(Request::Save(change)) = state.act("proxy.system", "1").unwrap() else {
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
    assert!(state.act("url", "http://name:secret@host:80").is_err());
    assert!(state.page().field("url").unwrap().value.is_empty());
    assert!(state.act("save", "").is_err());
    assert!(state.back());
    assert!(state.settings.unwrap().profiles().is_empty());
}
