use crate::GallerySelection;
use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize)]
pub enum ShareCommand {
    Files {
        id: u64,
        browser: u64,
    },
    Gallery {
        id: u64,
        revision: u64,
        snapshot: u64,
        selection: GallerySelection,
    },
    Network {
        id: u64,
        key: String,
    },
    Toggle {
        id: u64,
        key: String,
    },
    Cancel {
        id: u64,
        group: String,
    },
    Close {
        id: u64,
    },
    Inbox {
        browser: u64,
    },
}

#[derive(Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ShareView {
    pub id: u64,
    pub closed: bool,
    pub networks: Vec<(String, String)>,
    pub selected: String,
    pub address: String,
    pub hotspot: Option<String>,
    pub note: String,
    pub free: Option<u64>,
    pub transfers: Vec<ShareTransfer>,
}

#[derive(Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ShareTransfer {
    pub group: String,
    pub name: String,
    pub received: u64,
    pub bytes: u64,
    pub status: String,
    pub cancellable: bool,
}
