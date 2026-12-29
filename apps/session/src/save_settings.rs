//! Persist only the identity and connection-relative destination. Credentials
//! and endpoint configuration remain owned by the network catalog.
use crate::{db, Core};
use anyhow::Result;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use wdeck_protocol::{ConnectionInfo, NetworkProtocol, RemotePath};

const KEY: &str = "save_sync";
pub(crate) const NAME_LIMIT: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Config {
    pub enabled: bool,
    pub device: Uuid,
    pub name: String,
    pub target: Option<RemotePath>,
}

pub(crate) fn supported(info: &ConnectionInfo) -> bool {
    matches!(
        info.endpoint.protocol,
        NetworkProtocol::Smb { .. } | NetworkProtocol::WebDav
    )
}

pub(crate) fn destination(info: &ConnectionInfo, path: &RemotePath) -> bool {
    supported(info)
        && !path.key.is_empty()
        && info.key == path.key
        && info.revision == path.revision
        && (!info.endpoint.server_root() || !path.parts.is_empty())
        && wdeck_remote::check_parts(&path.parts).is_ok()
}

fn default_name(device: Uuid) -> String {
    format!("wDeck-{}", &device.simple().to_string()[..6])
}

pub(crate) fn valid_name(name: &str) -> bool {
    !name.trim().is_empty()
        && name.chars().count() <= NAME_LIMIT
        && !name.chars().any(char::is_control)
}

pub(crate) fn load(db: &Connection) -> Result<Config> {
    if let Some(config) = db::preference::<Config>(db, KEY)? {
        return Ok(config);
    }
    let device = Uuid::new_v4();
    let config = Config {
        enabled: false,
        device,
        name: default_name(device),
        target: None,
    };
    config.store(db)?;
    Ok(config)
}

impl Config {
    pub(crate) fn store(&self, db: &Connection) -> Result<()> {
        db::set(db, KEY, self)
    }
}

// Replaced by the synchronization runtime when integrating the settings page.
impl Core {
    pub(crate) fn sync_config_changed(&mut self) -> Result<()> {
        Ok(())
    }

    pub(crate) fn sync_all(&mut self, _test: bool) -> Result<()> {
        self.refresh_save_settings()
    }

    pub(crate) fn sync_summary(&self) -> String {
        String::new()
    }

    pub(crate) fn sync_devices(&self) -> Vec<(Uuid, String)> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_is_created_once_and_disabling_keeps_the_binding() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db::configure(&db)?;
        let mut config = load(&db)?;
        let device = config.device;
        assert!(!device.is_nil() && valid_name(&config.name));
        assert!(!config.enabled && config.target.is_none());
        assert_eq!(load(&db)?, config);
        config.name = "客厅掌机".into();
        config.target = Some(RemotePath {
            key: "saved".into(),
            revision: 7,
            parts: vec!["游戏".into(), "存档".into()],
        });
        for enabled in [true, false] {
            config.enabled = enabled;
            config.store(&db)?;
            let saved = load(&db)?;
            assert_eq!(saved, config);
            assert_eq!(saved.device, device);
        }
        assert!(!valid_name("   "));
        assert!(!valid_name("name\nother"));
        assert!(!valid_name(&"a".repeat(NAME_LIMIT + 1)));
        Ok(())
    }
}
