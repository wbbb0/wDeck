use super::*;
use std::{io::Write, os::unix::fs::PermissionsExt, process::Command};

#[test]
#[ignore = "uses a disposable fake Steam process in a private PID namespace"]
fn steam_list_library_cold_start_and_already_open_client() -> anyhow::Result<()> {
    anyhow::ensure!(crate::enabled("WD_ISOLATED"));
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    fs::create_dir(root.join("steamapps"))?;
    fs::copy("/bin/bash", root.join("steam"))?;
    let wrapper = root.join("fake-wrapper");
    let mut script = fs::File::create(&wrapper)?;
    script.write_all(
        br#"#!/bin/sh
case "$#" in
1) exec "$STEAM_ROOT/steam" -c 'sleep 8; :' -fixture "$@" ;;
3) [ "$1" = -nojoy ] && [ "$2" = -ifrunning ] || exit 2
   printf '%s\n' "$3" >>"$STEAM_ROOT/uris"; sleep .08 ;;
*) exit 2 ;;
esac
"#,
    )?;
    drop(script);
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700))?;
    let mut steam = Steam {
        client: Some(SteamClient::new(SteamSettings {
            steam_root: root.to_owned(),
            wrapper,
            display: ":199".into(),
        })?),
        ..Default::default()
    };
    let (tx, _rx) = crossbeam_channel::unbounded();
    let deadline = Instant::now() + Duration::from_secs(4);
    steam.open_library(deadline, &tx)?;
    assert!(steam.library.is_some());
    while !steam.ready && Instant::now() < deadline {
        steam.poll(&tx)?;
        thread::sleep(Duration::from_millis(15));
    }
    assert!(steam.ready);
    assert!(steam.library.is_none());
    steam.open_library(deadline, &tx)?;
    assert!(steam.library.is_none());
    while Instant::now() < deadline {
        let contents = fs::read_to_string(root.join("uris")).unwrap_or_default();
        if contents.lines().count() >= 2 {
            assert_eq!(
                contents.lines().collect::<Vec<_>>(),
                ["steam://open/library"; 2]
            );
            let client = steam.client.as_mut().unwrap();
            let SteamStatus::Ready { client: owner } = client.status()? else {
                anyhow::bail!("fixture was not tracked as ready");
            };
            assert!(client
                .install_in_client(
                    42,
                    root,
                    Process {
                        start_ticks: owner.start_ticks + 1,
                        ..owner
                    },
                    deadline,
                    || { panic!("invalid owner reached address dispatch") }
                )
                .is_err());
            assert!(client
                .install_in_client(42, root, owner, deadline, || {
                    Err(launch::LauncherError::SteamNotReady)
                })
                .is_err());
            client.install_in_client(42, root, owner, deadline, || Ok(()))?;
            while Instant::now() < deadline {
                let all = fs::read_to_string(root.join("uris"))?;
                if all.lines().count() >= 3 {
                    assert_eq!(
                        all.lines().collect::<Vec<_>>(),
                        [
                            "steam://open/library",
                            "steam://open/library",
                            "steam://install/42"
                        ]
                    );
                    // Owner identity was just revalidated by the fixture client.
                    let _ = Command::new("/bin/kill")
                        .args(["-TERM", &owner.pid.to_string()])
                        .status();
                    return Ok(());
                }
                thread::sleep(Duration::from_millis(15));
            }
            anyhow::bail!("missing fixed install command");
        }
        thread::sleep(Duration::from_millis(15));
    }
    anyhow::bail!("missing cold and warm library requests");
}
