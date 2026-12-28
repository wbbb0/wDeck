#![cfg(target_os = "linux")]

use std::{
    fs::{self, File, FileTimes},
    os::unix::{
        fs::symlink,
        process::{CommandExt, ExitStatusExt},
    },
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, Instant, SystemTime},
};
use uuid::Uuid;
use wdeck_launcher::{
    discover_steam, launch, launch_checked, resolve_runtime, LaunchSpec, LauncherError, Runner,
    SteamClient, SteamInstallState, SteamSettings, SteamShutdown, SteamStatus,
};

#[path = "launcher/steam_patch.rs"]
mod steam_patch;

fn script(path: &Path, text: &str) {
    // Keep executable writers out of the test process. Concurrent spawns can
    // inherit its open descriptors before exec closes even CLOEXEC handles.
    assert!(Command::new("/bin/sh")
        .args([
            "-c",
            "set -e; printf '%s' \"$2\" > \"$1\"; chmod 755 \"$1\"",
            "fixture"
        ])
        .arg(path)
        .arg(text)
        .status()
        .unwrap()
        .success());
}

fn wait_for<T>(mut task: impl FnMut() -> Option<T>) -> T {
    let limit = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(result) = task() {
            return result;
        }
        assert!(Instant::now() < limit);
        thread::sleep(Duration::from_millis(20));
    }
}

fn spec(root: &Path, entry: &str) -> LaunchSpec {
    LaunchSpec {
        install_id: Uuid::new_v4(),
        install_root: root.to_owned(),
        working_dir: None,
        entry: PathBuf::from(entry),
        args: Vec::new(),
        locale: None,
        prefix_root: root.join("prefix"),
        runner: Runner::Native,
        expected_runtime: None,
        cgroup: None,
    }
}

#[test]
fn a_missing_or_empty_library_index_does_not_prove_other_games_absent() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let apps = root.join("steamapps");
    std::fs::create_dir(&apps).unwrap();
    assert!(!discover_steam(root).unwrap().complete);
    std::fs::write(
        apps.join("libraryfolders.vdf"),
        r#""libraryfolders" { "nonlibrary" "0" }"#,
    )
    .unwrap();
    assert!(!discover_steam(root).unwrap().complete);
    std::fs::write(
        apps.join("libraryfolders.vdf"),
        format!(
            r#""libraryfolders" {{ "0" {{ "path" "{}" }} }}"#,
            root.display()
        ),
    )
    .unwrap();
    assert!(discover_steam(root).unwrap().complete);
    manifest(root, 42, "Download", 256, 100);
    assert!(!discover_steam(root).unwrap().complete);
}

#[test]
fn launches_native_and_java_with_exact_argument_boundaries_and_work_directory() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("日文 directory");
    fs::create_dir_all(root.join("app")).unwrap();
    script(
        &root.join("app/Start Game"),
        "#!/bin/sh\nprintf '%s\n' \"$PWD\" \"$LANG\" \"$@\" > report\n",
    );
    let mut native = spec(&root, "app/Start Game");
    native.locale = Some("ja_JP.UTF-8".into());
    native.args = vec!["two words".into(), "$(touch unrelated)".into(), "".into()];
    let mut run = launch(&native).unwrap();
    assert!(run.wait().unwrap().success());
    let report = fs::read_to_string(root.join("app/report")).unwrap();
    assert!(report.ends_with("/日文 directory/app\nja_JP.UTF-8\ntwo words\n$(touch unrelated)\n\n"));
    assert!(!root.join("app/unrelated").exists());
    assert!(run.prefix().is_none());
    let java = temporary.path().join("java");
    script(&java, "#!/bin/sh\nprintf '%s\n' \"$PWD\" \"$@\" > jvm\n");
    fs::write(root.join("app/サンプル.jar"), []).unwrap();
    let mut managed = spec(&root, "app/サンプル.jar");
    managed.working_dir = Some(PathBuf::from("."));
    managed.args = vec!["arg 1".into()];
    managed.runner = Runner::Java { executable: java };
    assert!(launch(&managed).unwrap().wait().unwrap().success());
    let report = fs::read_to_string(root.join("jvm")).unwrap();
    assert!(report.contains("\n-jar\n"));
    assert!(report.ends_with("/日文 directory/app/サンプル.jar\narg 1\n"));
}

#[test]
fn traversal_and_symlink_outside_install_are_rejected() {
    let temporary = tempfile::tempdir().unwrap();
    let install = temporary.path().join("installation");
    fs::create_dir(&install).unwrap();
    symlink("/bin/true", install.join("escape")).unwrap();
    assert!(matches!(
        launch(&spec(&install, "escape")),
        Err(LauncherError::InvalidEntry)
    ));
    assert!(matches!(
        launch(&spec(&install, "../other")),
        Err(LauncherError::InvalidEntry)
    ));
    script(&install.join("start"), "#!/bin/sh\nexit 0\n");
    symlink("/tmp", install.join("outside")).unwrap();
    let mut spec = spec(&install, "start");
    spec.working_dir = Some("outside".into());
    assert!(matches!(
        launch(&spec),
        Err(LauncherError::InvalidWorkingDirectory)
    ));
}

#[test]
fn rejecting_the_final_launch_lease_does_not_run_the_entry() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path();
    script(
        &root.join("start"),
        "#!/bin/sh\nprintf '%s\\n' invoked >> \"$1\"\n",
    );
    let mut request = spec(root, "start");
    let denied = root.join("denied");
    request.args = vec![denied.to_str().unwrap().into()];
    let mut checks = 0;
    let result = launch_checked(&request, &Default::default(), 800, 600, || {
        checks += 1;
        assert!(!denied.exists());
        Err(LauncherError::InvalidInstall)
    });
    assert!(matches!(result, Err(LauncherError::InvalidInstall)));
    assert_eq!(checks, 1);

    let accepted = root.join("accepted");
    request.args = vec![accepted.to_str().unwrap().into()];
    let mut run = launch_checked(&request, &Default::default(), 800, 600, || {
        assert!(!accepted.exists());
        Ok(())
    })
    .unwrap();
    assert!(run.wait().unwrap().success());
    assert_eq!(fs::read_to_string(accepted).unwrap(), "invoked\n");
    assert!(!denied.exists());
}

#[test]
fn identifies_detached_game_after_launch_wrapper_exits() {
    let temporary = tempfile::tempdir().unwrap();
    script(
        &temporary.path().join("start"),
        "#!/bin/sh\n/usr/bin/setsid /bin/sleep 2 &\necho $! > child\n",
    );
    let mut run = launch(&spec(temporary.path(), "start")).unwrap();
    assert!(run.wait().unwrap().success());
    let child: u32 = fs::read_to_string(temporary.path().join("child"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let evidence = wait_for(|| {
        run.processes()
            .unwrap()
            .into_iter()
            .find(|evidence| evidence.identity.pid == child && evidence.process_group == child)
    });
    assert_eq!(evidence.matched_by, wdeck_launcher::ProcessMatch::RunToken);
    assert!(evidence.identity.start_ticks >= run.identity().root.start_ticks);
}

#[test]
fn a_single_snapshot_identifies_separate_runs_and_their_detached_children() {
    let temporary = tempfile::tempdir().unwrap();
    let first_root = temporary.path().join("first");
    let second_root = temporary.path().join("second");
    fs::create_dir(&first_root).unwrap();
    fs::create_dir(&second_root).unwrap();
    for root in [&first_root, &second_root] {
        script(
            &root.join("start"),
            "#!/bin/sh\n/usr/bin/setsid /bin/sleep 1 &\necho $! > child\n",
        );
    }
    let mut first = launch(&spec(&first_root, "start")).unwrap();
    let mut second = launch(&spec(&second_root, "start")).unwrap();
    assert!(first.wait().unwrap().success());
    assert!(second.wait().unwrap().success());
    let child = |root: &Path| {
        fs::read_to_string(root.join("child"))
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap()
    };
    let first_child = child(&first_root);
    let second_child = child(&second_root);
    let (first_owned, second_owned) = wait_for(|| {
        // Each shell writes the child PID before the detached exec has
        // necessarily completed. Wait for both to be visible in one census.
        let snapshot = wdeck_launcher::ProcessSnapshot::capture().unwrap();
        let first_owned = first.processes_in(&snapshot);
        let second_owned = second.processes_in(&snapshot);
        let ready = first_owned.iter().any(|p| p.identity.pid == first_child)
            && second_owned.iter().any(|p| p.identity.pid == second_child);
        ready.then_some((first_owned, second_owned))
    });
    assert!(first_owned.iter().all(|process| second_owned
        .iter()
        .all(|other| process.identity != other.identity)));
}

#[test]
#[ignore = "requires an isolated cgroup-v2 unit delegated to the test user and WDECK_MANAGED=1"]
fn termination_signals_only_owned_run_in_a_delegated_unit() {
    let temporary = tempfile::tempdir().unwrap();
    script(
        &temporary.path().join("wait"),
        "#!/bin/sh\nexec /bin/sleep 8\n",
    );
    script(
        &temporary.path().join("wait-tree"),
        "#!/bin/sh\n/bin/sleep 8 &\nchild=$!\n/usr/bin/setsid /bin/sleep 8 &\ndetached=$!\nprintf '%s\\n' \"$child\" \"$detached\" > children\nwait \"$child\" \"$detached\"\n",
    );
    let mut requested = launch(&spec(temporary.path(), "wait-tree")).unwrap();
    let mut sibling = launch(&spec(temporary.path(), "wait")).unwrap();
    let intended = requested
        .identity()
        .dedicated_cgroup
        .as_ref()
        .unwrap()
        .clone();
    let sibling_group = sibling
        .identity()
        .dedicated_cgroup
        .as_ref()
        .unwrap()
        .clone();
    assert_ne!(intended, sibling_group);
    let (game_child, detached_child) = wait_for(|| {
        let report = fs::read_to_string(temporary.path().join("children")).ok()?;
        let mut pids = report.lines().map(str::parse::<u32>);
        Some((pids.next()?.ok()?, pids.next()?.ok()?))
    });
    wait_for(|| {
        let members = requested.processes().unwrap();
        (members.iter().any(|member| {
            member.identity.pid == game_child
                && member.process_group == requested.identity().process_group
        }) && members.iter().any(|member| {
            member.identity.pid == detached_child && member.process_group == detached_child
        }))
        .then_some(())
    });
    assert!(requested.can_terminate());
    assert!(sibling.can_terminate());
    assert_eq!(
        requested.terminate_owned(std::time::Instant::now()),
        Err(LauncherError::ProcessUnavailable)
    );
    assert!(requested.try_wait().unwrap().is_none());

    let scope = Path::new("/sys/fs/cgroup").join(intended.trim_start_matches('/'));
    let delegated = scope.parent().unwrap().join("cgroup.procs");
    fs::write(&delegated, detached_child.to_string()).unwrap();
    assert!(!requested.can_terminate());
    assert_eq!(
        requested.terminate_owned(std::time::Instant::now() + std::time::Duration::from_secs(3)),
        Err(LauncherError::ProcessUnavailable)
    );
    assert!(requested.try_wait().unwrap().is_none());
    fs::write(scope.join("cgroup.procs"), detached_child.to_string()).unwrap();

    // This child belongs to the test, not either launched run. Simulate an
    // external process mistakenly migrated into the game's delegated scope.
    let mut foreign = std::process::Command::new("/bin/sleep")
        .arg("8")
        .spawn()
        .unwrap();
    fs::write(scope.join("cgroup.procs"), foreign.id().to_string()).unwrap();
    assert!(!requested.can_terminate());
    assert_eq!(
        requested.terminate_owned(std::time::Instant::now() + std::time::Duration::from_secs(3)),
        Err(LauncherError::ProcessUnavailable)
    );
    assert!(foreign.try_wait().unwrap().is_none());
    assert!(requested.try_wait().unwrap().is_none());
    fs::write(delegated, foreign.id().to_string()).unwrap();

    // A same-session process can join the numeric group without inheriting
    // this launch's identity. Even migration into the scope must not grant it.
    let pgid = libc::pid_t::try_from(requested.identity().process_group).unwrap();
    let mut borrowed_group = std::process::Command::new("/bin/sleep")
        .arg("2")
        .process_group(pgid)
        .spawn()
        .unwrap();
    assert!(!requested.can_terminate());
    fs::write(scope.join("cgroup.procs"), borrowed_group.id().to_string()).unwrap();
    assert_eq!(
        requested.terminate_owned(std::time::Instant::now() + std::time::Duration::from_secs(3)),
        Err(LauncherError::ProcessUnavailable)
    );
    assert!(requested.try_wait().unwrap().is_none());
    assert!(borrowed_group.wait().unwrap().success());

    assert_eq!(
        requested
            .terminate_owned(std::time::Instant::now() + std::time::Duration::from_secs(3))
            .unwrap(),
        wdeck_launcher::EndDelivery::Complete
    );
    let status = wait_for(|| requested.try_wait().unwrap());
    assert!(status.signal() == Some(libc::SIGKILL) || status.code() == Some(128 + libc::SIGKILL));
    wait_for(|| requested.processes().unwrap().is_empty().then_some(()));
    assert!(!requested.can_terminate());
    assert!(sibling.try_wait().unwrap().is_none());
    assert!(foreign.try_wait().unwrap().is_none());
    assert_eq!(
        sibling
            .terminate_owned(std::time::Instant::now() + std::time::Duration::from_secs(3))
            .unwrap(),
        wdeck_launcher::EndDelivery::Complete
    );
    assert_eq!(
        wait_for(|| sibling.try_wait().unwrap()).signal(),
        Some(libc::SIGKILL)
    );

    // An explicit caller-created scope is valid for launch but cannot grant
    // termination authority, even when the sole member is the game process.
    let explicit = scope
        .parent()
        .unwrap()
        .join(format!("wdeck-test-{}.scope", Uuid::new_v4()));
    fs::create_dir(&explicit).unwrap();
    script(
        &temporary.path().join("short"),
        "#!/bin/sh\nexec /bin/sleep 0.2\n",
    );
    let mut borrowed = spec(temporary.path(), "short");
    borrowed.cgroup = Some(explicit.clone());
    let mut borrowed = launch(&borrowed).unwrap();
    assert!(borrowed.freezer().is_none());
    assert!(!borrowed.can_terminate());
    assert_eq!(
        borrowed.terminate_owned(std::time::Instant::now() + std::time::Duration::from_secs(3)),
        Err(LauncherError::CgroupUnavailable)
    );
    assert!(borrowed.wait().unwrap().success());
    fs::remove_dir(explicit).unwrap();
    assert!(foreign.wait().unwrap().success());
}

fn manifest(root: &Path, id: u32, name: &str, flags: u32, build: u32) {
    let base = root.join("steamapps");
    fs::create_dir_all(base.join("common").join(name)).unwrap();
    fs::write(base.join(format!("appmanifest_{id}.acf")), format!(
        "\"AppState\" {{ \"appid\" \"{id}\" \"StateFlags\" \"{flags}\" \"Name\" \"{name}\" \"installdir\" \"{name}\" \"buildid\" \"{build}\" }}"
    )).unwrap();
}

fn binary_info(apps: &[(u32, &str, &str)]) -> Vec<u8> {
    let mut bytes = vec![0x29, 0x44, 0x56, 7, 1, 0, 0, 0];
    bytes.extend_from_slice(&[0; 8]);
    for (id, kind, title) in apps {
        let mut entry = vec![0; 60];
        entry.extend_from_slice(&[0, 0, 0, 0, 0, 0, 1, 0, 0, 0]);
        entry.extend_from_slice(&[1, 2, 0, 0, 0]);
        entry.extend_from_slice(title.as_bytes());
        entry.extend_from_slice(&[0, 1, 3, 0, 0, 0]);
        entry.extend_from_slice(kind.as_bytes());
        entry.extend_from_slice(&[0, 8, 8, 8]);
        bytes.extend_from_slice(&id.to_le_bytes());
        bytes.extend_from_slice(&(entry.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&entry);
    }
    bytes.extend_from_slice(&0_u32.to_le_bytes());
    let table = bytes.len() as u64;
    bytes[8..16].copy_from_slice(&table.to_le_bytes());
    bytes.extend_from_slice(&4_u32.to_le_bytes());
    bytes.extend_from_slice(b"appinfo\0common\0name\0type\0");
    bytes
}

#[test]
fn catalogue_uses_installed_evidence_and_ignores_tools_and_unowned_cache_entries() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("Steam");
    let secondary = temporary.path().join("Steam Library 2");
    let offline = temporary.path().join("Offline Disk");
    manifest(&root, 42, "Store Install", 4, 101);
    manifest(&secondary, 42, "Second Copy", 1028, 99);
    manifest(&root, 100, "Runtime Tool", 4, 55);
    manifest(&root, 102, "Pending", 1, 2);
    fs::write(
        root.join("steamapps/libraryfolders.vdf"),
        format!(
            "// three libraries\n\"libraryfolders\" {{ \"1\" {{ \"path\" \"{}\" }} \"2\" \"{}\" }}",
            secondary.display(),
            offline.display()
        ),
    )
    .unwrap();
    let cache = root.join("appcache/librarycache");
    fs::create_dir_all(cache.join("42/hash")).unwrap();
    fs::create_dir_all(cache.join("999/hash")).unwrap();
    fs::write(cache.join("42/hash/library_capsule.jpg"), b"listing only").unwrap();
    fs::write(cache.join("42_library_hero.jpg"), b"listing only").unwrap();
    fs::write(cache.join("999/hash/library_capsule.jpg"), b"listing only").unwrap();
    fs::write(
        root.join("appcache/appinfo.vdf"),
        binary_info(&[
            (42, "Game", "日本語"),
            (100, "Tool", "Runtime"),
            (102, "Game", "Pending"),
            (999, "Game", "Cache only"),
        ]),
    )
    .unwrap();
    let result = discover_steam(&root).unwrap();
    assert_eq!(result.libraries.len(), 3);
    assert!(!result.complete);
    assert_eq!(result.unclassified, 0);
    assert_eq!(result.games.len(), 1);
    let game = &result.games[0];
    assert_eq!(game.title, "日本語");
    assert_eq!(game.installations.len(), 2);
    assert_eq!(game.installations[1].state, SteamInstallState::Updating);
    assert_eq!(
        game.artwork.portrait.as_ref().unwrap(),
        &cache.join("42/hash/library_capsule.jpg")
    );
    assert_eq!(
        game.artwork.landscape.as_ref().unwrap(),
        &cache.join("42_library_hero.jpg")
    );
}

#[test]
fn checks_both_arm_runtime_manifests_and_build_fingerprint() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path();
    manifest(root, 200, "Proton 11.0 (ARM64)", 4, 11);
    manifest(root, 300, "SteamLinuxRuntime_4-arm64", 4, 33);
    script(
        &root.join("steamapps/common/Proton 11.0 (ARM64)/proton"),
        "#!/bin/sh\nexit 0\n",
    );
    script(
        &root.join("steamapps/common/SteamLinuxRuntime_4-arm64/_v2-entry-point"),
        "#!/bin/sh\nexit 0\n",
    );
    let first = resolve_runtime(root).unwrap();
    assert_eq!(
        (first.proton_build.as_str(), first.runtime_build.as_str()),
        ("11", "33")
    );
    manifest(root, 200, "Proton 11.0 (ARM64)", 1028, 11);
    assert_eq!(resolve_runtime(root), Err(LauncherError::RuntimeUpdating));
    manifest(root, 200, "Proton 11.0 (ARM64)", 4, 12);
    assert_ne!(resolve_runtime(root).unwrap().digest, first.digest);
}

#[test]
fn steam_commands_require_current_ownership_and_idle_evidence() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path();
    fs::create_dir_all(root.join("steamapps/downloading")).unwrap();
    fs::create_dir_all(root.join("logs")).unwrap();
    let old = SystemTime::now() - Duration::from_secs(90);
    for log in ["cloud_log.txt", "content_log.txt"] {
        File::create(root.join("logs").join(log))
            .unwrap()
            .set_times(FileTimes::new().set_modified(old))
            .unwrap();
    }
    let main = root.join("steam");
    let helper = root.join("steamwebhelper");
    for binary in [&main, &helper] {
        assert!(Command::new("/bin/cp")
            .arg("/bin/bash")
            .arg(binary)
            .status()
            .unwrap()
            .success());
    }
    let closed = root.join("close");
    let commands = root.join("commands");
    let wrapper = root.join("wrap");
    script(
        &wrapper,
        &format!(
            "#!/bin/sh
[ \"$1\" = --desktop ] && [ \"$2\" = -nojoy ] && [ \"$STEAM_ROOT\" = '{}' ] || exit 2
case \"$*\" in
  *-shutdown*) echo shutdown >> '{}'; touch '{}'; exit 0;;
  *steam://*) printf '%s\\n' \"$@\" >> '{}'; SteamAppId=42 SteamGameId=42 /bin/sleep 1.2 &
    exec '{}' -c 'for i in {{1..80}}; do [ -e \"$1\" ] && exit 0; /bin/sleep .05; done' wdeck '{}' -steamdeck -nojoy -ifrunning \"$@\";;
esac
exec '{}' -c '
\"$3\" -c \"echo ready > \\\"$4\\\"; for i in {{1..100}}; do [ -f \\\"$5\\\" ] && exit 0; /bin/sleep .05; done\" wdeck -steamdeck -nojoy
\"$1\" -c \"for i in {{1..140}}; do [ -e \\\"$2\\\" ] && exit 0; /bin/sleep .05; done\" &
for i in {{1..140}}; do [ -e \"$2\" ] && wait && exit 0; /bin/sleep .05; done' wdeck '{}' '{}' '{}' '{}' '{}' -steamdeck -nojoy
",
            root.display(),
            commands.display(),
            closed.display(),
            commands.display(),
            main.display(),
            root.join("forwarded").display(),
            main.display(),
            helper.display(),
            closed.display(),
            main.display(),
            root.join("updating").display(),
            root.join("updated").display()
        ),
    );
    let settings = SteamSettings {
        steam_root: root.to_owned(),
        wrapper,
        display: ":19".into(),
    };
    let mut steam = SteamClient::new(settings.clone()).unwrap();
    assert_eq!(steam.start().unwrap(), SteamStatus::Starting);
    // The startup UI runs under the same binary and token as its parent.
    // Neither process is a safe command target until the child exits.
    wait_for(|| root.join("updating").exists().then_some(()));
    assert_eq!(steam.status().unwrap(), SteamStatus::Starting);
    assert_eq!(steam.open_app("42"), Err(LauncherError::SteamNotReady));
    assert!(!commands.exists());
    fs::write(root.join("updated"), "").unwrap();
    wait_for(|| matches!(steam.status().unwrap(), SteamStatus::Ready { .. }).then_some(()));
    let mut other = SteamClient::new(settings).unwrap();
    assert_eq!(other.start(), Err(LauncherError::SteamExternalClient));
    assert_eq!(
        other.shutdown(false),
        Err(LauncherError::SteamExternalClient)
    );
    assert_eq!(
        other.open_app("42"),
        Err(LauncherError::SteamExternalClient)
    );
    assert_eq!(
        other.show_install("42"),
        Err(LauncherError::SteamExternalClient)
    );
    assert!(!commands.exists());
    assert_eq!(
        steam.shutdown(false),
        Err(LauncherError::SteamActivityUnknown)
    );
    fs::write(
        root.join("steamapps/libraryfolders.vdf"),
        format!(
            r#""libraryfolders" {{ "0" {{ "path" "{}" }} }}"#,
            root.display()
        ),
    )
    .unwrap();
    assert_eq!(steam.shutdown(true), Err(LauncherError::SteamActiveGame));
    fs::write(root.join("steamapps/downloading/active"), "busy").unwrap();
    assert_eq!(steam.shutdown(false), Err(LauncherError::SteamBusy));
    let launch = steam.open_app("42").unwrap();
    wait_for(|| {
        fs::read_to_string(&commands)
            .ok()
            .filter(|data| data.contains("steam://rungameid/42"))
    });
    // Armada execs the very same binary to forward URIs. Force the overlap
    // to last through both snapshots, even on a fast development machine.
    wait_for(|| {
        let comm = fs::read_to_string(format!("/proc/{}/comm", launch.request.pid)).ok()?;
        (comm.trim() == "steam").then_some(())
    });
    assert_eq!(
        steam.status().unwrap(),
        SteamStatus::Ready {
            client: launch.client
        }
    );
    assert_eq!(other.status().unwrap(), SteamStatus::External);
    assert!(steam
        .owned_processes()
        .unwrap()
        .iter()
        .all(|p| p.evidence.identity != launch.request));
    // A lookalike request, even with the same token and parent, is not ours.
    let environment = fs::read(format!("/proc/{}/environ", launch.client.pid)).unwrap();
    let token = environment
        .split(|byte| *byte == 0)
        .find_map(|item| item.strip_prefix(b"WDECK_STEAM_CLIENT_ID="))
        .unwrap();
    let mut lookalike = Command::new(&main)
        .args([
            "-c",
            "read -r line",
            "wdeck",
            "-steamdeck",
            "-nojoy",
            "-ifrunning",
        ])
        .env("WDECK_STEAM_CLIENT_ID", std::str::from_utf8(token).unwrap())
        .env("DISPLAY", ":19")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    assert_eq!(steam.status().unwrap(), SteamStatus::External);
    drop(lookalike.stdin.take());
    lookalike.wait().unwrap();
    fs::write(root.join("forwarded"), "").unwrap();
    let owned = wait_for(|| {
        steam
            .owned_processes()
            .ok()
            .filter(|owned| owned.len() >= 3)
    });
    assert!(owned
        .iter()
        .any(|process| process.app_id.as_deref() == Some("42")));
    assert!(
        owned
            .iter()
            .filter(|process| process.app_id.is_none())
            .count()
            >= 2
    );
    fs::remove_file(root.join("steamapps/downloading/active")).unwrap();
    assert_eq!(steam.shutdown(false), Err(LauncherError::SteamActiveGame));
    wait_for(|| {
        steam
            .processes_for_launch(&launch)
            .ok()
            .filter(Vec::is_empty)
    });
    for reason in [
        LauncherError::SystemUpdating,
        LauncherError::SystemActivityUnknown,
    ] {
        assert_eq!(
            steam.shutdown_checked(false, || Err(reason.clone())),
            Err(reason)
        );
        assert!(!closed.exists());
        assert!(matches!(steam.status().unwrap(), SteamStatus::Ready { .. }));
    }
    assert_eq!(
        steam.shutdown_checked(false, || Ok(())).unwrap(),
        SteamShutdown::Requested
    );
    wait_for(|| (steam.poll_shutdown().unwrap() == SteamShutdown::Complete).then_some(()));
    assert!(closed.is_file());
}
