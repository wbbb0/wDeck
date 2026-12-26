use super::{integration, invalid, Scope, Settings};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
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
    if ["profiles", "bypass", "assignments", "managed"]
        .iter()
        .any(|key| old.extra.contains_key(*key))
    {
        return Err(invalid("代理配置缺少版本标识"));
    }
    let mut new = Settings {
        extra: old.extra,
        ..Default::default()
    };
    // Only migrate explicitly stored addresses, including dormant ones.
    // A process environment is not a durable source of user-defined profiles.
    let mut add = |name: &str, endpoint: Option<super::Endpoint>| {
        endpoint.map(|endpoint| {
            if let Some(old) = new.profiles.iter().find(|p| p.endpoint == endpoint) {
                return old.id.clone();
            }
            // Stable across reads before the user first saves the conversion.
            let hash = Sha256::digest(endpoint.url().as_bytes());
            let id = Uuid::from_bytes(hash[..16].try_into().expect("sha256 prefix")).to_string();
            new.profiles.push(super::Profile {
                id: id.clone(),
                name: name.into(),
                endpoint,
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

fn decode(bytes: &[u8]) -> io::Result<Settings> {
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

fn read(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let file = match open(path, false) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(invalid("无法打开代理配置文件")),
    };
    let mut data = Vec::new();
    file.take(LIMIT + 1)
        .read_to_end(&mut data)
        .map_err(|_| invalid("无法读取代理配置文件"))?;
    if data.len() as u64 > LIMIT {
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

impl Settings {
    pub fn load() -> io::Result<Self> {
        Ok(read(&settings_path()?)?
            .as_deref()
            .map(decode)
            .transpose()?
            .unwrap_or_default())
    }
    pub fn save(&self) -> io::Result<()> {
        self.save_with_approval(None)
    }
    pub fn save_if_unchanged(&self, expected: &Self) -> io::Result<()> {
        self.save_checked(expected, None)
    }
    pub fn save_with_approval(&self, approval: Option<&integration::Plan>) -> io::Result<()> {
        self.store(&settings_path()?, None, approval)
    }
    pub fn save_checked(
        &self,
        expected: &Self,
        approval: Option<&integration::Plan>,
    ) -> io::Result<()> {
        self.store(&settings_path()?, Some(expected), approval)
    }
    fn store(
        &self,
        path: &Path,
        expected: Option<&Self>,
        approval: Option<&integration::Plan>,
    ) -> io::Result<()> {
        self.validate()?;
        let mut bytes = serde_json::to_vec_pretty(self).map_err(|_| invalid("无法生成代理配置"))?;
        bytes.push(b'\n');
        if bytes.len() as u64 > LIMIT {
            bytes = serde_json::to_vec(self).map_err(|_| invalid("无法生成代理配置"))?;
            if bytes.len() as u64 > LIMIT {
                return Err(invalid("代理配置过大"));
            }
        }
        let parent = path.parent().ok_or_else(|| invalid("找不到代理配置目录"))?;
        fs::create_dir_all(parent).map_err(|_| invalid("无法创建代理配置目录"))?;
        if !parent.symlink_metadata()?.is_dir() {
            return Err(invalid("代理目录不能是链接"));
        }
        let lock =
            open(&parent.join("proxy.json.lock"), true).map_err(|_| invalid("无法锁定代理配置"))?;
        lock.try_lock()
            .map_err(|_| invalid("代理配置正在保存，请稍后重试"))?;
        let before = read(path)?;
        let old = before.as_deref().map(decode).transpose()?;
        if old.as_ref().is_some_and(|s| s.managed) && !self.managed {
            return Err(invalid("请在代理设置中解除分配后保存"));
        }
        if expected.is_some_and(|v| v != old.as_ref().unwrap_or(&Self::default())) {
            return Err(changed());
        }
        let mut temp =
            tempfile::NamedTempFile::new_in(parent).map_err(|_| invalid("无法创建代理临时文件"))?;
        temp.write_all(&bytes)
            .and_then(|_| temp.as_file().sync_all())
            .map_err(|_| invalid("无法写入代理配置"))?;
        integration::apply(path, old.as_ref(), self, approval, || {
            if read(path)? != before {
                return Err(changed());
            }
            if before.is_some() {
                temp.persist(path)
                    .map_err(|_| invalid("无法替换代理配置文件"))?;
            } else {
                temp.persist_noclobber(path).map_err(|_| changed())?;
            }
            // Do not report an uncommitted transaction after the atomic rename.
            #[cfg(unix)]
            if let Ok(dir) = File::open(parent) {
                let _ = dir.sync_all();
            }
            Ok(())
        })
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
        s.store(&path, Some(&decode(raw)?), None)?;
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
        let mut good = Settings::default();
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
        let mut current = empty.clone();
        let id = current.put_profile(None, "A", "http://proxy:80")?;
        current.assign(Scope::Wdeck, Some(&id))?;
        current.store(&path, Some(&empty), None)?;
        assert_eq!(
            empty.store(&path, Some(&empty), None).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        let saved = fs::read(&path)?;
        assert_eq!(decode(&saved)?, current);
        let lock = open(&path.with_file_name("proxy.json.lock"), true)?;
        lock.try_lock().unwrap();
        assert!(empty.store(&path, Some(&current), None).is_err());
        drop(lock);
        assert_eq!(fs::read(&path)?, saved);
        fs::write(&path, b"{bad")?;
        assert!(empty.store(&path, None, None).is_err());
        assert_eq!(fs::read(&path)?, b"{bad");
        #[cfg(unix)]
        {
            let symlink = path.with_file_name("symlink.json");
            std::os::unix::fs::symlink(&path, &symlink)?;
            assert!(read(&symlink).is_err());
        }
        Ok(())
    }
}
