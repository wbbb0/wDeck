use crate::Shortcut;
use std::collections::{BTreeMap, BTreeSet};
use x11rb::{
    connection::Connection,
    protocol::{
        xproto::{ConnectionExt as _, GrabMode, ModMask},
        Event,
    },
    rust_connection::RustConnection,
};

const SHIFT: u16 = 1;
const LOCK: u16 = 2;
const CONTROL: u16 = 4;
const MOD1: u16 = 8;
const MODIFIERS: u16 = 0x00ff;

#[derive(Default)]
pub(crate) struct Shortcuts {
    bindings: BTreeMap<(u8, u16), Shortcut>,
    pressed: BTreeSet<u8>,
    release: Option<(u8, u32)>,
}

impl Shortcuts {
    pub fn install(&mut self, connection: &RustConnection, root: u32) -> Vec<String> {
        for &(code, modifiers) in self.bindings.keys() {
            if let Ok(cookie) = connection.ungrab_key(code, root, ModMask::from(modifiers)) {
                let _ = cookie.check();
            }
        }
        self.bindings.clear();
        self.pressed.clear();
        self.release = None;
        self.load(connection, root)
            .unwrap_or_else(|error| vec![format!("X11 keyboard shortcuts: {error}")])
    }

    fn load(&mut self, connection: &RustConnection, root: u32) -> Result<Vec<String>, String> {
        let setup = connection.setup();
        let min = setup.min_keycode;
        let keyboard = connection
            .get_keyboard_mapping(min, setup.max_keycode - min + 1)
            .map_err(string)?
            .reply()
            .map_err(string)?;
        let width = usize::from(keyboard.keysyms_per_keycode);
        if width == 0 {
            return Err("keyboard has no keysym map".into());
        }
        let keycode = |symbol| {
            keyboard
                .keysyms
                .chunks_exact(width)
                .position(|levels| levels.contains(&symbol))
                .map(|index| min + index as u8)
        };
        let modifiers = connection
            .get_modifier_mapping()
            .map_err(string)?
            .reply()
            .map_err(string)?;
        let per_modifier = usize::from(modifiers.keycodes_per_modifier());
        let mut alt = MOD1;
        let mut locks = LOCK;
        if per_modifier > 0 {
            for (index, keys) in modifiers.keycodes.chunks_exact(per_modifier).enumerate() {
                if keys.contains(&keycode(0xffe9).unwrap_or(0xff)) {
                    alt = 1 << index;
                }
                for symbol in [0xff7f, 0xff14] {
                    // Num Lock and Scroll Lock.
                    if keycode(symbol).is_some_and(|code| keys.contains(&code)) {
                        locks |= 1 << index;
                    }
                }
            }
        }
        locks &= !(CONTROL | alt | SHIFT);
        let commands = [
            (u32::from(b'q'), CONTROL | alt, Shortcut::Quick),
            (0xff09, alt, Shortcut::Switcher),
            (u32::from(b'h'), CONTROL | alt, Shortcut::Home),
            (0xff51, CONTROL | alt, Shortcut::Previous),
        ];
        let mut errors = Vec::new();
        for (symbol, modifier, shortcut) in commands {
            let Some(code) = keycode(symbol) else {
                errors.push(format!("No X11 keycode for {shortcut:?}"));
                continue;
            };
            let mut attempted = locks;
            let mut acquired = Vec::new();
            loop {
                let mask = modifier | attempted;
                let result = connection
                    .grab_key(
                        false,
                        root,
                        ModMask::from(mask),
                        code,
                        GrabMode::ASYNC,
                        GrabMode::ASYNC,
                    )
                    .map_err(string)
                    .and_then(|cookie| cookie.check().map_err(string));
                match result {
                    Ok(()) => acquired.push(mask),
                    Err(error) => {
                        for mask in acquired.drain(..) {
                            if let Ok(cookie) =
                                connection.ungrab_key(code, root, ModMask::from(mask))
                            {
                                let _ = cookie.check();
                            }
                        }
                        errors.push(format!(
                            "Could not grab {shortcut:?} on the main X11 display: {error}"
                        ));
                        break;
                    }
                }
                if attempted == 0 {
                    break;
                }
                attempted = (attempted - 1) & locks;
            }
            for mask in acquired {
                self.bindings.insert((code, mask), shortcut);
            }
        }
        Ok(errors)
    }

    pub fn event(&mut self, event: &Event) -> Option<Shortcut> {
        match event {
            Event::KeyPress(event) => {
                let shortcut = self
                    .bindings
                    .get(&(event.detail, u16::from(event.state) & MODIFIERS))
                    .copied()?;
                let repeated = !self.pressed.insert(event.detail)
                    || self.release == Some((event.detail, event.time));
                (!repeated).then_some(shortcut)
            }
            Event::KeyRelease(event) => {
                self.pressed.remove(&event.detail);
                self.release = Some((event.detail, event.time));
                None
            }
            _ => None,
        }
    }
}

fn string(error: impl std::fmt::Display) -> String {
    error.to_string()
}
