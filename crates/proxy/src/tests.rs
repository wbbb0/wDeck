use super::*;
#[test]
fn endpoint_requires_an_unambiguous_http_authority_and_explicit_port() {
    for value in [
        "http://127.0.0.1:7890",
        "http://proxy.example:3128",
        "http://localhost:80",
        "http://[::1]:8080",
    ] {
        let endpoint: Endpoint = value.parse().unwrap();
        assert_eq!(endpoint.url(), value);
        assert_eq!(endpoint.authority(), &value[7..]);
    }
    for value in [
        "http://proxy.example",
        "http://proxy.example:0",
        "http://proxy.example:65536",
        "http://proxy.example:+10",
        "http://proxy.example:80/",
        "http://proxy.example:80?path",
        "http://proxy.example:80#fragment",
        "http://user:password@proxy.example:80",
        "http://user%40proxy.example:80",
        "http://-option:80",
        "http://proxy.example;cmd:80",
        "http://proxy.example:80\n--proxy",
        "http://proxy.example\t:80",
        "http://proxy.example\\path:80",
        "http://::1:80",
        "http://[invalid]:80",
        "https://proxy.example:80",
        "socks5://proxy.example:80",
    ] {
        assert!(value.parse::<Endpoint>().is_err(), "{value:?}");
        let json = serde_json::to_string(value).unwrap();
        assert!(serde_json::from_str::<Endpoint>(&json).is_err());
    }
}

#[test]
fn profile_identity_and_assignment_survive_reordering_and_rejection() -> io::Result<()> {
    let mut s = Settings::legacy();
    let primary = s.put_profile(None, " Ｏffice ", "HTTP://Z.Example.:080")?;
    let other = s.put_profile(None, "旅行", "http://[::1]:1080")?;
    assert_eq!(s.profiles()[0].id, other);
    assert_eq!(s.profiles()[1].endpoint.url(), "http://z.example:80");
    s.assign(Scope::Wdeck, Some(&primary))?;
    assert!(!s.managed(Scope::System));
    s.assign(Scope::Steam, Some(&primary))?;
    s.assign(Scope::System, Some(&other))?;
    let before = s.clone();
    for (name, url) in [
        ("other", "http://[0:0:0:0:0:0:0:1]:1080"),
        ("office", "http://example.test:80"),
        ("　不启用代理　", "http://example.test:80"),
        ("a\nb", "http://example.test:80"),
        ("a\u{202e}b", "http://example.test:80"),
        ("other", "http://u:p@example.test:80"),
        ("other", "http://192.168.0.999:80"),
    ] {
        assert!(s.put_profile(None, name, url).is_err());
    }
    assert!(s.assign(Scope::Steam, Some("gone")).is_err());
    assert!(
        s.put_profile(Some("gone"), "test", "http://proxy:80")
            .is_err()
    );
    assert!(s.remove_profile(&primary).is_err());
    assert_eq!(s, before);
    assert_eq!(
        s.put_profile(Some(&primary), "改名", "http://10.1.1.1:7890")?,
        primary
    );
    assert_eq!(s.profiles()[0].id, primary);
    for scope in [Scope::Wdeck, Scope::Steam] {
        assert_eq!(s.selected(scope), Some(primary.as_str()));
        let route = s.route(scope)?;
        assert_eq!(route.endpoint().unwrap().host(), "10.1.1.1");
        assert_eq!(route.no_proxy(), "localhost,127.0.0.1,::1,10.1.1.1");
        s.assign(scope, None)?;
    }
    s.remove_profile(&primary)?;
    assert_eq!(
        s.route(Scope::System)?.no_proxy(),
        "localhost,127.0.0.1,::1"
    );
    assert_eq!(s.route(Scope::Steam)?, Route::default());
    Ok(())
}

#[test]
fn normalized_bypass_cannot_inject_or_shadow_entries() -> io::Result<()> {
    let mut s = Settings::legacy();
    let host = s.put_bypass(None, " .EXAMPLE.org. ")?;
    assert_eq!(host, "example.org");
    assert!(!s.managed(Scope::Steam));
    assert_eq!(s.put_bypass(None, "192.168.1.120/24")?, "192.168.1.0/24");
    assert_eq!(s.put_bypass(None, "2001:db8::1234/64")?, "2001:db8::/64");
    let before = s.clone();
    for bad in [
        "",
        ",",
        "//",
        "10.1.2.3/33",
        "fe80::/129",
        "[::1]",
        "LOCALHOST",
        "example.org",
        "a,b",
        "foo bar",
        "foo\nbar",
        "*.test",
        "foo:443",
        "x@h",
        "http://foo",
        "x=$(hostname)",
        "/path",
        "127.000.0.1",
        "192.168.1.0/24",
        "2001:db8::2/64",
    ] {
        assert!(s.put_bypass(None, bad).is_err(), "{bad:?}");
    }
    assert!(s.put_bypass(Some("gone"), "example.net").is_err());
    assert!(s.put_bypass(Some(&host), "localhost").is_err());
    assert!(s.remove_bypass("gone").is_err());
    assert_eq!(s, before);
    s.put_bypass(Some(&host), "example.net")?;
    assert!(!s.bypass().contains(&host));
    let id = s.put_profile(None, "代理", "http://example.net:7080")?;
    s.assign(Scope::Steam, Some(&id))?;
    assert_eq!(
        s.route(Scope::Steam)?
            .no_proxy()
            .matches("example.net")
            .count(),
        1
    );
    s.put_bypass(None, "*")?;
    for scope in LEGACY_SCOPES {
        let route = s.route(scope)?;
        assert_eq!(route.no_proxy(), "*");
        assert!(route.bootstrap_proxy().is_none());
    }
    s.remove_bypass("*")?;
    assert_eq!(
        s.route(Scope::Steam)?.bootstrap_proxy(),
        Some("example.net:7080")
    );
    Ok(())
}

#[test]
fn no_assignment_still_writes_both_bypass_variables() -> io::Result<()> {
    let mut s = Settings::legacy();
    s.assign(Scope::System, None)?;
    assert!(s.managed(Scope::System) && s.managed(Scope::Steam));
    for item in rules::LOOPBACK {
        s.remove_bypass(item)?;
    }
    let mut cmd = std::process::Command::new("fixture");
    for key in PROXY_KEYS {
        cmd.env(key, "http://session.test:80");
    }
    cmd.env("NO_PROXY", "*");
    s.route(Scope::System)?.apply(&mut cmd);
    let vars = cmd
        .get_envs()
        .map(|(k, v)| (k.to_str().unwrap(), v.map(|s| s.to_str().unwrap())))
        .collect::<BTreeMap<_, _>>();
    for key in PROXY_KEYS {
        assert_eq!(vars[key], None);
    }
    for key in ["no_proxy", "NO_PROXY"] {
        assert_eq!(vars[key], Some(""));
    }
    Ok(())
}

#[test]
fn list_limits_are_transactional() -> io::Result<()> {
    let mut s = Settings::legacy();
    for i in 1..=MAX_PROFILES {
        s.put_profile(None, &format!("代理 {i}"), &format!("http://proxy:{i}"))?;
    }
    assert!(s.put_profile(None, "代理 0", "http://proxy:9000").is_err());
    let max = "a".repeat(61);
    let name = [max.as_str(); 4].join(".");
    for i in 0..15 {
        s.put_bypass(None, &format!("{i}{name}"))?;
    }
    let before = s.clone();
    assert!(s.put_bypass(None, &format!("x{name}")).is_err());
    assert_eq!(s, before);
    Ok(())
}

#[test]
fn armada_has_its_own_v2_compatible_route_without_desktop_takeover() -> io::Result<()> {
    let mut s = Settings::legacy();
    let legacy = serde_json::to_value(&s)?;
    assert!(legacy.get("armada_update_profile").is_none());
    let id = s.put_profile(None, "OS", "http://updates.example:7890")?;
    s.assign(Scope::Armada, Some(&id))?;
    assert!(!s.managed(Scope::System) && !s.managed(Scope::Steam));
    assert_eq!(
        s.route(Scope::Armada)?.endpoint().unwrap().host(),
        "updates.example"
    );
    assert!(s.remove_profile(&id).is_err());
    let wire = serde_json::to_value(&s)?;
    assert_eq!(legacy["assignments"], wire["assignments"]);
    let mut restored: Settings = serde_json::from_value(wire)?;
    restored.validate()?;
    assert_eq!(restored, s);
    restored.profiles.clear(); // previous versions can remove an unfamiliar reference
    restored.validate()?;
    assert!(restored.route(Scope::Armada).is_err());
    assert!(restored.route(Scope::Steam)?.endpoint().is_none());
    restored.assign(Scope::Armada, None)?;
    assert_eq!(restored, Settings::legacy());
    Ok(())
}

fn network_fixture(id: u128, kind: network::Kind, active: u8) -> network::Network {
    network::Network {
        kind,
        uuid: Uuid::from_u128(id).to_string(),
        name: "Same SSID".into(),
        medium: "wifi".into(),
        bus: "0123456789abcdef0123456789abcdef".into(),
        owner: ":1.42".into(),
        active: format!("/org/freedesktop/NetworkManager/ActiveConnection/{active}"),
        path: format!("/org/freedesktop/NetworkManager/Settings/{active}"),
        binding: String::new(),
    }
}

fn resolved_url(
    settings: &Settings,
    scope: Scope,
    network: &network::Primary,
) -> io::Result<Option<String>> {
    let PolicyRoute::Apply(route) = settings.resolve(scope, network)? else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    Ok(route.endpoint().map(|endpoint| endpoint.url().to_owned()))
}

#[test]
fn network_resolution_uses_config_uuid_and_exact_active_identity() -> io::Result<()> {
    use network::{Kind, Primary};

    let first_url = "http://house.test:8010";
    let second_url = "http://away.test:8011";
    let mut settings = Settings {
        temporary: Temporary::empty(),
        ..Settings::default()
    };
    let first = settings.put_profile(None, "Home", first_url)?;
    let second = settings.put_profile(None, "Away", second_url)?;
    let home = network_fixture(1, Kind::Saved, 1);
    let ethernet = network_fixture(2, Kind::Saved, 2);
    let transient = network_fixture(3, Kind::Temporary, 3);
    settings.select_network(&NetworkKey::from(&home), Some(&first))?;
    settings.select_network(&NetworkKey::from(&ethernet), Some(&second))?;
    settings.select_network(&NetworkKey::from(&transient), Some(&second))?;

    assert_eq!(
        resolved_url(&settings, Scope::Wdeck, &Primary::Unknown)?,
        None
    );
    for scope in SCOPES {
        settings.set_enabled(scope, true)?;
    }
    assert_eq!(
        settings.resolve(Scope::System, &Primary::Unknown)?,
        PolicyRoute::Inherit
    );
    settings.enable_integration();
    for scope in SCOPES {
        assert!(settings.needs_network(scope));
        assert_eq!(
            resolved_url(&settings, scope, &Primary::Known(home.clone()))?.as_deref(),
            Some(first_url)
        );
        assert_eq!(
            resolved_url(&settings, scope, &Primary::Known(ethernet.clone()))?.as_deref(),
            Some(second_url)
        );
        assert_eq!(
            resolved_url(&settings, scope, &Primary::Known(transient.clone()))?.as_deref(),
            Some(second_url)
        );
        assert_eq!(
            resolved_url(
                &settings,
                scope,
                &Primary::Known(network_fixture(3, Kind::Temporary, 4))
            )?,
            None
        );
        assert_eq!(
            resolved_url(
                &settings,
                scope,
                &Primary::Known(network_fixture(4, Kind::Saved, 4))
            )?,
            None
        );
    }
    assert_eq!(
        settings
            .resolve(Scope::Steam, &Primary::Offline)
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotConnected,
    );
    assert_eq!(
        settings
            .resolve(Scope::Steam, &Primary::Unknown)
            .unwrap_err()
            .kind(),
        io::ErrorKind::WouldBlock,
    );
    let mut resumed = transient.clone();
    resumed.owner = ":1.77".into();
    assert_eq!(
        resolved_url(&settings, Scope::Wdeck, &Primary::Known(resumed))?,
        None
    );
    let mut roamed = home.clone();
    roamed.active.push('9');
    assert_eq!(
        resolved_url(&settings, Scope::Wdeck, &Primary::Known(roamed))?.as_deref(),
        Some(first_url)
    );
    settings.temporary = Temporary::Error;
    assert!(
        settings
            .resolve(Scope::Wdeck, &Primary::Known(transient))
            .is_err()
    );
    settings.replace_profile(&first, Some(&second)).unwrap_err();
    Ok(())
}

#[test]
fn migration_keeps_activation_explicit_and_does_not_bind_unselected_networks() -> io::Result<()> {
    use network::{Kind, Primary};

    let mut settings = Settings::legacy();
    let home = settings.put_profile(None, "Home", "http://home.test:8080")?;
    let work = settings.put_profile(None, "Work", "http://work.test:8080")?;
    settings.assign(Scope::Wdeck, Some(&home))?;
    settings.assign(Scope::Steam, Some(&work))?;
    settings.armada_update_profile = Some(Uuid::new_v4().to_string());
    let expected = settings.clone();
    assert!(settings.migration_pending());
    assert_eq!(
        resolved_url(&settings, Scope::Wdeck, &Primary::Offline)?.as_deref(),
        Some("http://home.test:8080")
    );
    let transient = network_fixture(4, Kind::Temporary, 1);
    assert!(
        settings
            .migrate_to_network(Some((&NetworkKey::from(&transient), &home)))
            .is_err()
    );
    assert!(settings.migrate_to_network(None).is_err());
    assert_eq!(settings, expected);

    let chosen = network_fixture(5, Kind::Saved, 1);
    settings.migrate_to_network(Some((&NetworkKey::from(&chosen), &work)))?;
    assert!(settings.is_per_network() && !settings.migration_pending());
    assert_eq!(settings.profiles().len(), 2);
    assert!(settings.managed(Scope::System));
    assert!(!settings.enabled(Scope::System));
    assert_eq!(
        resolved_url(&settings, Scope::Steam, &Primary::Known(chosen))?.as_deref(),
        Some("http://work.test:8080")
    );
    assert_eq!(
        resolved_url(
            &settings,
            Scope::Wdeck,
            &Primary::Known(network_fixture(6, Kind::Saved, 2))
        )?,
        None
    );
    assert!(settings.resolve(Scope::Armada, &Primary::Unknown).is_err());
    settings.set_enabled(Scope::Armada, false)?;
    assert_eq!(
        resolved_url(&settings, Scope::Armada, &Primary::Unknown)?,
        None
    );
    Ok(())
}

#[test]
fn missing_network_reference_stays_an_error_until_explicitly_unbound() -> io::Result<()> {
    use network::{Kind, Primary};
    let mut settings = Settings::default();
    let id = settings.put_profile(None, "Home", "http://home.test:8080")?;
    let network = network_fixture(8, Kind::Saved, 1);
    let key = NetworkKey::from(&network);
    settings.select_network(&key, Some(&id))?;
    settings.set_enabled(Scope::Wdeck, true)?;
    settings.profiles.clear();
    settings.validate()?;
    assert!(
        settings
            .resolve(Scope::Wdeck, &Primary::Known(network.clone()))
            .is_err()
    );
    settings.select_network(&key, None)?;
    assert_eq!(
        resolved_url(&settings, Scope::Wdeck, &Primary::Known(network))?,
        None
    );
    Ok(())
}

#[test]
fn curl_uses_each_actual_proxy_and_does_not_fall_back_to_the_origin() -> io::Result<()> {
    use network::{Kind, Primary};
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        process::Command,
        thread,
        time::{Duration, Instant},
    };

    fn serve_once(
        listener: TcpListener,
        marker: &'static str,
    ) -> thread::JoinHandle<io::Result<String>> {
        thread::spawn(move || {
            listener.set_nonblocking(true)?;
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        socket.set_read_timeout(Some(Duration::from_secs(1)))?;
                        socket.set_write_timeout(Some(Duration::from_secs(1)))?;
                        let mut request = String::new();
                        let mut reader = BufReader::new(&socket);
                        reader.read_line(&mut request)?;
                        for line in reader.lines() {
                            if line?.is_empty() {
                                break;
                            }
                        }
                        write!(
                            socket,
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{marker}",
                            marker.len()
                        )?;
                        return Ok(request);
                    }
                    Err(err)
                        if err.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(err) => return Err(err),
                }
            }
        })
    }

    let origin = TcpListener::bind("127.0.0.2:0")?;
    let proxy_a = TcpListener::bind("127.0.0.1:0")?;
    let proxy_b = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}/probe", origin.local_addr()?);
    let mut settings = Settings::default();
    let first =
        settings.put_profile(None, "Office", &format!("http://{}", proxy_a.local_addr()?))?;
    let second =
        settings.put_profile(None, "Mobile", &format!("http://{}", proxy_b.local_addr()?))?;
    let office = network_fixture(61, Kind::Saved, 61);
    let mobile = network_fixture(62, Kind::Saved, 62);
    let direct = network_fixture(63, Kind::Saved, 63);
    settings.set_enabled(Scope::Wdeck, true)?;
    settings.select_network(&NetworkKey::from(&office), Some(&first))?;
    settings.select_network(&NetworkKey::from(&mobile), Some(&second))?;
    let request = |network| -> io::Result<std::process::Output> {
        let PolicyRoute::Apply(route) = settings.resolve(Scope::Wdeck, &Primary::Known(network))?
        else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        let mut curl = Command::new("/usr/bin/curl");
        curl.env_clear()
            .args(["-q", "--silent", "--fail", "--max-time", "2", &url]);
        route.apply(&mut curl);
        curl.output()
    };

    let a = serve_once(proxy_a, "first proxy");
    let b = serve_once(proxy_b, "second proxy");
    assert_eq!(request(office.clone())?.stdout, b"first proxy");
    assert_eq!(request(mobile)?.stdout, b"second proxy");
    assert!(a.join().unwrap()?.starts_with(&format!("GET {url} ")));
    assert!(b.join().unwrap()?.starts_with(&format!("GET {url} ")));

    let fallback_probe = origin.try_clone()?;
    let origin = serve_once(origin, "origin");
    assert!(!request(office)?.status.success());
    assert_eq!(request(direct)?.stdout, b"origin");
    assert!(origin.join().unwrap()?.starts_with("GET /probe "));
    fallback_probe.set_nonblocking(true)?;
    assert_eq!(
        fallback_probe.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    Ok(())
}

#[test]
fn temporary_pruning_requires_proof_and_keeps_the_active_nonprimary_network() -> io::Result<()> {
    use network::{Kind, Primary, Snapshot};
    let mut settings = Settings {
        temporary: Temporary::empty(),
        ..Settings::default()
    };
    let id = settings.put_profile(None, "A", "http://proxy.test:80")?;
    let first = network_fixture(70, Kind::Temporary, 1);
    let second = network_fixture(71, Kind::Temporary, 2);
    settings.select_network(&NetworkKey::from(&first), Some(&id))?;
    settings.select_network(&NetworkKey::from(&second), Some(&id))?;
    let mut facts = Snapshot {
        primary: Primary::Known(network_fixture(72, Kind::Saved, 3)),
        active: Vec::new(),
        active_paths: None,
        profile: None,
        bus: first.bus.clone(),
        owner: first.owner.clone(),
    };
    settings.prune_disconnected(&facts);
    assert_eq!(settings.temporary_bindings().count(), 2);
    // NM still owns this path, even though its configuration is currently invisible.
    facts.active_paths = Some(vec![second.active.clone()]);
    settings.prune_disconnected(&facts);
    assert_eq!(settings.selected_network(&NetworkKey::from(&first)), None);
    assert_eq!(
        settings.selected_network(&NetworkKey::from(&second)),
        Some(id.as_str())
    );
    facts.owner = ":1.99".into();
    settings.prune_disconnected(&facts);
    assert_eq!(settings.temporary_bindings().count(), 0);
    Ok(())
}

#[test]
fn launch_direct_clears_only_confirmed_offline_routes() -> io::Result<()> {
    use network::{Kind, Primary};
    let mut settings = Settings::default();
    let id = settings.put_profile(None, "A", "http://proxy.test:80")?;
    let network = network_fixture(80, Kind::Saved, 1);
    settings.select_network(&NetworkKey::from(&network), Some(&id))?;
    settings.set_enabled(Scope::System, true)?;
    settings.set_enabled(Scope::Steam, true)?;
    settings.set_enabled(Scope::Wdeck, true)?;
    assert_eq!(
        settings.resolve_launch(Scope::System, &Primary::Offline)?,
        PolicyRoute::Inherit
    );
    settings.enable_integration();
    for scope in [Scope::System, Scope::Steam] {
        assert_eq!(
            settings.resolve_launch(scope, &Primary::Offline)?,
            PolicyRoute::Apply(Route::default())
        );
        assert_eq!(
            settings
                .resolve(scope, &Primary::Offline)
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotConnected
        );
        assert_eq!(
            settings
                .resolve_launch(scope, &Primary::Unknown)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        let primary = Primary::Known(network.clone());
        assert_eq!(
            settings.resolve_launch(scope, &primary)?,
            settings.resolve(scope, &primary)?
        );
    }
    assert!(
        settings
            .resolve_launch(Scope::Wdeck, &Primary::Offline)
            .is_err()
    );
    settings.profiles.clear();
    assert!(
        settings
            .resolve_launch(Scope::Steam, &Primary::Known(network))
            .is_err()
    );
    Ok(())
}
