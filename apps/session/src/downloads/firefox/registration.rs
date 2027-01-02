use super::{native_manifest, HOST, NATIVE};
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    ffi::OsStr,
    fs::{File, Metadata, Permissions},
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::Path,
};
use uuid::Uuid;
use wdeck_storage::fs::Dir;

const OWNER: &str = "#!/usr/bin/python3 -I\n# wDeck user native helper (wdeck.downloads)\n";
const SCRIPT_PREFIX: &str = ".wdeck-downloads-";
const SCRIPT_SUFFIX: &str = ".py";
const MAX_MANIFEST: u64 = 8 * 1024;
const MAX_SCRIPT: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Registration {
    Missing,
    Ready,
    Outdated,
}

struct Entry {
    _file: File,
    metadata: Metadata,
    bytes: Vec<u8>,
}

struct Installed {
    manifest: Entry,
    name: String,
    helper: Option<Entry>,
}

fn safe_directory(dir: &Dir) -> Result<()> {
    let meta = dir.metadata()?;
    ensure!(
        meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o022 == 0,
        "Firefox native host directory has unsafe ownership or permissions"
    );
    Ok(())
}

fn host_dir(home: &Path, create: bool) -> Result<Option<Dir>> {
    let mut dir = Dir::open(home).context("cannot open Firefox user home")?;
    safe_directory(&dir)?;
    for name in [".mozilla", "native-messaging-hosts"] {
        let name = OsStr::new(name);
        dir = match dir.child(name) {
            Ok(child) => child,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if !create {
                    return Ok(None);
                }
                let child = dir.ensure_child(name, 0o700)?;
                dir.sync()?;
                child
            }
            Err(error) => return Err(error).context("cannot open Firefox native host directory"),
        };
        safe_directory(&dir)?;
    }
    Ok(Some(dir))
}

fn file(dir: &Dir, name: &str, limit: u64, mode: u32) -> Result<Option<Entry>> {
    let reader = match dir.read(OsStr::new(name)) {
        Ok(reader) => reader,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("cannot open Firefox native host file"),
    };
    let metadata = reader.metadata()?;
    ensure!(
        metadata.is_file()
            && metadata.uid() == unsafe { libc::geteuid() }
            && metadata.nlink() == 1
            && metadata.mode() & 0o7777 == mode
            && metadata.len() <= limit,
        "Firefox native host file has unexpected type, ownership or permissions"
    );
    let mut bytes = Vec::new();
    (&reader).take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= limit,
        "Firefox native host file is too large"
    );
    Ok(Some(Entry {
        _file: reader,
        metadata,
        bytes,
    }))
}

fn script_digest(name: &str) -> Option<&str> {
    let digest = name
        .strip_prefix(SCRIPT_PREFIX)?
        .strip_suffix(SCRIPT_SUFFIX)?;
    (digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then_some(digest)
}

fn script_name() -> String {
    format!(
        "{SCRIPT_PREFIX}{:x}{SCRIPT_SUFFIX}",
        Sha256::digest(HOST.as_bytes())
    )
}

fn script(dir: &Dir, name: &str) -> Result<Option<Entry>> {
    let result = file(dir, name, MAX_SCRIPT, 0o700)?;
    if let Some(entry) = &result {
        let digest = format!("{:x}", Sha256::digest(&entry.bytes));
        ensure!(
            entry.bytes.starts_with(OWNER.as_bytes())
                && script_digest(name) == Some(digest.as_str()),
            "existing Firefox helper belongs to another installation"
        );
    }
    Ok(result)
}

fn manifest(home: &Path, name: &str) -> Result<Value> {
    native_manifest(
        &home
            .join(".mozilla")
            .join("native-messaging-hosts")
            .join(name),
    )
}

fn installed(home: &Path, dir: &Dir) -> Result<Option<Installed>> {
    let Some(entry) = file(dir, NATIVE, MAX_MANIFEST, 0o600)? else {
        return Ok(None);
    };
    let value: Value = serde_json::from_slice(&entry.bytes)
        .context("existing Firefox manifest does not belong to wDeck")?;
    let name = value["path"]
        .as_str()
        .and_then(|path| Path::new(path).file_name())
        .and_then(OsStr::to_str)
        .filter(|name| script_digest(name).is_some())
        .context("existing Firefox manifest belongs to another installation")?;
    ensure!(
        entry.bytes == manifest(home, name)?.to_string().as_bytes(),
        "existing Firefox manifest belongs to another installation"
    );
    Ok(Some(Installed {
        manifest: entry,
        name: name.to_owned(),
        helper: script(dir, name)?,
    }))
}

fn lock(dir: &Dir) -> Result<super::super::FileLock> {
    let file = File::open(dir.descriptor_location())?;
    super::super::FileLock::acquire(file).context("Firefox registration is busy")
}

pub(crate) fn registration(home: &Path) -> Result<Registration> {
    let Some(dir) = host_dir(home, false)? else {
        return Ok(Registration::Missing);
    };
    let _lock = lock(&dir)?;
    Ok(match installed(home, &dir)? {
        None => Registration::Missing,
        Some(entry) if entry.helper.is_some() && entry.name == script_name() => Registration::Ready,
        Some(_) => Registration::Outdated,
    })
}

fn temporary() -> String {
    format!(".wdeck-native-{}", Uuid::new_v4())
}

fn same_file(dir: &Dir, name: &str, meta: &Metadata) -> bool {
    std::fs::symlink_metadata(dir.descriptor_location().join(name)).is_ok_and(|current| {
        current.is_file() && current.dev() == meta.dev() && current.ino() == meta.ino()
    })
}

impl Entry {
    // An editor can rewrite the same inode. Recheck the bounded contents and
    // ownership even after moving the old entry out of the public name.
    fn unchanged(&self, dir: &Dir, name: &str) -> bool {
        let mode = self.metadata.mode() & 0o7777;
        matches!(file(dir, name, self.metadata.len(), mode), Ok(Some(entry))
            if entry.metadata.dev() == self.metadata.dev()
                && entry.metadata.ino() == self.metadata.ino()
                && entry.bytes == self.bytes)
    }
}

fn delete(dir: &Dir, name: &str, previous: &Entry) -> Result<()> {
    let temp = temporary();
    ensure!(
        previous.unchanged(dir, name),
        "Firefox registration changed during removal"
    );
    dir.rename_noreplace(OsStr::new(name), dir, OsStr::new(&temp))?;
    if !previous.unchanged(dir, &temp) {
        dir.rename_noreplace(OsStr::new(&temp), dir, OsStr::new(name))?;
        anyhow::bail!("Firefox registration changed during removal");
    }
    dir.sync()?;
    dir.unlink(OsStr::new(&temp), false)?;
    dir.sync()?;
    Ok(())
}

fn atomic_file(
    dir: &Dir,
    name: &str,
    bytes: &[u8],
    mode: u32,
    previous: Option<&Entry>,
) -> Result<()> {
    let temp = temporary();
    let temp_name = OsStr::new(&temp);
    let dest = OsStr::new(name);
    let mut file = dir.create_file(temp_name, mode)?;
    let meta = file.metadata()?;
    let result = (|| -> Result<()> {
        file.set_permissions(Permissions::from_mode(mode))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        if let Some(previous) = previous {
            ensure!(
                previous.unchanged(dir, name),
                "Firefox registration changed during update"
            );
            dir.rename_exchange(temp_name, dir, dest)?;
            if !previous.unchanged(dir, &temp) {
                ensure!(
                    same_file(dir, name, &meta),
                    "Firefox registration changed during update"
                );
                dir.rename_exchange(temp_name, dir, dest)?;
                anyhow::bail!("Firefox registration changed during update");
            }
            dir.unlink(temp_name, false)?;
        } else {
            dir.rename_noreplace(temp_name, dir, dest)?;
        }
        dir.sync()?;
        Ok(())
    })();
    if result.is_err() && same_file(dir, &temp, &meta) {
        let _ = dir.unlink(temp_name, false);
    }
    result
}

pub(super) fn check_user() -> Result<()> {
    let uid = unsafe { libc::getuid() };
    ensure!(
        uid != 0 && uid == unsafe { libc::geteuid() } && !crate::enabled("WDECK_TRIAL"),
        "Firefox registration requires a normal login user"
    );
    Ok(())
}

fn register(home: &Path, first: bool) -> Result<()> {
    #[cfg(not(test))]
    check_user()?;
    let dir = host_dir(home, true)?.context("missing Firefox host directory")?;
    let _lock = lock(&dir)?;
    let previous = installed(home, &dir)?;
    // Selection alone must not replace a helper from an earlier installation.
    if first && previous.is_some() {
        return Ok(());
    }
    let name = script_name();
    if let Some(entry) = script(&dir, &name)? {
        ensure!(
            entry.bytes == HOST.as_bytes(),
            "Firefox helper does not match this version"
        );
    } else {
        atomic_file(&dir, &name, HOST.as_bytes(), 0o700, None)?;
    }
    if previous.as_ref().is_some_and(|entry| entry.name == name) {
        return Ok(());
    }
    let data = manifest(home, &name)?.to_string();
    atomic_file(
        &dir,
        NATIVE,
        data.as_bytes(),
        0o600,
        previous.as_ref().map(|entry| &entry.manifest),
    )?;
    if let Some(entry) = previous {
        if let Some(helper) = entry.helper {
            delete(&dir, &entry.name, &helper)?;
        }
    }
    Ok(())
}

pub(crate) fn install(home: &Path) -> Result<()> {
    register(home, false)
}

pub(super) fn first_install(home: &Path) -> Result<()> {
    register(home, true)
}

pub(crate) fn disable(home: &Path) -> Result<()> {
    let Some(dir) = host_dir(home, false)? else {
        return Ok(());
    };
    let _lock = lock(&dir)?;
    let Some(entry) = installed(home, &dir)? else {
        return Ok(());
    };
    delete(&dir, NATIVE, &entry.manifest)?;
    if let Some(helper) = entry.helper {
        delete(&dir, &entry.name, &helper)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn user_registration_refresh_and_disable_are_idempotent() -> Result<()> {
        let home = tempfile::tempdir()?;
        let home = home.path();
        assert_eq!(registration(home)?, Registration::Missing);
        disable(home)?;
        assert!(!home.join(".mozilla").exists());

        first_install(home)?;
        let dir = host_dir(home, false)?.unwrap();
        let name = script_name();
        let initial = installed(home, &dir)?.unwrap();
        assert_eq!(initial.name, name);
        assert_eq!(initial.helper.unwrap().bytes, HOST.as_bytes());
        assert_eq!(registration(home)?, Registration::Ready);
        install(home)?;
        first_install(home)?;
        assert!(same_file(&dir, NATIVE, &initial.manifest.metadata));

        dir.unlink(OsStr::new(&name), false)?;
        assert_eq!(registration(home)?, Registration::Outdated);
        install(home)?;
        assert_eq!(registration(home)?, Registration::Ready);
        assert!(same_file(&dir, NATIVE, &initial.manifest.metadata));

        let older = OWNER.to_owned() + "# fixture older version\n";
        let old_name = format!(
            "{SCRIPT_PREFIX}{:x}{SCRIPT_SUFFIX}",
            Sha256::digest(older.as_bytes())
        );
        atomic_file(&dir, &old_name, older.as_bytes(), 0o700, None)?;
        atomic_file(
            &dir,
            NATIVE,
            manifest(home, &old_name)?.to_string().as_bytes(),
            0o600,
            Some(&initial.manifest),
        )?;
        assert_eq!(registration(home)?, Registration::Outdated);
        first_install(home)?;
        assert_eq!(registration(home)?, Registration::Outdated);
        assert!(dir.has_name(OsStr::new(&old_name))?);
        install(home)?;
        assert_eq!(registration(home)?, Registration::Ready);
        assert!(!dir.has_name(OsStr::new(&old_name))?);

        disable(home)?;
        disable(home)?;
        assert_eq!(registration(home)?, Registration::Missing);
        assert_eq!(fs::read_dir(dir.descriptor_location())?.count(), 0);
        Ok(())
    }

    #[test]
    fn preserves_in_place_edits_between_inspection_and_publish_or_remove() -> Result<()> {
        let home = tempfile::tempdir()?;
        install(home.path())?;
        let dir = host_dir(home.path(), false)?.unwrap();
        let previous = installed(home.path(), &dir)?.unwrap().manifest;
        let path = dir.descriptor_location().join(NATIVE);
        let changed = vec![b'x'; previous.bytes.len()];
        fs::write(&path, &changed)?;
        assert!(same_file(&dir, NATIVE, &previous.metadata));
        assert!(atomic_file(&dir, NATIVE, b"{}", 0o600, Some(&previous)).is_err());
        assert!(delete(&dir, NATIVE, &previous).is_err());
        assert_eq!(fs::read(&path)?, changed);
        fs::write(&path, &previous.bytes)?;
        fs::hard_link(&path, home.path().join("keep"))?;
        assert!(disable(home.path()).is_err());
        assert_eq!(fs::read(path)?, previous.bytes);
        Ok(())
    }

    #[test]
    fn refuses_foreign_manifests_helper_links_and_writeable_dirs() -> Result<()> {
        let home = tempfile::tempdir()?;
        let foreign = tempfile::tempdir()?;
        let home = home.path();
        let dir = host_dir(home, true)?.unwrap();
        atomic_file(&dir, NATIVE, b"{}", 0o600, None)?;
        for operation in [install, first_install, disable] {
            assert!(operation(home).is_err());
            assert_eq!(
                file(&dir, NATIVE, MAX_MANIFEST, 0o600)?.unwrap().bytes,
                b"{}"
            );
        }
        dir.unlink(OsStr::new(NATIVE), false)?;
        let target = foreign.path().join("keep");
        fs::write(&target, "outside")?;
        symlink(&target, dir.descriptor_location().join(script_name()))?;
        assert!(install(home).is_err());
        assert_eq!(fs::read_to_string(target)?, "outside");
        assert!(!dir.has_name(OsStr::new(NATIVE))?);
        dir.unlink(OsStr::new(&script_name()), false)?;

        fs::set_permissions(dir.descriptor_location(), Permissions::from_mode(0o775))?;
        assert!(install(home).is_err());
        assert!(registration(home).is_err());
        Ok(())
    }
}
