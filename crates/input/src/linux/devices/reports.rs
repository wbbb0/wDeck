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
        let mut consumed = 0;
        while consumed < count {
            let stamp = self.pending[consumed].0;
            let end =
                consumed + self.pending[consumed..count].partition_point(|(at, _, _)| *at == stamp);
            let mut report = crate::DirectionReport::default();
            for (_, _, event) in &self.pending[consumed..end] {
                report.observe(event);
            }
            out.push(Ok(PhysicalEvent::ReportGroup(Some(report))));
            // Move each event once; draining the whole prefix below retains
            // the warmed allocation, including at 250 Hz.
            for (_, _, event) in &mut self.pending[consumed..end] {
                out.push(Ok(std::mem::replace(
                    event,
                    PhysicalEvent::ReportGroup(None),
                )));
            }
            out.push(Ok(PhysicalEvent::ReportGroup(None)));
            consumed = end;
        }
        self.pending.drain(..count);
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
    fn equal_timestamp_reports_preserve_ordered_steps_but_one_report_diagonal_is_ignored() {
        let now = Instant::now();
        for separate in [true, false] {
            let mut engine = crate::tests::gestures::handheld(
                now,
                crate::Target::Ui { window: 0 },
                crate::Preset::desktop(),
            );
            engine.keys = crate::SystemKeys::Odin3;
            engine.configure(
                crate::InputCommand::SetDirections {
                    generation: engine.generation,
                    version: 1,
                    table: Some(Box::new(crate::DirectionTable {
                        entries: vec![crate::DirectionEntry {
                            sequence: vec![Button::Up, Button::Right],
                            keyboard: false,
                        }],
                    })),
                },
                now,
            );
            engine.physical(
                PhysicalEvent::Button {
                    device: 2,
                    button: Button::BackRight,
                    pressed: true,
                },
                now,
            );
            engine.effects.clear();
            let mut order = ReportOrder::default();
            let mut frame = |samples: &[(Button, bool)]| {
                order
                    .pending
                    .push((t(10), true, PhysicalEvent::MappedFrameStart { device: 1 }));
                for &(button, pressed) in samples {
                    order.pending.push((
                        t(10),
                        true,
                        PhysicalEvent::Button {
                            device: 1,
                            button,
                            pressed,
                        },
                    ));
                }
                order
                    .pending
                    .push((t(10), true, PhysicalEvent::MappedFrameEnd { device: 1 }));
            };
            if separate {
                frame(&[(Button::Up, true)]);
                frame(&[(Button::Up, false)]);
                frame(&[(Button::Right, true)]);
            } else {
                frame(&[(Button::Up, true), (Button::Right, true)]);
            }
            let mut out = vec![];
            assert!(order.publish(&mut out));
            let mut current = None;
            let mut samples = vec![];
            for event in out.into_iter().map(Result::unwrap) {
                match event {
                    PhysicalEvent::MappedFrameStart { device } => current = Some(device),
                    PhysicalEvent::MappedFrameEnd { device } => {
                        assert_eq!(current.take(), Some(device));
                        engine.mapped_frame(device, &mut samples, now);
                    }
                    event if current.is_some() => samples.push(event),
                    event => engine.physical(event, now),
                }
            }
            let count = engine
                .effects
                .iter()
                .filter(|effect| {
                    matches!(
                        effect,
                        crate::engine::Effect::Event(crate::InputEvent::DirectionComplete { .. })
                    )
                })
                .count();
            assert_eq!(count, usize::from(separate), "separate={separate}");
        }
    }

    #[test]
    fn timestamp_groups_keep_release_and_diagonal_facts_across_both_nodes() {
        let mut order = ReportOrder::default();
        let sample = |device, button, pressed| PhysicalEvent::Button {
            device,
            button,
            pressed,
        };
        order.pending = vec![
            (t(10), true, sample(1, Button::Down, true)),
            (t(10), false, sample(2, Button::BackRight, false)),
            (t(11), true, sample(1, Button::Up, true)),
            (t(11), true, sample(1, Button::Right, true)),
            (t(11), false, sample(2, Button::BackLeft, true)),
        ];
        let mut out = vec![];
        assert!(order.publish(&mut out));
        let groups: Vec<_> = out
            .iter()
            .filter_map(|event| match event {
                Ok(PhysicalEvent::ReportGroup(Some(report))) => Some(*report),
                _ => None,
            })
            .collect();
        assert_eq!(groups.len(), 2);
        assert!(groups[0].command_release);
        assert_eq!(groups[0].directions, 1 << 2);
        assert_eq!(groups[1].directions, 3);
        assert!(matches!(
            out[1],
            Ok(PhysicalEvent::Button {
                device: 2,
                button: Button::BackRight,
                ..
            })
        ));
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
                out.retain(|event| !matches!(event, Ok(PhysicalEvent::ReportGroup(_))));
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
