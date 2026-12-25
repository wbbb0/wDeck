//! Gamescope parks the Steam pointer at the lower-right pixel on idle.
//! Preserve native hover with a single, cancellable response to that event.
//! Never move application windows or change cursor hiding in games.
use super::*;
use std::time::{Duration, Instant};
use x11rb::protocol::xproto::{PropertyNotifyEvent, Timecoord};

const STEAM_CLIENT: u32 = 769;

#[derive(Default)]
pub(crate) enum Hover {
    #[default]
    Idle,
    Visible(Timecoord),
    Parked {
        start: Timecoord,
        end: u32,
        at: Instant,
    },
}

impl Hover {
    pub fn deadline(&self) -> Option<Instant> {
        match self {
            Self::Parked { at, .. } => Some(*at),
            _ => None,
        }
    }
}

impl ExpectedFocus {
    pub(crate) fn same_client(&self, other: &Self) -> bool {
        self.keyboard == self.base
            && other.keyboard == other.base
            && self.base == other.base
            && self.app_id == other.app_id
    }
}

impl Display {
    pub fn cursor_feedback(
        &self,
        event: &PropertyNotifyEvent,
        expected: ExpectedFocus,
        hover: &mut Hover,
    ) {
        if event.window != self.root
            || event.atom != self.atoms.GAMESCOPE_CURSOR_VISIBLE_FEEDBACK
            || !self.gamescope
            || self.focus_control != crate::FocusControl::SessionOwner
            || expected.app_id != STEAM_CLIENT
            || expected.layer.is_some()
        {
            return;
        }
        match self.word(self.root, event.atom) {
            Some(1) if !matches!(hover, Hover::Visible(_)) => {
                // A short flick can finish before Gamescope reports visibility.
                // Snapshot the actual pointer once, without sampling past sessions.
                *hover = self
                    .connection
                    .query_pointer(self.root)
                    .ok()
                    .and_then(|q| q.reply().ok())
                    .filter(|p| p.same_screen)
                    .map(|p| {
                        Hover::Visible(Timecoord {
                            time: event.time,
                            x: p.root_x,
                            y: p.root_y,
                        })
                    })
                    .unwrap_or_default();
            }
            Some(1) => {}
            Some(0) => {
                if let Hover::Visible(start) = *hover {
                    // Let Steam process the leave before re-entering its menu.
                    // Same-frame motion can be coalesced, losing the re-entry.
                    *hover = Hover::Parked {
                        start,
                        end: event.time,
                        at: Instant::now() + Duration::from_millis(48),
                    };
                }
            }
            _ => *hover = Hover::Idle,
        }
    }

    pub fn finish_hover(&self, expected: ExpectedFocus, hover: Hover) {
        if let Hover::Parked { start, end, at } = hover {
            if at.elapsed() < Duration::from_millis(100)
                && self.word(self.root, self.atoms.GAMESCOPE_CURSOR_VISIBLE_FEEDBACK) == Some(0)
            {
                let _ = self.restore_hover(expected, start, end);
            }
        }
    }

    fn restore_hover(&self, expected: ExpectedFocus, start: Timecoord, end: u32) -> Option<()> {
        let actual = self.focus_signature().ok()?;
        if !self.matches_focus(actual, expected) && !self.in_menu(actual, expected) {
            return None;
        }
        let base = expected.base;
        let info = self
            .windows
            .as_ref()?
            .iter()
            .find(|w| w.window == base && w.app_id == STEAM_CLIENT && w.previewable())?;
        let (pid, true) = self.pid(base) else {
            return None;
        };
        if pid != info.pid || process_start(pid) != info.start_time {
            return None;
        }
        let geometry = self.connection.get_geometry(base).ok()?.reply().ok()?;
        let screen = self.connection.get_geometry(self.root).ok()?.reply().ok()?;
        if (geometry.x, geometry.y, geometry.width, geometry.height)
            != (0, 0, screen.width, screen.height)
        {
            return None;
        }
        let corner = (
            i16::try_from(screen.width).ok()?.checked_sub(1)?,
            i16::try_from(screen.height).ok()?.checked_sub(1)?,
        );
        let pointer = self
            .connection
            .query_pointer(self.root)
            .ok()?
            .reply()
            .ok()?;
        if !pointer.same_screen
            || (pointer.root_x, pointer.root_y) != corner
            || pointer.child != base
            || u16::from(pointer.mask) & 0x1f00 != 0
        {
            return None;
        }
        // Xwayland's motion history excludes the compositor's synthetic park.
        // Query only this visibility interval and reject real corner motion.
        let since = end.wrapping_sub(end.wrapping_sub(start.time).min(6000));
        let history = self
            .connection
            .get_motion_events(self.root, since, end)
            .ok()?
            .reply()
            .ok()?;
        let (x, y) = hover_position(&history.events, start, corner, end)?;
        // Warp only if the pointer is STILL parked, checked atomically by X.
        self.connection
            .warp_pointer(self.root, self.root, corner.0, corner.1, 1, 1, x, y)
            .ok()?
            .check()
            .ok()
    }
}

fn hover_position(
    events: &[Timecoord],
    start: Timecoord,
    corner: (i16, i16),
    end: u32,
) -> Option<(i16, i16)> {
    let Timecoord { time, x, y } = events
        .last()
        .copied()
        .filter(|e| e.time != start.time)
        .unwrap_or(start);
    if !(250..=6000).contains(&end.wrapping_sub(time))
        || !(0..=corner.0).contains(&x)
        || !(0..=corner.1).contains(&y)
        || (x, y) == corner
    {
        return None;
    }
    Some((x, y))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn short_flick_uses_visibility_sample_until_new_motion_arrives() {
        let shown = Timecoord {
            time: 100,
            x: 140,
            y: 48,
        };
        let at = |events: &[Timecoord]| hover_position(events, shown, (1919, 1079), 3100);
        assert_eq!(at(&[]), Some((140, 48)));
        assert_eq!(
            at(&[Timecoord {
                x: 4,
                y: 0,
                ..shown
            }]),
            Some((140, 48))
        );
        assert_eq!(
            at(&[Timecoord {
                time: 150,
                x: 235,
                ..shown
            }]),
            Some((235, 48))
        );
    }

    #[test]
    fn hover_requires_a_recent_idle_sample_and_never_overrides_actual_corner_motion() {
        let sample = Timecoord {
            time: u32::MAX - 1499,
            x: 22,
            y: 88,
        };
        let at = |events: &[Timecoord]| {
            hover_position(
                events,
                Timecoord {
                    time: u32::MAX - 5000,
                    ..sample
                },
                (1919, 1079),
                1500,
            )
        };
        assert_eq!(at(&[sample]), Some((22, 88)));
        assert_eq!(at(&[]), None);
        assert_eq!(
            at(&[
                sample,
                Timecoord {
                    time: 1499,
                    ..sample
                }
            ]),
            None
        );
        assert_eq!(
            at(&[Timecoord {
                x: 1919,
                y: 1079,
                ..sample
            }]),
            None
        );
        assert_eq!(at(&[Timecoord { x: -1, ..sample }]), None);
    }
}
