//! Full Session actor path with synthetic Steam metadata and a disposable HOME.
use super::*;

fn shown(core: &Core) -> &Page {
    &core.pages.permits[&GAME].wire
}

fn settle(core: &mut Core) -> Result<()> {
    let end = Instant::now() + Duration::from_secs(15);
    loop {
        for event in core.poll_patch_jobs() {
            core.patch_job_event(event)?;
        }
        if let Ok(reply) = core.patch_picker.reports.try_recv() {
            core.patch_query_result(reply)?;
            continue;
        }
        if !core.patch_jobs.has_work() && !core.patch_picker.reading() {
            return Ok(());
        }
        ensure!(Instant::now() < end, "timed out waiting for patch reads");
        thread::sleep(Duration::from_millis(8));
    }
}

fn picker(core: &Core) -> &PatchPicker {
    let page = shown(core);
    page.patch
        .as_deref()
        .unwrap_or_else(|| panic!("expected picker on {}", page.id))
}

fn act(core: &mut Core, action: PatchAction) -> Result<()> {
    let ticket = picker(core).ticket;
    core.patch_action(ticket, action)?;
    settle(core)
}

fn row(core: &Core, name: &str) -> usize {
    let p = picker(core);
    let PatchContent::Rows { rows, .. } = &p.content else {
        panic!("expected rows")
    };
    p.start
        + rows
            .iter()
            .position(|r| r.name == name)
            .unwrap_or_else(|| panic!("missing {name} on {}", p.title))
}

fn click(core: &mut Core, key: &str) -> Result<u64> {
    let revision = shown(core).revision;
    assert!(
        shown(core).accepts(revision, key, ""),
        "absent {key} on {}",
        shown(core).id
    );
    core.field(GAME, revision, key, String::new())?;
    Ok(revision)
}

#[test]
#[ignore = "requires isolated Xvfb and built storage client"]
fn patch_actor_orphan_receipt_is_reviewable_without_touching_files() -> Result<()> {
    ensure!(crate::enabled("WD_ISOLATED"), "isolated only");
    let temp = tempfile::tempdir()?;
    let paths = fixture_paths(temp.path())?;
    let dir = temp.path().join("saved-stage");
    fs::create_dir(&dir)?;
    let proof = wdeck_storage::RootIdentity::capture(&dir)?;
    let job = uuid::Uuid::new_v4();
    let install = uuid::Uuid::new_v4();
    let receipt = serde_json::json!([{"id":job,"install":install,"app":"42","game":temp.path().join("Gone"),
        "origin":proof,"build":"100","stage":{"path":dir,"origin":proof}}]);
    db::set(&paths.database()?, "patch-publication-v1", &receipt)?;
    let (signals, _events) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(paths, false, signals, updates)?;
    assert_eq!(core.patch_jobs.review(install), Some(job));
    assert!(!core.patch_jobs.has_work());
    core.open(Role::Home, Route::Storage)?;
    present_actor(&mut core, STORAGE)?;
    let page = &core.pages.permits[&STORAGE].wire;
    let key = format!("patch-review:{job}");
    assert!(page.field(&key).is_some());
    let old = page.revision;
    core.field(STORAGE, old, &key, String::new())?;
    let confirmation = core.pages.permits[&STORAGE].wire.revision;
    core.field(STORAGE, old, "patch.checked", String::new())?;
    assert_eq!(core.patch_jobs.review(install), Some(job));
    core.field(STORAGE, confirmation, "patch.checked", String::new())?;
    assert!(core.patch_jobs.review(install).is_none());
    assert_eq!(core.pages.view(STORAGE), Some(View::Storage));
    assert!(dir.is_dir());
    Ok(())
}

#[test]
#[ignore = "requires isolated Xvfb and built management client"]
fn patch_actor_from_game_to_confirmed_files() -> Result<()> {
    isolated("pages::patch_tests::isolated_game_wizard")
}

#[test]
#[ignore = "requires isolated X11 and built Home, Files and Shell"]
fn patch_actor_result_returns_through_the_committed_client() -> Result<()> {
    isolated("pages::patch_tests::isolated_patch_returns")
}

fn isolated(test: &str) -> Result<()> {
    ensure!(crate::enabled("WD_ISOLATED"), "isolated only");
    let home = tempfile::tempdir()?;
    let xdg = tempfile::tempdir()?;
    // XRes and _NET_WM_PID must refer to the same PID namespace when
    // Session authenticates the first frame of a real management client.
    let status = crate::test_process::with_private_proc("dbus-run-session")
        .args([
            "--",
            "xvfb-run",
            "-a",
            "-s",
            "-screen 0 1280x720x24 -nolisten tcp +extension RANDR +extension GLX",
        ])
        .arg(std::env::current_exe()?)
        .args(["--ignored", "--exact", test, "--nocapture"])
        .env("HOME", home.path())
        .env("WD_PATCH_TEST_HOME", home.path())
        .env("XDG_CONFIG_HOME", xdg.path().join("config"))
        .env("XDG_CACHE_HOME", xdg.path().join("cache"))
        .env("XDG_STATE_HOME", xdg.path().join("state"))
        .env_remove("WDECK_PLATFORM")
        .env_remove("XDG_DATA_HOME")
        .status()?;
    ensure!(
        status.success() && home.path().join("verified").is_file(),
        "patch actor failed"
    );
    Ok(())
}

fn isolated_home() -> Result<PathBuf> {
    let home =
        PathBuf::from(std::env::var_os("WD_PATCH_TEST_HOME").context("missing disposable home")?);
    ensure!(
        crate::enabled("WD_ISOLATED")
            && Some(home.as_os_str()) == std::env::var_os("HOME").as_deref(),
        "isolated only"
    );
    Ok(home)
}

fn load_fixture_catalog(core: &mut Core) -> Result<uuid::Uuid> {
    let discovered = wdeck_launcher::steam_root_discovery();
    let steam = discovered.state.ready().context("fixture steam root")?;
    let catalogue = wdeck_launcher::discover_steam(steam.path())?;
    core.apply_catalog(
        crate::catalog::CatalogScan::read(Some(catalogue)),
        &discovered,
        false,
    )?;
    Ok(db::steam_id("42").unwrap())
}

#[test]
#[ignore = "launched by the patch actor with its own home"]
fn isolated_patch_returns() -> Result<()> {
    let home = isolated_home()?;
    let (game, _) = crate::patch_jobs::patch_fixture(&home)?;
    let (tx, signals) = crossbeam_channel::unbounded();
    let (updates, requests) = crossbeam_channel::unbounded();
    let mut core = Core::create(fixture_paths(&home)?, false, tx, updates)?;
    core.theme.reduced = true;
    let pump = crate::frame::frame_pump(signals, requests.clone());
    pump(&mut core, false)?;
    let install = load_fixture_catalog(&mut core)?;
    let id = install.to_string();
    // The catalogue still admits the menu. The worker must reject this
    // missing directory, independently of the host's filesystem layout.
    fs::rename(&game, game.with_file_name("Moved"))?;

    let back = |core: &mut Core| -> Result<u64> {
        settle(core)?;
        assert!(core.focus.valid(core.focus.epoch, GAME));
        let page = shown(core);
        assert_eq!(page.id, "patch.result");
        assert!(!page.error.is_empty());
        let revision = page.revision;
        core.ui.emit(GAME, Event::Navigate(Nav::B));
        core.ui.emit(GAME, Event::Ping(revision));
        let mut got_back = false;
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            match requests.recv_deadline(deadline)? {
                clients::Update::Request(role, epoch, msg) => {
                    let barrier =
                        role == GAME && matches!(msg.command, Command::Pong(n) if n == revision);
                    if let Command::Field {
                        key,
                        revision: rev,
                        value,
                    } = &msg.command
                    {
                        assert_eq!(role, GAME);
                        assert!(!got_back && key == "back" && *rev == revision && value.is_empty());
                        got_back = true;
                    }
                    core.request(role, epoch, msg)?;
                    if barrier {
                        break;
                    }
                }
                clients::Update::Lost(role, epoch) => assert_ne!(core.ui.epoch(role), Some(epoch)),
            }
        }
        assert!(
            got_back,
            "the live Game client ignored B on the result page"
        );
        pump(core, false)?;
        assert!(!core.patches.has_draft(install));
        Ok(revision)
    };

    core.game_action(&id, GameAction::Menu)?;
    let menu = &core.pages.permits[&Role::Home].wire;
    assert!(menu.accepts(menu.revision, "patch", ""));
    assert_eq!(menu.field("patch").unwrap().control, Control::Jump);
    core.field(Role::Home, menu.revision, "patch", String::new())?;
    pump(&mut core, false)?;
    let first = back(&mut core)?;
    assert!(core.focus.valid(core.focus.epoch, Role::Home));
    assert!(core.management.by_install(GAME, install).is_none());

    core.game_action(&id, GameAction::Details)?;
    pump(&mut core, false)?;
    let owner = core.owner_task().context("missing Game task")?;
    let details = View::Game(id.clone(), GameTab::Install);
    assert_eq!(core.pages.view(GAME), Some(details.clone()));
    click(&mut core, "patch")?;
    settle(&mut core)?;
    core.field(GAME, first, "back", String::new())?;
    assert!(core.patches.has_draft(install));
    let covered = shown(&core).revision;
    core.layer(Role::Shell, false)?;
    pump(&mut core, false)?;
    assert!(core.focus.valid(core.focus.epoch, Role::Shell));
    core.return_from_layer()?;
    pump(&mut core, false)?;
    assert_ne!(shown(&core).revision, covered);
    core.field(GAME, covered, "back", String::new())?;
    assert!(core.patches.has_draft(install));
    back(&mut core)?;
    assert_eq!(core.owner_task().as_ref(), Some(&owner));
    assert_eq!(core.pages.view(GAME), Some(details.clone()));

    core.open(GAME, Route::Files(None))?;
    pump(&mut core, false)?;
    let ticket = crate::patches::file_ticket(&mut core, install)?;
    core.patch_action(ticket, PatchAction::Select(98))?;
    pump(&mut core, false)?;
    back(&mut core)?;
    assert!(core.focus.valid(core.focus.epoch, Role::Files));
    assert!(core.pages.tool_top(GAME, &owner, &details));
    // The reverse handoff also publishes content (RestoreFileTab). Check
    // that Files is accepting input, without actually opening the switcher.
    core.ui.emit(Role::Files, Event::Navigate(Nav::Home));
    core.ui.emit(Role::Files, Event::Ping(1));
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let clients::Update::Request(Role::Files, _, msg) = requests.recv_deadline(deadline)? {
            match msg.command {
                Command::Home if msg.generation == core.focus.epoch => break,
                Command::Pong(1) => anyhow::bail!("Files ignored input after tab restore"),
                _ => {}
            }
        }
    }
    fs::write(home.join("verified"), [])?;
    Ok(())
}

#[test]
#[ignore = "launched by the patch actor with its own home"]
fn isolated_game_wizard() -> Result<()> {
    let home = isolated_home()?;
    let (game, source) = crate::patch_jobs::patch_fixture(&home)?;
    let target = game.join("Content");
    fs::create_dir(&target)?;
    fs::write(target.join("old"), b"prior")?;
    fs::write(target.join("untouched"), b"ignore")?;
    fs::create_dir(source.join("Empty"))?;
    fs::write(source.join(".hidden"), b"hidden")?;
    let paths = fixture_paths(&home)?;
    let (signals, _events) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(paths, false, signals, updates)?;
    let id = load_fixture_catalog(&mut core)?.to_string();
    let record = core.game(&id)?;
    core.check_patch_candidate(&record)?;
    let menu = core.game_menu(&record);
    assert!(menu.accepts(menu.revision, "patch", ""));
    assert_eq!(menu.field("patch").unwrap().control, Control::Jump);
    assert!(core
        .game_page(&record, GameTab::Info)
        .field("saves")
        .is_none());
    let install = core.game_page(&record, GameTab::Install);
    assert!(install.field("appid").is_some() && install.field("steam-state").is_some());
    assert_eq!(install.field("patch").unwrap().control, Control::Link);
    assert_eq!(install.field("steam").unwrap().control, Control::Action);
    assert!(install.field("library-transfer").is_none() && install.field("repair-entry").is_none());
    core.game_action(&id, GameAction::Menu)?;
    let revision = core.pages.permits[&Role::Home].wire.revision;
    core.refresh_steam_details()?;
    assert_eq!(core.pages.permits[&Role::Home].wire.revision, revision);
    core.runtime(crate::run::Update::LocalCensusLost(true))?;
    assert!(
        core.pages.permits[&Role::Home]
            .wire
            .field("patch")
            .unwrap()
            .disabled
    );
    core.runtime(crate::run::Update::LocalCensusLost(false))?;
    let renewed = core.pages.permits[&Role::Home].wire.revision;
    assert_ne!(renewed, revision);
    core.field(Role::Home, renewed, "patch", String::new())?;
    present_actor(&mut core, GAME)?;
    assert_eq!(
        core.game_menu(&record).field("patch").unwrap().label,
        "继续安装补丁"
    );
    core.patch_focus_changed()?;
    settle(&mut core)?;
    core.assert_power_draft("游戏补丁");
    let i = row(&core, "主目录");
    act(&mut core, PatchAction::Open(i))?;
    let i = row(&core, "patch");
    // A sibling created while the picker is open invalidates the selection.
    // Reload the same directory, never replay the old row against the new list.
    let old = picker(&core).ticket;
    fs::create_dir(home.join("Another"))?;
    act(&mut core, PatchAction::Select(i))?;
    assert!(picker(&core).note.contains("文件选择"));
    row(&core, "Another");
    core.patch_action(old, PatchAction::Select(i))?;
    let i = row(&core, "patch");
    act(&mut core, PatchAction::Select(i))?;
    assert!(matches!(
        picker(&core).content,
        PatchContent::Rows {
            mode: PatchMode::Members,
            ..
        }
    ));
    let stale = picker(&core).ticket;
    act(&mut core, PatchAction::SelectAll)?;
    core.patch_action(stale, PatchAction::SelectAll)?;
    act(&mut core, PatchAction::Done)?;
    assert_eq!(shown(&core).id, "patch.preview");
    let first = click(&mut core, "patch.target")?;
    settle(&mut core)?;
    core.assert_power_draft("游戏补丁");
    let i = row(&core, "Content");
    fs::create_dir(game.join("Another"))?;
    act(&mut core, PatchAction::Select(i))?;
    assert!(picker(&core).note.contains("变化"));
    row(&core, "Another");
    let i = row(&core, "Content");
    act(&mut core, PatchAction::Select(i))?;
    assert_eq!(shown(&core).id, "patch.preview");
    assert_ne!(first, shown(&core).revision);
    core.field(GAME, first, "patch.install", String::new())?;
    assert!(!core.patch_jobs.busy());
    assert_eq!(fs::read(target.join("old"))?, b"prior");
    let approved = click(&mut core, "patch.install")?;
    let job = core
        .patch_jobs
        .running(record.install.id)
        .context("missing install job")?;
    assert!(core.patch_reserves(&record) && core.busy());
    assert!(core.power_blocker().is_some());
    core.field(GAME, approved, "patch.install", String::new())?;
    assert_eq!(core.patch_jobs.running(record.install.id), Some(job));
    core.game_action(&id, GameAction::Play)?;
    assert!(!core.pending_launch.contains_key(&id));
    settle(&mut core)?;
    assert!(!core.patch_reserves(&record));
    assert_eq!(fs::read(game.join("old"))?, b"old");
    assert_eq!(fs::read(target.join("old"))?, b"replacement");
    assert_eq!(fs::read(target.join("Data/new"))?, b"new");
    assert_eq!(fs::read(target.join(".hidden"))?, b"hidden");
    assert_eq!(fs::read(target.join("untouched"))?, b"ignore");
    assert!(target.join("Empty").is_dir());
    assert!(core.patch_jobs.review(record.install.id).is_none());
    fs::write(home.join("verified"), [])?;
    Ok(())
}
