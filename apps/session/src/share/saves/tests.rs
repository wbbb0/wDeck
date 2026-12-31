use super::*;
use pages::{shared_save_press as press, SAVES};
use std::io::Write;
use wdeck_saves::player::sharing::Room;

fn finish(core: &mut Core) -> Result<()> {
    while core.share.saves.busy() {
        let call = core.share.events.recv_timeout(Duration::from_secs(10))?;
        call(core);
    }
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn storage_actor_web_save_confirmation_rechecks_revision_and_persists_only_local_change(
) -> Result<()> {
    ensure!(enabled("WD_ISOLATED"));
    if !crate::test_process::isolated()? {
        return Ok(());
    }
    let root = tempfile::tempdir()?;
    let (signals, _signals) = crossbeam_channel::unbounded();
    let (updates, _updates) = crossbeam_channel::unbounded();
    let mut core = Core::create(pages::fixture_paths(root.path())?, false, signals, updates)?;
    let record = pages::shared_save_fixture(&mut core)?;
    let game = game_for(&record, &core.paths).unwrap();
    let source = game.roots.game.join("save");
    fs::create_dir_all(&source)?;
    fs::write(source.join("slot1.sav"), b"old")?;
    fs::write(source.join("slot2.sav"), b"kept")?;
    let live = {
        let store = SaveStore::open(&core.paths.saves)?;
        let guard = store.lock_for(game.install, &game.roots, Some(&game.origin))?;
        let player = store.player(&guard, &game.roots)?;
        let stop = Cancellation::default();
        let export = player.web_export(game.binding, &stop)?;
        let room = Room::new(&store)?;
        let data = room.directory().mkdir("payload".as_ref(), 0o700)?;
        let mut file = data.create_file("slot1.sav".as_ref(), 0o600)?;
        file.write_all(b"new")?;
        file.sync_all()?;
        data.sync()?;
        let index = export
            .items
            .iter()
            .position(|i| i.name.ends_with("slot1.sav"))
            .unwrap();
        let receipt = export.candidate(
            &room,
            Uuid::new_v4(),
            game.title.clone(),
            &[(index, "slot1.sav".into())],
            &stop,
        )?;
        core.save_shared_candidates(vec![receipt])?;
        room.retain();
        player.prepare(&stop)?.locations.remove(0).path
    };
    // Simulate a fresh registry reader. Nothing from the HTTP listener is needed.
    core.share.saves = State::default();
    assert_eq!(core.shared_candidates()?.len(), 1);
    core.game_action(&record.id(), GameAction::Saves)?;
    pages::present_actor(&mut core, SAVES)?;
    let event = core
        .archives
        .events()
        .recv_timeout(Duration::from_secs(10))?;
    let outputs = core.archives.handle(&core.db, event)?;
    core.save_result(outputs)?;
    for key in ["shared-open", "shared-apply", "shared-confirm"] {
        press(&mut core, key)?;
    }
    assert!(core.share.saves.busy());
    // Back while the worker hashes the baseline invalidates the final grant.
    core.back(SAVES)?;
    finish(&mut core)?;
    assert_eq!(fs::read(live.join("slot1.sav"))?, b"old");
    assert_eq!(core.shared_candidates()?.len(), 1);
    core.save_config.enabled = true;
    core.save_config.target = Some(RemotePath {
        key: "fixture".into(),
        revision: 1,
        parts: vec![],
    });
    for key in ["shared-open", "shared-apply", "shared-confirm"] {
        press(&mut core, key)?;
    }
    assert!(core.share.saves.busy());
    // The replacement succeeds but its final pending write is refused.
    // A new registry reader must still offer the same receipt for checking.
    core.db.execute_batch("PRAGMA query_only=ON")?;
    finish(&mut core)?;
    core.db.execute_batch("PRAGMA query_only=OFF")?;
    core.share.saves = State::default();
    assert_eq!(core.shared_candidates()?.len(), 1);
    assert_eq!(fs::read(live.join("slot1.sav"))?, b"new");
    use std::os::unix::fs::MetadataExt;
    let applied = fs::metadata(live.join("slot1.sav"))?.ino();
    for key in ["shared-open", "shared-apply", "shared-confirm"] {
        press(&mut core, key)?;
    }
    finish(&mut core)?;
    assert_eq!(fs::metadata(live.join("slot1.sav"))?.ino(), applied);
    assert_eq!(fs::read(live.join("slot1.sav"))?, b"new");
    assert_eq!(fs::read(live.join("slot2.sav"))?, b"kept");
    assert_eq!(
        core.save_badge(&record).unwrap().kind,
        GameTaskKind::PendingUpload
    );
    core.share.saves = State::default();
    assert!(core.shared_candidates()?.is_empty());
    Ok(())
}
