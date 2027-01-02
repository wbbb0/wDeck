use super::*;
use serde_json::{json, Value};

fn image(c: char) -> String {
    format!("sha256:{}", c.to_string().repeat(64))
}

fn views() -> (Value, Value) {
    let mut os = json!({
        "channel":"preview", "channels":["stable","beta","preview"], "repository":OFFICIAL[0],
        "booted":{"version":"A","image":format!("{}:beta", OFFICIAL[0]), "checksum":"a".repeat(64), "incompatible":false},
        "rollback_queued":false, "staged":null, "reboot_ready":false
    });
    os["rollback"] = os["booted"].clone();
    os["rollback"]["version"] = json!("B");
    os["rollback"]["checksum"] = json!("b".repeat(64));
    let rpm = json!({"deployments":[
        {"booted":true, "checksum":os["booted"]["checksum"],
         "container-image-reference": format!("ostree-image-signed:docker://{}:beta",OFFICIAL[0]),
         "container-image-reference-digest":image('1')},
        {"booted":false, "checksum":os["rollback"]["checksum"],
         "container-image-reference": format!("ostree-image-signed:docker://{}:beta",OFFICIAL[0]),
         "container-image-reference-digest":image('2')}
    ]});
    (os, rpm)
}

#[test]
fn rollback_needs_one_verified_matching_official_image_but_still_displays_old_version() {
    let (os, rpm) = views();
    let unavailable = |os: &Value, rpm: &Value| {
        let local = parse(os, rpm).unwrap();
        assert_eq!(local.previous.as_deref(), Some("B"));
        assert!(local.previous_checksum.is_none());
    };
    for (key, value) in [
        ("container-image-reference", json!(null)),
        (
            "container-image-reference",
            json!("ostree-unverified-registry:ghcr.io/armada-os/armada:beta"),
        ),
        (
            "container-image-reference",
            json!("ostree-image-signed:docker://ghcr.io/armada-os/armada:testing"),
        ),
        ("container-image-reference-digest", json!("none")),
        ("checksum", json!("c".repeat(64))),
        ("checksum", Value::Null),
    ] {
        let mut other = rpm.clone();
        other["deployments"][1][key] = value;
        unavailable(&os, &other);
    }
    for missing in ["image", "checksum", "incompatible"] {
        let mut other = os.clone();
        other["rollback"][missing] = Value::Null;
        unavailable(&other, &rpm);
    }
    let mut duplicate = rpm.clone();
    duplicate["deployments"]
        .as_array_mut()
        .unwrap()
        .push(rpm["deployments"][1].clone());
    unavailable(&os, &duplicate);
    let mut other = rpm.clone();
    other["deployments"].as_array_mut().unwrap().pop();
    unavailable(&os, &other);
    for (reference, valid) in [
        ("ghcr.io/armada-os/armada:testing", true),
        ("ghcr.io/virtudude/armada:stable", true),
        ("ghcr.io/armada-os/armada:preview", false),
        ("ghcr.io/armada-os/armada-local:stable", false),
    ] {
        let mut os = os.clone();
        let mut rpm = rpm.clone();
        os["rollback"]["image"] = json!(reference);
        rpm["deployments"][1]["container-image-reference"] =
            json!(format!("ostree-image-signed:docker://{reference}"));
        rpm["deployments"].as_array_mut().unwrap().reverse();
        if valid {
            assert_eq!(
                parse(&os, &rpm).unwrap().previous_checksum,
                Some("b".repeat(64))
            );
        } else {
            unavailable(&os, &rpm);
        }
    }
}

fn parse(os: &Value, rpm: &Value) -> Result<Local, String> {
    parse_local(
        os.to_string().as_bytes(),
        rpm.to_string().as_bytes(),
        Service::default(),
    )
}

#[test]
fn selected_channel_can_differ_from_booted_without_claiming_an_update() {
    let (mut os, mut rpm) = views();
    let local = parse(&os, &rpm).unwrap();
    assert!(!local.helper.ready());
    assert_eq!(local.current, "A");
    assert_eq!(local.channel, "preview");
    assert_eq!(local.previous.as_deref(), Some("B"));
    assert_eq!(local.previous_checksum, Some("b".repeat(64)));
    assert!(local.pending.is_none());
    os["rollback"]["incompatible"] = json!(true);
    assert!(parse(&os, &rpm).unwrap().previous_checksum.is_none());
    os["rollback"]["incompatible"] = json!(false);
    os["reboot_ready"] = json!(true);
    os["rollback_queued"] = json!(true);
    let rollback = parse(&os, &rpm).unwrap();
    assert!(rollback.rollback);
    assert_eq!(rollback.pending.as_deref(), Some("B"));
    assert_eq!(rollback.pending_digest, Some(image('2')));
    os["rollback_queued"] = json!(false);
    os["staged"] = os["rollback"].take();
    rpm["deployments"].as_array_mut().unwrap().reverse();
    let staged = parse(&os, &rpm).unwrap();
    assert!(!staged.rollback);
    assert_eq!(staged.pending, rollback.pending);
    assert_eq!(staged.pending_digest, rollback.pending_digest);
}

#[test]
fn no_unverified_reference_or_mixed_deployment_snapshots() {
    let (os, rpm) = views();
    for bad in [
        "ostree-unverified-registry:ghcr.io/armada-os/armada:beta",
        "ostree-image-signed:docker://ghcr.io/armada-os/armada-extra:beta",
    ] {
        let mut other = rpm.clone();
        other["deployments"][0]["container-image-reference"] = json!(bad);
        assert!(parse(&os, &other).is_err());
    }
    for (key, value) in [
        ("booted", json!(false)),
        ("checksum", json!("b".repeat(64))),
        ("container-image-reference-digest", json!("invalid")),
    ] {
        let mut other = rpm.clone();
        other["deployments"][0][key] = value;
        assert!(parse(&os, &other).is_err());
    }
    for (key, value) in [
        ("repository", json!("ghcr.io/armada-os/armada2")),
        ("channel", json!("../../other")),
        ("reboot_ready", json!(true)),
    ] {
        let mut other = os.clone();
        other[key] = value;
        assert!(parse(&other, &rpm).is_err());
    }
}

#[test]
fn registry_probe_is_bound_to_preview_tag_and_explicit_route() {
    let (os, rpm) = views();
    let mut local = parse(&os, &rpm).unwrap();
    let direct = inspect(&local, &Route::default()).unwrap();
    assert_eq!(
        direct.get_args().last().unwrap(),
        "docker://ghcr.io/armada-os/armada:testing"
    );
    assert!(direct
        .get_envs()
        .any(|(k, v)| k == "https_proxy" && v.is_none()));
    let proxy = Route::Http {
        endpoint: "http://example.test:3128".parse().unwrap(),
        no_proxy: "localhost".into(),
    };
    let cmd = inspect(&local, &proxy).unwrap();
    let env = cmd.get_envs().collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(
        env[std::ffi::OsStr::new("HTTPS_PROXY")].unwrap(),
        "http://example.test:3128"
    );
    assert_eq!(env[std::ffi::OsStr::new("no_proxy")].unwrap(), "localhost");
    local.repository.push_str(".invalid");
    assert!(inspect(&local, &proxy).is_err());
}

#[test]
fn missing_layers_reserve_and_identity_are_independent_of_version_text() {
    let (os, rpm) = views();
    let local = parse(&os, &rpm).unwrap();
    let mut remote = json!({"Digest":image('3'),"Labels":{"org.opencontainers.image.version":"A"},
        "LayersData":[{"Digest":image('4'),"Size":17},{"Digest":image('5'),"Size":6}]});
    let refs = format!("ostree/container/blob/sha256_3A_{}\n", "4".repeat(64));
    let query = |remote: &Value, refs: Option<&[u8]>| {
        candidate(&local, remote.to_string().as_bytes(), refs, Some(5))
    };
    let update = query(&remote, Some(refs.as_bytes())).unwrap();
    assert!(update.available);
    assert_eq!(update.download_bytes, Some(6));
    assert_eq!(update.enough_space, Some(false));
    assert_eq!(query(&remote, None).unwrap().download_bytes, None);
    remote["LayersData"][0]["Size"] = json!(u64::MAX);
    assert_eq!(query(&remote, Some(b"")).unwrap().download_bytes, None);
    remote["Digest"] = json!(local.digest);
    assert!(!query(&remote, None).unwrap().available);
    remote["Digest"] = json!("fake");
    assert!(query(&remote, None).is_err());
    const GIB: u64 = 1 << 30;
    assert_eq!(usable_bytes(100 * GIB + 1, 4 * GIB, false), Some(GIB - 1));
    assert_eq!(usable_bytes(100 * GIB, 4 * GIB, true), Some(2 * GIB));
    assert_eq!(usable_bytes(8 * GIB, 1, false), Some(0));
}

#[test]
fn mixed_or_untrusted_pending_deployments_never_authorize_a_restart() {
    let (mut os, mut rpm) = views();
    os["reboot_ready"] = json!(true);
    os["rollback_queued"] = json!(true);
    let rollback = parse(&os, &rpm).unwrap();
    assert_eq!(
        rollback.reboot_target(),
        rollback.previous_checksum.as_deref()
    );
    os["staged"] = os["rollback"].clone();
    assert!(parse(&os, &rpm).is_err());
    os["rollback_queued"] = json!(false);
    assert_eq!(
        parse(&os, &rpm).unwrap().reboot_target(),
        Some(image('2').as_str())
    );
    rpm["deployments"][1]["container-image-reference"] =
        json!("ostree-unverified-registry:ghcr.io/armada-os/armada:beta");
    let unknown = parse(&os, &rpm).unwrap();
    assert!(unknown.pending.is_some() && unknown.reboot_target().is_none());
}
