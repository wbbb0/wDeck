use super::*;
use std::{
    fs,
    os::unix::fs::{symlink, PermissionsExt},
    sync::atomic::{AtomicBool, Ordering},
};
use wdeck_storage::{prepare, ImportMode, ImportPlan, JobState, Published, WorkOptions};

struct Policy {
    install: Installation,
    job: Mutex<Job>,
    excluded: Mutex<Vec<PathBuf>>,
    busy: AtomicBool,
}
impl Authority for Policy {
    fn installations(&self) -> Result<Vec<Installation>> {
        Ok(vec![self.install.clone()])
    }
    fn publication(&self, game: &Installation, _: &Cancellation) -> Result<Publication> {
        self.current(game)?;
        Ok(Publication {
            job: lock(&self.job).clone(),
            excluded: lock(&self.excluded).clone(),
        })
    }
    fn current(&self, game: &Installation) -> Result<()> {
        if self.busy.load(Ordering::SeqCst) || game != &self.install {
            Err(Failure::Busy)
        } else {
            Ok(())
        }
    }
}

const ELF: &[u8] = b"\x7fELFgame";
fn fixture() -> (tempfile::TempDir, Arc<Policy>, Games) {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("input");
    let library = temp.path().join("library");
    fs::create_dir(&library).unwrap();
    for name in [
        "play",
        "bin/a.so",
        "bin/b.so",
        "bin/lib/c.so",
        "old.so",
        "private/d.so",
        "pfx/f.so",
        "config/user.ini",
        "save/slot.sav",
        "other/x.so",
    ] {
        let path = source.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, ELF).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let id = Uuid::new_v4();
    let library_origin = RootIdentity::capture(&library).unwrap();
    let root = library.join("OTHER/Example");
    let mut job = Job {
        id,
        generation: 1,
        state: JobState::Pending,
        plan: ImportPlan {
            source,
            library_root: library.clone(),
            destination: Some("OTHER/Example".into()),
            mode: ImportMode::Copy,
        },
        source_kind: None,
        prepared: None,
        published: None,
        issue: None,
        target_root: Some(library_origin.clone()),
    };
    let prepared = prepare(&job, &WorkOptions::default(), &Cancellation::default()).unwrap();
    fs::create_dir_all(library.join("OTHER")).unwrap();
    fs::rename(
        library
            .join(".wdeck-staging")
            .join(id.to_string())
            .join("payload"),
        &root,
    )
    .unwrap();
    let origin = RootIdentity::capture(&root).unwrap();
    job.published = Some(Published {
        job_id: id,
        path: root.clone(),
        source_retained: true,
        entries: prepared.entries.clone(),
        origin: origin.clone(),
    });
    job.prepared = Some(prepared);
    job.state = JobState::Published;
    let install = Installation {
        id,
        name: "Example".into(),
        position: 0,
        root,
        origin,
        library,
        library_origin,
        entry: "play".into(),
        kind: EntryKind::NativeExecutable,
    };
    let policy = Arc::new(Policy {
        install,
        job: Mutex::new(job),
        excluded: Mutex::new(vec!["old.so".into(), "BIN/lib".into()]),
        busy: AtomicBool::new(false),
    });
    let games = Games::new(policy.clone());
    (temp, policy, games)
}
fn list(games: &Games, id: &str) -> Value {
    games
        .request(Request::List {
            id: id.into(),
            cursor: None,
        })
        .unwrap()
}
fn id(page: &Value, name: &str) -> String {
    page["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["name"] == name)
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .into()
}

#[test]
fn only_selected_verified_binary_files_and_no_mutations() {
    let (_temp, policy, games) = fixture();
    let root = &policy.install.root;
    fs::write(root.join("new.so"), ELF).unwrap();
    let game = id(&list(&games, "games"), "Example");
    let page = list(&games, &game);
    assert_eq!(page["items"].as_array().unwrap().len(), 2);
    let play = id(&page, "play");
    let bin = list(&games, &id(&page, "bin"));
    assert_eq!(bin["items"].as_array().unwrap().len(), 2);
    assert!(games.download(Resource::Preview, &play).is_err());
    assert!(games
        .request(Request::Cancel {
            group: play.clone()
        })
        .is_err());
    assert!(games.upload(&play, 0, &mut io::empty()).is_err());
    let mut buf = Vec::new();
    let mut stream = games.download(Resource::File, &play).unwrap();
    stream.reader.read_to_end(&mut buf).unwrap();
    assert_eq!(buf, ELF);
    let ticket = games
        .request(Request::Zip {
            ids: vec![id(&bin, "a.so"), id(&bin, "b.so")],
            all: false,
        })
        .unwrap();
    let mut zip = Vec::new();
    games
        .archive(ticket["ticket"].as_str().unwrap())
        .unwrap()
        .write(&mut zip)
        .unwrap();
    assert!(zip.windows(8).any(|v| v == b"bin/b.so"));
    games.revoke();
    assert!(stream.reader.rewind().is_err());
    assert!(games.download(Resource::File, &play).is_err());
}

#[test]
fn stale_same_size_and_renamed_files_new_exclusions_and_active_games() {
    let (temp, policy, games) = fixture();
    let root = &policy.install.root;
    let game = id(&list(&games, "games"), "Example");
    let page = list(&games, &game);
    let bin = id(&page, "bin");
    let files = list(&games, &bin);
    let a = id(&files, "a.so");
    let b = id(&files, "b.so");
    let zip = games
        .request(Request::Zip {
            ids: vec![a.clone(), b.clone()],
            all: false,
        })
        .unwrap();
    let archive = games.archive(zip["ticket"].as_str().unwrap()).unwrap();
    fs::write(root.join("bin/b.so"), b"\x7fELFedit").unwrap();
    assert!(archive.write(&mut Vec::new()).is_err());
    assert!(games.download(Resource::File, &b).is_err());
    let changed = list(&games, &bin);
    assert_eq!(changed["items"][1]["actions"], json!([]));
    lock(&policy.excluded).push("bin/a.so".into());
    assert!(games.download(Resource::File, &a).is_err());
    policy.busy.store(true, Ordering::SeqCst);
    assert_eq!(list(&games, &game)["items"], json!([]));
    policy.busy.store(false, Ordering::SeqCst);
    let play = id(&page, "play");
    fs::rename(root.join("play"), temp.path().join("moved")).unwrap();
    symlink(temp.path().join("moved"), root.join("play")).unwrap();
    assert!(games.download(Resource::File, &play).is_err());
    lock(&policy.job).prepared = None;
    assert_eq!(list(&games, &game)["items"], json!([]));
    assert_eq!(list(&games, "games")["items"][0]["name"], "Example");
}
