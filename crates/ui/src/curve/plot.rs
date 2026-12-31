use super::{Editor, Value};
use crate::{layout::Metrics, strings, sync_rows, CurveView, PlotPoint};
use slint::{Model, ModelRc};
use std::fmt::Write as _;
use wdeck_protocol::{Control, Curve, CurveAxis, Page, RangeEdit};

const HANDLE_SIZE: f32 = 44.;

#[derive(Default)]
pub(super) struct Plot {
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
    handles: ModelRc<PlotPoint>,
}
impl Plot {
    pub(super) fn fraction(&self, x: f32, y: f32) -> (f32, f32) {
        (
            (x - self.left) / (self.right - self.left),
            (self.bottom - y) / (self.bottom - self.top),
        )
    }
    pub(super) fn point(&self, c: &Curve, x: impl Into<f64>, y: impl Into<f64>) -> PlotPoint {
        let fraction = |a: &CurveAxis, v: f64| {
            ((v - f64::from(a.min)) / f64::from(a.max - a.min)).clamp(0., 1.) as f32
        };
        let y = self.bottom - fraction(&c.y, y.into()) * (self.bottom - self.top);
        PlotPoint {
            x: self.left + fraction(&c.x, x.into()) * (self.right - self.left),
            y,
            anchor_y: y,
            ..Default::default()
        }
    }
    fn handles(&self, c: &Curve, points: &[(i32, i32)], selected: usize) -> Vec<PlotPoint> {
        let mut count = 0;
        let mut projected: Vec<_> = points
            .iter()
            .enumerate()
            .map(|(i, &(a, b))| {
                let mut p = self.point(c, a, b);
                if c.editable(i) {
                    count += 1;
                    p.number = count;
                }
                p
            })
            .collect();
        // Keep exact X coordinates. Stagger only colliding numbers, with a
        // stem to the true point. Selection must not move a touch target.
        for i in 1..projected.len() {
            let (placed, rest) = projected.split_at_mut(i);
            let p = &mut rest[0];
            if p.number == 0 {
                continue;
            }
            let fits = |y: f32| {
                (self.top..=self.bottom).contains(&y)
                    && placed
                        .iter()
                        .all(|q| q.number == 0 || (p.x - q.x).hypot(y - q.y) >= 14.)
            };
            if !fits(p.y) {
                if let Some(y) = placed
                    .iter()
                    .filter(|q| q.number > 0)
                    .flat_map(|q| [q.y - 16., q.y + 16.])
                    .filter(|&y| fits(y))
                    .min_by(|a, b| (a - p.anchor_y).abs().total_cmp(&(b - p.anchor_y).abs()))
                {
                    p.y = y;
                } else {
                    // Five or more handles can fill every free interval.
                    // Reserve a row for each remaining number (at most eight).
                    let step = ((self.bottom - self.top) / (count - 1) as f32).min(16.);
                    let mut ceiling = self.bottom;
                    for pin in projected.iter_mut().filter(|q| q.number > 0) {
                        let floor = self.top + (count - pin.number) as f32 * step;
                        pin.y = pin.anchor_y.min(ceiling).max(floor);
                        ceiling = pin.y - step;
                    }
                    break;
                }
            }
        }
        for i in 0..projected.len() {
            let p = &projected[i];
            if p.number == 0 {
                continue;
            }
            let mut diameter: f32 = if i == selected { 28. } else { 21. };
            for (j, q) in projected.iter().enumerate() {
                if i != j && q.number > 0 {
                    diameter = diameter.min((p.x - q.x).hypot(p.y - q.y) - 2.);
                }
            }
            projected[i].diameter = diameter.max(12.);
        }
        projected
    }
    pub(super) fn hit(&self, x: f32, y: f32, selected: usize) -> Option<usize> {
        // The exact model backing the numbered targets. Stems are visual
        // guides and must not intercept a press inside a neighbour's disc.
        self.handles
            .iter()
            .enumerate()
            .filter(|(_, p)| p.number > 0)
            .filter_map(|(i, p)| {
                let dx = (p.x - x).abs();
                let dy = (p.y - y).abs();
                (dx.max(dy) <= HANDLE_SIZE / 2.).then_some((i, dx * dx + dy * dy))
            })
            .min_by(|a, b| {
                a.1.total_cmp(&b.1)
                    .then((a.0 != selected).cmp(&(b.0 != selected)))
            })
            .map(|p| p.0)
    }
}

// Left and right limits differ at a discontinuous start. Between successive
// knots both lines are affine, so there can be at most one interior crossing.
fn limits(line: &[(i32, i32)], x: i32, before: i32) -> (f64, f64) {
    let count = line.partition_point(|p| p.0 <= x);
    if count == 0 {
        return (before.into(), before.into());
    }
    let (a, v) = line[count - 1];
    if count == 1 && a == x {
        return (before.into(), v.into());
    }
    let y = line.get(count).map_or(f64::from(v), |&(b, w)| {
        f64::from(v) + f64::from(x - a) * f64::from(w - v) / f64::from(b - a)
    });
    (y, y)
}

pub(super) fn envelope(c: &Curve, points: &[(i32, i32)], mut emit: impl FnMut(f64, f64)) {
    let mut knots = Vec::with_capacity(points.len() + c.lower_bound.len() + 2);
    knots.extend([c.x.min, c.x.max]);
    knots.extend(points.iter().chain(&c.lower_bound).map(|p| p.0));
    knots.sort_unstable();
    knots.dedup();
    let start = if c.baseline { c.y.min } else { points[0].1 };
    let mut previous: Option<(f64, f64, f64)> = None;
    for x in knots {
        let (a, b) = limits(points, x, start);
        let (mut f, mut g) = limits(&c.lower_bound, x, c.y.min);
        if c.linked {
            // The inactive interval ends at the first request. At the
            // boundary itself a running device must respect its minimum.
            let minimum = f64::from(c.minimum);
            if !c.baseline || x > points[0].0 {
                f = f.max(minimum);
            }
            if !c.baseline || x >= points[0].0 {
                g = g.max(minimum);
            }
        }
        let x = f64::from(x);
        if let Some((old, u, v)) = previous {
            if (u - v) * (a - f) < 0. {
                let t = (u - v) / ((u - v) - (a - f));
                emit(old + t * (x - old), u + t * (a - u));
            }
        }
        emit(x, a.max(f));
        if b.max(g) != a.max(f) {
            emit(x, b.max(g));
        }
        previous = Some((x, b, g));
    }
}

fn ticks(axis: &CurveAxis, n: i32) -> impl Iterator<Item = String> + '_ {
    let count = n.min((axis.max - axis.min) / axis.step);
    (0..=count).map(move |i| {
        let v = axis.min + ((axis.max - axis.min) / axis.step * i / count) * axis.step;
        format!("{v}{}", axis.unit)
    })
}

fn curve(page: &Page) -> Option<(usize, &Curve)> {
    page.fields
        .iter()
        .enumerate()
        .find_map(|(i, f)| match &f.control {
            Control::Curve(c) => Some((i, c.as_ref())),
            _ => None,
        })
}

impl Editor {
    pub(crate) fn feedback(&self, page: &Page, view: &mut CurveView) {
        view.status = self.state.text.as_str().into();
        view.marked = self.state.marker.is_some();
        if let Some((x, y)) = self.state.marker {
            if let Some((_, c)) = curve(page) {
                view.marker = self.plot.point(c, x, y);
            }
        }
    }
    pub(crate) fn update_band(&self, page: &Page, view: &mut CurveView) {
        view.band = 0.;
        let Some((_, c)) = curve(page).filter(|(_, c)| c.baseline) else {
            return;
        };
        let Some(first) = view.points.row_data(0) else {
            return;
        };
        let width = page
            .fields
            .iter()
            .enumerate()
            .find_map(|(i, f)| match f.range_edit {
                Some(RangeEdit::Band) => self.range(i, f),
                _ => None,
            })
            .unwrap_or(c.band);
        view.band = ((view.right - view.left) * width as f32 / (c.x.max - c.x.min) as f32)
            .clamp(0., (view.right - first.x).max(0.));
    }
    pub(crate) fn render(&mut self, page: &Page, m: Metrics, old: CurveView) -> CurveView {
        let Some((index, c)) = curve(page) else {
            return CurveView::default();
        };
        let width = m.column(index).1;
        self.plot = Plot {
            left: 70.,
            right: (width - 33.).max(71.),
            top: 54.,
            bottom: m.curve_height - 92.,
            handles: old.points,
        };
        let [can_x, can_y] = c.editable_axes(self.point);
        let mut view = CurveView {
            linked: c.linked,
            handle_size: HANDLE_SIZE,
            left: self.plot.left,
            right: self.plot.right,
            top: self.plot.top,
            bottom: self.plot.bottom,
            baseline: c.baseline,
            x_ticks: strings(ticks(&c.x, if width > 400. { 4 } else { 2 })),
            lock_x: !can_x,
            lock_y: !can_y,
            fixed_end: if c.editable_axes(c.points.len() - 1) == [false, true] {
                format!("{}{} 固定", c.points.last().unwrap().0, c.x.unit).into()
            } else {
                Default::default()
            },
            y_ticks: strings(ticks(&c.y, 4)),
            selected: self.point as i32,
            fine: self.fine.map_or(-1, |axis| axis as i32),
            ..Default::default()
        };
        self.draw_points(page, index, c, &mut view);
        self.feedback(page, &mut view);
        view
    }

    pub(super) fn drag_point(&mut self, page: &Page, index: usize, view: &mut CurveView) -> bool {
        let Control::Curve(c) = &page.fields[index].control else {
            return false;
        };
        if view.points != self.plot.handles || view.selected != self.point as i32 {
            return false;
        }
        self.draw_points(page, index, c, view);
        true
    }

    // The authorized page and geometry are fixed for a drag. Reuse its axes,
    // labels and telemetry. A full render always projects the new layout.
    fn draw_points(&mut self, page: &Page, index: usize, c: &Curve, view: &mut CurveView) {
        let projected = match self.value(index) {
            Some(Value::Point(i, x, y)) => c.projected(i, x, y),
            _ => None,
        };
        let points = projected.as_deref().unwrap_or(&c.points);
        let (x, y) = points[self.point];
        let plot = &mut self.plot;
        let mut path = String::with_capacity(view.path.len());
        let mut floor = String::with_capacity(view.floor.len());
        let add = |dst: &mut String, x: f64, y: f64| {
            let op = if dst.is_empty() { "M" } else { "L" };
            let p = plot.point(c, x, y);
            let _ = write!(dst, "{op}{:.2} {:.2}", p.x, p.y);
        };
        if c.linked {
            let start = if c.baseline { c.y.min } else { points[0].1 };
            add(&mut path, c.x.min.into(), start.into());
            if c.baseline {
                add(&mut path, points[0].0.into(), start.into());
            }
            for &(a, b) in points {
                add(&mut path, a.into(), b.into());
            }
            add(&mut path, c.x.max.into(), points.last().unwrap().1.into());
            envelope(c, points, |x, y| add(&mut floor, x, y));
        } else {
            envelope(c, points, |x, y| add(&mut path, x, y));
            for &(a, b) in &c.lower_bound {
                add(&mut floor, a.into(), b.into());
            }
        }
        sync_rows(
            plot.handles.clone(),
            plot.handles(c, points, self.point),
            |updated| plot.handles = updated,
        );
        view.points = plot.handles.clone();
        view.path = path.into();
        view.floor = floor.into();
        view.values = strings([format!("{x}{}", c.x.unit), format!("{y}{}", c.y.unit)]);
        self.update_band(page, view);
    }
}
