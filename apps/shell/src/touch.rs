mod keyboard;

use keyboard::{Keyboard, Layout};
use std::time::{Duration, Instant};
use wdeck_protocol::*;
use wdeck_ui::{Action, Context};

#[derive(Default)]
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
    keys: Keyboard,
    layouts: [Layout; 2],
    lit: bool,
}

impl Default for Bottom {
    fn default() -> Self {
        Self {
            seq: 0,
            contact: None,
            surface: Surface::default(),
            keys: Keyboard::default(),
            layouts: [Layout::new(false), Layout::new(true)],
            lit: false,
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
                self.keys = Keyboard::default();
            }
            Action::Receive(Event::Bottom { lit, .. }) => {
                self.lit = lit;
                if !lit {
                    if !matches!(self.contact, Some(Contact::Wake)) {
                        self.end(c, false);
                    }
                    self.keys = Keyboard::default();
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
                self.keys = Keyboard::default();
                self.surface = match t.as_str() {
                    "Keyboard" => Surface::Keyboard,
                    "Pad" => Surface::Pad,
                    "Functions" => Surface::Functions,
                    _ => {
                        self.tap(c, None);
                        return;
                    }
                };
                self.tap(c, None);
            }
            Action::Resize if matches!(self.contact, Some(Contact::Key)) => self.end(c, false),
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

/// Reuse the lower display's layout and hit testing, but never its contact
/// sequence or power gate. The session grants this surface one focus token.
#[derive(Default)]
pub(super) struct Overlay {
    token: u64,
    keys: Keyboard,
    layout: Option<Layout>,
}
impl Overlay {
    fn reset(&mut self, c: &mut Context, token: u64) {
        *self = Self {
            token,
            ..Self::default()
        };
        c.w.set_main_keyboard(token != 0);
        c.w.set_keyboard_top(false);
        if token != 0 {
            c.set_page(None);
            c.clear();
            self.select(c, false);
        }
    }
    fn select(&mut self, c: &mut Context, functions: bool) {
        self.keys.pressed = None;

        let layout = Layout::new(functions);
        c.w.set_bottom_keys(wdeck_ui::model(layout.caps()));
        self.layout = Some(layout);
        c.w.set_functions(functions);
    }
    pub(super) fn handle(&mut self, c: &mut Context, event: &Action) -> bool {
        match event {
            Action::Receive(Event::Activation { .. }) => {
                self.reset(c, 0);
                return false;
            }
            Action::Receive(Event::TouchKeyboard { token }) if !c.active => self.reset(c, *token),
            _ if self.token == 0 => return false,
            Action::Custom(s) => match s.as_str() {
                "HideKeyboard" => c.send(Command::HideKeyboard { token: self.token }),
                "Functions" | "Keyboard" => self.select(c, s == "Functions"),
                "ReleaseModifiers" => self.keys = Keyboard::default(),
                _ => return false,
            },
            Action::Touch(op, x, y) => {
                let Some(layout) = &self.layout else {
                    return true;
                };
                match op.as_str() {
                    "key-down" => self.keys.down(layout, *x, *y),
                    "key-move" => self.keys.moved(layout, *x, *y),
                    "key-cancel" => self.keys.pressed = None,
                    "key-up" => {
                        if let Some(chord) = self.keys.up(layout, *x, *y) {
                            let m = chord.modifiers;
                            c.send(Command::TypeKey {
                                token: self.token,
                                code: chord.key.into(),
                                ctrl: m.ctrl,
                                alt: m.alt,
                                shift: m.shift,
                            });
                        }
                    }
                    _ => {}
                }
            }
            _ => return false,
        }
        c.w.set_bottom_key_down(self.keys.pressed.map_or(-1, |key| key as i32));
        c.w.set_bottom_shift(self.keys.modifiers.shift);
        c.w.set_bottom_ctrl(self.keys.modifiers.ctrl);
        c.w.set_bottom_alt(self.keys.modifiers.alt);
        true
    }
}
