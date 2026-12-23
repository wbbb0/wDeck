//! X11 session observation and bounded focus requests for Xwayland and Xorg.

#[cfg(unix)]
mod actor;
#[cfg(unix)]
mod shortcuts;
#[cfg(unix)]
mod x11;

use std::{
    io,
    sync::mpsc::{Receiver, Sender},
    thread::JoinHandle,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LayerMode {
    Active,
    Passthrough,
    Hidden,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Shortcut {
    Quick,
    Switcher,
    Home,
    Previous,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WindowInfo {
    pub window: u32,
    pub pid: u32,
    pub app_id: u32,
    pub class: String,
    pub title: String,
    pub transient_for: Option<u32>,
    pub mapped: bool,
    pub supports_delete: bool,
    pub start_time: Option<u64>,
    /// True when the local XRes client PID corroborates `_NET_WM_PID`, or supplies it.
    pub pid_verified: bool,
    pub overlay: bool,
}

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
    Close {
        window: u32,
        pid: u32,
    },
    Scan,
    Shutdown,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Event {
    Focused { generation: u64, window: u32 },
    Failed { generation: u64, message: String },
    ExternalFocus { window: Option<u32> },
    Windows(Vec<WindowInfo>),
    Shortcut(Shortcut),
    Error(String),
}

pub struct Platform {
    pub commands: Sender<Command>,
    pub events: Receiver<Event>,
    pub thread: JoinHandle<()>,
}

pub fn spawn(display: Option<String>) -> io::Result<Platform> {
    #[cfg(unix)]
    {
        actor::spawn(display)
    }
    #[cfg(not(unix))]
    {
        let _ = display;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "X11 platform backend requires Unix",
        ))
    }
}
