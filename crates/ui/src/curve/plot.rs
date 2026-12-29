use super::{Editor, Value};
use crate::{layout::Metrics, strings, sync_rows, CurveView, PlotPoint};
use std::fmt::Write as _;
use wdeck_protocol::{Control, Curve, CurveAxis, Page};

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
    pub(super) fn point(self, c: &Curve, x: i32, y: i32) -> PlotPoint {
        let fraction =
            |a: &CurveAxis, v: i32| (v.clamp(a.min, a.max) - a.min) as f32 / (a.max - a.min) as f32;
        PlotPoint {
            x: self.left + fraction(&c.x, x) * (self.right - self.left),
            y: self.bottom - fraction(&c.y, y) * (self.bottom - self.top),
        }
    }
    pub(super) fn hit(self, c: &Curve, x: f32, y: f32, selected: usize) -> Option<usize> {
        c.points
            .iter()
            .enumerate()
            .filter_map(|(i, &(a, b))| {
                let p = self.point(c, a, b);
                let (dx, dy) = ((p.x - x).abs(), (p.y - y).abs());
                (dx <= 22. && dy <= 22.).then_some((i, dx * dx + dy * dy))
            })
            .min_by(|a, b| {
                a.1.total_cmp(&b.1)
                    .then((a.0 != selected).cmp(&(b.0 != selected)))
            })
            .map(|p| p.0)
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
            left: 56.,
            right: (width - 33.).max(57.),
            top: 42.,
            bottom: m.curve_height - 124.,
        };
        self.plot = plot;
        let mut points = c.points.clone();
        if let Some(Value::Point(i, x, y)) = self.value(index) {
            points[i] = (x, y);
        }
        let (x, y) = points[self.point];
        let (first, low) = points[0];
        let mut path = String::new();
        let mut floor = String::new();
        let add = |dst: &mut String, x, y| {
            let op = if dst.is_empty() { "M" } else { "L" };
            let p = plot.point(c, x, y);
            let _ = write!(dst, "{op}{:.2} {:.2}", p.x, p.y);
        };
        add(&mut path, c.x.min, if c.baseline { c.y.min } else { low });
        if c.baseline {
            add(&mut path, first, c.y.min);
        }
        // Draw the effective lower envelope even beyond the last handle.
        // The field limits keep the handles themselves attainable.
        let mut bounds = c.lower_bound.iter().copied().peekable();
        for (i, &(a, b)) in points.iter().enumerate() {
            if i > 0 {
                let (prev, v) = points[i - 1];
                while let Some((u, f)) = bounds.next_if(|&(u, _)| u < a) {
                    if u > prev {
                        let t = f64::from(u - prev) / f64::from(a - prev);
                        let line = f64::from(v) + t * f64::from(b - v);
                        if f64::from(f) > line {
                            add(&mut path, u, f);
                        }
                    }
                }
            }
            add(&mut path, a, b);
        }
        let (last, mut high) = points[points.len() - 1];
        for &(a, b) in &c.lower_bound {
            add(&mut floor, a, b);
            if a > last {
                high = high.max(b);
                add(&mut path, a, high);
            }
        }
        add(&mut path, c.x.max, high);
        let mut handles = old.points;
        sync_rows(
            handles.clone(),
            points.iter().map(|&(a, b)| plot.point(c, a, b)).collect(),
            |updated| handles = updated,
        );
        let mut view = CurveView {
            points: handles,
            path: path.into(),
            floor: floor.into(),
            left: plot.left,
            right: plot.right,
            top: plot.top,
            bottom: plot.bottom,
            band: (plot.right - plot.left) * c.band as f32 / (c.x.max - c.x.min) as f32,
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
