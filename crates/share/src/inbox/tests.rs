use super::*;
use std::fs;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

mod pressure;

#[derive(Default)]
struct Policy {
    denied: Arc<AtomicBool>,
    active: Arc<AtomicUsize>,
    occupied: Mutex<Vec<PathBuf>>,
}
struct Permit(Arc<AtomicBool>, Arc<AtomicUsize>);
impl Authority for Policy {
    fn protected(&self) -> Result<Vec<PathBuf>> {
        Ok(lock(&self.occupied).clone())
    }
    fn reserve(&self, paths: &[PathBuf]) -> Result<Box<dyn Lease>> {
        assert!(!paths.is_empty());
        self.active.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(Permit(self.denied.clone(), self.active.clone())))
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        self.1.fetch_sub(1, Ordering::SeqCst);
    }
}
impl Lease for Permit {
    fn commit(&self) -> Result<()> {
        if self.0.load(Ordering::SeqCst) {
            Err(Failure::Expired)
        } else {
            Ok(())
        }
    }
}
fn setup(home: &Path, policy: Arc<Policy>) -> Inbox {
    let state = home.join("state");
    if !state.exists() {
        Dir::open(home)
            .unwrap()
            .mkdir("state".as_ref(), 0o700)
            .unwrap();
    }
    Inbox::open(
        home,
        &state,
        &[home.join("Downloads/Inbox"), home.join("Inbox")],
        policy,
    )
    .unwrap()
}
fn api(inbox: &Inbox, value: Value) -> Result<Value> {
    inbox.request(serde_json::from_value(value).unwrap())
}
fn begin(inbox: &Inbox, name: &str, count: usize, bytes: usize, directory: bool) -> String {
    let value = json!({"op":"begin","request":Uuid::new_v4(),"parent":ROOT,"name":name,"directory":directory,"count":count,"bytes":bytes});
    let first = api(inbox, value.clone()).unwrap();
    assert_eq!(api(inbox, value).unwrap(), first);
    first["group"].as_str().unwrap().into()
}
fn slot(inbox: &Inbox, group: &str, index: usize) -> String {
    api(inbox, json!({"op":"slot","group":group,"index":index})).unwrap()["ticket"]
        .as_str()
        .unwrap()
        .into()
}
fn single(inbox: &Inbox, name: &str) -> String {
    let group = begin(inbox, name, 1, 4, false);
    api(
        inbox,
        json!({"op":"manifest","group":group,"offset":0,"files":[{"path":name,"size":4}]}),
    )
    .unwrap();
    api(inbox, json!({"op":"seal","group":group})).unwrap();
    let ticket = slot(inbox, &group, 0);
    inbox.upload(&ticket, 4, &mut &b"data"[..]).unwrap();
    group
}

#[test]
fn never_take_over_an_existing_directory_or_replacement() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let existing = home.join("Downloads/Inbox");
    fs::create_dir_all(&existing).unwrap();
    fs::write(existing.join("private"), b"mine").unwrap();
    let policy = Arc::new(Policy::default());
    let inbox = setup(home, policy.clone());
    assert_eq!(inbox.path(), home.join("Inbox"));
    drop(inbox);
    let inbox = setup(home, policy.clone());
    fs::rename(inbox.path(), home.join("old")).unwrap();
    fs::create_dir(inbox.path()).unwrap();
    assert!(api(&inbox, json!({"op":"list","id":ROOT})).is_err());
    drop(inbox);
    assert!(Inbox::open(home, &home.join("state"), &[home.join("Inbox")], policy).is_err());
    assert_eq!(fs::read(existing.join("private")).unwrap(), b"mine");
}

#[test]
fn complete_group_only_retry_and_lost_receipt() {
    let tmp = tempfile::tempdir().unwrap();
    let policy = Arc::new(Policy::default());
    let inbox = setup(tmp.path(), policy.clone());
    let group = begin(&inbox, "folder", 4, 7, true);
    let page = json!({"op":"manifest","group":group,"offset":0,"files":[{"path":"a/b.exe","size":4},{"path":"c","size":3}]});
    api(&inbox, page.clone()).unwrap();
    api(&inbox, page).unwrap();
    assert!(api(&inbox, json!({"op":"seal","group":group})).is_err());
    api(&inbox,json!({"op":"manifest","group":group,"offset":2,"files":[{"path":"empty","size":0,"directory":true},{"path":"zero","size":0}]})).unwrap();
    api(&inbox, json!({"op":"seal","group":group})).unwrap();
    let finish = json!({"op":"finish","group":group});
    let short = slot(&inbox, &group, 0);
    assert!(inbox.upload(&short, 4, &mut &b"bad"[..]).is_err());
    assert!(inbox.upload(&short, 4, &mut &b"data"[..]).is_err());
    let ticket = slot(&inbox, &group, 0);
    inbox.upload(&ticket, 4, &mut &b"data"[..]).unwrap();
    assert_eq!(
        api(&inbox, json!({"op":"slot","group":group,"index":0})).unwrap()["done"],
        true
    );
    assert!(api(&inbox, finish.clone()).is_err());
    assert_eq!(fs::read_dir(inbox.path()).unwrap().count(), 0);
    inbox
        .upload(&slot(&inbox, &group, 1), 3, &mut &b"two"[..])
        .unwrap();
    inbox
        .upload(&slot(&inbox, &group, 3), 0, &mut io::empty())
        .unwrap();
    let done = api(&inbox, finish.clone()).unwrap();
    assert_eq!(done["state"], "done", "{done}");
    assert_eq!(done["completed"], 3);
    assert_eq!(done["received"], 7);
    assert_eq!(api(&inbox, finish).unwrap(), done);
    assert_eq!(policy.active.load(Ordering::SeqCst), 0);
    assert!(inbox.path().join("folder/empty").is_dir());
    let exe = inbox.path().join("folder/a/b.exe");
    assert_eq!(fs::read(&exe).unwrap(), b"data");
    assert_eq!(fs::metadata(exe).unwrap().mode() & 0o111, 0);
}

#[test]
fn resume_slot_checks_renew_idle_time_but_passive_and_invalid_queries_do_not() {
    let tmp = tempfile::tempdir().unwrap();
    let inbox = setup(tmp.path(), Arc::default());
    let group = begin(&inbox, "resume", 3, 3, true);
    let files = ["one", "two", "three"].map(|name| json!({"path":name,"size":1}));
    api(
        &inbox,
        json!({"op":"manifest","group":group,"offset":0,"files":files}),
    )
    .unwrap();
    api(&inbox, json!({"op":"seal","group":group})).unwrap();
    for index in 0..2 {
        inbox
            .upload(&slot(&inbox, &group, index), 1, &mut b"x".as_slice())
            .unwrap();
    }
    let status = || api(&inbox, json!({"op":"status","group":group})).unwrap();
    // A recovery scan can take longer than five minutes overall.
    for index in 0..2 {
        inbox.uploads.elapse(&group, Duration::from_secs(200));
        inbox.sweep();
        assert_eq!(status()["state"], "ready");
        assert_eq!(
            api(&inbox, json!({"op":"slot","group":group,"index":index})).unwrap()["done"],
            true
        );
    }
    inbox.uploads.elapse(&group, Duration::from_secs(200));
    inbox.sweep();
    assert_eq!(status()["completed"], 2);
    let _ticket = slot(&inbox, &group, 2);
    inbox.uploads.elapse(&group, Duration::from_secs(200));
    inbox.sweep();
    assert_eq!(status()["state"], "ready");
    assert!(api(&inbox, json!({"op":"slot","group":group,"index":3})).is_err());
    inbox.uploads.elapse(&group, Duration::from_secs(101));
    inbox.sweep();
    assert_eq!(status()["state"], "cancelled");
    assert!(!inbox.path().join("resume").exists());
}

#[test]
fn manifest_rejects_alias_prefix_escape_and_private_names() {
    let tmp = tempfile::tempdir().unwrap();
    let inbox = setup(tmp.path(), Arc::default());
    for bad in [
        "a",
        "A/child",
        "a/child",
        "../gone",
        "/absolute",
        "bad\\child",
        ".wdeck-file-actions/tmp",
        "a//b",
    ] {
        let group = begin(&inbox, "game", 2, 0, true);
        let value = json!({"op":"manifest","group":group,"offset":0,"files":[{"path":"a","size":0},{"path":bad,"size":0}]});
        let error = api(&inbox, value).expect_err(bad);
        let status = api(&inbox, json!({"op":"status","group":group})).unwrap();
        assert_eq!(status["state"], "failed");
        assert!(status["message"].is_string());
        let Failure::UploadFailed { cause, receipt } = error else {
            panic!("manifest failure did not include a receipt");
        };
        assert_eq!(receipt, status);
        assert_eq!(status["message"], cause.message());
        assert_eq!(
            api(&inbox, json!({"op":"cancel","group":group})).unwrap(),
            status
        );
    }
    assert_eq!(fs::read_dir(inbox.path()).unwrap().count(), 0);
}

#[test]
fn cancellation_revocation_and_name_collision_preserve_external_objects() {
    let tmp = tempfile::tempdir().unwrap();
    let policy = Arc::new(Policy::default());
    let inbox = setup(tmp.path(), policy.clone());
    let group = single(&inbox, "first");
    let cancelled = api(&inbox, json!({"op":"cancel","group":group})).unwrap();
    assert_eq!(
        api(&inbox, json!({"op":"finish","group":group})).unwrap(),
        cancelled
    );
    assert!(!inbox.path().join("first").exists());
    let group = single(&inbox, "second");
    fs::write(inbox.path().join("SECOND"), b"keep").unwrap();
    assert_eq!(
        api(&inbox, json!({"op":"finish","group":group})).unwrap()["state"],
        "failed"
    );
    assert_eq!(fs::read(inbox.path().join("SECOND")).unwrap(), b"keep");
    let group = single(&inbox, "third");
    policy.denied.store(true, Ordering::SeqCst);
    assert_eq!(
        api(&inbox, json!({"op":"finish","group":group})).unwrap()["state"],
        "failed"
    );
    policy.denied.store(false, Ordering::SeqCst);
    let group = single(&inbox, "fourth");
    inbox.revoke();
    assert!(api(&inbox, json!({"op":"finish","group":group})).is_err());
    inbox.sweep();
    assert_eq!(policy.active.load(Ordering::SeqCst), 0);
    assert_eq!(fs::read_dir(inbox.path()).unwrap().count(), 1);
}

#[test]
fn previous_page_and_retry_reuse_the_cursor_until_the_directory_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let inbox = setup(tmp.path(), Arc::default());
    for i in 0..=2 * PAGE {
        fs::write(inbox.path().join(i.to_string()), b"x").unwrap();
    }
    let one = api(&inbox, json!({"op":"list","id":ROOT})).unwrap();
    let previous = json!({"op":"list","id":ROOT,"cursor":one["next"]});
    let two = api(&inbox, previous.clone()).unwrap();
    let three = api(&inbox, json!({"op":"list","id":ROOT,"cursor":two["next"]})).unwrap();
    assert_eq!(three["items"].as_array().unwrap().len(), 1);
    assert_eq!(api(&inbox, previous.clone()).unwrap(), two);
    fs::write(inbox.path().join("extra"), b"new").unwrap();
    assert!(api(&inbox, previous).is_err());
}

#[test]
fn cursor_and_file_ids_detect_version_changes() {
    use std::os::unix::fs::symlink;
    let tmp = tempfile::tempdir().unwrap();
    let inbox = setup(tmp.path(), Arc::default());
    for i in 0..=PAGE {
        fs::write(inbox.path().join(i.to_string()), b"old").unwrap();
    }
    symlink(tmp.path(), inbox.path().join("outside")).unwrap();
    let page = api(&inbox, json!({"op":"list","id":ROOT})).unwrap();
    assert!(!page["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|i| i["name"] == "outside"));
    let item = &page["items"][0];
    let id = item["id"].as_str().unwrap();
    let mut read = inbox.download(Resource::File, id).unwrap();
    let path = inbox.path().join(item["name"].as_str().unwrap());
    fs::rename(&path, tmp.path().join("held")).unwrap();
    fs::write(path, b"new").unwrap();
    assert!(inbox.download(Resource::File, id).is_err());
    assert!(read.reader.read(&mut [0; 3]).is_err());
    assert!(api(&inbox, json!({"op":"list","id":ROOT,"cursor":page["next"]})).is_err());
}

#[test]
fn new_folder_replay_and_session_occupancy() {
    let tmp = tempfile::tempdir().unwrap();
    let policy = Arc::new(Policy::default());
    let inbox = setup(tmp.path(), policy.clone());
    let request = json!({"op":"edit","action":"mkdir","request":Uuid::new_v4(),"ids":[],"parent":ROOT,"name":"Game"});
    let first = api(&inbox, request.clone()).unwrap();
    assert_eq!(api(&inbox, request).unwrap(), first);
    assert!(inbox.path().join("Game").is_dir());
    lock(&policy.occupied).push(inbox.path().join("Game"));
    let page = api(&inbox, json!({"op":"list","id":ROOT})).unwrap();
    let row = &page["items"][0];
    assert!(!row["actions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a == "trash"));
    assert!(api(
        &inbox,
        json!({"op":"edit","action":"trash","request":Uuid::new_v4(),"ids":[row["id"]]})
    )
    .is_err());
    assert!(inbox.path().join("Game").is_dir());
}

#[test]
fn directory_threshold_and_batched_replay_do_not_publish_placeholders() {
    let tmp = tempfile::tempdir().unwrap();
    let inbox = setup(tmp.path(), Arc::default());
    for count in [16_383usize, 16_384] {
        let group = begin(&inbox, "batch", count, 0, true);
        for offset in (0..count).step_by(64) {
            let files = (offset..(offset + 64).min(count))
                .map(|n| json!({"path":format!("{n}.bin"),"size":0}))
                .collect::<Vec<_>>();
            let page = json!({"op":"manifest","group":group,"offset":offset,"files":files});
            api(&inbox, page.clone()).unwrap();
            if offset == 128 {
                api(&inbox, page).unwrap();
            }
        }
        let sealed = api(&inbox, json!({"op":"seal","group":group})).unwrap();
        assert_eq!(sealed["message"].is_string(), count >= 16_384);
        assert!(api(&inbox, json!({"op":"finish","group":group})).is_err());
        assert_eq!(
            api(&inbox, json!({"op":"cancel","group":group})).unwrap()["state"],
            "cancelled"
        );
        assert!(!inbox.path().join("batch").exists());
    }
}

#[test]
fn concurrent_slots_progress_cancellation_and_scope_release() {
    use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
    struct Paused {
        sent: bool,
        started: SyncSender<()>,
        resume: Receiver<()>,
    }
    impl Read for Paused {
        fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
            if self.sent {
                self.started.send(()).unwrap();
                self.resume.recv().unwrap();
                return Ok(0);
            }
            self.sent = true;
            b[..4].copy_from_slice(b"data");
            Ok(4)
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    let policy = Arc::new(Policy::default());
    let inbox = setup(tmp.path(), policy.clone());
    let group = begin(&inbox, "game", 2, 8, true);
    let page = json!({"op":"manifest","group":group,"offset":0,"files":[{"path":"nested/a","size":4},{"path":"nested/b","size":4}]});
    api(&inbox, page).unwrap();
    api(&inbox, json!({"op":"seal","group":group})).unwrap();
    let first = slot(&inbox, &group, 0);
    assert!(matches!(
        api(&inbox, json!({"op":"slot","group":group,"index":0})),
        Err(Failure::Busy)
    ));
    let (started, wait) = sync_channel(1);
    let (resume, paused) = sync_channel(1);
    let mut body = Paused {
        sent: false,
        started,
        resume: paused,
    };
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| inbox.upload(&first, 4, &mut body));
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(inbox.transfers()[0].received, 4);
        inbox
            .upload(&slot(&inbox, &group, 1), 4, &mut &b"data"[..])
            .unwrap();
        assert_eq!(inbox.transfers()[0].received, 8);
        assert!(api(&inbox, json!({"op":"finish","group":group})).is_err());
        api(&inbox, json!({"op":"cancel","group":group})).unwrap();
        assert_eq!(policy.active.load(Ordering::SeqCst), 1);
        resume.send(()).unwrap();
        assert!(worker.join().unwrap().is_err());
    });
    assert_eq!(policy.active.load(Ordering::SeqCst), 0);
    assert_eq!(inbox.transfers()[0].status, "cancelled");
    assert!(!inbox.path().join("game").exists());
}

#[test]
fn four_slots_across_groups_then_fair_reuse() {
    let tmp = tempfile::tempdir().unwrap();
    let inbox = setup(tmp.path(), Arc::default());
    let make = |name: &str| {
        let group = begin(&inbox, name, 5, 0, true);
        let files = (0..5)
            .map(|n| json!({"path":n.to_string(),"size":0}))
            .collect::<Vec<_>>();
        api(
            &inbox,
            json!({"op":"manifest","group":group,"offset":0,"files":files}),
        )
        .unwrap();
        api(&inbox, json!({"op":"seal","group":group})).unwrap();
        group
    };
    let a = make("one");
    let b = make("two");
    let tickets = (0..4).map(|i| slot(&inbox, &a, i)).collect::<Vec<_>>();
    assert!(matches!(
        api(&inbox, json!({"op":"slot","group":b,"index":0})),
        Err(Failure::Busy)
    ));
    inbox.upload(&tickets[0], 0, &mut io::empty()).unwrap();
    assert!(matches!(
        api(&inbox, json!({"op":"slot","group":a,"index":4})),
        Err(Failure::Busy)
    ));
    let other = slot(&inbox, &b, 0);
    inbox.upload(&other, 0, &mut io::empty()).unwrap();
    inbox
        .upload(&slot(&inbox, &a, 4), 0, &mut io::empty())
        .unwrap();
    inbox.revoke();
    inbox.sweep();
    assert_eq!(fs::read_dir(inbox.path()).unwrap().count(), 0);
}

#[test]
fn zip_ticket_pins_nested_versions_and_opens_members_on_demand() {
    let tmp = tempfile::tempdir().unwrap();
    let inbox = setup(tmp.path(), Arc::default());
    let folder = inbox.path().join("game");
    fs::create_dir(&folder).unwrap();
    for i in 0..160 {
        fs::write(folder.join(i.to_string()), b"old").unwrap();
    }
    let page = api(&inbox, json!({"op":"list","id":ROOT})).unwrap();
    let make = || api(&inbox, json!({"op":"zip","ids":[page["items"][0]["id"]]})).unwrap();
    let ticket = make();
    let mut ok = Vec::new();
    inbox
        .archive(ticket["ticket"].as_str().unwrap())
        .unwrap()
        .write(&mut ok)
        .unwrap();
    assert!(ok.starts_with(b"PK"));
    let stale = make();
    fs::rename(folder.join("0"), tmp.path().join("old")).unwrap();
    fs::write(folder.join("0"), b"new").unwrap();
    let stale = inbox.archive(stale["ticket"].as_str().unwrap()).unwrap();
    assert!(stale.write(&mut io::sink()).is_err());
}
