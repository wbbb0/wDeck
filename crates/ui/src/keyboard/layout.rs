use super::{KeyAction, Modifier};
use crate::Keycap;
use wdeck_protocol::Nav;

#[derive(Clone, Copy)]
struct Cap {
    width: f32,
    legend: &'static str,
    shifted: &'static str,
    action: KeyAction,
}

const fn command(legend: &'static str, code: &'static str, width: f32) -> Cap {
    Cap {
        width,
        legend,
        shifted: "",
        action: KeyAction::Key(code),
    }
}

const fn letter(legend: &'static str, code: &'static str) -> Cap {
    symbol(code, legend, code)
}

const fn symbol(legend: &'static str, shifted: &'static str, code: &'static str) -> Cap {
    Cap {
        shifted,
        ..command(legend, code, 1.)
    }
}

const fn modifier(legend: &'static str, action: Modifier, width: f32) -> Cap {
    Cap {
        action: KeyAction::Modifier(action),
        ..command(legend, "", width)
    }
}

const fn gap(width: f32) -> Cap {
    Cap {
        action: KeyAction::Gap,
        ..command("", "", width)
    }
}

const BOTTOM_LETTERS: [&[Cap]; 5] = [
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
        gap(0.25),
        command("↑", "up", 1.25),
        command("Del", "delete", 1.25),
    ],
    &[
        modifier("Ctrl", Modifier::Ctrl, 1.5),
        modifier("Alt", Modifier::Alt, 1.5),
        command("Space", "space", 7.5),
        gap(0.75),
        command("←", "left", 1.25),
        command("↓", "down", 1.25),
        command("→", "right", 1.25),
    ],
];

const BOTTOM_FUNCTIONS: [&[Cap]; 5] = [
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

const fn control(label: &'static str, action: KeyAction, width: f32) -> Cap {
    Cap {
        action,
        ..command(label, "", width)
    }
}

const PRIMARY_FOOT: [Cap; 9] = [
    modifier("Ctrl", Modifier::Ctrl, 1.25),
    modifier("Alt", Modifier::Alt, 1.25),
    command("空格", "space", 5.75),
    control("Fn", KeyAction::Layer, 1.0),
    control("移位", KeyAction::Move, 1.0),
    control("收起", KeyAction::Hide, 1.0),
    command("←", "left", 1.25),
    command("↓", "down", 1.25),
    command("→", "right", 1.25),
];

const PRIMARY_LETTERS: [&[Cap]; 5] = [
    BOTTOM_LETTERS[0],
    BOTTOM_LETTERS[1],
    BOTTOM_LETTERS[2],
    BOTTOM_LETTERS[3],
    &PRIMARY_FOOT,
];

const PRIMARY_FUNCTIONS: [&[Cap]; 5] = [
    BOTTOM_FUNCTIONS[0],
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
        command("Menu", "menu", 2.),
        gap(7.),
        command("Delete", "delete", 2.),
        command("End", "end", 2.),
        command("PgDn", "page_down", 2.),
    ],
    &[
        modifier("Shift", Modifier::Shift, 2.25),
        gap(10.25),
        command("↑", "up", 1.25),
    ],
    &PRIMARY_FOOT,
];

fn shortcut(action: KeyAction) -> &'static str {
    match action {
        KeyAction::Key("backspace") => "X",
        KeyAction::Key("left") => "LB",
        KeyAction::Key("right") => "RB",
        KeyAction::Modifier(Modifier::Shift) => "LT",
        KeyAction::Layer => "RT",
        KeyAction::Hide => "B",
        _ => "",
    }
}
struct Key {
    view: Keycap,
    action: KeyAction,
}

impl Key {
    fn new(cap: Cap, x: f32, top: f32, height: f32, primary: bool, functions: bool) -> Self {
        Self {
            view: Keycap {
                left: x / 15.,
                top,
                cap_width: (cap.width - 0.095) / 15.,
                cap_height: height,
                label: if functions && matches!(cap.action, KeyAction::Layer) {
                    "ABC"
                } else {
                    cap.legend
                }
                .into(),
                shortcut: if primary { shortcut(cap.action) } else { "" }.into(),
                icon: match cap.action {
                    KeyAction::Move => "move",
                    KeyAction::Hide => "hide",
                    _ => "",
                }
                .into(),
                shifted: cap.shifted.into(),
                modifier: match cap.action {
                    KeyAction::Modifier(Modifier::Shift) => 1,
                    KeyAction::Modifier(Modifier::Ctrl) => 2,
                    KeyAction::Modifier(Modifier::Alt) => 3,
                    _ => 0,
                },
                command: cap.legend.chars().count() > 1,
            },
            action: cap.action,
        }
    }
}

pub struct Layout(Vec<Key>);

impl Layout {
    pub fn bottom(functions: bool) -> Self {
        Self::new(false, functions)
    }

    pub(super) fn primary(functions: bool) -> Self {
        Self::new(true, functions)
    }

    /// Local single-line editor. No application, layer or shortcut keys.
    pub fn single_line() -> Self {
        const FOOT: &[Cap] = &[
            command("←", "left", 2.),
            command("空格", "space", 11.),
            command("→", "right", 2.),
        ];
        let mut rows = BOTTOM_LETTERS;
        rows[4] = FOOT;
        Self::rows(rows, false, false, |cap| match cap.action {
            KeyAction::Key("tab") => command("收起", "hide", cap.width),
            KeyAction::Key("up") => command("清空", "clear", cap.width),
            _ => cap,
        })
    }

    fn new(primary: bool, functions: bool) -> Self {
        let rows = match (primary, functions) {
            (false, false) => BOTTOM_LETTERS,
            (false, true) => BOTTOM_FUNCTIONS,
            (true, false) => PRIMARY_LETTERS,
            (true, true) => PRIMARY_FUNCTIONS,
        };
        Self::rows(rows, primary, functions, |cap| cap)
    }

    fn rows(rows: [&[Cap]; 5], primary: bool, functions: bool, map: impl Fn(Cap) -> Cap) -> Self {
        let mut keys = Vec::new();
        for (row, caps) in rows.iter().enumerate() {
            let top = row as f32 / 5.;
            let mut x = 0.;
            for cap in *caps {
                if !matches!(cap.action, KeyAction::Gap) {
                    keys.push(Key::new(map(*cap), x, top, 0.185, primary, functions));
                }
                x += cap.width;
            }
        }
        Self(keys)
    }

    pub fn caps(&self) -> Vec<Keycap> {
        self.0.iter().map(|key| key.view.clone()).collect()
    }

    pub fn initial(&self) -> usize {
        self.find(KeyAction::Key("f"))
            .or_else(|| self.find(KeyAction::Key("f1")))
            .expect("letter or function layout")
    }

    pub(super) fn hit(&self, x: f32, y: f32) -> Option<usize> {
        self.0.iter().position(|key| {
            let cap = &key.view;
            x >= cap.left
                && x < cap.left + cap.cap_width
                && y >= cap.top
                && y < cap.top + cap.cap_height
        })
    }

    pub(super) fn action(&self, index: usize) -> Option<KeyAction> {
        self.0.get(index).map(|key| key.action)
    }

    pub(super) fn find(&self, action: KeyAction) -> Option<usize> {
        self.0.iter().position(|key| key.action == action)
    }

    pub fn step(&self, index: usize, direction: Nav) -> usize {
        let Some(current) = self.0.get(index).map(|key| &key.view) else {
            return index;
        };
        let center = |cap: &Keycap| cap.left + cap.cap_width * 0.5;
        let x = center(current);
        self.0
            .iter()
            .enumerate()
            .filter_map(|(index, key)| {
                let cap = &key.view;
                let dx = center(cap) - x;
                let dy = cap.top - current.top;
                let cost = match direction {
                    Nav::Left if dy == 0. && dx < 0. => (-dx, 0.),
                    Nav::Right if dy == 0. && dx > 0. => (dx, 0.),
                    Nav::Up if dy < 0. => (-dy, dx.abs()),
                    Nav::Down if dy > 0. => (dy, dx.abs()),
                    _ => return None,
                };
                Some((index, cost))
            })
            .min_by(|a, b| {
                a.1 .0
                    .total_cmp(&b.1 .0)
                    .then_with(|| a.1 .1.total_cmp(&b.1 .1))
            })
            .map_or(index, |(index, _)| index)
    }
}

pub fn text_key(code: &str, shifted: bool) -> Option<char> {
    let cap = BOTTOM_LETTERS
        .iter()
        .flat_map(|row| row.iter())
        .find(|cap| matches!(cap.action, KeyAction::Key(key) if key == code))?;
    let label = if shifted && !cap.shifted.is_empty() {
        cap.shifted
    } else {
        cap.legend
    };
    (label.len() == 1).then(|| label.as_bytes()[0] as char)
}
