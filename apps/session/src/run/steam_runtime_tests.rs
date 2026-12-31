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
[[ $1 == -nojoy && -z ${GAMESCOPE_WAYLAND_DISPLAY+x} ]] || exit 2
if [[ $# == 3 && $2 == -ifrunning ]]; then
    printf '%s\n' "$3" >>"$STEAM_ROOT/uris"
    exit 0
fi
[[ $# == 1 ]] || exit 2
if [[ ! -e "$STEAM_ROOT/launched" ]]; then
    touch "$STEAM_ROOT/launched"
    exec "$STEAM_ROOT/steam" -c 'for i in {1..250}; do [[ -e "$STEAM_ROOT/restart" ]] && exit 42; sleep .02; done' fixture "$@"
fi
exec "$STEAM_ROOT/steam" -c 'for i in {1..250}; do [[ -e "$STEAM_ROOT/finish" ]] && exit 0; sleep .02; done' fixture "$@"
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
    let (tx, rx) = crossbeam_channel::unbounded();
    let limit = Instant::now() + Duration::from_secs(3);
    let mut requests = String::new();
    for app in ["42", "43"] {
        let previous = steam.lease.clone();
        steam.start(
            Some(SteamOpen {
                task: app.into(),
                app: app.into(),
                installed: true,
                expected_root: None,
                deadline: limit,
            }),
            &tx,
        )?;
        requests.push_str(&format!("steam://rungameid/{app}\n"));
        while Instant::now() < limit
            && fs::read_to_string(root.join("uris")).ok().as_ref() != Some(&requests)
        {
            steam.poll(&tx)?;
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(fs::read_to_string(root.join("uris"))?, requests);
        assert!(rx
            .try_iter()
            .any(|update| matches!(update, Update::Dispatched(task) if task == app)));
        if previous.is_some() {
            assert_eq!(steam.lease, previous);
        }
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
    assert!(steam.client.as_ref().unwrap().require_ready(&old).is_err());
    steam.client.as_ref().unwrap().require_ready(&replacement)?;
    fs::write(root.join("finish"), b"done")?;
    // Reap or detach the fake client before the private namespace ends.
    while steam.live && Instant::now() < limit {
        steam.poll(&tx)?;
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!steam.live);
    Ok(())
}
