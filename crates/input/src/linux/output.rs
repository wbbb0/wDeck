use crate::*;
use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    os::fd::{AsRawFd, RawFd},
    time::{Duration, Instant},
};
use x11rb::{
    connection::Connection,
    errors::ReplyError,
    protocol::{
        xproto::{self, ConnectionExt as _},
        xtest::ConnectionExt as _,
        ErrorKind, Event,
    },
    rust_connection::RustConnection,
};

mod deadline;
mod delivery;
#[cfg(test)]
mod fault_tests;
mod recovery;

use deadline::{Connector, Socket, Timer};
use recovery::Rescue;

// One budget per worker command or physical batch, including initialization.
// Keep the final part exclusively for retiring already injected buttons.
const IO_BUDGET: Duration = Duration::from_millis(150);
const RELEASE_BUDGET: Duration = Duration::from_millis(100);
const UNRELEASED: &str = "main Xwayland release unconfirmed; output disabled";

const FOCUS_RECHECK: Duration = Duration::from_millis(50);

pub(super) struct Output {
    display: Option<String>,
    timer: Option<Timer>,
    connector: Connector,
    deadline: Cell<Option<Instant>>,
    // Some(empty) means the levels settled but the final barrier failed.
    unresolved: Option<BTreeSet<(u8, u8)>>,
    x11: Option<X11>,
    window: Option<u32>,
    game_target: bool,
    native: bool,
    watch: Option<u32>,
    next_focus_check: Option<Instant>,
    gamescope_seen: Cell<bool>,
    pending: Vec<OutputEvent>,
    pending_exact_focus: bool,
}

impl Output {
    pub fn new(display: Option<String>) -> Self {
        Self {
            display,
            timer: None,
            connector: Connector::default(),
            deadline: Cell::new(None),
            unresolved: None,
            x11: None,
            window: None,
            game_target: false,
            native: false,
            watch: None,
            next_focus_check: None,
            gamescope_seen: Cell::new(false),
            pending: Vec::new(),
            pending_exact_focus: false,
        }
    }

    pub fn begin_batch(&self) {
        self.deadline.set(Some(Instant::now() + IO_BUDGET));
    }

    fn end(&self) -> Instant {
        self.deadline
            .get()
            .unwrap_or_else(|| Instant::now() + IO_BUDGET)
    }

    pub fn ready(&self) -> Result<(), OutputLoss> {
        if self.unresolved.is_none() {
            Ok(())
        } else {
            Err(UNRELEASED.into())
        }
    }

    fn guarded<T>(
        &self,
        x: &X11,
        f: impl FnOnce() -> Result<T, OutputLoss>,
    ) -> Result<T, OutputLoss> {
        let guard = self
            .timer
            .as_ref()
            .expect("connected")
            .arm(&x.socket, self.end())?;
        guard.finish(f())
    }

    pub fn prepare(&mut self, target: Target, mode: OutputMode) -> Result<(), OutputLoss> {
        self.ready()?;
        self.stop_native_watch()?;
        self.native = false;
        let window = match target {
            Target::Disabled | Target::Ui { window: 0 } => {
                self.window = None;
                self.game_target = false;
                return Ok(());
            }
            Target::Ui { window } | Target::Game { window } => window,
        };
        if self.x11.is_none() {
            // Do not infer the main display from a bottom-panel subprocess.
            let display = self
                .display
                .as_deref()
                .ok_or("main Xwayland display was not configured")?;
            if self.timer.is_none() {
                self.timer = Some(Timer::new()?);
            }
            let end = self.end();
            self.x11 = Some(self.connector.connect(
                self.timer.as_ref().unwrap(),
                display,
                end,
                X11::init,
            )?);
        }
        let game_target = matches!(target, Target::Game { .. });
        if game_target && mode == OutputMode::Gamepad {
            return Err("legacy gamepad layouts require a managed Xbox preset".into());
        }
        let x11 = self.x11.as_mut().expect("connected");
        x11.follow_menus = game_target && mode == OutputMode::KeyboardMouse;
        let x11 = self.x11.as_ref().unwrap();
        let check = self.guarded(x11, || {
            if game_target {
                x11.check_focus(window, Some(&self.gamescope_seen), true)
            } else {
                x11.observe_base(&self.gamescope_seen)
                    .and_then(|_| x11.check_focus(window, None, true))
            }
        });
        if let Err(message) = check {
            self.window = None;
            return Err(message);
        }
        self.window = Some(window);
        self.game_target = game_target;
        self.native = game_target && mode.private_gamepad();
        Ok(())
    }

    #[cfg(test)]
    fn verify_native_focus(&self) -> Result<(), OutputLoss> {
        let window = self
            .window
            .filter(|_| self.native)
            .ok_or("no confirmed native game target")?;
        let x = self
            .x11
            .as_ref()
            .ok_or("main Xwayland connection unavailable")?;
        self.guarded(x, || {
            x.check_focus(window, Some(&self.gamescope_seen), true)
        })
    }

    pub fn watch_native(&mut self) -> Result<(), OutputLoss> {
        let window = self
            .window
            .filter(|_| self.native)
            .ok_or("no confirmed native game target")?;
        if self.watch != Some(window) {
            let x11 = self
                .x11
                .as_ref()
                .ok_or("main Xwayland connection unavailable")?;
            self.guarded(x11, || {
                x11.select_events(x11.root, xproto::EventMask::PROPERTY_CHANGE, xerror)?;
                x11.select_events(
                    window,
                    xproto::EventMask::FOCUS_CHANGE | xproto::EventMask::STRUCTURE_NOTIFY,
                    target_error,
                )
            })?;
            self.watch = Some(window);
        }
        self.check_native_focus(Instant::now(), true)
    }

    pub fn focus_fd(&self) -> Option<RawFd> {
        self.watch?;
        Some(self.x11.as_ref()?.connection.stream().as_raw_fd())
    }

    pub fn check_native_focus(&mut self, now: Instant, immediate: bool) -> Result<(), OutputLoss> {
        let window = self.watch.ok_or("native focus watch unavailable")?;
        let x11 = self
            .x11
            .as_ref()
            .ok_or("main Xwayland connection unavailable")?;
        let guard = self.timer.as_ref().unwrap().arm(&x11.socket, self.end())?;
        let result = (|| {
            let mut check_focus = immediate || self.next_focus_check.is_none_or(|due| now >= due);
            for index in 0..64 {
                let Some(event) = x11.connection.poll_for_event().map_err(xerror)? else {
                    break;
                };
                check_focus |= index == 63;
                match event {
                    Event::PropertyNotify(event)
                        if event.window == x11.root && event.atom == x11.gamescope_base =>
                    {
                        check_focus = true
                    }
                    Event::FocusOut(event) if event.event == window => check_focus = true,
                    Event::DestroyNotify(event) if event.window == window => {
                        return Err(OutputLoss::TargetGone)
                    }
                    Event::UnmapNotify(event) if event.window == window => {
                        return Err(OutputLoss::TargetGone)
                    }
                    _ => (),
                }
            }
            if check_focus {
                x11.check_focus(window, Some(&self.gamescope_seen), true)?;
                self.next_focus_check = Some(now + FOCUS_RECHECK);
            }
            Ok(())
        })();
        guard.finish(result)
    }

    pub fn stop_native_watch(&mut self) -> Result<(), OutputLoss> {
        self.next_focus_check = None;
        if let (Some(window), Some(x11)) = (self.watch.take(), self.x11.as_ref()) {
            self.guarded(x11, || {
                for window in [window, x11.root] {
                    let result = x11
                        .connection
                        .change_window_attributes(
                            window,
                            &xproto::ChangeWindowAttributesAux::new()
                                .event_mask(xproto::EventMask::NO_EVENT),
                        )
                        .map_err(xerror)?
                        .check();
                    // A destroyed target no longer has an event subscription.
                    if let Err(error) = result {
                        if window == x11.root || !invalid_window(&error) {
                            return Err(xerror(error));
                        }
                    }
                }
                x11.connection.flush().map_err(xerror)
            })?;
        }
        Ok(())
    }

    pub fn verify_focus(&self) -> Result<(), OutputLoss> {
        if let Some(window) = self.window {
            let x = self
                .x11
                .as_ref()
                .ok_or("main Xwayland connection unavailable")?;
            self.guarded(x, || {
                x.check_focus(
                    window,
                    self.game_target.then_some(&self.gamescope_seen),
                    true,
                )
            })?;
        }
        Ok(())
    }

    pub fn write(&mut self, event: OutputEvent) -> Result<(), OutputLoss> {
        if self.window.is_none() {
            return Err("no confirmed main-screen output target".into());
        }
        self.pending.push(event);
        Ok(())
    }

    pub fn write_keyboard(&mut self, key: Key, pressed: bool) -> Result<(), OutputLoss> {
        self.write(OutputEvent::Button(OutputButton::Key(key), pressed))?;
        self.pending_exact_focus = true;
        Ok(())
    }

    #[cfg(test)]
    pub fn flush(&mut self) -> Result<(), OutputLoss> {
        self.flush_if(|| true)
    }

    pub fn flush_if(&mut self, mut authorized: impl FnMut() -> bool) -> Result<(), OutputLoss> {
        let end = self.end();
        let window = self
            .window
            .ok_or("no confirmed main-screen output target")?;
        let x11 = self
            .x11
            .as_mut()
            .ok_or("main Xwayland connection unavailable")?;
        let base_scope = self.game_target.then_some(&self.gamescope_seen);
        let allow_menus = !std::mem::take(&mut self.pending_exact_focus);
        if self.pending.is_empty() {
            return Ok(());
        }
        let timer = self.timer.as_ref().unwrap();
        let events = self.pending.drain(..);
        if x11.rescue.is_none()
            && events
                .as_slice()
                .iter()
                .any(|e| matches!(e, OutputEvent::Button(_, true) | OutputEvent::Scroll(..)))
        {
            x11.rescue = Some(Rescue::new(
                x11,
                &mut self.connector,
                timer,
                self.display.as_deref().unwrap(),
                end,
            )?);
        }
        let guard = timer.arm(&x11.socket, end)?;
        guard.finish(x11.emit(
            window,
            base_scope,
            allow_menus,
            events.as_slice(),
            &mut authorized,
        ))
    }

    #[cfg(test)]
    pub fn fence(&mut self) -> Result<(), OutputLoss> {
        self.retire(|| true)
    }

    pub fn retire(&mut self, mut authorized: impl FnMut() -> bool) -> Result<(), OutputLoss> {
        self.pending.clear();
        self.pending_exact_focus = false;
        self.window = None;
        self.game_target = false;
        self.native = false;
        self.watch = None;
        self.next_focus_check = None;
        let Some(mut x) = self.x11.take() else {
            return self.ready();
        };
        let timer = self.timer.as_ref().unwrap();
        let end = self.end();
        let direct = if !x.held.is_empty() && x.unconfirmed.is_none() && authorized() {
            timer
                .arm(&x.socket, end)
                .and_then(|guard| guard.finish(recovery::release(&mut x, &mut authorized)))
        } else {
            Ok(())
        };
        deadline::interrupt(&x.socket);
        if let Some(key) = x.unconfirmed {
            x.held.insert(key);
        }
        if x.held.is_empty() && direct.is_ok() {
            return Ok(());
        }
        let held = self.unresolved.insert(x.held);
        if !held.is_empty() && authorized() {
            if let Some(rescue) = x.rescue {
                rescue
                    .release(
                        timer,
                        end + RELEASE_BUDGET,
                        held,
                        x.unconfirmed,
                        &mut authorized,
                    )
                    .map_err(|_| OutputLoss::from(UNRELEASED))?;
                if held.is_empty() {
                    self.unresolved = None;
                }
            }
        }
        self.ready()
    }
}

struct X11 {
    connection: RustConnection,
    socket: Socket,
    rescue: Option<Rescue>,
    root: u32,
    gamescope_base: u32,
    menus: wdeck_platform::MenuScope,
    follow_menus: bool,
    keys: BTreeMap<Key, u8>,
    held: BTreeSet<(u8, u8)>,
    // Checked requests are serialized. The first press or a release may
    // have been lost before reaching X, or its reply may have been lost.
    unconfirmed: Option<(u8, u8)>,
}

impl X11 {
    fn select_events(
        &self,
        window: u32,
        mask: xproto::EventMask,
        classify: impl FnOnce(ReplyError) -> OutputLoss,
    ) -> Result<(), OutputLoss> {
        self.connection
            .change_window_attributes(
                window,
                &xproto::ChangeWindowAttributesAux::new().event_mask(mask),
            )
            .map_err(xerror)?
            .check()
            .map_err(classify)
    }

    fn init(connection: RustConnection, screen: usize, socket: Socket) -> Result<Self, OutputLoss> {
        connection
            .xtest_get_version(2, 2)
            .map_err(xerror)?
            .reply()
            .map_err(xerror)?;
        let setup = connection.setup();
        let root = setup
            .roots
            .get(screen)
            .ok_or("invalid main Xwayland screen")?
            .root;
        let min = setup.min_keycode;
        let mapping = connection
            .get_keyboard_mapping(min, setup.max_keycode - min + 1)
            .map_err(xerror)?
            .reply()
            .map_err(xerror)?;
        let width = usize::from(mapping.keysyms_per_keycode);
        if width == 0 {
            return Err("empty main Xwayland keyboard map".into());
        }
        let mut keys = BTreeMap::new();
        for &key in Key::ALL {
            let symbol = keysym(key);
            if let Some(index) = mapping
                .keysyms
                .chunks_exact(width)
                .position(|level| level[0] == symbol)
            {
                keys.insert(key, min + index as u8);
            }
        }
        let gamescope_base = connection
            .intern_atom(false, b"GAMESCOPE_FOCUSED_WINDOW")
            .map_err(xerror)?
            .reply()
            .map_err(xerror)?
            .atom;
        Ok(Self {
            gamescope_base,
            socket,
            rescue: None,
            menus: wdeck_platform::MenuScope::new(&connection)?,
            follow_menus: false,
            connection,
            root,
            keys,
            held: BTreeSet::new(),
            unconfirmed: None,
        })
    }

    fn observe_base(&self, seen: &Cell<bool>) -> Result<Option<u32>, OutputLoss> {
        let reply = self
            .connection
            .get_property(
                false,
                self.root,
                self.gamescope_base,
                xproto::AtomEnum::CARDINAL,
                0,
                1,
            )
            .map_err(xerror)?
            .reply()
            .map_err(xerror)?;
        if reply.type_ != 0 {
            // Interning an atom does not establish a Gamescope capability on plain X11.
            seen.set(true);
        }
        Ok(reply.value32().and_then(|mut values| values.next()))
    }

    fn check_focus(
        &self,
        target: u32,
        base_scope: Option<&Cell<bool>>,
        allow_menus: bool,
    ) -> Result<(), OutputLoss> {
        if target <= 1 || target == self.root {
            return Err("main output target is not an application window".into());
        }
        if let Some(seen) = base_scope {
            let base = self.observe_base(seen)?;
            if seen.get() && base != Some(target) {
                return self.focus_mismatch(target);
            }
        }
        let mut focused = self
            .connection
            .get_input_focus()
            .map_err(xerror)?
            .reply()
            .map_err(xerror)?
            .focus;
        for _ in 0..16 {
            if focused == target {
                return Ok(());
            }
            if focused <= 1 || focused == self.root {
                break;
            }
            let tree = self.connection.query_tree(focused).map_err(xerror)?.reply();
            let parent = match tree {
                Ok(tree) => tree.parent,
                Err(error) if invalid_window(&error) => return self.focus_mismatch(target),
                Err(error) => return Err(xerror(error)),
            };
            if parent == self.root
                && allow_menus
                && self.follow_menus
                && base_scope.is_some_and(Cell::get)
                && self.menus.contains(&self.connection, target, focused)
            {
                return Ok(());
            }
            focused = parent;
        }
        self.focus_mismatch(target)
    }

    fn focus_mismatch(&self, target: u32) -> Result<(), OutputLoss> {
        let attributes = self
            .connection
            .get_window_attributes(target)
            .map_err(xerror)?
            .reply()
            .map_err(target_error)?;
        Err(if attributes.map_state == xproto::MapState::VIEWABLE {
            OutputLoss::FocusChanged
        } else {
            OutputLoss::TargetGone
        })
    }

    fn emit(
        &mut self,
        target: u32,
        base_scope: Option<&Cell<bool>>,
        allow_menus: bool,
        events: &[OutputEvent],
        authorized: &mut impl FnMut() -> bool,
    ) -> Result<(), OutputLoss> {
        // Keep a checked X11 focus stable through the short XTest batch.
        let grab = self.connection.grab_server().map_err(xerror)?;
        // Queue the keymap after GrabServer. Its reply also covers the
        // preceding checked void request, without a round trip per key.
        let levels = if events
            .iter()
            .any(|e| matches!(e, OutputEvent::Button(OutputButton::Key(_), true)))
        {
            self.connection
                .query_keymap()
                .map_err(xerror)
                .and_then(|cookie| cookie.reply().map(|r| r.keys).map_err(xerror))
        } else {
            Ok([0; 32])
        };
        let result = grab
            .check()
            .map_err(xerror)
            .and(levels)
            .and_then(|mut down| {
                #[cfg(test)]
                fault_tests::pause(&self.connection, fault_tests::At::Grabbed);
                for &(kind, code) in &self.held {
                    if kind == xproto::KEY_PRESS_EVENT {
                        down[usize::from(code / 8)] &= !(1 << (code % 8));
                    }
                }
                self.emit_grabbed(target, base_scope, allow_menus, events, down, authorized)
            });
        #[cfg(test)]
        fault_tests::pause(&self.connection, fault_tests::At::BeforeUngrab);
        let ungrab = self
            .connection
            .ungrab_server()
            .map_err(xerror)
            .and_then(|_| {
                #[cfg(test)]
                fault_tests::pause(&self.connection, fault_tests::At::BeforeFlush);
                self.connection.flush().map_err(xerror)
            });
        ungrab.and(result)
    }

    fn emit_grabbed(
        &mut self,
        target: u32,
        base_scope: Option<&Cell<bool>>,
        allow_menus: bool,
        events: &[OutputEvent],
        foreign_keys: [u8; 32],
        authorized: &mut impl FnMut() -> bool,
    ) -> Result<(), OutputLoss> {
        self.check_focus(target, base_scope, allow_menus)?;
        for &event in events {
            match event {
                OutputEvent::Button(OutputButton::Key(key), pressed) => {
                    let code = *self.keys.get(&key).ok_or_else(|| {
                        format!("{key:?} has no keycode in the main display layout")
                    })?;
                    if foreign_keys[usize::from(code / 8)] & (1 << (code % 8)) == 0 {
                        self.button(xproto::KEY_PRESS_EVENT, code, pressed, authorized)?;
                    }
                }
                OutputEvent::Button(OutputButton::Mouse(button), pressed) => {
                    let code = mouse_code(button);
                    // A blocked press must not release a physical pointer button later.
                    // A drag we started must still end even after leaving the window.
                    let deliver = if pressed {
                        self.pointer_allowed(target, base_scope.is_some_and(Cell::get))?
                            && !recovery::down(
                                &self.connection,
                                self.root,
                                xproto::BUTTON_PRESS_EVENT,
                                code,
                            )?
                    } else {
                        self.held.contains(&(xproto::BUTTON_PRESS_EVENT, code))
                    };
                    if deliver {
                        self.button(xproto::BUTTON_PRESS_EVENT, code, pressed, authorized)?;
                    }
                }
                OutputEvent::Move(dx, dy) => {
                    if dx != 0 || dy != 0 {
                        if !authorized() {
                            return Err(OutputLoss::SeatUnavailable);
                        }
                        self.connection
                            .xtest_fake_input(xproto::MOTION_NOTIFY_EVENT, 1, 0, 0, dx, dy, 0)
                            .map_err(xerror)?
                            .check()
                            .map_err(xerror)?;
                    }
                }
                OutputEvent::Scroll(horizontal, vertical) => {
                    if self.pointer_allowed(target, base_scope.is_some_and(Cell::get))? {
                        self.wheel(horizontal, 7, 6, authorized)?;
                        self.wheel(vertical, 5, 4, authorized)?;
                    }
                }
                _ => return Err("native gamepad event entered XTest output".into()),
            }
        }
        Ok(())
    }

    fn pointer_allowed(&self, target: u32, gamescope: bool) -> Result<bool, OutputLoss> {
        self.hit_test(target, gamescope, true)
    }

    fn hit_test(&self, target: u32, gamescope: bool, menus: bool) -> Result<bool, OutputLoss> {
        // X11 mouse buttons go to the pointer's window, not necessarily keyboard focus.
        let geometry = self
            .connection
            .get_geometry(target)
            .map_err(xerror)?
            .reply()
            .map_err(target_error)?;
        let pointer = self
            .connection
            .query_pointer(target)
            .map_err(xerror)?
            .reply()
            .map_err(target_error)?;
        if !pointer.same_screen
            || pointer.win_x < 0
            || pointer.win_y < 0
            || pointer.win_x as u16 >= geometry.width
            || pointer.win_y as u16 >= geometry.height
        {
            return Ok(false);
        }
        let root_pointer = self
            .connection
            .query_pointer(self.root)
            .map_err(xerror)?
            .reply()
            .map_err(xerror)?;
        if !root_pointer.same_screen || root_pointer.root != self.root {
            return Ok(false);
        }
        let mut top = target;
        for _ in 0..16 {
            let parent = self
                .connection
                .query_tree(top)
                .map_err(xerror)?
                .reply()
                .map_err(xerror)?
                .parent;
            if parent == self.root {
                if !menus && root_pointer.child != 0 {
                    return Ok(root_pointer.child == top);
                }
                return self.pointer_hits(target, top, gamescope, &root_pointer);
            }
            if parent <= 1 {
                break;
            }
            top = parent;
        }
        Err("cannot confirm pointer ownership".into())
    }

    fn pointer_hits(
        &self,
        target: u32,
        top: u32,
        gamescope: bool,
        pointer: &xproto::QueryPointerReply,
    ) -> Result<bool, OutputLoss> {
        if pointer.child != 0 {
            return Ok(pointer.child == top
                || (gamescope
                    && self.follow_menus
                    && self.menus.contains(&self.connection, target, pointer.child)));
        }
        // Xwayland can report no child after a game captures the pointer.
        // Re-hit-test the same pixel under the existing server grab, only for
        // the verified Gamescope base. Never infer ownership from bounds alone.
        if !gamescope || top != target {
            return Ok(false);
        }
        let hit = self
            .connection
            .translate_coordinates(self.root, self.root, pointer.root_x, pointer.root_y)
            .map_err(xerror)?
            .reply()
            .map_err(xerror)?;
        Ok(hit.same_screen && hit.child == target)
    }

    fn button(
        &mut self,
        kind: u8,
        code: u8,
        pressed: bool,
        authorized: &mut impl FnMut() -> bool,
    ) -> Result<(), OutputLoss> {
        // Don't claim a key or a drag already held by a different source.
        // Check under the same grab as the first press, never on repeats.
        let owned = self.held.contains(&(kind, code));
        if !pressed && !owned {
            return Ok(());
        }
        if !authorized() {
            return Err(OutputLoss::SeatUnavailable);
        }
        let first = pressed && !owned;
        if first || !pressed {
            self.unconfirmed = Some((kind, code));
        }
        let request = self
            .connection
            .xtest_fake_input(kind + u8::from(!pressed), code, 0, 0, 0, 0, 0)
            .map_err(xerror)?;
        #[cfg(test)]
        fault_tests::pause(
            &self.connection,
            if pressed {
                fault_tests::At::Press
            } else {
                fault_tests::At::Release
            },
        );
        if let Err(error) = request.check() {
            if matches!(error, ReplyError::X11Error(_)) {
                // An explicit rejection did not change the confirmed state.
                self.unconfirmed = None;
            }
            return Err(xerror(error));
        }
        self.unconfirmed = None;
        if first {
            self.held.insert((kind, code));
            #[cfg(test)]
            fault_tests::pause(&self.connection, fault_tests::At::ConfirmedPress);
        } else if !pressed {
            self.held.remove(&(kind, code));
        }
        Ok(())
    }

    fn wheel(
        &mut self,
        amount: i8,
        positive: u8,
        negative: u8,
        authorized: &mut impl FnMut() -> bool,
    ) -> Result<(), OutputLoss> {
        let code = if amount > 0 { positive } else { negative };
        if amount == 0
            || recovery::down(
                &self.connection,
                self.root,
                xproto::BUTTON_PRESS_EVENT,
                code,
            )?
        {
            return Ok(());
        }
        for _ in 0..amount.unsigned_abs().min(32) {
            self.button(xproto::BUTTON_PRESS_EVENT, code, true, authorized)?;
            self.button(xproto::BUTTON_PRESS_EVENT, code, false, authorized)?;
        }
        Ok(())
    }
}

fn xerror(error: impl std::fmt::Display) -> OutputLoss {
    OutputLoss::Backend(format!("main Xwayland input: {error}"))
}

fn invalid_window(error: &ReplyError) -> bool {
    matches!(error, ReplyError::X11Error(error) if matches!(error.error_kind, ErrorKind::Window | ErrorKind::Drawable))
}

fn target_error(error: ReplyError) -> OutputLoss {
    if invalid_window(&error) {
        OutputLoss::TargetGone
    } else {
        xerror(error)
    }
}

fn mouse_code(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => 1,
        MouseButton::Middle => 2,
        MouseButton::Right => 3,
        MouseButton::Back => 8,
        MouseButton::Forward => 9,
    }
}

fn keysym(key: Key) -> u32 {
    if (Key::A..=Key::Z).contains(&key) {
        return u32::from(b'a') + key as u32 - Key::A as u32;
    }
    if (Key::Num0..=Key::Num9).contains(&key) {
        return u32::from(b'0') + key as u32 - Key::Num0 as u32;
    }
    if (Key::F1..=Key::F12).contains(&key) {
        return 0xffbe + key as u32 - Key::F1 as u32;
    }
    match key {
        Key::Enter => 0xff0d,
        Key::Escape => 0xff1b,
        Key::Space => 0x20,
        Key::Menu => 0xff67,
        Key::Backspace => 0xff08,
        Key::Tab => 0xff09,
        Key::Delete => 0xffff,
        Key::Insert => 0xff63,
        Key::Home => 0xff50,
        Key::End => 0xff57,
        Key::PageUp => 0xff55,
        Key::PageDown => 0xff56,
        Key::Up => 0xff52,
        Key::Down => 0xff54,
        Key::Left => 0xff51,
        Key::Right => 0xff53,
        Key::Shift => 0xffe1,
        Key::Control => 0xffe3,
        Key::Alt => 0xffe9,
        Key::Super => 0xffeb,
        Key::RightShift => 0xffe2,
        Key::RightControl => 0xffe4,
        Key::RightAlt => 0xffea,
        Key::Minus => 0x2d,
        Key::Equal => 0x3d,
        Key::LeftBracket => 0x5b,
        Key::RightBracket => 0x5d,
        Key::Backslash => 0x5c,
        Key::Semicolon => 0x3b,
        Key::Apostrophe => 0x27,
        Key::Grave => 0x60,
        Key::Comma => 0x2c,
        Key::Period => 0x2e,
        Key::Slash => 0x2f,
        _ => unreachable!("letter, digit, and function keys are contiguous"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::{
        protocol::{
            xproto::{AtomEnum, CreateWindowAux, EventMask, InputFocus, PropMode, WindowClass},
            Event,
        },
        wrapper::ConnectionExt as _,
        COPY_DEPTH_FROM_PARENT, CURRENT_TIME,
    };

    #[test]
    #[ignore = "requires a private Xvfb display"]
    fn keyboard_and_pointer_can_follow_a_verified_native_menu_only() {
        let (_server, display) = crate::tests::x11::start();
        let (c, screen) = x11rb::connect(Some(&display)).unwrap();
        let root = c.setup().roots[screen].root;
        let atom = |name: &[u8]| c.intern_atom(false, name).unwrap().reply().unwrap().atom;
        let prop = |w, name: &[u8], value| {
            c.change_property32(
                PropMode::REPLACE,
                w,
                atom(name),
                AtomEnum::CARDINAL,
                &[value],
            )
            .unwrap()
            .check()
            .unwrap()
        };
        let create = |parent, size, popup| {
            let w = c.generate_id().unwrap();
            c.create_window(
                COPY_DEPTH_FROM_PARENT,
                w,
                parent,
                0,
                0,
                size,
                size,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new()
                    .override_redirect(popup)
                    .event_mask(EventMask::KEY_PRESS | EventMask::BUTTON_PRESS),
            )
            .unwrap()
            .check()
            .unwrap();
            prop(w, b"STEAM_GAME", 88);
            c.map_window(w).unwrap().check().unwrap();
            w
        };
        let main = create(root, 300, 0u32);
        let menu = create(root, 120, 1u32);
        let child = create(menu, 90, 0u32);
        let main_child = create(main, 90, 0u32);
        prop(main, b"_NET_WM_PID", std::process::id());
        prop(menu, b"_NET_WM_PID", std::process::id());
        let focus = |w| {
            c.set_input_focus(InputFocus::PARENT, w, CURRENT_TIME)
                .unwrap()
                .check()
                .unwrap()
        };
        let kind = |name: &[u8]| {
            c.change_property32(
                PropMode::REPLACE,
                menu,
                atom(b"_NET_WM_WINDOW_TYPE"),
                AtomEnum::ATOM,
                &[atom(name)],
            )
            .unwrap()
            .check()
            .unwrap()
        };
        prop(root, b"GAMESCOPE_FOCUSED_WINDOW", main);
        focus(main);
        kind(b"_NET_WM_WINDOW_TYPE_POPUP_MENU");
        let mut output = Output::new(Some(display));
        output
            .prepare(Target::Game { window: main }, OutputMode::KeyboardMouse)
            .unwrap();
        focus(child);
        c.warp_pointer(0u32, root, 0, 0, 0, 0, 50, 50)
            .unwrap()
            .check()
            .unwrap();
        output.verify_focus().unwrap();
        for button in [
            OutputButton::Key(Key::Enter),
            OutputButton::Mouse(MouseButton::Left),
        ] {
            for pressed in [true, false] {
                output.write(OutputEvent::Button(button, pressed)).unwrap();
            }
        }
        output.flush().unwrap();
        c.get_input_focus().unwrap().reply().unwrap();
        let mut received = Vec::new();
        while let Some(event) = c.poll_for_event().unwrap() {
            match event {
                Event::ButtonPress(e) => received.push(e.event),
                Event::KeyPress(e) => received.push(e.event),
                _ => {}
            }
        }
        assert_eq!(received, [child, child]);
        // The same process owns both windows. The OSK still belongs to the
        // original window and its children while the override-redirect menu is focused.
        output.write_keyboard(Key::A, true).unwrap();
        output.write_keyboard(Key::A, false).unwrap();
        assert!(output.flush().is_err());
        c.get_input_focus().unwrap().reply().unwrap();
        assert!(!std::iter::from_fn(|| c.poll_for_event().unwrap())
            .any(|event| matches!(event, Event::KeyPress(_) | Event::KeyRelease(_))));
        focus(main_child);
        output.write_keyboard(Key::A, true).unwrap();
        output.write_keyboard(Key::A, false).unwrap();
        output.flush().unwrap();
        c.get_input_focus().unwrap().reply().unwrap();
        assert_eq!(
            std::iter::from_fn(|| c.poll_for_event().unwrap())
                .filter_map(|event| match event {
                    Event::KeyPress(event) => Some(event.event),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            [main_child]
        );
        focus(child);
        prop(menu, b"STEAM_GAME", 99);
        assert!(output.verify_focus().is_err());
        prop(menu, b"STEAM_GAME", 88);
        prop(menu, b"_NET_WM_PID", std::process::id() + 1);
        assert!(output.verify_focus().is_err());
        prop(menu, b"_NET_WM_PID", std::process::id());
        for (name, value) in [
            (b"WM_TRANSIENT_FOR".as_slice(), child),
            (b"STEAM_OVERLAY", 1),
            (b"GAMESCOPE_EXTERNAL_OVERLAY", 1),
            (b"_NET_WM_STATE", atom(b"_NET_WM_STATE_MODAL")),
        ] {
            prop(menu, name, value);
            assert!(output.verify_focus().is_err());
            c.delete_property(menu, atom(name))
                .unwrap()
                .check()
                .unwrap();
            output.verify_focus().unwrap();
        }
        kind(b"_NET_WM_WINDOW_TYPE_DIALOG");
        assert!(output.verify_focus().is_err());
        focus(main);
        // A real foreign hit, even from the same process, blocks delivery
        // without reporting a broken focus lease to the session.
        let left = OutputButton::Mouse(MouseButton::Left);
        for _ in 0..4 {
            output.write(OutputEvent::Button(left, true)).unwrap();
            output.write(OutputEvent::Button(left, false)).unwrap();
            output.write(OutputEvent::Scroll(0, 1)).unwrap();
            output.flush().unwrap();
        }
        c.get_input_focus().unwrap().reply().unwrap();
        assert!(!std::iter::from_fn(|| c.poll_for_event().unwrap())
            .any(|event| matches!(event, Event::ButtonPress(_))));
        let mut pointer = c.query_pointer(root).unwrap().reply().unwrap();
        assert_eq!(pointer.child, menu);
        let x = output.x11.as_ref().unwrap();
        let foreign = pointer;
        pointer.child = 0;
        assert!(!x.pointer_hits(main, main, true, &pointer).unwrap());
        c.unmap_window(menu).unwrap().check().unwrap();
        assert!(x.pointer_hits(main, main, true, &pointer).unwrap());
        assert!(!x.pointer_hits(main, main, false, &pointer).unwrap());
        assert!(!x.pointer_hits(main_child, main, true, &pointer).unwrap());
        assert!(!x.pointer_hits(main, main, true, &foreign).unwrap());
        // A release paired with a rejected press must not clear a real button.
        c.xtest_fake_input(xproto::BUTTON_PRESS_EVENT, 1, 0, 0, 0, 0, 0)
            .unwrap()
            .check()
            .unwrap();
        output.write(OutputEvent::Button(left, false)).unwrap();
        output.flush().unwrap();
        let down = || {
            c.query_pointer(root)
                .unwrap()
                .reply()
                .unwrap()
                .mask
                .contains(xproto::KeyButMask::BUTTON1)
        };
        assert!(down());
        c.xtest_fake_input(xproto::BUTTON_RELEASE_EVENT, 1, 0, 0, 0, 0, 0)
            .unwrap()
            .check()
            .unwrap();
        output.write(OutputEvent::Button(left, true)).unwrap();
        output.flush().unwrap();
        assert!(down());
        c.warp_pointer(0u32, root, 0, 0, 0, 0, 350, 350)
            .unwrap()
            .check()
            .unwrap();
        output.write(OutputEvent::Button(left, false)).unwrap();
        output.flush().unwrap();
        assert!(!down());
        c.map_window(menu).unwrap().check().unwrap();
        kind(b"_NET_WM_WINDOW_TYPE_POPUP_MENU");
        output
            .prepare(Target::Game { window: main }, OutputMode::MappedXbox)
            .unwrap();
        focus(child);
        assert!(output.verify_native_focus().is_err());
    }

    #[test]
    #[ignore = "requires a private Xvfb display"]
    fn fences_xtest_after_graphical_base_changes_but_allows_confirmed_ui_keyboard() {
        let (_server, display) = crate::tests::x11::start();
        let (connection, screen) = x11rb::connect(Some(&display)).unwrap();
        let root = connection.setup().roots[screen].root;
        let window = connection.generate_id().unwrap();
        connection
            .create_window(
                COPY_DEPTH_FROM_PARENT,
                window,
                root,
                0,
                0,
                400,
                300,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new().event_mask(EventMask::KEY_PRESS | EventMask::KEY_RELEASE),
            )
            .unwrap()
            .check()
            .unwrap();
        connection.map_window(window).unwrap().check().unwrap();
        connection
            .set_input_focus(InputFocus::PARENT, window, CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        let base = connection
            .intern_atom(false, b"GAMESCOPE_FOCUSED_WINDOW")
            .unwrap()
            .reply()
            .unwrap()
            .atom;
        let set_base = |window| {
            connection
                .change_property32(PropMode::REPLACE, root, base, AtomEnum::CARDINAL, &[window])
                .unwrap()
                .check()
                .unwrap()
        };

        let mut output = Output::new(Some(display));
        // The platform interns this name on ordinary X11 without setting the root property.
        output
            .prepare(Target::Game { window }, OutputMode::KeyboardMouse)
            .unwrap();
        set_base(window);
        output
            .prepare(Target::Game { window }, OutputMode::KeyboardMouse)
            .unwrap();
        set_base(window + 1);
        assert!(output
            .prepare(Target::Game { window }, OutputMode::KeyboardMouse)
            .is_err());
        set_base(window);
        output
            .prepare(Target::Game { window }, OutputMode::KeyboardMouse)
            .unwrap();
        assert!(output.verify_native_focus().is_err());
        assert!(output
            .prepare(Target::Game { window }, OutputMode::Gamepad)
            .is_err());
        assert!(output.watch_native().is_err());
        output
            .prepare(Target::Game { window }, OutputMode::MappedXbox)
            .unwrap();
        output.verify_native_focus().unwrap();
        output.watch_native().unwrap();
        let before_fallback = output.next_focus_check.unwrap() - FOCUS_RECHECK;
        connection
            .set_input_focus(InputFocus::NONE, 0u32, CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        assert_eq!(
            output.check_native_focus(before_fallback, false),
            Err(OutputLoss::FocusChanged),
        );
        connection
            .set_input_focus(InputFocus::PARENT, window, CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        output.watch_native().unwrap();
        let before_fallback = output.next_focus_check.unwrap() - FOCUS_RECHECK;
        set_base(window + 1);
        assert_eq!(
            output.check_native_focus(before_fallback, false),
            Err(OutputLoss::FocusChanged),
        );
        assert!(output.verify_native_focus().is_err());
        let down = OutputEvent::Button(OutputButton::Key(Key::Enter), true);
        output.write(down).unwrap();
        assert!(output.flush().is_err());
        while let Some(event) = connection.poll_for_event().unwrap() {
            assert!(!matches!(event, Event::KeyPress(_) | Event::KeyRelease(_)));
        }
        connection
            .delete_property(root, base)
            .unwrap()
            .check()
            .unwrap();
        output.fence().unwrap();
        assert!(output
            .prepare(Target::Game { window }, OutputMode::KeyboardMouse)
            .is_err());

        output
            .prepare(Target::Ui { window }, OutputMode::KeyboardMouse)
            .unwrap();
        output.verify_focus().unwrap();
        output.write(down).unwrap();
        output
            .write(OutputEvent::Button(OutputButton::Key(Key::Enter), false))
            .unwrap();
        output.flush().unwrap();
        connection.get_input_focus().unwrap().reply().unwrap();
        let received: Vec<_> = std::iter::from_fn(|| connection.poll_for_event().unwrap())
            .filter_map(|event| match event {
                Event::KeyPress(event) => Some((event.event, true)),
                Event::KeyRelease(event) => Some((event.event, false)),
                _ => None,
            })
            .collect();
        assert_eq!(received, [(window, true), (window, false)]);
        connection
            .set_input_focus(InputFocus::NONE, 0u32, CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        assert!(output.verify_focus().is_err());
    }
}
