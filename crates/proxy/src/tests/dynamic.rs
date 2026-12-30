use super::*;
use network::{Kind, Network, Primary};
use serde_json::json;

const MAC: &str = "02:AB:CD:00:01:23";

fn primary(neighbors: Value, gateway: Option<&str>) -> Network {
    let mut network = network_fixture(91, Kind::Saved, 1);
    network.local = Some(
        serde_json::from_value(json!({
            "interface":"lan91","index":7, "addresses":["192.0.2.10"],
            "gateway":gateway,"neighbors":neighbors,
        }))
        .unwrap(),
    );
    network
}

fn peer(ip: &str, fresh: bool) -> Value {
    json!({"ip":ip, "mac":MAC, "valid":fresh, "name":"Studio"})
}

#[test]
fn only_connection_changes_revoke_the_saved_network_selection() {
    let first = primary(json!([peer("192.0.2.1", true)]), Some("192.0.2.1"));
    let mut other = primary(json!([]), Some("192.0.2.1"));
    assert!(first.same_activation(&other));
    other.local.as_mut().unwrap().index = 8;
    assert!(!first.same_activation(&other));
    other.local.as_mut().unwrap().index = 7;
    other.active.push('2');
    assert!(!first.same_activation(&other));
    assert!(!first.same_activation(&primary(json!([]), None)));
}

#[test]
fn target_validates_the_selected_source_and_preserves_old_urls() -> io::Result<()> {
    let mut settings = Settings::default();
    let id = settings.put_profile(None, "old", "http://[2001:db8::1]:8000")?;
    let target = &settings.profiles()[0].endpoint;
    assert_eq!(target.host(), Host::Fixed("2001:db8::1".into()));
    assert_eq!(target.port(), 8000);
    assert_eq!(serde_json::to_value(target)?, "http://[2001:db8::1]:8000");
    for bad in ["proxy:80", "http://proxy", "user:password@proxy", "::1/foo"] {
        assert!(Target::new(Host::Fixed(bad.into()), 80).is_err());
    }
    for bad in [
        "00:00:00:00:00:00",
        "FF:FF:FF:FF:FF:FF",
        "01:00:00:00:00:01",
        "02-34:56:78:90:ab",
        "02:00:gg:00:00:ab",
        "1234567890",
    ] {
        assert!(Target::new(Host::Mac(bad.into()), 80).is_err());
    }
    assert!(Target::new(Host::Gateway, 0).is_err());
    let mac = Target::new(Host::Mac("02-ab-cd-00-01-23".into()), 65535)?;
    assert_eq!(mac.host(), Host::Mac(MAC.into()));
    assert_eq!(mac, Target::new(Host::Mac("02abcd000123".into()), 65535)?);
    settings.put_target(Some(&id), "old", mac.clone())?;
    assert!(settings.put_target(None, "duplicate", mac).is_err());
    let gateway = Target::new(Host::Gateway, 65535)?;
    settings.put_target(None, "router", gateway.clone())?;
    assert!(settings.put_target(None, "duplicate", gateway).is_err());
    settings.put_target(
        None,
        "fixed",
        Target::new(Host::Fixed("192.0.2.1".into()), 65535)?,
    )?;
    let encoded = serde_json::to_value(&settings)?;
    let restored: Settings = serde_json::from_value(encoded)?;
    restored.validate()?;
    assert_eq!(restored, settings);
    for malformed in [
        json!({"source":"gateway","port":0}),
        json!({"source":"gateway","port":65536}),
        json!({"source":"gateway","port":80,"ip":"192.0.2.5"}),
        json!({"source":"mac","port":80,"mac":"bad"}),
        json!({"source":"mac","port":80,"mac":MAC,"password":"forbidden"}),
    ] {
        assert!(serde_json::from_value::<Target>(malformed).is_err());
    }
    Ok(())
}

#[test]
fn no_missing_stale_or_ambiguous_address_can_reuse_a_previous_result() -> io::Result<()> {
    let mac = Target::new(Host::Mac(MAC.into()), 8080)?;
    let gateway = Target::new(Host::Gateway, 8080)?;
    let fixed = Target::new(Host::Fixed("Example.TEST".into()), 80)?;
    let mut network = primary(json!([]), None);
    assert_eq!(gateway.resolve(&network), Err(ResolveError::MissingGateway));
    assert_eq!(mac.resolve(&network), Err(ResolveError::MissingMac));
    network.local = None;
    assert_eq!(mac.resolve(&network), Err(ResolveError::Unavailable));
    assert_eq!(fixed.resolve(&network).unwrap().host(), "example.test");
    let mut settings = Settings::default();
    let id = settings.put_target(None, "follow", mac.clone())?;
    settings.select_network(&NetworkKey::from(&network), Some(&id))?;
    settings.set_enabled(Scope::Wdeck, true)?;
    for (rows, error) in [
        (Value::Null, ResolveError::Unavailable),
        (json!([]), ResolveError::MissingMac),
        (json!([peer("192.0.2.5", false)]), ResolveError::ExpiredMac),
        (
            json!([peer("192.0.2.5", true), peer("192.0.2.6", true)]),
            ResolveError::AmbiguousMac,
        ),
    ] {
        let n = primary(rows, None);
        assert_eq!(mac.resolve(&n), Err(error));
        assert!(n.candidates().iter().all(|c| c.mac.is_none()));
        let err = settings
            .resolve(Scope::Wdeck, &Primary::Known(n))
            .unwrap_err();
        assert_eq!(
            err.get_ref().and_then(|e| e.downcast_ref::<ResolveError>()),
            Some(&error)
        );
    }
    Ok(())
}

#[test]
fn every_scope_uses_only_current_evidence_and_bypasses_the_actual_endpoint() -> io::Result<()> {
    let mut settings = Settings::default();
    let mac = Target::new(Host::Mac(MAC.into()), 3128)?;
    let id = settings.put_target(None, "follow", mac)?;
    let n = primary(json!([peer("192.0.2.1", true)]), Some("192.0.2.1"));
    assert_eq!(n.candidates().len(), 1);
    let candidate = &n.candidates()[0];
    assert!(candidate.gateway);
    assert_eq!(candidate.name, "Studio");
    assert_eq!(candidate.mac.as_deref(), Some(MAC));
    settings.select_network(&NetworkKey::from(&n), Some(&id))?;
    let current = Primary::Known(n);
    assert!(settings.effective_profile(&current)?.is_none());
    settings.set_enabled(Scope::System, true)?;
    assert!(settings.effective_profile(&current)?.is_none());
    settings.enable_integration();
    assert_eq!(settings.effective_profile(&current)?.unwrap().id, id);
    assert!(settings.effective_profile(&Primary::Unknown).is_err());
    assert!(settings.effective_profile(&Primary::Offline)?.is_none());
    for scope in SCOPES {
        settings.set_enabled(scope, true)?;
    }
    let next = primary(
        json!([peer("192.0.2.1", false), peer("192.0.2.7", true)]),
        Some("192.0.2.254"),
    );
    assert_eq!(next.candidates().len(), 2);
    let next = Primary::Known(next);
    let encoded = serde_json::to_string(&settings)?;
    assert!(!encoded.contains("192.0.2."));
    for (facts, ip) in [
        (&current, "192.0.2.1"),
        (&next, "192.0.2.7"),
        (&current, "192.0.2.1"),
    ] {
        for scope in SCOPES {
            let PolicyRoute::Apply(route) = settings.resolve_launch(scope, facts)? else {
                panic!()
            };
            assert_eq!(route.endpoint().unwrap().host(), ip);
            assert_eq!(route.no_proxy(), format!("localhost,127.0.0.1,::1,{ip}"));
            assert_eq!(route.bootstrap_proxy(), Some(format!("{ip}:3128").as_str()));
        }
    }
    settings.put_target(Some(&id), "router", Target::new(Host::Gateway, 3128)?)?;
    assert_eq!(
        resolved_url(&settings, Scope::Wdeck, &next)?.as_deref(),
        Some("http://192.0.2.254:3128")
    );
    assert_eq!(
        resolved_url(&settings, Scope::Steam, &current)?.as_deref(),
        Some("http://192.0.2.1:3128")
    );
    settings.put_bypass(None, "*")?;
    assert!(settings.effective_profile(&next)?.is_none());
    assert_eq!(
        resolved_url(
            &settings,
            Scope::Wdeck,
            &Primary::Known(primary(json!([]), None))
        )?,
        None
    );
    Ok(())
}
