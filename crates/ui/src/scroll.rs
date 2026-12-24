//! Viewport math accepts logical pixels or item units. Keep one unit per axis.
use std::{ops::Range, time::Instant};

/// Common scroll limits for fixed and variable-size rows.
#[derive(Clone, Copy)]
pub struct Bounds {
    extent: f32,
    viewport: f32,
}
impl Bounds {
    pub fn new(extent: f32, viewport: f32) -> Self {
        Self { extent, viewport }
    }
    pub fn clamp(self, value: f32) -> f32 {
        value.clamp(0., (self.extent - self.viewport).max(0.))
    }
    pub fn reveal(self, offset: f32, target: Range<f32>) -> f32 {
        self.clamp(offset.min(target.start).max(target.end - self.viewport))
    }
    pub fn follow(index: usize, first: usize, end: usize) -> usize {
        index.clamp(first, end.saturating_sub(1).max(first))
    }
}
#[derive(Clone, Copy)]
pub struct Axis {
    count: usize,
    visible: f32,
}
impl Axis {
    pub fn new(count: usize, visible: f32) -> Self {
        Self {
            count,
            visible: visible.max(1.),
        }
    }
    fn bounds(self) -> Bounds {
        Bounds::new(self.count as f32, self.visible)
    }
    pub fn clamp(self, offset: f32) -> f32 {
        self.bounds().clamp(offset)
    }
    pub fn reveal(self, offset: f32, index: usize) -> f32 {
        let i = index as f32;
        self.bounds().reveal(offset, i..i + 1.)
    }
    pub fn centered(self, index: usize) -> f32 {
        self.clamp(index as f32 - (self.visible / 2.).floor())
    }
    pub fn snap(self, offset: f32) -> f32 {
        self.clamp(offset.round())
    }
    pub fn follow(self, offset: f32, index: usize) -> usize {
        let start = self.clamp(offset);
        let first = start.ceil() as usize;
        Bounds::follow(index, first, (start + self.visible).floor() as usize)
            .min(self.count.saturating_sub(1))
    }
    pub fn window(self, offset: f32, overscan: usize) -> Range<usize> {
        let start = self.clamp(offset);
        (start.floor() as usize).saturating_sub(overscan)
            ..((start + self.visible).ceil() as usize)
                .saturating_add(overscan)
                .min(self.count)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Drag {
    Horizontal(f32),
    Vertical(f32),
}

/// The selected axis is fixed until release. A drag can never become a tap,
/// including after the pointer returns to the original position.
#[derive(Clone, Copy)]
pub struct Pan {
    origin: (f32, f32),
    start: Instant,
    axis: Option<bool>,
}
impl Pan {
    pub fn new(x: f32, y: f32) -> Self {
        Self {
            origin: (x, y),
            start: Instant::now(),
            axis: None,
        }
    }
    pub fn update(&mut self, x: f32, y: f32) -> Option<Drag> {
        let (dx, dy) = (self.origin.0 - x, self.origin.1 - y);
        if self.axis.is_none() && dx.abs().max(dy.abs()) < 7. {
            return None;
        }
        Some(if *self.axis.get_or_insert(dx.abs() > dy.abs()) {
            Drag::Horizontal(dx)
        } else {
            Drag::Vertical(dy)
        })
    }
    pub fn quick(&self) -> bool {
        self.start.elapsed().as_millis() < 260
    }
    pub fn tap(&self) -> bool {
        self.axis.is_none() && self.start.elapsed().as_millis() <= 540
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn handles_empty_short_and_fractional_views() {
        let a = Axis::new(0, 3.);
        assert_eq!(a.window(42., 4), 0..0);
        assert_eq!(a.follow(0., 8), 0);
        let b = Axis::new(11, 3.5);
        assert_eq!(b.reveal(0., 10), 7.5);
        assert_eq!(b.follow(7.5, 2), 8);
        assert_eq!(b.follow(2.3, 8), 4);
        assert_eq!(b.window(7.5, 2), 5..11);
        assert_eq!(b.snap(7.8), 7.5);
    }
    #[test]
    fn pan_locks_axis_and_consumes_return_to_origin() {
        let mut p = Pan::new(50., 50.);
        assert_eq!(p.update(47., 49.), None);
        assert_eq!(p.update(28., 45.), Some(Drag::Horizontal(22.)));
        assert_eq!(p.update(50., 0.), Some(Drag::Horizontal(0.)));
        assert!(!p.tap());
    }
}
