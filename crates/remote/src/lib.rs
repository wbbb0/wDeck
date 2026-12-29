//! A credential and its connection are scoped to one immutable endpoint.
//! Neither browsing nor a worker receives a mount point or a library path.
mod attributes;
mod listing;
mod pipe;
mod pool;
mod private_io;
mod read_failure;
mod reader;
mod save;
mod smb;
mod vault;

pub use attributes::{strong_etag, FileDetails, FileVersion, ModificationTime};
pub use listing::{DirectoryListing, ListedVersion, Omission, OmittedEntry};
pub use pool::{
    ClearConnection, Client, DiscoveryReader, LoginRevision, NewConnection, Pool, PreviewError,
    Reader, SaveRemote, EXE_PREVIEW_LIMIT,
};
pub use read_failure::{FileStamp, ReadFailure, ReadPhase};
pub use reader::{reader_main, reader_main_with, Provider, ReadEvent, ReadSpec};
pub use save::{valid_save_root, SaveDirectory, SaveTarget};
use wdeck_protocol::{
    checked_network_name, ConnectionInfo, Endpoint, NetworkError, NetworkProtocol, NetworkSummary,
    RemotePath,
};
pub type Result<T> = std::result::Result<T, NetworkError>;
/// Cached readers and selection proofs have the same maximum idle window.
pub const BROWSE_IDLE: std::time::Duration = std::time::Duration::from_secs(60);
const MAX_PATH_PARTS: usize = 96;
const MAX_PATH_BYTES: usize = 4096;
const MAX_LIST: usize = 32_768;
const CHUNK: usize = 256 * 1024;
pub fn check_name(name: &str) -> Result<()> {
    checked_network_name(name)
}
pub fn check_parts(parts: &[String]) -> Result<()> {
    if parts.len() > MAX_PATH_PARTS
        || parts.iter().map(|p| p.len() + 1).sum::<usize>() > MAX_PATH_BYTES
    {
        return Err(NetworkError::Limit);
    }
    parts.iter().try_for_each(|p| check_name(p))
}
fn validate(endpoint: &Endpoint) -> Result<()> {
    if endpoint.host.is_empty()
        || endpoint.host.len() > 253
        || endpoint.host.starts_with('.')
        || endpoint.port == 0
        || !endpoint
            .host
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        || endpoint.user.len() > 127
        || endpoint.user.chars().any(char::is_control)
    {
        return Err(NetworkError::Invalid);
    }
    match &endpoint.protocol {
        NetworkProtocol::Smb { share, domain } => {
            if [&endpoint.user, domain].iter().any(|v| {
                v.len() > 127
                    || v.contains(['@', ';', '/', '\\', ':'])
                    || v.chars().any(char::is_control)
            }) || (share.is_empty() && !endpoint.base.is_empty())
            {
                return Err(NetworkError::Invalid);
            }
            if !share.is_empty() {
                check_name(share)?;
            }
        }
        _ if endpoint.requires_confirmation() => return Err(NetworkError::ConfirmPlainFtp),
        _ => {}
    }
    check_parts(&endpoint.base)
}
fn routes_match(a: &Endpoint, b: &Endpoint) -> bool {
    a.host == b.host
        && a.port == b.port
        && a.base == b.base
        && a.user == b.user
        && a.protocol == b.protocol
}

pub const MAX_CONNECTIONS: usize = 128;

pub fn save(items: &mut Vec<ConnectionInfo>, mut info: ConnectionInfo) -> Result<ConnectionInfo> {
    validate(&info.endpoint)?;
    info.save_password &= !info.endpoint.user.is_empty() && info.endpoint.protocol.saves_password();
    if info.label.trim().is_empty() {
        info.label = info.endpoint.host.clone()
    }
    if info.label.len() > 512 || info.label.chars().any(char::is_control) {
        return Err(NetworkError::Invalid);
    }
    if info.key.is_empty() {
        if items.len() >= MAX_CONNECTIONS {
            return Err(NetworkError::Limit);
        }
        info.key = uuid::Uuid::new_v4().to_string();
        info.revision = 1;
        items.push(info.clone());
    } else {
        let old = items
            .iter_mut()
            .find(|i| i.key == info.key && i.revision == info.revision)
            .ok_or(NetworkError::Changed)?;
        // A policy change revokes stale prompts and discards the previous login.
        if old.save_password != info.save_password || !routes_match(&old.endpoint, &info.endpoint) {
            info.revision = info.revision.checked_add(1).ok_or(NetworkError::Limit)?;
        }
        *old = info.clone();
    }
    Ok(info)
}
#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> ConnectionInfo {
        ConnectionInfo {
            endpoint: Endpoint {
                host: "fixture".into(),
                port: 445,
                protocol: NetworkProtocol::Smb {
                    share: "games".into(),
                    domain: String::new(),
                },
                ..Default::default()
            },
            ..Default::default()
        }
    }
    #[test]
    fn names_are_components_and_addresses_cannot_embed_credentials() {
        for name in ["", "..", ".", "a/b", "a\\b", "a:b", "x\0"] {
            assert!(check_name(name).is_err());
        }
        let mut info = fixture();
        info.endpoint.host = "name:pass@host".into();
        assert_eq!(save(&mut Vec::new(), info), Err(NetworkError::Invalid));
    }
    #[test]
    fn server_connection_imports_only_items_inside_a_share() {
        let mut info = fixture();
        info.endpoint.protocol = NetworkProtocol::default();
        info.endpoint.base.push("ambiguous".into());
        assert_eq!(save(&mut vec![], info.clone()), Err(NetworkError::Invalid));
        info.endpoint.base.clear();
        let server = save(&mut vec![], info).unwrap();
        assert_eq!(server.label, "fixture");
        let mut path = server.root();
        assert!(!server.can_import(&path));
        path.parts.push("Games".into());
        assert!(!server.can_import(&path));
        path.parts.push("Novel".into());
        assert!(server.can_import(&path));
        path.revision += 1;
        assert!(!server.can_import(&path));
    }
    #[test]
    fn changing_password_storage_invalidates_earlier_login_prompts() {
        let mut items = vec![];
        let mut info = fixture();
        info.endpoint.user = "alice".into();
        let first = save(&mut items, info).unwrap();
        let mut edited = first.clone();
        edited.save_password = true;
        let saved = save(&mut items, edited).unwrap();
        assert!(saved.save_password);
        assert_ne!(first.root(), saved.root());
        let mut edited = saved.clone();
        edited.save_password = false;
        let last = save(&mut items, edited).unwrap();
        assert!(!last.save_password);
        assert_ne!(last.root(), saved.root());
        assert_eq!(save(&mut items, saved), Err(NetworkError::Changed));
    }
    #[test]
    fn a_handle_cannot_cross_accounts_or_revisions() {
        let mut catalog = Vec::new();
        let a = save(&mut catalog, fixture()).unwrap();
        let b = save(&mut catalog, fixture()).unwrap();
        let pool = Pool::default();
        let handle = pool.access(&a);
        assert!(!handle.matches(&b.root()));
        let mut edit = a.clone();
        edit.endpoint.user = "other".into();
        let next = save(&mut catalog, edit).unwrap();
        assert!(pool.access(&next).matches(&next.root()));
        assert!(!handle.matches(&a.root()));
    }
    #[test]
    fn renaming_keeps_the_revision_retargeting_and_recreation_do_not() {
        let mut catalog = Vec::new();
        let first = save(&mut catalog, fixture()).unwrap();
        let mut edit = first.clone();
        edit.label = "别名".into();
        edit.pinned = true;
        assert_eq!(
            save(&mut catalog, edit.clone()).unwrap().root(),
            first.root()
        );
        edit.endpoint.base.push("other".into());
        let revised = save(&mut catalog, edit).unwrap();
        assert_ne!(revised.root(), first.root());
        assert_eq!(
            save(&mut catalog, first.clone()),
            Err(NetworkError::Changed)
        );
        catalog.clear();
        assert_ne!(save(&mut catalog, fixture()).unwrap().key, first.key);
    }
}
