use wdeck_ui::BottomKeycap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Modifier {
    Shift,
    Ctrl,
    Alt,
}

#[derive(Clone, Copy)]
enum Action {
    Key(&'static str),
    Modifier(Modifier),
    Gap,
}

#[derive(Clone, Copy)]
struct Cap {
    width: f32,
    legend: &'static str,
    shifted: &'static str,
    action: Action,
    lower: Option<(&'static str, &'static str)>,
}

const fn command(legend: &'static str, code: &'static str, width: f32) -> Cap {
    Cap {
        width,
        legend,
        shifted: "",
        action: Action::Key(code),
        lower: None,
    }
}

const fn letter(legend: &'static str, code: &'static str) -> Cap {
    command(legend, code, 1.)
}

const fn symbol(legend: &'static str, shifted: &'static str, code: &'static str) -> Cap {
    Cap {
        shifted,
        ..command(legend, code, 1.)
    }
}

const fn modifier(legend: &'static str, action: Modifier, width: f32) -> Cap {
    Cap {
        action: Action::Modifier(action),
        ..command(legend, "", width)
    }
}

const fn gap(width: f32) -> Cap {
    Cap {
        action: Action::Gap,
        ..command("", "", width)
    }
}

const US: [&[Cap]; 5] = [
    &[
        symbol("`", "~", "grave"),
        symbol("1", "!", "num1"),
        symbol("2", "@", "num2"),
        symbol("3", "#", "num3"),
        symbol("4", "$", "num4"),
        symbol("5", "%", "num5"),
        symbol("6", "^", "num6"),
        symbol("7", "&", "num7"),
        symbol("8", "*", "num8"),
        symbol("9", "(", "num9"),
        symbol("0", ")", "num0"),
        symbol("-", "_", "minus"),
        symbol("=", "+", "equal"),
        command("Backspace", "backspace", 2.),
    ],
    &[
        command("Tab", "tab", 1.5),
        letter("Q", "q"),
        letter("W", "w"),
        letter("E", "e"),
        letter("R", "r"),
        letter("T", "t"),
        letter("Y", "y"),
        letter("U", "u"),
        letter("I", "i"),
        letter("O", "o"),
        letter("P", "p"),
        symbol("[", "{", "left_bracket"),
        symbol("]", "}", "right_bracket"),
        Cap {
            width: 1.5,
            ..symbol("\\", "|", "backslash")
        },
    ],
    &[
        command("Esc", "escape", 1.75),
        letter("A", "a"),
        letter("S", "s"),
        letter("D", "d"),
        letter("F", "f"),
        letter("G", "g"),
        letter("H", "h"),
        letter("J", "j"),
        letter("K", "k"),
        letter("L", "l"),
        symbol(";", ":", "semicolon"),
        symbol("'", "\"", "apostrophe"),
        command("Enter", "enter", 2.25),
    ],
    &[
        modifier("Shift", Modifier::Shift, 2.25),
        letter("Z", "z"),
        letter("X", "x"),
        letter("C", "c"),
        letter("V", "v"),
        letter("B", "b"),
        letter("N", "n"),
        letter("M", "m"),
        symbol(",", "<", "comma"),
        symbol(".", ">", "period"),
        symbol("/", "?", "slash"),
        modifier("Shift", Modifier::Shift, 2.75),
    ],
    &[
        modifier("Ctrl", Modifier::Ctrl, 1.5),
        modifier("Alt", Modifier::Alt, 1.5),
        command("Space", "space", 7.5),
        gap(0.5),
        command("←", "left", 4. / 3.),
        Cap {
            lower: Some(("↓", "down")),
            ..command("↑", "up", 4. / 3.)
        },
        command("→", "right", 4. / 3.),
    ],
];

const FUNCTIONS: [&[Cap]; 5] = [
    &[
        command("F1", "f1", 1.2),
        command("F2", "f2", 1.2),
        command("F3", "f3", 1.2),
        command("F4", "f4", 1.2),
        gap(0.3),
        command("F5", "f5", 1.2),
        command("F6", "f6", 1.2),
        command("F7", "f7", 1.2),
        command("F8", "f8", 1.2),
        gap(0.3),
        command("F9", "f9", 1.2),
        command("F10", "f10", 1.2),
        command("F11", "f11", 1.2),
        command("F12", "f12", 1.2),
    ],
    &[
        command("Esc", "escape", 1.5),
        command("Tab", "tab", 1.5),
        command("Backspace", "backspace", 2.5),
        command("Enter", "enter", 2.),
        gap(1.5),
        command("Insert", "insert", 2.),
        command("Home", "home", 2.),
        command("PgUp", "page_up", 2.),
    ],
    &[
        modifier("Ctrl", Modifier::Ctrl, 1.5),
        modifier("Alt", Modifier::Alt, 1.5),
        modifier("Shift", Modifier::Shift, 2.5),
        command("Menu", "menu", 2.),
        gap(1.5),
        command("Delete", "delete", 2.),
        command("End", "end", 2.),
        command("PgDn", "page_down", 2.),
    ],
    &[
        command("Space", "space", 7.5),
        gap(3.5),
        command("↑", "up", 2.),
    ],
    &[
        gap(9.),
        command("←", "left", 2.),
        command("↓", "down", 2.),
        command("→", "right", 2.),
    ],
];

struct Key {
    view: BottomKeycap,
    action: Action,
}

impl Key {
    fn new(cap: Cap, x: f32, top: f32, height: f32) -> Self {
        Self {
            view: BottomKeycap {
                left: x / 15.,
                top,
                cap_width: (cap.width - 0.095) / 15.,
                cap_height: height,
                label: cap.legend.into(),
                legend: cap.shifted.into(),
                modifier: match cap.action {
                    Action::Modifier(Modifier::Shift) => 1,
                    Action::Modifier(Modifier::Ctrl) => 2,
                    Action::Modifier(Modifier::Alt) => 3,
                    _ => 0,
                },
                command: cap.legend.chars().count() > 1,
            },
            action: cap.action,
        }
    }
}

pub(super) struct Layout(Vec<Key>);

impl Layout {
    pub(super) fn new(functions: bool) -> Self {
        const CAP_HEIGHT: f32 = 0.185;
        const STACK_GAP: f32 = 0.01;
        const HALF_HEIGHT: f32 = (CAP_HEIGHT - STACK_GAP) / 2.;
        let rows = if functions { FUNCTIONS } else { US };
        let mut keys = Vec::new();
        for (row, caps) in rows.iter().enumerate() {
            let top = row as f32 / 5.;
            let mut x = 0.;
            for cap in *caps {
                if let Some((label, code)) = cap.lower {
                    keys.push(Key::new(*cap, x, top, HALF_HEIGHT));
                    keys.push(Key::new(
                        command(label, code, cap.width),
                        x,
                        top + HALF_HEIGHT + STACK_GAP,
                        HALF_HEIGHT,
                    ));
                } else if !matches!(cap.action, Action::Gap) {
                    keys.push(Key::new(*cap, x, top, CAP_HEIGHT));
                }
                x += cap.width;
            }
        }
        Self(keys)
    }

    pub(super) fn caps(&self) -> Vec<BottomKeycap> {
        self.0.iter().map(|key| key.view.clone()).collect()
    }

    fn hit(&self, x: f32, y: f32) -> Option<usize> {
        self.0.iter().position(|key| {
            let cap = &key.view;
            x >= cap.left
                && x < cap.left + cap.cap_width
                && y >= cap.top
                && y < cap.top + cap.cap_height
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Modifiers {
    pub(super) shift: bool,
    pub(super) ctrl: bool,
    pub(super) alt: bool,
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
pub(super) struct Chord {
    pub(super) key: &'static str,
    pub(super) modifiers: Modifiers,
}

impl Chord {
    pub(super) fn events(self) -> impl Iterator<Item = (&'static str, bool)> {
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
pub(super) struct Keyboard {
    pub(super) modifiers: Modifiers,
    pub(super) pressed: Option<usize>,
}

impl Keyboard {
    pub(super) fn down(&mut self, layout: &Layout, x: f32, y: f32) {
        self.pressed = layout.hit(x, y);
    }

    pub(super) fn moved(&mut self, layout: &Layout, x: f32, y: f32) {
        if self.pressed.is_some() && self.pressed != layout.hit(x, y) {
            self.pressed = None;
        }
    }

    pub(super) fn up(&mut self, layout: &Layout, x: f32, y: f32) -> Option<Chord> {
        self.moved(layout, x, y);
        match layout.0.get(self.pressed.take()?)?.action {
            Action::Key(key) => Some(Chord {
                key,
                modifiers: std::mem::take(&mut self.modifiers),
            }),
            Action::Modifier(modifier) => {
                self.modifiers.toggle(modifier);
                None
            }
            Action::Gap => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn center(layout: &Layout, label: &str) -> (f32, f32) {
        let cap = layout
            .caps()
            .into_iter()
            .find(|cap| cap.label == label)
            .unwrap();
        (cap.left + cap.cap_width / 2., cap.top + cap.cap_height / 2.)
    }

    fn tap(keyboard: &mut Keyboard, layout: &Layout, label: &str) -> Option<Chord> {
        let (x, y) = center(layout, label);
        keyboard.down(layout, x, y);
        keyboard.up(layout, x, y)
    }

    #[test]
    fn keycaps_are_disjoint_and_hit_tests_follow_their_rendered_bounds() {
        for layout in [Layout::new(false), Layout::new(true)] {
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
        let layout = Layout::new(false);
        let mut keyboard = Keyboard::default();
        let (x, y) = center(&layout, "Q");
        let (nx, ny) = center(&layout, "W");
        keyboard.down(&layout, x, y);
        keyboard.moved(&layout, nx, ny);
        assert_eq!(keyboard.up(&layout, x, y), None);
        keyboard.down(&layout, x, y);
        assert_eq!(keyboard.up(&layout, nx, ny), None);
        assert_eq!(keyboard.up(&layout, x, y), None);
    }

    #[test]
    fn arrow_stack_aligns_with_the_outer_keys_and_has_a_dead_gap() {
        let layout = Layout::new(false);
        let caps = layout.caps();
        let arrow = |label| caps.iter().find(|cap| cap.label == label).unwrap();
        let left = arrow("←");
        let up = arrow("↑");
        let down = arrow("↓");
        let right = arrow("→");
        assert_eq!(left.cap_height, right.cap_height);
        assert_eq!(up.cap_height, down.cap_height);
        assert_eq!(up.left, down.left);
        assert!(up.top + up.cap_height < down.top);
        let gap = (up.top + up.cap_height + down.top) / 2.;
        assert_eq!(layout.hit(up.left + up.cap_width / 2., gap), None);
    }

    #[test]
    fn modifiers_are_local_until_a_key_commits_and_release_in_reverse_order() {
        let layout = Layout::new(false);
        let mut keyboard = Keyboard::default();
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
            tap(&mut keyboard, &layout, "A").unwrap().modifiers,
            Modifiers::default()
        );
        assert_eq!(
            tap(&mut keyboard, &Layout::new(true), "F12").unwrap().key,
            "f12"
        );
    }
}
