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
    assert!(!state.complete(8, Reply::Error("late")));
    assert!(state.complete(9, Reply::Saved(change.next)));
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
    assert!(state.complete(3, Reply::Error("保存失败")));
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
