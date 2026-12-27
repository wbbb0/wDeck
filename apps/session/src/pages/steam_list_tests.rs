//! Exercise real Session page grants with disposable Steam list input.
use super::*;
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

fn click(core: &mut Core, key: &str, value: &str) -> Result<()> {
    let page = &core.pages.permits[&Role::Home].wire;
    assert!(
        page.accepts(page.revision, key, value),
        "{key} is absent or inactive on {}",
        page.id
    );
    core.field(Role::Home, page.revision, key, value.into())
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
    let home = temp.path().to_owned();
    let data = home.join("data");
    let paths = crate::db::Paths {
        prefixes: data.join("prefixes"),
        saves: data.join("saves"),
        art: data.join("art"),
        bin: std::env::var("WD_STORAGE_BIN")?.into(),
        runtime: home.join("runtime"),
        platform: home.join("platform"),
        home: home.clone(),
        data,
    };
    for path in [&paths.prefixes, &paths.saves, &paths.art, &paths.runtime] {
        std::fs::create_dir_all(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    let (signals, _session_signals) = crossbeam_channel::unbounded();
    let (updates, _client_updates) = crossbeam_channel::unbounded();
    let mut core = Core::create(paths, false, signals, updates)?;
    core.open(Role::Home, Route::SteamList)?;
    finish(&mut core)?;
    click(&mut core, "list-new", "")?;
    click(&mut core, "list-text", "本机合成清单")?;
    click(&mut core, "list-draft-review", "")?;
    click(&mut core, "list-draft-save", "")?;
    finish(&mut core)?;
    assert_eq!(core.pages.permits[&Role::Home].wire.title, "本机合成清单");
    click(&mut core, "list-pick", "")?;
    let purpose = core
        .pending_files
        .as_ref()
        .and_then(|(pick, _)| *pick)
        .context("picker request")?;
    assert!(core.steam_list_picker_matches(purpose));
    core.steam_list_focus(Some(Role::Shell), None);
    assert!(!core.steam_list_picker_matches(purpose));
    core.render_page(Role::Home)?;
    click(&mut core, "list-pick", "")?;
    let purpose = core
        .pending_files
        .as_ref()
        .and_then(|(pick, _)| *pick)
        .context("new picker request")?;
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
    finish(&mut core)?;
    assert!(!core.steam_list_picker_matches(purpose));
    assert_eq!(core.pages.permits[&Role::Home].wire.id, "steam-list-import");
    if let Some(location) = std::env::var_os("WD_STEAM_LIST_FIXTURE") {
        let page = &core.pages.permits[&Role::Home].wire;
        std::fs::write(location, serde_json::to_vec(page)?)?;
    }
    click(&mut core, "list-next", "")?;
    assert!(core.pages.permits[&Role::Home]
        .wire
        .note
        .contains("第 2 页"));
    click(&mut core, "list-merge", "")?;
    assert!(core.steam_list.writing() && !core.frontend_available());
    finish(&mut core)?;
    finish(&mut core)?;
    assert!(!core.steam_list.writing() && core.frontend_available());
    assert_eq!(core.pages.permits[&Role::Home].wire.id, "steam-list-games");
    click(&mut core, "list-next", "")?;
    assert!(core.pages.permits[&Role::Home]
        .wire
        .note
        .contains("第 2 页"));
    assert_eq!(std::fs::read_to_string(source)?.lines().count(), 85);
    Ok(())
}
