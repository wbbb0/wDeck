use super::{check_name, ModificationTime, NetworkError, Result, MAX_LIST};
use serde::{Deserialize, Serialize};
use wdeck_protocol::RemoteItem;

/// Valid names which the provider cannot treat as ordinary files/directories.
/// They participate in completeness checks, never in selection or traversal.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Omission {
    UnsupportedType,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct OmittedEntry {
    pub name: String,
    pub reason: Omission,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct DirectoryListing {
    pub items: Vec<RemoteItem>,
    pub omitted: Vec<OmittedEntry>,
    #[serde(default)]
    pub versions: Vec<Option<ListedVersion>>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ListedVersion {
    Smb {
        changed: Option<ModificationTime>,
        birth: Option<ModificationTime>,
    },
    WebDav {
        etag: Option<Box<str>>,
    },
    Ftp {
        unique: Option<Box<str>>,
    },
}
impl DirectoryListing {
    pub fn total(&self) -> usize {
        self.items.len() + self.omitted.len()
    }

    pub fn push(&mut self, item: RemoteItem, reason: Option<Omission>) -> Result<()> {
        check_name(&item.name)?;
        if self.total() >= MAX_LIST {
            return Err(NetworkError::Limit);
        }
        if let Some(reason) = reason {
            self.omitted.push(OmittedEntry {
                name: item.name,
                reason,
            });
        } else {
            self.items.push(item);
        }
        Ok(())
    }

    /// Recheck both sets at the isolated reader boundary. An ambiguous name
    /// must never reappear as a selectable sibling of a blocked entry.
    pub(super) fn validate(&self) -> Result<()> {
        if self.total() > MAX_LIST
            || (!self.versions.is_empty() && self.versions.len() != self.items.len())
        {
            return Err(NetworkError::Limit);
        }
        let mut seen = std::collections::HashSet::with_capacity(self.total());
        for name in self
            .items
            .iter()
            .map(|e| &e.name)
            .chain(self.omitted.iter().map(|e| &e.name))
        {
            check_name(name)?;
            if !seen.insert(name) {
                return Err(NetworkError::Invalid);
            }
        }
        Ok(())
    }

    pub fn require(&self, name: &str, directory: bool) -> Result<()> {
        if self.omitted.iter().any(|e| e.name == name) {
            return Err(NetworkError::UnsupportedEntry);
        }
        if !self
            .items
            .iter()
            .any(|e| e.name == name && e.directory == directory)
        {
            return Err(NetworkError::Changed);
        }
        Ok(())
    }

    pub fn complete(self) -> Result<Vec<RemoteItem>> {
        if !self.omitted.is_empty() {
            return Err(NetworkError::UnsupportedEntry);
        }
        Ok(self.items)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(name: &str) -> RemoteItem {
        RemoteItem {
            name: name.into(),
            directory: false,
            size: None,
            modified: None,
        }
    }

    #[test]
    fn a_partial_listing_can_select_siblings_but_cannot_be_copied_as_a_tree() {
        let mut view = DirectoryListing::default();
        view.push(item("link"), Some(Omission::UnsupportedType))
            .unwrap();
        view.push(item("game.exe"), None).unwrap();
        let view: DirectoryListing =
            serde_json::from_slice(&serde_json::to_vec(&view).unwrap()).unwrap();
        view.validate().unwrap();
        assert_eq!(view.total(), 2);
        assert_eq!(view.items, [item("game.exe")]);
        assert_eq!(view.require("game.exe", false), Ok(()));
        assert_eq!(view.require("game.exe", true), Err(NetworkError::Changed));
        assert_eq!(view.require("gone", false), Err(NetworkError::Changed));
        assert_eq!(
            view.require("link", true),
            Err(NetworkError::UnsupportedEntry)
        );
        assert_eq!(view.complete(), Err(NetworkError::UnsupportedEntry));
        assert!(DirectoryListing::default().complete().unwrap().is_empty());
    }

    #[test]
    fn both_sets_share_name_validation_and_one_budget() {
        let mut view = DirectoryListing::default();
        assert_eq!(
            view.push(item("../bad"), Some(Omission::UnsupportedType)),
            Err(NetworkError::Invalid)
        );
        view.push(item("link"), Some(Omission::UnsupportedType))
            .unwrap();
        view.items.push(item("link"));
        assert_eq!(view.validate(), Err(NetworkError::Invalid));
        view.items.resize(MAX_LIST - 1, item("a"));
        assert_eq!(view.push(item("next"), None), Err(NetworkError::Limit));
        view.items.push(item("extra"));
        assert_eq!(view.validate(), Err(NetworkError::Limit));
    }
}
