use super::*;
use std::{fs, os::unix::fs::PermissionsExt};

struct Policy {
    game: Game,
    choices: Mutex<Option<Arc<Choices>>>,
    candidate: Mutex<Option<Candidate>>,
}
impl Authority for Policy {
    fn games(&self) -> Result<Vec<Game>> {
        Ok(vec![self.game.clone()])
    }
    fn check(&self, game: &Game, upload: bool) -> Result<()> {
        if game != &self.game || upload && lock(&self.candidate).is_some() {
            return Err(Failure::Expired);
        }
        Ok(())
    }
    fn choices(&self, _: &Game, items: Arc<Choices>) -> Result<()> {
        if let Some(old) = lock(&self.choices).replace(items) {
            old.revoke()
        }
        Ok(())
    }
    fn expire_choices(&self) {
        let mut choices = lock(&self.choices);
        if choices.as_ref().is_some_and(|c| !c.live()) {
            *choices = None
        }
    }
    fn retained(&self, id: Uuid) -> Result<bool> {
        Ok(lock(&self.candidate).as_ref().is_some_and(|c| c.id == id))
    }
    fn record(
        &self,
        game: &Game,
        candidate: Candidate,
        selected: Vec<Arc<AtomicBool>>,
    ) -> Result<()> {
        self.check(game, true)?;
        if !selected.iter().all(|v| v.load(Ordering::Acquire)) {
            return Err(Failure::Invalid);
        }
        *lock(&self.candidate) = Some(candidate);
        Ok(())
    }
}

fn fixture(emulated: bool) -> (tempfile::TempDir, Arc<Policy>, Saves) {
    let temp = tempfile::tempdir().unwrap();
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let game = temp.path().join("game");
    let install = Uuid::new_v4();
    fs::create_dir_all(game.join("save")).unwrap();
    fs::write(game.join("save/slot1.sav"), b"old").unwrap();
    fs::write(game.join("save/config.ini"), b"mixed").unwrap();
    fs::write(game.join("save/credentials.json"), b"never").unwrap();
    let emulator = emulated.then(|| {
        temp.path()
            .join("emulation")
            .join(install.to_string())
            .join("banana")
    });
    let game = Game {
        install,
        title: "Example".into(),
        binding: [9; 32],
        origin: RootIdentity::capture(&game).unwrap(),
        roots: SaveRoots {
            game,
            entry_dir: None,
            prefix: None,
            emulator,
        },
    };
    let policy = Arc::new(Policy {
        game,
        choices: Mutex::default(),
        candidate: Mutex::default(),
    });
    let service = Saves::new(temp.path().join("saves"), policy.clone(), Arc::default());
    (temp, policy, service)
}

fn query(service: &Saves, q: Value) -> Result<Value> {
    service.request(serde_json::from_value(q).unwrap())
}
fn list(service: &Saves, id: &str) -> Value {
    query(service, json!({"op":"list","id":id})).unwrap()
}
fn first(page: &Value) -> &str {
    page["items"][0]["id"].as_str().unwrap()
}
fn send(service: &Saves, page: &Value, request: Uuid) -> String {
    send_item(service, page, request, 0)
}
fn send_item(service: &Saves, page: &Value, request: Uuid, index: usize) -> String {
    let item = &page["items"][index];
    let start = json!({"op":"begin","request":request,"parent":page["id"],"name":item["name"],"directory":false,"count":1,"bytes":3});
    let group = query(service, start.clone()).unwrap()["group"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(query(service, start).unwrap()["group"], group);
    query(service,json!({"op":"manifest","group":group,"offset":0,"files":[{"path":item["name"],"size":3,"target":item["id"]}]})).unwrap();
    query(service, json!({"op":"seal","group":group})).unwrap();
    let slot = query(service, json!({"op":"slot","group":group,"index":0})).unwrap();
    service
        .upload(slot["ticket"].as_str().unwrap(), 3, &mut b"new".as_slice())
        .unwrap();
    group
}

#[test]
fn listings_are_lazy_and_snapshot_readers_never_hold_a_game_lease() {
    let (_temp, policy, service) = fixture(false);
    let root = list(&service, "saves");
    assert!(!service.root.exists());
    let game = &policy.game;
    let store = SaveStore::open(&service.root).unwrap();
    let guard = store
        .lock_for(game.install, &game.roots, Some(&game.origin))
        .unwrap();
    assert!(query(&service, json!({"op":"list","id":first(&root)})).is_err());
    drop(guard);
    let view = list(&service, first(&root));
    assert_eq!(view["items"].as_array().unwrap().len(), 1);
    assert!(!view.to_string().contains("config") && !view.to_string().contains("credentials"));
    assert_eq!(view, list(&service, first(&root)));
    let mut read = service.download(Resource::File, first(&view)).unwrap();
    let _guard = store
        .lock_for(game.install, &game.roots, Some(&game.origin))
        .unwrap();
    let mut bytes = Vec::new();
    read.reader.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"old");
    let approved = lock(&policy.choices).as_ref().unwrap().items[0]
        .allowed
        .clone();
    approved.store(true, Ordering::Release);
    let mixed = list(&service, view["id"].as_str().unwrap());
    assert_eq!(mixed["items"].as_array().unwrap().len(), 2);
    let mut read = service.download(Resource::File, first(&mixed)).unwrap();
    approved.store(false, Ordering::Release);
    assert!(read.reader.read_to_end(&mut bytes).is_err());
    assert!(service.download(Resource::File, first(&mixed)).is_err());
}

#[test]
fn two_returns_cannot_replace_one_another_and_revoke_preserves_completed_receipt() {
    let (_temp, policy, service) = fixture(false);
    let view = list(&service, first(&list(&service, "saves")));
    let first_group = send(&service, &view, Uuid::new_v4());
    let other_group = send(&service, &view, Uuid::new_v4());
    assert!(lock(&policy.candidate).is_none());
    for (group, expected) in [
        (&first_group, "done"),
        (&first_group, "done"),
        (&other_group, "failed"),
    ] {
        assert_eq!(
            query(&service, json!({"op":"finish","group":group})).unwrap()["state"],
            expected
        );
    }
    let receipt = lock(&policy.candidate).clone().unwrap();
    service.revoke();
    assert!(service.download(Resource::File, first(&view)).is_err());
    let game = &policy.game;
    let store = SaveStore::open(&service.root).unwrap();
    let guard = store
        .lock_for(game.install, &game.roots, Some(&game.origin))
        .unwrap();
    let player = store.player(&guard, &game.roots).unwrap();
    let report = player
        .web_restore(game.binding, &receipt, &Cancellation::default(), || Ok(()))
        .unwrap();
    assert_eq!(
        fs::read(report.locations[0].path.join("slot1.sav")).unwrap(),
        b"new"
    );
}

#[test]
fn emulator_exposes_only_anonymous_group_archives_with_companions() {
    let (_temp, policy, service) = fixture(true);
    let game = &policy.game;
    let store = SaveStore::open(&service.root).unwrap();
    let guard = store
        .lock_for(game.install, &game.roots, Some(&game.origin))
        .unwrap();
    let base = game.roots.emulator.as_ref().unwrap();
    let account = "save_user_00112233445566778899aabbccddeeff";
    fs::create_dir(base.join(account)).unwrap();
    fs::write(base.join(account).join("slot.dat"), b"test").unwrap();
    fs::write(base.join(format!("{account}.size")), b"four").unwrap();
    fs::write(base.join("save_device.size"), b"orphan").unwrap();
    drop(guard);
    let view = list(&service, first(&list(&service, "saves")));
    assert_eq!(view["items"].as_array().unwrap().len(), 1);
    assert!(!view.to_string().contains(account));
    assert!(service.download(Resource::File, first(&view)).is_err());
    let ticket = query(&service, json!({"op":"zip","ids":[first(&view)]})).unwrap();
    let mut out = Vec::new();
    service
        .archive(ticket["ticket"].as_str().unwrap())
        .unwrap()
        .write(&mut out)
        .unwrap();
    let text = String::from_utf8_lossy(&out);
    assert!(!text.contains(account) && text.contains("save.size") && text.contains("slot.dat"));
}

#[test]
fn idle_expiry_reclaims_the_room_and_revokes_active_reads_and_staged_returns() {
    let (_temp, policy, service) = fixture(false);
    let page = list(&service, first(&list(&service, "saves")));
    let approval = lock(&policy.choices).as_ref().unwrap().items[0]
        .allowed
        .clone();
    approval.store(true, Ordering::Release);
    let view = list(&service, page["id"].as_str().unwrap());
    let mut mixed = service.download(Resource::File, first(&view)).unwrap();
    let mut public = service.download(Resource::File, first(&page)).unwrap();
    let pending = send(&service, &page, Uuid::new_v4());
    let mut buf = [0; 1];
    mixed.reader.read_exact(&mut buf).unwrap();
    let (weak, expiry) = {
        let index = lock(&service.index);
        let view = index.views.front().unwrap();
        (Arc::downgrade(view), view.created + LIFETIME)
    };
    service.update_views(None, expiry - Duration::from_millis(1));
    assert!(approval.load(Ordering::Acquire));
    service.update_views(None, expiry);
    assert!(lock(&service.index).views.is_empty());
    assert!(lock(&policy.choices).is_none());
    assert!(!approval.load(Ordering::Acquire));
    assert!(weak.upgrade().is_none());
    assert!(mixed.reader.read_exact(&mut buf).is_err());
    assert!(public.reader.read_exact(&mut buf).is_err());
    assert_eq!(
        query(&service, json!({"op":"finish","group":pending})).unwrap()["state"],
        "failed"
    );
    assert!(lock(&policy.candidate).is_none());
    assert_eq!(
        fs::read_dir(service.root.join(".web-exchange"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn replacing_a_view_does_not_leave_its_approved_files_readable() {
    let (_temp, policy, service) = fixture(false);
    let root = list(&service, "saves");
    let first_page = list(&service, first(&root));
    let approval = lock(&policy.choices).as_ref().unwrap().items[0]
        .allowed
        .clone();
    approval.store(true, Ordering::Release);
    let page = list(&service, first_page["id"].as_str().unwrap());
    let retained = service.view(first(&page)).unwrap();
    let mut reader = service
        .download(Resource::File, first(&page))
        .unwrap()
        .reader;
    let mut buf = [0; 1];
    reader.read_exact(&mut buf).unwrap();
    fs::write(
        service
            .root
            .join(policy.game.install.to_string())
            .join("player/game/save/slot1.sav"),
        b"changed",
    )
    .unwrap();
    let replacement = list(&service, first(&root));
    assert_ne!(first_page["id"], replacement["id"]);
    assert!(retained.live().is_err());
    assert!(!approval.load(Ordering::Acquire));
    assert!(reader.read_exact(&mut buf).is_err());
    let choices = lock(&policy.choices);
    assert!(choices.as_ref().unwrap().live());
    assert!(!choices.as_ref().unwrap().items[0]
        .allowed
        .load(Ordering::Acquire));
}

#[test]
fn aliases_are_portable_and_stable_for_zip_and_exact_return_target() {
    let (_temp, policy, service) = fixture(false);
    let nested = policy.game.roots.game.join("save/private-profile");
    fs::create_dir(&nested).unwrap();
    fs::write(nested.join("slot1.sav"), b"other").unwrap();
    let root = list(&service, "saves");
    let public = list(&service, first(&root));
    assert_eq!(public["items"][0]["name"], "slot1.sav");
    let approved = lock(&policy.choices)
        .as_ref()
        .unwrap()
        .items
        .iter()
        .find(|c| c.label.contains("private-profile"))
        .unwrap()
        .allowed
        .clone();
    approved.store(true, Ordering::Release);
    let page = list(&service, first(&root));
    assert!(!page.to_string().contains("private-profile"));
    let items = page["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let picked = items
        .iter()
        .position(|item| item["name"] == "slot1 (2).sav")
        .unwrap();
    assert_eq!(items[1 - picked]["name"], "slot1.sav");
    let ids = items
        .iter()
        .map(|item| item["id"].clone())
        .collect::<Vec<_>>();
    let ticket = query(&service, json!({"op":"zip","ids":ids})).unwrap();
    let mut out = Vec::new();
    service
        .archive(ticket["ticket"].as_str().unwrap())
        .unwrap()
        .write(&mut out)
        .unwrap();
    let zip = String::from_utf8_lossy(&out);
    assert!(
        zip.contains("slot1.sav")
            && zip.contains("slot1 (2).sav")
            && !zip.contains("private-profile")
    );
    let mut file = service
        .download(Resource::File, ids[picked].as_str().unwrap())
        .unwrap();
    assert_eq!(file.name, "slot1 (2).sav");
    let mut bytes = Vec::new();
    file.reader.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"other");
    approved.store(false, Ordering::Release);
    assert_eq!(public, list(&service, first(&root)));
    approved.store(true, Ordering::Release);
    assert_eq!(page, list(&service, first(&root)));
    let group = send_item(&service, &page, Uuid::new_v4(), picked);
    assert_eq!(
        query(&service, json!({"op":"finish","group":group})).unwrap()["state"],
        "done"
    );
    let receipt = lock(&policy.candidate).clone().unwrap();
    assert_eq!(
        receipt.changes[0].name,
        "game/save/private-profile/slot1.sav"
    );
    let store = open_store(&service.root).unwrap();
    let game = &policy.game;
    let guard = store
        .lock_for(game.install, &game.roots, Some(&game.origin))
        .unwrap();
    let player = store.player(&guard, &game.roots).unwrap();
    let restored = player
        .web_restore(game.binding, &receipt, &Cancellation::default(), || Ok(()))
        .unwrap();
    let live = &restored.locations[0].path;
    assert_eq!(fs::read(live.join("slot1.sav")).unwrap(), b"old");
    assert_eq!(
        fs::read(live.join("private-profile/slot1.sav")).unwrap(),
        b"new"
    );
}

#[test]
fn aliases_skip_folded_collisions_and_keep_long_names_portable() {
    let mut names = Names::default();
    assert_eq!(names.take("Slot.sav").unwrap(), "Slot.sav");
    assert_eq!(names.take("slot (2).sav").unwrap(), "slot (2).sav");
    assert_eq!(names.take("slot.SAV").unwrap(), "slot (3).SAV");
    let long = format!("{}.sav", "白".repeat(83));
    assert_eq!(names.take(&long).unwrap(), long);
    assert!(leaf(&names.take(&long).unwrap()).is_ok());
}
