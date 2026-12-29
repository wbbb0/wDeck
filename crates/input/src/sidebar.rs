//! Press evidence for all sidebar sources. The producer must
//! translate device/X server time to a verified Instant before calling capture.
use crate::Notice;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

/// Maximum clock sample span plus one microsecond of evdev timeval precision.
pub const DEVICE_PRESS_WINDOW: Duration = Duration::from_micros(51);

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SidebarBanner {
    Unknown,
    None,
    Visible(Arc<Notice>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SidebarSource {
    QuickAccess {
        device: u64,
    },
    Mapping {
        device: u64,
        request: Option<u64>,
    },
    XShortcut {
        source_generation: u64,
        event_ms: u32,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SidebarPress {
    pub generation: u64,
    pub gesture: u64,
    pub source: SidebarSource,
    pub pressed_at: Option<Instant>,
    pub banner: SidebarBanner,
    pub(crate) lease: Option<crate::SourceLease>,
    pub(crate) control: Option<crate::SystemControl>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SidebarTarget<'a> {
    Sidebar,
    Notice(&'a Notice),
}

impl SidebarPress {
    pub fn current(&self) -> bool {
        self.lease.as_ref().is_none_or(crate::SourceLease::current)
    }

    /// The caller checks its focus plan, source lease and one-shot gesture id.
    /// Unknown, replaced and expired presses have no fallback action.
    pub fn resolve(&self, current: Option<&Notice>, now: Instant) -> Option<SidebarTarget<'_>> {
        let age = now.checked_duration_since(self.pressed_at?)?;
        if matches!(self.source, SidebarSource::XShortcut { .. })
            && age > Duration::from_millis(700)
        {
            return None;
        }
        match &self.banner {
            SidebarBanner::None => Some(SidebarTarget::Sidebar),
            SidebarBanner::Visible(n) if now < n.visible_until && current == Some(n.as_ref()) => {
                Some(SidebarTarget::Notice(n))
            }
            _ => None,
        }
    }
}

#[derive(Default)]
pub struct SidebarTimeline {
    history: [Option<(Instant, SidebarBanner)>; 16],
    next: usize,
}

impl SidebarTimeline {
    /// Feed ordered display transitions, including an explicit initial None.
    /// An ambiguous or missed transition invalidates the overlapping history.
    pub fn record(&mut self, mut changed_at: Instant, mut banner: SidebarBanner) {
        if let Some((last, _)) =
            &self.history[(self.next + self.history.len() - 1) % self.history.len()]
        {
            if changed_at <= *last {
                changed_at = *last;
                banner = SidebarBanner::Unknown;
                self.history.fill(None);
            }
        }
        if matches!(&banner, SidebarBanner::Visible(n) if n.id.len() > 256) {
            banner = SidebarBanner::Unknown;
        }
        self.history[self.next] = Some((changed_at, banner));
        self.next = (self.next + 1) % self.history.len();
    }

    /// A timestamp converted from another clock has finite precision. Both
    /// ends must fall within a single display interval, including expiration.
    pub fn capture_window(
        &self,
        generation: u64,
        gesture: u64,
        source: SidebarSource,
        earliest: Instant,
        latest: Instant,
    ) -> SidebarPress {
        let mut press = self.capture(generation, gesture, source, Some(earliest));
        if earliest > latest
            || self
                .history
                .iter()
                .flatten()
                .any(|(at, _)| earliest < *at && *at <= latest)
            || matches!(&press.banner, SidebarBanner::Visible(n) if n.visible_until <= latest)
        {
            press.banner = SidebarBanner::Unknown;
        }
        press
    }

    pub fn capture(
        &self,
        generation: u64,
        gesture: u64,
        source: SidebarSource,
        pressed_at: Option<Instant>,
    ) -> SidebarPress {
        let banner = pressed_at
            .and_then(|at| {
                (0..self.history.len()).find_map(|offset| {
                    let index = (self.next + self.history.len() - 1 - offset) % self.history.len();
                    let (since, banner) = self.history[index].as_ref()?;
                    if at < *since {
                        return None;
                    }
                    Some(match banner {
                        SidebarBanner::Visible(n) if at >= n.visible_until => SidebarBanner::None,
                        other => other.clone(),
                    })
                })
            })
            .unwrap_or(SidebarBanner::Unknown);
        SidebarPress {
            generation,
            gesture,
            source,
            pressed_at,
            banner,
            lease: None,
            control: None,
        }
    }
}
