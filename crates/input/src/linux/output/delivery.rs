//! One checked pointer operation or complete key group per X server grab.
//! The full lookup table is built outside the grab and never changes XKB.
use super::*;
use crate::remote::Step;
use x11rb::protocol::xkb::ConnectionExt as _;

const CORE_KEYBOARD: u16 = 0x0100;
const SHIFT_L: u32 = 0xffe1;

impl Output {
    pub(crate) fn remote_plan(&self, text: &str) -> Result<Option<Vec<Step>>, OutputLoss> {
        if text.bytes().any(|c| !(32..=126).contains(&c)) {
            return Ok(None);
        }
        let Some(x) = &self.x11 else { return Ok(None) };
        self.guarded(x, || {
            if !x
                .connection
                .xkb_use_extension(1, 0)
                .map_err(xerror)?
                .reply()
                .map_err(xerror)?
                .supported
                || !x.plain_layout()?
            {
                return Ok(None);
            }
            let setup = x.connection.setup();
            let min = setup.min_keycode;
            let map = x
                .connection
                .get_keyboard_mapping(min, setup.max_keycode - min + 1)
                .map_err(xerror)?
                .reply()
                .map_err(xerror)?;
            let width = usize::from(map.keysyms_per_keycode);
            if width < 2 {
                return Ok(None);
            }
            let mut keys = [None; 127];
            let mut shift = None;
            for (i, levels) in map.keysyms.chunks_exact(width).enumerate() {
                let code = min + i as u8;
                if levels[0] == SHIFT_L {
                    shift = Some(code);
                }
                for (level, &symbol) in levels[..2].iter().enumerate() {
                    if (32..=126).contains(&symbol)
                        && (level == 0 || keys[symbol as usize].is_none())
                    {
                        keys[symbol as usize] = Some((code, level == 1));
                    }
                }
            }
            Ok(text
                .bytes()
                .map(|symbol| {
                    let (code, shifted) = keys[symbol as usize]?;
                    Some(Step::Character {
                        code,
                        shift: if shifted { Some(shift?) } else { None },
                        symbol,
                    })
                })
                .collect())
        })
    }
    pub(crate) fn remote_write(
        &mut self,
        step: Step,
        mut authorized: impl FnMut() -> bool,
    ) -> Result<bool, OutputLoss> {
        self.remote_checked(!matches!(step, Step::Move(..)), false, |x, window, base| {
            x.remote_group(step, window, base, &mut authorized)
        })
    }

    // Slint owns the grab for a sustained internal button. Read the exact
    // application-relative position while the focus and hit tests are stable.
    pub(crate) fn remote_point(
        &mut self,
        button: MouseButton,
        mut authorized: impl FnMut() -> bool,
    ) -> Result<Option<(i16, i16)>, OutputLoss> {
        self.remote_checked(false, None, |x, window, base| {
            let mouse = xproto::BUTTON_PRESS_EVENT;
            let code = mouse_code(button);
            if !x.hit_test(window, base.is_some_and(Cell::get), false)?
                || x.held.contains(&(mouse, code))
                || recovery::down(&x.connection, x.root, mouse, code)?
            {
                return Ok(None);
            }
            let point = x
                .connection
                .query_pointer(window)
                .map_err(xerror)?
                .reply()
                .map_err(xerror)?;
            Ok(authorized().then_some((point.win_x, point.win_y)))
        })
    }

    fn remote_checked<T: Copy>(
        &mut self,
        rescue: bool,
        rejected: T,
        action: impl FnOnce(&mut X11, u32, Option<&Cell<bool>>) -> Result<T, OutputLoss>,
    ) -> Result<T, OutputLoss> {
        self.ready()?;
        let end = self.end();
        let Some(window) = self.window else {
            return Ok(rejected);
        };
        let Some(x) = self.x11.as_mut() else {
            return Ok(rejected);
        };
        let timer = self.timer.as_ref().unwrap();
        if x.rescue.is_none() && rescue {
            x.rescue = Some(Rescue::new(
                x,
                &mut self.connector,
                timer,
                self.display.as_deref().unwrap(),
                end,
            )?);
        }
        let guard = timer.arm(&x.socket, end)?;
        let base = self.game_target.then_some(&self.gamescope_seen);
        x.connection
            .grab_server()
            .map_err(xerror)?
            .check()
            .map_err(xerror)?;
        let result = match x.check_focus(window, base, false) {
            Ok(()) => action(x, window, base),
            Err(OutputLoss::FocusChanged | OutputLoss::TargetGone) => Ok(rejected),
            Err(e) => Err(e),
        };
        let ungrab = x
            .connection
            .ungrab_server()
            .map_err(xerror)
            .and_then(|_| x.connection.flush().map_err(xerror));
        guard.finish(ungrab.and(result))
    }
}
impl X11 {
    fn plain_layout(&self) -> Result<bool, OutputLoss> {
        let state = self
            .connection
            .xkb_get_state(CORE_KEYBOARD)
            .map_err(xerror)?
            .reply()
            .map_err(xerror)?;
        Ok(u8::from(state.group) == 0
            && state.base_group == 0
            && state.latched_group == 0
            && u8::from(state.locked_group) == 0
            && [
                state.mods,
                state.base_mods,
                state.latched_mods,
                state.locked_mods,
            ]
            .iter()
            .all(|&mods| u16::from(mods) == 0)
            && self
                .connection
                .query_keymap()
                .map_err(xerror)?
                .reply()
                .map_err(xerror)?
                .keys
                == [0; 32])
    }
    fn level(&self, code: u8, level: usize, symbol: u32) -> Result<bool, OutputLoss> {
        let reply = self
            .connection
            .get_keyboard_mapping(code, 1)
            .map_err(xerror)?
            .reply()
            .map_err(xerror)?;
        Ok(reply.keysyms.get(level) == Some(&symbol))
    }
    fn remote_group(
        &mut self,
        step: Step,
        window: u32,
        base: Option<&Cell<bool>>,
        authorized: &mut impl FnMut() -> bool,
    ) -> Result<bool, OutputLoss> {
        let key = xproto::KEY_PRESS_EVENT;
        let mouse = xproto::BUTTON_PRESS_EVENT;
        match step {
            Step::Character {
                code,
                shift,
                symbol,
            } => {
                if !self.plain_layout()?
                    || !self.level(code, usize::from(shift.is_some()), u32::from(symbol))?
                    || if let Some(s) = shift {
                        !self.level(s, 0, SHIFT_L)?
                    } else {
                        false
                    }
                    || !authorized()
                {
                    return Ok(false);
                }
                // Once started, finish the atomic group in reverse order. A
                // subsequent physical edge only prevents the following group.
                if let Some(s) = shift {
                    self.button(key, s, true, &mut || true)?;
                }
                self.button(key, code, true, &mut || true)?;
                self.button(key, code, false, &mut || true)?;
                if let Some(s) = shift {
                    self.button(key, s, false, &mut || true)?;
                }
            }
            Step::Move(dx, dy) => {
                if !authorized() {
                    return Ok(false);
                }
                self.connection
                    .xtest_fake_input(xproto::MOTION_NOTIFY_EVENT, 1, 0, 0, dx, dy, 0)
                    .map_err(xerror)?
                    .check()
                    .map_err(xerror)?;
            }
            Step::Mouse(button, false) => {
                let code = mouse_code(button);
                if !self.held.contains(&(mouse, code)) || !authorized() {
                    return Ok(false);
                }
                self.button(mouse, code, false, &mut || true)?;
            }
            _ => {
                if !self.hit_test(window, base.is_some_and(Cell::get), false)? {
                    return Ok(false);
                }
                let code = match step {
                    Step::Mouse(b, true) | Step::Click(b) => mouse_code(b),
                    Step::Scroll(1, 0) => 7,
                    Step::Scroll(-1, 0) => 6,
                    Step::Scroll(0, 1) => 5,
                    Step::Scroll(0, -1) => 4,
                    _ => return Ok(false),
                };
                if self.held.contains(&(mouse, code))
                    || recovery::down(&self.connection, self.root, mouse, code)?
                    || !authorized()
                {
                    return Ok(false);
                }
                self.button(mouse, code, true, &mut || true)?;
                if !matches!(step, Step::Mouse(_, true)) {
                    self.button(mouse, code, false, &mut || true)?;
                }
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::{
        protocol::xproto::{CreateWindowAux, EventMask, InputFocus, WindowClass},
        COPY_DEPTH_FROM_PARENT, CURRENT_TIME,
    };

    #[test]
    #[ignore = "requires a private Xvfb display"]
    fn remote_delivery_checks_layout_focus_and_pointer_hit_before_writing() {
        let (_server, display) = crate::tests::x11::start();
        let (c, screen) = x11rb::connect(Some(&display)).unwrap();
        let root = c.setup().roots[screen].root;
        let create = |x| {
            let w = c.generate_id().unwrap();
            c.create_window(
                COPY_DEPTH_FROM_PARENT,
                w,
                root,
                x,
                0,
                250,
                250,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new().event_mask(
                    EventMask::KEY_PRESS
                        | EventMask::KEY_RELEASE
                        | EventMask::BUTTON_PRESS
                        | EventMask::BUTTON_RELEASE,
                ),
            )
            .unwrap()
            .check()
            .unwrap();
            c.map_window(w).unwrap().check().unwrap();
            w
        };
        let w = create(0);
        let other = create(300);
        let focus = |win| {
            c.set_input_focus(InputFocus::PARENT, win, CURRENT_TIME)
                .unwrap()
                .check()
                .unwrap()
        };
        let point = |x| {
            c.warp_pointer(0u32, root, 0, 0, 0, 0, x, 60)
                .unwrap()
                .check()
                .unwrap()
        };
        focus(w);
        let mut out = Output::new(Some(display));
        out.prepare(Target::Game { window: w }, OutputMode::KeyboardMouse)
            .unwrap();
        assert!(out.remote_plan("a🧭").unwrap().is_none());
        let plan = out.remote_plan("aA !").unwrap().unwrap();
        assert_eq!(plan.len(), 4);
        for step in &plan {
            assert!(out.remote_write(*step, || true).unwrap());
        }
        assert!(!out.remote_write(plan[0], || false).unwrap());
        point(50);
        assert_eq!(
            out.remote_point(MouseButton::Left, || true).unwrap(),
            Some((50, 60))
        );
        assert!(out
            .remote_write(Step::Click(MouseButton::Left), || true)
            .unwrap());
        assert!(out
            .remote_write(Step::Mouse(MouseButton::Middle, true), || true)
            .unwrap());
        point(320);
        assert_eq!(out.remote_point(MouseButton::Left, || true).unwrap(), None);
        assert!(out
            .remote_write(Step::Mouse(MouseButton::Middle, false), || true)
            .unwrap());
        assert!(!out
            .remote_write(Step::Click(MouseButton::Right), || true)
            .unwrap());
        focus(other);
        assert!(!out.remote_write(plan[0], || true).unwrap());
        c.get_input_focus().unwrap().reply().unwrap();
        let mut pressed = vec![];
        let mut released = 0;
        let mut buttons = vec![];
        while let Some(e) = c.poll_for_event().unwrap() {
            match e {
                Event::KeyPress(k) => {
                    assert_eq!(k.event, w);
                    pressed.push(k.detail);
                }
                Event::KeyRelease(k) => {
                    assert_eq!(k.event, w);
                    released += 1;
                }
                Event::ButtonPress(k) => {
                    assert_eq!(k.event, w);
                    buttons.push(k.detail);
                }
                _ => (),
            }
        }
        assert_eq!(pressed.len(), 6);
        assert_eq!(released, pressed.len());
        assert_eq!(buttons, [1, 2]);
        assert!(out.x11.as_ref().unwrap().held.is_empty());
        focus(w);
        c.xtest_fake_input(xproto::KEY_PRESS_EVENT, pressed[1], 0, 0, 0, 0, 0)
            .unwrap()
            .check()
            .unwrap();
        assert!(out.remote_plan("A").unwrap().is_none());
        assert!(!out.remote_write(plan[0], || true).unwrap());
        c.xtest_fake_input(xproto::KEY_RELEASE_EVENT, pressed[1], 0, 0, 0, 0, 0)
            .unwrap()
            .check()
            .unwrap();
    }
}
