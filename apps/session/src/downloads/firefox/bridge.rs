//! Firefox extension export and user-level native host registration.
use anyhow::{ensure, Context, Result};
use std::{ffi::OsStr, io::Write, path::Path};
use wdeck_storage::fs::{remove_child, Dir};

#[path = "registration.rs"]
mod registration;
pub(crate) use registration::{disable, install, registration, Registration};

const MANIFEST: &str = include_str!("extension/manifest.json");
const SCRIPTS: [(&str, &str); 6] = [
    ("background.js", include_str!("extension/background.js")),
    ("downloads.js", include_str!("extension/downloads.js")),
    ("capture.js", include_str!("extension/capture.js")),
    ("panel.html", include_str!("extension/panel.html")),
    ("panel.css", include_str!("extension/panel.css")),
    ("panel.js", include_str!("extension/panel.js")),
];
const HOST: &str = include_str!("wdeck-download-host.py");
const HELPER: &str = "wdeck-download-host.py";
const NATIVE: &str = "wdeck.downloads.json";

/// Run without opening the library or starting a session. The installer holds
/// install.lock for the first selection. Removal must also exclude a live core.
pub(crate) fn maintain(action: &OsStr) -> Result<()> {
    use std::{env, path::PathBuf};
    registration::check_user()?;
    let home = PathBuf::from(env::var_os("HOME").context("HOME required")?).canonicalize()?;
    let base = home.join(".local/share/wdeck");
    let root = Dir::open(&base)?;
    root.check_private()?;
    match action.to_str() {
        Some("install") => {
            let release = base.join("current").canonicalize()?;
            let mut releases = std::fs::read_dir(base.join("releases"))?;
            let only = releases.next().transpose()?.context("missing release")?;
            ensure!(
                release == only.path()
                    && env::current_exe()? == release.join("bin/wdeck-session")
                    && releases.next().is_none()
                    && !root.has_name(OsStr::new("update-state.json"))?
                    && !root.has_name(OsStr::new("update-trust.json"))?,
                "Firefox setup requires a first installation"
            );
            registration::first_install(&home)
        }
        Some("remove") => {
            let _install = super::FileLock::acquire(root.read(OsStr::new("install.lock"))?)?;
            let runtime =
                PathBuf::from(env::var_os("XDG_RUNTIME_DIR").context("runtime required")?);
            let dir = Dir::open(&runtime)?;
            dir.check_private()?;
            dir.ensure_child(OsStr::new("wdeck"), 0o700)?
                .check_private()?;
            let _core = crate::db::core_lock(&runtime.join("wdeck"))?;
            disable(&home)
        }
        _ => anyhow::bail!("expected install or remove"),
    }
}

fn write(dir: &Dir, name: &str, data: &str, mode: u32) -> Result<()> {
    let mut file = dir.create_file(OsStr::new(name), mode)?;
    file.write_all(data.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

fn native_manifest(helper: &Path) -> Result<serde_json::Value> {
    let manifest: serde_json::Value = serde_json::from_str(MANIFEST)?;
    let id = manifest["browser_specific_settings"]["gecko"]["id"]
        .as_str()
        .context("missing Firefox extension ID")?;
    Ok(serde_json::json!({
        "name": "wdeck.downloads",
        "description": "wDeck 下载管理",
        "path": helper.to_str().context("expected a UTF-8 Firefox helper path")?,
        "type": "stdio",
        "allowed_extensions": [id]
    }))
}

pub(crate) fn export(dest: &Path) -> Result<()> {
    let dest = std::path::absolute(dest)?;
    let (parent, leaf) = Dir::follow_parent(&dest)?;
    ensure!(
        !parent.has_name(&leaf)?,
        "export destination already exists"
    );
    let native = native_manifest(&dest.join(HELPER))?;

    let name = format!(".firefox-{}", uuid::Uuid::new_v4());
    let temp = OsStr::new(&name);
    let staging = parent.mkdir(temp, 0o700)?;
    let identity = staging.identity()?;
    let result = (|| -> Result<()> {
        staging.check_private()?;
        let extension = staging.mkdir(OsStr::new("extension"), 0o700)?;
        write(&extension, "manifest.json", MANIFEST, 0o600)?;
        for (name, script) in SCRIPTS {
            write(&extension, name, script, 0o600)?;
        }
        extension.sync()?;
        write(&staging, HELPER, HOST, 0o700)?;
        write(&staging, NATIVE, &native.to_string(), 0o600)?;
        staging.sync()?;
        ensure!(parent.child(temp)?.identity()? == identity, "export moved");
        parent.rename_noreplace(temp, &parent, &leaf)?;
        Ok(())
    })();
    if let Err(error) = result {
        if parent.child(temp).and_then(|d| d.identity()).ok() == Some(identity) {
            let _ = remove_child(&parent, temp, 2);
        }
        return Err(error);
    }
    parent.sync()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn only_exports_to_a_new_directory_without_following_links() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dest = root.path().join("downloads \"tool\"");
        export(&dest)?;
        let host: serde_json::Value = serde_json::from_slice(&fs::read(dest.join(NATIVE))?)?;
        let helper = dest.join(HELPER);
        assert_eq!(host["path"], helper.to_str().unwrap());
        assert_eq!(
            host["allowed_extensions"],
            serde_json::json!(["downloads@wdeck.local"])
        );
        assert_eq!(host["type"], "stdio");
        assert_eq!(host["name"], "wdeck.downloads");
        assert_eq!(fs::metadata(&helper)?.permissions().mode() & 0o777, 0o700);
        assert_eq!(fs::read_to_string(&helper)?, HOST);
        assert_eq!(
            fs::read_to_string(dest.join("extension/manifest.json"))?,
            MANIFEST
        );
        for (name, script) in SCRIPTS {
            assert_eq!(
                fs::read_to_string(dest.join("extension").join(name))?,
                script
            );
        }

        fs::write(&helper, b"existing")?;
        assert!(export(&dest).is_err());
        assert_eq!(fs::read(&helper)?, b"existing");
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&dest, &link)?;
        assert!(export(&link).is_err());
        assert!(export(&link.join("new")).is_err());
        assert!(!dest.join("new").exists());
        assert_eq!(fs::read_dir(root.path())?.count(), 2);
        Ok(())
    }
}
