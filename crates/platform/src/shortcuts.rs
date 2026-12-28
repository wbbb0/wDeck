use crate::{Shortcut, SidebarShortcut};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::{Duration, Instant};
use x11rb::{
    connection::Connection,
    protocol::{
        xproto::{
            AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, GrabMode, ModMask, PropMode,
            PropertyNotifyEvent, WindowClass,
        },
        Event,
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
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

// X server timestamps need not share the local monotonic epoch. One
// PropertyNotify on an unmapped private window bounds the conversion without
// polling, touching the root window, waiting for a reply or stealing focus.
#[derive(Default)]
pub(crate) struct SidebarClock {
    window: Option<u32>,
    pending: VecDeque<Probe>,
}

struct Probe {
    generation: u64,
    gesture: u64,
    event_ms: u32,
    sent: Instant,
}

impl Probe {
    fn finish(self, server_ms: u32, received: Instant) -> Option<SidebarShortcut> {
        let elapsed = server_ms.wrapping_sub(self.event_ms);
        if elapsed > 700 || received.checked_duration_since(self.sent)? > Duration::from_millis(700)
        {
            return None;
        }
        // Both timestamps have millisecond precision. Reject ambiguous
        // intervals in Session against the actual banner history.
        let earliest = self
            .sent
            .checked_sub(Duration::from_millis(u64::from(elapsed) + 1))?;
        let latest = received
            .checked_sub(Duration::from_millis(u64::from(elapsed.saturating_sub(1))))?
            .min(self.sent);
        (earliest <= latest).then_some(SidebarShortcut {
            generation: self.generation,
            gesture: self.gesture,
            event_ms: self.event_ms,
            earliest,
            latest,
        })
    }
}

impl SidebarClock {
    pub fn start(
        &mut self,
        connection: &RustConnection,
        root: u32,
        generation: u64,
        event_ms: u32,
    ) -> Result<(), String> {
        let window = if let Some(window) = self.window {
            window
        } else {
            let window = connection.generate_id().map_err(string)?;
            let _ = connection
                .create_window(
                    0,
                    window,
                    root,
                    0,
                    0,
                    1,
                    1,
                    0,
                    WindowClass::INPUT_ONLY,
                    0,
                    &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
                )
                .map_err(string)?;
            self.window = Some(window);
            window
        };
        let sent = Instant::now();
        let gesture = connection
            .change_property8(
                PropMode::REPLACE,
                window,
                AtomEnum::WM_NAME,
                AtomEnum::STRING,
                &[],
            )
            .map_err(string)?
            .sequence_number();
        connection.flush().map_err(string)?;
        if self.pending.len() == 8 {
            self.pending.pop_front();
        }
        self.pending.push_back(Probe {
            generation,
            gesture,
            event_ms,
            sent,
        });
        Ok(())
    }

    pub fn finish(&mut self, event: &PropertyNotifyEvent) -> Option<SidebarShortcut> {
        if Some(event.window) != self.window
            || event.atom != u32::from(AtomEnum::WM_NAME)
            || event.response_type & 0x80 != 0
        {
            return None;
        }
        let index = self
            .pending
            .iter()
            .position(|probe| probe.gesture as u16 == event.sequence)?;
        self.pending
            .remove(index)?
            .finish(event.time, Instant::now())
    }
}

fn string(error: impl std::fmt::Display) -> String {
    error.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_clock_wraps_but_old_or_future_shortcuts_cannot_reenter() {
        let sent = Instant::now();
        let probe = |event_ms| Probe {
            generation: 7,
            gesture: 21,
            event_ms,
            sent,
        };
        let received = sent + Duration::from_millis(1);
        let press = probe(u32::MAX - 2).finish(2, received).unwrap();
        assert_eq!(press.earliest, sent - Duration::from_millis(6));
        assert_eq!(press.latest, sent - Duration::from_millis(3));
        assert!(probe(3).finish(2, received).is_none());
        assert!(probe(9).finish(710, received).is_none());
        assert!(probe(9).finish(10, sent + Duration::from_secs(1)).is_none());
    }
}
