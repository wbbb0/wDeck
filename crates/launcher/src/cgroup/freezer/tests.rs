use super::*;
use crate::{launch, LaunchSpec, Runner};
use std::os::unix::fs::PermissionsExt;
use uuid::Uuid;

const OWNER_PATH: &str = "WDECK_TEST_FREEZER_OWNER_PATH";

fn reenter(test: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    let suite = module_path!().split_once("::").unwrap().1;
    command.arg("--exact").arg(format!("{suite}::{test}"));
    command
}

#[test]
fn guard_child() {
    if std::env::var_os(FREEZER_FD).is_some() {
        assert!(guard_freeze());
    }
}

#[test]
fn guard_owner() {
    if let Some(path) = std::env::var_os(OWNER_PATH) {
        let request = File::options().read(true).write(true).open(path).unwrap();
        let mut command = reenter("guard_child");
        let mut guard = Guard::start(&mut command, &request).unwrap();
        wait_until(|| {
            guard.read_progress().unwrap();
            (guard.progress == FROZEN).then_some(())
        })
        .unwrap();
        // The test kills this process without running Rust destructors.
        thread::sleep(Duration::from_secs(10));
        assert!(guard.stop().unwrap().success());
    }
}

#[test]
#[ignore = "requires an isolated delegated cgroup-v2 unit"]
fn guard_thaws_when_its_owner_is_killed() {
    let directory = crate::cgroup::delegated_root().unwrap();
    let scope = OwnedScope::create(&directory, Uuid::new_v4()).unwrap();
    let files = FreezeFiles::open(&scope).unwrap();
    let mut child = reenter("guard_owner")
        .env(OWNER_PATH, scope.path.join("cgroup.freeze"))
        .process_group(0)
        .spawn()
        .unwrap();
    let frozen = wait_until(|| files.is_frozen().then_some(())).is_some();
    let group = i32::try_from(child.id()).unwrap();
    assert_eq!(unsafe { libc::kill(-group, libc::SIGKILL) }, 0);
    child.wait().unwrap();
    assert!(frozen);
    assert!(wait_until(|| files.is_released().then_some(())).is_some());
}

#[test]
#[ignore = "requires an isolated delegated cgroup-v2 unit and WDECK_MANAGED=1"]
fn freezes_only_verified_members_and_recovers_if_the_guard_dies() {
    let install = tempfile::tempdir().unwrap();
    let entry = install.path().join("launch");
    fs::write(
        &entry,
        "#!/bin/sh\n/usr/bin/setsid /bin/sleep 12 &\n".to_owned()
            + "child=$!\nprintf '%s\\n' \"$child\" > child\nwait \"$child\"\n",
    )
    .unwrap();
    fs::set_permissions(entry, fs::Permissions::from_mode(0o700)).unwrap();
    let mut game = launch(&LaunchSpec {
        install_id: Uuid::new_v4(),
        install_root: install.path().to_owned(),
        working_dir: None,
        entry: "launch".into(),
        args: vec![],
        locale: None,
        prefix_root: install.path().join("prefix"),
        runner: Runner::Native,
        expected_runtime: None,
        cgroup: None,
    })
    .unwrap();
    let game_child = wait_until(|| {
        let value = fs::read_to_string(install.path().join("child")).ok()?;
        let pid = value.trim().parse().ok()?;
        (process::info(pid)?.pgrp == pid).then_some(pid)
    })
    .unwrap();
    let mut freezer = game.freezer().unwrap();
    assert!(game.freezer().is_none());
    let path = freezer.scope.path.clone();
    let files = FreezeFiles::open(&freezer.scope).unwrap();
    let sibling = OwnedScope::create(path.parent().unwrap(), Uuid::new_v4()).unwrap();
    fs::write(sibling.path.join("cgroup.procs"), game_child.to_string()).unwrap();
    assert!(!freezer.freeze_with(&mut reenter("guard_child")));
    assert!(!freezer.pending());
    fs::write(path.join("cgroup.procs"), game_child.to_string()).unwrap();

    let mut detached = Command::new("/bin/sleep")
        .arg("12")
        .env(GAME_TOKEN, game.identity().run_id.to_string())
        .spawn()
        .unwrap();
    assert!(!freezer.freeze_with(&mut reenter("guard_child")));
    assert!(!freezer.pending());
    detached.kill().unwrap();
    detached.wait().unwrap();

    set_request(&files.request, true).unwrap();
    assert!(!freezer.freeze_with(&mut reenter("guard_child")));
    assert!(!freezer.pending());
    assert_eq!(request_state(&files.request), Some(true));
    set_request(&files.request, false).unwrap();
    wait_until(|| files.is_released().then_some(())).unwrap();

    assert!(freezer.freeze_with(&mut reenter("guard_child")));
    assert!(freezer.freeze());
    assert!(freezer.pending());
    assert!(freezer.thaw());
    assert!(freezer.thaw());
    assert!(files.is_released());

    assert!(!freezer.freeze_with(Command::new("/bin/sleep").arg("12")));
    assert!(!freezer.pending());
    assert!(files.is_released());

    assert!(freezer.freeze_with(&mut reenter("guard_child")));
    let mut foreign = Command::new("/bin/sleep").arg("12").spawn().unwrap();
    fs::write(path.join("cgroup.procs"), foreign.id().to_string()).unwrap();
    assert!(!freezer.frozen());
    assert!(!freezer.pending());
    assert!(files.is_released());
    assert!(!freezer.freeze_with(&mut reenter("guard_child")));
    foreign.kill().unwrap();
    foreign.wait().unwrap();

    assert!(freezer.freeze_with(&mut reenter("guard_child")));
    let guard = freezer.active.as_mut().unwrap().guard.as_mut().unwrap();
    guard.child.kill().unwrap();
    guard.child.wait().unwrap();
    assert!(!freezer.frozen());
    assert!(!freezer.pending());
    assert!(files.is_released());

    assert!(freezer.freeze_with(&mut reenter("guard_child")));
    drop(freezer);
    assert!(files.is_released());
    assert!(game.freezer().is_some());
    // Only this test's two launched processes are in this scope.
    fs::write(path.join("cgroup.kill"), "1").unwrap();
    game.wait().unwrap();
}
