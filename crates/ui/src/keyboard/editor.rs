use super::{layout, Modifiers};
use crate::Deck;
use slint::{
    platform::{Key, WindowEvent},
    ComponentHandle, SharedString,
};

pub(super) fn insert(w: &Deck, text: SharedString) {
    w.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    w.window().dispatch_event(WindowEvent::KeyReleased { text });
}

pub(crate) fn type_key(w: &Deck, code: &str, modifiers: Modifiers) {
    let key = match code {
        "backspace" => Some(Key::Backspace),
        "delete" => Some(Key::Delete),
        "insert" => Some(Key::Insert),
        "left" => Some(Key::LeftArrow),
        "right" => Some(Key::RightArrow),
        "up" => Some(Key::UpArrow),
        "down" => Some(Key::DownArrow),
        "home" => Some(Key::Home),
        "end" => Some(Key::End),
        "page_up" => Some(Key::PageUp),
        "page_down" => Some(Key::PageDown),
        // The dialog has one input. Tab has no insertion or focus target.
        "tab" => return,
        _ => None,
    };
    let text: SharedString = if let Some(key) = key {
        key.into()
    } else if code == "space" {
        " ".into()
    } else if let Some(c) = layout::text_key(code, modifiers.shift) {
        c.into()
    } else {
        return;
    };
    let mods = [
        modifiers.ctrl.then_some(Key::ControlR),
        modifiers.alt.then_some(Key::Alt),
        modifiers.shift.then_some(Key::ShiftR),
    ];
    let window = w.window();
    for key in mods.into_iter().flatten() {
        window.dispatch_event(WindowEvent::KeyPressed { text: key.into() });
    }
    window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    window.dispatch_event(WindowEvent::KeyReleased { text });
    for key in mods.into_iter().rev().flatten() {
        window.dispatch_event(WindowEvent::KeyReleased { text: key.into() });
    }
}
