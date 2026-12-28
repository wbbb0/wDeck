//! Exercise real Session page grants with disposable Steam list input.
use super::*;
use std::time::Duration;

fn click(core: &mut Core, key: &str, value: &str) -> Result<()> {
    let page = &core.pages.permits[&STEAM_LIST].wire;
    assert!(
        page.accepts(page.revision, key, value),
        "{key} is absent or inactive on {}",
        page.id
    );
    core.field(STEAM_LIST, page.revision, key, value.into())
}

fn finish(core: &mut Core) -> Result<()> {
    let report = core
        .steam_list
        .reports
        .recv_timeout(Duration::from_secs(12))?;
    core.steam_list_report(report)
}

#[test]
#[ignore = "needs isolated Xvfb and built Files for the real selection handoff"]
fn steam_list_actor_imports_and_paginates() -> Result<()> {
    ensure!(crate::enabled("WD_ISOLATED"), "isolated only");
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let paths = fixture_paths(home)?;
    let (signals, _session_signals) = crossbeam_channel::unbounded();
    let (updates, _client_updates) = crossbeam_channel::unbounded();
    let mut core = Core::create(paths, false, signals, updates)?;
    assert!(core.push(Role::Home, View::SteamList).is_err());
    core.open(Role::Home, Route::SteamList)?;
    let task = core
        .management_cards()
        .next()
        .context("Steam list card")?
        .id;
    assert_eq!(core.management.role(&task), Some(STEAM_LIST));
    assert_eq!(core.pages.view(Role::Home), None);
    assert_eq!(present_actor(&mut core, STEAM_LIST)?, task);
    finish(&mut core)?;
    click(&mut core, "list-new-import", "")?;
    click(&mut core, "list-text", "保留这个名字")?;
    click(&mut core, "list-draft-review", "")?;
    click(&mut core, "list-draft-save", "")?;
    core.close_file_provider()?;
    core.exchange_focus_to(Some(STEAM_LIST))?;
    let resumed = &core.pages.permits[&STEAM_LIST].wire;
    assert_eq!(resumed.field("list-text").unwrap().value, "保留这个名字");
    core.back(STEAM_LIST)?;
    click(&mut core, "list-new", "")?;
    click(&mut core, "list-text", "本机合成清单")?;
    let draft = core.pages.permits[&STEAM_LIST].wire.clone();
    assert!(core
        .pages
        .authorize(Role::Home, draft.revision, "list-text", "wrong")
        .is_none());
    core.exchange_focus_to(Some(Role::Shell))?;
    assert!(!core.pages.permits.contains_key(&STEAM_LIST));
    core.open(Role::Home, Route::SteamList)?;
    assert_eq!(present_actor(&mut core, STEAM_LIST)?, task);
    assert_eq!(core.management_cards().count(), 1);
    assert_ne!(
        core.pages.permits[&STEAM_LIST].wire.revision,
        draft.revision
    );
    core.field(STEAM_LIST, draft.revision, "list-text", "expired".into())?;
    assert_eq!(
        core.pages.permits[&STEAM_LIST]
            .wire
            .field("list-text")
            .unwrap()
            .value,
        "本机合成清单"
    );
    click(&mut core, "list-draft-review", "")?;
    core.field(STEAM_LIST, draft.revision, "list-text", "expired".into())?;
    click(&mut core, "list-draft-save", "")?;
    finish(&mut core)?;
    assert_eq!(core.pages.permits[&STEAM_LIST].wire.title, "本机合成清单");
    click(&mut core, "list-add", "")?;
    let url = "https://store.steampowered.com/app/77/";
    click(&mut core, "list-text", url)?;
    click(&mut core, "list-title", "合成游戏")?;
    click(&mut core, "list-source", "1")?;
    let original = core.pages.permits[&STEAM_LIST].wire.clone();
    assert!(!original.accepts(original.revision, "list-text", &"a".repeat(541)));
    assert!(!original.accepts(original.revision, "list-title", &"a".repeat(121)));
    core.exchange_focus_to(Some(Role::Files))?;
    core.exchange_focus_to(Some(STEAM_LIST))?;
    let restored = &core.pages.permits[&STEAM_LIST].wire;
    assert_ne!(original.revision, restored.revision);
    for key in ["list-text", "list-title", "list-source"] {
        assert!(original.preserves_edit(restored, key));
    }
    assert_eq!(restored.field("list-text").unwrap().value, url);
    assert_eq!(restored.field("list-title").unwrap().value, "合成游戏");
    core.back(STEAM_LIST)?;
    click(&mut core, "list-pick", "")?;
    let purpose = core.file_requests.last_pick().context("picker request")?;
    assert!(core.steam_list_picker_matches(purpose));
    assert!(core.file_requests.pending_for(STEAM_LIST));
    assert!(!core.file_requests.pending_for(Role::Home));
    core.exchange_focus_to(Some(Role::Shell))?;
    assert!(core.steam_list_picker_matches(purpose));
    core.close_file_provider()?;
    assert!(!core.steam_list_picker_matches(purpose));
    assert!(!core.file_requests.pending_for(STEAM_LIST));
    core.exchange_focus_to(Some(STEAM_LIST))?;
    let cancelled = purpose;
    click(&mut core, "list-pick", "")?;
    let purpose = core
        .file_requests
        .last_pick()
        .context("new picker request")?;
    core.steam_list_picked(cancelled, None)?;
    assert!(core.steam_list_picker_matches(purpose));
    let source = home.join("fixture.txt");
    std::fs::write(
        &source,
        (1..=85).map(|id| format!("{id}\n")).collect::<String>(),
    )?;
    let selection = Some(wdeck_protocol::PickedPath {
        entry_hint: None,
        path: source.clone(),
        directory: false,
    });
    core.steam_list_picked(purpose, selection)?;
    core.exchange_focus_to(Some(Role::Home))?;
    finish(&mut core)?;
    assert!(!core.steam_list_picker_matches(purpose));
    assert!(!core.pages.permits.contains_key(&STEAM_LIST));
    core.exchange_focus_to(Some(STEAM_LIST))?;
    assert_eq!(core.pages.permits[&STEAM_LIST].wire.id, "steam-list-import");
    if let Some(location) = std::env::var_os("WD_STEAM_LIST_FIXTURE") {
        let page = &core.pages.permits[&STEAM_LIST].wire;
        std::fs::write(location, serde_json::to_vec(page)?)?;
    }
    click(&mut core, "list-next", "")?;
    assert!(core.pages.permits[&STEAM_LIST]
        .wire
        .note
        .contains("第 2 页"));
    core.exchange_focus_to(Some(Role::Shell))?;
    core.exchange_focus_to(Some(STEAM_LIST))?;
    assert!(core.pages.permits[&STEAM_LIST]
        .wire
        .note
        .contains("第 2 页"));
    click(&mut core, "list-merge", "")?;
    assert!(core.steam_list.writing() && !core.frontend_available());
    finish(&mut core)?;
    finish(&mut core)?;
    assert!(!core.steam_list.writing() && core.frontend_available());
    assert_eq!(core.pages.permits[&STEAM_LIST].wire.id, "steam-list-games");
    click(&mut core, "list-next", "")?;
    assert!(core.pages.permits[&STEAM_LIST]
        .wire
        .note
        .contains("第 2 页"));
    click(&mut core, "list-query", "77")?;
    core.exchange_focus_to(Some(Role::Home))?;
    core.exchange_focus_to(Some(STEAM_LIST))?;
    assert!(core.pages.permits[&STEAM_LIST]
        .wire
        .field("list-app/77")
        .is_some());
    assert!(core.pages.permits[&STEAM_LIST]
        .wire
        .field("list-app/42")
        .is_none());
    click(&mut core, "list-app/77", "")?;
    click(&mut core, "list-edit", "")?;
    let edit = &core.pages.permits[&STEAM_LIST].wire;
    assert!(!edit.accepts(edit.revision, "list-text", "78"));
    assert!(edit.accepts(edit.revision, "list-title", "new title"));
    core.back(STEAM_LIST)?;
    click(&mut core, "list-pick", "")?;
    let closing = core.file_requests.last_pick().context("closing picker")?;
    core.close_management(&task)?;
    assert!(core.pages.view(STEAM_LIST).is_none());
    assert!(!core.file_requests.pending_for(STEAM_LIST));
    assert!(!core.steam_list_picker_matches(closing));
    core.open(Role::Home, Route::SteamList)?;
    let next = core
        .management_cards()
        .next()
        .context("reopened Steam list")?
        .id;
    assert_ne!(task, next);
    assert_eq!(present_actor(&mut core, STEAM_LIST)?, next);
    finish(&mut core)?;
    assert_eq!(core.pages.permits[&STEAM_LIST].wire.id, "steam-lists");
    assert!(core.pages.permits[&STEAM_LIST]
        .wire
        .fields
        .iter()
        .any(|f| f.key.starts_with("list-open/")));
    core.lost_management(STEAM_LIST)?;
    assert!(core.management.role(&next).is_none());
    assert!(core.pages.view(STEAM_LIST).is_none());
    assert_eq!(std::fs::read_to_string(source)?.lines().count(), 85);
    Ok(())
}
