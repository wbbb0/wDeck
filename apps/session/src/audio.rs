use crate::absolute;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use wdeck_device::{AudioReading, AudioTarget, DeviceError};

#[derive(Clone, Debug, Default)]
pub(super) struct Scope(Arc<AtomicBool>);

impl Scope {
    pub fn live(&self) -> bool {
        !self.0.load(Ordering::Acquire)
    }

    pub fn revoke(&self) {
        self.0.store(true, Ordering::Release);
    }
}

impl PartialEq for Scope {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Scope {}

#[derive(Clone, Eq, PartialEq)]
pub(super) struct Target {
    pub device: AudioTarget,
    pub scope: Scope,
}

pub(super) type Write = absolute::Write<Target>;

#[derive(Default)]
pub(super) struct Controls {
    outputs: absolute::Pending<Target>,
    inputs: absolute::Pending<Target>,
}

pub(super) struct Readback {
    pub input: bool,
    pub ticket: Option<u64>,
    pub scope: Option<Scope>,
    pub reading: Option<AudioReading>,
    pub error: Option<DeviceError>,
}

impl Controls {
    pub fn displayed(&self, reading: &AudioReading, scope: &Scope) -> u8 {
        let slot = if reading.target.input() {
            &self.inputs
        } else {
            &self.outputs
        };
        let target = Target {
            device: reading.target.clone(),
            scope: scope.clone(),
        };
        slot.displayed(&target)
            .filter(|_| scope.live())
            .unwrap_or(reading.level.percent.min(100) as u8)
    }

    pub fn request(
        &mut self,
        ticket: u64,
        target: Target,
        level: u8,
        enqueue: impl FnOnce(Write) -> bool,
    ) -> bool {
        let (slot, other) = if target.device.input() {
            (&mut self.inputs, &mut self.outputs)
        } else {
            (&mut self.outputs, &mut self.inputs)
        };
        if !target.scope.live() || !slot.request(ticket, target, level, enqueue) {
            return false;
        }
        other.seal();
        true
    }

    pub fn seal(&mut self) {
        self.outputs.seal();
        self.inputs.seal();
    }

    pub fn finish(&mut self, input: bool, ticket: u64) -> bool {
        if input {
            self.inputs.finish(ticket)
        } else {
            self.outputs.finish(ticket)
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::collections::VecDeque;
    use wdeck_device::AudioLevel;

    pub(crate) fn target(index: u32) -> AudioTarget {
        serde_json::from_value(serde_json::json!({
            "input":false, "index":index, "name":format!("fixture_{index}"), "port":"speaker",
            "server":"/test/pulse/native", "cookie":"abcd:1234",
        }))
        .unwrap()
    }

    #[test]
    fn slow_readback_and_a_30_gesture_burst_keep_the_last_zero_target() {
        let mut controls = Controls::default();
        let scope = Scope::default();
        let device = target(47);
        let output = Target {
            device: device.clone(),
            scope: scope.clone(),
        };
        let mut latest = AudioReading {
            target: device,
            level: AudioLevel {
                percent: 40,
                muted: false,
            },
        };
        let mut queue = VecDeque::new();
        assert!(controls.request(1, output.clone(), 45, |job| {
            queue.push_back(job);
            true
        }));
        let (running, _, level) = queue.pop_front().unwrap().take();
        assert_eq!(level, 45);
        for level in (0..30).rev() {
            assert!(
                controls.request(100 + u64::from(level), output.clone(), level, |job| {
                    queue.push_back(job);
                    true
                })
            );
            assert_eq!(controls.displayed(&latest, &scope), level);
        }
        assert_eq!(queue.len(), 1);
        latest.level.percent = 45;
        assert!(!controls.finish(false, running));
        assert_eq!(controls.displayed(&latest, &scope), 0);
        let (ticket, _, level) = queue.pop_front().unwrap().take();
        assert_eq!(level, 0);
        assert!(controls.finish(false, ticket));
        latest.level.percent = 0;
        assert_eq!(controls.displayed(&latest, &scope), 0);
        assert!(controls.request(200, output, 50, |_| true));
        assert_eq!(controls.displayed(&latest, &scope), 50);
        assert!(controls.finish(false, 200));
        // The last write was refused and its readback was zero.
        assert_eq!(controls.displayed(&latest, &scope), 0);
    }

    #[test]
    fn seal_preserves_order_and_device_or_view_change_cannot_reuse_a_queued_slot() {
        let mut controls = Controls::default();
        let first = Target {
            device: target(47),
            scope: Scope::default(),
        };
        let replacement = Target {
            device: target(51),
            scope: Scope::default(),
        };
        let mut jobs = Vec::new();
        assert!(controls.request(1, first.clone(), 45, |job| {
            jobs.push(job);
            true
        }));
        controls.seal();
        assert!(controls.request(2, first.clone(), 63, |job| {
            jobs.push(job);
            true
        }));
        first.scope.revoke();
        assert!(!controls.request(3, first, 90, |_| panic!("revoked instance was queued")));
        assert!(controls.request(4, replacement, 0, |job| {
            jobs.push(job);
            true
        }));
        let writes: Vec<_> = jobs
            .into_iter()
            .map(|job| {
                let (ticket, target, level) = job.take();
                (ticket, target.scope.live(), level)
            })
            .collect();
        assert_eq!(writes, [(1, false, 45), (2, false, 63), (4, true, 0)]);
    }
}
