//! Local Settings history. Session issues a fresh page and validates every
//! field before an entry can receive input again.
use wdeck_protocol::{SettingsMove as Move, SettingsRoute as Route};

pub(super) struct History<S> {
    pub(super) current: Option<Route>,
    trail: Vec<(Route, S)>,
    // Entries below this index predate the last external jump.
    temporary: Option<usize>,
}

impl<S> Default for History<S> {
    fn default() -> Self {
        Self {
            current: None,
            trail: Vec::new(),
            temporary: None,
        }
    }
}

impl<S> History<S> {
    pub(super) fn previous(&self) -> Option<Route> {
        // A parent created by a deep link has no presentation state yet.
        // Derive it from the destination instead of stacking placeholders.
        self.current
            .and_then(Route::parent)
            .or_else(|| self.trail.last().map(|(route, _)| *route))
    }

    pub(super) fn apply(
        &mut self,
        route: Route,
        movement: Move,
        dirty: bool,
        save: impl FnOnce() -> S,
    ) -> Option<S> {
        let previous = self.previous();
        let old = self.current.replace(route);
        if old == Some(route) {
            return None;
        }
        match movement {
            Move::Back if previous == Some(route) => {
                if self.trail.last().is_none_or(|(last, _)| *last != route) {
                    return None;
                }
                let (_, state) = self.trail.pop()?;
                if self.temporary.is_some_and(|start| self.trail.len() < start) {
                    self.temporary = None;
                }
                return Some(state);
            }
            Move::Category => {
                self.trail.retain(|(saved, _)| *saved != route);
                self.temporary = None;
                return None;
            }
            Move::Open | Move::Push => {
                let replace = self
                    .temporary
                    .take()
                    .filter(|_| movement == Move::Open && !dirty);
                if let Some(start) = replace {
                    self.trail.truncate(start);
                    self.temporary = Some(start);
                } else if let Some(route) = old {
                    self.trail.push((route, save()));
                    if movement == Move::Open {
                        self.temporary = Some(self.trail.len());
                    }
                }
            }
            // A fresh process might see just the current projection.
            Move::Replay | Move::Back => {
                self.trail.clear();
                self.temporary = None;
            }
        }
        // Re-enter the object without popping intervening drafts. Only one
        // snapshot per typed route can be retained, even after repeated jumps.
        let index = self.trail.iter().rposition(|(saved, _)| *saved == route)?;
        if self.temporary == Some(index + 1) {
            self.temporary = None;
        } else if let Some(start) = self.temporary.as_mut() {
            if index < *start {
                *start -= 1;
            }
        }
        Some(self.trail.remove(index).1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wdeck_protocol::{SettingsCategory as Cat, SettingsDevice as Dev};

    const DISPLAY: Route = Route::Device(Dev::Display);
    const WIFI: Route = Route::Device(Dev::Wifi);
    const NETWORK: Route = Route::Category(Cat::Network);

    #[test]
    fn direct_jump_returns_via_its_parent_and_keeps_the_original_sheet() {
        let mut stack = History::<u32>::default();
        stack.apply(DISPLAY, Move::Open, false, || unreachable!());
        stack.apply(WIFI, Move::Open, true, || 47);
        assert_eq!(stack.previous(), Some(NETWORK));
        stack.apply(WIFI, Move::Open, false, || unreachable!());
        stack.apply(NETWORK, Move::Back, false, || unreachable!());
        assert_eq!(stack.previous(), Some(DISPLAY));
        assert_eq!(
            stack.apply(DISPLAY, Move::Back, false, || unreachable!()),
            Some(47)
        );
        assert_eq!(stack.previous(), Some(Route::Category(Cat::Display)));
    }

    #[test]
    fn category_switch_and_replay_do_not_create_navigation_entries() {
        let mut stack = History::<u32>::default();
        stack.apply(NETWORK, Move::Open, false, || unreachable!());
        stack.apply(
            Route::Category(Cat::Power),
            Move::Category,
            false,
            || unreachable!(),
        );
        assert!(stack.previous().is_none());
        stack.apply(NETWORK, Move::Category, false, || unreachable!());
        stack.apply(WIFI, Move::Push, false, || 1);
        stack.apply(WIFI, Move::Replay, false, || unreachable!());
        assert_eq!(stack.previous(), Some(NETWORK));
        assert_eq!(
            stack.apply(NETWORK, Move::Back, false, || unreachable!()),
            Some(1)
        );
        assert!(stack.previous().is_none());
    }

    #[test]
    fn replace_only_the_unedited_temporary_segment() {
        let mut stack = History::<u32>::default();
        stack.apply(
            Route::Category(Cat::Display),
            Move::Open,
            false,
            || unreachable!(),
        );
        stack.apply(DISPLAY, Move::Push, false, || 1);
        stack.apply(WIFI, Move::Open, false, || 2);
        stack.apply(
            Route::Device(Dev::Bluetooth),
            Move::Open,
            false,
            || unreachable!(),
        );
        stack.apply(NETWORK, Move::Back, false, || unreachable!());
        assert_eq!(
            stack.apply(DISPLAY, Move::Back, false, || unreachable!()),
            Some(2)
        );
        stack.apply(WIFI, Move::Open, false, || 3);
        stack.apply(Route::Theme, Move::Open, true, || 4);
        stack.apply(
            Route::Category(Cat::Appearance),
            Move::Back,
            false,
            || unreachable!(),
        );
        assert_eq!(
            stack.apply(WIFI, Move::Back, false, || unreachable!()),
            Some(4)
        );
    }

    #[test]
    fn repeated_dirty_jumps_reuse_objects_and_keep_other_drafts() {
        let mut stack = History::<u32>::default();
        stack.apply(DISPLAY, Move::Open, false, || unreachable!());
        for i in 1..1000 {
            let target = if i % 2 == 1 { WIFI } else { DISPLAY };
            let restored = stack.apply(target, Move::Open, true, || i);
            assert_eq!(restored, (i > 1).then_some(i - 1));
            assert_eq!(stack.trail.len(), 1);
        }
        stack.apply(NETWORK, Move::Back, false, || unreachable!());
        assert_eq!(
            stack.apply(DISPLAY, Move::Back, false, || unreachable!()),
            Some(999)
        );
    }
}
