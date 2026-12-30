use super::{Editor, Value};
use crate::{layout::Metrics, strings, sync_rows, CurveView, PlotPoint};
use std::fmt::Write as _;
use wdeck_protocol::{Control, Curve, CurveAxis, Page, RangeEdit};

const HANDLE_SIZE: f32 = 44.;

#[derive(Default, Clone, Copy)]
pub(super) struct Plot {
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
}
impl Plot {
    pub(super) fn fraction(self, x: f32, y: f32) -> (f32, f32) {
        (
            (x - self.left) / (self.right - self.left),
            (self.bottom - y) / (self.bottom - self.top),
        )
    }
    pub(super) fn point(self, c: &Curve, x: impl Into<f64>, y: impl Into<f64>) -> PlotPoint {
        let fraction = |a: &CurveAxis, v: f64| {
            ((v - f64::from(a.min)) / f64::from(a.max - a.min)).clamp(0., 1.) as f32
        };
        PlotPoint {
            x: self.left + fraction(&c.x, x.into()) * (self.right - self.left),
            y: self.bottom - fraction(&c.y, y.into()) * (self.bottom - self.top),
            ..Default::default()
        }
    }
    pub(super) fn hit(self, c: &Curve, x: f32, y: f32, selected: usize) -> Option<usize> {
        c.points
            .iter()
            .enumerate()
            .filter_map(|(i, &(a, b))| {
                let p = self.point(c, a, b);
                let (dx, dy) = ((p.x - x).abs(), (p.y - y).abs());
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
        let (f, g) = limits(&c.lower_bound, x, c.y.min);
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

impl Editor {
    pub(crate) fn feedback(&self, page: &Page, view: &mut CurveView) {
        view.status = self.state.text.as_str().into();
        view.marked = self.state.marker.is_some();
        if let Some((x, y)) = self.state.marker {
            if let Some(c) = page.fields.iter().find_map(|f| match &f.control {
                Control::Curve(c) => Some(c),
                _ => None,
            }) {
                view.marker = self.plot.point(c, x, y);
            }
        }
    }
    pub(crate) fn render(&mut self, page: &Page, m: Metrics, old: CurveView) -> CurveView {
        let Some((index, c)) = page.fields.iter().enumerate().find_map(|(i, f)| {
            if let Control::Curve(c) = &f.control {
                Some((i, c))
            } else {
                None
            }
        }) else {
            return CurveView::default();
        };
        let width = m.column(index).1;
        let plot = Plot {
            left: 70.,
            right: (width - 33.).max(71.),
            top: 54.,
            bottom: m.curve_height - 92.,
        };
        self.plot = plot;
        let mut points = c.points.clone();
        if let Some(Value::Point(i, x, y)) = self.value(index) {
            points[i] = (x, y);
        }
        let (x, y) = points[self.point];
        let band = if c.baseline {
            page.fields
                .iter()
                .enumerate()
                .find_map(|(i, f)| {
                    if matches!(f.range_edit, Some(RangeEdit::Band)) {
                        self.range(i, f)
                    } else {
                        None
                    }
                })
                .unwrap_or(c.band)
                .clamp(0, c.x.max - points[0].0)
        } else {
            0
        };
        let mut path = String::new();
        let mut floor = String::new();
        let add = |dst: &mut String, x: f64, y: f64| {
            let op = if dst.is_empty() { "M" } else { "L" };
            let p = plot.point(c, x, y);
            let _ = write!(dst, "{op}{:.2} {:.2}", p.x, p.y);
        };
        envelope(c, &points, |x, y| add(&mut path, x, y));
        for &(a, b) in &c.lower_bound {
            add(&mut floor, a.into(), b.into());
        }
        let mut projected: Vec<_> = points.iter().map(|&(a, b)| plot.point(c, a, b)).collect();
        // Only the numbered discs shrink at close spacing. Their centres
        // and full hit areas stay fixed, including during a captured drag.
        for i in 0..projected.len() {
            let p = &projected[i];
            let mut diameter: f32 = if i == self.point { 28. } else { 21. };
            for (j, q) in projected.iter().enumerate() {
                if i != j {
                    diameter = diameter.min((p.x - q.x).hypot(p.y - q.y) - 2.);
                }
            }
            projected[i].diameter = diameter.max(12.);
        }
        let mut handles = old.points;
        sync_rows(handles.clone(), projected, |updated| handles = updated);
        let mut view = CurveView {
            points: handles,
            handle_size: HANDLE_SIZE,
            path: path.into(),
            floor: floor.into(),
            left: plot.left,
            right: plot.right,
            top: plot.top,
            bottom: plot.bottom,
            band: (plot.right - plot.left) * band as f32 / (c.x.max - c.x.min) as f32,
            baseline: c.baseline,
            x_ticks: strings(ticks(&c.x, if width > 400. { 4 } else { 2 })),
            y_ticks: strings(ticks(&c.y, 4)),
            selected: self.point as i32,
            fine: self.fine.map_or(-1, |axis| axis as i32),
            values: strings([format!("{x}{}", c.x.unit), format!("{y}{}", c.y.unit)]),
            ..Default::default()
        };
        self.feedback(page, &mut view);
        view
    }
}
