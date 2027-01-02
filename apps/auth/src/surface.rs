//! Main-screen fallback for a protected Auth process. No ordinary wDeck input link.
use crate::{
    start, Answer, Event, Input, Operation, Session, Status, TrustedDisplay, Turn, Unavailable,
};
use slint::{CloseRequestResponse, ComponentHandle};
use std::{cell::RefCell, rc::Rc};
use wdeck_ui::{
    keyboard::{text_key, Chord, Layout, TouchKeys},
    protocol::{Nav, Theme},
};

mod line;
mod view {
    slint::include_modules!();
}
use line::Line;
use view::{AuthWindow, Control, Keycap, Palette};

#[cfg(test)]
mod tests;

/// These labels must describe the confirmed reservation. No free-form UI from IPC.
#[derive(Clone, Copy)]
pub enum Change {
    Install,
    Update,
    Repair,
    Disable,
}

#[derive(Clone, Copy)]
pub enum Components {
    Power,
    Armada,
    Both,
}

pub struct Surface {
    window: AuthWindow,
    dialog: Rc<RefCell<Dialog>>,
}

/// A grant must refer to the exact blank host that passed the display barrier.
/// Opening a new window after receiving a grant would bypass that binding.
pub(super) struct ProtectedWindow {
    host: AuthWindow,
    change: Change,
    components: Components,
}

impl Surface {
    /// Only call for a foreground confirmation. The current platform cannot
    /// supply the display grant. In that case even Slint remains uninitialized.
    pub fn open(
        operation: Operation,
        display: Option<TrustedDisplay>,
        theme: &Theme,
    ) -> Result<Self, Unavailable> {
        let display = display.ok_or(Unavailable::Later)?;
        let window = display.window.host.clone_strong();
        let change = display.window.change;
        let components = display.window.components;
        let session = start(operation, Some(display))?;
        Ok(Self::attach(window, session, theme, change, components))
    }

    fn attach(
        window: AuthWindow,
        session: Session,
        theme: &Theme,
        change: Change,
        components: Components,
    ) -> Self {
        let palette = window.global::<Palette>();
        palette.set_light(theme.light);
        palette.set_tint(theme.accent.into());
        palette.set_reduced(theme.reduced);
        window.set_fixture(cfg!(test));
        let verb = match change {
            Change::Install => "安装",
            Change::Update => "更新",
            Change::Repair => "修复",
            Change::Disable => "停用",
        };
        let target = match components {
            Components::Power => "电源与散热服务",
            Components::Armada => "Armada 系统更新服务",
            Components::Both => "电源与散热服务、Armada 系统更新服务",
        };
        window.set_purpose(format!("{verb}{target}").into());
        let layout = Layout::single_line();
        // Slint generates a distinct Keycap type for each compiled window.
        window.set_keys(wdeck_ui::model(
            layout
                .caps()
                .into_iter()
                .map(|k| Keycap {
                    left: k.left,
                    top: k.top,
                    cap_width: k.cap_width,
                    cap_height: k.cap_height,
                    label: k.label,
                    shifted: k.shifted,
                    command: k.command,
                    modifier: k.modifier,
                    ..Default::default()
                })
                .collect(),
        ));
        let dialog = Rc::new(RefCell::new(Dialog {
            session,
            layout,
            pending: None,
            account: None,
            keys: TouchKeys::default(),
            line: Line::default(),
            focus: Control::Field,
            cursor: 0,
            stopped: false,
            held: false,
            fallback: false,
        }));
        let weak = window.as_weak();
        let state = dialog.clone();
        window.on_activate(move |control| {
            if let Some(w) = weak.upgrade() {
                state.borrow_mut().activate(&w, control);
            }
        });
        let weak = window.as_weak();
        let state = dialog.clone();
        window.on_touch(move |kind, x, y| {
            if let Some(w) = weak.upgrade() {
                state.borrow_mut().touch(&w, &kind, x, y);
            }
        });
        let weak = window.as_weak();
        let state = dialog.clone();
        window.on_retire(move || {
            if let Some(w) = weak.upgrade() {
                state.borrow_mut().cancel(&w);
            }
        });
        let weak = window.as_weak();
        window.window().on_close_requested(move || {
            if let Some(w) = weak.upgrade() {
                w.invoke_retire();
            }
            CloseRequestResponse::KeepWindowShown
        });
        Self { window, dialog }
    }

    /// Pump from the Auth event loop until one receipt arrives, even after cancellation.
    pub fn poll(&self) -> Option<Result<Status, Unavailable>> {
        let mut d = self.dialog.borrow_mut();
        for _ in 0..crate::EVENT_CAPACITY {
            let Some(event) = d.session.next_event() else {
                break;
            };
            d.event(&self.window, event);
        }
        let receipt = d.session.try_result()?;
        d.cancel(&self.window);
        Some(match receipt {
            Ok(Status::Cancelled) if d.fallback => Err(Unavailable::Later),
            other => other,
        })
    }

    /// The local input owner snapshots this at press time. A turn is never a grant.
    pub fn turn(&self) -> Option<Turn> {
        self.dialog.borrow().pending.as_ref().map(|p| p.turn)
    }

    /// Only for the exclusive, in-process device reader. Never a protocol endpoint.
    pub fn pad(&self, turn: Option<Turn>, nav: Nav, pressed: bool) {
        let mut d = self.dialog.borrow_mut();
        if pressed && matches!(nav, Nav::B | Nav::Home | Nav::Close) {
            d.cancel(&self.window);
            return;
        }
        if nav == Nav::A && std::mem::replace(&mut d.held, pressed) {
            return;
        }
        if pressed && turn.is_some() && turn == d.pending.as_ref().map(|p| p.turn) {
            d.navigate(&self.window, nav);
        }
    }

    /// Seat, lock, sleep, requester, display, capture or focus ownership was lost.
    pub fn revoke(&self) {
        self.window.invoke_retire();
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        self.revoke();
        let _ = self.window.hide();
    }
}

struct Pending {
    turn: Turn,
    step: Step,
}

enum Step {
    Choose { uids: Vec<u32>, index: usize },
    Prompt { echo: bool },
}

struct Dialog {
    session: Session,
    pending: Option<Pending>,
    account: Option<u32>,
    line: Line,
    layout: Layout,
    keys: TouchKeys,
    cursor: usize,
    focus: Control,
    held: bool,
    stopped: bool,
    fallback: bool,
}

impl Dialog {
    fn clear(&mut self, w: &AuthWindow) {
        self.pending = None;
        self.focus = Control::Field;
        self.keys = TouchKeys::default();
        self.line = Line::default();
        self.cursor = self.layout.initial();
        w.set_live(false);
        w.set_waiting(false);
        w.set_display_value(Default::default());
        w.set_account(Default::default());
        w.set_prompt(Default::default());
        w.set_revision(Default::default());
        w.set_focused_key(-1);
        w.set_key_down(-1);
        w.set_shift(false);
    }

    fn cancel(&mut self, w: &AuthWindow) {
        self.stopped = true;
        self.session.cancel();
        self.clear(w);
        self.account = None;
        w.set_notice(Default::default());
    }

    fn event(&mut self, w: &AuthWindow, event: Event) {
        if self.stopped {
            return;
        }
        let pending = match event {
            Event::Selected(uid) => {
                self.clear(w);
                self.account = Some(uid);
                return;
            }
            Event::Choose { turn, uids } if (2..=16).contains(&uids.len()) => {
                self.clear(w);
                self.account = None;
                w.set_prompt("选择管理员账户".into());
                Pending {
                    turn,
                    step: Step::Choose { uids, index: 0 },
                }
            }
            Event::Prompt {
                turn,
                label,
                echo_on,
            } if self.account.is_some() && fits(&label) => {
                self.clear(w);
                w.set_prompt(label.into());
                Pending {
                    turn,
                    step: Step::Prompt { echo: echo_on },
                }
            }
            Event::Notice { text, error } if fits(&text) => {
                if error {
                    self.clear(w);
                }
                w.set_error(error);
                w.set_notice(text.into());
                return;
            }
            Event::Close => {
                self.clear(w);
                self.account = None;
                w.set_notice(Default::default());
                w.set_waiting(true);
                return;
            }
            _ => {
                self.fallback = true;
                self.cancel(w);
                return;
            }
        };
        w.set_revision(format!("{}-{}", pending.turn.generation, pending.turn.step).into());
        self.pending = Some(pending);
        self.render(w);
        w.set_live(true);
    }

    fn render(&self, w: &AuthWindow) {
        let Some(pending) = &self.pending else {
            return;
        };
        w.set_selected(self.focus);
        w.set_choosing(matches!(pending.step, Step::Choose { .. }));
        match &pending.step {
            Step::Choose { uids, index } => {
                w.set_account(
                    format!("UID {}   ·   {} / {}", uids[*index], index + 1, uids.len()).into(),
                );
            }
            Step::Prompt { echo } => {
                if let Some(uid) = self.account {
                    w.set_account(format!("UID {uid}").into());
                }
                let display = zeroize::Zeroizing::new(self.line.display(*echo));
                w.set_display_value(display.as_str().into());
                w.set_focused_key(self.cursor as i32);
                w.set_key_down(self.keys.pressed.map_or(-1, |i| i as i32));
                w.set_shift(self.keys.modifiers.shift);
            }
        }
    }

    fn activate(&mut self, w: &AuthWindow, action: Control) {
        self.keys.pressed = None;
        match action {
            Control::Cancel => return self.cancel(w),
            Control::Confirm => {
                let Some(pending) = &self.pending else {
                    return;
                };
                let input = match &pending.step {
                    Step::Choose { uids, index } => {
                        self.account = Some(uids[*index]);
                        Input::Choose(pending.turn, *index)
                    }
                    Step::Prompt { .. } => Input::Answer(pending.turn, self.line.take()),
                };
                self.clear(w);
                w.set_notice(Default::default());
                if !self.session.submit(input) {
                    self.fallback = true;
                    self.cancel(w);
                } else {
                    w.set_waiting(true);
                }
                return;
            }
            Control::Previous | Control::Next => {
                if let Some(Pending {
                    step: Step::Choose { uids, index },
                    ..
                }) = &mut self.pending
                {
                    *index = if action == Control::Next {
                        (*index + 1) % uids.len()
                    } else {
                        (*index + uids.len() - 1) % uids.len()
                    };
                    self.focus = Control::Field;
                }
            }
            Control::Field => match self.pending.as_ref().map(|p| &p.step) {
                Some(Step::Choose { .. }) => self.focus = Control::Confirm,
                Some(Step::Prompt { .. }) => self.focus = Control::Keyboard,
                None => return,
            },
            Control::Keyboard => {
                let chord = self.keys.activate(&self.layout, self.cursor);
                self.apply(w, chord);
                return;
            }
        }
        self.render(w);
    }

    fn navigate(&mut self, w: &AuthWindow, nav: Nav) {
        use Control::*;
        match (self.focus, nav) {
            (focus, Nav::A) => return self.activate(w, focus),
            (Keyboard, Nav::X) => self.line.delete(true),
            (Keyboard, _) => self.cursor = self.layout.step(self.cursor, nav),
            (Field, Nav::Left) => return self.activate(w, Previous),
            (Field, Nav::Right) => return self.activate(w, Next),
            (Field, Nav::Down) | (Cancel, Nav::Right) => self.focus = Confirm,
            (Confirm, Nav::Left) => self.focus = Cancel,
            (Cancel | Confirm, Nav::Up) => self.focus = Field,
            _ => return,
        }
        self.render(w);
    }

    fn touch(&mut self, w: &AuthWindow, kind: &str, x: f32, y: f32) {
        if self.focus != Control::Keyboard || self.pending.is_none() {
            return;
        }
        match kind {
            "key-down" => self.keys.down(&self.layout, x, y),
            "key-move" => self.keys.moved(&self.layout, x, y),
            "key-up" => {
                let chord = self.keys.up(&self.layout, x, y);
                self.apply(w, chord);
                return;
            }
            _ => self.keys.pressed = None,
        }
        w.set_key_down(self.keys.pressed.map_or(-1, |i| i as i32));
    }

    fn apply(&mut self, w: &AuthWindow, chord: Option<Chord>) {
        if let Some(chord) = chord {
            match chord.key {
                "escape" => return self.cancel(w),
                "enter" => return self.activate(w, Control::Confirm),
                "hide" => {
                    self.focus = Control::Field;
                    self.keys = TouchKeys::default();
                }
                "clear" => self.line = Line::default(),
                "backspace" | "delete" => self.line.delete(chord.key == "backspace"),
                "left" | "right" => self.line.move_cursor(chord.key == "right"),
                key => {
                    let c = if key == "space" {
                        Some(' ')
                    } else {
                        text_key(key, chord.modifiers.shift)
                    };
                    if !c.is_some_and(|c| self.line.insert(c)) {
                        w.set_notice("输入已达上限".into());
                        w.set_error(true);
                    }
                }
            }
        }
        self.render(w);
    }
}

// Never offer verification against a clipped system instruction.
fn fits(text: &str) -> bool {
    !text.is_empty()
        && text.lines().count() <= 2
        && text.lines().all(|line| line.chars().count() <= 34)
}
