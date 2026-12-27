//! Viewport math accepts logical pixels or item units. Keep one unit per axis.
use std::{
    ops::Range,
    time::{Duration, Instant},
};

pub(crate) const FRAME_FALLBACK: Duration = Duration::from_millis(20);
pub(crate) fn significant(delta: f32) -> bool {
    delta.is_finite() && delta.abs() >= 0.01
}

const SAMPLE_WINDOW: Duration = Duration::from_millis(100);
const RELEASE_PAUSE: Duration = Duration::from_millis(65);
const MIN_SAMPLE: Duration = Duration::from_millis(8);
const MAX_FLING: Duration = Duration::from_millis(650);
const MIN_SPEED: f32 = 100.;
const MAX_SPEED: f32 = 3500.;
const DECAY: f32 = 7.5;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Surface {
    Sheet,
    Categories,
    Applications,
    Switcher,
    LibraryGrid,
    LibraryFeatured,
}
impl Surface {
    pub(crate) fn pointer_name(self) -> &'static str {
        match self {
            Self::Sheet => "sheet",
            Self::Categories => "categories",
            Self::Applications => "applications",
            Self::Switcher => "switcher",
            Self::LibraryGrid | Self::LibraryFeatured => "library",
        }
    }
}

#[derive(Clone, Copy)]
pub enum Phase {
    Down,
    Move(f32),
    Up,
    Cancel,
}

#[derive(Clone, Copy)]
pub struct Samples {
    points: [(Instant, f32); 16],
    next: usize,
    len: usize,
}
impl Samples {
    pub fn new(now: Instant) -> Self {
        Self {
            points: [(now, 0.); 16],
            next: 1,
            len: 1,
        }
    }

    pub fn record(&mut self, now: Instant, position: f32) {
        let previous = self.points[(self.next + self.points.len() - 1) % self.points.len()];
        if !significant(position - previous.1) {
            return;
        }
        self.points[self.next] = (now, position);
        self.next = (self.next + 1) % self.points.len();
        self.len = (self.len + 1).min(self.points.len());
    }

    pub fn velocity(self, now: Instant) -> f32 {
        let recent =
            |offset| self.points[(self.next + self.points.len() - 1 - offset) % self.points.len()];
        let last = recent(0);
        if self.len < 2 || now.duration_since(last.0) >= RELEASE_PAUSE {
            return 0.;
        }
        let direction = (last.1 - recent(1).1).signum();
        let mut first = last;
        for offset in 1..self.len {
            let point = recent(offset);
            if now.duration_since(point.0) > SAMPLE_WINDOW
                || (first.1 - point.1).signum() != direction
            {
                break;
            }
            first = point;
        }
        let elapsed = last.0.duration_since(first.0);
        if elapsed < MIN_SAMPLE {
            return 0.;
        }
        ((last.1 - first.1) / elapsed.as_secs_f32()).clamp(-MAX_SPEED, MAX_SPEED)
    }
}

pub(crate) struct Fling {
    speed: f32,
    start: Instant,
    last: Instant,
}
impl Fling {
    pub(crate) fn new(speed: f32, now: Instant) -> Option<Self> {
        (speed.is_finite() && speed.abs() >= MIN_SPEED).then_some(Self {
            speed: speed.clamp(-MAX_SPEED, MAX_SPEED),
            start: now,
            last: now,
        })
    }

    pub(crate) fn step(&mut self, now: Instant) -> Option<(f32, bool)> {
        if now.duration_since(self.start) >= MAX_FLING {
            return None;
        }
        let elapsed = now.duration_since(self.last).as_secs_f32();
        let next = self.speed * (-DECAY * elapsed).exp();
        let delta = (self.speed - next) / DECAY;
        self.speed = next;
        self.last = now;
        Some((delta, next.abs() >= MIN_SPEED))
    }
}

pub(crate) struct Contact {
    pub(crate) surface: Surface,
    pub(crate) samples: Samples,
    pub(crate) moved: bool,
    position: f32,
}
impl Contact {
    pub(crate) fn new(surface: Surface, now: Instant) -> Self {
        Self {
            surface,
            samples: Samples::new(now),
            moved: false,
            position: 0.,
        }
    }

    pub(crate) fn move_by(&mut self, now: Instant, delta: f32) {
        self.position += delta;
        self.samples.record(now, self.position);
    }
}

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
    samples: Samples,
}
impl Pan {
    pub fn new(x: f32, y: f32) -> Self {
        Self::new_at(x, y, Instant::now())
    }
    pub fn new_at(x: f32, y: f32, now: Instant) -> Self {
        Self {
            origin: (x, y),
            start: now,
            axis: None,
            samples: Samples::new(now),
        }
    }
    pub fn update(&mut self, x: f32, y: f32) -> Option<Drag> {
        self.update_at(x, y, Instant::now())
    }
    pub fn update_at(&mut self, x: f32, y: f32, now: Instant) -> Option<Drag> {
        let (dx, dy) = (self.origin.0 - x, self.origin.1 - y);
        if self.axis.is_none() && dx.abs().max(dy.abs()) < 7. {
            return None;
        }
        let (drag, position) = if *self.axis.get_or_insert(dx.abs() > dy.abs()) {
            (Drag::Horizontal(dx), dx)
        } else {
            (Drag::Vertical(dy), dy)
        };
        self.samples.record(now, position);
        Some(drag)
    }
    pub fn velocity(&self, now: Instant) -> f32 {
        self.samples.velocity(now)
    }
    pub fn quick(&self, now: Instant) -> bool {
        now.duration_since(self.start).as_millis() < 260
    }
    pub fn tap(&self, now: Instant) -> bool {
        self.axis.is_none() && now.duration_since(self.start).as_millis() <= 540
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
        assert!(!p.tap(Instant::now()));
    }

    #[test]
    fn release_speed_uses_recent_motion_and_ignores_a_pause() {
        let now = Instant::now();
        let at = |ms| now + Duration::from_millis(ms);
        let mut samples = Samples::new(now);
        samples.record(at(700), 60.);
        samples.record(at(720), 84.);
        samples.record(at(740), 108.);
        samples.record(at(755), 108.);
        assert_eq!(samples.velocity(at(755)), 1200.);
        assert_eq!(samples.velocity(at(805)), 0.);

        samples.record(at(765), 88.);
        assert_eq!(samples.velocity(at(765)), -800.);
        samples.record(at(780), -80.);
        assert_eq!(samples.velocity(at(780)), -MAX_SPEED);
    }

    #[test]
    fn release_coordinate_rounding_cannot_reverse_the_drag() {
        let now = Instant::now();
        let mut samples = Samples::new(now);
        samples.record(now + Duration::from_millis(12), 12.);
        samples.record(now + Duration::from_millis(24), 24.);
        samples.record(now + Duration::from_millis(25), 23.99995);
        assert!(!significant(-0.00005));
        assert!(significant(0.1));
        assert_eq!(samples.velocity(now + Duration::from_millis(25)), 1000.);
    }

    #[test]
    fn fling_decays_consistently_between_frames_and_stops() {
        let now = Instant::now();
        let at = |ms| now + Duration::from_millis(ms);
        assert!(Fling::new(MIN_SPEED - 1., now).is_none());
        let mut regular = Fling::new(MAX_SPEED, now).unwrap();
        let mut delayed = Fling::new(MAX_SPEED, now).unwrap();
        let (first, _) = regular.step(at(16)).unwrap();
        let (second, _) = regular.step(at(32)).unwrap();
        let (total, _) = delayed.step(at(32)).unwrap();
        assert!(first > second && second > 0.);
        assert!((first + second - total).abs() < 0.001);
        assert!(delayed.step(now + MAX_FLING).is_none());
        let (_, again) = regular.step(at(500)).unwrap();
        assert!(!again);
        assert!(first < MAX_SPEED / DECAY);
    }
}
