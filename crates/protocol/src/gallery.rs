//! The session retains the index, the frozen order, and all file authority.
//! Commands refer only to the sending management instance's current projection.
use serde::{Deserialize, Serialize};

/// Maximum number of recoverable media operations in one confirmation.
pub const GALLERY_BATCH_LIMIT: usize = 256;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GalleryCommand {
    pub revision: u64,
    pub snapshot: u64,
    pub serial: u64,
    pub action: GalleryAction,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum GalleryAction {
    /// Absolute index in the current snapshot.
    Window(usize),
    /// Restore a grid position within the current snapshot. Never opens media.
    Restore {
        id: String,
        index: usize,
    },
    Freeze(bool),
    Trash(GallerySelection),
    CancelTrash,
    ConfirmTrash(bool),
    /// Accept or decline the currently offered notification destination.
    Locate(bool),
    View(String),
    CloseView,
}

/// Membership is the default XOR presence in exceptions (stable IDs).
#[derive(Clone, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GallerySelection {
    pub all: bool,
    pub exceptions: Vec<String>,
}

#[derive(Clone, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GalleryWindow {
    pub snapshot: u64,
    pub serial: u64,
    pub start: usize,
    pub total: usize,
    pub items: Vec<GalleryItem>,
    /// Only set to force a move, e.g. a notification or after recycling.
    pub cursor: Option<usize>,
    pub locate: Option<String>,
    pub failed: Option<GallerySelection>,
    /// Only the session can freeze a result set across filesystem updates.
    #[serde(default)]
    pub frozen: bool,
    pub note: String,
    #[serde(default)]
    pub opening: Option<String>,
    pub viewer: Option<GalleryViewer>,
    pub busy: bool,
}

#[derive(Clone, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GalleryItem {
    pub id: String,
    pub title: String,
    pub time: String,
    /// A version-specific, session-created cache entry, never the original.
    pub thumbnail: String,
    pub bytes: u64,
    pub video: bool,
    pub duration_ms: u64,
    pub error: String,
    pub can_trash: bool,
}

/// The file remains open in Session. The client verifies the opened file
/// against this identity before passing the descriptor to a local decoder.
#[derive(Clone, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GalleryViewer {
    pub id: String,
    pub source: String,
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub ctime: i64,
    pub ctime_ns: i64,
    pub width: u32,
    pub height: u32,
    pub video: bool,
    pub duration_ms: u64,
}
