//! Presentation history belongs to one instance. A return target is a hint
//! to the service, never an operation or a reusable grant.
use wdeck_protocol::{SettingsMove as Move, SettingsRoute};

const MAX_DEPTH: usize = 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Route {
    Settings(SettingsRoute),
    Entry(u64),
}

impl Route {
    fn parent(self) -> Option<Self> {
        match self {
            Self::Settings(route) => route.parent().map(Self::Settings),
            Self::Entry(_) => None,
        }
    }
}

struct Candidate<S> {
    route: Route,
    movement: Move,
    dirty: bool,
    source: S,
    revision: u64,
    reused: Option<usize>,
}

pub(super) struct History<S> {
    pub(super) current: Option<Route>,
    trail: Vec<(Route, S)>,
    // Entries below this index predate the last external jump.
    temporary: Option<usize>,
    candidate: Option<Candidate<S>>,
}

impl<S> Default for History<S> {
    fn default() -> Self {
        Self {
            current: None,
            trail: Vec::new(),
            temporary: None,
            candidate: None,
        }
    }
}

impl<S> History<S> {
    pub(super) fn staging(&self) -> bool {
        self.candidate.is_some()
    }

    pub(super) fn shown(&self) -> Option<Route> {
        self.candidate
            .as_ref()
            .map(|candidate| candidate.route)
            .or(self.current)
    }

    /// A staged destination must never become the backdrop for a second
    /// candidate. Its source is the last committed presentation.
    pub(super) fn committed_source(&self) -> Option<&S> {
        if let Some(candidate) = &self.candidate {
            self.current.map(|_| &candidate.source)
        } else {
            self.trail.last().map(|(_, saved)| saved)
        }
    }

    /// Borrow a parked target for rendering without moving the back stack.
    /// The frame gate forbids user navigation until this candidate settles.
    pub(super) fn stage(
        &mut self,
        route: Route,
        movement: Move,
        dirty: bool,
        source: S,
        revision: u64,
    ) -> Option<S>
    where
        S: Default,
    {
        let (dirty, source, revision) = if let Some(previous) = self.candidate.take() {
            if let Some(index) = previous.reused {
                self.trail[index].1 = source;
            }
            (previous.dirty, previous.source, previous.revision)
        } else {
            (dirty, source, revision)
        };
        let reused = self.trail.iter().rposition(|(r, _)| *r == route);
        self.candidate = Some(Candidate {
            route,
            movement,
            dirty,
            source,
            revision,
            reused,
        });
        reused.map(|index| std::mem::take(&mut self.trail[index].1))
    }

    pub(super) fn finish(
        &mut self,
        commit: bool,
        park: impl FnOnce() -> S,
    ) -> Option<(S, bool, u64)> {
        let Candidate {
            route,
            movement,
            dirty,
            source,
            revision,
            reused,
        } = self.candidate.take()?;
        if commit {
            self.apply(route, movement, dirty, || source);
            return None;
        }
        if let Some(index) = reused {
            self.trail[index].1 = park();
        }
        Some((source, dirty, revision))
    }

    pub(super) fn previous(&self) -> Option<Route> {
        // A parent created by a deep link has no presentation state yet.
        // Derive it from the destination instead of stacking placeholders.
        self.current
            .and_then(Route::parent)
            .or_else(|| self.trail.last().map(|(route, _)| *route))
    }

    pub(super) fn full(&self, route: Route, movement: Move, dirty: bool) -> bool {
        self.current != Some(route)
            && self.trail.len() + 1 >= MAX_DEPTH
            && matches!(movement, Move::Open | Move::Push)
            && !(movement == Move::Open && !dirty && self.temporary.is_some())
            && !self.trail.iter().any(|(saved, _)| *saved == route)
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
            Move::Back if matches!(route, Route::Entry(_)) => {
                // The service can finish a whole subflow at once. Only the
                // specified entry and its ancestors still have live grants.
                self.temporary = None;
                let Some(index) = self.trail.iter().rposition(|(saved, _)| *saved == route) else {
                    self.trail.clear();
                    return None;
                };
                self.trail.truncate(index + 1);
                return self.trail.pop().map(|(_, state)| state);
            }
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

    const DISPLAY: Route = Route::Settings(SettingsRoute::Device(Dev::Display));
    const WIFI: Route = Route::Settings(SettingsRoute::Device(Dev::Wifi));
    const NETWORK: Route = Route::Settings(SettingsRoute::Category(Cat::Network));

    #[test]
    fn returning_directly_to_the_list_restores_the_row_and_retires_children() {
        let mut stack = History::<&str>::default();
        stack.apply(Route::Entry(1), Move::Replay, false, || unreachable!());
        stack.apply(Route::Entry(2), Move::Push, true, || "list");
        stack.apply(Route::Entry(3), Move::Push, true, || "menu");
        assert_eq!(
            stack.apply(Route::Entry(1), Move::Back, false, || unreachable!()),
            Some("list")
        );
        assert_eq!(stack.previous(), None);
    }

    #[test]
    fn distinct_entries_of_the_same_page_keep_their_own_selection() {
        let mut stack = History::<&str>::default();
        stack.apply(Route::Entry(1), Move::Replay, false, || unreachable!());
        stack.apply(Route::Entry(2), Move::Push, true, || "first");
        stack.apply(Route::Entry(3), Move::Push, true, || "second");
        stack.apply(Route::Entry(3), Move::Replay, false, || unreachable!());
        for (id, selected) in [(2, "second"), (1, "first")] {
            let target = Route::Entry(id);
            assert_eq!(stack.previous(), Some(target));
            assert_eq!(
                stack.apply(target, Move::Back, false, || unreachable!()),
                Some(selected)
            );
        }
        assert_eq!(stack.previous(), None);
    }

    #[test]
    fn depth_budget_allows_reuse_without_evicting_a_draft() {
        let mut stack = History::default();
        for id in 1..=MAX_DEPTH as u64 {
            assert!(!stack.full(Route::Entry(id), Move::Push, true));
            stack.apply(Route::Entry(id), Move::Push, true, || id - 1);
        }
        assert!(stack.full(Route::Entry(99), Move::Open, true));
        assert!(!stack.full(Route::Entry(1), Move::Push, true));
        assert_eq!(
            stack.apply(Route::Entry(1), Move::Push, true, || MAX_DEPTH as u64),
            Some(1)
        );
        assert_eq!(stack.trail.len(), MAX_DEPTH - 1);
        assert_eq!(stack.previous(), Some(Route::Entry(MAX_DEPTH as u64)));
    }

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
        assert_eq!(
            stack.previous(),
            Some(Route::Settings(SettingsRoute::Category(Cat::Display)))
        );
    }

    #[test]
    fn hud_and_legacy_device_links_resolve_to_their_own_categories() {
        let display = Route::Settings(SettingsRoute::Category(Cat::Display));
        let audio = Route::Settings(SettingsRoute::Category(Cat::Audio));
        let hud = Route::Settings(SettingsRoute::Hud);
        assert_eq!(
            Route::Settings(SettingsRoute::HudEditor).parent(),
            Some(hud)
        );
        assert_eq!(hud.parent(), Some(display));
        assert_eq!(DISPLAY.parent(), Some(display));
        assert_eq!(
            Route::Settings(SettingsRoute::Device(Dev::Audio)).parent(),
            Some(audio)
        );
        assert_eq!(audio.parent(), None);
        assert_eq!(display.parent(), None);
    }

    #[test]
    fn category_switch_and_replay_do_not_create_navigation_entries() {
        let mut stack = History::<u32>::default();
        stack.apply(NETWORK, Move::Open, false, || unreachable!());
        stack.apply(
            Route::Settings(SettingsRoute::Category(Cat::Power)),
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
            Route::Settings(SettingsRoute::Category(Cat::Display)),
            Move::Open,
            false,
            || unreachable!(),
        );
        stack.apply(DISPLAY, Move::Push, false, || 1);
        stack.apply(WIFI, Move::Open, false, || 2);
        stack.apply(
            Route::Settings(SettingsRoute::Device(Dev::Bluetooth)),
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
        stack.apply(
            Route::Settings(SettingsRoute::Theme),
            Move::Open,
            true,
            || 4,
        );
        stack.apply(
            Route::Settings(SettingsRoute::Category(Cat::Appearance)),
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
    fn a_failed_frame_restores_the_previous_route_and_the_parked_target() {
        let mut stack = History::<u32>::default();
        stack.apply(DISPLAY, Move::Open, false, || unreachable!());
        stack.apply(WIFI, Move::Open, true, || 10);
        assert_eq!(stack.stage(DISPLAY, Move::Open, true, 20, 7), Some(10));
        assert_eq!(stack.current, Some(WIFI));
        assert_eq!(stack.finish(false, || 11), Some((20, true, 7)));
        assert_eq!(stack.current, Some(WIFI));
        assert_eq!(stack.previous(), Some(NETWORK));
        assert_eq!(stack.stage(DISPLAY, Move::Open, true, 21, 8), Some(11));
        assert!(stack.finish(true, || unreachable!()).is_none());
        assert_eq!(stack.current, Some(DISPLAY));
        assert_eq!(stack.finish(false, || unreachable!()), None);
        stack.apply(
            Route::Settings(SettingsRoute::Category(Cat::Display)),
            Move::Back,
            false,
            || unreachable!(),
        );
        assert_eq!(
            stack.apply(WIFI, Move::Back, false, || unreachable!()),
            Some(21)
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
