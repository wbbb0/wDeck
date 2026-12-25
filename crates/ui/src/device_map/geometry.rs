use super::*;

#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub(super) enum Face {
    #[default]
    Front,
    Top,
    Rear,
}
impl Face {
    pub(super) fn next(self) -> Self {
        match self {
            Self::Front => Self::Top,
            Self::Top => Self::Rear,
            Self::Rear => Self::Front,
        }
    }
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Front => "正面",
            Self::Top => "顶部",
            Self::Rear => "背面",
        }
    }
    pub(super) fn aspect(self, device: DeviceKind) -> f32 {
        match self {
            Self::Top => 0.30,
            Self::Front if device == DeviceKind::PocketDs => 0.84,
            _ => 0.46,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Part {
    pub id: &'static str,
    pub label: &'static str,
    pub title: Option<&'static str>,
    pub shape: &'static str,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}
impl Part {
    pub(super) fn item(self, page: &Page) -> Option<&MapItem> {
        if self.id.is_empty() || !page.field(self.id)?.checked("") {
            return None;
        }
        page.device_map
            .as_ref()?
            .items
            .iter()
            .find(|item| item.key == self.id)
    }
    pub(super) fn score(self, to: Self, nav: Nav, aspect: f32) -> Option<f32> {
        let x = to.x - self.x;
        let y = (to.y - self.y) * aspect;
        let (along, across) = match nav {
            Nav::Left => (-x, y),
            Nav::Right => (x, y),
            Nav::Up => (-y, x),
            Nav::Down => (y, x),
            _ => return None,
        };
        // Allow the diagonal steps of a diamond but do not move to a
        // different row when already at the outside edge.
        (along > 0.001 && across.abs() <= along * 1.25).then_some(along + across.abs() * 1.45)
    }
}

// A part without a field reference is decorative. This keeps Home, the
// sidebar, power and volume outside both focus navigation and pointer input.
pub(super) fn parts(device: DeviceKind, face: Face) -> impl Iterator<Item = Part> + Clone {
    use std::sync::OnceLock;
    static FACES: [[OnceLock<Vec<Part>>; 3]; 3] = [const { [const { OnceLock::new() }; 3] }; 3];
    let index = match device {
        DeviceKind::PocketDs => 0,
        DeviceKind::Odin3 => 1,
        DeviceKind::Generic => 2,
    };
    FACES[index][face as usize]
        .get_or_init(|| geometry(device, face))
        .iter()
        .copied()
}

fn geometry(device: DeviceKind, face: Face) -> Vec<Part> {
    let ds = device == DeviceKind::PocketDs;
    let odin = device == DeviceKind::Odin3;
    let aspect = face.aspect(device);
    let mut keys = Vec::with_capacity(24);
    let mut add = |id, label, shape, x, y, w, h, title| {
        keys.push(Part {
            id,
            label,
            shape,
            x,
            y,
            w,
            h,
            title,
        })
    };
    macro_rules! key {
        ($id:literal, $label:expr, $shape:expr, $x:expr, $y:expr, $w:expr, $h:expr, $title:expr) => {
            add(
                concat!("layout.button.", $id),
                $label,
                $shape,
                $x,
                $y,
                $w,
                $h,
                Some($title),
            )
        };
    }
    match face {
        Face::Top => {
            key!(
                "LeftTrigger",
                "LT",
                "trigger",
                0.135,
                0.27,
                0.19,
                0.36,
                "左扳机"
            );
            key!(
                "RightTrigger",
                "RT",
                "trigger",
                0.865,
                0.27,
                0.19,
                0.36,
                "右扳机"
            );
            key!(
                "LeftShoulder",
                "LB",
                "shoulder",
                0.135,
                0.72,
                0.19,
                0.36,
                "左肩键"
            );
            key!(
                "RightShoulder",
                "RB",
                "shoulder",
                0.865,
                0.72,
                0.19,
                0.36,
                "右肩键"
            );
            if ds {
                key!("BackLeft", "LC", "pill", 0.28, 0.31, 0.08, 0.24, "左功能键");
                key!(
                    "BackRight",
                    "RC",
                    "pill",
                    0.72,
                    0.31,
                    0.08,
                    0.24,
                    "右功能键"
                );
            }
        }
        Face::Rear => {
            if odin {
                key!("BackRight", "R", "paddle", 0.18, 0.51, 0.12, 0.42, "右背键");
                key!("BackLeft", "L", "paddle", 0.82, 0.51, 0.12, 0.42, "左背键");
            }
        }
        Face::Front => {
            let (lx, rx, upper, lower) = match device {
                DeviceKind::PocketDs => (0.108, 0.892, 0.513, 0.72),
                DeviceKind::Odin3 => (0.11, 0.89, 0.242, 0.618),
                DeviceKind::Generic => (0.16, 0.84, 0.275, 0.662),
            };
            let step = 0.061;
            let rise = step / aspect;
            let w = 0.064;
            let h = w / aspect;
            key!("South", "A", "round", rx, upper + rise, w, h, "面键");
            key!("East", "B", "round", rx + step, upper, w, h, "面键");
            key!("West", "X", "round", rx - step, upper, w, h, "面键");
            key!("North", "Y", "round", rx, upper - rise, w, h, "面键");
            let dx = if ds || odin { lx } else { 0.29 };
            let right = if ds || odin { rx } else { 0.71 };
            let w = 0.057;
            let h = w / aspect;
            key!("Up", "↑", "direction", dx, lower - rise, w, h, "十字键");
            key!("Down", "↓", "direction", dx, lower + rise, w, h, "十字键");
            key!("Left", "←", "direction", dx - step, lower, w, h, "十字键");
            key!("Right", "→", "direction", dx + step, lower, w, h, "十字键");
            for (id, label, x, y) in [
                ("layout.stick.left", "LS", lx, upper),
                ("layout.stick.right", "RS", right, lower),
            ] {
                add(id, label, "stick", x, y, 0.134, 0.134 / aspect, None);
            }
            // Separate thumb presses use adjacent callouts, never overlapping
            // the axis targets. They remain reachable by controller and touch.
            let (a, b) = if ds || odin {
                (0.269, 0.731)
            } else {
                (0.34, 0.66)
            };
            key!(
                "LeftStick",
                "L3",
                "pill",
                a,
                upper,
                0.078,
                0.054 / aspect,
                "左摇杆按下"
            );
            key!(
                "RightStick",
                "R3",
                "pill",
                b,
                lower,
                0.078,
                0.054 / aspect,
                "右摇杆按下"
            );
            if ds {
                key!("Select", "▣", "mini", 0.078, 0.905, 0.05, 0.06, "视图键");
                add("", "≡", "mini", 0.15, 0.868, 0.054, 0.064, None);
                add("", "AYA", "mini", 0.85, 0.868, 0.057, 0.068, None);
                key!("Start", "Ⅱ", "mini", 0.922, 0.905, 0.05, 0.06, "菜单键");
                // The left rocker has two independently reported directions.
                key!("Share", "▤", "pill", 0.247, 0.954, 0.061, 0.055, "分享键");
                key!("Dots", "···", "pill", 0.314, 0.954, 0.061, 0.055, "三点键");
                key!("Extra", "≋", "pill", 0.411, 0.954, 0.084, 0.055, "附加键");
                add("", "", "power", 0.606, 0.954, 0.09, 0.055, None);
                add("", "−  +", "pill", 0.735, 0.954, 0.125, 0.055, None);
            } else {
                let (x, y) = if odin { (0.155, 0.898) } else { (0.393, 0.262) };
                key!("Select", "−", "mini", x, y, 0.057, 0.057 / aspect, "视图键");
                key!(
                    "Start",
                    "≡",
                    "mini",
                    1. - x,
                    y,
                    0.057,
                    0.057 / aspect,
                    "菜单键"
                );
                let (x, y) = if odin { (0.060, 0.898) } else { (0.453, 0.44) };
                add("", "⌂", "mini", x, y, 0.055, 0.055 / aspect, None);
                add("", "···", "mini", 1. - x, y, 0.055, 0.055 / aspect, None);
            }
        }
    }
    keys
}
