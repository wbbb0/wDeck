use std::time::{Duration, Instant};
use wdeck_protocol::*;
use wdeck_ui::{keyboard::CODES, Action, Context};
#[derive(Default)]
pub struct Bottom {
    seq: u64,
    hold: Option<Contact>,
    keyboard: bool,
    functions: bool,
    pressed: Vec<String>,
    fingers: bool,
    sleeping: bool,
    ready: bool,
}
struct Contact {
    kind: String,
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
        if self.fingers {
            self.end(c);
        }
        self.seq = self.seq.saturating_add(1);
        self.fingers = true;
        self.emit(c, Touch::Contacts(1));
    }
    fn end(&mut self, c: &mut Context) {
        if !self.fingers {
            return;
        }
        for key in self.pressed.iter().rev() {
            self.emit(
                c,
                Touch::Key {
                    code: key.clone(),
                    down: false,
                },
            );
        }
        self.pressed.clear();
        self.emit(c, Touch::Contacts(0));
        self.fingers = false;
    }
    fn key(&mut self, c: &mut Context, n: usize, down: bool) {
        if !down {
            self.end(c);
            return;
        }
        let Some(&code) = CODES.get(n) else {
            return;
        };
        let function;
        let code = if self.functions && n < 12 {
            function = format!("f{}", n + 1);
            function.as_str()
        } else if self.functions && (12..20).contains(&n) {
            [
                "home",
                "end",
                "page_up",
                "page_down",
                "insert",
                "delete",
                "menu",
                "backspace",
            ][n - 12]
        } else {
            code
        };
        self.start(c);
        match n {
            36 => c.keyboard.shifted = !c.keyboard.shifted,
            49 => c.keyboard.ctrl = !c.keyboard.ctrl,
            50 => c.keyboard.alt = !c.keyboard.alt,
            _ => {
                for (on, key) in [
                    (c.keyboard.ctrl, "control"),
                    (c.keyboard.alt, "alt"),
                    (c.keyboard.shifted, "shift"),
                    (true, code),
                ] {
                    if on {
                        self.emit(
                            c,
                            Touch::Key {
                                code: key.into(),
                                down: true,
                            },
                        );
                        self.pressed.push(key.into());
                    }
                }
                c.keyboard.ctrl = false;
                c.keyboard.alt = false;
                c.keyboard.shifted = false;
            }
        }
        c.keyboard.show(&c.w, true);
    }
    fn touch(&mut self, c: &mut Context, kind: &str, x: f32, y: f32) {
        match kind {
            "pad" | "left" | "right" | "scroll" | "wake" => {
                self.start(c);
                self.hold = Some(Contact {
                    kind: kind.into(),
                    x,
                    y,
                    distance: 0.,
                    remainder: 0.,
                    began: Instant::now(),
                });
                if matches!(kind, "left" | "right") {
                    self.emit(
                        c,
                        Touch::Mouse {
                            button: if kind == "left" { 1 } else { 3 },
                            down: true,
                        },
                    );
                }
            }
            "move" => {
                let Some(t) = &mut self.hold else {
                    return;
                };
                let dx = x - t.x;
                let dy = y - t.y;
                t.x = x;
                t.y = y;
                t.distance += dx.hypot(dy);
                if t.kind == "pad" {
                    let speed = (1.25 + dx.hypot(dy) / 8.).clamp(1.25, 3.75);
                    let (x, y) = ((dx * speed).round() as i16, (dy * speed).round() as i16);
                    if x != 0 || y != 0 {
                        self.emit(c, Touch::Move(x, y));
                    }
                } else if t.kind == "scroll" {
                    t.remainder -= dy;
                    let amount = (t.remainder / 17.).trunc().clamp(-6., 6.) as i8;
                    t.remainder -= amount as f32 * 17.;
                    if amount != 0 {
                        self.emit(c, Touch::Scroll(0, amount));
                    }
                }
            }
            "wheel" => {
                self.start(c);
                self.emit(c, Touch::Scroll(x.signum() as i8, y.signum() as i8));
                self.end(c);
            }
            "up" | "cancel" => {
                if let Some(t) = self.hold.take() {
                    if matches!(t.kind.as_str(), "left" | "right") {
                        self.emit(
                            c,
                            Touch::Mouse {
                                button: if t.kind == "left" { 1 } else { 3 },
                                down: false,
                            },
                        );
                    } else if t.kind == "pad"
                        && kind == "up"
                        && t.distance < 7.
                        && t.began.elapsed() < Duration::from_millis(330)
                    {
                        self.emit(
                            c,
                            Touch::Mouse {
                                button: 1,
                                down: true,
                            },
                        );
                        self.emit(
                            c,
                            Touch::Mouse {
                                button: 1,
                                down: false,
                            },
                        );
                    }
                }
                self.end(c);
                if self.sleeping && self.ready {
                    self.sleeping = false;
                    c.w.set_awake(true);
                }
            }
            _ => {}
        }
    }
}
impl wdeck_ui::Application for Bottom {
    fn handle(&mut self, c: &mut Context, event: Action) {
        match event {
            Action::Receive(Event::Activation { generation, .. }) => {
                self.fingers = false;
                self.pressed.clear();
                self.hold = None;
                self.seq = self.seq.max(generation.saturating_mul(1 << 24));
                c.keyboard = Default::default();
                c.keyboard.show(&c.w, true);
            }
            Action::Receive(Event::Bottom { lit, .. }) => {
                self.ready = lit;
                self.sleeping = !lit || self.fingers;
                c.w.set_awake(!self.sleeping);
            }
            Action::Custom(t) if matches!(t.as_str(), "Keyboard" | "Pad" | "Functions") => {
                self.start(c);
                self.end(c);
                self.keyboard = t != "Pad";
                self.functions = t == "Functions";
                c.keyboard = Default::default();
                c.keyboard.show(&c.w, true);
            }
            Action::Key(i, down) => self.key(c, i, down),
            Action::Touch(kind, x, y) => self.touch(c, &kind, x, y),
            _ => {}
        }
    }
    fn render(&mut self, c: &mut Context) {
        c.w.set_keyboard(self.keyboard);
        c.w.set_functions(self.functions);
        if self.functions {
            use wdeck_ui::slint::Model;
            let mut labels: Vec<String> = c.w.get_keys().iter().map(|s| s.to_string()).collect();
            if labels.len() >= 20 {
                for (i, s) in labels[..12].iter_mut().enumerate() {
                    *s = format!("F{}", i + 1);
                }
                for (s, v) in labels[12..20]
                    .iter_mut()
                    .zip(["Home", "End", "PgUp", "PgDn", "Ins", "Del", "菜单", "⌫"])
                {
                    *s = v.into();
                }
                c.w.set_keys(wdeck_ui::strings(&labels));
            }
        }
    }
}
