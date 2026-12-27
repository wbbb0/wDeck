use super::*;

#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub(super) enum Face {
    #[default]
    Front,
    Top,
    Rear,
}
impl Face {
    pub(super) const ALL: [Self; 3] = [Self::Front, Self::Top, Self::Rear];

    pub(super) fn id(self) -> &'static str {
        match self {
            Self::Front => "front",
            Self::Top => "top",
            Self::Rear => "rear",
        }
    }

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
            Self::Top if device == DeviceKind::PocketDs => 0.184,
            Self::Top if matches!(device, DeviceKind::Odin3 | DeviceKind::Ally) => 0.16,
            Self::Top => 0.30,
            _ if device == DeviceKind::Odin3 => 0.40,
            _ if device == DeviceKind::Ally => 0.43,
            Self::Front if device == DeviceKind::PocketDs => 1.055,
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
    // The keycap stays at its physical position. This separate target is
    // shared by rendering, pointer hit testing and direction navigation.
    pub callout: Option<(f32, f32, f32)>,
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
    pub(super) fn tag(self) -> &'static str {
        match self.id {
            "layout.button.Select" => "视图",
            "layout.button.Start" => "菜单",
            "layout.button.Share" => "分享",
            "layout.button.Dots" => "三点",
            "layout.button.Extra" => "附加",
            _ => self.label,
        }
    }

    fn center(self) -> (f32, f32) {
        self.callout.map_or((self.x, self.y), |(x, y, _)| (x, y))
    }
    pub(super) fn score(self, to: Self, nav: Nav, aspect: f32) -> Option<f32> {
        let (sx, sy) = self.center();
        let (tx, ty) = to.center();
        let x = tx - sx;
        let y = (ty - sy) * aspect;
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
    static FACES: [[OnceLock<Vec<Part>>; 3]; 4] = [const { [const { OnceLock::new() }; 3] }; 4];
    let index = match device {
        DeviceKind::PocketDs => 0,
        DeviceKind::Odin3 => 1,
        DeviceKind::Generic => 2,
        DeviceKind::Ally => 3,
    };
    FACES[index][face as usize]
        .get_or_init(|| geometry(device, face))
        .iter()
        .copied()
}

fn geometry(device: DeviceKind, face: Face) -> Vec<Part> {
    let ds = device == DeviceKind::PocketDs;
    let odin = device == DeviceKind::Odin3;
    let ally = device == DeviceKind::Ally;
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
            callout: None,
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
            // Looking past the display, keep left/right in the player's frame.
            let (edge, width, trigger_y, trigger_h, bumper_y, bumper_h) = match device {
                DeviceKind::PocketDs => (0.068, 0.126, 0.20, 0.37, 0.511, 0.18),
                DeviceKind::Odin3 => (0.103, 0.162, 0.246, 0.40, 0.679, 0.27),
                DeviceKind::Ally => (0.106, 0.16, 0.244, 0.39, 0.669, 0.29),
                DeviceKind::Generic => (0.135, 0.19, 0.27, 0.36, 0.72, 0.36),
            };
            key!(
                "LeftTrigger",
                "LT",
                "trigger",
                edge,
                trigger_y,
                width,
                trigger_h,
                "左扳机"
            );
            key!(
                "RightTrigger",
                "RT",
                "trigger",
                1. - edge,
                trigger_y,
                width,
                trigger_h,
                "右扳机"
            );
            key!(
                "LeftShoulder",
                "LB",
                "shoulder",
                edge,
                bumper_y,
                width,
                bumper_h,
                "左肩键"
            );
            key!(
                "RightShoulder",
                "RB",
                "shoulder",
                1. - edge,
                bumper_y,
                width,
                bumper_h,
                "右肩键"
            );
            if ds {
                key!(
                    "BackLeft",
                    "LC",
                    "pill",
                    0.174,
                    bumper_y,
                    0.055,
                    0.173,
                    "左功能键"
                );
                key!(
                    "BackRight",
                    "RC",
                    "pill",
                    0.826,
                    bumper_y,
                    0.055,
                    0.173,
                    "右功能键"
                );
            } else if ally {
                add("", "−   +", "volume", 0.622, 0.68, 0.09, 0.15, None);
                add("", "", "power", 0.755, 0.68, 0.061, 0.15, None);
            } else if odin {
                add("", "−   +", "volume", 0.601, 0.68, 0.09, 0.15, None);
                add("", "", "power", 0.706, 0.68, 0.061, 0.15, None);
            }
        }
        Face::Rear => {
            if odin || ally {
                key!(
                    "BackRight",
                    if ally { "M1" } else { "R" },
                    "paddle",
                    0.174,
                    0.567,
                    0.057,
                    0.171,
                    "右背键"
                );
                key!(
                    "BackLeft",
                    if ally { "M2" } else { "L" },
                    "paddle",
                    0.826,
                    0.567,
                    0.057,
                    0.171,
                    "左背键"
                );
            }
        }
        Face::Front => {
            let (lx, rx, upper, lower) = match device {
                DeviceKind::PocketDs => (0.103, 0.897, 0.605, 0.757),
                DeviceKind::Odin3 => (0.099, 0.897, 0.276, 0.626),
                DeviceKind::Ally => (0.089, 0.911, 0.325, 0.65),
                DeviceKind::Generic => (0.16, 0.84, 0.275, 0.662),
            };
            let step = if odin || ally {
                0.038
            } else if ds {
                0.047
            } else {
                0.061
            };
            let rise = step / aspect;
            let w = if odin || ally {
                0.038
            } else if ds {
                0.05
            } else {
                0.064
            };
            let h = w / aspect;
            key!("South", "A", "round", rx, upper + rise, w, h, "面键");
            key!("East", "B", "round", rx + step, upper, w, h, "面键");
            key!("West", "X", "round", rx - step, upper, w, h, "面键");
            key!("North", "Y", "round", rx, upper - rise, w, h, "面键");
            let dx = if ally {
                0.137
            } else if odin {
                0.118
            } else if ds {
                lx
            } else {
                0.29
            };
            let right = if ally {
                0.863
            } else if odin {
                0.882
            } else if ds {
                rx
            } else {
                0.71
            };
            let step = if odin || ally {
                0.033
            } else if ds {
                step
            } else {
                0.057
            };
            let rise = step / aspect;
            let w = if odin || ally {
                0.033
            } else if ds {
                0.047
            } else {
                0.057
            };
            let h = w / aspect;
            key!("Up", "↑", "direction", dx, lower - rise, w, h, "十字键");
            key!("Down", "↓", "direction", dx, lower + rise, w, h, "十字键");
            key!("Left", "←", "direction", dx - step, lower, w, h, "十字键");
            key!("Right", "→", "direction", dx + step, lower, w, h, "十字键");
            let diameter = if ally {
                0.093
            } else if odin {
                0.11
            } else {
                0.134
            };
            for (id, label, x, y) in [
                ("layout.stick.left", "LS", lx, upper),
                ("layout.stick.right", "RS", right, lower),
            ] {
                add(id, label, "stick", x, y, diameter, diameter / aspect, None);
            }
            // Logical presses share the stick center, with distinct focus targets.
            key!(
                "LeftStick",
                "L3",
                "press",
                lx,
                upper,
                diameter,
                0.,
                "左摇杆按下"
            );
            key!(
                "RightStick",
                "R3",
                "press",
                right,
                lower,
                diameter,
                0.,
                "右摇杆按下"
            );
            if ds {
                key!(
                    "Select",
                    "▣",
                    "mini",
                    0.079,
                    0.908,
                    0.037,
                    0.037 / aspect,
                    "视图键"
                );
                add("", "≡", "mini", 0.138, 0.873, 0.042, 0.042 / aspect, None);
                add("", "AYA", "mini", 0.862, 0.873, 0.046, 0.046 / aspect, None);
                key!(
                    "Start",
                    "Ⅱ",
                    "mini",
                    0.921,
                    0.908,
                    0.037,
                    0.037 / aspect,
                    "菜单键"
                );
                key!(
                    "Share",
                    "▤",
                    "rocker-left",
                    0.231,
                    0.967,
                    0.051,
                    0.027,
                    "分享键"
                );
                key!(
                    "Dots",
                    "···",
                    "rocker-right",
                    0.282,
                    0.967,
                    0.051,
                    0.027,
                    "三点键"
                );
                key!("Extra", "≋", "pill", 0.391, 0.967, 0.066, 0.027, "附加键");
                add("", "", "power", 0.604, 0.967, 0.074, 0.029, None);
                add("", "−   +", "volume", 0.731, 0.967, 0.106, 0.027, None);
            } else {
                let (x, y, size, shape) = if ally {
                    (0.178, 0.169, 0.031, "mini")
                } else if odin {
                    (0.157, 0.113, 0.022, "square")
                } else {
                    (0.393, 0.262, 0.057, "mini")
                };
                key!(
                    "Select",
                    if odin || ally { "□" } else { "−" },
                    shape,
                    x,
                    y,
                    size,
                    size / aspect,
                    "视图键"
                );
                key!(
                    "Start",
                    if odin { "▷" } else { "≡" },
                    shape,
                    1. - x,
                    y,
                    size,
                    size / aspect,
                    "菜单键"
                );
                let (x, y, size) = if ally {
                    (0.178, 0.302, 0.031)
                } else if odin {
                    (0.157, 0.85, 0.028)
                } else {
                    (0.453, 0.44, 0.055)
                };
                add(
                    "",
                    if ally { "···" } else { "⌂" },
                    "mini",
                    x,
                    y,
                    size,
                    size / aspect,
                    None,
                );
                add(
                    "",
                    if ally { "⌂" } else { "···" },
                    "mini",
                    1. - x,
                    y,
                    size,
                    size / aspect,
                    None,
                );
            }
        }
    }
    for p in &mut keys {
        p.callout = match (face, p.id) {
            (Face::Front, "layout.button.LeftStick") => Some((
                if ds { 0.297 } else { 0.285 },
                if ally { 0.517 } else { p.y },
                0.108,
            )),
            (Face::Front, "layout.button.RightStick") => {
                Some((if ds || odin || ally { 0.703 } else { 0.527 }, p.y, 0.108))
            }
            (Face::Front, "layout.button.Select") if ds => Some((-0.089, p.y, 0.139)),
            (Face::Front, "layout.button.Start") if ds => Some((1.089, p.y, 0.139)),
            (Face::Front, "layout.button.Select") if odin || ally => Some((0.286, -0.085, 0.108)),
            (Face::Front, "layout.button.Start") if odin || ally => Some((0.714, -0.085, 0.108)),
            (Face::Front, "layout.button.Share") => Some((0.274, 0.868, 0.148)),
            (Face::Front, "layout.button.Dots") => Some((0.453, 0.868, 0.148)),
            (Face::Front, "layout.button.Extra") => Some((0.632, 0.868, 0.148)),
            (Face::Rear, "layout.button.BackLeft") => Some((0.704, p.y, 0.096)),
            (Face::Rear, "layout.button.BackRight") => Some((0.296, p.y, 0.096)),
            (Face::Top, "layout.button.BackLeft" | "layout.button.BackRight") => {
                Some((p.x, 1.31, 0.105))
            }
            _ => None,
        };
    }
    keys
}
