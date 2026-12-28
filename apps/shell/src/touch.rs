use std::time::{Duration, Instant};
use wdeck_protocol::*;
use wdeck_ui::{
    keyboard::{Keyboard, Layout, PopupAction, TouchKeys},
    Action, Context,
};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Surface {
    #[default]
    Pad,
    Keyboard,
    Functions,
}

pub struct Bottom {
    seq: u64,
    contact: Option<Contact>,
    surface: Surface,
    selection: u64,
    keys: TouchKeys,
    layouts: [Layout; 2],
    lit: bool,
    target: BottomTarget,
}

#[derive(Default)]
struct BottomTarget {
    token: u64,
    restore: Option<Surface>,
    selection: u64,
}

impl Default for Bottom {
    fn default() -> Self {
        Self {
            seq: 0,
            contact: None,
            surface: Surface::default(),
            selection: 0,
            keys: TouchKeys::default(),
            layouts: [Layout::bottom(false), Layout::bottom(true)],
            lit: false,
            target: BottomTarget::default(),
        }
    }
}

enum Contact {
    Pad(Pad),
    Key,
    Wake,
}

#[derive(Clone, Copy)]
enum PadKind {
    Move,
    Mouse(u8),
    Scroll,
}

struct Pad {
    kind: PadKind,
    x: f32,
    y: f32,
    distance: f32,
    remainder: f32,
    began: Instant,
}
impl Bottom {
    fn emit(&self, c: &mut Context, event: Touch) {
        c.send(Command::Bottom {
            sequence: self.seq,
            event,
        });
    }
    fn start(&mut self, c: &mut Context) {
        self.seq = self.seq.saturating_add(1);
        self.emit(c, Touch::Contacts(1));
    }
    fn end(&mut self, c: &mut Context, release: bool) {
        let Some(contact) = self.contact.take() else {
            return;
        };
        self.keys.pressed = None;
        if let Contact::Pad(pad) = contact {
            match pad.kind {
                PadKind::Mouse(button) => self.mouse(c, button, false),
                PadKind::Move
                    if release
                        && pad.distance < 7.
                        && pad.began.elapsed() < Duration::from_millis(330) =>
                {
                    self.mouse(c, 1, true);
                    self.mouse(c, 1, false);
                }
                _ => {}
            }
        }
        self.emit(c, Touch::Contacts(0));
    }

    fn mouse(&self, c: &mut Context, button: u8, down: bool) {
        self.emit(c, Touch::Mouse { button, down });
    }

    fn tap(&mut self, c: &mut Context, event: Option<Touch>) {
        self.start(c);
        if let Some(event) = event {
            self.emit(c, event);
        }
        self.emit(c, Touch::Contacts(0));
    }

    fn target(&mut self, c: &mut Context, token: u64, show: bool) {
        let changed = self.target.token != token;
        let was_auto = self.target.restore.is_some();
        // Adjacent fields renew the grant within one automatic visit.
        // A user selection wins even if its override is still in flight.
        if self.target.token == 0 {
            self.target.selection = self.selection;
        }
        let overridden = self.target.selection != self.selection;
        let surface = if show && token != 0 && !overridden {
            if self.target.restore.is_none() {
                self.target.restore = Some(self.surface);
            }
            // A repeated notification for the same target keeps its current layer.
            if changed || self.surface == Surface::Pad {
                Surface::Keyboard
            } else {
                self.surface
            }
        } else {
            self.target
                .restore
                .take()
                .filter(|_| !overridden)
                .unwrap_or(self.surface)
        };
        if changed || self.surface != surface || was_auto != self.target.restore.is_some() {
            if !matches!(self.contact, Some(Contact::Wake)) {
                self.end(c, false);
            }
            self.keys = TouchKeys::default();
        }
        self.surface = surface;
        self.target.token = token;
    }

    fn select(&mut self, c: &mut Context, surface: Surface) {
        self.surface = surface;
        if self.target.token != 0 && self.target.selection == self.selection {
            c.send(Command::BottomOverride {
                token: self.target.token,
            });
        }
        self.selection = self.selection.wrapping_add(1);
        if c.status.keyboard_routing {
            c.send(Command::BottomSurface {
                keyboard: surface != Surface::Pad,
            });
        }
    }

    fn keyboard(&mut self, c: &mut Context, kind: &str, x: f32, y: f32) {
        if !self.lit || matches!(self.surface, Surface::Pad) {
            return;
        }
        let layer = usize::from(matches!(self.surface, Surface::Functions));
        let layout = &self.layouts[layer];
        match kind {
            "key-down" if self.contact.is_none() => {
                self.keys.down(layout, x, y);
                self.contact = Some(Contact::Key);
                self.start(c);
            }
            "key-move" if matches!(self.contact, Some(Contact::Key)) => {
                self.keys.moved(layout, x, y);
            }
            "key-up" if matches!(self.contact, Some(Contact::Key)) => {
                if let Some(chord) = self.keys.up(layout, x, y) {
                    if c.status.keyboard_routing {
                        let m = chord.modifiers;
                        self.emit(
                            c,
                            Touch::EditorKey {
                                token: self.target.token,
                                code: chord.key.into(),
                                ctrl: m.ctrl,
                                alt: m.alt,
                                shift: m.shift,
                            },
                        );
                    } else {
                        for (code, down) in chord.events() {
                            self.emit(
                                c,
                                Touch::Key {
                                    code: code.into(),
                                    down,
                                },
                            );
                        }
                    }
                }
                self.end(c, true);
            }
            "key-cancel" if matches!(self.contact, Some(Contact::Key)) => self.end(c, false),
            _ => {}
        }
    }

    fn touch(&mut self, c: &mut Context, kind: &str, x: f32, y: f32) {
        match kind {
            "wake" if self.contact.is_none() && !self.lit => {
                self.contact = Some(Contact::Wake);
                self.start(c);
            }
            "wake-end" if matches!(self.contact, Some(Contact::Wake)) => self.end(c, false),
            "key-down" | "key-move" | "key-up" | "key-cancel" => {
                self.keyboard(c, kind, x, y);
            }
            _ if self.lit && matches!(self.surface, Surface::Pad) => self.pad(c, kind, x, y),
            _ => {}
        }
    }

    fn pad(&mut self, c: &mut Context, kind: &str, x: f32, y: f32) {
        match kind {
            "pad" | "left" | "right" | "scroll" if self.contact.is_none() => {
                let kind = match kind {
                    "left" => PadKind::Mouse(1),
                    "right" => PadKind::Mouse(3),
                    "scroll" => PadKind::Scroll,
                    _ => PadKind::Move,
                };
                self.contact = Some(Contact::Pad(Pad {
                    kind,
                    x,
                    y,
                    distance: 0.,
                    remainder: 0.,
                    began: Instant::now(),
                }));
                self.start(c);
                if let PadKind::Mouse(button) = kind {
                    self.mouse(c, button, true);
                }
            }
            "move" => {
                if let Some(Contact::Pad(pad)) = &mut self.contact {
                    if let Some(event) = pad.moved(x, y) {
                        self.emit(c, event);
                    }
                }
            }
            "wheel" if self.contact.is_none() => {
                self.tap(c, Some(Touch::Scroll(x.signum() as i8, y.signum() as i8)));
            }
            "up" | "cancel" if matches!(self.contact, Some(Contact::Pad(_))) => {
                self.end(c, kind == "up");
            }
            _ => {}
        }
    }
}

impl Pad {
    fn moved(&mut self, x: f32, y: f32) -> Option<Touch> {
        let dx = x - self.x;
        let dy = y - self.y;
        self.x = x;
        self.y = y;
        let distance = dx.hypot(dy);
        self.distance += distance;
        match self.kind {
            PadKind::Move => {
                let speed = (1.25 + distance / 8.).clamp(1.25, 3.75);
                let (x, y) = ((dx * speed).round() as i16, (dy * speed).round() as i16);
                (x != 0 || y != 0).then_some(Touch::Move(x, y))
            }
            PadKind::Scroll => {
                self.remainder -= dy;
                let amount = (self.remainder / 17.).trunc().clamp(-6., 6.) as i8;
                self.remainder -= amount as f32 * 17.;
                (amount != 0).then_some(Touch::Scroll(0, amount))
            }
            PadKind::Mouse(_) => None,
        }
    }
}
impl wdeck_ui::Application for Bottom {
    fn handle(&mut self, c: &mut Context, event: Action) {
        match event {
            Action::Receive(Event::Activation { generation, .. }) => {
                // The session releases the previous generation before announcing this one.
                self.contact = None;
                self.seq = self.seq.max(generation.saturating_mul(1 << 24));
                self.keys = TouchKeys::default();
                self.target(c, 0, false);
            }
            Action::Receive(Event::BottomKeyboard { token, show, .. }) => {
                self.target(c, token, show);
            }
            Action::Receive(Event::Bottom { lit, .. }) => {
                self.lit = lit;
                if !lit {
                    if !matches!(self.contact, Some(Contact::Wake)) {
                        self.end(c, false);
                    }
                    self.keys = TouchKeys::default();
                }
            }
            Action::Custom(t)
                if self.lit
                    && matches!(
                        t.as_str(),
                        "Keyboard" | "Pad" | "Functions" | "ReleaseModifiers"
                    ) =>
            {
                self.end(c, false);
                self.keys = TouchKeys::default();
                match t.as_str() {
                    "Keyboard" => self.select(c, Surface::Keyboard),
                    "Pad" => self.select(c, Surface::Pad),
                    "Functions" => self.select(c, Surface::Functions),
                    _ => {}
                };
                self.tap(c, None);
            }
            Action::Resize | Action::WindowBlur if matches!(self.contact, Some(Contact::Key)) => {
                self.end(c, false);
                self.keys = TouchKeys::default();
            }
            Action::Touch(kind, x, y) => self.touch(c, &kind, x, y),
            _ => {}
        }
    }
    fn render(&mut self, c: &mut Context) {
        use wdeck_ui::slint::Model;
        let keyboard = !matches!(self.surface, Surface::Pad);
        let functions = matches!(self.surface, Surface::Functions);
        if keyboard && (c.w.get_functions() != functions || c.w.get_bottom_keys().row_count() == 0)
        {
            c.w.set_bottom_keys(wdeck_ui::model(self.layouts[usize::from(functions)].caps()));
        }
        c.w.set_keyboard(keyboard);
        c.w.set_functions(functions);
        c.w.set_bottom_key_down(self.keys.pressed.map_or(-1, |key| key as i32));
        c.w.set_bottom_shift(self.keys.modifiers.shift);
        c.w.set_bottom_ctrl(self.keys.modifiers.ctrl);
        c.w.set_bottom_alt(self.keys.modifiers.alt);
        c.w.set_awake(self.lit && !matches!(self.contact, Some(Contact::Wake)));
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum OverlayMode {
    #[default]
    Hidden,
    Live(u64),
    Backdrop {
        grant: Option<u64>,
    },
}

#[derive(Default)]
pub(super) struct Overlay {
    mode: OverlayMode,
    keys: Keyboard,
}

impl Overlay {
    fn present(&self, c: &Context) {
        let _ = c.w.get_keyboard_progress();
        self.keys.render(&c.w);
        c.w.set_main_keyboard(matches!(self.mode, OverlayMode::Live(_)));
        c.w.set_keyboard_backdrop(matches!(self.mode, OverlayMode::Backdrop { .. }));
        let _ = c.w.get_keyboard_progress();
    }

    fn hide(&mut self, c: &Context) {
        if self.mode == OverlayMode::Hidden {
            return;
        }
        self.mode = OverlayMode::Hidden;
        self.keys.reset();
        self.present(c);
    }

    fn suspend(&mut self, c: &Context) {
        if matches!(self.mode, OverlayMode::Live(_)) {
            self.mode = OverlayMode::Backdrop { grant: None };
            self.keys.reset();
            self.present(c);
        }
    }

    fn activate(&mut self, c: &mut Context, token: u64) {
        c.set_page(None);
        c.clear();
        self.mode = OverlayMode::Live(token);
        self.present(c);
    }

    fn open(&mut self, c: &mut Context, token: u64) {
        if token == 0 {
            self.hide(c);
        } else if !c.active && self.mode != OverlayMode::Live(token) {
            self.keys = Keyboard::default();
            if c.w.get_keyboard_progress() <= 0. {
                c.w.set_keyboard_top(false);
                let _ = c.w.get_keyboard_dock();
            }
            self.activate(c, token);
        }
    }

    fn restore(&mut self, c: &mut Context, token: u64) {
        if token == 0 {
            return;
        }
        match self.mode {
            OverlayMode::Backdrop { .. } if c.active => {
                self.mode = OverlayMode::Backdrop { grant: Some(token) };
            }
            OverlayMode::Backdrop { .. } => self.activate(c, token),
            OverlayMode::Live(current) if token == current => {}
            _ => c.send(Command::HideKeyboard { token }),
        }
    }

    pub(super) fn handle(&mut self, c: &mut Context, event: &Action) -> bool {
        match event {
            Action::Receive(Event::Activation { .. }) => {
                match self.mode {
                    OverlayMode::Backdrop { grant } if !c.active => {
                        if let Some(token) = grant {
                            self.activate(c, token);
                        } else {
                            c.set_page(None);
                            c.clear();
                        }
                    }
                    OverlayMode::Backdrop { .. } => {}
                    _ => self.hide(c),
                }
                return false;
            }
            Action::Receive(Event::KeyboardBackdrop) => {
                self.suspend(c);
                return true;
            }
            Action::Receive(Event::TouchKeyboard { token }) => {
                self.open(c, *token);
                return true;
            }
            Action::Receive(Event::RestoreKeyboard { token }) => {
                self.restore(c, *token);
                return true;
            }
            _ => {}
        }

        let OverlayMode::Live(token) = self.mode else {
            return false;
        };
        if c.active {
            return false;
        }
        let action = match event {
            Action::Touch(op, x, y) => self.keys.touch(op, *x, *y),
            Action::Receive(Event::KeyboardPad {
                token: source,
                nav,
                pressed,
            }) if *source == token => self.keys.pad(*nav, *pressed),
            Action::Receive(Event::KeyboardReset { token: source }) if *source == token => {
                self.keys.reset();
                None
            }
            Action::Resize => {
                self.keys.cancel_touch();
                None
            }
            Action::WindowBlur => {
                self.keys.reset();
                None
            }
            _ => return false,
        };
        match action {
            Some(PopupAction::Type(chord)) => {
                let m = chord.modifiers;
                c.send(Command::TypeKey {
                    token,
                    code: chord.key.into(),
                    ctrl: m.ctrl,
                    alt: m.alt,
                    shift: m.shift,
                });
            }
            Some(PopupAction::Move) => {
                self.keys.cancel_touch();
                c.w.set_keyboard_top(!c.w.get_keyboard_top());
            }
            Some(PopupAction::Hide) => {
                c.send(Command::HideKeyboard { token });
                self.hide(c);
                return true;
            }
            Some(PopupAction::Submit) | None => {}
        }
        self.keys.render(&c.w);
        true
    }
}
