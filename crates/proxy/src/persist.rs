use super::{
    integration, invalid,
    policy::{migration_required, Temporary},
    runtime::Runtime,
    Scope, Settings,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};
use uuid::Uuid;

const LIMIT: u64 = 64 * 1024;

pub(crate) fn settings_path() -> io::Result<PathBuf> {
    config_path(
        env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
        env::home_dir(),
    )
}

fn config_path(xdg: Option<PathBuf>, home: Option<PathBuf>) -> io::Result<PathBuf> {
    xdg.filter(|path| path.is_absolute())
        .or_else(|| {
            home.filter(|path| path.is_absolute())
                .map(|path| path.join(".config"))
        })
        .map(|path| path.join("wdeck/proxy.json"))
        .ok_or_else(|| invalid("找不到用户配置目录"))
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum OldWdeck {
    #[default]
    Direct,
    System,
    Custom,
}
#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum OldSteam {
    #[default]
    Inherit,
    Direct,
    Wdeck,
    Custom,
}

#[derive(Deserialize)]
struct Legacy {
    #[serde(default)]
    wdeck_mode: OldWdeck,
    wdeck_endpoint: Option<super::Endpoint>,
    #[serde(default)]
    steam_mode: OldSteam,
    steam_endpoint: Option<super::Endpoint>,
    #[serde(flatten)]
    extra: serde_json::Map<String, serde_json::Value>,
}

fn migrate(old: Legacy) -> io::Result<Settings> {
    if ["profiles", "bypass", "assignments", "managed", "policy"]
        .iter()
        .any(|key| old.extra.contains_key(*key))
    {
        return Err(invalid("代理配置缺少版本标识"));
    }
    let mut new = Settings {
        extra: old.extra,
        ..Settings::legacy()
    };
    // Only migrate explicitly stored addresses, including dormant ones.
    // A process environment is not a durable source of user-defined profiles.
    let mut add = |name: &str, endpoint: Option<super::Endpoint>| {
        endpoint.map(|endpoint| {
            if let Some(old) = new
                .profiles
                .iter()
                .find(|p| p.endpoint.fixed() == Some(&endpoint))
            {
                return old.id.clone();
            }
            // Stable across reads before the user first saves the conversion.
            let hash = Sha256::digest(endpoint.url().as_bytes());
            let id = Uuid::from_bytes(hash[..16].try_into().expect("sha256 prefix")).to_string();
            new.profiles.push(super::Profile {
                id: id.clone(),
                name: name.into(),
                endpoint: endpoint.into(),
            });
            id
        })
    };
    let wdeck = add("wDeck", old.wdeck_endpoint);
    let steam = add("Steam", old.steam_endpoint);
    let missing = || invalid("旧版代理缺少自定义地址");
    let wdeck = match old.wdeck_mode {
        OldWdeck::Direct | OldWdeck::System => None,
        OldWdeck::Custom => Some(wdeck.ok_or_else(missing)?),
    };
    let steam = match old.steam_mode {
        OldSteam::Inherit | OldSteam::Direct => None,
        OldSteam::Wdeck => wdeck.clone(),
        OldSteam::Custom => Some(steam.ok_or_else(missing)?),
    };
    new.assignments.insert(Scope::Wdeck, wdeck);
    new.assignments.insert(Scope::Steam, steam);
    Ok(new)
}

pub(crate) fn decode(bytes: &[u8]) -> io::Result<Settings> {
    let malformed = || invalid("无法读取代理配置，请检查文件内容");
    let value: serde_json::Value = serde_json::from_slice(bytes).map_err(|_| malformed())?;
    let mut settings = if value.get("proxy_schema").is_some() {
        serde_json::from_value(value).map_err(|_| malformed())?
    } else {
        migrate(serde_json::from_value(value).map_err(|_| malformed())?)?
    };
    settings.sort_profiles();
    settings.validate()?;
    Ok(settings)
}

fn open(path: &Path, lock: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(lock).create(lock);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let stat = file.metadata()?;
    if !stat.is_file() {
        return Err(invalid("代理配置必须是普通文件"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if stat.uid() != unsafe { libc::geteuid() } || stat.nlink() != 1 {
            return Err(invalid("代理配置文件归属异常"));
        }
    }
    Ok(file)
}

pub(crate) fn read(path: &Path) -> io::Result<Option<Vec<u8>>> {
    read_bounded(path, LIMIT, false)
}

pub(crate) fn read_private(path: &Path, limit: u64) -> io::Result<Option<Vec<u8>>> {
    read_bounded(path, limit, true)
}

fn read_bounded(path: &Path, limit: u64, private: bool) -> io::Result<Option<Vec<u8>>> {
    let file = match open(path, false) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(invalid("无法打开代理配置文件")),
    };
    if private {
        use std::os::unix::fs::MetadataExt;
        if file.metadata()?.mode() & 0o7777 != 0o600 {
            return Err(invalid("代理记录权限不安全"));
        }
    }
    let mut data = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut data)
        .map_err(|_| invalid("无法读取代理配置文件"))?;
    if data.len() as u64 > limit {
        return Err(invalid("代理配置文件过大"));
    }
    Ok(Some(data))
}

fn changed() -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        "代理设置已在其他位置修改，请重新打开后再保存",
    )
}

fn decoded(before: Option<&[u8]>) -> io::Result<Settings> {
    Ok(before.map(decode).transpose()?.unwrap_or_default())
}

fn encode(settings: &Settings) -> io::Result<Vec<u8>> {
    let invalid_json = |_| invalid("无法生成代理配置");
    let mut bytes = serde_json::to_vec_pretty(settings).map_err(invalid_json)?;
    bytes.push(b'\n');
    if bytes.len() as u64 > LIMIT {
        bytes = serde_json::to_vec(settings).map_err(invalid_json)?;
        if bytes.len() as u64 > LIMIT {
            return Err(invalid("代理配置过大"));
        }
    }
    Ok(bytes)
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8], replace: bool) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| invalid("找不到代理配置目录"))?;
    let mut temp =
        tempfile::NamedTempFile::new_in(parent).map_err(|_| invalid("无法创建代理临时文件"))?;
    temp.write_all(bytes)
        .and_then(|_| {
            temp.as_file()
                .set_permissions(fs::Permissions::from_mode(0o600))
        })
        .and_then(|_| temp.as_file().sync_all())
        .map_err(|_| invalid("无法写入代理配置"))?;
    if replace {
        temp.persist(path)
            .map_err(|_| invalid("无法替换代理配置文件"))?;
    } else {
        temp.persist_noclobber(path).map_err(|_| changed())?;
    }
    // Do not report an uncommitted transaction after the atomic rename.
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

pub(crate) struct ConfigLock(File);

impl Drop for ConfigLock {
    fn drop(&mut self) {
        // A concurrently forked worker can hold the description until exec.
        let _ = self.0.unlock();
    }
}

pub(crate) fn lock_settings(path: &Path) -> io::Result<ConfigLock> {
    let parent = path.parent().ok_or_else(|| invalid("找不到代理配置目录"))?;
    fs::create_dir_all(parent).map_err(|_| invalid("无法创建代理配置目录"))?;
    if !parent.symlink_metadata()?.is_dir() {
        return Err(invalid("代理目录不能是链接"));
    }
    let lock =
        open(&parent.join("proxy.json.lock"), true).map_err(|_| invalid("无法锁定代理配置"))?;
    lock.try_lock()
        .map_err(|_| invalid("代理配置正在保存，请稍后重试"))?;
    Ok(ConfigLock(lock))
}

fn temporary(runtime: Option<&Runtime>, bytes: Option<&[u8]>) -> (Temporary, bool) {
    let Some(runtime) = runtime else {
        return (Temporary::Disabled, false);
    };
    runtime.load(bytes).unwrap_or((Temporary::Error, false))
}

impl Settings {
    pub fn load() -> io::Result<Self> {
        let path = settings_path()?;
        let runtime = Runtime::current(&path).ok();
        for _ in 0..3 {
            let bytes = read(&path)?;
            let mut settings = decoded(bytes.as_deref())?;
            settings.temporary = temporary(runtime.as_ref(), bytes.as_deref()).0;
            if runtime.is_none() || read(&path)? == bytes {
                return Ok(settings);
            }
        }
        Err(changed())
    }

    pub fn save(&self) -> io::Result<()> {
        self.save_with_approval(None)
    }

    pub fn save_if_unchanged(&self, expected: &Self) -> io::Result<()> {
        self.save_checked(expected, None)
    }

    pub fn save_with_approval(&self, approval: Option<&integration::Plan>) -> io::Result<()> {
        let path = settings_path()?;
        self.store(&path, None, approval, || Ok(()))
    }

    pub fn save_checked(
        &self,
        expected: &Self,
        approval: Option<&integration::Plan>,
    ) -> io::Result<()> {
        self.save_checked_when(expected, approval, || Ok(()))
    }

    pub fn save_checked_when(
        &self,
        expected: &Self,
        approval: Option<&integration::Plan>,
        check: impl Fn() -> io::Result<()>,
    ) -> io::Result<()> {
        self.store(&settings_path()?, Some(expected), approval, check)
    }

    fn store(
        &self,
        path: &Path,
        expected: Option<&Self>,
        approval: Option<&integration::Plan>,
        check: impl Fn() -> io::Result<()>,
    ) -> io::Result<()> {
        let _lock = lock_settings(path)?;
        let runtime = Runtime::current(path).ok();
        self.store_locked(path, runtime.as_ref(), expected, approval, check)
    }

    fn store_locked(
        &self,
        path: &Path,
        runtime: Option<&Runtime>,
        expected: Option<&Self>,
        approval: Option<&integration::Plan>,
        check: impl Fn() -> io::Result<()>,
    ) -> io::Result<()> {
        let before = read(path)?;
        let mut old = decoded(before.as_deref())?;
        let (bindings, pending) = temporary(runtime, before.as_deref());
        old.temporary = bindings;
        if expected.is_some_and(|v| v != &old) {
            return Err(changed());
        }
        let mut next = self.clone();
        if !next.is_per_network() && !next.migration_pending() && !old.migration_pending() {
            next.migrate_to_network(None)?;
        }
        if old.managed(Scope::System) && !next.managed(Scope::System) {
            return Err(invalid("请在代理设置中解除分配后保存"));
        }
        if before.is_some() && old.is_per_network() && !next.is_per_network() {
            return Err(migration_required());
        }
        if expected.is_none() && matches!(next.temporary, Temporary::Disabled) {
            next.temporary = old.temporary.clone();
        }

        next.validate()?;
        let temp_changed = next.temporary != old.temporary;
        let persistent_changed = before.is_none()
            || next.proxy_schema != old.proxy_schema
            || encode(&next)? != encode(&old)?;
        if persistent_changed {
            if let Some(policy) = next.policy.as_mut() {
                policy.revision = Some(Uuid::new_v4());
            }
        }
        if temp_changed {
            let Temporary::Ready { revision, .. } = &mut next.temporary else {
                return Err(invalid("无法安全保存临时网络代理"));
            };
            *revision = Some(Uuid::new_v4());
        }
        let after = if persistent_changed {
            Some(encode(&next)?)
        } else {
            before.clone()
        };
        let published = after.as_deref().filter(|_| persistent_changed);
        let migration = !old.is_per_network() && next.is_per_network();
        check()?;

        integration::apply(
            path,
            before.as_deref().map(|_| &old),
            &next,
            approval,
            if migration { before.as_deref() } else { None },
            || {
                if read(path)? != before || temporary(runtime, before.as_deref()).0 != old.temporary
                {
                    return Err(changed());
                }
                check()?;
                let update_runtime = temp_changed || (persistent_changed && pending);
                if update_runtime {
                    let runtime = runtime.ok_or_else(|| invalid("无法安全保存临时网络代理"))?;
                    runtime.stage(
                        before.as_deref(),
                        after.as_deref(),
                        &old.temporary,
                        &next.temporary,
                    )?;
                }
                if let Some(bytes) = published {
                    write_atomic(path, bytes, before.is_some())?;
                    if update_runtime {
                        // A failed compaction is recoverable from the published config.
                        let _ = runtime.unwrap().settle(&next.temporary);
                    }
                }
                Ok(())
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn old_modes_and_dormant_urls_convert_once_and_never_follow_environment() -> io::Result<()> {
        let raw = br#"{
            "wdeck_mode":"custom", "wdeck_endpoint":"http://work.test:80",
            "steam_mode":"wdeck", "steam_endpoint":"http://offline.test:9090",
            "future":{"keep":true}
        }"#;
        let mut s = decode(raw)?;
        assert_eq!(s.profiles().len(), 2);
        assert_eq!(s, decode(raw)?);
        assert!(!s.managed(Scope::System));
        assert_eq!(s.selected(Scope::Steam), s.selected(Scope::Wdeck));
        s.assign(Scope::Wdeck, None)?;
        assert_eq!(
            s.route(Scope::Steam)?.endpoint().unwrap().host(),
            "work.test"
        );
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("proxy.json");
        fs::write(&path, raw)?;
        s.store_locked(&path, None, Some(&decode(raw)?), None, || Ok(()))?;
        let reread = read(&path)?.unwrap();
        assert_eq!(s, decode(&reread)?);
        let saved: serde_json::Value = serde_json::from_slice(&reread)?;
        assert_eq!(saved["future"], json!({"keep":true}));
        assert!(saved.get("wdeck_endpoint").is_none());
        let inherited=decode(br#"{"wdeck_mode":"system","wdeck_endpoint":"http://EXAMPLE.com:80","steam_mode":"inherit","steam_endpoint":"http://example.com:80"}"#)?;
        assert_eq!(inherited.profiles().len(), 1);
        for scope in super::super::SCOPES {
            assert_eq!(inherited.selected(scope), None);
        }
        let no_url=decode(br#"{"wdeck_mode":"direct","wdeck_endpoint":null,"steam_mode":"custom","steam_endpoint":"http://server.test:3141"}"#)?;
        assert_eq!(no_url.selected(Scope::Wdeck), None);
        assert_eq!(
            no_url.selected(Scope::Steam),
            Some(no_url.profiles()[0].id.as_str())
        );
        Ok(())
    }

    #[test]
    fn config_in_wrong_format_or_with_dangling_ids_blocks_publication() -> io::Result<()> {
        for raw in [
            r#"{"wdeck_mode":"custom"}"#,
            r#"{"steam_mode":"custom","steam_endpoint":null}"#,
            r#"{"wdeck_endpoint":"http://user:password@proxy:80"}"#,
            r#"{"steam_mode":14}"#,
            r#"{"profiles":[]}"#,
            r#"{"proxy_schema":5}"#,
        ] {
            assert!(decode(raw.as_bytes()).is_err());
        }
        let mut good = Settings::legacy();
        good.put_profile(None, "one", "http://proxy:8080")?;
        let original = serde_json::to_value(&good)?;
        let mut broken = original.clone();
        broken["assignments"]["wdeck"] = json!("unknown");
        assert!(decode(&serde_json::to_vec(&broken)?).is_err());
        broken = original.clone();
        broken["profiles"]
            .as_array_mut()
            .unwrap()
            .push(original["profiles"][0].clone());
        assert!(decode(&serde_json::to_vec(&broken)?).is_err());
        broken = original;
        broken["bypass"] = json!(["ok", "bad\nhost"]);
        assert!(decode(&serde_json::to_vec(&broken)?).is_err());
        Ok(())
    }

    #[test]
    fn stale_writes_and_invalid_external_files_stay_untouched() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = config_path(Some(dir.path().join("xdg")), Some(dir.path().into()))?;
        assert_eq!(path, dir.path().join("xdg/wdeck/proxy.json"));
        assert_eq!(
            config_path(Some("relative".into()), Some(dir.path().into()))?,
            dir.path().join(".config/wdeck/proxy.json")
        );
        let empty = Settings::default();
        let mut current = Settings::legacy();
        let id = current.put_profile(None, "A", "http://proxy:80")?;
        current.assign(Scope::Wdeck, Some(&id))?;
        drop(lock_settings(&path)?);
        current.store_locked(&path, None, Some(&empty), None, || Ok(()))?;
        assert_eq!(
            empty
                .store_locked(&path, None, Some(&empty), None, || Ok(()))
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        let saved = fs::read(&path)?;
        assert_eq!(decode(&saved)?, current);
        let lock = open(&path.with_file_name("proxy.json.lock"), true)?;
        lock.try_lock().unwrap();
        assert!(empty.store(&path, Some(&current), None, || Ok(())).is_err());
        drop(lock);
        assert_eq!(fs::read(&path)?, saved);
        fs::write(&path, b"{bad")?;
        assert!(empty
            .store_locked(&path, None, None, None, || Ok(()))
            .is_err());
        assert_eq!(fs::read(&path)?, b"{bad");
        #[cfg(unix)]
        {
            let symlink = path.with_file_name("symlink.json");
            std::os::unix::fs::symlink(&path, &symlink)?;
            assert!(read(&symlink).is_err());
        }
        Ok(())
    }
    #[test]
    fn releasing_the_config_guard_unlocks_an_inherited_file_description() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("proxy.json");
        let lock = lock_settings(&path)?;
        let inherited_fd = lock.0.try_clone()?;
        assert!(lock_settings(&path).is_err());
        drop(lock);
        let next = lock_settings(&path)?;
        drop(inherited_fd);
        drop(next);
        Ok(())
    }

    fn temporary_connection() -> crate::ActiveIdentity {
        crate::ActiveIdentity {
            bus_id: "0123456789abcdef0123456789abcdef".into(),
            owner: ":1.10".into(),
            active_path: "/org/freedesktop/NetworkManager/ActiveConnection/1".into(),
            uuid: Uuid::from_u128(22).to_string(),
        }
    }

    #[test]
    fn cross_file_publication_uses_only_the_committed_config_version() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
        let path = dir.path().join("proxy.json");
        let _lock = lock_settings(&path)?;
        let runtime = Runtime::at(dir.path(), &path)?;
        let temp_key = crate::NetworkKey::Temporary(temporary_connection());
        let offline_key = crate::NetworkKey::Saved(Uuid::from_u128(7).to_string());
        let mut both = Settings {
            temporary: Temporary::empty(),
            ..Settings::default()
        };
        let original = both.put_profile(None, "A", "http://first.test:8080")?;
        let replacement = both.put_profile(None, "B", "http://second.test:8080")?;
        both.select_network(&temp_key, Some(&original))?;
        both.select_network(&offline_key, Some(&original))?;
        both.store_locked(&path, Some(&runtime), None, None, || Ok(()))?;
        let before = read(&path)?.unwrap();
        let mut stored = decode(&before)?;
        stored.temporary = runtime.load(Some(&before))?.0;
        assert!(!String::from_utf8_lossy(&before).contains("ActiveConnection"));
        assert_eq!(stored.selected_network(&temp_key), Some(original.as_str()));

        let mut next = stored.clone();
        next.replace_profile(&original, Some(&replacement))?;
        assert_eq!(next.selected_network(&temp_key), Some(replacement.as_str()));
        assert_eq!(
            next.selected_network(&offline_key),
            Some(replacement.as_str())
        );

        let attempts = std::cell::Cell::new(0);
        assert!(next
            .store_locked(&path, Some(&runtime), Some(&stored), None, || {
                attempts.set(attempts.get() + 1);
                if attempts.get() == 2 {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                Ok(())
            })
            .is_err());
        assert_eq!(attempts.get(), 2);
        assert_eq!(read(&path)?.unwrap(), before);
        assert_eq!(runtime.load(Some(&before))?.0, stored.temporary);

        // Simulate exit on each side of the atomic proxy.json publication.
        let after = encode(&next)?;
        runtime.stage(
            Some(&before),
            Some(&after),
            &stored.temporary,
            &next.temporary,
        )?;
        assert_eq!(
            runtime.load(Some(&before))?,
            (stored.temporary.clone(), true)
        );
        assert_eq!(runtime.load(Some(&after))?, (next.temporary.clone(), true));
        assert!(runtime.load(Some(b"an unrelated edit")).is_err());

        // A retry using the old authoritative snapshot can replace the interrupted write.
        next.store_locked(&path, Some(&runtime), Some(&stored), None, || Ok(()))?;
        let latest = read(&path)?.unwrap();
        let mut saved = decode(&latest)?;
        saved.temporary = runtime.load(Some(&latest))?.0;
        assert_eq!(
            saved.selected_network(&temp_key),
            Some(replacement.as_str())
        );
        assert_eq!(
            saved.selected_network(&offline_key),
            Some(replacement.as_str())
        );
        assert!(saved.find(&original).is_err());
        assert_eq!(
            next.store_locked(&path, Some(&runtime), Some(&stored), None, || Ok(()))
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        Ok(())
    }

    #[test]
    fn legacy_migration_writes_a_private_verified_copy_and_retains_v3_on_recovery() -> io::Result<()>
    {
        use std::os::unix::fs::MetadataExt;

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("proxy.json");
        let old = br#"{"wdeck_mode":"custom","wdeck_endpoint":"http://old.test:80","custom":{"extra":true}}"#;
        fs::write(&path, old)?;
        let baseline = decode(old)?;
        let key = crate::NetworkKey::Saved(Uuid::from_u128(1).to_string());
        let id = baseline.selected(Scope::Wdeck).unwrap();
        let mut next = baseline.clone();
        next.migrate_to_network(Some((&key, id)))?;
        {
            let _lock = lock_settings(&path)?;
            next.store_locked(&path, None, Some(&baseline), None, || Ok(()))?;
        }
        let v3 = read(&path)?.unwrap();
        assert!(decode(&v3)?.is_per_network());
        let backup = path.with_file_name("proxy-v2-recovery.json");
        assert_eq!(fs::metadata(&backup)?.mode() & 0o777, 0o600);
        super::super::integration::recovery::verify(&path)?;
        super::super::integration::recovery::restore(&path)?;
        assert_eq!(read(&path)?.unwrap(), old);
        let copy = path.with_file_name("proxy-v3-before-restore.json");
        assert_eq!(fs::metadata(&copy)?.mode() & 0o777, 0o600);
        assert!(String::from_utf8_lossy(&fs::read(copy)?).contains("proxy_schema"));
        super::super::integration::recovery::restore(&path)?;
        Ok(())
    }
}
