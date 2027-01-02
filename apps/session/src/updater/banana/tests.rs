use super::*;

#[test]
fn packer_cannot_reuse_a_stale_route_between_requests() {
    let mut cmd = std::process::Command::new("/bin/sh");
    cmd.args(["-c", "printf first; sleep 2; printf second"]);
    let current = std::cell::Cell::new(true);
    let mut seen = Vec::new();
    let result = Job::silent().run_checked(
        &mut cmd,
        5,
        1024,
        "failed",
        || current.get().then_some(()).ok_or("changed"),
        |chunk| {
            seen.extend_from_slice(chunk);
            current.set(false);
            Ok(())
        },
    );
    assert_eq!(seen, b"first");
    assert_eq!(result, Err("changed"));
}
use std::{fs, path::Path, process::Command, time::Duration};
use wdeck_launcher as launch;

use crate::nup;

pub(super) const TITLE: u64 = 0x0400_0000_0000_1234;

pub(super) fn worker() -> (Job, Receiver<Event>) {
    let (events, rx) = bounded(8);
    (
        Job {
            events,
            cancelled: Arc::new(AtomicBool::new(false)),
        },
        rx,
    )
}

pub(super) fn controlled<T: Send>(
    grant: bool,
    work: impl FnOnce(Job) -> Result<T> + Send,
) -> Result<T> {
    let (job, rx) = worker();
    std::thread::scope(|scope| {
        let task = scope.spawn(move || work(job));
        while let Ok(event) = rx.recv() {
            if let Event::Commit(tx) = event {
                tx.send(if grant { Ok(()) } else { Err(CANCELLED) })
                    .unwrap();
            }
        }
        task.join().unwrap()
    })
}

fn game(tmp: &Path) -> Record {
    let root = tmp.join("test library");
    fs::create_dir(&root).unwrap();
    let entry = PathBuf::from("rom --option.nup");
    fs::write(
        root.join(&entry),
        nup::fixture(TITLE, &[0], &nup::tlv(1, b"test")),
    )
    .unwrap();
    Record {
        install: Installation {
            native_id: Some(TITLE),
            id: Uuid::new_v4(),
            name: "fixture".into(),
            developer: String::new(),
            origin: Some(wdeck_storage::RootIdentity::capture(&root).unwrap()),
            root,
            entry,
            runner: Runner::Emulated(PlatformId::Switch2),
            art: Default::default(),
            vndb_work: None,
            vndb_release: None,
            category: "OTHER".into(),
            details: Default::default(),
            managed: None,
            position_version: 17,
        },
        options: Default::default(),
        steam: None,
        title_override: false,
        art_overrides: 0,
        hidden: false,
        favorite: false,
        last_played: 0,
        added: 0,
        available: true,
    }
}

#[test]
fn title_requires_both_correct_family_and_a_probed_host() {
    let tmp = tempfile::tempdir().unwrap();
    let record = game(tmp.path());
    let mut b = State::default();
    assert_eq!(b.readiness(&record.install), Ready::Unavailable);
    b.data = Some(tmp.path().to_owned());
    assert_eq!(b.readiness(&record.install), Ready::Install);
    let build = Build::fixture(tmp.path(), 1, "#!/bin/sh\nexit 0");
    assert!(!build.supports(0x0100000000000000));
    assert!(!build.supports(TITLE + 1));
    b.selection.active = Some(build);
    assert_eq!(b.readiness(&record.install), Ready::Prepare);
    let lease = b.lease.clone();
    assert!(b.occupied());
    let (job, events) = worker();
    let (permit, _wait) = bounded(1);
    b.task = Some(Task {
        kind: Kind::Switch,
        events,
        cancel: job.cancelled,
        permit: Some(permit),
        committed: false,
        check_after_local: false,
    });
    assert_eq!(b.readiness(&record.install), Ready::Busy);
    b.cancel();
    assert!(!b.cancellable());
    drop(lease);
    assert!(!b.occupied());
}

#[test]
fn cancellation_and_limits_interrupt_even_a_silent_helper() {
    let (job, _rx) = worker();
    let stopped = job.cancelled.clone();
    let cancel = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(120));
        stopped.store(true, Ordering::Release);
    });
    let now = Instant::now();
    let command = &mut Command::new("/bin/sh");
    command.args(["-c", "sleep 30"]);
    assert_eq!(job.output(command, 60, 128, "failed"), Err(CANCELLED));
    cancel.join().unwrap();
    assert!(now.elapsed() < Duration::from_secs(5));
    let mut many = Command::new("/usr/bin/printf");
    many.arg("too-long");
    assert!(worker().0.output(&mut many, 5, 2, "failed").is_err());
}

const SCRIPT: &str = r#"#!/bin/sh
set -eu
test "$HOME" = /home/player
test "$NX_GOVERNOR" = 0
test -f "$2"
test "$2" = '/game/Game [0400000000001234].nup'
if touch "$2" 2>/dev/null; then exit 21; fi
if [ "$1" = --prepare ]; then
    test "$https_proxy" = 'http://127.0.0.1:1080'
    test ! -e /dev/input
    mkdir -p "$XDG_DATA_HOME/banananative/packer/venv"
    echo complete > "$XDG_DATA_HOME/banananative/packer/venv/ready"
    echo 'stage: creating pack'
    echo 'progress 1 2'
    parent="$HOME/Games/BananaNative/packs"
    mkdir -p "$parent/temporary"
    cd "$parent/temporary"
    printf 'format\t1\ntitle_id\t0400000000001234\nmodules\tmain\nromfs\tGame [0400000000001234].nup:base/romfs\n' > pack.tsv
    echo x > main.patched.bin
    touch main.fixups.tsv main.gates.tsv
    echo y > game.tsv
    mv "$parent/temporary" "$parent/0400000000001234"
    echo 'progress 2 2'
else
    test "$1" = /pack
    test -s /pack/pack.tsv
    if touch /pack/game.tsv 2>/dev/null; then exit 22; fi
    if env | grep -q '^https_proxy='; then exit 23; fi
    if env | grep -q '^DISPLAY=' && command -v xdpyinfo >/dev/null; then xdpyinfo >/dev/null; fi
    mkdir -p "$XDG_DATA_HOME/banananative/0400000000001234/save"
    echo save > "$XDG_DATA_HOME/banananative/0400000000001234/save/test.save"
    echo $$ > "$XDG_DATA_HOME/banananative/0400000000001234/host.pid"
    sleep 1
fi
"#;

#[test]
#[ignore = "requires Bubblewrap with user namespaces and an isolated test home"]
fn recovery_waits_for_a_lingering_sandbox_writer() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let stage = slots::stage(dir, Uuid::new_v4()).unwrap().keep();
    let mut cmd = launch::banana::offline();
    launch::banana::guard_stage(&mut cmd, &stage);
    let mut writer = cmd.args(["--", "sleep", "1"]).spawn().unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    while slots::idle(&stage.join(launch::banana::STAGE_OWNER)).is_ok() {
        assert!(Instant::now() < until && writer.try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(10));
    }
    let _lock = slots::lock(dir).unwrap();
    slots::sweep(dir, &[], "app/AppRun");
    assert!(stage.is_dir());
    assert!(writer.wait().unwrap().success());
    slots::sweep(dir, &[], "app/AppRun");
    assert!(!stage.exists());
}

#[test]
#[ignore = "requires Bubblewrap with user namespaces and an isolated test home"]
fn compatible_pack_needs_working_tools_and_rollback_keeps_its_own_copy() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path();
    let r = game(data);
    let old = Build::fixture(data, 1, SCRIPT);
    let new = Build::fixture(data, 2, SCRIPT);
    let proxy = wdeck_proxy::Route::Http {
        endpoint: "http://127.0.0.1:1080".parse().unwrap(),
        no_proxy: "localhost".into(),
    };
    let run = |b| {
        controlled(true, |j| {
            cache::prepare(data, &r.install, b, &j, Some(&proxy), &Default::default())
        })
    };
    let proof = run(&old).unwrap();
    let mut state = State {
        data: Some(data.to_owned()),
        selection: Selection {
            active: Some(new.clone()),
            previous: Some(old.clone()),
        },
        ready: [(r.install.id, Arc::new(proof.clone().into()))].into(),
        ..Default::default()
    };
    let job = Job::silent();
    assert!(proof.matches(&r.install, &new));
    assert!(!tools::ready(&job, data, &state.selection));
    assert_eq!(state.readiness(&r.install), Ready::Prepare);
    let source = old.root(data).join("tools");
    tools::inherit(&job, &source, &new.root(data), &new).unwrap();
    state.tools_ready = tools::ready(&job, data, &state.selection);
    assert_eq!(state.readiness(&r.install), Ready::Ready);
    assert_eq!(run(&new).unwrap(), proof);
    // Simulate damage to the new copy. A compatible pack must not bypass
    // preparing the tools again, and rollback must still work offline.
    fs::remove_file(new.root(data).join("tools/venv/ready")).unwrap();
    assert!(!tools::ready(&job, data, &state.selection));
    assert!(source.join("venv/ready").is_file());
    let recovered = run(&new).unwrap();
    assert!(tools::ready(&job, data, &state.selection));
    assert_eq!(run(&new).unwrap(), recovered);
    assert_eq!(run(&old).unwrap(), recovered);
}

#[test]
#[ignore = "requires Bubblewrap with user namespaces and an isolated test home"]
fn synthetic_nup_is_sandboxed_prepared_launched_and_revalidated() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path();
    let r = game(data);
    let paths = Paths {
        home: data.into(),
        data: data.into(),
        saves: data.join("saves"),
        art: data.join("art"),
        runtime: data.join("run"),
        prefixes: data.join("prefix"),
        bin: data.join("bin"),
        platform: data.join("platform"),
    };
    let b = Build::fixture(data, 1, SCRIPT);
    let proxy = wdeck_proxy::Route::Http {
        endpoint: "http://127.0.0.1:1080".parse().unwrap(),
        no_proxy: "localhost".into(),
    };
    let run = |grant| {
        controlled(grant, |j| {
            cache::prepare(data, &r.install, &b, &j, Some(&proxy), &Default::default())
        })
    };
    assert_eq!(run(false), Err(CANCELLED));
    assert!(cache::load(data).is_empty());
    let proof = run(true).unwrap();
    assert_eq!(cache::load(data).get(&r.install.id), Some(&proof));
    assert_eq!(run(true).unwrap(), proof);
    let mut changed = r.install.clone();
    changed.position_version += 1;
    assert!(!proof.matches(&changed, &b));
    let mut incompatible = b.clone();
    incompatible.compat.push('x');
    assert!(!proof.matches(&r.install, &incompatible));
    let config = cache::launch(&paths, &r, &b, &proof).unwrap();
    let save = config.data.join("save/test.save");
    let pack = config.pack.clone();
    let pid = config.data.join("host.pid");
    let mut handle = launch::launch(&launch::LaunchSpec {
        install_id: r.install.id,
        install_root: r.install.root.clone(),
        entry: r.install.entry.clone(),
        runner: launch::Runner::BananaNative(Box::new(config)),
        working_dir: None,
        args: vec![],
        locale: None,
        prefix_root: paths.prefixes.clone(),
        expected_runtime: None,
        cgroup: None,
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let host = loop {
        if let Some(id) = fs::read_to_string(&pid)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
        {
            break id;
        }
        assert!(
            Instant::now() < deadline && handle.try_wait().unwrap().is_none(),
            "no host PID"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(handle
        .processes()
        .unwrap()
        .iter()
        .any(|p| p.identity.pid == host));
    assert_eq!(
        install::idle(data, &b),
        Err("检测到其他会话仍在使用 Banana，请退出游戏后重试")
    );
    assert!(slots::idle(&pack.join("pack.tsv")).is_err());
    slots::sweep(pack.parent().unwrap(), &[], "pack.tsv");
    assert!(pack.exists());
    assert!(handle.wait().unwrap().success());
    assert!(install::idle(data, &b).is_ok());
    assert_eq!(fs::read(&save).unwrap(), b"save\n");
    let found = wdeck_saves::SaveStore::open(&paths.saves)
        .unwrap()
        .discover(&r.roots(&paths))
        .unwrap();
    assert_eq!(found.len(), 1);
    assert!(found[0].recommended);
    assert_eq!(found[0].selection.base, wdeck_saves::SaveBase::Emulator);
    assert_eq!(found[0].selection.relative, Path::new("save"));
    fs::write(
        r.install.root.join(&r.install.entry),
        nup::fixture(TITLE + 1, &[0], &[]),
    )
    .unwrap();
    assert!(cache::launch(&paths, &r, &b, &proof).is_err());
    assert!(run(true).is_err());
    assert_eq!(fs::read(save).unwrap(), b"save\n");
    assert_eq!(cache::load(data).get(&r.install.id), Some(&proof));
}

#[test]
#[ignore = "requires isolated X11 and a temporary home"]
fn armada_update_center_banana_keeps_online_results_after_local_refresh() -> anyhow::Result<()> {
    anyhow::ensure!(crate::enabled("WD_ISOLATED"));
    let temp = tempfile::tempdir()?;
    let paths = crate::pages::fixture_paths(temp.path())?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(paths, false, tx, updates)?;
    core.updater.banana = State::actor_fixture(&core.paths).0;
    fn finish(core: &mut Core) -> anyhow::Result<()> {
        let end = Instant::now() + Duration::from_secs(6);
        while core.updater.banana.busy() {
            anyhow::ensure!(Instant::now() < end);
            core.poll_banana()?;
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }
    for failed in [false, true] {
        let b = &mut core.updater.banana;
        let current = b.current().unwrap().clone();
        b.begin(Kind::Check { automatic: false }, "checking", move |_, _| {
            Ok(Completed::Checked(if failed {
                Err(PROXY)
            } else {
                Ok(current)
            }))
        });
        finish(&mut core)?;
        let expected = if failed { PROXY } else { "已是最新版本" };
        assert_eq!(core.updater.banana.message, expected);
        core.refresh_update_screen(&Screen::BananaAdvanced);
        finish(&mut core)?;
        assert_eq!(core.updater.banana.message, expected);
        core.updater.banana.network_changed();
        assert!(core.updater.banana.message.is_empty());
    }
    let b = &mut core.updater.banana;
    let next = Build::fixture(&core.paths.data, 3, SCRIPT);
    let release = next.release.clone();
    b.begin(Kind::Check { automatic: false }, "checking", move |_, _| {
        Ok(Completed::Checked(Ok(release)))
    });
    finish(&mut core)?;
    assert!(core.updater.banana.offer(false).is_some());
    let next = Selection {
        active: Some(next),
        previous: None,
    };
    job::atomic_json(&core.paths.data.join("runtimes/banana/active.json"), &next).unwrap();
    core.refresh_update_screen(&Screen::BananaAdvanced);
    finish(&mut core)?;
    assert!(core.updater.banana.message.is_empty());
    assert!(core.updater.banana.offer(false).is_none());
    Ok(())
}

impl State {
    pub(crate) fn actor_fixture(paths: &Paths) -> (Self, Record) {
        let script = SCRIPT
            .lines()
            .filter(|s| !s.contains("https_proxy"))
            .collect::<Vec<_>>()
            .join("\n");
        let selection = Selection {
            active: Some(Build::fixture(&paths.data, 2, &script)),
            previous: Some(Build::fixture(&paths.data, 1, &script)),
        };
        let old = selection
            .previous
            .as_ref()
            .unwrap()
            .root(&paths.data)
            .join("tools/venv");
        fs::create_dir(&old).unwrap();
        fs::write(old.join("ready"), "complete").unwrap();
        job::atomic_json(&paths.data.join("runtimes/banana/active.json"), &selection).unwrap();
        let state = Self {
            data: Some(paths.data.clone()),
            selection,
            ..Self::default()
        };
        (state, game(&paths.home))
    }

    pub(crate) fn waiting_for_games(&self) -> bool {
        self.task.as_ref().is_some_and(|t| t.permit.is_some())
    }
}
