//! X11 session observation and bounded focus requests for Xwayland and Xorg.

#[cfg(unix)]
mod actor;
#[cfg(unix)]
mod shortcuts;
#[cfg(unix)]
mod x11;
#[cfg(unix)]
pub use x11::{
    capture::{capture_preview, screenshot_matches},
    popup::MenuScope,
};

pub struct PreviewPixels {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

use std::{
    io,
    sync::mpsc::{Receiver, Sender},
    thread::JoinHandle,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LayerMode {
    Active,
    Passthrough,
    /// Only the rendered keyboard band receives pointer presses. The base keeps key focus.
    Keyboard,
    Hidden,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Shortcut {
    Quick,
    Switcher,
    Home,
    Previous,
}

/// Server KeyPress identity and its bounded translation into the process clock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SidebarShortcut {
    pub generation: u64,
    pub gesture: u64,
    pub event_ms: u32,
    pub earliest: std::time::Instant,
    pub latest: std::time::Instant,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WindowKind {
    Unknown,
    Normal,
    /// A genuinely absent EWMH type, with conservative top-level evidence.
    ImplicitNormal,
    Dialog,
    Menu,
    Tooltip,
    Other,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WindowInfo {
    pub window: u32,
    /// Display-local incarnation of this selected X window. Zero is never
    /// accepted for delivery, even if the PID and XID still match.
    pub lifetime: u64,
    pub pid: u32,
    pub app_id: u32,
    pub class: String,
    pub title: String,
    pub transient_for: Option<u32>,
    pub kind: WindowKind,
    pub override_redirect: bool,
    pub modal: bool,
    pub mapped: bool,
    pub supports_delete: bool,
    pub start_time: Option<u64>,
    /// True when the local XRes client PID corroborates `_NET_WM_PID`, or supplies it.
    pub pid_verified: bool,
    pub overlay: bool,
}

impl WindowInfo {
    pub fn previewable(&self) -> bool {
        self.previewable_with_implicit(false)
    }

    /// The caller must have verified that this is a registered local game.
    pub fn previewable_with_implicit(&self, allow_implicit_normal: bool) -> bool {
        self.verified_main_window() && (allow_implicit_normal || self.kind == WindowKind::Normal)
    }

    fn verified_main_window(&self) -> bool {
        self.pid_verified
            && self.pid != 0
            && self.start_time.is_some()
            && self.mapped
            && !self.overlay
            && !self.override_redirect
            && !self.dialog()
            && self.transient_for.is_none()
            && matches!(self.kind, WindowKind::Normal | WindowKind::ImplicitNormal)
    }

    pub fn ephemeral(&self) -> bool {
        matches!(self.kind, WindowKind::Menu | WindowKind::Tooltip)
            || (self.override_redirect && !self.dialog())
    }

    pub fn dialog(&self) -> bool {
        self.modal
            || self.kind == WindowKind::Dialog
            || (self.transient_for.is_some()
                && !self.override_redirect
                && !matches!(self.kind, WindowKind::Menu | WindowKind::Tooltip))
    }
}

/// The display actor consumes this request after verifying the window identity.
/// Sharing the result with the caller does not grant any window authority.
#[derive(Clone)]
pub struct CheckedClose(std::sync::Arc<CloseCheck>);

struct CloseCheck {
    authorized: Box<dyn Fn() -> bool + Send + Sync>,
    result: std::sync::OnceLock<bool>,
}

impl CheckedClose {
    /// The final check runs inside the short X11 send transaction. It must
    /// only read local flags or clocks, never wait or perform I/O.
    pub fn new(authorized: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self(std::sync::Arc::new(CloseCheck {
            authorized: Box::new(authorized),
            result: std::sync::OnceLock::new(),
        }))
    }

    pub fn result(&self) -> Option<bool> {
        self.0.result.get().copied()
    }

    pub fn cancel(&self) {
        self.complete(false);
    }
    fn check(&self) -> bool {
        self.result().is_none() && (self.0.authorized)()
    }

    fn complete(&self, sent: bool) {
        let _ = self.0.result.set(sent);
    }
}

impl std::fmt::Debug for CheckedClose {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CheckedClose")
            .field("result", &self.result())
            .finish()
    }
}

impl PartialEq for CheckedClose {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for CheckedClose {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Command {
    Focus {
        generation: u64,
        window: u32,
        app_id: u32,
    },
    Layer {
        generation: u64,
        window: u32,
        base: u32,
        app_id: u32,
        mode: LayerMode,
    },
    /// Authorize only the visible part of a Shell banner. Zero revokes it.
    BannerInput {
        window: u32,
        ticket: u64,
    },
    Close {
        window: u32,
        lifetime: u64,
        pid: u32,
        start_time: u64,
    },
    CheckedClose {
        generation: u64,
        window: u32,
        lifetime: u64,
        pid: u32,
        start_time: u64,
        request: CheckedClose,
    },
    /// Allow verified native popup menus during this keyboard/mouse lease.
    FollowMenus {
        generation: u64,
    },
    VerifyFocus {
        generation: u64,
    },
    Scan,
    Shutdown,
}

/// A client hint scoped to the pinned Gamescope base, never an input grant.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Activation {
    pub generation: u64,
    pub base: u32,
    pub app_id: u32,
    pub window: u32,
}

/// Root-child lifetime edges observed in one bounded X11 batch. A pure
/// inventory scan never implies a new window. Maps retain server order.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WindowChanges {
    pub generation: u64,
    pub retired: Vec<u32>,
    pub mapped: Vec<u32>,
    /// Number of surviving maps preceding the batch's last activation.
    pub before_request: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Event {
    Focused {
        generation: u64,
        window: u32,
    },
    /// The freshly checked base and optional layer come first. Session
    /// owners also receive the rest of the event-refreshed inventory.
    FocusVerified {
        generation: u64,
        windows: Vec<WindowInfo>,
    },
    Failed {
        generation: u64,
        message: String,
    },
    CloseRejected(CheckedClose),
    ExternalFocus {
        window: Option<u32>,
    },
    /// Deliver the request and its fresh inventory together, before falling
    /// back to the previous base when a native menu closes.
    ActivationRequested {
        request: Activation,
        windows: Vec<WindowInfo>,
    },
    WindowChanges {
        changes: WindowChanges,
        request: Option<Activation>,
        windows: Vec<WindowInfo>,
    },
    Windows(Vec<WindowInfo>),
    Shortcut(Shortcut),
    Sidebar(SidebarShortcut),
    Error(String),
}

pub struct Platform {
    pub commands: Sender<Command>,
    pub events: Receiver<Event>,
    pub thread: JoinHandle<()>,
}

/// Request a normal application exit inside a dedicated compositor. Never
/// send WM_DELETE to the compositor itself as a fallback.
#[cfg(unix)]
pub fn close_inner_window(display: &str, owners: &[(u32, u64)]) -> Result<(), String> {
    close_inner(display, owners, false)
}

/// A switch may only request closure of a normal game window. An already
/// pending modal remains intact for the user to resolve in the game.
#[cfg(unix)]
pub fn close_inner_window_for_switch(display: &str, owners: &[(u32, u64)]) -> Result<(), String> {
    close_inner(display, owners, true)
}

#[cfg(unix)]
fn close_inner(display: &str, owners: &[(u32, u64)], switch: bool) -> Result<(), String> {
    if !display.strip_prefix(':').is_some_and(|id| {
        !id.is_empty()
            && id.len() <= 12
            && id.split('.').count() <= 2
            && id
                .split('.')
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    }) || owners.is_empty()
    {
        return Err("missing nested display or owners".into());
    }
    let mut inner = x11::Display::connect(Some(display))?;
    let windows = inner.scan()?.ok_or("no nested windows")?;
    let focused = inner.keyboard_focus()?;
    let owned = windows.iter().filter(|w| {
        w.mapped
            && !w.overlay
            && w.pid_verified
            && w.start_time
                .is_some_and(|start| owners.contains(&(w.pid, start)))
    });
    if switch && owned.clone().any(WindowInfo::dialog) {
        return Err("nested window has an application dialog".into());
    }
    let mut owned = owned;
    let picked = if let Some(id) = focused {
        owned.find(|w| w.window == id)
    } else {
        let first = owned.next();
        first.filter(|_| owned.next().is_none())
    }
    .ok_or("no unambiguous owned inner window")?;
    if inner.keyboard_focus()? != focused {
        return Err("nested focus changed".into());
    }
    inner.close(
        picked.window,
        picked.lifetime,
        picked.pid,
        picked.start_time.ok_or("no process identity")?,
    )
}

pub fn spawn(display: Option<String>) -> io::Result<Platform> {
    spawn_with_focus(display, FocusControl::Shared)
}

/// Only the compositor's session owner can arbitrate competing base-layer requests.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FocusControl {
    Shared,
    SessionOwner,
}

pub fn spawn_with_focus(display: Option<String>, control: FocusControl) -> io::Result<Platform> {
    #[cfg(unix)]
    {
        actor::spawn(display, control)
    }
    #[cfg(not(unix))]
    {
        let _ = (display, control);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "X11 platform backend requires Unix",
        ))
    }
}
