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
    let mut s = Settings::default();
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
    assert!(s
        .put_profile(Some("gone"), "test", "http://proxy:80")
        .is_err());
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
    let mut s = Settings::default();
    let host = s.put_bypass(None, " .EXAMPLE.org. ")?;
    assert_eq!(host, "example.org");
    assert!(s.managed(Scope::Steam));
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
    for scope in SCOPES {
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
    let mut s = Settings::default();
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
    let mut s = Settings::default();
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
    let mut s = Settings::default();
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
    assert_eq!(restored, Settings::default());
    Ok(())
}
