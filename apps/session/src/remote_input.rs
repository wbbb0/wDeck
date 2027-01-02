//! A single remote input service per login. Only pointer speed and the
//! badge position survive logout. The engine alone arbitrates input.
use super::*;
use std::sync::{atomic::AtomicBool, Arc};
use wdeck_device::links::{self, Link};
use wdeck_input::remote::{Control, Host, Reason, Target};
mod server;
use server::Server;

const KEY: &str = "remote-input";

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
struct Preferences {
    speed: u8,
    dock: HudDock,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            speed: 1,
            dock: HudDock::TopRight,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Panel {
    pub enabled: bool,
    pub busy: bool,
    pub networks: Vec<String>,
    pub selected: Option<usize>,
    pub generation: u64,
    pub url: String,
    pub connected: bool,
    pub note: String,
    pub speed: u8,
    pub dock: HudDock,
}

impl Default for Panel {
    fn default() -> Self {
        let p = Preferences::default();
        Self {
            enabled: false,
            busy: false,
            networks: Vec::new(),
            selected: None,
            generation: 1,
            url: String::new(),
            connected: false,
            note: String::new(),
            speed: p.speed,
            dock: p.dock,
        }
    }
}

pub(crate) enum Command {
    Enable(bool),
    Refresh,
    Network(u64, usize),
    Speed(u8),
    Dock(HudDock),
}

pub(super) struct Scan {
    links: Vec<Link>,
    selected: Option<usize>,
    result: Result<Option<Server>>,
}

impl Scan {
    fn run(
        chosen: Option<Link>,
        control: Control,
        speed: u8,
        wake: Sender<workers::Update>,
        cancel: &AtomicBool,
    ) -> Self {
        let mut links = Vec::new();
        let mut selected = None;
        let result = (|| {
            links = links::list()?;
            selected = match chosen {
                Some(ref link) => Some(
                    links
                        .iter()
                        .position(|l| l == link)
                        .context("network changed")?,
                ),
                None if links.len() == 1 => Some(0),
                None => None,
            };
            let Some(index) = selected else {
                return Ok(None);
            };
            if cancel.load(Ordering::Acquire) {
                return Ok(None);
            }
            Server::start(
                links[index].clone(),
                control,
                speed,
                move || {
                    let _ = wake.try_send(workers::Update::InputActivity);
                },
                cancel,
            )
            .map(Some)
        })();
        Self {
            links,
            selected,
            result,
        }
    }
}

pub(super) struct State {
    panel: Panel,
    control: Control,
    links: Vec<Link>,
    server: Option<Server>,
    scanning: Option<Arc<AtomicBool>>,
    send: Sender<workers::Update>,
    dismiss_epoch: Option<u64>,
    activity: u64,
    pub(super) dark: bool,
}

impl Drop for State {
    fn drop(&mut self) {
        self.stop()
    }
}

impl State {
    pub(super) fn new(
        db: &rusqlite::Connection,
        control: Control,
        send: Sender<workers::Update>,
        dark: bool,
    ) -> Result<Self> {
        let p = match db::preference::<Preferences>(db, KEY) {
            Ok(Some(p)) if p.speed <= 2 => p,
            Err(e) if !e.is::<serde_json::Error>() => return Err(e),
            _ => Preferences::default(),
        };
        Ok(Self {
            panel: Panel {
                speed: p.speed,
                dock: p.dock,
                ..Default::default()
            },
            control,
            links: Vec::new(),
            server: None,
            scanning: None,
            send,
            dismiss_epoch: None,
            activity: 0,
            dark,
        })
    }

    pub(super) fn stop(&mut self) {
        if let Some(job) = &self.scanning {
            job.store(true, Ordering::Release)
        }
        self.control.configure(false, 0, None);
        self.server = None;
        self.links.clear();
        self.panel = Panel {
            generation: self.panel.generation.wrapping_add(1).max(1),
            speed: self.panel.speed,
            dock: self.panel.dock,
            ..Default::default()
        };
        self.dismiss_epoch = None;
        self.activity = 0;
    }

    fn start(&mut self, chosen: Option<Link>) {
        self.stop();
        self.panel.enabled = true;
        self.panel.busy = true;
        // A cancelled scan must return its slot before a reopen may bind.
        if self.scanning.is_some() {
            return;
        }
        let ticket = Arc::new(AtomicBool::new(false));
        let cancel = ticket.clone();
        let send = self.send.clone();
        let wake = send.clone();
        let speed = self.panel.speed;
        let control = self.control.clone();
        if std::thread::Builder::new()
            .name("input-network".into())
            .spawn(move || {
                let scan = Scan::run(chosen, control, speed, wake, &cancel);
                let _ = send.send(workers::Update::InputNetwork(Box::new(scan)));
            })
            .is_ok()
        {
            self.scanning = Some(ticket)
        } else {
            self.panel.busy = false;
            self.panel.note = "无法检测网络，请重试".into();
        }
    }

    fn finish(&mut self, scan: Scan) {
        let Some(ticket) = self.scanning.take() else {
            return;
        };
        if ticket.load(Ordering::Acquire) {
            drop(scan);
            if self.panel.enabled {
                self.start(None)
            }
            return;
        }
        self.links = scan.links;
        self.panel.networks = self.links.iter().map(Link::label).collect();
        self.panel.selected = scan.selected;
        self.panel.busy = false;
        self.panel.note = match scan.result {
            Ok(Some(mut server)) => {
                server.activate();
                server.set_speed(self.panel.speed);
                self.panel.url = server.url().into();
                self.server = Some(server);
                self.control.configure(true, 0, None);
                return;
            }
            Ok(None) if self.links.is_empty() => "没有可用网络",
            Ok(None) => "请选择网络",
            Err(e)
                if e.downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::AddrInUse) =>
            {
                "端口已被占用，请稍后重试"
            }
            Err(_) => "无法使用此网络，请重新检测",
        }
        .into();
    }
}

impl Core {
    pub(crate) fn remote_panel(&self) -> &Panel {
        &self.remote_input.panel
    }

    pub(crate) fn open_remote_input(&mut self) -> Result<()> {
        if !self.remote_shortcut_allowed() {
            return Ok(());
        }
        let opening = !self.remote_panel().enabled;
        if opening {
            self.remote_command(Command::Enable(true))?;
        }
        self.present_remote_input()?;
        if opening && self.remote_panel().enabled {
            self.remote_input.dismiss_epoch = Some(self.focus.epoch);
        }
        Ok(())
    }

    fn remote_session_live(&self) -> bool {
        self.managed
            && self.monitor.seat.accepts_input()
            && !self.control.idle.sleep_in_progress(Instant::now())
            && self.control.leaving.is_none()
            && self.control.power_exit.is_none()
            && self.control.transition.is_none()
            && !self.switching.exclusive()
    }

    pub(crate) fn remote_command(&mut self, cmd: Command) -> Result<()> {
        let live = self.remote_session_live();
        if live && matches!(cmd, Command::Enable(true)) {
            self.remote_input.dark = idle::developer_dark(&self.paths.runtime);
        }
        let initial_panel = self.remote_panel_visible().then_some(self.focus.epoch);
        let state = &mut self.remote_input;
        let p = &state.panel;
        match cmd {
            Command::Enable(false) => state.stop(),
            Command::Enable(true) if live && !p.enabled => {
                state.start(None);
                state.dismiss_epoch = initial_panel;
            }
            Command::Refresh if live && p.enabled && !p.busy => state.start(None),
            Command::Network(g, i) if live && p.enabled && !p.busy && p.generation == g => {
                if let Some(link) = state.links.get(i).cloned() {
                    state.start(Some(link))
                }
            }
            Command::Speed(_) | Command::Dock(_) => {
                let mut pref = Preferences {
                    speed: p.speed,
                    dock: p.dock,
                };
                match cmd {
                    Command::Speed(v) if v <= 2 => pref.speed = v,
                    Command::Dock(d) => pref.dock = d,
                    _ => return self.refresh_remote_panel(false),
                }
                state.dismiss_epoch = None;
                if pref.speed != p.speed || pref.dock != p.dock {
                    if db::set(&self.db, KEY, &pref)
                        .and_then(|()| db::preference::<Preferences>(&self.db, KEY))
                        .ok()
                        .flatten()
                        == Some(pref)
                    {
                        state.panel.speed = pref.speed;
                        state.panel.dock = pref.dock;
                        if let Some(s) = &state.server {
                            s.set_speed(pref.speed)
                        }
                    } else {
                        self.inform("无法保存远程输入设置")
                    }
                }
            }
            _ => {}
        }
        if self.remote_input.server.is_none() {
            self.set_remote_badge(None)?
        }
        self.refresh_remote_panel(false)
    }

    pub(super) fn remote_scanned(&mut self, scan: Scan) -> Result<()> {
        if !self.remote_session_live() {
            self.remote_input.stop()
        }
        self.remote_input.finish(scan);
        self.refresh_remote_panel(false)
    }

    fn remote_target(&self) -> Option<Target> {
        if self.remote_input.dark
            || self.control.idle.input_blocked()
            || self.remote_panel_visible()
            || !self.remote_input_allowed()
        {
            return None;
        }
        let base = &self.focus.current.as_ref()?.base;
        let host = if let Some(role) = base.role {
            if self.share.sharing_window(role, self.ui.epoch(role)?) {
                return None;
            }
            Host::Internal {
                editor: self.remote_editor_token().unwrap_or(0),
            }
        } else {
            Host::External
        };
        Some(Target {
            generation: self.focus.epoch,
            window: base.window,
            host,
            pointer: true,
            text: !matches!(host, Host::Internal { editor: 0 }),
        })
    }

    pub(super) fn stop_remote_input(&mut self) -> Result<()> {
        if self.remote_panel().enabled {
            self.remote_input.stop();
            self.set_remote_badge(None)?;
            self.refresh_remote_panel(false)?;
        }
        Ok(())
    }

    pub(crate) fn revoke_remote_wait(&mut self) {
        self.remote_input.dismiss_epoch = None;
    }

    pub(super) fn check_remote_input(&mut self) -> Result<()> {
        if !self.remote_panel().enabled {
            return Ok(());
        }
        if !self.remote_session_live() {
            return self.stop_remote_input();
        }
        // Once the original sheet is left or covered, a later visit to the
        // same service must never reacquire permission to dismiss it.
        if let Some(epoch) = self.remote_input.dismiss_epoch {
            let pending = matches!(self.pages.pending_reader,Some((e,pages::Reader::RemoteInput)) if e==epoch);
            if self.focus.epoch != epoch
                || self.focus.nested_sidebar()
                || !pending && !self.remote_panel_visible()
            {
                self.revoke_remote_wait();
            }
        }
        let Some(server) = &self.remote_input.server else {
            return Ok(());
        };
        if server.finished() {
            self.remote_input.stop();
            self.remote_input.panel.note = "连接已中断，请重新开启".into();
            self.set_remote_badge(None)?;
            return self.refresh_remote_panel(false);
        }
        let connection = server.connection().unwrap_or(0);
        let activity = server.activity();
        let active = server.active();
        let connected = connection != 0;
        let control = &self.remote_input.control;
        if self.remote_input.panel.connected != connected {
            self.remote_input.panel.connected = connected;
            let first = connected
                && self.remote_input.dismiss_epoch.take() == Some(self.focus.epoch)
                && !control.local_held()
                && !self.remote_input.dark
                && !self.control.idle.input_blocked();
            self.refresh_remote_panel(first)?;
        }
        let service = self.remote_panel().generation;
        let visible = !self.remote_panel_visible();
        let target = if connected && visible && self.remote_badge_ready(service) {
            self.remote_target()
        } else {
            None
        };
        let control = &self.remote_input.control;
        control.configure(true, connection, target);
        self.poll_remote_editor(control);
        if activity != self.remote_input.activity {
            self.remote_input.activity = activity;
            if target.is_some() {
                self.control.idle.reset()
            }
        }
        let state = if !connected {
            RemoteBadgeState::Waiting
        } else if target.is_none() || control.status().reason != Reason::Ready {
            RemoteBadgeState::Paused
        } else if active {
            RemoteBadgeState::Active
        } else {
            RemoteBadgeState::Connected
        };
        self.set_remote_badge(visible.then_some(RemoteBadge {
            service,
            state,
            dock: self.remote_panel().dock,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "needs isolated Session, X11 and temporary storage"]
    fn sidebar_actor_remote_input_never_restores_connections_or_late_scans() -> Result<()> {
        ensure!(enabled("WD_ISOLATED"), "isolated checks only");
        let tmp = tempfile::tempdir()?;
        let (tx, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(pages::fixture_paths(tmp.path())?, false, tx, updates)?;
        assert_eq!(core.remote_panel(), &Panel::default());
        core.remote_command(Command::Speed(2))?;
        core.remote_command(Command::Speed(3))?;
        core.remote_command(Command::Dock(HudDock::BottomLeft))?;
        let ticket = Arc::new(AtomicBool::new(false));
        let state = &mut core.remote_input;
        state.scanning = Some(ticket.clone());
        state.panel.enabled = true;
        state.panel.busy = true;
        let generation = state.panel.generation;
        core.remote_command(Command::Enable(false))?;
        assert!(ticket.load(Ordering::Acquire));
        assert_ne!(generation, core.remote_panel().generation);
        core.remote_scanned(Scan {
            links: vec![],
            selected: None,
            result: Ok(None),
        })?;
        assert!(!core.remote_panel().enabled && core.remote_input.scanning.is_none());
        let reopen = || {
            State::new(
                &core.db,
                core.services.input.remote(),
                core.workers.reports.clone(),
                false,
            )
        };
        assert_eq!(
            reopen()?.panel,
            Panel {
                speed: 2,
                dock: HudDock::BottomLeft,
                ..Default::default()
            }
        );
        db::set(
            &core.db,
            KEY,
            &serde_json::json!({"enabled":true,"speed":255,"dock":"top_left"}),
        )?;
        assert_eq!(reopen()?.panel, Panel::default());
        Ok(())
    }
}
