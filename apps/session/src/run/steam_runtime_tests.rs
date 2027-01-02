use super::*;
use std::os::unix::fs::PermissionsExt;

// Each route gets its own home. The fixture must neither consult the user's
// profiles nor change the environment shared by other tests.
pub(super) fn armada_routes() -> anyhow::Result<bool> {
    use wdeck_proxy::{Scope, Settings};
    anyhow::ensure!(crate::enabled("WD_ISOLATED"));
    const CASE: &str = "WD_TEST_ARMADA_ROUTE";
    if std::env::var_os(CASE).is_some() {
        return Ok(true);
    }
    let thread = thread::current();
    for route in ["direct", "proxy"] {
        let home = tempfile::tempdir()?;
        // A forked sleep briefly inherits the fake updater's "steam" comm.
        // Use bash's timed read so this fixture never fabricates a third client.
        anyhow::ensure!(std::process::Command::new("mkfifo")
            .arg(home.path().join("timer"))
            .status()?
            .success());
        let config = home.path().join("config");
        fs::create_dir_all(config.join("wdeck"))?;
        let mut settings = Settings::legacy();
        if route == "proxy" {
            let id = settings.put_profile(None, "fixture", "http://proxy.test:7890")?;
            settings.assign(Scope::Steam, Some(&id))?;
        }
        fs::write(
            config.join("wdeck/proxy.json"),
            serde_json::to_vec(&settings)?,
        )?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--ignored", "--exact", thread.name().unwrap()])
            .env(CASE, route)
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", &config)
            .env("XDG_RUNTIME_DIR", home.path())
            .env("GAMESCOPE_WAYLAND_DISPLAY", "gamescope-primary")
            .output()?;
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{route}: {output:?}"
        );
    }
    Ok(false)
}

pub(super) const WRAPPER: &str = r#"#!/bin/bash
exec 3<>"$HOME/timer" || exit 2
[[ $1 == -nojoy && -z ${GAMESCOPE_WAYLAND_DISPLAY+x} ]] || exit 2
if [[ $2 == -ifrunning ]]; then
    [[ $# == 3 ]] || exit 2
elif [[ $WD_TEST_ARMADA_ROUTE == proxy ]]; then
    [[ $# == 3 && $2 == -bootstrapperproxy && $3 == proxy.test:7890 && $https_proxy == http://proxy.test:7890 ]] || exit 2
else
    [[ $# == 1 && -z ${https_proxy+x} ]] || exit 2
fi
"#;

#[test]
#[ignore = "uses fake Steam binaries in a private PID namespace"]
fn armada_ready_client_relaunches_without_dropping_the_new_bootstrap() -> anyhow::Result<()> {
    if !armada_routes()? {
        return Ok(());
    }
    ready_client_relaunch(false)?;
    ready_client_relaunch(true)
}

fn ready_client_relaunch(request_before_poll: bool) -> anyhow::Result<()> {
    let fixture = tempfile::tempdir()?;
    let root = fixture.path();
    fs::create_dir(root.join("steamapps"))?;
    fs::copy("/bin/bash", root.join("steam"))?;
    fs::copy("/bin/bash", root.join("steamwebhelper"))?;
    let wrapper = root.join("wrapper");
    fs::write(
        &wrapper,
        [
            WRAPPER,
            r#"
if [[ $2 == -ifrunning ]]; then
    printf '%s\n' "$3" >>"$STEAM_ROOT/uris"
    exit 0
fi
exec "$STEAM_ROOT/steam" -c '
    cd "$STEAM_ROOT"
    if [[ ! -e launched ]]; then
        : >launched
        ./steamwebhelper -c "for i in {1..250}; do [[ -e restart ]] && exit 0; read -r -t .02 -u 3; done"
        exit 42
    fi
    ./steamwebhelper -c "for i in {1..250}; do [[ -e finish ]] && exit 0; read -r -t .02 -u 3; done"
    exit 0
' fixture "$@"
"#,
        ]
        .concat(),
    )?;
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700))?;
    let mut steam = Steam {
        client: Some(SteamClient::new(SteamSettings {
            steam_root: root.to_owned(),
            wrapper,
            display: ":199".into(),
        })?),
        ..Steam::default()
    };
    let (tx, rx) = crossbeam_channel::unbounded();
    let limit = Instant::now() + Duration::from_secs(3);
    let mut requests = String::new();
    let mut launch = |steam: &mut Steam, app: &str| -> anyhow::Result<()> {
        steam.start(
            Some(SteamOpen {
                task: app.into(),
                app: app.into(),
                installed: true,
                expected_root: None,
                deadline: limit,
            }),
            &tx,
        )?;
        requests.push_str(&format!("steam://rungameid/{app}\n"));
        while Instant::now() < limit
            && fs::read_to_string(root.join("uris")).ok().as_ref() != Some(&requests)
        {
            steam.poll(&tx)?;
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(fs::read_to_string(root.join("uris"))?, requests);
        assert!(rx
            .try_iter()
            .any(|update| matches!(update, Update::Dispatched(task) if task == app)));
        Ok(())
    };
    launch(&mut steam, "42")?;
    let old = steam.lease.clone().expect("first client became ready");
    launch(&mut steam, "43")?;
    assert_eq!(steam.lease.as_ref(), Some(&old));
    fs::write(root.join("restart"), b"update completed")?;
    if request_before_poll {
        while !launch::process_exited(old.client) {
            assert!(Instant::now() < limit);
            thread::sleep(Duration::from_millis(5));
        }
        launch(&mut steam, "44")?;
    }
    while steam.lease.as_ref() == Some(&old) && Instant::now() < limit {
        steam.poll(&tx)?;
        thread::sleep(Duration::from_millis(10));
    }
    assert!(steam.live);
    assert!(steam.client.is_some());
    while steam.lease.is_none() && Instant::now() < limit {
        steam.poll(&tx)?;
        thread::sleep(Duration::from_millis(10));
    }
    let replacement = steam.lease.clone().expect("replacement became ready");
    assert_ne!(old.client, replacement.client);
    assert_eq!(old.generation, replacement.generation);
    assert!(steam.client.as_ref().unwrap().require_ready(&old).is_err());
    steam.client.as_ref().unwrap().require_ready(&replacement)?;
    fs::write(root.join("finish"), b"done")?;
    // Reap or detach the fake client before the private namespace ends.
    while steam.live && Instant::now() < limit {
        steam.poll(&tx)?;
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!steam.live);
    Ok(())
}

#[test]
#[ignore = "uses a paused Steam control wrapper in a private PID namespace"]
fn armada_unfinished_shutdown_blocks_only_the_next_launch() -> anyhow::Result<()> {
    use std::{
        fs::{File, FileTimes},
        time::SystemTime,
    };
    if !armada_routes()? {
        return Ok(());
    }
    let fixture = tempfile::tempdir()?;
    let home = fixture.path();
    let steam_root = home.join(".local/share/Steam");
    let root = steam_root.as_path();
    let package = root.join("package");
    fs::create_dir_all(&package)?;
    let manifest = "steam_client_linux_arm64_stable_linuxarm64";
    fs::write(package.join(format!("{manifest}.installed")), b"VERSION=3")?;
    fs::write(
        package.join(format!("{manifest}.manifest")),
        br#""linuxarm64" {"version" "41"}"#,
    )?;

    fs::create_dir(root.join("steamapps"))?;
    fs::write(
        root.join("steamapps/libraryfolders.vdf"),
        format!(
            r#""libraryfolders" {{ "0" {{ "path" "{}" }} }}"#,
            root.display()
        ),
    )?;
    fs::create_dir(root.join("logs"))?;
    let old = SystemTime::now() - Duration::from_secs(90);
    for log in ["cloud_log.txt", "content_log.txt"] {
        File::create(root.join("logs").join(log))?.set_times(FileTimes::new().set_modified(old))?;
    }
    fs::copy("/bin/bash", root.join("steam"))?;
    let wrapper = root.join("wrapper");
    fs::write(
        &wrapper,
        [
            WRAPPER,
            r#"
cd "$STEAM_ROOT"
if [[ $2 == -ifrunning && $3 == -shutdown ]]; then
    echo $$ >control
    for i in {1..500}; do [[ -e resume ]] && exit 0; read -r -t .02 -u 3; done
    exit 2
fi
echo "[2026-12-26 04:31:06] Download skipped: /steam_client_linux_arm64_stable_linuxarm64 version 44, installed version 41, existing pending version 44" >>logs/bootstrap_log.txt
exec ./steam -c 'for i in {1..500}; do [[ -e quit ]] && exit 0; read -r -t .02 -u 3; done' steam "$@" -clientbeta linux_arm64_stable
"#,
        ]
        .concat(),
    )?;
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700))?;
    let settings = SteamSettings {
        steam_root: root.to_owned(),
        wrapper,
        display: ":199".into(),
    };
    let mut steam = Steam {
        client: Some(SteamClient::new(settings.clone())?),
        ..Default::default()
    };
    let (tx, rx) = crossbeam_channel::unbounded();
    let deadline = Instant::now() + Duration::from_secs(5);
    let tick = || {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    };
    steam.start(None, &tx)?;
    while !steam.ready {
        tick();
        steam.poll(&tx)?;
    }
    let mut watch = rx
        .try_iter()
        .find_map(|e| match e {
            Update::SteamWatch(w) => Some(w),
            _ => None,
        })
        .unwrap();
    assert_eq!(watch.poll(), Some(launch::steam_update::Phase::Pending));
    let lease = steam.lease.clone().unwrap();
    crate::updater::Center::check_pending_timeout(home, &lease, &watch);
    let local = launch::steam_update::inspect(home, Some(&lease), Some(&watch)).unwrap();
    let pending = Box::new(launch::steam_update::Pending::offer(&lease, &watch, &local).unwrap());
    assert_eq!(
        steam.close(false, Some((Instant::now(), pending.clone())), &tx),
        Err(launch::LauncherError::SteamNotReady)
    );
    steam.lease.as_mut().unwrap().generation = Uuid::new_v4();
    assert_eq!(
        steam.close(false, Some((deadline, pending.clone())), &tx),
        Err(launch::LauncherError::SteamNotReady)
    );
    steam.lease = Some(lease);
    assert_eq!(
        steam.close(true, Some((deadline, pending)), &tx),
        Err(launch::LauncherError::SteamActiveGame)
    );
    assert!(!steam.shutdown && steam.restart.is_none() && !root.join("control").exists());
    let main = steam.lease.as_ref().unwrap().client;
    let request = steam.client.as_mut().unwrap().shutdown(false)?;
    assert_eq!(request, SteamShutdown::Requested);
    steam.shutdown_state(request, &tx);
    while !fs::read_to_string(root.join("control")).is_ok_and(|s| !s.is_empty()) {
        tick();
    }
    let control =
        launch::inspect_process(fs::read_to_string(root.join("control"))?.trim().parse()?)?;
    fs::write(root.join("quit"), b"")?;
    while !launch::process_exited(main) {
        tick();
    }
    // The launcher unit test drives the 60s deadline. Inject that receipt
    // here while the real wrapper is still blocked before exec.
    steam.shutdown_state(SteamShutdown::TimedOut, &tx);
    steam.detach(&tx);
    assert!(!steam.live && steam.client.is_none() && steam.lease.is_none());
    assert!(!launch::process_exited(control));
    steam.client = Some(SteamClient::new(settings)?);
    assert_eq!(
        steam.start(None, &tx),
        Err(launch::LauncherError::SteamBusy)
    );
    assert!(!steam.live);
    fs::write(root.join("resume"), b"")?;
    while steam.start(None, &tx) == Err(launch::LauncherError::SteamBusy) {
        tick();
    }
    assert!(steam.live && launch::process_exited(control));
    while steam.live {
        tick();
        steam.poll(&tx)?;
    }
    Ok(())
}

#[test]
#[ignore = "uses a temporary Steam updater in a private PID namespace"]
fn armada_cold_game_waits_for_the_verified_updater_and_ui() -> anyhow::Result<()> {
    if !armada_routes()? {
        return Ok(());
    }
    let fixture = tempfile::tempdir()?;
    let root = fixture.path();
    fs::create_dir(root.join("steamapps"))?;
    let binary = root.join("steam");
    fs::copy("/bin/bash", &binary)?;
    fs::copy("/bin/bash", root.join("steamwebhelper"))?;
    let wrapper = root.join("wrapper");
    fs::write(&wrapper, [WRAPPER, r#"
cd "$STEAM_ROOT"
if [[ $2 == -ifrunning ]]; then
    printf '%s\n' "$3" >>uris
elif [[ -e boot ]]; then
    exec ./steam -c 'echo $$ >replacement; ./steamwebhelper wait finish; exit 0' steam "$@"
else
    exec ./steam -c 'echo $$ >boot; bash wait update; ./steam wait close -child-update-ui "$@" & bash wait quit; exit 42' steam "$@"
fi
"#].concat())?;
    fs::write(
        root.join("wait"),
        r#"
[[ $1 == close ]] && echo $$ >updater
for i in {1..500}; do [[ -e $1 ]] && exit 0; read -r -t .02 -u 3; done
exit 2
"#,
    )?;
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700))?;
    let mut steam = Steam {
        client: Some(SteamClient::new(SteamSettings {
            steam_root: root.to_owned(),
            wrapper,
            display: ":199".into(),
        })?),
        ..Default::default()
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    let wait = |done: &dyn Fn() -> bool| {
        while !done() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
    };
    let (tx, rx) = crossbeam_channel::unbounded();
    steam.start(
        Some(SteamOpen {
            task: "game".into(),
            app: "42".into(),
            installed: true,
            expected_root: None,
            deadline,
        }),
        &tx,
    )?;
    wait(&|| fs::read_to_string(root.join("boot")).is_ok_and(|s| !s.is_empty()));
    let main = launch::inspect_process(fs::read_to_string(root.join("boot"))?.trim().parse()?)?;
    let waiting = |steam: &mut Steam| -> anyhow::Result<()> {
        steam.poll(&tx)?;
        assert!(steam.live && steam.pending.is_some() && steam.lease.is_none());
        assert!(!root.join("uris").exists());
        Ok(())
    };
    waiting(&mut steam)?;
    // Main still executes the unlinked image. Its UI uses the replacement.
    fs::remove_file(&binary)?;
    fs::copy("/bin/bash", &binary)?;
    fs::write(root.join("update"), b"")?;
    wait(&|| root.join("updater").exists());
    waiting(&mut steam)?;
    fs::write(root.join("quit"), b"")?;
    wait(&|| launch::process_exited(main));
    waiting(&mut steam)?;
    assert!(!root.join("replacement").exists());
    fs::write(root.join("close"), b"")?;
    while !root.join("uris").exists() && Instant::now() < deadline {
        steam.poll(&tx)?;
        thread::sleep(Duration::from_millis(5));
    }
    assert!(root.join("replacement").exists());
    assert_ne!(steam.lease.as_ref().unwrap().client, main);
    assert!(steam.pending.is_none());
    for _ in 0..3 {
        steam.poll(&tx)?;
    }
    assert_eq!(
        fs::read_to_string(root.join("uris"))?,
        "steam://rungameid/42\n"
    );
    assert_eq!(
        rx.try_iter()
            .filter(|e| matches!(e, Update::Dispatched(_)))
            .count(),
        1
    );
    fs::write(root.join("finish"), b"")?;
    while steam.live && Instant::now() < deadline {
        steam.poll(&tx)?;
        thread::sleep(Duration::from_millis(5));
    }
    assert!(!steam.live);
    Ok(())
}
