#![cfg(unix)]

use std::{env, fs, io, process::Command};
use wdeck_proxy::{
    network::{Network, Primary},
    Host, NetworkKey, PolicyRoute, Scope, Settings, Target,
};

// A cold reader must never inherit an address derived by the writer.
#[test]
fn independent_launchers_follow_their_own_network_snapshot() -> io::Result<()> {
    const CASE: &str = "WDECK_TEST_DYNAMIC_CONFIG";
    if let Some(step) = env::var_os(CASE) {
        let network: Network = serde_json::from_value(serde_json::json!({
            "kind":"saved","uuid":"513aef14-649f-4243-8e69-e85d0c3562cd",
            "name":"fixture","type":"wifi","bus":"test","owner":":1.7",
            "active":"/active","path":"/profile","binding":"known",
            "local":{"interface":"lan","index":9,"addresses":["192.0.2.8"],
                     "gateway":step.to_str().unwrap(), "neighbors":[]}
        }))?;
        let original = Settings::load()?;
        let key = NetworkKey::from(&network);
        if step == "192.0.2.1" {
            let mut next = original.clone();
            let id = next.put_target(None, "router", Target::new(Host::Gateway, 3128)?)?;
            next.select_network(&key, Some(&id))?;
            next.set_enabled(Scope::Steam, true)?;
            next.save_if_unchanged(&original)?;
        }
        let settings = Settings::load()?;
        let PolicyRoute::Apply(route) =
            settings.resolve_launch(Scope::Steam, &Primary::Known(network))?
        else {
            panic!("missing launch policy")
        };
        assert_eq!(route.endpoint().unwrap().host(), step.to_str().unwrap());
        return Ok(());
    }
    let root = tempfile::tempdir()?;
    for ip in ["192.0.2.1", "192.0.2.254"] {
        let output = Command::new(env::current_exe()?)
            .args([
                "--exact",
                "independent_launchers_follow_their_own_network_snapshot",
            ])
            .env("HOME", root.path())
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env_remove("XDG_RUNTIME_DIR")
            .env("WDECK_PLATFORM", "gamescope-x86_64")
            .env(CASE, ip)
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let config = fs::read_to_string(root.path().join("config/wdeck/proxy.json"))?;
    assert!(!config.contains("192.0.2."));
    assert!(config.contains("gateway"));
    Ok(())
}
