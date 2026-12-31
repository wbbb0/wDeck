use crate::{LayerMode, WindowInfo, WindowKind};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs,
    os::fd::{AsRawFd, RawFd},
};
use x11rb::{
    atom_manager,
    connection::{Connection, EventAndSeqNumber, SequenceNumber},
    errors::ReplyError,
    protocol::{
        res,
        shape::{self, ConnectionExt as _},
        xproto::{
            Atom, AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ClipOrdering,
            ConfigureWindowAux, ConnectionExt as _, EventMask, GetPropertyReply,
            GetWindowAttributesReply, InputFocus, MapState, PropMode, Property as PropertyState,
            Rectangle, StackMode, Window, WindowClass,
        },
        ErrorKind, Event as XEvent,
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
    CURRENT_TIME,
};

const STEAM_CLIENT_APP_ID: u32 = 769;
const TITLE_WORDS: u32 = 1024;

atom_manager! {
    pub(crate) Atoms: AtomCookies {
        _NET_ACTIVE_WINDOW, _NET_CLIENT_LIST, _NET_SUPPORTING_WM_CHECK,
        _NET_WM_PID, _NET_WM_NAME, WM_CLASS, WM_NAME, WM_TRANSIENT_FOR, WM_PROTOCOLS, WM_DELETE_WINDOW,
        _NET_WM_WINDOW_TYPE, _NET_WM_WINDOW_TYPE_NORMAL, _NET_WM_WINDOW_TYPE_DIALOG,
        _NET_WM_WINDOW_TYPE_MENU, _NET_WM_WINDOW_TYPE_DROPDOWN_MENU, _NET_WM_WINDOW_TYPE_POPUP_MENU,
        _NET_WM_WINDOW_TYPE_TOOLTIP, _NET_WM_WINDOW_TYPE_COMBO, _NET_WM_WINDOW_TYPE_DND,
        _NET_WM_STATE, _NET_WM_STATE_MODAL, _WDECK_KEYBOARD_REGION, _WDECK_BANNER_REGION,
        STEAM_GAME, STEAM_OVERLAY, STEAM_INPUT_FOCUS, GAMESCOPE_EXTERNAL_OVERLAY, _NET_WM_WINDOW_OPACITY,
        GAMESCOPE_FOCUSED_WINDOW, GAMESCOPE_FOCUSED_APP_GFX, GAMESCOPE_FOCUSABLE_WINDOWS,
        GAMESCOPE_CURSOR_VISIBLE_FEEDBACK,
        GAMESCOPECTRL_BASELAYER_APPID, GAMESCOPECTRL_BASELAYER_WINDOW,
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ExpectedFocus {
    pub keyboard: Window,
    pub visibility_only: bool,
    base: Window,
    app_id: u32,
    layer: Option<Window>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct FocusSignature {
    pub keyboard: Option<Window>,
    base: Option<Window>,
    app_id: Option<u32>,
}

pub(super) enum WindowChange {
    None,
    Title,
    Inventory,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Property {
    kind: Atom,
    values: Vec<u32>,
}

struct Lease {
    original: Option<Property>,
    written: Property,
    // A missing STEAM_GAME can be filled in for the compositor alone.
    display_only: bool,
}

struct Layer {
    original_mapped: bool,
    mapped: bool,
    shape: Option<Vec<Rectangle>>,
    mode: LayerMode,
    band: Option<Rectangle>,
    banner_ticket: u64,
    base: Option<Window>,
}

pub(crate) struct Display {
    pub connection: RustConnection,
    pub root: Window,
    atoms: Atoms,
    gamescope: bool,
    pub(super) focus_control: crate::FocusControl,
    window_manager: bool,
    res_pid: bool,
    selected: BTreeMap<Window, u64>,
    next_lifetime: u64,
    deferred: VecDeque<EventAndSeqNumber>,
    windows: Option<Vec<WindowInfo>>,
    resend_windows: bool,
    leases: BTreeMap<(Window, Atom), Lease>,
    layers: BTreeMap<Window, Layer>,
}

impl Display {
    pub fn connect(display: Option<&str>) -> Result<Self, String> {
        let (connection, index) = x11rb::connect(display).map_err(xerror)?;
        Self::from_connection(connection, index)
    }
    fn from_connection(connection: RustConnection, index: usize) -> Result<Self, String> {
        let root = connection
            .setup()
            .roots
            .get(index)
            .ok_or("invalid X11 screen")?
            .root;
        let atoms = Atoms::new(&connection)
            .map_err(xerror)?
            .reply()
            .map_err(xerror)?;
        connection
            .change_window_attributes(
                root,
                &ChangeWindowAttributesAux::new().event_mask(
                    EventMask::SUBSTRUCTURE_NOTIFY
                        | EventMask::PROPERTY_CHANGE
                        | EventMask::FOCUS_CHANGE,
                ),
            )
            .map_err(xerror)?
            .check()
            .map_err(xerror)?;
        let res_pid = res::query_version(&connection, 1, 2)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some_and(|version| {
                version.server_major > 1 || version.server_major == 1 && version.server_minor >= 2
            });
        let mut display = Self {
            connection,
            root,
            atoms,
            gamescope: false,
            focus_control: crate::FocusControl::Shared,
            window_manager: false,
            res_pid,
            selected: BTreeMap::new(),
            next_lifetime: 0,
            deferred: VecDeque::new(),
            windows: None,
            resend_windows: false,
            leases: BTreeMap::new(),
            layers: BTreeMap::new(),
        };
        display.refresh_backend();
        Ok(display)
    }

    pub fn fd(&self) -> RawFd {
        self.connection.stream().as_raw_fd()
    }

    fn refresh_backend(&mut self) {
        let atoms = &self.atoms;
        if !self.gamescope {
            self.gamescope = [
                atoms.GAMESCOPE_FOCUSABLE_WINDOWS,
                atoms.GAMESCOPE_FOCUSED_WINDOW,
                atoms.GAMESCOPE_FOCUSED_APP_GFX,
            ]
            .into_iter()
            .any(|atom| {
                self.property(self.root, atom)
                    .is_ok_and(|property| property.is_some())
            });
        }
        self.window_manager = self
            .word(self.root, atoms._NET_SUPPORTING_WM_CHECK)
            .is_some_and(|window| {
                self.word(window, atoms._NET_SUPPORTING_WM_CHECK) == Some(window)
            });
    }

    pub fn client_activation(&self, event: &ClientMessageEvent) -> bool {
        self.gamescope
            && self.focus_control == crate::FocusControl::SessionOwner
            && event.type_ == self.atoms._NET_ACTIVE_WINDOW
            && event.format == 32
            && event.data.as_data32()[0] == 1
            && event.window > 1
    }

    pub fn activation(
        &self,
        actual: FocusSignature,
        generation: u64,
        window: Window,
    ) -> Option<crate::Activation> {
        let base = actual.base.filter(|&id| id > 1 && id != window)?;
        let app_id = actual.app_id.filter(|&id| id != 0)?;
        if self.temporary_id(base) == Some(app_id) {
            return None;
        }
        // The keyboard may briefly sit on the root while the popup retires.
        // Its absence never satisfies matches_focus or grants input.
        if let Some(keyboard) = actual.keyboard {
            if keyboard != base
                && keyboard != window
                && !popup::verified(&self.connection, &self.atoms, base, keyboard)
            {
                return None;
            }
        }
        Some(crate::Activation {
            generation,
            base,
            app_id,
            window,
        })
    }

    pub fn property_interest(
        &mut self,
        window: Window,
        atom: Atom,
        state: PropertyState,
    ) -> (WindowChange, bool) {
        let a = &self.atoms;
        if window == self.root {
            let identifies_gamescope = [
                a.GAMESCOPE_FOCUSABLE_WINDOWS,
                a.GAMESCOPE_FOCUSED_WINDOW,
                a.GAMESCOPE_FOCUSED_APP_GFX,
            ]
            .contains(&atom);
            let new_backend = !self.gamescope
                && identifies_gamescope
                && state == PropertyState::NEW_VALUE
                && self
                    .property(window, atom)
                    .is_ok_and(|property| property.is_some());
            self.gamescope |= new_backend;
            // Gamescope may republish the focusable list on every switch. Actual
            // inventory membership is determined by _NET_CLIENT_LIST or QueryTree.
            let config = [a._NET_SUPPORTING_WM_CHECK, a._NET_CLIENT_LIST].contains(&atom);
            let focus = [
                a._NET_ACTIVE_WINDOW,
                a.GAMESCOPE_FOCUSED_WINDOW,
                a.GAMESCOPE_FOCUSED_APP_GFX,
            ]
            .contains(&atom);
            let change = if config {
                WindowChange::Inventory
            } else {
                WindowChange::None
            };
            (change, focus || new_backend)
        } else if atom == a._WDECK_KEYBOARD_REGION || atom == a._WDECK_BANNER_REGION {
            // A geometry update never grants a surface permission by itself.
            if let Some(layer) = self.layers.get(&window).filter(|l| {
                if atom == a._WDECK_KEYBOARD_REGION {
                    l.mode == LayerMode::Keyboard
                } else {
                    l.banner_ticket != 0
                        && matches!(l.mode, LayerMode::Passthrough | LayerMode::Keyboard)
                }
            }) {
                let result = if atom == a._WDECK_KEYBOARD_REGION {
                    self.shape_layer(window, layer.mode)
                } else {
                    self.apply_shape(window, layer.mode, layer.band)
                };
                if let Err(error) = result {
                    eprintln!("wDeck overlay region: {error}");
                }
            }
            (WindowChange::None, false)
        } else if [a._NET_WM_NAME, a.WM_NAME].contains(&atom) {
            (WindowChange::Title, false)
        } else if [
            a._NET_WM_PID,
            a.WM_CLASS,
            a.WM_TRANSIENT_FOR,
            a._NET_WM_WINDOW_TYPE,
            a._NET_WM_STATE,
            a.STEAM_GAME,
            a.WM_PROTOCOLS,
            a.STEAM_OVERLAY,
            a.GAMESCOPE_EXTERNAL_OVERLAY,
        ]
        .contains(&atom)
        {
            (WindowChange::Inventory, false)
        } else {
            (WindowChange::None, false)
        }
    }

    pub fn force_scan(&mut self) {
        self.resend_windows = true;
    }

    pub(super) fn inventory_fence(&self) -> Result<SequenceNumber, String> {
        let cookie = self.connection.get_input_focus().map_err(xerror)?;
        let sequence = cookie.sequence_number();
        cookie.reply().map_err(xerror)?;
        Ok(sequence)
    }

    pub(super) fn next_event(&mut self) -> Result<Option<EventAndSeqNumber>, String> {
        match self.deferred.pop_front() {
            Some(event) => Ok(Some(event)),
            None => self
                .connection
                .poll_for_event_with_sequence()
                .map_err(xerror),
        }
    }

    pub(super) fn retirement(event: &XEvent) -> Option<Window> {
        match event {
            XEvent::UnmapNotify(e) if e.response_type & 0x80 == 0 => Some(e.window),
            XEvent::DestroyNotify(e) if e.response_type & 0x80 == 0 => Some(e.window),
            XEvent::ReparentNotify(e) if e.response_type & 0x80 == 0 => Some(e.window),
            _ => None,
        }
    }

    pub(super) fn retire(&mut self, window: Window) {
        self.selected.remove(&window);
    }

    pub fn forget(&mut self, window: Window) {
        self.layers.remove(&window);
        self.leases.retain(|(candidate, _), _| *candidate != window);
    }

    pub fn scan(&mut self) -> Result<Option<Vec<WindowInfo>>, String> {
        self.refresh_backend();
        let mut clients = self
            .property(self.root, self.atoms._NET_CLIENT_LIST)?
            .map(|list| {
                list.values
                    .into_iter()
                    .chain(self.layers.keys().copied())
                    .collect::<BTreeSet<_>>()
            });
        let mut windows = BTreeMap::new();
        // EWMH omits override-redirect menus and can list reparented clients.
        // Reuse attributes only within this scan, never across XID lifetimes.
        for child in self
            .connection
            .query_tree(self.root)
            .map_err(xerror)?
            .reply()
            .map_err(xerror)?
            .children
        {
            let client = clients.as_mut().is_none_or(|ids| ids.remove(&child));
            if let Ok(attrs) = self.attributes(child) {
                if client || attrs.override_redirect {
                    windows.insert(child, attrs);
                }
            }
        }
        for window in clients.into_iter().flatten() {
            if let Ok(attrs) = self.attributes(window) {
                windows.insert(window, attrs);
            }
        }
        self.selected
            .retain(|window, _| windows.contains_key(window));
        let observed: Vec<_> = windows
            .into_iter()
            .filter_map(|(window, attrs)| {
                if attrs.class != WindowClass::INPUT_OUTPUT {
                    return None;
                }
                if !self.selected.contains_key(&window) {
                    let select = self.connection.change_window_attributes(
                        window,
                        &ChangeWindowAttributesAux::new().event_mask(
                            EventMask::STRUCTURE_NOTIFY
                                | EventMask::PROPERTY_CHANGE
                                | EventMask::FOCUS_CHANGE,
                        ),
                    );
                    if !select.is_ok_and(|cookie| cookie.check().is_ok()) {
                        return None;
                    }
                    self.next_lifetime = self.next_lifetime.checked_add(1)?;
                    self.selected.insert(window, self.next_lifetime);
                }
                self.window_info(window, attrs).ok()
            })
            .collect();
        if !std::mem::take(&mut self.resend_windows) && self.windows.as_ref() == Some(&observed) {
            return Ok(None);
        }
        self.windows = Some(observed.clone());
        Ok(Some(observed))
    }

    /// Refresh display labels in the last inventory. Unknown windows and changes
    /// in title presence need a fresh inventory because they can change selection.
    pub(super) fn refresh_titles(
        &mut self,
        titles: BTreeSet<Window>,
    ) -> Result<Option<Vec<WindowInfo>>, String> {
        if self.resend_windows {
            return Err("X11 window inventory refresh is pending".into());
        }
        let windows = self
            .windows
            .as_mut()
            .ok_or("missing X11 window inventory")?;
        let mut changes = Vec::new();
        for window in titles {
            let index = windows
                .binary_search_by_key(&window, |info| info.window)
                .map_err(|_| "window is missing from the X11 inventory")?;
            let [title, alternate] = [self.atoms._NET_WM_NAME, self.atoms.WM_NAME].map(|atom| {
                self.connection
                    .get_property(false, window, atom, AtomEnum::ANY, 0, TITLE_WORDS)
            });
            let title = Self::title(
                title.map_err(xerror)?.reply().map_err(xerror)?,
                alternate
                    .map_err(xerror)
                    .and_then(|cookie| cookie.reply().map_err(xerror)),
            )?;
            let previous = &windows[index].title;
            if previous.is_empty() != title.is_empty() {
                return Err("X11 window title presence changed".into());
            }
            if *previous != title {
                changes.push((index, title));
            }
        }
        if changes.is_empty() {
            return Ok(None);
        }
        for (index, title) in changes {
            windows[index].title = title;
        }
        Ok(Some(windows.clone()))
    }

    fn window_info(
        &self,
        window: Window,
        attrs: GetWindowAttributesReply,
    ) -> Result<WindowInfo, String> {
        let a = &self.atoms;
        let requests = [
            (a.WM_CLASS, 1024),
            (a._NET_WM_NAME, TITLE_WORDS),
            (a.WM_NAME, TITLE_WORDS),
            (a._NET_WM_PID, 1),
            (a.STEAM_GAME, 1),
            (a.WM_TRANSIENT_FOR, 1),
            (a.WM_PROTOCOLS, 4096),
            (a.STEAM_OVERLAY, 1),
            (a.GAMESCOPE_EXTERNAL_OVERLAY, 1),
            (a._NET_WM_WINDOW_TYPE, 32),
            (a._NET_WM_STATE, 128),
        ]
        .map(|(atom, limit)| {
            self.connection
                .get_property(false, window, atom, AtomEnum::ANY, 0, limit)
        });
        let local = self.local_pid(window);
        let [class, title, alternate, pid, app_id, transient_for, protocols, overlay, external, kind, state] =
            requests.map(|request| {
                request
                    .map_err(xerror)
                    .and_then(|cookie| cookie.reply().map_err(xerror))
            });
        let class = Self::text(class?)
            .rsplit('\0')
            .find(|segment| !segment.is_empty())
            .unwrap_or_default()
            .to_owned();
        let title = Self::title(title?, alternate)?;
        let (pid, pid_verified) = Self::merge_pid(Self::read_word(pid?), local);
        let (app_id, transient_for, overlay, external, kind, state) =
            (app_id?, transient_for?, overlay?, external?, kind?, state?);
        let supports_delete = Self::declares_delete(protocols?, a.WM_DELETE_WINDOW);
        // EWMH §5.6 gives a managed non-transient window a default type.
        // Keep the fallback distinct from an explicitly declared main window.
        let implicit_normal = attrs.class == WindowClass::INPUT_OUTPUT
            && !attrs.override_redirect
            && supports_delete
            && Self::property_absent(&kind)
            && Self::property_absent(&transient_for)
            && Self::allows_implicit_window(
                &app_id,
                &state,
                &overlay,
                &external,
                a._NET_WM_STATE_MODAL,
            );
        Ok(WindowInfo {
            window,
            lifetime: self.selected.get(&window).copied().unwrap_or_default(),
            pid,
            pid_verified,
            class,
            title,
            // A temporary compositor ID is not evidence of task ownership.
            // This also applies to the smaller focus verification snapshot.
            app_id: if self
                .temporary_id(window)
                .is_some_and(|id| Self::optional_cardinal(&app_id) == Some(id))
            {
                0
            } else {
                Self::read_word(app_id).unwrap_or(0)
            },
            transient_for: Self::read_word(transient_for).filter(|&parent| parent != 0),
            kind: if implicit_normal {
                WindowKind::ImplicitNormal
            } else {
                Self::classify(a, kind)
            },
            override_redirect: attrs.override_redirect,
            modal: state
                .value32()
                .is_some_and(|mut values| values.any(|v| v == a._NET_WM_STATE_MODAL)),
            mapped: attrs.map_state == MapState::VIEWABLE,
            supports_delete,
            start_time: process_start(pid),
            overlay: self.layers.contains_key(&window)
                || Self::read_word(overlay).unwrap_or(0) != 0
                || Self::read_word(external).unwrap_or(0) != 0,
        })
    }

    fn property_absent(reply: &GetPropertyReply) -> bool {
        reply.type_ == AtomEnum::NONE.into()
            && reply.format == 0
            && reply.bytes_after == 0
            && reply.value_len == 0
            && reply.value.is_empty()
    }

    fn optional_cardinal(reply: &GetPropertyReply) -> Option<u32> {
        if Self::property_absent(reply) {
            return Some(0);
        }
        (reply.type_ == AtomEnum::CARDINAL.into()
            && reply.bytes_after == 0
            && reply.value_len == 1)
            .then_some(())?;
        reply.value32()?.next()
    }

    fn allows_implicit_window(
        app_id: &GetPropertyReply,
        state: &GetPropertyReply,
        overlay: &GetPropertyReply,
        external: &GetPropertyReply,
        modal: Atom,
    ) -> bool {
        Self::optional_cardinal(app_id).is_some_and(|id| id != STEAM_CLIENT_APP_ID)
            && Self::optional_cardinal(overlay) == Some(0)
            && Self::optional_cardinal(external) == Some(0)
            && (Self::property_absent(state)
                || (state.type_ == AtomEnum::ATOM.into()
                    && state.bytes_after == 0
                    && state
                        .value32()
                        .is_some_and(|mut v| !v.any(|atom| atom == modal))))
    }

    fn classify(a: &Atoms, reply: GetPropertyReply) -> WindowKind {
        let Some(values) = reply.value32() else {
            return WindowKind::Unknown;
        };
        // EWMH orders preferred types first. Skip types unknown to this backend.
        for value in values {
            if value == a._NET_WM_WINDOW_TYPE_NORMAL {
                return WindowKind::Normal;
            }
            if value == a._NET_WM_WINDOW_TYPE_DIALOG {
                return WindowKind::Dialog;
            }
            if [
                a._NET_WM_WINDOW_TYPE_MENU,
                a._NET_WM_WINDOW_TYPE_DROPDOWN_MENU,
                a._NET_WM_WINDOW_TYPE_POPUP_MENU,
                a._NET_WM_WINDOW_TYPE_COMBO,
            ]
            .contains(&value)
            {
                return WindowKind::Menu;
            }
            if [a._NET_WM_WINDOW_TYPE_TOOLTIP, a._NET_WM_WINDOW_TYPE_DND].contains(&value) {
                return WindowKind::Tooltip;
            }
        }
        if reply.value_len == 0 {
            WindowKind::Unknown
        } else {
            WindowKind::Other
        }
    }

    fn pid(&self, window: Window) -> (u32, bool) {
        let announced = self.word(window, self.atoms._NET_WM_PID);
        Self::merge_pid(announced, self.local_pid(window))
    }

    fn local_pid(&self, window: Window) -> Option<u32> {
        self.res_pid
            .then(|| popup::local_pid(&self.connection, window))
            .flatten()
    }

    fn merge_pid(announced: Option<u32>, local: Option<u32>) -> (u32, bool) {
        match (announced.filter(|&pid| pid != 0), local) {
            (Some(announced), Some(local)) if announced != local => (announced, false),
            (_, Some(local)) => (local, true),
            (announced, None) => (announced.unwrap_or(0), false),
        }
    }

    fn supports_delete(&self, window: Window) -> bool {
        self.connection
            .get_property(
                false,
                window,
                self.atoms.WM_PROTOCOLS,
                AtomEnum::ATOM,
                0,
                4096,
            )
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some_and(|reply| Self::declares_delete(reply, self.atoms.WM_DELETE_WINDOW))
    }

    fn declares_delete(reply: GetPropertyReply, delete: Atom) -> bool {
        reply.type_ == AtomEnum::ATOM.into()
            && reply.bytes_after == 0
            && reply
                .value32()
                .is_some_and(|mut atoms| atoms.any(|atom| atom == delete))
    }

    pub fn focus_windows(&self, expected: ExpectedFocus) -> Result<Vec<WindowInfo>, String> {
        let mut result =
            vec![self.window_info(expected.base, self.ensure_window(expected.base, true)?)?];
        if let Some(layer) = expected.layer {
            result.push(self.window_info(layer, self.ensure_window(layer, true)?)?);
        }
        if self.focus_control == crate::FocusControl::SessionOwner {
            let inventory = self
                .windows
                .as_ref()
                .filter(|_| !self.resend_windows)
                .ok_or("missing current X11 inventory")?;
            result.extend(
                inventory
                    .iter()
                    .filter(|w| {
                        w.mapped && w.window != expected.base && Some(w.window) != expected.layer
                    })
                    .cloned(),
            );
        }
        Ok(result)
    }

    pub fn close(
        &mut self,
        window: Window,
        lifetime: u64,
        pid: u32,
        start_time: u64,
    ) -> Result<(), String> {
        self.close_checked(window, lifetime, pid, start_time, || true)
    }

    pub(super) fn close_checked(
        &mut self,
        window: Window,
        lifetime: u64,
        pid: u32,
        start_time: u64,
        authorize: impl FnOnce() -> bool,
    ) -> Result<(), String> {
        let cached = self
            .windows
            .as_ref()
            .and_then(|windows| windows.iter().find(|info| info.window == window))
            .filter(|info| {
                lifetime != 0
                    && self.selected.get(&window) == Some(&lifetime)
                    && info.lifetime == lifetime
                    && info.mapped
                    && info.supports_delete
                    && pid != 0
                    && info.pid == pid
                    && info.start_time == Some(start_time)
                    && process_start(pid) == Some(start_time)
            })
            .ok_or_else(|| format!("window {window} no longer matches its recorded process"))?;
        let verified = cached.pid_verified;
        // The PID lookup on disk stays outside the grab. X replies below
        // fence pending retirements before the checked send to this XID.
        self.with_server_grab(|display| {
            let (current, proven) = display.pid(window);
            if current != pid || (verified && !proven) || !display.supports_delete(window) {
                return Err(format!(
                    "window {window} no longer accepts WM_DELETE_WINDOW"
                ));
            }
            display.check_lifetime(window)?;
            if !authorize() {
                return Err("window close authorization expired".into());
            }
            let event = ClientMessageEvent::new(
                32,
                window,
                display.atoms.WM_PROTOCOLS,
                [display.atoms.WM_DELETE_WINDOW, CURRENT_TIME, 0, 0, 0],
            );
            display
                .connection
                .send_event(false, window, EventMask::NO_EVENT, event)
                .map_err(xerror)?
                .check()
                .map_err(xerror)
        })
    }

    // Keep unrelated events in order for the actor. Do not scan windows,
    // invoke normal event handlers or drain an unbounded backlog under grab.
    fn check_lifetime(&mut self, window: Window) -> Result<(), String> {
        while self.deferred.len() < crate::actor::X11_EVENT_BATCH {
            let Some(event) = self
                .connection
                .poll_for_event_with_sequence()
                .map_err(xerror)?
            else {
                return if self
                    .deferred
                    .iter()
                    .any(|(event, _)| Self::retirement(event) == Some(window))
                {
                    Err("window was retired before close".into())
                } else {
                    Ok(())
                };
            };
            self.deferred.push_back(event);
        }
        Err("pending X11 events prevent window identification".into())
    }

    pub fn focus(&mut self, window: Window, app_id: u32) -> Result<ExpectedFocus, String> {
        self.ensure_window(window, true)?;
        if self.gamescope {
            let app_id = self.steam_identity(window, app_id)?;
            self.focus_base(window, app_id)?;
            Ok(ExpectedFocus {
                keyboard: window,
                visibility_only: false,
                base: window,
                app_id,
                layer: None,
            })
        } else {
            self.focus_native(window, true)?;
            Ok(ExpectedFocus {
                keyboard: window,
                visibility_only: false,
                base: window,
                app_id: 0,
                layer: None,
            })
        }
    }

    fn steam_identity(&mut self, window: Window, requested: u32) -> Result<u32, String> {
        let atom = self.atoms.STEAM_GAME;
        let property = self.property(window, atom)?;
        let existing = property
            .as_ref()
            .and_then(|p| p.values.first())
            .copied()
            .unwrap_or(0);
        if requested == 0
            && property.is_none()
            && self.focus_control == crate::FocusControl::SessionOwner
        {
            return self.borrow_display_id(window);
        }
        if requested != 0 && self.temporary_id(window) == Some(existing) {
            // A process census may have identified the real task since Map.
            self.with_server_grab(|display| display.write_leased(window, atom, &[requested]))?;
            self.leases
                .get_mut(&(window, atom))
                .expect("temporary ID lease")
                .display_only = false;
            return Ok(requested);
        }
        match (requested, existing) {
            (0, _) => Ok(existing),
            (requested, 0) => {
                self.write_leased(window, self.atoms.STEAM_GAME, &[requested])?;
                Ok(requested)
            }
            (requested, existing) if requested == existing => Ok(existing),
            (_, existing) => Err(format!(
                "window {window} already belongs to Gamescope app {existing}"
            )),
        }
    }

    fn temporary_id(&self, window: Window) -> Option<u32> {
        let lease = self.leases.get(&(window, self.atoms.STEAM_GAME))?;
        lease.display_only.then(|| lease.written.values[0])
    }

    fn borrow_display_id(&mut self, window: Window) -> Result<u32, String> {
        let windows = self.windows.as_deref().unwrap_or_default();
        let live = self.window_info(window, self.ensure_window(window, true)?)?;
        let eligible = |w: &WindowInfo| {
            w.verified_main_window() && w.supports_delete && !w.title.is_empty() && w.app_id == 0
        };
        if !eligible(&live)
            || !windows.iter().any(|w| {
                w.window == window
                    && w.pid == live.pid
                    && w.start_time == live.start_time
                    && eligible(w)
            })
        {
            return Err(format!("unverified external window {window}"));
        }
        // Keep clear of wDeck's roles, managed task IDs and Steam shortcuts.
        // Reuse the lease table instead of retaining a second ID registry.
        let used: BTreeSet<_> = windows
            .iter()
            .map(|w| w.app_id)
            .chain(
                self.leases
                    .iter()
                    .filter(|((_, atom), _)| *atom == self.atoms.STEAM_GAME)
                    .flat_map(|(_, lease)| lease.written.values.iter().copied()),
            )
            .collect();
        let id = (0x4000_0000..0x8000_0000)
            .find(|id| !used.contains(id))
            .ok_or("no free display ID")?;
        let atom = self.atoms.STEAM_GAME;
        self.with_server_grab(|display| {
            if display.pid(window) != (live.pid, true) || display.property(window, atom)?.is_some()
            {
                return Err("external window identity changed".into());
            }
            display.write_leased(window, atom, &[id])?;
            display
                .leases
                .get_mut(&(window, atom))
                .expect("new display ID lease")
                .display_only = true;
            Ok(id)
        })
    }

    // X11 has no conditional property write. Serialize only the final X
    // requests, never the process lookup, inventory scan or focus wait.
    fn with_server_grab<T>(
        &mut self,
        change: impl FnOnce(&mut Self) -> Result<T, String>,
    ) -> Result<T, String> {
        self.connection
            .grab_server()
            .map_err(xerror)?
            .ignore_error();
        let result = change(self);
        self.connection
            .ungrab_server()
            .map_err(xerror)?
            .check()
            .map_err(xerror)?;
        result
    }

    pub(super) fn retire_display_id(&mut self, window: Window) {
        if self.temporary_id(window).is_some() {
            let atom = self.atoms.STEAM_GAME;
            let _ = self.with_server_grab(|display| display.restore_lease(window, atom));
            // A destroyed client or an outside writer ends our lease too.
            self.leases.remove(&(window, atom));
        }
    }

    fn focus_base(&mut self, window: Window, app_id: u32) -> Result<(), String> {
        if self.focus_control == crate::FocusControl::Shared {
            self.check_lease(self.root, self.atoms.GAMESCOPECTRL_BASELAYER_WINDOW)?;
            self.check_lease(self.root, self.atoms.GAMESCOPECTRL_BASELAYER_APPID)?;
        }
        if app_id != 0 {
            self.write_leased(
                self.root,
                self.atoms.GAMESCOPECTRL_BASELAYER_APPID,
                &[app_id],
            )?;
        }
        self.write_leased(
            self.root,
            self.atoms.GAMESCOPECTRL_BASELAYER_WINDOW,
            &[window],
        )
    }

    fn focus_native(&self, window: Window, raise: bool) -> Result<(), String> {
        if self.window_manager {
            let event = ClientMessageEvent::new(
                32,
                window,
                self.atoms._NET_ACTIVE_WINDOW,
                [2, CURRENT_TIME, 0, 0, 0],
            );
            self.connection
                .send_event(
                    false,
                    self.root,
                    EventMask::SUBSTRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_REDIRECT,
                    event,
                )
                .map_err(xerror)?
                .check()
                .map_err(xerror)
        } else {
            if raise {
                self.raise(window)?;
            }
            self.connection
                .set_input_focus(InputFocus::PARENT, window, CURRENT_TIME)
                .map_err(xerror)?
                .check()
                .map_err(xerror)
        }
    }

    pub fn layer(
        &mut self,
        window: Window,
        base: Window,
        app_id: u32,
        mode: LayerMode,
    ) -> Result<ExpectedFocus, String> {
        if window == base {
            return Err("overlay and base windows must be distinct".into());
        }
        let attrs = self.ensure_window(window, false)?;
        let initial = attrs.map_state != MapState::UNMAPPED;
        self.layers.entry(window).or_insert(Layer {
            original_mapped: initial,
            mapped: initial,
            shape: None,
            mode: LayerMode::Hidden,
            band: None,
            banner_ticket: 0,
            base: None,
        });
        let expected = if mode == LayerMode::Active {
            window
        } else {
            base
        };
        let mapped = mode != LayerMode::Hidden;
        let same_base = self.layers[&window].base == Some(base);
        // Changing the interactive surface of a mapped overlay must not
        // temporarily restore the game's keyboard. Revalidate the live XID
        // and all leases even if we can retain its input focus throughout.
        let keep_input = mode == LayerMode::Active
            && initial
            && self.layers[&window].base.is_some()
            && self.layers[&window].shape.is_none()
            && self.keyboard_focus()? == Some(window)
            && (!self.gamescope || self.word(window, self.atoms.STEAM_INPUT_FOCUS) == Some(1));
        let restore_native = !self.gamescope
            && mode == LayerMode::Hidden
            && same_base
            && self.keyboard_focus()? == Some(window);
        if !mapped {
            self.layers
                .get_mut(&window)
                .expect("known overlay")
                .banner_ticket = 0;
            if self.gamescope {
                // Gamescope stops watching properties on UnmapNotify, but may
                // still use the cached inputFocusMode and overlay commit.
                // Keep our overlay mapped, fully transparent and non-interactive.
                self.write_leased(window, self.atoms.STEAM_INPUT_FOCUS, &[0])?;
                self.write_leased(window, self.atoms._NET_WM_WINDOW_OPACITY, &[0])?;
                self.shape_layer(window, LayerMode::Hidden)?;
                self.restore_lease(window, self.atoms.STEAM_GAME)?;
            } else {
                self.map_layer(window, false)?;
                self.shape_layer(window, LayerMode::Hidden)?;
            }
        }
        self.ensure_window(base, true)?;
        let app_id = if self.gamescope {
            if mode == LayerMode::Active {
                let app_id = self.steam_identity(base, app_id)?;
                self.focus_base(base, app_id)?;
                app_id
            } else {
                self.word(base, self.atoms.STEAM_GAME)
                    .filter(|&id| id != 0)
                    .unwrap_or(app_id)
            }
        } else {
            0
        };
        let pass_from_overlay = if matches!(mode, LayerMode::Passthrough | LayerMode::Keyboard) {
            let actual = self.focus_signature()?;
            let owns_keyboard = same_base && actual.keyboard == Some(window);
            let owns_base = !self.gamescope
                || actual.base == Some(base) && (app_id == 0 || actual.app_id == Some(app_id));
            if !owns_base || (!owns_keyboard && actual.keyboard != Some(base)) {
                return Err("passive overlay's base is no longer focused".into());
            }
            owns_keyboard
        } else {
            false
        };
        if mapped {
            // Core XTest buttons follow the pointer independently of Gamescope's focus.
            self.shape_layer(window, mode)?;
        }
        if self.gamescope {
            if mapped {
                if !keep_input {
                    self.write_leased(window, self.atoms.STEAM_INPUT_FOCUS, &[0])?;
                }
                self.write_leased(window, self.atoms.STEAM_OVERLAY, &[1])?;
                self.write_leased(window, self.atoms.GAMESCOPE_EXTERNAL_OVERLAY, &[0])?;
                self.write_leased(window, self.atoms._NET_WM_WINDOW_OPACITY, &[u32::MAX])?;
                if app_id != 0 {
                    self.write_leased(window, self.atoms.STEAM_GAME, &[app_id])?;
                }
                if !keep_input {
                    self.map_layer(window, true)?;
                }
                if mode == LayerMode::Active {
                    self.write_leased(window, self.atoms.STEAM_INPUT_FOCUS, &[1])?;
                } else if mode == LayerMode::Keyboard || self.layers[&window].banner_ticket != 0 {
                    self.write_leased(window, self.atoms.STEAM_INPUT_FOCUS, &[2])?;
                }
            }
        } else {
            if keep_input && !same_base {
                // LT and task replacement change the underlay independently of
                // keyboard focus. Move it directly below the retained host.
                self.connection
                    .configure_window(
                        base,
                        &ConfigureWindowAux::new()
                            .sibling(window)
                            .stack_mode(StackMode::BELOW),
                    )
                    .map_err(xerror)?
                    .check()
                    .map_err(xerror)?;
            } else if mapped && !keep_input {
                if mode == LayerMode::Active && !same_base {
                    self.raise(base)?;
                }
                self.map_layer(window, true)?;
                self.raise(window)?;
            }
            if (mode == LayerMode::Active && !keep_input)
                || (pass_from_overlay && self.keyboard_focus()? == Some(window))
                || (restore_native && self.keyboard_focus()?.is_none())
            {
                self.focus_native(expected, false)?;
            }
        }
        if mapped {
            self.layers.get_mut(&window).expect("known overlay").base = Some(base);
        }
        Ok(ExpectedFocus {
            keyboard: expected,
            // Releasing an active sidebar to the keyboard changes keyboard
            // focus back to the base. Do not report intermediate compositor
            // states from this handoff as unrelated external focus changes.
            visibility_only: mode != LayerMode::Active && !pass_from_overlay,
            base,
            app_id,
            layer: mapped.then_some(window),
        })
    }

    // Use the rendered half-open vertical band, in physical client pixels.
    // X11 retains the implicit grab on the original recipient across drags.
    fn keyboard_region(&self, window: Window) -> Result<Rectangle, String> {
        let geometry = self.connection.get_geometry(window).map_err(xerror)?;
        let reply = self
            .connection
            .get_property(
                false,
                window,
                self.atoms._WDECK_KEYBOARD_REGION,
                AtomEnum::CARDINAL,
                0,
                2,
            )
            .map_err(xerror)?
            .reply()
            .map_err(xerror)?;
        let size = geometry.reply().map_err(xerror)?;
        let mut words = reply.value32().ok_or("missing keyboard geometry")?;
        let (Some(top), Some(end)) = (words.next(), words.next()) else {
            return Err("incomplete keyboard geometry".into());
        };
        if reply.bytes_after != 0
            || top > end
            || end > u32::from(size.height)
            || top > i16::MAX as u32
            || end - top >= u32::from(size.height)
        {
            return Err("invalid keyboard geometry".into());
        }
        Ok(Rectangle {
            x: 0,
            y: top as i16,
            width: size.width,
            height: (end - top) as u16,
        })
    }

    pub(super) fn banner_input(&mut self, window: Window, ticket: u64) -> Result<(), String> {
        let Some(layer) = self.layers.get_mut(&window) else {
            return Ok(());
        };
        let mode = layer.mode;
        if !matches!(mode, LayerMode::Passthrough | LayerMode::Keyboard) {
            layer.banner_ticket = 0;
            return Ok(());
        }
        let changed = (layer.banner_ticket == 0) != (ticket == 0);
        layer.banner_ticket = ticket;
        // A malformed new keyboard report must not block revocation of
        // the banner. Leave the last accepted keyboard region untouched.
        let band = layer.band;
        self.apply_shape(window, mode, band)?;
        if self.gamescope && changed && mode == LayerMode::Passthrough {
            // As with the main keyboard, preserve key focus on the base.
            self.write_leased(
                window,
                self.atoms.STEAM_INPUT_FOCUS,
                &[if ticket == 0 { 0 } else { 2 }],
            )?;
        }
        Ok(())
    }

    fn banner_region(&self, window: Window, ticket: u64) -> Option<Rectangle> {
        let geometry = self.connection.get_geometry(window).ok()?;
        let reply = self
            .connection
            .get_property(
                false,
                window,
                self.atoms._WDECK_BANNER_REGION,
                AtomEnum::CARDINAL,
                0,
                6,
            )
            .ok()?
            .reply()
            .ok()?;
        let size = geometry.reply().ok()?;
        if reply.bytes_after != 0 || reply.value_len != 6 {
            return None;
        }
        let mut words = reply.value32()?;
        let painted = u64::from(words.next()?) | u64::from(words.next()?) << 32;
        let (left, top, right, bottom) =
            (words.next()?, words.next()?, words.next()?, words.next()?);
        if painted != ticket
            || left >= right
            || top >= bottom
            || right > u32::from(size.width)
            || bottom > u32::from(size.height) / 3
            || left < u32::from(size.width) / 4
        {
            return None;
        }
        Some(Rectangle {
            x: left.try_into().ok()?,
            y: top.try_into().ok()?,
            width: (right - left) as u16,
            height: (bottom - top) as u16,
        })
    }

    fn shape_layer(&mut self, window: Window, mode: LayerMode) -> Result<(), String> {
        let keyboard = mode == LayerMode::Keyboard;
        let band = keyboard
            .then(|| self.keyboard_region(window))
            .transpose()?
            .filter(|r| r.height != 0);
        self.apply_shape(window, mode, band)
    }

    fn apply_shape(
        &mut self,
        window: Window,
        mode: LayerMode,
        band: Option<Rectangle>,
    ) -> Result<(), String> {
        let ticket = self.layers[&window].banner_ticket;
        let banner = (ticket != 0 && matches!(mode, LayerMode::Passthrough | LayerMode::Keyboard))
            .then(|| self.banner_region(window, ticket))
            .flatten();
        let layer = self.layers.get_mut(&window).expect("known overlay");
        let restricted = mode == LayerMode::Keyboard
            || mode == LayerMode::Passthrough
            || self.gamescope && mode == LayerMode::Hidden;
        if !restricted && layer.shape.is_none() {
            layer.mode = mode;
            return Ok(());
        }
        let original = if restricted && layer.shape.is_none() {
            Some(
                self.connection
                    .shape_get_rectangles(window, shape::SK::INPUT)
                    .map_err(xerror)?
                    .reply()
                    .map_err(xerror)?
                    .rectangles,
            )
        } else {
            None
        };
        let both;
        let rectangles = if restricted {
            match (band, banner) {
                (Some(a), Some(b)) => {
                    both = [a, b];
                    &both[..]
                }
                (None, _) => banner.as_slice(),
                _ => band.as_slice(),
            }
        } else {
            layer.shape.as_deref().expect("original input region")
        };
        self.connection
            .shape_rectangles(
                shape::SO::SET,
                shape::SK::INPUT,
                ClipOrdering::UNSORTED,
                window,
                0,
                0,
                rectangles,
            )
            .map_err(xerror)?
            .check()
            .map_err(xerror)?;
        // Commit the cached policy only after X11 accepted the change.
        layer.mode = mode;
        layer.band = band;
        if !restricted || original.is_some() {
            layer.shape = original;
        }
        Ok(())
    }

    fn map_layer(&mut self, window: Window, mapped: bool) -> Result<(), String> {
        if mapped {
            self.connection.map_window(window)
        } else {
            self.connection.unmap_window(window)
        }
        .map_err(xerror)?
        .check()
        .map_err(xerror)?;
        self.layers.get_mut(&window).expect("known overlay").mapped = mapped;
        Ok(())
    }

    fn raise(&self, window: Window) -> Result<(), String> {
        self.connection
            .configure_window(
                window,
                &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
            )
            .map_err(xerror)?
            .check()
            .map_err(xerror)
    }

    fn ensure_window(
        &self,
        window: Window,
        mapped: bool,
    ) -> Result<GetWindowAttributesReply, String> {
        if window <= 1 || window == self.root {
            return Err("expected a window on the main display".into());
        }
        let attrs = self.attributes(window)?;
        if attrs.class != WindowClass::INPUT_OUTPUT
            || mapped && attrs.map_state != MapState::VIEWABLE
        {
            return Err(format!("window {window} cannot receive main display focus"));
        }
        Ok(attrs)
    }

    fn attributes(&self, window: Window) -> Result<GetWindowAttributesReply, String> {
        let attributes = self
            .connection
            .get_window_attributes(window)
            .map_err(xerror)?
            .reply();
        match attributes {
            Ok(attributes) => Ok(attributes),
            Err(ReplyError::X11Error(error)) if error.error_kind == ErrorKind::Window => {
                Err(format!("window {window} no longer exists"))
            }
            Err(error) => Err(xerror(error)),
        }
    }

    pub fn keyboard_focus(&self) -> Result<Option<Window>, String> {
        let focus = self
            .connection
            .get_input_focus()
            .map_err(xerror)?
            .reply()
            .map_err(xerror)?
            .focus;
        if focus <= 1 || focus == self.root {
            return Ok(None);
        }
        let mut child = focus;
        for _ in 0..32 {
            if self.selected.contains_key(&child) || self.layers.contains_key(&child) {
                return Ok(Some(child));
            }
            let reply = self.connection.query_tree(child).map_err(xerror)?.reply();
            let parent = match reply {
                Ok(tree) => tree.parent,
                Err(ReplyError::X11Error(error)) if error.error_kind == ErrorKind::Window => {
                    return Ok(None);
                }
                Err(error) => return Err(xerror(error)),
            };
            if parent == self.root {
                return Ok(Some(child));
            }
            if parent <= 1 {
                break;
            }
            child = parent;
        }
        Ok(Some(focus))
    }

    pub fn focus_signature(&self) -> Result<FocusSignature, String> {
        let keyboard = self.keyboard_focus()?;
        let (base, app_id) = if self.gamescope {
            (
                self.word(self.root, self.atoms.GAMESCOPE_FOCUSED_WINDOW),
                self.word(self.root, self.atoms.GAMESCOPE_FOCUSED_APP_GFX),
            )
        } else {
            (None, None)
        };
        Ok(FocusSignature {
            keyboard,
            base,
            app_id,
        })
    }

    pub fn in_menu(&self, actual: FocusSignature, expected: ExpectedFocus) -> bool {
        if expected.layer.is_some()
            || expected.keyboard != expected.base
            || !self.gamescope
            || actual.base != Some(expected.base)
            || actual.app_id != Some(expected.app_id)
            || expected.app_id == 0
        {
            return false;
        }
        actual
            .keyboard
            .is_some_and(|menu| popup::verified(&self.connection, &self.atoms, expected.base, menu))
    }

    pub fn matches_focus(&self, actual: FocusSignature, expected: ExpectedFocus) -> bool {
        actual.keyboard == Some(expected.keyboard)
            && (!self.gamescope
                || actual.base == Some(expected.base)
                    && (expected.app_id == 0 || actual.app_id == Some(expected.app_id)))
    }

    fn title(
        preferred: GetPropertyReply,
        alternate: Result<GetPropertyReply, String>,
    ) -> Result<String, String> {
        let title = Self::text(preferred);
        if title.is_empty() {
            Ok(Self::text(alternate?))
        } else {
            Ok(title)
        }
    }

    fn text(reply: GetPropertyReply) -> String {
        if reply.format != 8 {
            return String::new();
        }
        String::from_utf8_lossy(&reply.value).into_owned()
    }

    fn read_word(reply: GetPropertyReply) -> Option<u32> {
        reply.value32()?.next()
    }

    fn property(&self, window: Window, atom: Atom) -> Result<Option<Property>, String> {
        let reply = self
            .connection
            .get_property(false, window, atom, AtomEnum::ANY, 0, 4096)
            .map_err(xerror)?
            .reply()
            .map_err(xerror)?;
        if reply.type_ == 0 {
            return Ok(None);
        }
        let values = reply
            .value32()
            .ok_or("X11 property has unexpected format")?
            .collect();
        if reply.bytes_after != 0 {
            return Err("X11 property exceeds the supported size".into());
        }
        Ok(Some(Property {
            kind: reply.type_,
            values,
        }))
    }

    fn word(&self, window: Window, atom: Atom) -> Option<u32> {
        self.property(window, atom)
            .ok()
            .flatten()?
            .values
            .first()
            .copied()
    }

    fn write_leased(&mut self, window: Window, atom: Atom, values: &[u32]) -> Result<(), String> {
        let current = self.property(window, atom)?;
        let kind = AtomEnum::CARDINAL.into();
        let written = Property {
            kind,
            values: values.to_vec(),
        };
        if let Some(lease) = self.leases.get(&(window, atom)) {
            if current.as_ref() != Some(&lease.written) {
                // Steam may publish a new Gamescope preference list when it
                // raises a prompt. In our own session only, re-acquire these
                // two root controls and preserve the latest outside values
                // for teardown. Never override client window properties.
                if self.focus_control != crate::FocusControl::SessionOwner
                    || window != self.root
                    || ![
                        self.atoms.GAMESCOPECTRL_BASELAYER_APPID,
                        self.atoms.GAMESCOPECTRL_BASELAYER_WINDOW,
                    ]
                    .contains(&atom)
                {
                    return Err("another X11 client changed a managed window property".into());
                }
                self.leases.remove(&(window, atom));
            }
        }
        if current.as_ref() == Some(&written) {
            return Ok(());
        }
        self.connection
            .change_property32(PropMode::REPLACE, window, atom, kind, values)
            .map_err(xerror)?
            .check()
            .map_err(xerror)?;
        self.leases
            .entry((window, atom))
            .and_modify(|lease| lease.written = written.clone())
            .or_insert(Lease {
                original: current,
                written,
                display_only: false,
            });
        Ok(())
    }

    fn check_lease(&self, window: Window, atom: Atom) -> Result<(), String> {
        if let Some(lease) = self.leases.get(&(window, atom)) {
            if self.property(window, atom)?.as_ref() != Some(&lease.written) {
                return Err("another X11 client changed a managed window property".into());
            }
        }
        Ok(())
    }

    fn restore_lease(&mut self, window: Window, atom: Atom) -> Result<(), String> {
        self.check_lease(window, atom)?;
        if let Some(lease) = self.leases.get(&(window, atom)) {
            match &lease.original {
                Some(original) => self.connection.change_property32(
                    PropMode::REPLACE,
                    window,
                    atom,
                    original.kind,
                    &original.values,
                ),
                None => self.connection.delete_property(window, atom),
            }
            .map_err(xerror)?
            .check()
            .map_err(xerror)?;
            self.leases.remove(&(window, atom));
        }
        Ok(())
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        for (window, layer) in std::mem::take(&mut self.layers) {
            let Ok(attrs) = self.attributes(window) else {
                continue;
            };
            if let Some(shape) = layer.shape {
                let _ = self.connection.shape_rectangles(
                    shape::SO::SET,
                    shape::SK::INPUT,
                    ClipOrdering::UNSORTED,
                    window,
                    0,
                    0,
                    &shape,
                );
            }
            let mapped = attrs.map_state != MapState::UNMAPPED;
            if mapped == layer.mapped && mapped != layer.original_mapped {
                let _ = if layer.original_mapped {
                    self.connection.map_window(window)
                } else {
                    self.connection.unmap_window(window)
                };
            }
        }
        // Wait for the last restore too. Flushing the final write and
        // disconnecting can leave the property on a surviving client.
        for (window, atom) in self.leases.keys().copied().collect::<Vec<_>>() {
            if atom == self.atoms.STEAM_GAME && self.temporary_id(window).is_some() {
                self.retire_display_id(window);
            } else {
                let _ = self.restore_lease(window, atom);
            }
        }
        let _ = self.connection.flush();
    }
}

fn process_start(pid: u32) -> Option<u64> {
    if pid == 0 {
        return None;
    }
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // `comm` can contain spaces and right parentheses. Fields after its closing delimiter are fixed.
    stat.rsplit_once(')')?
        .1
        .split_ascii_whitespace()
        .nth(19)?
        .parse()
        .ok()
}

fn xerror(error: impl std::fmt::Display) -> String {
    format!("main X11 display: {error}")
}

#[cfg(test)]
mod scan_test;

#[cfg(test)]
mod implicit_window_tests {
    use super::*;

    fn property(kind: AtomEnum, words: &[u32]) -> GetPropertyReply {
        GetPropertyReply {
            format: if kind == AtomEnum::NONE { 0 } else { 32 },
            sequence: 0,
            length: words.len() as u32,
            type_: kind.into(),
            bytes_after: 0,
            value_len: words.len() as u32,
            value: words.iter().flat_map(|n| n.to_ne_bytes()).collect(),
        }
    }

    #[test]
    fn implicit_window_requires_strictly_absent_type_and_unambiguous_hints() {
        let missing = property(AtomEnum::NONE, &[]);
        let zero = property(AtomEnum::CARDINAL, &[0]);
        let empty = property(AtomEnum::ATOM, &[]);
        let proprietary_type = property(AtomEnum::ATOM, &[402]);
        let mut truncated = property(AtomEnum::CARDINAL, &[0]);
        truncated.bytes_after = 4;
        assert!(Display::property_absent(&missing));
        for reply in [&zero, &empty, &proprietary_type, &truncated] {
            assert!(!Display::property_absent(reply));
        }

        let modal = 404;
        assert!(Display::allows_implicit_window(
            &missing, &missing, &missing, &missing, modal
        ));
        assert!(Display::allows_implicit_window(
            &zero, &empty, &zero, &zero, modal
        ));
        let steam = property(AtomEnum::CARDINAL, &[STEAM_CLIENT_APP_ID]);
        let active_overlay = property(AtomEnum::CARDINAL, &[1]);
        let modal_state = property(AtomEnum::ATOM, &[modal]);
        for (app, state, overlay, external) in [
            (&steam, &missing, &missing, &missing),
            (&empty, &missing, &missing, &missing),
            (&missing, &modal_state, &missing, &missing),
            (&missing, &zero, &missing, &missing),
            (&missing, &missing, &active_overlay, &missing),
            (&missing, &missing, &missing, &active_overlay),
            (&missing, &missing, &truncated, &missing),
            (&missing, &missing, &missing, &empty),
        ] {
            assert!(!Display::allows_implicit_window(
                app, state, overlay, external, modal
            ));
        }
    }
}

pub mod capture;
mod hover;
pub(crate) use hover::Hover;
pub mod popup;
