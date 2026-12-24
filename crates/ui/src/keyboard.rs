use crate::{strings, Deck};
use wdeck_protocol::Nav;

pub(crate) const PASTE_KEY: usize = 51;

#[derive(Default)]
pub struct Keyboard {
    pub shifted: bool,
    pub index: usize,
}
pub const KEYS: [&str; 60] = [
    "1", "2", "3", "4", "5", "6", "7", "8", "9", "0", "-", "⌫", "q", "w", "e", "r", "t", "y", "u",
    "i", "o", "p", "[", "]", "a", "s", "d", "f", "g", "h", "j", "k", "l", ";", "'", "↵", "⇧", "z",
    "x", "c", "v", "b", "n", "m", ",", ".", "/", "\\", "Esc", "Ctrl", "Alt", "Tab", "空格", "空格",
    "=", "\u{60}", "←", "↑", "↓", "→",
];
fn text(i: usize, shift: bool) -> String {
    match i {
        52 | 53 => " ".into(),
        _ if !shift => KEYS[i].into(),
        _ if KEYS[i].len() == 1 => {
            let k = KEYS[i].chars().next().unwrap();
            if let Some(n) = "1234567890-[];',./\\=\u{60}".find(k) {
                "!@#$%^&*()_{}:\"<>?|+~".chars().nth(n).unwrap().to_string()
            } else {
                k.to_ascii_uppercase().to_string()
            }
        }
        _ => KEYS[i].into(),
    }
}
impl Keyboard {
    pub fn show(&self, w: &Deck) {
        let keys: Vec<_> = (0..60)
            .map(|i| match i {
                PASTE_KEY if !w.get_secret() => "粘贴".to_owned(),
                51..=53 => "空格".to_owned(),
                35 => "确定".to_owned(),
                48 => "取消".to_owned(),
                49 => "清空".to_owned(),
                50 => "删除".to_owned(),
                _ => text(i, self.shifted),
            })
            .collect();
        w.set_shifted(self.shifted);
        w.set_keys(strings(&keys));
        w.set_key_index(self.index as i32);
    }
    pub fn navigate(&mut self, nav: Nav, w: &Deck) -> Option<usize> {
        let i = self.index;
        self.index = match nav {
            Nav::Left => i / 12 * 12 + (i % 12 + 11) % 12,
            Nav::Right => i / 12 * 12 + (i % 12 + 1) % 12,
            Nav::Up => (i + 48) % 60,
            Nav::Down => (i + 12) % 60,
            Nav::A => return Some(i),
            Nav::B => return Some(48),
            Nav::X => return Some(11),
            Nav::Y => return Some(35),
            Nav::Rb => return Some(36),
            Nav::Lb => return Some(52),
            Nav::Lt if !w.get_secret() => return Some(PASTE_KEY),
            _ => return None,
        };
        w.set_key_index(self.index as i32);
        None
    }
    pub fn type_key(&mut self, i: usize, w: &Deck) {
        use slint::platform::{Key, WindowEvent};
        use slint::ComponentHandle;
        if i >= 60 {
            return;
        }
        let k: slint::SharedString = match i {
            PASTE_KEY if !w.get_secret() => {
                w.set_paste_request(!w.get_paste_request());
                return;
            }
            36 => {
                self.shifted = !self.shifted;
                self.show(w);
                return;
            }
            49 => {
                w.set_value("".into());
                return;
            }
            11 => Key::Backspace.into(),
            50 => Key::Delete.into(),
            51 => " ".into(),
            56 => Key::LeftArrow.into(),
            57 => Key::Home.into(),
            58 => Key::End.into(),
            59 => Key::RightArrow.into(),
            _ => text(i, self.shifted).into(),
        };
        w.window()
            .dispatch_event(WindowEvent::KeyPressed { text: k.clone() });
        w.window()
            .dispatch_event(WindowEvent::KeyReleased { text: k });
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn soft_keys_match() {
        for i in 0..60 {
            assert!(!text(i, true).is_empty());
        }
        assert_eq!(text(10, true), "_");
        assert_eq!(text(45, true), ">");
        assert_eq!(text(54, true), "+");
        assert_eq!(text(55, true), "~");
    }
}
