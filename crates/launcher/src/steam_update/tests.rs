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
