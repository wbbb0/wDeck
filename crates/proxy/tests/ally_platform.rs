#![cfg(unix)]

use std::{env, fs, path::Path, process::Command};
use wdeck_proxy::{
    integration,
    network::{Kind, Network, Primary},
    NetworkKey, PolicyRoute, Scope, Settings,
};

const CASE: &str = "WDECK_TEST_ALLY_PROXY";
const SEED: &[u8] = b"owned by the desktop fixture\n";
const HOOKS: &[&str] = &[
    "config/environment.d/zz-wdeck-proxy.conf",
    "config/plasma-workspace/env/zz-wdeck-proxy.sh",
    "config/gamescope-session-plus/sessions.d/steam",
    "data/applications/steam.desktop",
    "data/wdeck/proxy/launch-steam",
];

#[test]
fn ally_proxy_save_keeps_local_routes_without_external_hooks() {
    if let Some(root) = env::var_os(CASE) {
        verify_store(Path::new(&root));
        return;
    }
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let child = Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "ally_proxy_save_keeps_local_routes_without_external_hooks",
        ])
        .env("WDECK_PLATFORM", "gamescope-x86_64")
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env(CASE, root)
        .output()
        .unwrap();
    assert!(
        child.status.success(),
        "{}",
        String::from_utf8_lossy(&child.stdout)
    );
}

fn verify_store(root: &Path) {
    assert!(!integration::external_hooks_supported());
    let original = Settings::load().unwrap();
    assert!(!original.managed(Scope::System));
    original.save_if_unchanged(&original).unwrap();
    for relative in HOOKS {
        let path = root.join(relative);
        assert!(!path.exists());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, SEED).unwrap();
    }

    let original = Settings::load().unwrap();
    let network = Network {
        kind: Kind::Saved,
        uuid: "c357ba7b-90c2-49f5-8eca-a8478ba92226".into(),
        name: "fixture".into(),
        medium: "wifi".into(),
        bus: String::new(),
        owner: String::new(),
        active: String::new(),
        path: String::new(),
        binding: Box::default(),
        local: None,
    };
    let key = NetworkKey::from(&network);
    let primary = Primary::Known(network);
    let mut next = original.clone();
    let shared = next
        .put_profile(None, "Shared", "http://shared.test:8080")
        .unwrap();
    let legacy = next
        .put_profile(None, "Imported", "http://imported.test:8080")
        .unwrap();
    next.enable_integration();
    next.select_network(&key, Some(&shared)).unwrap();
    for scope in [Scope::System, Scope::Steam, Scope::Wdeck] {
        next.set_enabled(scope, true).unwrap();
    }
    assert!(next.managed(Scope::System) && next.managed(Scope::Steam));
    assert!(integration::inspect(&next).unwrap().conflicts().is_empty());
    next.save_if_unchanged(&original).unwrap();
    assert!(original.save_if_unchanged(&original).is_err());
    let saved = Settings::load().unwrap();
    for scope in [Scope::System, Scope::Steam, Scope::Wdeck] {
        let PolicyRoute::Apply(route) = saved.resolve(scope, &primary).unwrap() else {
            panic!("expected explicit route");
        };
        assert_eq!(route.endpoint().unwrap().url(), "http://shared.test:8080");
    }

    let path = root.join("config/wdeck/proxy.json");
    let mut legacy_file = serde_json::to_value(&saved).unwrap();
    legacy_file["armada_update_profile"] = serde_json::json!(legacy);
    fs::write(&path, serde_json::to_vec(&legacy_file).unwrap()).unwrap();
    let baseline = Settings::load().unwrap();
    let mut edited = baseline.clone();
    assert_eq!(edited.selected(Scope::Armada), Some(legacy.as_str()));
    assert_eq!(
        edited.route(Scope::Armada).unwrap_err().kind(),
        std::io::ErrorKind::Unsupported
    );
    assert!(edited.set_enabled(Scope::Armada, false).is_err());
    assert!(edited.remove_profile(&legacy).unwrap_err().kind() == std::io::ErrorKind::Unsupported);
    edited.set_enabled(Scope::Wdeck, false).unwrap();
    edited.save_if_unchanged(&baseline).unwrap();
    assert_eq!(
        Settings::load().unwrap().selected(Scope::Armada),
        Some(legacy.as_str())
    );
    for relative in HOOKS {
        assert_eq!(fs::read(root.join(relative)).unwrap(), SEED);
    }
    assert!(!root.join("config/wdeck/proxy-backups").exists());
}
