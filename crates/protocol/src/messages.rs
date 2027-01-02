use crate::model::*;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Serialize, Deserialize)]
pub struct Request {
    pub generation: u64,
    pub seq: u64,
    pub command: Command,
}
/// Ordinary tabs and delegated work have independent capacity.
pub const FILE_TABS: usize = 9;
pub const FILE_REQUESTS: usize = 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum FilePurpose {
    Pick(Pick),
    Network(u64),
    /// Focus a published file in a fresh tab. A patch still requires
    /// the exact row of an authorized local listing and a game selection.
    Reveal {
        patch: bool,
    },
}

/// A picker can only identify an object on its last delivered local page.
/// The path, object identity and operation are resolved by Session.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum FileChoice {
    Current,
    Row(usize),
}

/// A local selection names only a row or the current directory. An EXE
/// may be widened to one of the ancestor directories offered by the UI.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LocalSelection {
    pub browser: u64,
    pub serial: u64,
    pub purpose: Pick,
    pub choice: FileChoice,
    pub scope: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum FileTabCommand {
    /// Return from an ordinary path opened by a different task. No picker grant.
    Return {
        request: u64,
    },
    Opened {
        request: u64,
        browser: u64,
    },
    Busy {
        request: u64,
    },
    Current {
        browser: Option<u64>,
    },
    Finish {
        request: u64,
        browser: u64,
        serial: u64,
        selection: Option<FileChoice>,
    },
    Closed {
        request: u64,
        empty: bool,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum FileActionKind {
    NewFolder,
    NewFile,
    Rename,
    Copy,
    Move,
    Trash,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum FileActionCommand {
    Browser(Option<u64>),
    Start {
        permit: u64,
        row: Option<usize>,
        kind: FileActionKind,
    },
    Paste(u64),
    ClearMark,
    History,
    Field {
        revision: u64,
        key: String,
        value: String,
    },
    Cancel,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum FileActionEvent {
    Available,
    Permit {
        browser: u64,
        serial: u64,
        token: u64,
        rows: Vec<bool>,
    },
    Mark(bool),
    Page(Option<Box<Page>>),
    Refresh(Vec<PathBuf>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PreviewShield {
    pub client: u64,
    pub token: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PublicPresentation {
    pub window: u32,
    pub frame: PublicFrame,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Privacy {
    /// One confirmed public draw, followed by a server-side copy and a
    /// second check before any pixels can leave the X server.
    Sampled(PublicPresentation),
    Frozen(PublicPresentation),
    Approved(PublicPresentation),
    Withdraw(PublicPresentation),
    Begin(u64),
    End(u64),
    Cleared(PreviewShield),
    Presented(PublicPresentation),
    CaptureChecked {
        ticket: u64,
        public: bool,
    },
    /// A change in local navigation, editor or overlay visibility. A
    /// positive report only allows the actor to ask for a fresh draw.
    Visibility {
        serial: u64,
        content: u64,
        public: bool,
    },
}

/// A private channel identifies the client incarnation. The focus generation
/// distinguishes repeated visits to the same task, including A -> B -> A.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameTarget {
    pub generation: u64,
    pub window: u32,
    pub task: String,
    pub sidebar: bool,
}

/// Number of page replacements since Activation. Count the wire stream, even
/// if a picker or progress panel temporarily holds the document off-screen.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Frame {
    pub target: FrameTarget,
    pub content: u64,
}

#[derive(Clone, Serialize, Deserialize)]
pub enum Command {
    Share(crate::ShareCommand),
    MainInputClosed {
        ticket: u64,
    },
    FramePrepared(FrameTarget),
    FrameReady(Frame),
    BadgePresented {
        service: u64,
        ticket: u64,
        visible: bool,
    },
    FrameFailed {
        target: FrameTarget,
        content: Option<u64>,
    },
    Network(Box<crate::NetworkCommand>),
    Editor {
        token: u64,
        visible: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        top: bool,
    },
    /// Window-scoped, independent of the editor's focus and input lease.
    PrivateSurface(Privacy),
    BottomOverride {
        token: u64,
    },
    BottomSurface {
        keyboard: bool,
    },
    HideKeyboard {
        token: u64,
    },
    TypeKey {
        token: u64,
        code: String,
        ctrl: bool,
        alt: bool,
        shift: bool,
    },
    Pong(u64),
    TransitionDone(u64),
    Online {
        window: u32,
    },
    Exit,
    Back,
    Refresh,
    /// Replay authoritative Home data even when the filesystem scan is unchanged.
    ReloadCatalog {
        library: bool,
    },
    /// Read-ahead hint only. Never authorizes a launch or a local write.
    PrefetchGame {
        id: String,
    },
    Game {
        id: String,
        action: GameAction,
    },
    LaunchApplication {
        id: String,
    },
    ShowInFrequent {
        id: String,
        show: bool,
    },
    PreviewBlur {
        id: String,
        blurred: bool,
    },
    Open(Route),
    Gallery(crate::GalleryCommand),
    TaskWindows {
        id: String,
        offset: usize,
        revision: u64,
        request: u64,
    },
    ChooseWindow {
        id: String,
        revision: u64,
        key: u64,
    },
    Switch {
        id: String,
    },
    Close {
        id: String,
        action: TaskClose,
    },
    Pause {
        id: String,
        run: String,
        paused: bool,
    },
    Field {
        revision: u64,
        key: String,
        value: String,
    },
    RemoteWaiting {
        revision: u64,
        waiting: bool,
    },
    Details {
        revision: u64,
        key: String,
    },
    Preview {
        revision: u64,
        serial: u64,
        key: String,
        value: String,
        phase: crate::PreviewPhase,
    },
    Adjust {
        revision: u64,
        control_generation: u64,
        key: String,
        value: String,
    },
    Browse(BrowseRequest),
    Patch(crate::PatchCommand),
    FileAction(FileActionCommand),
    CancelBrowse {
        browser: u64,
        serial: u64,
    },
    DismissPicker,
    Select(LocalSelection),
    FileTab(FileTabCommand),
    Shelf {
        tab: ShelfTab,
    },
    SettingsCategory(SettingsCategory),
    SettingsReturn {
        revision: u64,
        target: Option<SettingsRoute>,
    },
    /// The target is an entry in this instance's presentation history.
    /// None requests the root back action. Neither grants a service operation.
    ManagementReturn {
        revision: u64,
        target: Option<u64>,
    },
    RemoteEditor {
        offer: EditorTicket,
        reply: EditorReply,
    },
    ManagementEditor {
        task: String,
        revision: u64,
        field: String,
        token: u64,
        visible: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        top: bool,
    },
    Quick,
    Home,
    ShowHome,
    LaunchAnchor {
        task: String,
        rect: Option<LaunchRect>,
    },
    /// A visible rail.notices projection and subsequent selection changes.
    /// Send after actual presentation, including on the nested host. key is
    /// the selected header key or empty when no notice is selected.
    NoticePresented {
        revision: u64,
        key: String,
    },
    /// The ticket names the exact banner pressed on this host.
    OpenBanner(u64),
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
    Mouse {
        button: u8,
        down: bool,
    },
    Key {
        code: String,
        down: bool,
    },
    EditorKey {
        token: u64,
        code: String,
        ctrl: bool,
        alt: bool,
        shift: bool,
    },
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum GameAction {
    ImportTask,
    Menu,
    Patch,
    Runner(crate::RunnerReadiness),
    Prepare,
    Relocate,
    Play,
    /// Requests a session-owned confirmation. Never authorizes termination.
    Stop,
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
    Gallery,
    Downloads,
    Files(Option<PathBuf>),
    Layouts,
    Updates,
    System,
    Storage,
    SteamList,
    Power,
    Hidden,
    Appearance,
    Library,
    Steam,
    Disk,
    Warnings,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MotionKind {
    Enter,
    HoldTask,
    RevealHome,
    ShrinkHome,
    ExpandFromHome,
    ExpandTask,
    Slide,
    LaunchWaiting,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LaunchRect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}
pub const MAX_LAUNCH_ANCHORS: usize = 64;

impl LaunchRect {
    pub fn fits(self) -> bool {
        self.width > 0
            && self.height > 0
            && u32::from(self.x) + u32::from(self.width) <= 1000
            && u32::from(self.y) + u32::from(self.height) <= 1000
    }
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LaunchArt {
    pub title: String,
    pub art: Artwork,
    pub status: String,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TransitionSpec {
    pub kind: MotionKind,
    pub source: String,
    pub anchor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rect: Option<LaunchRect>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub art: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch: Option<Box<LaunchArt>>,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct SystemMemory {
    pub anonymous: u64,
    pub other: u64,
    pub compressed: Option<u64>,
    pub available: u64,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct TaskMemory {
    pub task: String,
    pub anonymous: u64,
    pub swapped: Option<u64>,
    pub estimated: bool,
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
pub struct EditorTicket {
    pub epoch: u64,
    pub sequence: u64,
    pub generation: u64,
    pub editor: u64,
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
pub enum RemoteButton {
    Left,
    Middle,
    Right,
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
pub enum EditorReply {
    Ready,
    Rejected,
    Applied,
    Unknown,
}

// This payload may include a password. Never include it in diagnostics.
#[derive(Clone, Serialize, Deserialize)]
pub struct EditorText(pub String);

#[derive(Clone, Serialize, Deserialize)]
pub enum Event {
    RemotePointer {
        generation: u64,
        epoch: u64,
        button: RemoteButton,
        pressed: bool,
        point: Option<(i16, i16)>,
    },
    RemoteEditor {
        offer: EditorTicket,
        text: Option<EditorText>,
    },
    Share(crate::ShareView),
    ShareChoices {
        id: u64,
        choices: Vec<(String, String, bool)>,
    },
    GalleryThumb {
        snapshot: u64,
        id: String,
        thumbnail: String,
        duration_ms: u64,
        error: String,
    },
    Preview(crate::PreviewState),
    Hud(Option<Box<crate::HudView>>),
    RemoteBadge(Option<crate::BadgeView>),
    DirectionHint(Option<DirectionHint>),
    /// The matching close must be applied on the window event loop before
    /// blanking. This does not transfer focus or suspend frame presentation.
    MainInput {
        ticket: u64,
        blocked: bool,
    },
    PrepareFrame(FrameTarget),
    PresentFrame(Frame),
    CommitFrame(Frame),
    CancelFrame(FrameTarget),
    SettingsBack {
        revision: u64,
    },
    ManagementBack {
        revision: u64,
    },
    /// Drop only the named instance, including its parked presentation.
    RetireManagement {
        task: String,
    },
    ImportProgress(crate::ImportHeader),
    /// Retire only this task's window state, even when another task owns the host.
    ImportClosed {
        task: String,
    },
    /// A workflow transition invalidated the selection step, not the task.
    ImportPickerClosed {
        task: String,
    },
    Network(crate::NetworkEvent),
    ToggleKeyboard,
    KeyboardPad {
        token: u64,
        nav: Nav,
        pressed: bool,
    },
    KeyboardReset {
        token: u64,
    },
    EditorContact {
        token: u64,
        sequence: u64,
    },
    EditorKey {
        token: u64,
        sequence: u64,
        code: String,
        ctrl: bool,
        alt: bool,
        shift: bool,
    },
    BottomKeyboard {
        token: u64,
        editor: bool,
        show: bool,
    },
    /// Retain the visible keyboard behind the sidebar, with no input authority.
    /// Only an explicit restoration can reauthorize this visual layer.
    KeyboardBackdrop,
    RestoreKeyboard {
        token: u64,
    },
    TouchKeyboard {
        token: u64,
    },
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
        // Only the switcher can present the shared sidebar over its own cards.
        #[serde(default)]
        sidebar: bool,
        task: String,
    },
    Theme(Theme),
    Status(Status),
    Library {
        #[serde(deserialize_with = "crate::snapshot::rows")]
        games: Vec<Game>,
        #[serde(default)]
        icons: DesktopIcons,
        #[serde(deserialize_with = "crate::snapshot::rows")]
        apps: Vec<Application>,
        #[serde(default, deserialize_with = "crate::snapshot::rows")]
        blurred_apps: Vec<String>,
    },
    /// Replace only Home's desktop applications and preview policy.
    /// A new Home client always receives Library first.
    Applications {
        #[serde(default)]
        icons: DesktopIcons,
        #[serde(deserialize_with = "crate::snapshot::rows")]
        apps: Vec<Application>,
        #[serde(deserialize_with = "crate::snapshot::rows")]
        blurred_apps: Vec<String>,
    },
    ApplicationVisited {
        id: String,
        at: i64,
    },
    /// Replaces exactly one undeliverable snapshot, including its content step.
    SnapshotFailed {
        library: bool,
    },
    GameState {
        id: String,
        state: GameState,
    },
    GameTask {
        id: String,
        task: Option<GameTask>,
    },
    /// A verified handoff to this game, independent of the playtime counter.
    GameVisited {
        id: String,
        at: i64,
    },
    Tasks(Vec<Card>),
    TaskWindows {
        request: u64,
        revision: u64,
        more: bool,
        choices: Vec<(u64, String)>,
    },
    ShowSwitcher,
    CapturePreview {
        id: String,
        source: WindowPreview,
        #[serde(default)]
        allow_implicit_normal: bool,
    },
    ForgetPreview {
        id: String,
    },
    ShieldPreview(PreviewShield),
    PreviewShielded(u64),
    WatchPreview {
        target: FrameTarget,
        client: u64,
    },
    VerifyPreview(PublicPresentation),
    ReadPreview(PublicPresentation),
    PresentPublicFrame(PublicPresentation),
    CheckCapture {
        ticket: u64,
        proof: PublicPresentation,
    },
    TaskMemory {
        generation: u64,
        entries: Vec<TaskMemory>,
        system: Option<SystemMemory>,
    },
    /// Cosmetic only. The session still validates every input and focus handoff.
    Transition {
        generation: u64,
        token: u64,
        destination: String,
        direction: i8,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        visual: Option<TransitionSpec>,
    },
    /// Keep a draft visible but do not submit to the retired page. The next
    /// Page message either rebinds the editor or cancels it.
    SuspendPage {
        revision: u64,
    },
    Page(Option<Box<Page>>),
    Adjusted(u64),
    Navigate(Nav),
    Browse(Listing),
    /// Files hosts only the game grid. Game uses its authorized Page.
    Patch(Option<Box<crate::PatchPicker>>),
    FileAction(FileActionEvent),
    Pick {
        purpose: Pick,
        path: PathBuf,
    },
    HomeTab(HomeTab),
    Tabs {
        tab: ShelfTab,
    },
    OpenPath(PathBuf),
    /// A one-use return to the caller of an ordinary folder or file jump.
    VisitFiles {
        request: u64,
        path: PathBuf,
        reveal: bool,
    },
    EndFileVisit,
    /// An ordinary Files tab focused on the named file, without a picker.
    RevealFile(PathBuf),
    OpenFiles,
    /// Prefer this ordinary tab in the same Files client. No listing,
    /// delegated request or file-action grant is restored with it.
    RestoreFileTab(u64),
    FileRequest {
        request: u64,
        purpose: FilePurpose,
        path: PathBuf,
    },
    RetireFileRequest(u64),
    LocationsChanged,
    Toast(Option<NoticeBanner>),
    VolumeIndicator(Option<VolumeIndicator>),
    Message(String),
    Bottom {
        lit: bool,
        timeout: u32,
    },
    Exit,
}
impl Event {
    /// Track navigation content, not status, progress or image updates.
    pub fn frame_content(&self, previous: u64) -> u64 {
        match self {
            Self::Activation { .. } => 0,
            Self::Page(_)
            | Self::Patch(_)
            | Self::HomeTab(_)
            | Self::Pick { .. }
            | Self::OpenPath(_)
            | Self::VisitFiles { .. }
            | Self::RevealFile(_)
            | Self::RestoreFileTab(_)
            | Self::Library { .. }
            | Self::SnapshotFailed { .. }
            | Self::Applications { .. } => previous + 1,
            _ => previous,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn old_transition_can_omit_visual_metadata() {
        let data =
            r#"{"Transition":{"generation":8,"token":2,"destination":"home","direction":0}}"#;
        assert!(matches!(
            serde_json::from_str::<Event>(data).unwrap(),
            Event::Transition {
                generation: 8,
                token: 2,
                visual: None,
                ..
            }
        ));
    }

    #[test]
    fn launch_anchor_cannot_extend_beyond_the_viewport() {
        let mut rect = LaunchRect {
            x: 460,
            y: 920,
            width: 80,
            height: 80,
        };
        assert!(rect.fits());
        rect.y += 1;
        assert!(!rect.fits());
        rect.y = 0;
        rect.width = 0;
        assert!(!rect.fits());
    }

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
