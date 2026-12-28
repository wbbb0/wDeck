//! Application-local patch pickers. The session owns the objects, paths,
//! selection and preview. Only a normal authorized page can request installation.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum PatchCommand {
    /// Index into the last ordinary local Files listing, as for FileChoice::Row.
    FromFiles {
        browser: u64,
        serial: u64,
        row: usize,
    },
    Act {
        ticket: PatchTicket,
        action: PatchAction,
    },
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct PatchTicket {
    pub request: u64,
    pub step: u64,
    /// Changes whenever the delivered window or any choice changes.
    pub revision: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum PatchAction {
    /// Open and Select address global indices within the delivered window.
    Open(usize),
    Select(usize),
    /// Only the explicit current-directory row. It has no global index.
    Current,
    /// Ask for a new window containing this global index.
    Page(usize),
    SelectAll,
    Done,
    Back,
    Cancel,
    Query(PatchQuery),
    Hidden(bool),
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct PatchPicker {
    pub ticket: PatchTicket,
    pub title: String,
    pub subtitle: String,
    pub note: String,
    pub start: usize,
    pub total: usize,
    pub cursor: usize,
    pub content: PatchContent,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum PatchContent {
    Games {
        games: Vec<PatchGame>,
        query: PatchQuery,
    },
    Rows {
        mode: PatchMode,
        rows: Vec<PatchRow>,
        current: bool,
        select_all: bool,
        all_selected: bool,
        done: bool,
        hidden: bool,
    },
}

impl Default for PatchContent {
    fn default() -> Self {
        Self::Games {
            games: Vec::new(),
            query: PatchQuery::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum PatchMode {
    #[default]
    Source,
    Target,
    Members,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct PatchRow {
    pub name: String,
    pub detail: String,
    pub directory: bool,
    pub selectable: bool,
    pub selected: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct PatchGame {
    pub id: String,
    pub name: String,
    pub cover: String,
    pub detail: String,
    /// Empty when selectable, otherwise the reason it cannot be used.
    pub unavailable: String,
    pub favorite: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct PatchQuery {
    pub text: String,
    pub favorites: bool,
    pub sort: PatchSort,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum PatchSort {
    #[default]
    Recent,
    Name,
    Added,
}
