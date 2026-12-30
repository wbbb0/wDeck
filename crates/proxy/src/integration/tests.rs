use super::*;
use std::{
    os::unix::fs::{PermissionsExt, symlink},
    process::Command,
};

struct Fixture {
    _tmp: tempfile::TempDir,
    paths: Paths,
}

impl Fixture {
    fn new() -> io::Result<Self> {
        let tmp = tempfile::tempdir()?;
        let home = tmp.path().join("home");
        fs::create_dir(&home)?;
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
        let vendor = tmp.path().join("steam.desktop");
        fs::write(
            &vendor,
            format!(
                "[Desktop Entry]\nType=Application\nName=Steam\nExec={LAUNCHER} --desktop %U\nActions=Friends;\n\n[Desktop Action Friends]\nName=Friends\nExec=steam steam://open/friends\n"
            ),
        )?;
        let paths = Paths {
            alias: None,
            config: home.join(".config"),
            data: home.join(".local/share"),
            home,
            vendor: Some((vendor, files::owner())),
        };
        Ok(Self { _tmp: tmp, paths })
    }
    fn seed(&self, path: &Path, s: &str) -> io::Result<()> {
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, s)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
    }
    fn legacy(&self) -> io::Result<()> {
        self.seed(&self.paths.config.join(SESSION),"# Steam only.\nexport http_proxy=http://local.test:1048\nexport https_proxy=\"$http_proxy\"\nexport NO_PROXY=localhost,127.0.0.1\n")?;
        self.seed(
            &self.paths.config.join("environment.d/60-http-proxy.conf"),
            "http_proxy=http://other.test:8190\n",
        )?;
        self.seed(
            &self.paths.data.join(ENTRY),
            &format!(
                "[Desktop Entry]\nName=Steam\nExec={}/.local/bin/steam %U\n",
                self.paths.home.display()
            ),
        )
    }
    fn prepare(&self, s: &Settings, managed: bool) -> io::Result<Edits> {
        prepare(&self.paths, s, managed)
    }
    fn install(&self, s: &Settings) -> io::Result<()> {
        let edits = self.prepare(s, false)?;
        let plan = edits.plan.clone();
        edits.install(&self.paths.home, Some(&plan), || Ok(()))
    }
}

fn settings() -> io::Result<Settings> {
    let mut s = Settings::legacy();
    let system = s.put_profile(None, "Office", "http://first.test:3128")?;
    let steam = s.put_profile(None, "Games", "http://[::1]:8181")?;
    s.assign(Scope::System, Some(&system))?;
    s.assign(Scope::Steam, Some(&steam))?;
    s.put_bypass(None, "example.test")?;
    Ok(s)
}

#[test]
fn rpm_ostree_home_alias_accepts_only_the_verified_system_prefix() -> io::Result<()> {
    let t = tempfile::tempdir()?;
    let link = t.path().join("home");
    let real = t.path().join("var/home");
    let user = real.join("user");
    let alias = link.join("user");
    fs::create_dir_all(&user)?;
    fs::set_permissions(&real, fs::Permissions::from_mode(0o755))?;
    symlink(&real, &link)?;
    for raw in [&user, &alias] {
        let (canonical, other) = home_paths(raw, &link, &real, files::owner())?;
        assert_eq!(canonical, user);
        assert_eq!(other.as_ref(), Some(&alias));
        assert_eq!(
            rebase(&alias.join(".config"), &user, other.as_deref())?,
            user.join(".config")
        );
        assert!(rebase(&alias.join("../anyone"), &user, other.as_deref()).is_err());
        let menu = format!(
            "[Desktop Entry]\nExec={}/.local/bin/steam %U\n",
            alias.display()
        );
        let body = desktop(
            &menu,
            "/test/wrapper",
            absolute(&user)?,
            Some(absolute(&alias)?),
        )?;
        assert!(body.contains("Exec=/test/wrapper --desktop %U"));
    }
    assert!(home_paths(&alias, &link, &real, files::owner() + 1).is_err());
    symlink(&user, real.join("alias"))?;
    assert!(home_paths(&link.join("alias"), &link, &real, files::owner()).is_err());
    Ok(())
}

#[test]
fn ostree_links_are_accepted_only_for_read_only_vendor_files() -> io::Result<()> {
    let f = Fixture::new()?;
    let s = settings()?;
    let vendor = &f.paths.vendor.as_ref().unwrap().0;
    fs::hard_link(vendor, f._tmp.path().join("ostree-object"))?;
    f.install(&s)?;
    let menu = f.paths.data.join(ENTRY);
    fs::hard_link(&menu, f._tmp.path().join("duplicate"))?;
    assert!(f.prepare(&s, true).is_err());
    Ok(())
}

#[test]
fn config_only_edits_have_no_external_side_effects() -> io::Result<()> {
    let mut s = Settings::legacy();
    let id = s.put_profile(None, "Reserved", "http://example.test:3128")?;
    s.assign(Scope::Wdeck, Some(&id))?;
    let never = Path::new("relative/invalid");
    let mut commits = 0;
    apply(never, None, &s, None, None, || {
        commits += 1;
        Ok(())
    })?;
    s.assign(Scope::System, None)?;
    assert!(changed(None, &s)?);
    let mut revised = s.clone();
    revised.put_profile(Some(&id), "New name", "http://next.test:9000")?;
    apply(never, Some(&s), &revised, None, None, || {
        commits += 1;
        Ok(())
    })?;
    assert_eq!(commits, 2);
    Ok(())
}

#[test]
fn scope_templates_apply_after_desktop_and_vendor_environment() -> io::Result<()> {
    let f = Fixture::new()?;
    let s = settings()?;
    f.install(&s)?;
    let p = &f.paths;
    let desktop = fs::read_to_string(p.data.join(ENTRY))?;
    let wrapper = p.data.join(WRAPPER);
    assert!(desktop.contains(&format!("Exec={} --desktop %U", wrapper.display())));
    assert!(desktop.contains(&format!(
        "Exec={} --desktop steam://open/friends",
        wrapper.display()
    )));
    let cmd = format!(
        "/usr/bin/splash {LAUNCHER} -gamepadui -steamos3 -steampal -steamdeck -noverifyfiles"
    );
    let out=Command::new("/usr/bin/bash").env_clear()
        .args(["-euc",r#"CLIENTCMD="$1"; . "$2"; . "$3"; printf '%s\n%s\n%s\n' "$CLIENTCMD" "$ALL_PROXY" "$NO_PROXY""#,"test",&cmd])
        .arg(p.config.join(SESSION)).arg(p.config.join(ENV)).output()?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).unwrap();
    let lines = text.lines().collect::<Vec<_>>();
    assert_eq!(lines[0], cmd.replace(LAUNCHER, wrapper.to_str().unwrap()));
    assert_eq!(lines[1], "http://first.test:3128");
    assert_eq!(lines[2], s.route(Scope::System)?.no_proxy());
    // Run only a fixture launcher, never the real client.
    let sink = f._tmp.path().join("sink");
    fs::write(
        &sink,
        "#!/usr/bin/bash\nprintf '%s\\n' \"$ALL_PROXY\" \"$no_proxy\" \"$@\"\n",
    )?;
    fs::set_permissions(&sink, fs::Permissions::from_mode(0o700))?;
    let body = fs::read_to_string(wrapper)?.replace(LAUNCHER, sink.to_str().unwrap());
    for (arg, expected) in [
        (
            "--desktop",
            vec!["--desktop", "-bootstrapperproxy", "[::1]:8181", "a $b;*"],
        ),
        (
            "-gamepadui",
            vec!["-gamepadui", "a $b;*", "-bootstrapperproxy", "[::1]:8181"],
        ),
    ] {
        let output = Command::new("/usr/bin/bash")
            .env_clear()
            .env("ALL_PROXY", "http://previous.test:123")
            .args(["-euc", &body, "test", arg, "a $b;*"])
            .output()?;
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        let lines = text.lines().collect::<Vec<_>>();
        assert_eq!(lines[0], "http://[::1]:8181");
        assert_eq!(lines[1], s.route(Scope::Steam)?.no_proxy());
        assert_eq!(lines[2..], expected);
    }
    Ok(())
}

#[test]
fn direct_clears_all_fallbacks_and_keeps_bypass_on_both_routes() -> io::Result<()> {
    let mut f = Fixture::new()?;
    let mut s = settings()?;
    s.assign(Scope::System, None)?;
    s.assign(Scope::Steam, None)?;
    f.install(&s)?;
    let p = &f.paths;
    let steam = fs::read_to_string(p.data.join(WRAPPER))?;
    assert!(!steam.contains("-bootstrapperproxy"));
    for key in crate::PROXY_KEYS {
        assert!(steam.contains(&format!("unset {key}\n")));
    }
    for file in [ENV, PLASMA, SESSION] {
        let out=Command::new("/usr/bin/bash").env_clear()
            .args(["-ec",r#"export ALL_PROXY=leak all_proxy=leak HTTPS_PROXY=leak; . "$1"; printf "%s|%s|%s|%s" "$ALL_PROXY" "$all_proxy" "$HTTPS_PROXY" "$NO_PROXY""#,"fixture"])
            .arg(p.config.join(file)).output()?;
        assert!(out.status.success());
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            format!("|||{}", s.route(Scope::Steam)?.no_proxy())
        );
    }
    f.paths.vendor = None;
    s.put_bypass(None, "internal.test")?;
    f.install(&s)?;
    assert!(fs::read_to_string(f.paths.config.join(ENV))?.contains("internal.test"));
    Ok(())
}

#[test]
fn legacy_takeover_is_bound_to_plan_and_retains_private_backups() -> io::Result<()> {
    let f = Fixture::new()?;
    f.legacy()?;
    let s = settings()?;
    let p = &f.paths;
    let file = p.config.join(SESSION);
    let before = fs::read(&file)?;
    let edits = f.prepare(&s, false)?;
    assert_eq!(edits.plan.conflicts().len(), 3);
    let old = edits.plan.clone();
    let fail = edits.install(&p.home, None, || panic!()).unwrap_err();
    assert_eq!(message(&fail), Some(APPROVE));
    assert_eq!(fs::read(&file)?, before);
    assert!(!p.data.join(WRAPPER).exists());
    f.seed(&file, "export http_proxy=http://new.test:9888\n")?;
    let fail = f
        .prepare(&s, false)?
        .install(&p.home, Some(&old), || panic!())
        .unwrap_err();
    assert_eq!(message(&fail), Some(STALE));
    f.install(&s)?;
    let backup = fs::read_dir(p.config.join("wdeck/proxy-backups"))?
        .next()
        .unwrap()?
        .path();
    assert_eq!(backup.metadata()?.mode() & 0o777, 0o700);
    assert_eq!(
        fs::read_to_string(backup.join("steam"))?,
        "export http_proxy=http://new.test:9888\n"
    );
    assert_eq!(
        backup.join("steam.desktop").metadata()?.mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::read_to_string(p.config.join("environment.d/60-http-proxy.conf"))?,
        "http_proxy=http://other.test:8190\n"
    );
    let repeat = f.prepare(&s, true)?;
    assert!(repeat.plan.conflicts().is_empty() && repeat.changes.is_empty());
    Ok(())
}

#[test]
fn plasma_checks_all_literal_writes_without_running_scripts() -> io::Result<()> {
    let f = Fixture::new()?;
    let s = settings()?;
    let folder = f.paths.config.join("plasma-workspace/env");
    let late = folder.join("zzz-local.sh");
    f.seed(
        &late,
        "# unset HTTPS_PROXY\nexport OTHER=$https_proxy # HTTPS_PROXY=ignore\n",
    )?;
    assert!(f.prepare(&s, false)?.plan.conflicts().is_empty());
    for script in [
        "unset HTTPS_PROXY\n",
        "unset -v OTHER 'no_proxy'\n",
        "export FOO=1 HTTPS_PROXY=http://other.test\n",
        "export FOO=1 \\\n  \"NO_PROXY=example.test\"\n",
        "if true; then unset ALL_PROXY; fi\n",
        "foo=1;export\tOTHER=3 STEAMCMD=other\n",
    ] {
        f.seed(&late, script)?;
        let error = f.prepare(&s, true).err().unwrap();
        assert_eq!(message(&error), Some(CONFLICT), "{script}");
        assert_eq!(fs::read_to_string(&late)?, script);
    }
    fs::remove_file(late)?;
    f.seed(&folder.join("10-local.sh"), "unset http_proxy\n")?;
    assert_eq!(f.prepare(&s, false)?.plan.conflicts().len(), 1);
    assert!(f.prepare(&s, true)?.plan.conflicts().is_empty());
    Ok(())
}

#[test]
fn empty_bypass_clears_inherited_values_even_in_shell_children() -> io::Result<()> {
    let f = Fixture::new()?;
    let mut s = Settings::legacy();
    for rule in s.bypass().to_vec() {
        s.remove_bypass(&rule)?;
    }
    f.install(&s)?;
    for file in [ENV, PLASMA, SESSION] {
        let output = Command::new("/usr/bin/bash")
            .env_clear()
            .env("NO_PROXY", "old.test")
            .env("no_proxy", "old.test")
            .args([
                "-euc",
                r#". "$1"; exec /usr/bin/bash -euc 'printf "%s|%s" "$NO_PROXY" "$no_proxy"'"#,
                "fixture",
            ])
            .arg(f.paths.config.join(file))
            .output()?;
        assert!(output.status.success(), "{file}");
        assert_eq!(output.stdout, b"|", "{file}");
    }
    Ok(())
}

#[test]
fn reselect_after_interrupted_publication_repairs_only_stale_or_missing_files() -> io::Result<()> {
    let f = Fixture::new()?;
    let saved = settings()?;
    f.install(&saved)?;
    let p = &f.paths;
    let wrapper = p.data.join(WRAPPER);
    let plasma = p.config.join(PLASMA);
    let env = p.config.join(ENV);
    let stable = env.metadata()?.ino();
    let original = fs::read(&wrapper)?;
    // Simulate termination after publishing a new wrapper and before
    // publishing proxy.json. Also recover an absent managed override.
    let direct = Settings::legacy().route(Scope::Steam)?;
    fs::write(&wrapper, seal(&launcher(&direct)?, true))?;
    fs::remove_file(&plasma)?;
    let mut retry = saved.clone();
    retry.assign(Scope::Steam, saved.selected(Scope::Steam))?;
    assert_eq!(retry, saved);
    assert!(changed(Some(&saved), &retry)?);
    let edits = f.prepare(&retry, true)?;
    assert_eq!(edits.changes.len(), 2);
    edits.install(&p.home, None, || Ok(()))?;
    assert_eq!(fs::read(&wrapper)?, original);
    assert!(plasma.is_file());
    assert_eq!(env.metadata()?.ino(), stable);
    assert!(f.prepare(&retry, true)?.changes.is_empty());
    let mut rename = saved.clone();
    rename.put_profile(
        saved.selected(Scope::System),
        "Renamed",
        "http://first.test:3128",
    )?;
    assert!(!changed(Some(&saved), &rename)?);
    Ok(())
}

#[test]
fn interrupted_commit_rolls_back_all_overrides() -> io::Result<()> {
    let f = Fixture::new()?;
    f.legacy()?;
    let s = settings()?;
    let p = &f.paths;
    let before = read(&p.home, &p.config.join(SESSION))?;
    let desktop = read(&p.home, &p.data.join(ENTRY))?;
    let edits = f.prepare(&s, false)?;
    let plan = edits.plan.clone();
    assert!(
        edits
            .install(&p.home, Some(&plan), || Err(io::Error::other("test")))
            .is_err()
    );
    assert_eq!(before, read(&p.home, &p.config.join(SESSION))?);
    assert_eq!(desktop, read(&p.home, &p.data.join(ENTRY))?);
    for file in [
        p.config.join(ENV),
        p.config.join(PLASMA),
        p.data.join(WRAPPER),
    ] {
        assert!(!file.exists());
    }
    Ok(())
}

#[test]
fn unsupported_hooks_symlinks_and_edited_overrides_are_never_taken_over() -> io::Result<()> {
    let f = Fixture::new()?;
    let s = settings()?;
    let p = &f.paths;
    let file = p.config.join(SESSION);
    let bait = p.home.join("bait");
    f.seed(
        &file,
        &format!("export http_proxy=$(touch {})\n", bait.display()),
    )?;
    assert!(f.prepare(&s, false).is_err());
    assert!(!bait.exists());
    fs::remove_file(&file)?;
    symlink(&bait, &file)?;
    assert!(f.prepare(&s, false).is_err());
    fs::remove_file(&file)?;
    let dir = p.config.join("environment.d");
    symlink(&p.home, &dir)?;
    assert!(f.prepare(&s, false).is_err());
    fs::remove_file(&dir)?;
    f.seed(
        &p.config.join("environment.d/zzz-custom.conf"),
        "https_proxy=outside\n",
    )?;
    assert!(f.prepare(&s, false).is_err());
    fs::remove_file(p.config.join("environment.d/zzz-custom.conf"))?;
    f.install(&s)?;
    let altered = fs::read_to_string(&file)? + "# external change\n";
    fs::write(&file, &altered)?;
    let error = f.prepare(&s, true).err().unwrap();
    assert_eq!(message(&error), Some(MODIFIED));
    assert_eq!(fs::read_to_string(&file)?, altered);
    Ok(())
}

#[test]
fn migration_replaces_static_hooks_and_recovers_the_original_set() -> io::Result<()> {
    let fixture = Fixture::new()?;
    let mut old = settings()?;
    fixture.install(&old)?;
    let old_contents = fs::read(fixture.paths.config.join(ENV))?;
    let chosen = crate::NetworkKey::Saved("30bf198a-6cc0-4703-89eb-9e261bfb87d0".into());
    let id = old.selected(Scope::System).unwrap().to_owned();
    old.migrate_to_network(Some((&chosen, &id)))?;
    let migration = fixture.prepare(&old, true)?;
    assert_eq!(migration.changes.len(), 5);
    let archive = recovery::entries(&fixture.paths, &migration.changes)?;
    migration.install(&fixture.paths.home, None, || Ok(()))?;

    let static_env = fs::read_to_string(fixture.paths.config.join(ENV))?;
    assert!(!static_env.contains("first.test"));
    assert!(static_env.contains("HTTP_PROXY=''"));
    assert!(static_env.contains("# wDeck managed proxy v2 "));
    let login = fs::read_to_string(fixture.paths.config.join(PLASMA))?;
    assert!(login.contains("--proxy-entry login"));
    assert!(login.contains("dbus-update-activation-environment --systemd http_proxy HTTP_PROXY"));
    assert!(!login.contains("--all"));
    let installed = fixture.paths.data.join(WRAPPER);
    assert!(fs::read_to_string(&installed)?.contains("--proxy-entry steam \"$@\""));
    assert!(
        fs::read_to_string(fixture.paths.data.join(ENTRY))?
            .contains("--desktop steam://open/friends")
    );
    for path in [
        fixture.paths.config.join(PLASMA),
        fixture.paths.config.join(SESSION),
        installed,
    ] {
        assert!(
            Command::new("/usr/bin/bash")
                .arg("-n")
                .arg(path)
                .status()?
                .success()
        );
    }

    let (changes, _) = recovery::restore_hooks(&fixture.paths, &archive, false)?;
    assert_eq!(changes.len(), 5);
    let rollback = fixture.paths.config.join("wdeck/proxy-backups");
    files::transaction(&fixture.paths.home, &rollback, changes, || Ok(()))?;
    assert_eq!(fs::read(fixture.paths.config.join(ENV))?, old_contents);
    Ok(())
}

#[test]
fn steam_launch_uses_fixed_environment_and_preserves_desktop_argument_order() -> io::Result<()> {
    use std::ffi::OsString;
    let route = crate::Route::Http {
        endpoint: "http://proxy.test:3128".parse().unwrap(),
        no_proxy: "localhost".into(),
    };
    let mut desktop = Command::new(LAUNCHER);
    entry::steam_command(
        &mut desktop,
        &route,
        ["--desktop", "steam://rungameid/1"]
            .map(OsString::from)
            .into_iter(),
    )?;
    assert_eq!(
        desktop.get_args().collect::<Vec<_>>(),
        [
            "--desktop",
            "-bootstrapperproxy",
            "proxy.test:3128",
            "steam://rungameid/1"
        ],
    );
    let mut game = Command::new(LAUNCHER);
    entry::steam_command(
        &mut game,
        &route,
        ["-gamepadui"].map(OsString::from).into_iter(),
    )?;
    assert_eq!(
        game.get_args().collect::<Vec<_>>(),
        ["-gamepadui", "-bootstrapperproxy", "proxy.test:3128"]
    );
    let bypass = crate::Route::Http {
        endpoint: route.endpoint().unwrap().clone(),
        no_proxy: ".steamstatic.com".into(),
    };
    let mut bypassed = Command::new(LAUNCHER);
    entry::steam_command(
        &mut bypassed,
        &bypass,
        ["--desktop"].map(OsString::from).into_iter(),
    )?;
    assert_eq!(bypassed.get_args().collect::<Vec<_>>(), ["--desktop"]);
    Ok(())
}

#[test]
fn restoring_absent_hooks_rolls_back_if_config_publication_fails() -> io::Result<()> {
    let fixture = Fixture::new()?;
    let mut settings = settings()?;
    let target = crate::NetworkKey::Saved("9c4af1a8-06ea-41a9-8c3b-559e088dd328".into());
    let id = settings.selected(Scope::System).unwrap().to_owned();
    settings.migrate_to_network(Some((&target, &id)))?;
    let edits = fixture.prepare(&settings, true)?;
    let archive = recovery::entries(&fixture.paths, &edits.changes)?;
    edits.install(&fixture.paths.home, None, || Ok(()))?;
    let wrapper = fixture.paths.data.join(WRAPPER);
    let initial = fs::read(&wrapper)?;

    let restore_once = |success| {
        let (changes, _) = recovery::restore_hooks(&fixture.paths, &archive, false)?;
        let backups = fixture.paths.config.join("wdeck/proxy-backups");
        files::transaction(&fixture.paths.home, &backups, changes, || {
            if success {
                Ok(())
            } else {
                Err(io::ErrorKind::PermissionDenied.into())
            }
        })
    };
    assert_eq!(
        restore_once(false).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(fs::read(&wrapper)?, initial);
    restore_once(true)?;
    assert!(!wrapper.exists());
    assert!(!fixture.paths.config.join(ENV).exists());
    Ok(())
}

#[test]
fn missing_helper_clears_the_empty_client_branch_and_refuses_stale_steam_route() -> io::Result<()> {
    let fixture = Fixture::new()?;
    let home = absolute(&fixture.paths.home)?;
    let login = format!("{home}/missing-session");
    let wrapper = format!("{home}/wrapper");
    let plasma_hook = format!("{home}/missing-plasma.sh");
    let gamescope = dynamic_gamescope(&wrapper, &login, home, &plasma_hook)?;
    let command = format!(
        "{gamescope}\nif /usr/bin/printenv http_proxy; then exit 31; else printf absent; fi"
    );
    let cleared = Command::new("/usr/bin/bash")
        .env_clear()
        .env("http_proxy", "http://old.test:80")
        .args(["-eu", "-c", &command])
        .output()?;
    assert!(cleared.status.success());
    assert_eq!(cleared.stdout, b"absent");
    assert!(String::from_utf8_lossy(&cleared.stderr).contains("Steam proxy could not be applied"));

    let replaced = format!("{gamescope}\nprintf '%s' \"$CLIENTCMD\"");
    let output = Command::new("/usr/bin/bash")
        .env_clear()
        .env(
            "CLIENTCMD",
            format!("switcherooctl launch {LAUNCHER} -gamepadui"),
        )
        .args(["-eu", "-c", &replaced])
        .output()?;
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("switcherooctl launch {wrapper} -gamepadui")
    );

    let startup = Command::new("/usr/bin/bash")
        .env_clear()
        .env("http_proxy", "http://old.test:80")
        .args(["-eu", "-c", &dynamic_launcher(&login, home)])
        .output()?;
    assert_eq!(startup.status.code(), Some(78));
    assert!(String::from_utf8_lossy(&startup.stderr).contains("Steam proxy helper is missing"));
    Ok(())
}

#[test]
fn recovery_restores_every_partial_migration_boundary_before_config_publication() -> io::Result<()>
{
    for installed in 0..=5 {
        let fixture = Fixture::new()?;
        let mut old = settings()?;
        fixture.install(&old)?;
        // Include a hook that did not exist before this migration.
        fs::remove_file(fixture.paths.data.join(WRAPPER))?;
        let config = fixture.paths.config.join("wdeck/proxy.json");
        let raw = serde_json::to_vec(&old)?;
        fixture.seed(&config, str::from_utf8(&raw).unwrap())?;
        let key = crate::NetworkKey::Saved("72d1d4e5-afca-4087-a8a5-f91b6e1247c3".into());
        let id = old.selected(Scope::Steam).unwrap().to_owned();
        old.migrate_to_network(Some((&key, &id)))?;
        let mut migration = fixture.prepare(&old, true)?;
        assert_eq!(migration.changes.len(), 5);
        let originals: Vec<_> = migration
            .changes
            .iter()
            .map(|change| {
                (
                    change.path.clone(),
                    change.original.as_ref().map(|file| file.bytes.clone()),
                )
            })
            .collect();
        let archive = recovery::entries(&fixture.paths, &migration.changes)?;
        recovery::capture(&config, &raw, &archive)?;
        migration.changes.truncate(installed);
        migration.install(&fixture.paths.home, None, || Ok(()))?;

        // Even a semantically identical external edit revokes recovery authority.
        let mut edited = raw.clone();
        edited.push(b' ');
        fs::write(&config, &edited)?;
        assert!(
            recovery::restore_with_paths(&config, || panic!("read hooks after a stale config"))
                .is_err()
        );
        fs::write(&config, &raw)?;
        let hook = &originals[1].0;
        let known = fs::read(hook)?;
        fs::write(hook, b"modified by the user")?;
        assert!(recovery::restore_hooks(&fixture.paths, &archive, true,).is_err());
        fs::write(hook, &known)?;

        recovery::restore_with_paths(&config, || Ok(fixture.paths))?;
        for (path, bytes) in originals {
            match bytes {
                Some(expected) => assert_eq!(fs::read(path)?, expected, "boundary {installed}"),
                None => assert!(!path.exists(), "boundary {installed}"),
            }
        }
        assert_eq!(fs::read(&config)?, raw);
        assert!(
            !config
                .with_file_name("proxy-v3-before-restore.json")
                .exists()
        );
    }
    Ok(())
}

#[test]
fn empty_stock_steam_command_resolves_after_environment_file() -> io::Result<()> {
    let fixture = Fixture::new()?;
    let root = &fixture.paths.home;
    let login = root.join("cold-helper");
    let wrapper = root.join("steam-wrapper");
    let gamescope = root.join("gamescope-hook");
    let env = root.join("environment");
    let unset_plasma = root.join("no-plasma-hook");
    fixture.seed(
        &login,
        r#"#!/usr/bin/bash
[ "$1" = --proxy-entry ] && [ "$2" = steam ] || exit 78
[ -z "$HTTP_PROXY" ] || exit 79
printf '%s' 'resolved by cold Steam helper'
"#,
    )?;
    fixture.seed(
        &wrapper,
        &format!(
            "{BASH}{}",
            dynamic_launcher(absolute(&login)?, absolute(root)?)
        ),
    )?;
    for exe in [&login, &wrapper] {
        fs::set_permissions(exe, fs::Permissions::from_mode(0o700))?;
    }
    fixture.seed(
        &gamescope,
        &dynamic_gamescope(
            absolute(&wrapper)?,
            absolute(&login)?,
            absolute(root)?,
            absolute(&unset_plasma)?,
        )?,
    )?;
    fixture.seed(&env, "HTTP_PROXY=''\n")?;
    let output = Command::new("/usr/bin/bash")
        .env_clear()
        .env("HTTP_PROXY", "http://inherited.test:80")
        .env("CLIENT", "steam")
        .args([
            "-euc",
            r#"unset CLIENTCMD; . "$1"; set -a; . "$2"; set +a; $CLIENTCMD"#,
            "test",
        ])
        .arg(gamescope)
        .arg(env)
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"resolved by cold Steam helper");
    Ok(())
}
