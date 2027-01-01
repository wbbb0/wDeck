pub(crate) mod compose;
pub(crate) mod editor;
mod layout;

pub use layout::{text_key, Layout};

use crate::{model, Deck, Keycap};
use slint::ModelRc;
use wdeck_protocol::Nav;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Modifier {
    Shift,
    Ctrl,
    Alt,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum KeyAction {
    Key(&'static str),
    Modifier(Modifier),
    Layer,
    Move,
    Hide,
    Gap,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
}

impl Modifiers {
    fn toggle(&mut self, modifier: Modifier) {
        let active = match modifier {
            Modifier::Shift => &mut self.shift,
            Modifier::Ctrl => &mut self.ctrl,
            Modifier::Alt => &mut self.alt,
        };
        *active = !*active;
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Chord {
    pub key: &'static str,
    pub modifiers: Modifiers,
}

impl Chord {
    pub fn events(self) -> impl Iterator<Item = (&'static str, bool)> {
        let mods = [
            self.modifiers.ctrl.then_some("control"),
            self.modifiers.alt.then_some("alt"),
            self.modifiers.shift.then_some("shift"),
        ];
        mods.into_iter()
            .flatten()
            .map(|key| (key, true))
            .chain([(self.key, true), (self.key, false)])
            .chain(mods.into_iter().rev().flatten().map(|key| (key, false)))
    }
}

#[derive(Default)]
pub struct TouchKeys {
    pub modifiers: Modifiers,
    pub pressed: Option<usize>,
}

impl TouchKeys {
    pub fn down(&mut self, layout: &Layout, x: f32, y: f32) {
        self.pressed = layout.hit(x, y);
    }

    pub fn moved(&mut self, layout: &Layout, x: f32, y: f32) {
        if self.pressed.is_some() && self.pressed != layout.hit(x, y) {
            self.pressed = None;
        }
    }

    fn release(&mut self, layout: &Layout, x: f32, y: f32) -> Option<usize> {
        self.moved(layout, x, y);
        self.pressed.take()
    }

    pub fn up(&mut self, layout: &Layout, x: f32, y: f32) -> Option<Chord> {
        let index = self.release(layout, x, y)?;
        self.activate(layout, index)
    }

    /// Activate the same cap from a local directional selection.
    pub fn activate(&mut self, layout: &Layout, index: usize) -> Option<Chord> {
        match layout.action(index)? {
            KeyAction::Key(key) => Some(self.chord(key, false)),
            KeyAction::Modifier(modifier) => {
                self.modifiers.toggle(modifier);
                None
            }
            _ => None,
        }
    }

    fn chord(&mut self, key: &'static str, lock_shift: bool) -> Chord {
        let modifiers = std::mem::take(&mut self.modifiers);
        self.modifiers.shift = lock_shift && modifiers.shift;
        Chord { key, modifiers }
    }
}

pub enum PopupAction {
    Type(Chord),
    Move,
    Hide,
    Submit,
}

pub struct Keyboard {
    layouts: [Layout; 2],
    caps: [ModelRc<Keycap>; 2],
    focus: [usize; 2],
    functions: bool,
    keys: TouchKeys,
    contact: bool,
    lt: bool,
    select: bool,
    a: bool,
    b: bool,
    y: bool,
    rt: bool,
}

impl Default for Keyboard {
    fn default() -> Self {
        let layouts = [Layout::primary(false), Layout::primary(true)];
        let focus = layouts.each_ref().map(Layout::initial);
        let caps = layouts.each_ref().map(|l| model(l.caps()));
        Self {
            layouts,
            caps,
            focus,
            functions: false,
            keys: TouchKeys::default(),
            contact: false,
            lt: false,
            select: false,
            a: false,
            b: false,
            y: false,
            rt: false,
        }
    }
}

impl Keyboard {
    pub(crate) fn select_a(&mut self, nav: Nav, pressed: bool) -> bool {
        if self.select && nav == Nav::A && pressed && !self.a {
            self.a = true;
            return true;
        }
        false
    }
    pub fn render(&self, w: &Deck) {
        let layer = usize::from(self.functions);
        w.set_main_keys(self.caps[layer].clone());
        w.set_main_key_down(self.keys.pressed.map_or(-1, |key| key as i32));
        w.set_main_key_focus(self.focus[layer] as i32);
        w.set_main_shift(self.keys.modifiers.shift || self.lt);
        w.set_main_ctrl(self.keys.modifiers.ctrl);
        w.set_main_alt(self.keys.modifiers.alt);
        w.set_main_shortcuts(self.select);
    }

    pub fn cancel_touch(&mut self) {
        self.contact = false;
        self.keys.pressed = None;
    }

    pub fn reset(&mut self) {
        self.contact = false;
        self.keys = TouchKeys::default();
        self.lt = false;
        self.select = false;
        self.a = false;
        self.b = false;
        self.y = false;
        self.rt = false;
    }

    fn type_key(&mut self, key: &'static str) -> PopupAction {
        let mut chord = self.keys.chord(key, true);
        chord.modifiers.shift |= self.lt;
        PopupAction::Type(chord)
    }

    fn switch_layer(&mut self) {
        self.cancel_touch();
        self.functions = !self.functions;
    }

    fn activate(&mut self, action: KeyAction) -> Option<PopupAction> {
        match action {
            KeyAction::Key(key) => Some(self.type_key(key)),
            KeyAction::Modifier(modifier) => {
                self.keys.modifiers.toggle(modifier);
                None
            }
            KeyAction::Layer => {
                self.switch_layer();
                None
            }
            KeyAction::Move => Some(PopupAction::Move),
            KeyAction::Hide => Some(PopupAction::Hide),
            KeyAction::Gap => None,
        }
    }

    pub fn touch(&mut self, operation: &str, x: f32, y: f32) -> Option<PopupAction> {
        let layout = &self.layouts[usize::from(self.functions)];
        match operation {
            "key-down" if !self.contact => {
                self.contact = true;
                self.keys.down(layout, x, y);
            }
            "key-move" => self.keys.moved(layout, x, y),
            "key-cancel" => self.cancel_touch(),
            "key-up" if std::mem::take(&mut self.contact) => {
                let index = self.keys.release(layout, x, y)?;
                return self.activate(layout.action(index)?);
            }
            _ => {}
        }
        None
    }

    pub fn pad(&mut self, nav: Nav, pressed: bool) -> Option<PopupAction> {
        use Nav::*;
        let edge = match nav {
            A => Some(&mut self.a),
            B => Some(&mut self.b),
            Y => Some(&mut self.y),
            Rt => Some(&mut self.rt),
            _ => None,
        };
        if let Some(held) = edge {
            if std::mem::replace(held, pressed) {
                return None;
            }
        }
        let layer = usize::from(self.functions);
        let layout = &self.layouts[layer];
        match (nav, pressed) {
            (Lt, down) => self.lt = down,
            (Select, down) => self.select = down,
            (Left | Right | Up | Down, true) => {
                self.focus[layer] = layout.step(self.focus[layer], nav);
            }
            (A, true) => return self.activate(layout.action(self.focus[layer])?),
            (X, true) => return Some(self.type_key("backspace")),
            (Lb, true) => return Some(self.type_key("left")),
            (Rb, true) => return Some(self.type_key("right")),
            (Y, true) => return Some(PopupAction::Submit),
            (B, true) => return Some(PopupAction::Hide),
            (Rt, true) => self.switch_layer(),
            _ => {}
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use KeyAction::Key;

    fn center(layout: &Layout, label: &str) -> (f32, f32) {
        let cap = layout
            .caps()
            .into_iter()
            .find(|cap| cap.label == label)
            .unwrap();
        (cap.left + cap.cap_width / 2., cap.top + cap.cap_height / 2.)
    }

    fn tap(keyboard: &mut TouchKeys, layout: &Layout, label: &str) -> Option<Chord> {
        let (x, y) = center(layout, label);
        keyboard.down(layout, x, y);
        keyboard.up(layout, x, y)
    }

    #[test]
    fn keycaps_are_disjoint_and_hit_tests_follow_their_rendered_bounds() {
        for layout in [
            Layout::bottom(false),
            Layout::bottom(true),
            Layout::single_line(),
        ] {
            for (i, cap) in layout.caps().into_iter().enumerate() {
                assert_eq!(
                    layout.hit(cap.left + cap.cap_width / 2., cap.top + cap.cap_height / 2.),
                    Some(i),
                    "{}",
                    cap.label
                );
                assert_eq!(layout.hit(cap.left + cap.cap_width + 0.001, cap.top), None);
                assert!(cap.left >= 0. && cap.left + cap.cap_width <= 1.);
            }
        }
    }

    #[test]
    fn sliding_out_cancels_even_after_returning_and_never_switches_keys() {
        let layout = Layout::bottom(false);
        let mut keyboard = TouchKeys::default();
        let (x, y) = center(&layout, "q");
        let (nx, ny) = center(&layout, "w");
        keyboard.down(&layout, x, y);
        keyboard.moved(&layout, nx, ny);
        assert_eq!(keyboard.up(&layout, x, y), None);
        keyboard.down(&layout, x, y);
        assert_eq!(keyboard.up(&layout, nx, ny), None);
        assert_eq!(keyboard.up(&layout, x, y), None);
    }

    #[test]
    fn arrows_are_full_size_in_an_inverted_t() {
        let layout = Layout::bottom(false);
        let caps = layout.caps();
        let arrow = |label| caps.iter().find(|cap| cap.label == label).unwrap();
        let left = arrow("←");
        let up = arrow("↑");
        let down = arrow("↓");
        let right = arrow("→");
        assert_eq!(left.cap_height, right.cap_height);
        assert_eq!(up.cap_height, down.cap_height);
        assert_eq!(up.cap_height, left.cap_height);
        assert_eq!(up.left, down.left);
        assert_eq!(caps.iter().filter(|cap| cap.label == "Shift").count(), 1);
        assert_eq!(arrow("Del").left, right.left);
        assert!(up.top + up.cap_height < down.top);
        let gap = (up.top + up.cap_height + down.top) / 2.;
        assert_eq!(layout.hit(up.left + up.cap_width / 2., gap), None);
    }

    #[test]
    fn modifiers_are_local_until_a_key_commits_and_release_in_reverse_order() {
        let layout = Layout::bottom(false);
        let mut keyboard = TouchKeys::default();
        for label in ["Shift", "Ctrl", "Alt"] {
            assert_eq!(tap(&mut keyboard, &layout, label), None);
        }
        let chord = tap(&mut keyboard, &layout, "1").unwrap();
        assert_eq!(
            chord.events().collect::<Vec<_>>(),
            [
                ("control", true),
                ("alt", true),
                ("shift", true),
                ("num1", true),
                ("num1", false),
                ("shift", false),
                ("alt", false),
                ("control", false),
            ]
        );
        assert_eq!(
            tap(&mut keyboard, &layout, "a").unwrap().modifiers,
            Modifiers::default()
        );
        assert_eq!(
            tap(&mut keyboard, &Layout::bottom(true), "F12")
                .unwrap()
                .key,
            "f12"
        );
    }

    #[test]
    fn primary_controls_stay_in_place_across_layers() {
        let letters = Layout::primary(false);
        let functions = Layout::primary(true);
        for action in [
            KeyAction::Layer,
            KeyAction::Move,
            KeyAction::Hide,
            KeyAction::Modifier(Modifier::Ctrl),
            KeyAction::Modifier(Modifier::Alt),
            KeyAction::Modifier(Modifier::Shift),
            Key("space"),
            Key("left"),
            Key("right"),
            Key("up"),
            Key("down"),
        ] {
            let a = &letters.caps()[letters.find(action).unwrap()];
            let b = &functions.caps()[functions.find(action).unwrap()];
            assert_eq!(
                (a.left, a.top, a.cap_width, a.cap_height),
                (b.left, b.top, b.cap_width, b.cap_height)
            );
        }
    }

    #[test]
    fn primary_controls_match_the_letter_width_and_remainder_goes_to_space() {
        let letters = Layout::primary(false);
        let letter_width = letters.caps()[letters.find(Key("q")).unwrap()].cap_width;
        assert_eq!(
            letter_width,
            letters.caps()[letters.find(Key("num1")).unwrap()].cap_width,
        );
        for layer in [false, true] {
            let layout = Layout::primary(layer);
            let caps = layout.caps();
            let cap = |action| &caps[layout.find(action).unwrap()];
            let space = cap(Key("space"));
            let hide = cap(KeyAction::Hide);
            let left = cap(Key("left"));
            for action in [KeyAction::Layer, KeyAction::Move, KeyAction::Hide] {
                assert_eq!(cap(action).cap_width, letter_width);
            }
            assert_eq!(space.cap_width, (5.75 - 0.095) / 15.);
            assert_eq!(hide.icon, "hide");
            assert_eq!(hide.label, "收起");
            assert_eq!(hide.shortcut, "B");
            assert!((left.left - hide.left - letter_width - 0.095 / 15.).abs() < 0.0001);
        }
    }

    fn popup_tap(keyboard: &mut Keyboard, label: &str) -> Option<PopupAction> {
        let (x, y) = center(&keyboard.layouts[usize::from(keyboard.functions)], label);
        keyboard.touch("key-down", x, y);
        keyboard.touch("key-up", x, y)
    }

    fn typed(action: Option<PopupAction>, key: &str, shift: bool) {
        let Some(PopupAction::Type(chord)) = action else {
            panic!("expected key {key}");
        };
        assert_eq!((chord.key, chord.modifiers.shift), (key, shift));
    }

    #[test]
    fn pad_focus_is_geographic_per_layer_and_ignores_taps() {
        let mut keyboard = Keyboard::default();
        typed(popup_tap(&mut keyboard, "a"), "a", false);
        typed(keyboard.pad(Nav::A, true), "f", false);
        assert!(keyboard.pad(Nav::A, true).is_none());
        keyboard.pad(Nav::A, false);
        keyboard.pad(Nav::Up, true);
        typed(keyboard.pad(Nav::A, true), "r", false);
        keyboard.pad(Nav::A, false);
        keyboard.pad(Nav::Rt, true);
        keyboard.pad(Nav::Rt, true);
        keyboard.pad(Nav::Right, true);
        typed(keyboard.pad(Nav::A, true), "f2", false);
        keyboard.pad(Nav::A, false);
        keyboard.pad(Nav::Rt, false);
        popup_tap(&mut keyboard, "ABC");
        typed(keyboard.pad(Nav::A, true), "r", false);
        keyboard.pad(Nav::A, false);
        popup_tap(&mut keyboard, "Fn");
        typed(keyboard.pad(Nav::A, true), "f2", false);
    }

    #[test]
    fn held_shift_and_tapped_shift_are_independent_until_reset() {
        let mut keyboard = Keyboard::default();
        keyboard.pad(Nav::Lt, true);
        typed(popup_tap(&mut keyboard, "a"), "a", true);
        popup_tap(&mut keyboard, "Shift");
        keyboard.pad(Nav::Lt, false);
        typed(keyboard.pad(Nav::Rb, true), "right", true);
        typed(keyboard.pad(Nav::Rb, true), "right", true);
        keyboard.pad(Nav::Rt, true);
        popup_tap(&mut keyboard, "Shift");
        typed(keyboard.pad(Nav::X, true), "backspace", false);
        keyboard.pad(Nav::Select, true);
        keyboard.pad(Nav::Lt, true);
        let (x, y) = center(&keyboard.layouts[1], "F2");
        keyboard.touch("key-down", x, y);
        keyboard.reset();
        assert!(keyboard.touch("key-up", x, y).is_none());
        assert!(!keyboard.select);
        typed(keyboard.pad(Nav::Lb, true), "left", false);
    }

    #[test]
    fn all_surfaces_show_the_character_the_editor_will_insert() {
        for layout in [
            Layout::primary(false),
            Layout::bottom(false),
            Layout::single_line(),
        ] {
            let keys = layout.caps();
            let pairs = keys
                .iter()
                .enumerate()
                .filter(|(_, cap)| !cap.shifted.is_empty());
            let mut normal = String::new();
            let mut shifted = String::new();
            for (i, cap) in pairs {
                let Some(Key(code)) = layout.action(i) else {
                    panic!()
                };
                normal.push_str(&cap.label);
                shifted.push_str(&cap.shifted);
                assert_eq!(layout::text_key(code, false), cap.label.chars().next());
                assert_eq!(layout::text_key(code, true), cap.shifted.chars().next());
            }
            assert_eq!(normal, r#"`1234567890-=qwertyuiop[]\asdfghjkl;'zxcvbnm,./"#);
            assert_eq!(
                shifted,
                r#"~!@#$%^&*()_+QWERTYUIOP{}|ASDFGHJKL:"ZXCVBNM<>?"#
            );
        }
    }

    #[test]
    fn direct_text_uses_the_same_symbols_displayed_on_caps() {
        assert_eq!(layout::text_key("q", false), Some('q'));
        assert_eq!(layout::text_key("q", true), Some('Q'));
        assert_eq!(layout::text_key("num1", true), Some('!'));
        assert_eq!(layout::text_key("backslash", true), Some('|'));
        assert_eq!(layout::text_key("enter", false), None);
        assert_eq!(layout::text_key("invalid", false), None);
    }
}
