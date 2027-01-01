//! One passive presentation for the editor and the current overlay owner.
//! Session supplies already validated readings. Nothing here samples a target,
//! opens a window, injects input, or advances a frame or focus generation.
use crate::{
    model, sync_rows, Deck, DirectionData, DirectionLine, HudArea, HudData, HudReading, HudRect,
};
use slint::{ComponentHandle, Image, Rgba8Pixel, SharedPixelBuffer, Timer, TimerMode};
use std::time::Duration;
use wdeck_protocol::{
    DirectionHint, DirectionStep, HudDock, HudEditor, HudItem, HudLayout, HudSample, HudView,
    KeyboardEdge,
};

#[cfg(test)]
mod tests;

fn reading(item: HudItem, sample: &HudSample) -> Option<i64> {
    match item {
        HudItem::Fps => sample.fps_tenths.map(i64::from),
        HudItem::FrameTime => sample.frame_us.map(i64::from),
        HudItem::Gpu => sample.gpu_percent.map(i64::from),
        HudItem::GpuFrame => sample.gpu_frame_us.map(i64::from),
        HudItem::Cpu => sample.cpu_percent.map(i64::from),
        HudItem::Queue => sample.queue_ms_per_sec.map(i64::from),
        HudItem::Temperature => sample.temperature_tenths_c.map(i64::from),
        HudItem::Battery => sample.battery_percent.map(i64::from),
        HudItem::CpuTemperature => sample.cpu_temperature_tenths_c.map(i64::from),
        HudItem::GpuTemperature => sample.gpu_temperature_tenths_c.map(i64::from),
    }
}

fn row(item: HudItem, sample: &HudSample) -> HudReading {
    let v = reading(item, sample);
    let value = v.map_or_else(
        || "-".into(),
        |v| match item {
            HudItem::Fps => format!("{:.1} FPS", v as f64 / 10.),
            HudItem::FrameTime | HudItem::GpuFrame => format!("{:.1} ms", v as f64 / 1000.),
            HudItem::Gpu | HudItem::Cpu | HudItem::Battery => format!("{v}%"),
            HudItem::Queue => format!("{v} ms/s"),
            HudItem::Temperature | HudItem::CpuTemperature | HudItem::GpuTemperature => {
                format!("{:.1} °C", v as f64 / 10.)
            }
        },
    );
    HudReading {
        label: item.label().into(),
        value: value.into(),
        available: v.is_some(),
    }
}

fn history(view: &HudView) -> &[u32] {
    let sample = &view.sample;
    if view.layout != HudLayout::Vertical
        || sample.frame_us.is_none()
        || sample.fps_tenths.is_none()
        || sample.intervals_us.len() < 2
    {
        return &[];
    }
    let times = &sample.intervals_us;
    &times[times.len().saturating_sub(HudSample::MAX_INTERVALS)..]
}

// One small alpha mask instead of a scene node for every historical sample.
// Keep time running left to right. Palette changes only retint the mask.
fn curve(times: &[u32]) -> (Image, slint::SharedString) {
    if times.len() < 2 {
        return (Image::default(), "-".into());
    }
    let max = f64::from(*times.iter().max().unwrap());
    let mut ceiling = 1_000_000. / 30.;
    while ceiling < max {
        ceiling *= 2.;
    }
    const WIDTH: usize = 360;
    const HEIGHT: usize = 96;
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(WIDTH as u32, HEIGHT as u32);
    let pixels = buffer.make_mut_slice();
    let y = |us: u32| 2. + (1. - f64::from(us) / ceiling) * (HEIGHT - 5) as f64;
    let mut last = y(times[0]);
    for x in 0..WIDTH {
        let t = x as f64 * (times.len() - 1) as f64 / (WIDTH - 1) as f64;
        let i = (t as usize).min(times.len() - 2);
        let next = y(times[i]) + (y(times[i + 1]) - y(times[i])) * (t - i as f64);
        let low = last.min(next) - 1.5;
        let high = last.max(next) + 1.5;
        for line in low.floor() as usize..high.ceil() as usize {
            let coverage = high.min(line as f64 + 1.) - low.max(line as f64);
            pixels[line * WIDTH + x] = Rgba8Pixel::new(255, 255, 255, (255. * coverage) as u8);
        }
        last = next;
    }
    (
        Image::from_rgba8(buffer),
        format!("{:.1} ms", ceiling / 1000.).into(),
    )
}

fn items(view: &HudView) -> &[HudItem] {
    &view.items[..view.items.len().min(view.layout.capacity())]
}

fn same_readings(a: &HudView, b: &HudView) -> bool {
    items(a)
        .iter()
        .all(|&item| reading(item, &a.sample) == reading(item, &b.sample))
}

fn same_display(a: &HudView, b: &HudView) -> bool {
    a.layout == b.layout
        && a.dock == b.dock
        && a.transparency == b.transparency
        && a.keyboard == b.keyboard
        && items(a) == items(b)
        && history(a) == history(b)
        && same_readings(a, b)
}

fn dock_edges(dock: HudDock) -> (bool, bool) {
    (
        matches!(dock, HudDock::TopRight | HudDock::BottomRight),
        matches!(dock, HudDock::BottomLeft | HudDock::BottomRight),
    )
}

fn background_alpha(view: &HudView) -> f32 {
    f32::from(100u8.saturating_sub(view.transparency)) / 100.
}

pub(crate) fn project(view: &HudView) -> HudData {
    let items = items(view);
    if items.is_empty() {
        return HudData::default();
    }
    let vertical = view.layout == HudLayout::Vertical;
    let columns = match view.layout {
        HudLayout::Horizontal => items.len(),
        HudLayout::Compact => 2.min(items.len()),
        HudLayout::Vertical => 1,
    };
    let (curve, scale_label) = curve(history(view));
    let (right, bottom) = dock_edges(view.dock);
    HudData {
        background_alpha: background_alpha(view),
        rows: model(items.iter().map(|&item| row(item, &view.sample)).collect()),
        columns: columns as i32,
        width: if vertical {
            214.
        } else {
            10. + 135. * columns as f32
        },
        height: 10. + 22. * items.len().div_ceil(columns) as f32 + if vertical { 74. } else { 0. },
        right,
        bottom,
        editor_visible: view.keyboard.is_some(),
        editor_top: view.keyboard == Some(KeyboardEdge::Top),
        vertical,
        curve,
        scale_label,
    }
}

// Only the editor calls this. Never synthesize a replacement for a missing
// live reading. The editor labels its surrounding region as an example.
pub(crate) fn preview(editor: &HudEditor) -> HudData {
    project(&HudView {
        layout: editor.layout,
        items: editor.items.clone(),
        dock: HudDock::TopLeft,
        transparency: editor.transparency,
        keyboard: None,
        sample: HudSample {
            fps_tenths: Some(600),
            frame_us: Some(16_667),
            intervals_us: vec![
                16_600, 16_420, 17_020, 16_650, 16_590, 16_710, 16_660, 18_650, 14_700, 16_810,
                16_610, 16_720, 16_650, 16_770, 16_610, 16_680,
            ],
            gpu_percent: Some(53),
            gpu_frame_us: Some(8_800),
            cpu_percent: Some(64),
            queue_ms_per_sec: Some(4),
            temperature_tenths_c: Some(352),
            battery_percent: Some(81),
            cpu_temperature_tenths_c: Some(615),
            gpu_temperature_tenths_c: Some(573),
        },
    })
}

#[derive(Default)]
pub(super) struct State {
    last: Option<Box<HudView>>,
    editor: Option<Box<HudEditor>>,
    mistake: Timer,
}

impl State {
    pub(super) fn directions(&self, w: &Deck, hint: Option<DirectionHint>) {
        self.mistake.stop();
        let mistake = hint.as_ref().is_some_and(|hint| hint.mistake);
        w.set_direction_mistake(mistake);
        if mistake {
            let weak = w.as_weak();
            self.mistake.start(
                TimerMode::SingleShot,
                Duration::from_millis(850),
                move || {
                    if let Some(w) = weak.upgrade() {
                        w.set_direction_mistake(false);
                    }
                },
            );
        }
        w.set_directions(hint.map(direction_data).unwrap_or_default());
    }

    pub(super) fn editor(&mut self, w: &Deck, editor: Option<&HudEditor>) {
        if self.editor.as_deref() != editor {
            w.set_hud_preview(editor.map(preview).unwrap_or_default());
            self.editor = editor.cloned().map(Box::new);
        }
    }

    pub(super) fn receive(&mut self, w: &Deck, next: Option<Box<HudView>>) {
        let mut next = next.filter(|view| !view.items.is_empty());
        if let Some(view) = &mut next {
            view.items.truncate(view.layout.capacity());
            let intervals = &mut view.sample.intervals_us;
            if view.layout != HudLayout::Vertical {
                *intervals = Vec::new();
            } else if intervals.len() > HudSample::MAX_INTERVALS {
                *intervals = intervals.split_off(intervals.len() - HudSample::MAX_INTERVALS);
            }
        }
        match (self.last.as_deref(), next.as_deref()) {
            (None, None) => return,
            (Some(old), Some(view)) if same_display(old, view) => return,
            (Some(old), Some(view)) if old.layout == view.layout && items(old) == items(view) => {
                let mut data = w.get_hud();
                let graph_changed = history(old) != history(view);
                let mut replace = old.dock != view.dock
                    || old.transparency != view.transparency
                    || graph_changed
                    || old.keyboard != view.keyboard;
                if !same_readings(old, view) {
                    let rows = items(view)
                        .iter()
                        .map(|&item| row(item, &view.sample))
                        .collect();
                    sync_rows(data.rows.clone(), rows, |model| {
                        data.rows = model;
                        replace = true;
                    });
                }
                if replace {
                    data.background_alpha = background_alpha(view);
                    (data.right, data.bottom) = dock_edges(view.dock);
                    data.editor_visible = view.keyboard.is_some();
                    // Keep the old edge while a top keyboard slides out.
                    if let Some(edge) = view.keyboard {
                        data.editor_top = edge == KeyboardEdge::Top;
                    }
                    if graph_changed {
                        (data.curve, data.scale_label) = curve(history(view));
                    }
                    w.set_hud(data);
                }
            }
            (_, Some(view)) => w.set_hud(project(view)),
            (_, None) => w.set_hud(HudData::default()),
        }
        self.last = next;
    }
}

fn direction_data(hint: DirectionHint) -> DirectionData {
    let mut longest = 0;
    let rows = hint
        .rows
        .into_iter()
        .map(|row| {
            longest = longest.max(row.steps.len());
            DirectionLine {
                title: row.title.into(),
                steps: model(
                    row.steps
                        .into_iter()
                        .map(|step| match step {
                            DirectionStep::Up => "↑".into(),
                            DirectionStep::Right => "→".into(),
                            DirectionStep::Down => "↓".into(),
                            DirectionStep::Left => "←".into(),
                        })
                        .collect(),
                ),
            }
        })
        .collect();
    DirectionData {
        shown: true,
        rows: model(rows),
        entered: i32::from(hint.entered),
        longest: longest as i32,
    }
}

// Use the HUD's painted position throughout its motion. Showing or filtering
// directions never moves the HUD or changes the banner's input rectangle.
pub(super) fn place_directions(area: HudArea, hud: HudRect, width: f32, height: f32) -> HudRect {
    let obstacles = [hud, area.notice, area.volume, area.feedback];
    let panel = HudArea {
        width: area.width,
        height: area.height,
        panel_width: width,
        panel_height: height,
        ..Default::default()
    };
    solve(&panel, &obstacles, &[], None)
}

fn intersects(a: &HudRect, b: &HudRect) -> bool {
    a.x < b.x + b.width && b.x < a.x + a.width && a.y < b.y + b.height && b.y < a.y + a.height
}

const GAP: f32 = 8.;

pub(super) fn place(area: HudArea) -> HudRect {
    let mut tracks: [HudRect; 14] = Default::default();
    tracks[0] = HudRect {
        x: 0.,
        y: area.height - area.footer,
        width: area.width,
        height: area.footer,
    };
    tracks[1] = area.keyboard.clone();
    tracks[2] = area.editor.clone();
    let fixed = 3;
    let mut count = fixed;
    for i in 0..9 {
        if area.close_mask & (1 << i) != 0 {
            tracks[count] = HudRect {
                x: area.controls.x + (i % 3) as f32 * area.column_pitch,
                y: area.controls.y + (i / 3) as f32 * area.pitch,
                ..area.controls
            };
            count += 1;
        }
    }
    let mut popups = [
        area.dialog.clone(),
        area.notice.clone(),
        area.feedback.clone(),
        area.volume.clone(),
    ];
    // A nested sidebar owns input throughout its slide. Release the grid's
    // reserved space from the closed pose, instead of switching between the
    // gaps between buttons as the rail moves across the covered grid.
    let grid = if count > fixed && area.side > 0. && area.sidebar_progress < 1. {
        let closed = HudArea {
            side: 0.,
            landing: HudRect::default(),
            ..area.clone()
        };
        Some(solve(&closed, &tracks[..count], &popups, None))
    } else {
        None
    };
    if area.side > 0. {
        count = fixed;
    }
    tracks[count] = HudRect {
        x: area.width - area.side,
        y: 0.,
        width: area.side,
        height: area.height,
    };
    tracks[count + 1] = area.landing.clone();
    if area.landing.height > 0. {
        // The stationary banner only participates at the closed endpoint.
        popups[1].height = 0.;
    }
    let tracks = &tracks[..count + 2];
    let mut target = solve(&area, tracks, &popups, None);
    if let Some(start) = grid {
        let mut pose = blend(&start, &target, area.sidebar_progress);
        // The interpolated pose must still clear the popup at its dock.
        pose.y = if area.bottom {
            pose.y.min(target.y)
        } else {
            pose.y.max(target.y)
        };
        target = solve(&area, tracks, &popups, Some(&pose));
    }
    if area.remaining <= 0. || area.origin.width <= 0. || target.width <= 0. {
        return target;
    }
    let pose = blend(&area.origin, &target, 1. - area.remaining);
    solve(&area, tracks, &[], Some(&pose))
}

fn blend(a: &HudRect, b: &HudRect, t: f32) -> HudRect {
    let mix = |from: f32, to: f32| from + (to - from) * t;
    HudRect {
        x: mix(a.x, b.x),
        y: mix(a.y, b.y),
        width: mix(a.width, b.width),
        height: mix(a.height, b.height),
    }
}

// Approach a popup from either side. Clear its far edge before contact
// and release along the same path when the sidebar reverses.
fn approach(rail: f32, clearance: f32, travel: f32) -> f32 {
    let distance = rail.min(travel).max(1.);
    travel * (1. - clearance / distance).clamp(0., 1.)
}

fn dock_y(area: &HudArea, width: f32, height: f32, upper: &HudRect) -> f32 {
    let left = if area.right {
        area.width - area.side - GAP - width
    } else {
        GAP
    };
    let right = left + width;
    let offset = |b: &HudRect, travel: f32| {
        if b.width <= 0. || b.height <= 0. {
            return 0.;
        }
        let clearance = (left - b.x - b.width).max(b.x - right) - GAP;
        approach(area.rail, clearance, travel)
    };
    if area.bottom {
        let edge = area.height - area.footer;
        let y = edge - GAP - height;
        let b = &area.feedback;
        // A single row can fit between feedback and the screen edge.
        if y >= b.y + b.height + GAP {
            return y;
        }
        y - offset(b, edge - b.y)
    } else {
        let below = |b: &HudRect| offset(b, b.y + b.height);
        let y = GAP + below(&area.volume).max(below(upper));
        if area.feedback.height > 0. {
            y.min((area.feedback.y - GAP - height).max(GAP))
        } else {
            y
        }
    }
}

// Prefer full size, then the position nearest the dock or moving pose.
// Coordinates are logical Palette units. No position is written back.
fn solve(
    area: &HudArea,
    tracks: &[HudRect],
    popups: &[HudRect],
    pose: Option<&HudRect>,
) -> HudRect {
    // A tall graph can run out of space between a descending notice and
    // feedback. Start moving beside the notice before the gap closes.
    let feedback = &area.feedback;
    let upper = if feedback.height > 0. && area.landing.height <= 0. {
        &area.notice
    } else {
        &area.landing
    };
    let inset = if !popups.is_empty() && feedback.height > 0. && upper.height > 0. {
        let clearance = feedback.y - upper.y - upper.height - area.panel_height - 2. * GAP;
        approach(area.rail, clearance, area.width - upper.x)
    } else {
        0.
    };
    let screen = HudRect {
        x: GAP,
        y: GAP,
        width: area.width - inset - 2. * GAP,
        height: area.height - 2. * GAP,
    };
    let (pw, ph) = pose.map_or((area.panel_width, area.panel_height), |p| {
        (p.width, p.height)
    });
    if pw <= 0. || ph <= 0. {
        return HudRect::default();
    }
    let mut best = HudRect::default();
    let mut best_scale = 0.;
    let mut nearest = f32::INFINITY;
    let mut visit = |r: HudRect| {
        let scale = (r.width / pw).min(r.height / ph).min(1.);
        let width = pw * scale;
        let height = ph * scale;
        let (sx, sy) = pose.map_or_else(
            || {
                (
                    if area.right { area.width - width } else { 0. },
                    dock_y(area, width, height, upper),
                )
            },
            |p| (p.x, p.y),
        );
        let x = sx.min(r.x + r.width - width).max(r.x);
        let y = sy.min(r.y + r.height - height).max(r.y);
        let distance = (sx - x).powi(2) + (sy - y).powi(2);
        if scale > best_scale || (scale == best_scale && distance < nearest) {
            best = HudRect {
                x,
                y,
                width,
                height,
            };
            best_scale = scale;
            nearest = distance;
        }
    };
    free_regions(screen, tracks, &mut |r| free_regions(r, popups, &mut visit));
    best
}

// Only Deck's fixed set of UI bounds can enter this calculation. No sample
// value, item count or untrusted rectangle controls the recursion depth.
fn free_regions(space: HudRect, blocked: &[HudRect], visit: &mut impl FnMut(HudRect)) {
    if space.width <= 0. || space.height <= 0. {
        return;
    }
    let Some((index, cut)) = blocked.iter().enumerate().find_map(|(index, b)| {
        if b.width <= 0. || b.height <= 0. {
            return None;
        }
        let cut = HudRect {
            x: b.x - GAP,
            y: b.y - GAP,
            width: b.width + 2. * GAP,
            height: b.height + 2. * GAP,
        };
        intersects(&space, &cut).then_some((index, cut))
    }) else {
        visit(space);
        return;
    };
    let rest = &blocked[index + 1..];
    let right = cut.x + cut.width;
    let bottom = cut.y + cut.height;
    for r in [
        HudRect {
            width: cut.x - space.x,
            ..space
        },
        HudRect {
            x: right,
            width: space.x + space.width - right,
            ..space
        },
        HudRect {
            height: cut.y - space.y,
            ..space
        },
        HudRect {
            y: bottom,
            height: space.y + space.height - bottom,
            ..space
        },
    ] {
        free_regions(r, rest, visit);
    }
}
