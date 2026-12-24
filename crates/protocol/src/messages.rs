use crate::model::*;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Serialize, Deserialize)]
pub struct Request {
    pub generation: u64,
    pub seq: u64,
    pub command: Command,
}
#[derive(Clone, Serialize, Deserialize)]
pub enum Command {
    Pong(u64),
    TransitionDone(u64),
    Online {
        window: u32,
    },
    Exit,
    Back,
    Refresh,
    Game {
        id: String,
        action: GameAction,
    },
    Application {
        id: String,
        pin: bool,
    },
    Open(Route),
    Switch {
        id: String,
    },
    Close {
        id: String,
    },
    Terminate {
        id: String,
        run: String,
    },
    Field {
        revision: u64,
        key: String,
        value: String,
    },
    Adjust {
        revision: u64,
        control_generation: u64,
        key: String,
        value: String,
    },
    Browse(BrowseRequest),
    CancelBrowse {
        browser: u64,
        serial: u64,
    },
    Select {
        purpose: Pick,
        #[serde(flatten)]
        selection: PickedPath,
    },
    CancelRepairPick(Pick),
    Shelf {
        tab: u8,
    },
    Quick,
    Home,
    Notice {
        id: String,
        revision: u64,
    },
    Bottom {
        sequence: u64,
        event: Touch,
    },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Touch {
    Contacts(u8),
    Move(i16, i16),
    Scroll(i8, i8),
    Mouse { button: u8, down: bool },
    Key { code: String, down: bool },
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum GameAction {
    Relocate,
    Play,
    Favorite,
    Details,
    Metadata,
    Profile,
    Settings,
    Remove,
    Restore,
    Saves,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Route {
    Add,
    Files(Option<PathBuf>),
    Layouts,
    Updates,
    System,
    Storage,
    Power,
    Hidden,
    Appearance,
    Library,
    Steam,
}
#[derive(Clone, Serialize, Deserialize)]
pub enum Event {
    Ping(u64),
    Hello {
        role: Role,
        theme: Theme,
        status: Status,
    },
    Activation {
        generation: u64,
        active: bool,
        #[serde(default)]
        visible: bool,
        task: String,
    },
    Theme(Theme),
    Status(Status),
    Library {
        games: Vec<Game>,
        apps: Vec<Application>,
    },
    Tasks(Vec<Card>),
    /// Cosmetic only. The session still validates every input and focus handoff.
    Transition {
        generation: u64,
        token: u64,
        destination: String,
        direction: i8,
    },
    Page(Option<Box<Page>>),
    Adjusted(u64),
    Navigate(Nav),
    Browse(Listing),
    Pick {
        purpose: Pick,
        path: PathBuf,
    },
    Tabs {
        tab: u8,
    },
    OpenPath(PathBuf),
    LocationsChanged,
    Toast(Option<Toast>),
    VolumeIndicator(Option<VolumeIndicator>),
    Message(String),
    Bottom {
        lit: bool,
        timeout: u32,
    },
    Exit,
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fields_are_capabilities() {
        let p = Page::new("test", "test").fields([
            Field::new("test", "ok").range(10, 60, 5, 10),
            Field::new("secret", "password").value("cleared").password(),
            Field::new("cmd", "execute").off(true),
        ]);
        assert!(p.accepts(0, "test", "55"));
        for v in ["9", "11", "61", "", "i32::MAX"] {
            assert!(!p.accepts(0, "test", v));
        }
        assert!(!p.accepts(1, "test", "55"));
        assert!(!p.accepts(0, "cmd", ""));
        assert!(!p.accepts(0, "secret", "one\ntwo"));
        assert_eq!(p.fields[1].value, "");
    }
}
