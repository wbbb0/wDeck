//! Only this module can construct provider destinations. Never send a caller-
//! chosen temporary name, overwrite flag or delete path across the pipe.
use crate::{
    check_parts, Endpoint, NetworkError as Error, NetworkProtocol, Provider, ReadEvent,
    ReadFailure, ReadSpec, Result,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use wdeck_protocol::ConnectionInfo;

const ROOT: &str = "wdeck-saves-v1";
pub(crate) const OBJECT_LIMIT: usize = 64 * 1024 * 1024;

/// Validate the *physical* selection, including the configured share and
/// endpoint prefix, before probing or creating anything on the server.
pub fn valid_save_root(info: &ConnectionInfo, parts: &[String]) -> bool {
    validate_root(&info.endpoint, parts).is_ok()
}

fn validate_root(endpoint: &Endpoint, parts: &[String]) -> Result<()> {
    let share = match &endpoint.protocol {
        NetworkProtocol::Smb { share, .. } if !share.is_empty() => Some(share),
        NetworkProtocol::Smb { .. } if !parts.is_empty() => None,
        NetworkProtocol::WebDav => None,
        _ => return Err(Error::Invalid),
    };
    crate::validate(endpoint)?;
    check_parts(parts)?;
    // sync-v1/<game>/versions/<digest> is longer than a sibling temporary
    // UUID name, a probe under ROOT, a lease, or a chunks/trees object.
    let mut segments = 5;
    let mut bytes = ROOT.len() + "sync-v1".len() + 32 + "versions".len() + 64 + segments;
    for part in share.into_iter().chain(&endpoint.base).chain(parts) {
        if part.trim_end_matches([' ', '.']).eq_ignore_ascii_case(ROOT) {
            return Err(Error::Invalid);
        }
        segments += 1;
        bytes += part.len() + 1;
    }
    if segments > crate::MAX_PATH_PARTS || bytes > crate::MAX_PATH_BYTES {
        return Err(Error::Limit);
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
pub(crate) struct SavePath {
    pub base: Vec<String>,
    pub relative: Vec<String>,
}

#[derive(Copy, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) enum Action {
    Put,
    Heartbeat,
    Test,
}

/// A checked directory at or below the reserved sync root.
pub struct SaveDirectory(Vec<String>);

impl SaveDirectory {
    pub fn parts(&self) -> &[String] {
        &self.0
    }
}

/// A single publish operation, built inside the isolated provider process.
pub struct SaveTarget {
    path: Vec<String>,
    temporary: Vec<String>,
    action: Action,
}

impl SavePath {
    pub fn new(base: &[String], relative: &[String]) -> Result<Self> {
        check_parts(base)?;
        check_parts(relative)?;
        Ok(Self {
            base: base.to_vec(),
            relative: relative.to_vec(),
        })
    }

    pub fn directory(&self, endpoint: &Endpoint) -> Result<SaveDirectory> {
        validate_root(endpoint, &self.base)?;
        if self.relative.iter().any(|part| {
            part.starts_with('.')
                || part.ends_with('.')
                || !part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        }) {
            return Err(Error::Invalid);
        }
        let mut path = self.base.clone();
        path.push(ROOT.into());
        path.extend_from_slice(&self.relative);
        check_parts(&path)?;
        Ok(SaveDirectory(path))
    }

    pub fn validate_write(&self, action: Action, len: usize) -> Result<()> {
        let parent = self.relative.iter().rev().nth(1).map(String::as_str);
        let limit = match action {
            Action::Test if self.relative.is_empty() => 16,
            Action::Heartbeat if parent == Some("leases") => 64 * 1024,
            Action::Put
                if !self.relative.is_empty()
                    && !parent.is_some_and(|dir| dir.eq_ignore_ascii_case("leases")) =>
            {
                OBJECT_LIMIT
            }
            _ => return Err(Error::Invalid),
        };
        if len > limit {
            return Err(Error::Limit);
        }
        Ok(())
    }

    pub fn target(&self, endpoint: &Endpoint, action: Action, len: usize) -> Result<SaveTarget> {
        self.validate_write(action, len)?;
        let mut path = self.directory(endpoint)?.0;
        if action == Action::Test {
            path.push(format!(".wdeck-probe-{}", Uuid::new_v4()));
            check_parts(&path)?;
        }
        let mut temporary = path.clone();
        *temporary.last_mut().ok_or(Error::Invalid)? = format!(".wdeck-tmp-{}", Uuid::new_v4());
        check_parts(&temporary)?;
        Ok(SaveTarget {
            path,
            temporary,
            action,
        })
    }
}

impl SaveTarget {
    pub fn parts(&self) -> &[String] {
        &self.path
    }

    pub fn temporary(&self) -> &[String] {
        &self.temporary
    }

    pub fn replace(&self) -> bool {
        self.action == Action::Heartbeat
    }

    pub fn is_probe(&self) -> bool {
        self.action == Action::Test
    }

    /// Check the exact data through the normal bounded read path before
    /// removing this probe. A failed check must also attempt cleanup.
    pub fn verify_probe(&self, provider: &mut dyn Provider, data: &[u8]) -> Result<()> {
        if !self.is_probe() {
            return Err(Error::Invalid);
        }
        let spec = ReadSpec {
            expected: None,
            offset: 0,
            probes: vec![],
            limit: data.len() as u64,
        };
        let mut remaining = data;
        let complete = provider
            .stream(&self.path, spec, &mut |event| {
                if let ReadEvent::Data(bytes) = event {
                    remaining = remaining.strip_prefix(bytes).ok_or(Error::Changed)?;
                }
                Ok(true)
            })
            .map_err(|failure| match failure {
                ReadFailure::Operation { error, .. } => error,
                _ => Error::Changed,
            })?;
        if complete && remaining.is_empty() {
            Ok(())
        } else {
            Err(Error::Changed)
        }
    }
}

// Avoid treating an omitted entry, a case alias on SMB, or a changed type as
// an absent object. A missing object is only inferred from a valid listing.
pub(crate) fn contains(
    listing: &crate::DirectoryListing,
    name: &str,
    directory: bool,
) -> Result<bool> {
    if listing
        .omitted
        .iter()
        .any(|e| e.name.eq_ignore_ascii_case(name))
    {
        return Err(Error::UnsupportedEntry);
    }
    let mut found = false;
    for item in &listing.items {
        if item.name.eq_ignore_ascii_case(name) {
            if found || item.name != name || item.directory != directory {
                return Err(Error::Changed);
            }
            found = true;
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isolated_provider_rechecks_decoded_destinations_and_never_accepts_a_probe_name() {
        let endpoint = Endpoint {
            host: "127.0.0.1".into(),
            port: 443,
            protocol: NetworkProtocol::WebDav,
            ..Default::default()
        };
        let bad: SavePath =
            serde_json::from_str(r#"{"base":["dir"],"relative":["..","abc"]}"#).unwrap();
        assert!(bad.target(&endpoint, Action::Put, 0).is_err());
        let bad = SavePath::new(&[], &["x".into()]).unwrap();
        assert!(bad.target(&endpoint, Action::Test, 16).is_err());
        assert!(bad.target(&endpoint, Action::Heartbeat, 1).is_err());
        assert!(bad
            .target(&endpoint, Action::Put, OBJECT_LIMIT + 1)
            .is_err());
        let probe = SavePath::new(&["dir".into()], &[]).unwrap();
        let a = probe.target(&endpoint, Action::Test, 16).unwrap();
        let b = probe.target(&endpoint, Action::Test, 16).unwrap();
        assert_eq!(&a.parts()[..2], ["dir", ROOT]);
        assert_ne!(a.parts(), b.parts());
        assert_ne!(a.temporary(), a.parts());
        assert!(!a.replace());
    }
}
