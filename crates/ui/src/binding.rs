use wdeck_protocol::{Field, Page};

const PAGE: &str = "layout.binding";
const PREFIX: &str = "layout.binding.";

pub(crate) fn is_picker(id: &str) -> bool {
    id == PAGE
}

pub(crate) fn is_tab(field: &Field) -> bool {
    field.key.starts_with("layout.binding.tab.")
}

pub(crate) fn selected_tab(page: &Page) -> Option<&str> {
    page.fields
        .iter()
        .find(|field| is_tab(field) && field.value == "selected")
        .map(|field| field.key.as_str())
}

pub(crate) fn is_target(field: &Field) -> bool {
    part(field).is_some_and(|(category, _)| category != "tab")
}

pub(crate) fn is_mouse(field: &Field) -> bool {
    matches!(part(field), Some(("mouse" | "scroll", _)))
}

fn part(field: &Field) -> Option<(&str, &str)> {
    field.key.strip_prefix(PREFIX)?.split_once('.')
}

pub(crate) fn style(field: &Field) -> &'static str {
    match part(field) {
        Some(("tab", _)) => "tab",
        Some(("key", _)) => "keycap",
        Some(_) => "target",
        None => "utility",
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Cell {
    pub left: f32,
    pub width: f32,
}

impl Cell {
    pub fn center(self) -> f32 {
        self.left + self.width / 2.
    }
}

// The same key positions feed rendering, hit testing and directional focus.
// Only the binding picker uses physical spacing inside a Flow row.
pub(crate) fn cells(fields: &[Field], width: f32, gap: f32) -> Vec<Cell> {
    if is_mouse(&fields[0]) {
        return fields
            .iter()
            .map(|field| mouse_cell(field, width))
            .collect();
    }
    let kind = part(&fields[0]);
    let (limit, slots) = match kind {
        Some(("key", _)) => (940., 15.),
        Some(("pad", _)) => (720., 9.),
        Some(("system", _)) => (850., fields.len() as f32),
        Some(("tab", _)) => (640., fields.len() as f32),
        _ => (fields.len() as f32 * 221., fields.len() as f32),
    };
    let span = width.min(limit);
    let pitch = span / slots;
    let gap = gap.min(pitch / 4.);
    let edge = (width - span + gap) / 2.;
    let mut next = match kind {
        Some(("key", "A")) => 1.75,
        _ => 0.,
    };
    fields
        .iter()
        .enumerate()
        .map(|(index, field)| {
            let (_, name) = part(field).unwrap_or_default();
            let (start, size) = match kind {
                Some(("key", "Escape")) => {
                    let position = index as f32;
                    let split = if index == 0 {
                        0.
                    } else {
                        ((index - 1) / 4 + 1) as f32 * 0.5
                    };
                    (position + split, 1.)
                }
                Some(("key", "Insert" | "Delete" | "Up" | "Left")) => (function_position(name), 1.),
                Some(("key", _)) => {
                    let size = match name {
                        "Backspace" => 2.,
                        "Tab" | "Backslash" | "Control" | "RightControl" => 1.5,
                        "Enter" | "Shift" => 2.25,
                        "RightShift" => 2.75,
                        "Super" | "Alt" | "RightAlt" => 1.25,
                        "Space" => 6.75,
                        _ => 1.,
                    };
                    if name == "RightControl" {
                        next = 13.5;
                    }
                    let start = next;
                    next += size;
                    (start, size)
                }
                Some(("pad", _)) => (gamepad_position(name), 1.),
                _ => (index as f32, 1.),
            };
            Cell {
                left: edge + start * pitch,
                width: size * pitch - gap,
            }
        })
        .collect()
}

pub(crate) fn mouse_body(width: f32) -> Cell {
    mouse_geometry(width, -0.17, 0.33)
}

fn mouse_cell(field: &Field, width: f32) -> Cell {
    let (center, size) = match part(field) {
        Some(("mouse", "Left")) => (-0.27, 0.09),
        Some(("mouse", "Middle")) => (-0.17, 0.09),
        Some(("mouse", "Right")) => (-0.07, 0.09),
        Some(("mouse", _)) => (-0.32, 0.14),
        Some(("scroll", "left")) => (0.10, 0.15),
        Some(("scroll", "right")) => (0.36, 0.15),
        _ => (0.23, 0.15),
    };
    mouse_geometry(width, center, size)
}

fn mouse_geometry(width: f32, center: f32, size: f32) -> Cell {
    let span = width.min(630.);
    Cell {
        left: width / 2. + span * (center - size / 2.),
        width: span * size,
    }
}

fn gamepad_position(button: &str) -> f32 {
    match button {
        "LeftTrigger" | "Left" => 0.,
        "LeftShoulder" | "Up" | "Down" | "LeftStick" => 1.,
        "Right" | "BackLeft" => 2.,
        "Select" => 3.,
        "Start" => 5.,
        "West" | "BackRight" => 6.,
        "RightShoulder" | "North" | "South" | "RightStick" => 7.,
        "RightTrigger" | "East" => 8.,
        _ => 4.,
    }
}

fn function_position(key: &str) -> f32 {
    match key {
        "Insert" | "Delete" => 3.,
        "Home" | "End" => 4.,
        "PageUp" | "PageDown" => 5.,
        "Menu" => 7.5,
        "Left" => 9.5,
        "Up" | "Down" => 10.5,
        "Right" => 11.5,
        _ => 0.,
    }
}
