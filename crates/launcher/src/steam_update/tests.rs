use super::*;
use std::{
    ffi::OsStr,
    fs::{self, OpenOptions},
    io::Write,
    path::PathBuf,
};

fn installation(home: &Path) -> PathBuf {
    let root = home.join(".local/share/Steam");
    let package = root.join("package");
    fs::create_dir_all(&package).unwrap();
    for (name, build) in [
        ("steam_client_steamdeck_publicbeta_linuxarm64", 1793740892),
        ("steam_client_steamdeck_stable_linuxarm64", 1792618285),
        ("steam_client_linuxarm64", 1999999999),
    ] {
        fs::write(
            package.join(format!("{name}.installed")),
            b"androidarm64/,-1;1793651758;0\nVERSION=3\n",
        )
        .unwrap();
        fs::write(
            package.join(format!("{name}.manifest")),
            format!(r#""linuxarm64" {{ "version" "{build}" }} "kvsignatures" {{ "sig" "test" }}"#),
        )
        .unwrap();
    }
    fs::write(package.join("beta"), "steamdeck_stable\n").unwrap();
    root
}

fn boot(root: &Path) -> (Watch, SteamClientLease) {
    let lease = SteamClientLease {
        root: SteamRoot::capture(root).unwrap(),
        generation: uuid::Uuid::new_v4(),
        client: crate::inspect_process(std::process::id()).unwrap(),
    };
    let mut watch = Watch::before_spawn(&lease.root, lease.generation);
    watch.spawned(lease.client.pid);
    (watch, lease)
}

fn requested(root: &Path, name: &str) -> (Watch, SteamClientLease) {
    let (mut watch, lease) = boot(root);
    let path = root.join("logs/bootstrap_log.txt");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    writeln!(
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap(),
        "[2026-12-26 04:31:06] Downloading manifest: https://client-update.steamstatic.com/{name}"
    )
    .unwrap();
    assert_eq!(watch.poll(), Some(Phase::Checking));
    (watch, lease)
}

fn active(home: &Path) -> Local {
    let root = installation(home);
    let (watch, lease) = requested(&root, Channel::Deck.manifest());
    inspect(home, Some(&lease), Some(&watch)).unwrap()
}

#[test]
fn an_old_marker_and_inventory_are_insufficient_without_this_boot() {
    let home = tempfile::tempdir().unwrap();
    assert_eq!(inspect(home.path(), None, None), Err(Status::Absent));
    let root = installation(home.path());
    let package = root.join("package");
    assert_eq!(inspect(home.path(), None, None), Err(Status::Managed));
    let (watch, lease) = requested(&root, Channel::Deck.manifest());
    let current = || inspect(home.path(), Some(&lease), Some(&watch));
    assert_eq!(current().unwrap().version, 1792618285);
    let (_, other) = boot(&root);
    assert_eq!(
        inspect(home.path(), Some(&other), Some(&watch)),
        Err(Status::Managed)
    );
    fs::remove_file(package.join("beta")).unwrap();
    assert_eq!(current(), Err(Status::Managed));
    for invalid in [
        "",
        "publicbeta",
        "../steamdeck_stable",
        "steamdeck_stable\njunk",
        "steamdeck_publicbeta",
    ] {
        fs::write(package.join("beta"), invalid).unwrap();
        assert_eq!(current(), Err(Status::Managed));
    }
    let (watch, lease) = requested(&root, Channel::DeckBeta.manifest());
    let current = || inspect(home.path(), Some(&lease), Some(&watch));
    assert_eq!(current().unwrap().version, 1793740892);
    fs::remove_file(package.join(format!("{}.installed", Channel::DeckBeta.manifest()))).unwrap();
    assert_eq!(current(), Err(Status::Incomplete));
}

#[test]
fn accepts_only_a_single_numeric_arm_build() {
    for bad in [
        r#""ubuntu12" { "version" "2" }"#,
        r#""linuxarm64" { "version" "0" }"#,
        r#""linuxarm64" { "version" "3" "VERSION" "5" }"#,
        r#""linuxarm64" { "version" "-23" }"#,
        r#""linuxarm64" { "version" "18446744073709551616" }"#,
        r#""linuxarm64" { "version" "1""#,
    ] {
        assert_eq!(version(bad.as_bytes(), false), None);
    }
}

#[test]
fn check_uses_the_steam_route_and_constant_valve_url() {
    let home = tempfile::tempdir().unwrap();
    let client = active(home.path());
    for route in [
        Route::default(),
        Route::Http {
            endpoint: "http://steam.example:9000".parse().unwrap(),
            no_proxy: "localhost,.example.test".into(),
        },
    ] {
        let cmd = request(&client, &route);
        assert!(cmd
            .get_args()
            .any(|v| v == "\n%{http_code}\n%{http_connect}"));
        assert_eq!(cmd.get_args().next(), Some(OsStr::new("--disable")));
        assert_eq!(
            cmd.get_args().last(),
            Some(OsStr::new(
                "https://client-update.steamstatic.com/steam_client_steamdeck_stable_linuxarm64"
            ))
        );
        let env = cmd.get_envs().collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(
            env.get(OsStr::new("NO_PROXY")).copied().flatten(),
            Some(OsStr::new(route.no_proxy()))
        );
        assert_eq!(
            env.get(OsStr::new("https_proxy")).copied().flatten(),
            route.endpoint().map(|v| OsStr::new(v.url()))
        );
    }
}

#[test]
fn manifest_status_is_independent_of_proxy_connection_status() {
    let home = tempfile::tempdir().unwrap();
    let client = active(home.path());
    for trailer in ["\n200\n000", "\n200\n200"] {
        let data = format!("\"linuxarm64\" {{ \"version\" \"42\" }}{trailer}");
        assert_eq!(response(&client, Some(0), data.as_bytes()), Ok(42));
    }
    for trailer in ["\n200", "\n200\n20", "\n503\n200", "\n403\n000"] {
        let data = format!("\"linuxarm64\" {{ \"version\" \"42\" }}{trailer}");
        assert!(response(&client, Some(0), data.as_bytes()).is_err());
    }
    assert!(response(&client, Some(7), b"\n000\n000").is_err());
}

#[test]
fn observes_only_new_complete_bootstrap_events_including_rotation() {
    let home = tempfile::tempdir().unwrap();
    let logs = installation(home.path()).join("logs");
    fs::create_dir_all(&logs).unwrap();
    let path = logs.join("bootstrap_log.txt");
    let ts = "[2026-12-26 04:31:06]";
    fs::write(
        &path,
        format!("{ts} Verification complete\n{ts} Fatal error: old"),
    )
    .unwrap();
    let (mut watch, _) = boot(logs.parent().unwrap());
    assert_eq!(watch.poll(), None);
    let append = |s: &str| {
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(s.as_bytes()).unwrap();
    };
    append(" failure\n");
    assert_eq!(watch.poll(), None);
    append(&format!(
        "{ts} Startup - updater built Nov 2\n{ts} Downloading update (2,230 of "
    ));
    assert_eq!(watch.poll(), Some(Phase::Checking));
    assert_eq!(watch.poll(), None);
    append("8,920 KB)...\n");
    assert_eq!(watch.poll(), Some(Phase::Downloading(Some(25))));
    append(&format!("{ts} Downloading update (55 of 0 KB)...\n"));
    assert_eq!(watch.poll(), Some(Phase::Downloading(None)));
    append(&format!("{ts} Download skipped: /steam_client_steamdeck_stable_linuxarm64 version 12, installed version 11, existing pending version 12\n"));
    assert_eq!(watch.poll(), Some(Phase::Pending));
    append(&format!("{ts} Found pending update\n"));
    assert_eq!(watch.poll(), Some(Phase::Installing));
    fs::write(&path, format!("{ts} Installing update...\n")).unwrap();
    assert_eq!(watch.poll(), Some(Phase::Installing));
    fs::rename(&path, logs.join("old")).unwrap();
    fs::write(
        &path,
        format!("{ts} Verification complete\n{ts} Restarting Steam...\n"),
    )
    .unwrap();
    assert_eq!(watch.poll(), Some(Phase::Restarting));
    append(&"a".repeat(64 * 1024));
    append(&format!("\n{ts} Verifying installation...\n"));
    assert_eq!(watch.poll(), Some(Phase::Verifying));
    append(&format!("{ts} Update failed\n"));
    assert_eq!(watch.poll(), Some(Phase::Failed));
}

#[test]
fn records_a_late_log_without_exposing_unknown_lines_or_failure_on_cdn_retry() {
    let home = tempfile::tempdir().unwrap();
    let logs = installation(home.path()).join("logs");
    fs::create_dir_all(&logs).unwrap();
    let path = logs.join("bootstrap_log.txt");
    let (mut watch, _) = boot(logs.parent().unwrap());
    assert_eq!(watch.poll(), None);
    let ts = "[2026-12-26 04:31:06]";
    fs::write(
        &path,
        format!("{ts} Startup - updater built yesterday\n{ts} Download failed: http error 0\n"),
    )
    .unwrap();
    assert_eq!(watch.poll(), Some(Phase::Checking));
    let mut file = OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(file, "{ts} Download skipped: /steam_client_steamdeck_publicbeta_linuxarm64 version 1, installed version 1, existing pending version 0").unwrap();
    assert_eq!(watch.poll(), Some(Phase::Ready));
    writeln!(
        file,
        "{ts} Steam Client launched with: example\nUntrusted Update failed"
    )
    .unwrap();
    assert_eq!(watch.poll(), None);
}

#[test]
fn native_update_uses_only_the_current_normal_channel_and_root() {
    let home = tempfile::tempdir().unwrap();
    let root = installation(home.path());
    let package = root.join("package");
    fs::remove_file(package.join("beta")).unwrap();
    for (name, build) in [
        ("steam_client_ubuntu12", 1001),
        ("steam_client_publicbeta_ubuntu12", 1002),
    ] {
        fs::write(
            package.join(format!("{name}.installed")),
            b"inventory
",
        )
        .unwrap();
        fs::write(
            package.join(format!("{name}.manifest")),
            format!(r#""ubuntu12" {{ "version" "{build}" }} "linuxarm64" {{ "version" "9999" }}"#),
        )
        .unwrap();
    }
    let identity = SteamRoot::capture(&root).unwrap();
    let local = || source::read_local(&identity, source::native_channel(&package)?, None);
    let stable = local().unwrap();
    assert_eq!(stable.version, 1001);
    assert!(
        request(&stable, &Route::default())
            .get_args()
            .last()
            .unwrap()
            == "https://client-update.steamstatic.com/steam_client_ubuntu12"
    );
    fs::write(
        package.join("beta"),
        b"publicbeta
",
    )
    .unwrap();
    assert_eq!(local().unwrap().version, 1002);
    fs::write(package.join("beta"), b"steamdeck_publicbeta").unwrap();
    assert!(local().is_err());
    fs::remove_file(package.join("beta")).unwrap();
    fs::remove_file(package.join("steam_client_ubuntu12.installed")).unwrap();
    assert!(local().is_err());
    assert_eq!(version(br#""linuxarm64" {"version" "3"}"#, true), None);
}

fn append(root: &Path, message: &str) {
    fs::create_dir_all(root.join("logs")).unwrap();
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("logs/bootstrap_log.txt"))
        .unwrap();
    writeln!(f, "[2026-12-26 04:31:06] {message}").unwrap();
}

fn write_build(root: &Path, channel: Channel, build: u64) {
    let base = root.join("package").join(channel.manifest());
    fs::write(base.with_extension("installed"), "VERSION=3\n").unwrap();
    fs::write(
        base.with_extension("manifest"),
        format!(r#""linuxarm64" {{ "version" "{build}" }}"#),
    )
    .unwrap();
}

#[test]
fn launch_selection_is_explicit_and_never_parses_wrapper_text() {
    for (argument, channel) in [
        ("linux_arm64_stable", Channel::Arm),
        ("linux_arm64_publicbeta", Channel::ArmBeta),
        ("steamdeck_stable", Channel::Deck),
        ("steamdeck_publicbeta", Channel::DeckBeta),
    ] {
        assert_eq!(
            source::launch_channel(format!("steam\0-nojoy\0-clientbeta\0{argument}\0").as_bytes()),
            Ok(Some(channel))
        );
    }
    assert_eq!(
        source::launch_channel(b"steam\0ignored -clientbeta linux_arm64_stable\0"),
        Ok(None)
    );
    for invalid in [
        "-clientbeta\0",
        "-clientbeta=linux_arm64_stable\0",
        "-clientbeta\0unknown\0",
        "-clientbeta\0steamdeck_stable\0-clientbeta\0linux_arm64_stable\0",
    ] {
        assert_eq!(
            source::launch_channel(invalid.as_bytes()),
            Err(Status::Managed)
        );
    }
}

#[test]
fn armada_mirrors_do_not_select_the_endpoint_or_supply_a_missing_build() {
    let home = tempfile::tempdir().unwrap();
    let root = installation(home.path());
    let package = root.join("package");
    for (channel, marker, argument) in [
        (Channel::Arm, "steamdeck_stable", "linux_arm64_stable"),
        (
            Channel::ArmBeta,
            "steamdeck_publicbeta",
            "linux_arm64_publicbeta",
        ),
        (Channel::ArmBeta, "steamdeck_beta", "linux_arm64_publicbeta"),
    ] {
        fs::write(package.join("beta"), marker).unwrap();
        let mut process = Command::new("/bin/bash")
            .args(["-c", "read -r line", "fixture", "-clientbeta", argument])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let (mut watch, mut lease) = boot(&root);
        lease.client = crate::inspect_process(process.id()).unwrap();
        watch.spawned(process.id());
        append(
            &root,
            &format!(
                "Downloading manifest: https://client-update.steamstatic.com/{}",
                channel.manifest()
            ),
        );
        assert_eq!(watch.poll(), Some(Phase::Checking));
        let current = || inspect(home.path(), Some(&lease), Some(&watch));
        assert_eq!(current(), Err(Status::Incomplete));
        write_build(&root, channel, 41);
        let local = current().unwrap();
        assert_eq!(local.version, 41);
        assert_eq!(local.manifest(), channel.manifest());
        assert_eq!(
            request(&local, &Route::default())
                .get_args()
                .last()
                .unwrap()
                .to_str()
                .unwrap(),
            format!(
                "https://client-update.steamstatic.com/{}",
                channel.manifest()
            )
        );
        fs::remove_file(package.join("beta")).unwrap();
        assert_eq!(current(), Ok(local.clone()));
        fs::write(
            package.join("beta"),
            if channel == Channel::Arm {
                "steamdeck_publicbeta"
            } else {
                "steamdeck_stable"
            },
        )
        .unwrap();
        assert_eq!(current(), Err(Status::Managed));
        fs::write(package.join("beta"), marker).unwrap();
        fs::remove_file(package.join(format!("{}.manifest", channel.manifest()))).unwrap();
        drop(process.stdin.take());
        process.wait().unwrap();
        assert_eq!(current(), Err(Status::Managed));
    }
}

#[test]
fn same_boot_request_must_agree_with_its_reported_install_and_latest_log() {
    let home = tempfile::tempdir().unwrap();
    let root = installation(home.path());
    let channel = Channel::Arm;
    let name = channel.manifest();
    write_build(&root, channel, 42);
    fs::remove_file(root.join("package/beta")).unwrap();
    let (mut watch, lease) = boot(&root);
    append(&root,&format!("Download skipped: /{name} version 44, installed version 41, existing pending version 44"));
    assert_eq!(watch.poll(), Some(Phase::Pending));
    let current = |watch: &Watch| inspect(home.path(), Some(&lease), Some(watch));
    assert_eq!(current(&watch), Err(Status::Managed));
    write_build(&root, channel, 41);
    assert_eq!(current(&watch).unwrap().version, 41);
    append(&root, "unrelated bootstrap diagnostics");
    assert_eq!(current(&watch).unwrap().version, 41);
    append(
        &root,
        &format!("Downloading manifest: /{}", Channel::Deck.manifest()),
    );
    assert_eq!(current(&watch), Err(Status::Managed));
    assert_eq!(watch.poll(), Some(Phase::Checking));
    assert_eq!(current(&watch), Err(Status::Managed));
    assert_eq!(
        source::selected(
            &root.join("package"),
            Channel::Deck,
            Some(channel),
            Some(41)
        ),
        Err(Status::Managed)
    );
}

#[test]
fn pending_restart_requires_fresh_idle_boot_and_exact_completion_target() {
    use std::{
        fs::{File, FileTimes},
        time::{Duration, SystemTime},
    };
    let home = tempfile::tempdir().unwrap();
    let root = installation(home.path());
    let name = Channel::Deck.manifest();
    write_build(&root, Channel::Deck, 41);
    fs::create_dir_all(root.join("steamapps/downloading")).unwrap();
    fs::write(
        root.join("steamapps/libraryfolders.vdf"),
        format!(
            r#""libraryfolders" {{ "0" {{ "path" "{}" }} }}"#,
            root.display()
        ),
    )
    .unwrap();
    let (mut watch, lease) = boot(&root);
    append(&root,&format!("Download skipped: /{name} version 44, installed version 41, existing pending version 44"));
    assert_eq!(watch.poll(), Some(Phase::Pending));
    let local = inspect(home.path(), Some(&lease), Some(&watch)).unwrap();
    let offer = || Pending::offer(&lease, &watch, &local);
    assert!(offer().is_none());
    for log in ["cloud_log.txt", "content_log.txt"] {
        File::create(root.join("logs").join(log))
            .unwrap()
            .set_times(FileTimes::new().set_modified(SystemTime::now() - Duration::from_secs(90)))
            .unwrap();
    }
    let pending = offer().unwrap();
    assert!(pending.current());
    fs::write(root.join("logs/cloud_log.txt"), "busy").unwrap();
    assert!(offer().is_none());
    assert!(!pending.current());
    append(&root, "Found pending update");
    assert!(!pending.current());
    let (mut watch, mut next) = boot(&root);
    let mut process = Command::new("/bin/bash")
        .args(["-c", "read -r line"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    next.client = crate::inspect_process(process.id()).unwrap();
    watch.spawned(process.id());
    append(&root, &format!("Downloading manifest: /{name}"));
    append(&root, "Verification complete");
    assert_eq!(watch.poll(), Some(Phase::Ready));
    write_build(&root, Channel::Deck, 44);
    let installed = inspect(home.path(), Some(&next), Some(&watch)).unwrap();
    assert!(!pending.completed(&next, &watch, &installed));
    append(&root,&format!("Download skipped: /{name} version 44, installed version 44, existing pending version 0"));
    assert_eq!(watch.poll(), Some(Phase::Ready));
    let installed = inspect(home.path(), Some(&next), Some(&watch)).unwrap();
    assert!(pending.completed(&next, &watch, &installed));
    assert!(!pending.completed(&lease, &watch, &installed));
    assert!(!pending.completed(&next, &watch, &local));
    drop(process.stdin.take());
    process.wait().unwrap();
    assert!(!pending.completed(&next, &watch, &installed));
}

#[test]
#[cfg(target_arch = "x86_64")]
fn native_live_request_cannot_disagree_with_the_local_channel_or_build() {
    if !gamescope_x86() {
        let temp = tempfile::tempdir().unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap()])
            .env("WDECK_PLATFORM", "gamescope-x86_64")
            .env("HOME", temp.path())
            .env_remove("XDG_DATA_HOME")
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{output:?}"
        );
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let root = installation(home.path());
    fs::create_dir(root.join("steamapps")).unwrap();
    fs::remove_file(root.join("package/beta")).unwrap();
    let base = root.join("package").join(Channel::Native.manifest());
    fs::write(base.with_extension("installed"), b"VERSION=3").unwrap();
    fs::write(
        base.with_extension("manifest"),
        br#""ubuntu12" {"version" "41"}"#,
    )
    .unwrap();
    assert_eq!(inspect(home.path(), None, None).unwrap().version, 41);
    for (name, build, valid) in [
        (Channel::Native, 41, true),
        (Channel::Native, 42, false),
        (Channel::NativeBeta, 41, false),
    ] {
        let (mut watch, lease) = boot(&root);
        append(&root,&format!("Download skipped: /{} version 44, installed version {build}, existing pending version 0",name.manifest()));
        assert_eq!(watch.poll(), Some(Phase::Ready));
        let result = inspect(home.path(), Some(&lease), Some(&watch));
        if valid {
            assert_eq!(result.unwrap().version, 41)
        } else {
            assert_eq!(result, Err(Status::Managed));
        }
    }
}
