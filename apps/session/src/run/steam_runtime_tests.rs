use super::*;
use std::os::unix::fs::PermissionsExt;

#[test]
#[ignore = "uses fake Steam binaries in a private PID namespace"]
fn armada_ready_client_relaunches_without_dropping_the_new_bootstrap() -> anyhow::Result<()> {
    anyhow::ensure!(crate::enabled("WD_ISOLATED"));
    let fixture = tempfile::tempdir()?;
    let root = fixture.path();
    fs::create_dir(root.join("steamapps"))?;
    fs::copy("/bin/bash", root.join("steam"))?;
    let wrapper = root.join("wrapper");
    fs::write(&wrapper, br#"#!/bin/bash
if [[ $# != 2 ]]; then exit 0; fi
if [[ ! -e "$STEAM_ROOT/launched" ]]; then
    touch "$STEAM_ROOT/launched"
    exec "$STEAM_ROOT/steam" -c 'for i in {1..250}; do [[ -e "$STEAM_ROOT/restart" ]] && exit 42; sleep .02; done' fixture -steamdeck -nojoy
fi
exec "$STEAM_ROOT/steam" -c 'for i in {1..250}; do [[ -e "$STEAM_ROOT/finish" ]] && exit 0; sleep .02; done' fixture -steamdeck -nojoy
"#)?;
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700))?;
    let mut steam = Steam {
        client: Some(SteamClient::new(SteamSettings {
            steam_root: root.to_owned(),
            wrapper,
            display: ":199".into(),
        })?),
        ..Steam::default()
    };
    let (tx, _rx) = crossbeam_channel::unbounded();
    steam.start(None, &tx)?;
    let limit = Instant::now() + Duration::from_secs(3);
    while steam.lease.is_none() && Instant::now() < limit {
        steam.poll(&tx)?;
        thread::sleep(Duration::from_millis(10));
    }
    let old = steam.lease.clone().expect("first client became ready");
    fs::write(root.join("restart"), b"update completed")?;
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
    fs::write(root.join("finish"), b"done")?;
    // Reap or detach the fake client before the private namespace ends.
    while steam.live && Instant::now() < limit {
        steam.poll(&tx)?;
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!steam.live);
    Ok(())
}
