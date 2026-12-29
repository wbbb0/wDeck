//! Bounded field editing. A preview never grants a write.
use crate::{Control, Field, Page};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum PreviewPhase {
    Update,
    End,
    Cancel,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct PreviewState {
    pub revision: u64,
    pub serial: u64,
    pub text: String,
    pub active: Option<usize>,
    pub marker: Option<(i32, i32)>,
    pub reset: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum RangeEdit {
    Deferred,
    /// A deferred range controlling the sole curve's band in X units.
    Band,
    Preview(Box<[String]>),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CurveAxis {
    pub min: i32,
    pub max: i32,
    pub step: i32,
    pub unit: String,
}

impl CurveAxis {
    fn valid(&self) -> bool {
        self.min >= -1_000_000
            && self.max <= 1_000_000
            && self.min < self.max
            && self.step > 0
            && (self.max - self.min) % self.step == 0
            && self.unit.len() <= 24
    }
    fn tick(&self, n: i32) -> bool {
        (self.min..=self.max).contains(&n) && (n - self.min) % self.step == 0
    }
    fn snap_up(&self, n: i32) -> i32 {
        self.min + ((n - self.min + self.step - 1) / self.step) * self.step
    }
    fn snap_down(&self, n: i32) -> i32 {
        self.min + ((n - self.min) / self.step) * self.step
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Curve {
    pub x: CurveAxis,
    pub y: CurveAxis,
    pub points: Vec<(i32, i32)>,
    /// Per-point horizontal bounds, in axis units.
    pub limits: Vec<(i32, i32)>,
    pub minimum: i32,
    pub gap: i32,
    pub monotone: bool,
    pub baseline: bool,
    pub band: i32,
    /// Monotone minimum envelope, starting at the first specified abscissa.
    pub lower_bound: Vec<(i32, i32)>,
}

impl Curve {
    pub fn valid(&self) -> bool {
        self.x.valid()
            && self.y.valid()
            && self.y.tick(self.minimum)
            && (2..=8).contains(&self.points.len())
            && self.points.len() == self.limits.len()
            && (1..=self.x.max - self.x.min).contains(&self.gap)
            && self.lower_bound.len() <= 128
            && self
                .lower_bound
                .iter()
                .all(|&(x, y)| self.x.tick(x) && self.y.tick(y))
            && self
                .lower_bound
                .windows(2)
                .all(|w| w[0].0 < w[1].0 && w[0].1 <= w[1].1)
            && self
                .points
                .iter()
                .zip(&self.limits)
                .all(|(&(x, y), &(lo, hi))| {
                    self.x.tick(lo)
                        && self.x.tick(hi)
                        && (lo..=hi).contains(&x)
                        && self.x.tick(x)
                        && self.y.tick(y)
                        && y >= self.floor(x)
                })
            && self
                .points
                .windows(2)
                .all(|w| w[0].0 + self.gap <= w[1].0 && (!self.monotone || w[0].1 <= w[1].1))
            && (0..=self.x.max - self.points[0].0).contains(&self.band)
            && (self.baseline || self.band == 0)
    }
    fn floor(&self, x: i32) -> i32 {
        let n = self.lower_bound.partition_point(|p| p.0 <= x);
        if n == 0 {
            return self.minimum;
        }
        let (left, low) = self.lower_bound[n - 1];
        let Some(&(right, high)) = self.lower_bound.get(n) else {
            return low.max(self.minimum);
        };
        let width = i64::from(right - left);
        let rise = (i64::from(x - left) * i64::from(high - low) + width - 1) / width;
        self.y.snap_up(self.minimum.max(low + rise as i32))
    }
    /// Clamp a drag without pushing neighbours. An axis-only move preserves
    /// the other coordinate, including when the minimum envelope is active.
    pub fn fit(&self, index: usize, x: i32, y: i32, lock_y: bool) -> Option<(i32, i32)> {
        if !self.valid() {
            return None;
        }
        let &(mut lo, mut hi) = self.limits.get(index)?;
        let mut ymin = self.minimum;
        let mut ymax = self.y.max;
        if let Some(&(a, b)) = index.checked_sub(1).and_then(|i| self.points.get(i)) {
            lo = lo.max(a + self.gap);
            if self.monotone {
                ymin = ymin.max(b);
            }
        }
        if let Some(&(a, b)) = self.points.get(index + 1) {
            hi = hi.min(a - self.gap);
            if self.monotone {
                ymax = ymax.min(b);
            }
        }
        if index == 0 {
            hi = hi.min(self.x.max - self.band);
        }
        if lock_y {
            ymax = self.points[index].1;
            ymin = ymax;
        }
        let mut l = self.x.snap_up(lo);
        let mut r = self.x.snap_down(hi);
        while l < r {
            let m = l + (r - l + 1) / 2;
            if self.floor(m) <= ymax {
                l = m;
            } else {
                r = m - 1;
            }
        }
        let x = self.x.snap_down(x.clamp(self.x.snap_up(lo), l));
        let y = self.y.snap_down(y.clamp(ymin.max(self.floor(x)), ymax));
        Some((x, y))
    }
    pub fn edit(&self, value: &str) -> Option<(usize, i32, i32)> {
        if value.len() > 24 {
            return None;
        }
        let mut values = value.split(',');
        let index = values.next()?.parse::<usize>().ok()?;
        let x = values.next()?.parse::<i32>().ok()?;
        let y = values.next()?.parse::<i32>().ok()?;
        (values.next().is_none()
            && self.fit(index, x, y, false)? == (x, y)
            && value == format!("{index},{x},{y}"))
        .then_some((index, x, y))
    }
}

impl Field {
    pub fn curve(mut self, curve: Curve) -> Self {
        self.control = Control::Curve(Box::new(curve));
        self
    }
    pub fn deferred(mut self) -> Self {
        self.range_edit = Some(RangeEdit::Deferred);
        self
    }
    pub fn deferred_band(mut self) -> Self {
        self.range_edit = Some(RangeEdit::Band);
        self
    }
    pub fn preview_ticks(mut self, labels: Vec<String>) -> Self {
        self.range_edit = Some(RangeEdit::Preview(labels.into_boxed_slice()));
        self
    }
    pub fn preview_checked(&self, value: &str) -> bool {
        if self.disabled || self.live_range || !self.valid_edit() {
            return false;
        }
        match (&self.control, &self.range_edit) {
            (Control::Range { min, max, step, .. }, Some(_)) => {
                value.len() <= 11
                    && value.parse::<i32>().is_ok_and(|n| {
                        (*min..=*max).contains(&n)
                            && (n == *max
                                || (i64::from(n) - i64::from(*min)) % i64::from(*step) == 0)
                            && n.to_string() == value
                    })
            }
            (Control::Curve(c), None) => c.edit(value).is_some(),
            _ => false,
        }
    }
    fn valid_edit(&self) -> bool {
        match (&self.control, &self.range_edit) {
            (Control::Curve(c), None) => !self.live_range && c.valid(),
            (
                Control::Range {
                    min,
                    max,
                    step,
                    value,
                },
                Some(edit),
            ) => {
                !self.live_range
                    && *step > 0
                    && min < max
                    && (min..=max).contains(&value)
                    && match edit {
                        RangeEdit::Deferred => true,
                        RangeEdit::Band => *min >= 0,
                        RangeEdit::Preview(ticks) => {
                            *min == 0
                                && *step == 1
                                && *max <= 127
                                && ticks.len() == *max as usize + 1
                                && ticks.iter().all(|s| !s.is_empty() && s.len() <= 48)
                        }
                    }
            }
            (_, None) => true,
            _ => false,
        }
    }
}

impl Page {
    pub fn primary_fields(mut self, keys: &[&str]) -> Self {
        self.primary_fields = keys.iter().map(|k| (*k).to_owned()).collect();
        self
    }
    pub fn valid_layout(&self) -> bool {
        let mut curves = 0;
        let mut bands = 0;
        self.primary_fields.len() <= 16
            && self.primary_fields.iter().enumerate().all(|(i, key)| {
                !key.is_empty()
                    && !self.primary_fields[..i].contains(key)
                    && self.field(key).is_some_and(|f| f.footer.is_none())
            })
            && self.fields.iter().all(|f| {
                if matches!(f.control, Control::Curve(_)) {
                    curves += 1;
                }
                if matches!(f.range_edit, Some(RangeEdit::Band)) {
                    bands += 1;
                }
                curves <= 1
                    && f.valid_edit()
                    && (!matches!(f.control, Control::Curve(_))
                        || self.primary_fields.contains(&f.key))
            })
            && bands <= curves
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example() -> Curve {
        let axis = CurveAxis {
            min: 0,
            max: 100,
            step: 2,
            unit: "%".into(),
        };
        Curve {
            x: axis.clone(),
            y: axis,
            points: vec![(10, 14), (50, 44), (88, 78)],
            limits: vec![(0, 100); 3],
            minimum: 4,
            gap: 5,
            monotone: true,
            baseline: true,
            band: 6,
            lower_bound: vec![(40, 20), (80, 60), (100, 100)],
        }
    }

    #[test]
    fn legal_ticks_respect_both_the_next_point_and_the_reference_floor() {
        let c = example();
        assert!(c.valid());
        assert_eq!(c.fit(1, 100, 0, false), Some((82, 64)));
        assert_eq!(c.fit(1, 100, 99, true), Some((64, 44)));
        assert_eq!(c.fit(1, -100, 0, false), Some((16, 14)));
        for v in [
            "",
            "01,50,44",
            "1,50,044",
            "3,1,6",
            "1,80,40",
            "1,20,21",
            "1,50,44,0",
            "1,86,88",
        ] {
            assert!(c.edit(v).is_none(), "{v}");
        }
        assert_eq!(c.edit("1,50,44"), Some((1, 50, 44)));
        let mut invalid = c.clone();
        invalid.limits[1] = (i32::MIN, i32::MAX);
        assert_eq!(invalid.fit(1, 50, 44, false), None);
        invalid = c;
        invalid.y.step = 0;
        assert!(!invalid.valid());
    }

    #[test]
    fn declared_keys_are_unique_and_preview_ticks_are_never_writes() {
        let shape = Field::new("shape", "").curve(example());
        let test = Field::new("input", "")
            .range(0, 1, 1, 0)
            .preview_ticks(vec!["normal".into(), "sample".into()]);
        let p = Page::new("example", "")
            .fields([shape.clone(), test.clone()])
            .primary_fields(&["shape", "input"]);
        assert!(p.valid_layout());
        assert!(p.accepts(p.revision, "shape", "1,50,44"));
        assert!(!p.accepts(p.revision, "input", "1"));
        assert!(!p.accepts(p.revision, "shape", ""));
        assert!(test.preview_checked("1"));
        assert!(!test.preview_checked("01"));
        assert!(!test.preview_checked("2"));
        for page in [
            p.clone().primary_fields(&[]),
            p.clone().primary_fields(&["shape", "shape"]),
            p.clone().primary_fields(&["shape", "missing"]),
            p.clone()
                .fields([shape.clone(), shape.clone(), test.clone()]),
            p.fields([shape, test.preview_ticks(vec![])]),
        ] {
            assert!(!page.valid_layout());
            assert!(!page.accepts(page.revision, "shape", "1,50,44"));
        }
    }
}
