//! Opt-in Linux integration check. See docs/gamepad-runs.md.
//! Runs a disposable Steam-shaped process tree, never an installed client.
#[cfg(not(target_os = "linux"))]
fn main() {}
#[cfg(target_os = "linux")]
fn main() {
    linux::run()
}
#[cfg(target_os = "linux")]
mod linux {
    use std::{
        env, fs,
        io::{Seek, Write},
        os::unix::{fs::PermissionsExt, io::AsRawFd},
        path::PathBuf,
        process::{exit, Command},
        thread,
        time::{Duration, Instant},
    };
    use wdeck_launcher::{
        game_bwrap, guard_freeze, launch, EndDelivery, LaunchSpec, LauncherError, Runner,
        SteamClient, SteamSettings, SteamStatus,
    };

    fn client() {
        let root = PathBuf::from(env::var_os("STEAM_ROOT").unwrap());
        assert_eq!(env::current_exe().unwrap(), root.join("steam"));
        let mut children = Vec::new();
        for app in ["123", "456"] {
            let mut file = tempfile::tempfile().unwrap();
            file.write_all(b"--dev-bind\0/\0/\0").unwrap();
            file.rewind().unwrap();
            let fd = file.as_raw_fd();
            // Match the inherited serialized argument FD used by pressure-vessel.
            assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFD, 0) }, 0);
            children.push(
                Command::new(env::var_os("PRESSURE_VESSEL_BWRAP").unwrap())
                    .arg("--args")
                    .arg(fd.to_string())
                    .arg(root.join("pv-adverb"))
                    .arg("12")
                    .env("SteamAppId", app)
                    .env("SteamGameId", app)
                    .env("STEAM_COMPAT_APP_ID", app)
                    .spawn()
                    .unwrap(),
            );
        }
        let end_first = env::args().any(|arg| arg == "--expect-first-terminated");
        for (index, mut child) in children.into_iter().enumerate() {
            assert_eq!(child.wait().unwrap().success(), !end_first || index != 0);
        }
    }
    pub fn run() {
        let delegated = match env::args().nth(1).as_deref() {
            Some("--guard-freeze") => exit(if guard_freeze() { 0 } else { 1 }),
            Some("--game-bwrap") => game_bwrap(),
            Some("-steamdeck") => return client(),
            Some("--delegated") => true,
            Some("--no-delegation") => false,
            _ => panic!("pass --delegated or --no-delegation in an isolated test environment"),
        };
        assert_eq!(env::var("WDECK_MANAGED").unwrap(), "1");
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        fs::create_dir(root.join("steamapps")).unwrap();
        fs::copy(env::current_exe().unwrap(), root.join("steam")).unwrap();
        fs::copy("/bin/sleep", root.join("pv-adverb")).unwrap();
        let wrapper = root.join("wrapper");
        fs::write(
            &wrapper,
            if delegated {
                "#!/bin/sh\nexec \"$STEAM_ROOT/steam\" -steamdeck -nojoy --expect-first-terminated\n"
            } else {
                "#!/bin/sh\nexec \"$STEAM_ROOT/steam\" -steamdeck -nojoy\n"
            },
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
        let mut client = SteamClient::new(SteamSettings {
            steam_root: root.to_owned(),
            wrapper,
            display: ":19".into(),
        })
        .unwrap();
        let mut game = launch(&LaunchSpec {
            install_id: uuid::Uuid::new_v4(),
            install_root: root.to_owned(),
            working_dir: None,
            entry: "pv-adverb".into(),
            args: vec!["12".into()],
            locale: None,
            prefix_root: root.join("prefix"),
            runner: Runner::Native,
            expected_runtime: None,
            cgroup: None,
        })
        .unwrap();
        let local = game
            .gamepad()
            .expect("uinput and a managed session are required");
        client.start().unwrap();
        let mut verified = std::collections::BTreeMap::new();
        let limit = Instant::now() + Duration::from_secs(4);
        let lease = loop {
            assert!(
                Instant::now() < limit,
                "waiting for two verified containers"
            );
            thread::sleep(Duration::from_millis(50));
            let observation = client.observe().unwrap();
            for r in observation.isolated {
                assert!(!r.members.is_empty());
                assert_eq!(r.can_freeze, delegated);
                assert_eq!(
                    r.freezer.is_some(),
                    delegated && !verified.contains_key(&r.app_id)
                );
                verified.entry(r.app_id.clone()).or_insert(r);
            }
            if verified.len() == 2 {
                break observation.lease.unwrap();
            }
        };
        let members: Vec<_> = game
            .processes()
            .unwrap()
            .iter()
            .map(|p| p.identity)
            .collect();
        assert_eq!(game.controller_members(&members).len(), 1);
        let a = &verified["123"];
        let b = &verified["456"];
        assert_ne!(a.pad.node(), b.pad.node());
        assert_ne!(a.run_id, b.run_id);
        assert!(a.members.iter().all(|p| !b.members.contains(p)));
        for run in verified.values() {
            assert_ne!(local.node(), run.pad.node());
        }
        let first_run = a.run_id;
        let second_run = b.run_id;
        let deadline = || Instant::now() + Duration::from_secs(2);
        assert_eq!(
            client.terminate_game_for(&lease, "456", first_run, deadline()),
            Err(LauncherError::ProcessUnavailable)
        );
        assert_eq!(
            client.terminate_game_for(&lease, "123", uuid::Uuid::new_v4(), deadline()),
            Err(LauncherError::ProcessUnavailable)
        );
        assert_eq!(
            client.terminate_game_for(&lease, "123", first_run, Instant::now()),
            Err(LauncherError::ProcessUnavailable)
        );
        let mut stale = lease.clone();
        stale.client.start_ticks += 1;
        assert_eq!(
            client.terminate_game_for(&stale, "123", first_run, deadline()),
            Err(LauncherError::SteamExternalClient)
        );
        println!("three disjoint controller views verified");
        let mut freezer = game.freezer();
        assert_eq!(freezer.is_some(), delegated);
        if let Some(freezer) = freezer.as_mut() {
            for _ in 0..3 {
                assert!(freezer.freeze());
                assert!(freezer.frozen());
                for r in verified.values_mut() {
                    let f = r.freezer.as_mut().unwrap();
                    assert!(f.freeze());
                    assert!(f.frozen());
                    assert!(f.thaw());
                }
                assert!(freezer.thaw());
            }
            // A missed /proc sample may retire a lease. A later observation
            // can reclaim only that released guard, never the still-held one.
            assert!(client.isolated_runs().iter().all(|r| r.freezer.is_none()));
            let first = verified.get_mut("123").unwrap();
            drop(first.freezer.take());
            let mut renewed = client.isolated_runs();
            assert_eq!(renewed.len(), 2);
            assert_eq!(renewed.iter().filter(|r| r.freezer.is_some()).count(), 1);
            let same = renewed
                .iter_mut()
                .find(|r| r.run_id == first.run_id)
                .unwrap();
            let handle = same.freezer.as_mut().unwrap();
            assert!(handle.freeze() && handle.frozen());
            assert_eq!(
                client.terminate_game_for(&lease, "123", first_run, deadline()),
                Err(LauncherError::ProcessUnavailable)
            );
            assert!(handle.frozen() && handle.thaw());
            println!("three rounds of freeze and thaw plus exclusive reacquisition verified");

            assert_eq!(
                client.terminate_game_for(&lease, "123", first_run, deadline()),
                Ok(EndDelivery::Complete)
            );
            let limit = deadline();
            loop {
                let observation = client.observe().unwrap();
                assert_eq!(observation.lease.as_ref(), Some(&lease));
                assert!(observation.isolated.iter().any(|r| r.run_id == second_run));
                assert!(game.try_wait().unwrap().is_none());
                if !observation
                    .processes
                    .iter()
                    .any(|process| process.app_id.as_deref() == Some("123"))
                {
                    break;
                }
                assert!(Instant::now() < limit, "first Steam game did not exit");
                thread::sleep(Duration::from_millis(30));
            }
            println!("ended one isolated Steam game with the sibling and client still running");
        } else {
            assert_eq!(
                client.terminate_game_for(&lease, "123", first_run, deadline()),
                Err(LauncherError::CgroupUnavailable)
            );
            assert_eq!(client.isolated_runs().len(), 2);
            client.require_ready(&lease).unwrap();
        }
        assert!(game.wait().unwrap().success());
        let deadline = Instant::now() + Duration::from_secs(4);
        while client.status().unwrap() != SteamStatus::Stopped {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(100));
        }
        assert!(client.isolated_runs().is_empty());
    }
}
