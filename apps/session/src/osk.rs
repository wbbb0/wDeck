//! The text target keeps its original output lease. A separate short-lived
//! controller capture can serve an internal editor or a passive overlay.
mod backdrop;
mod routing;
use super::*;
use focus::Scene;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Stdio};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Hint {
    Press,
    Retained,
    Show,
    Hide,
    Resumed,
    Expired,
}

#[derive(Default)]
pub(super) struct Keyboard {
    pub auto: bool,
    pub bottom: bool,
    dual: bool,
    routing: routing::Routes,
    pending: Option<(u64, u32)>,
    opening: Option<u64>,
    visible: Option<u64>,
    // No input grant. Only retain the Shell surface while it slides out.
    pub exit: Option<Receiver<Instant>>,
    backdrop: Option<backdrop::Backdrop>,
    probe: Option<Probe>,
    automatic: bool,
}

impl Keyboard {
    pub fn load(db: &rusqlite::Connection, device: DeviceKind) -> Result<Self> {
        Ok(Self {
            auto: db::preference(db, "auto_keyboard")?
                .unwrap_or(matches!(device, DeviceKind::Odin3 | DeviceKind::Ally)),
            bottom: db::preference(db, "bottom_keyboard")?.unwrap_or(true),
            dual: device == DeviceKind::PocketDs,
            ..Self::default()
        })
    }
    pub fn auto_bottom(&self) -> bool {
        self.dual && !self.auto && self.bottom
    }
    pub fn busy(&self) -> bool {
        self.pending.is_some()
            || self.opening.is_some()
            || self.visible.is_some()
            || self.backdrop.is_some()
    }
    fn request_manual(&mut self) -> bool {
        if self.backdrop.is_none() {
            self.automatic = false;
        }
        self.busy()
    }
    pub fn holds_surface(&self) -> bool {
        self.busy() || self.exit.is_some()
    }

    fn dismiss(&mut self, animate: bool) {
        let was_visible = self.visible.take().is_some();
        self.pending = None;
        self.opening = None;
        self.backdrop = None;
        self.automatic = false;
        // Allow the 125 ms exit and a frame of delivery slack. This receiver
        // is dropped on handoff or a new grant, so it cannot hide a later UI.
        self.exit =
            (animate && was_visible).then(|| crossbeam_channel::after(Duration::from_millis(155)));
    }
    pub fn events(&self) -> Receiver<(u64, Hint)> {
        self.probe
            .as_ref()
            .map_or_else(crossbeam_channel::never, |p| p.events.clone())
    }
}

// Reuse the accessibility bus connection across focus changes. Rapid
// disconnect/reconnect cycles destabilize GTK3 clients on Armada.
// A revoked lease disables XI2 and carries no right to display the keyboard.
struct Probe {
    child: Child,
    events: Receiver<(u64, Hint)>,
}
impl Drop for Probe {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
impl Probe {
    fn target(&mut self, epoch: u64, window: u32, pid: u32) -> std::io::Result<()> {
        let input = self.child.stdin.as_mut().expect("piped");
        input.write_all(format!("{epoch} {window} {pid}\n").as_bytes())
    }
    fn park(&mut self) -> std::io::Result<()> {
        self.child
            .stdin
            .as_mut()
            .expect("piped")
            .write_all(b"0 0 0 park\n")
    }
    fn resume(&mut self, epoch: u64, window: u32, pid: u32) -> std::io::Result<()> {
        self.child
            .stdin
            .as_mut()
            .expect("piped")
            .write_all(format!("{epoch} {window} {pid} resume\n").as_bytes())
    }
    fn start() -> std::io::Result<Self> {
        let mut child = std::process::Command::new("/usr/bin/python3")
            .args(["-I", "-B", "-u", "-c", include_str!("osk_probe.py")])
            .arg(std::process::id().to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stream = BufReader::new(child.stdout.take().expect("piped"));
        let (tx, events) = bounded(4);
        let probe = Self { child, events };
        thread::Builder::new()
            .name("keyboard-probe".into())
            .spawn(move || {
                for line in stream.lines().map_while(std::result::Result::ok) {
                    let Some((epoch, action)) = line.split_once(' ') else {
                        break;
                    };
                    let Ok(epoch) = epoch.parse() else { break };
                    let show = match action {
                        "press" => Hint::Press,
                        "retained" => Hint::Retained,
                        "show" => Hint::Show,
                        "hide" => Hint::Hide,
                        "resumed" => Hint::Resumed,
                        "expired" => Hint::Expired,
                        _ => break,
                    };
                    if tx.send((epoch, show)).is_err() {
                        break;
                    }
                }
            })?;
        Ok(probe)
    }
}

impl Core {
    pub(super) fn discard_covered_keyboard(&mut self) {
        self.renew_bottom_keyboard();
        // The normal sleep gate resets a live controller capture. While
        // covered there is no such capture, so discard the picture directly.
        if self.control.keyboard.backdrop.is_some()
            && !self.focus.passive_shell_visible()
            && self
                .focus
                .target
                .as_ref()
                .is_none_or(|s| s.keyboard_host().is_none())
        {
            self.reset_keyboard(false);
        }
    }
    pub(super) fn reset_keyboard(&mut self, handing_off: bool) {
        if self.control.keyboard.busy() {
            self.ui.emit(Role::Shell, Event::TouchKeyboard { token: 0 });
        }
        let probe = self
            .control
            .keyboard
            .probe
            .take()
            .and_then(|mut probe| probe.target(0, 0, 0).ok().map(|_| probe));
        self.end_keyboard_routes(handing_off);
        let kb = &mut self.control.keyboard;
        kb.probe = probe;
        kb.dismiss(false);
    }
    pub(super) fn open_keyboard(&mut self) -> Result<()> {
        if self.focus.nested_sidebar() {
            // The cards have no text target. Never send simulated keys to
            // the application underneath this overlay.
            return Ok(());
        }
        if self.control.keyboard.backdrop.is_some() {
            return self.return_from_layer();
        }
        let Some(base) = self.focus.base().cloned() else {
            return Ok(());
        };
        if base.task.starts_with("window:") {
            self.inform("当前窗口不支持模拟输入");
            return Ok(());
        }
        let window = base.window;
        self.request_focus(Scene { base, layer: None })?;
        self.control.keyboard.pending = Some((self.focus.epoch, window));
        Ok(())
    }
    pub(super) fn keyboard_focus(&mut self, scene: &Scene) -> Result<()> {
        if scene.keyboard_host().is_some() && self.control.keyboard.automatic {
            return self.recheck_keyboard_editor(scene);
        }
        let detect = self.control.keyboard.auto || self.control.keyboard.auto_bottom();
        if (detect || self.control.keyboard.routing.manual)
            && scene.owner().role.is_none()
            && !scene.base.task.starts_with("window:")
            && self.focus.confirmed
        {
            self.observe_keyboard_target(scene.base.window, detect);
        }
        self.ready_keyboard()
    }
    fn sync_manual_probe(&mut self) {
        let kb = &mut self.control.keyboard;
        if kb.auto || kb.auto_bottom() {
            return;
        }
        if kb.routing.manual || kb.visible.is_some() {
            if let Some(target) = self
                .focus
                .active()
                .filter(|w| w.role.is_none() && !w.task.starts_with("window:"))
            {
                self.observe_keyboard_target(target.window, false);
            }
        } else if let Some(probe) = kb.probe.as_mut() {
            let _ = probe.target(0, 0, 0);
        }
    }
    fn observe_keyboard_target(&mut self, window: u32, detect_editor: bool) {
        let Some(w) = self
            .tasks
            .windows
            .iter()
            .find(|w| w.window == window && w.pid_verified)
        else {
            return;
        };
        let slot = &mut self.control.keyboard.probe;
        if slot.is_none() {
            *slot = Probe::start().ok();
        }
        if let Some(probe) = slot {
            let pid = if detect_editor { w.pid } else { 0 };
            if probe.target(self.focus.epoch, window, pid).is_err() {
                *slot = None;
            }
        }
    }
    pub(super) fn keyboard_hint(&mut self, hint: Option<(u64, Hint)>) -> Result<()> {
        let Some((epoch, hint)) = hint else {
            self.control.keyboard.probe = None;
            if self.control.keyboard.automatic && self.control.keyboard.busy() {
                self.hide_keyboard()?;
            }
            if !self.has_internal_editor() {
                self.end_auto_bottom()?;
            }
            eprintln!("wDeck keyboard: accessibility detection unavailable");
            return Ok(());
        };
        if epoch == 0 || epoch != self.focus.epoch || !self.focus.confirmed {
            return Ok(());
        }
        if matches!(hint, Hint::Resumed | Hint::Expired) {
            if !self.awaiting_keyboard_editor() || self.rechecking_external_press() {
                return Ok(());
            }
            if hint == Hint::Expired {
                return self.hide_keyboard();
            }
            self.keyboard_editor_confirmed();
            return self.ready_keyboard();
        }
        if hint == Hint::Press {
            return self.external_keyboard_press();
        }
        // A drag can confirm the previous field, but must never reopen
        // a keyboard dismissed by the user while that field stayed focused.
        if hint == Hint::Retained
            && !self.rechecking_external_press()
            && !self.bottom_keyboard_active()
        {
            return Ok(());
        }
        let show = matches!(hint, Hint::Show | Hint::Retained);
        if show && self.rechecking_external_press() && self.awaiting_keyboard_editor() {
            self.keyboard_editor_confirmed();
            return self.ready_keyboard();
        }
        if self.control.keyboard.auto_bottom() && !self.control.keyboard.busy() {
            return self.auto_bottom_hint(show);
        }
        if !self.control.keyboard.auto {
            return Ok(());
        }
        if !show {
            if self.control.keyboard.automatic && self.control.keyboard.busy() {
                self.hide_keyboard()?;
            }
            return Ok(());
        }
        if self.control.keyboard.busy()
            || self.control.idle.input_blocked()
            || self.control.leaving.is_some()
        {
            return Ok(());
        }
        let Some(target) = self.focus.active().filter(|w| w.role.is_none()) else {
            return Ok(());
        };
        let window = target.window;
        if self
            .ui
            .start(&self.paths.bin, Role::Shell, &self.theme, &self.status)
            .is_ok()
        {
            self.control.keyboard.pending = Some((self.focus.epoch, window));
            self.control.keyboard.automatic = true;
            self.ready_keyboard()?;
        }
        Ok(())
    }
    pub(super) fn ready_keyboard(&mut self) -> Result<()> {
        if self.control.keyboard.backdrop.is_some() {
            return self.finish_keyboard_return();
        }
        let Some((epoch, window)) = self.control.keyboard.pending else {
            return Ok(());
        };
        if !self.focus.confirmed {
            return Ok(());
        }
        if epoch != self.focus.epoch || !self.focus.active().is_some_and(|w| w.window == window) {
            return self.hide_keyboard();
        }
        if !self.claim_overlay()? {
            return Ok(());
        }
        let Some(shell) = self.window_for(Role::Shell) else {
            return Ok(());
        };
        if let Some(cmd) = self
            .focus
            .passive_layer(shell, platform::LayerMode::Keyboard)
        {
            self.control.keyboard.exit = None;
            self.control.keyboard.pending = None;
            self.control.keyboard.opening = Some(self.focus.compositor);
            self.ui.emit(
                Role::Shell,
                Event::Activation {
                    sidebar: false,
                    generation: epoch,
                    active: false,
                    visible: true,
                    task: "shell".into(),
                },
            );
            self.services.display.send(cmd)?;
        }
        Ok(())
    }
    pub(super) fn keyboard_ack(&mut self, token: u64) -> Result<()> {
        if self.control.keyboard.opening == Some(token) {
            let Some(token) = self.control.keyboard.routing.attach_overlay() else {
                return self.hide_keyboard();
            };
            self.control.keyboard.opening = None;
            self.control.keyboard.visible = Some(token);
            if !self.rechecking_external_press() {
                self.sync_manual_probe();
                self.end_auto_bottom()?;
            }
            self.ui.resources.keyboard(Some(Role::Shell));
            let event = if self.control.keyboard.backdrop.take().is_some() {
                Event::RestoreKeyboard { token }
            } else {
                Event::TouchKeyboard { token }
            };
            self.ui.emit(Role::Shell, event);
        }
        Ok(())
    }
    fn hide_keyboard(&mut self) -> Result<()> {
        self.dismiss_keyboard(true)
    }
    fn dismiss_keyboard(&mut self, allow_motion: bool) -> Result<()> {
        self.set_keyboard_capture(None)?;
        self.dismiss_keyboard_surface(allow_motion)
    }
    fn dismiss_keyboard_surface(&mut self, allow_motion: bool) -> Result<()> {
        self.ui.resources.keyboard(None);
        let animate = allow_motion
            && !self.theme.reduced
            && self.focus.passive_shell_visible()
            && !self.control.idle.input_blocked()
            && self.control.leaving.is_none();
        self.control.keyboard.dismiss(animate);
        self.sync_manual_probe();
        self.ui.emit(Role::Shell, Event::TouchKeyboard { token: 0 });
        if self.control.keyboard.exit.is_some() {
            return Ok(());
        }
        self.finish_keyboard_exit()
    }

    pub(super) fn finish_keyboard_exit(&mut self) -> Result<()> {
        self.control.keyboard.exit = None;
        if self.control.keyboard.busy() {
            return Ok(());
        }
        if self.notice.is_some()
            || self.deferred_toast.is_some()
            || self.volume_needs_passive_shell()
        {
            if let Some(layer) = self.focus.overlay.as_ref().filter(|l| l.passive()) {
                if let Some(cmd) = self.focus.banner(layer.window, true) {
                    self.services.display.send(cmd)?;
                }
            }
            return Ok(());
        }
        self.hide_unused_passive_shell()
    }
    pub(super) fn keyboard_command(&mut self, cmd: Command) -> Result<()> {
        if !self.focus.passive_shell_visible()
            || self.control.idle.input_blocked()
            || self.control.leaving.is_some()
        {
            return Ok(());
        }
        let granted = self.control.keyboard.visible;
        match cmd {
            Command::HideKeyboard { token } if granted == Some(token) => self.hide_keyboard()?,
            Command::TypeKey {
                token,
                code,
                ctrl,
                alt,
                shift,
            } if granted == Some(token) => {
                if let Ok(key) = serde_json::from_value(serde_json::Value::String(code)) {
                    self.send_input(Input::RoutedKey {
                        generation: self.focus.epoch,
                        revision: self.monitor.pad_routes.revision(),
                        key,
                        ctrl,
                        alt,
                        shift,
                    })?;
                }
            }
            _ => (),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repeated_show_preserves_pending_and_visible_keyboard_leases() {
        let mut kb = Keyboard {
            pending: Some((3, 9)),
            automatic: true,
            ..Keyboard::default()
        };
        assert!(kb.request_manual());
        assert_eq!(kb.pending, Some((3, 9)));
        assert!(!kb.automatic);
        kb.pending = None;
        kb.visible = Some(12);
        assert!(kb.request_manual());
        assert_eq!(kb.visible, Some(12));
        kb.dismiss(false);
        assert!(!kb.request_manual());
    }

    #[test]
    fn exit_keeps_only_the_surface_and_never_grants_input() {
        let mut kb = Keyboard {
            visible: Some(10),
            automatic: true,
            ..Keyboard::default()
        };
        kb.dismiss(true);
        assert!(kb.holds_surface());
        assert!(!kb.busy() && !kb.automatic && kb.visible.is_none());
        kb.dismiss(false);
        assert!(!kb.holds_surface());
        kb.pending = Some((42, 7));
        kb.dismiss(true);
        assert!(!kb.holds_surface());
        kb.visible = Some(12);
        kb.dismiss(false);
        assert!(!kb.holds_surface());
    }

    #[test]
    fn device_defaults_yield_to_explicit_preference() -> Result<()> {
        let db = rusqlite::Connection::open_in_memory()?;
        db::configure(&db)?;
        assert!(!Keyboard::load(&db, DeviceKind::PocketDs)?.auto);
        assert!(Keyboard::load(&db, DeviceKind::PocketDs)?.auto_bottom());
        assert!(Keyboard::load(&db, DeviceKind::Odin3)?.auto);
        assert!(Keyboard::load(&db, DeviceKind::Ally)?.auto);
        assert!(!Keyboard::load(&db, DeviceKind::Ally)?.auto_bottom());
        assert!(!Keyboard::load(&db, DeviceKind::Odin3)?.auto_bottom());
        db::set(&db, "bottom_keyboard", &false)?;
        assert!(!Keyboard::load(&db, DeviceKind::PocketDs)?.auto_bottom());
        for enabled in [true, false] {
            db::set(&db, "auto_keyboard", &enabled)?;
            for device in [DeviceKind::PocketDs, DeviceKind::Odin3] {
                assert_eq!(Keyboard::load(&db, device)?.auto, enabled);
            }
        }
        Ok(())
    }
}
