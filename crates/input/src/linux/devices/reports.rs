use super::*;

// One read per node and poll. A stuck partial report cannot retain the
// other node indefinitely, or exhaust the worker with an expired deadline.
pub(super) const HALF_FRAME_TIMEOUT: Duration = Duration::from_millis(50);
const MAX_PENDING: usize = MAX_MAPPED_REPORT * 16;

#[derive(Default)]
pub(super) struct ReportOrder {
    pub pending: Vec<(SystemTime, bool, PhysicalEvent)>,
    partial_due: Option<Instant>,
    boundary: Option<SystemTime>,
    pub keyboard: Option<(u64, Duration)>,
}

impl ReportOrder {
    pub fn clear(&mut self) {
        self.pending.clear();
        if self.pending.capacity() > MAX_PENDING {
            self.pending = Vec::new();
        }
        self.begin();
    }

    pub fn begin(&mut self) {
        self.partial_due = None;
        self.boundary = None;
        self.keyboard = None;
    }

    pub fn wait(&self, now: Instant) -> Option<Duration> {
        self.partial_due
            .map(|at| at.saturating_duration_since(now))
            .or_else(|| (!self.pending.is_empty()).then_some(Duration::ZERO))
    }

    // The next unread stamp can equal the last one. Only publish strictly
    // earlier reports, even when the next read lands in a later worker poll.
    pub fn observe(
        &mut self,
        before: SystemTime,
        last: Option<SystemTime>,
        drained: bool,
        partial: Option<(SystemTime, Instant)>,
        keyboard: Option<u64>,
    ) {
        let mut until = if drained {
            before
        } else {
            last.unwrap_or(SystemTime::UNIX_EPOCH)
        };
        if let Some((first, since)) = partial {
            until = until.min(first);
            let due = since + HALF_FRAME_TIMEOUT;
            self.partial_due = Some(self.partial_due.map_or(due, |previous| previous.min(due)));
        }
        self.boundary = Some(self.boundary.map_or(until, |previous| previous.min(until)));
        if let Some(id) = keyboard {
            self.keyboard = until
                .duration_since(SystemTime::UNIX_EPOCH)
                .ok()
                .map(|t| (id, t));
        }
    }

    pub fn publish(&mut self, out: &mut Vec<Result<PhysicalEvent, String>>) -> bool {
        if self.pending.len() > MAX_PENDING {
            return false;
        }
        // Stable order inside each report, keyboard before Xbox on ties.
        self.pending.sort_by_key(|&(stamp, xbox, _)| (stamp, xbox));
        let count = self
            .pending
            .partition_point(|(stamp, _, _)| self.boundary.is_none_or(|until| *stamp < until));
        out.extend(self.pending.drain(..count).map(|(_, _, event)| Ok(event)));
        // An unrelated stream of axes must not postpone a held chassis key.
        // But never settle across an earlier release held for the other node.
        if let Some((_, before)) = &mut self.keyboard {
            for (_, _, event) in &self.pending {
                match event {
                    PhysicalEvent::QuickEdge { stamp, .. } => *before = (*before).min(*stamp),
                    PhysicalEvent::Button {
                        button: Button::QuickAccess,
                        ..
                    } => *before = Duration::ZERO,
                    _ => {}
                }
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn t(us: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_micros(us)
    }
    fn key(device: u64) -> PhysicalEvent {
        PhysicalEvent::Button {
            device,
            button: if device == 1 {
                Button::Up
            } else {
                Button::BackLeft
            },
            pressed: true,
        }
    }

    #[test]
    fn earlier_or_tied_keyboard_report_in_next_read_precedes_xbox_in_either_order() {
        for reverse in [true, false] {
            for keyboard in [18, 19, 20] {
                let mut order = ReportOrder::default();
                let mut out = vec![];
                order.pending.push((t(19), true, key(1)));
                for xbox in [reverse, !reverse] {
                    order.observe(t(40), Some(t(17)), xbox, None, (!xbox).then_some(2));
                }
                assert!(order.publish(&mut out) && out.is_empty());
                order.begin();
                order.pending.push((t(keyboard), false, key(2)));
                order.observe(t(41), None, true, None, Some(2));
                order.observe(t(42), None, true, None, None);
                assert!(order.publish(&mut out));
                assert_eq!(out.len(), 2);
                assert!(
                    matches!(out[0],Ok(PhysicalEvent::Button { device, .. }) if device == if keyboard <= 19 { 2 } else { 1 })
                );
            }
        }
    }

    #[test]
    fn half_frame_bounds_release_and_wake_without_waiting_on_unrelated_axes() {
        let now = Instant::now();
        let mut order = ReportOrder::default();
        let mut out = vec![];
        order.observe(t(900_000), None, true, Some((t(399_999), now)), Some(2));
        order.pending.push((t(500_000), true, key(1)));
        assert!(order.publish(&mut out) && out.is_empty());
        assert_eq!(order.keyboard, Some((2, Duration::from_micros(399_999))));
        assert_eq!(order.wait(now), Some(HALF_FRAME_TIMEOUT));
        order.begin();
        order.observe(t(900_000), None, true, None, Some(2));
        order.observe(t(900_001), Some(t(300_000)), false, None, None);
        assert!(order.publish(&mut out) && out.is_empty());
        assert_eq!(order.keyboard, Some((2, Duration::from_micros(900_000))));
        order.pending.push((
            t(399_999),
            false,
            PhysicalEvent::QuickEdge {
                device: 2,
                at: now,
                stamp: Duration::from_micros(399_999),
                pressed: false,
            },
        ));
        assert!(order.publish(&mut out) && out.is_empty());
        assert_eq!(order.keyboard, Some((2, Duration::from_micros(399_999))));
        order
            .pending
            .resize_with(MAX_PENDING + 1, || (t(10), true, key(1)));
        assert!(!order.publish(&mut out));
        order.clear();
        assert!(order.pending.is_empty() && order.pending.capacity() <= MAX_PENDING);
    }
}
