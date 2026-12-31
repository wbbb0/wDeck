use crate::{absolute, Core};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};
use wdeck_device::{AudioReading, AudioTarget, DeviceError};
use wdeck_protocol::{Event, Role, VolumeIndicator};

const INDICATOR_DURATION: Duration = Duration::from_millis(1_200);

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

struct Hold {
    target: AudioTarget,
    up: bool,
    repeat: StepPermit,
}

impl Drop for Hold {
    fn drop(&mut self) {
        self.repeat.scope.revoke();
    }
}

#[derive(Clone)]
pub(super) struct StepPermit {
    pub scope: Scope,
    seat: crate::scene::PowerSeat,
}

impl StepPermit {
    pub fn live(&self) -> bool {
        self.scope.live() && self.seat.current()
    }
}

#[derive(Default)]
pub(super) struct Controls {
    outputs: absolute::Pending<Target>,
    inputs: absolute::Pending<Target>,
    hold: Option<Hold>,
    presses: Scope,
}

impl Drop for Controls {
    fn drop(&mut self) {
        self.presses.revoke();
    }
}

pub(super) struct Readback {
    pub input: bool,
    pub ticket: Option<u64>,
    pub scope: Option<Scope>,
    pub reading: Option<AudioReading>,
    pub error: Option<DeviceError>,
    pub output_stepped: bool,
}

impl Readback {
    pub fn indicator(&self) -> Option<VolumeIndicator> {
        if !self.output_stepped {
            return None;
        }
        self.reading.as_ref().map(|reading| VolumeIndicator {
            percent: reading.level.percent.min(100) as u8,
            muted: reading.level.muted,
        })
    }
}

#[derive(Default)]
pub(super) struct Indicator {
    value: Option<(VolumeIndicator, Instant)>,
    rendered_on: Option<Role>,
}

impl Indicator {
    fn update(&mut self, value: VolumeIndicator, now: Instant) {
        self.value = Some((value, now + INDICATOR_DURATION));
    }

    fn active(&self, now: Instant) -> Option<VolumeIndicator> {
        self.value
            .filter(|&(_, deadline)| now < deadline)
            .map(|(value, _)| value)
    }

    fn expire(&mut self, now: Instant) -> bool {
        if self.value.is_some_and(|(_, deadline)| deadline <= now) {
            self.value = None;
            return true;
        }
        false
    }
}

impl Core {
    pub(super) fn show_volume_indicator(&mut self, value: VolumeIndicator) -> anyhow::Result<()> {
        if self.control.leaving.is_none() {
            self.volume_indicator.update(value, Instant::now());
            self.refresh_volume_surface()?;
        }
        Ok(())
    }

    pub(super) fn volume_needs_passive_shell(&self) -> bool {
        self.volume_indicator.active(Instant::now()).is_some()
            && (self
                .focus
                .active()
                .is_some_and(|owner| owner.role.is_none())
                || self.volume_indicator.rendered_on == Some(Role::Shell)
                    && self
                        .focus
                        .current
                        .as_ref()
                        .is_some_and(|s| s.layer.as_ref().is_some_and(|layer| layer.passive())))
    }

    pub(super) fn refresh_volume_surface(&mut self) -> anyhow::Result<()> {
        self.render_volume_indicator();
        if self.volume_needs_passive_shell()
            && self.focus.overlay.is_none()
            && self
                .ui
                .start(&self.paths.bin, Role::Shell, &self.theme, &self.status)
                .is_ok()
        {
            self.ready_window()?;
        }
        Ok(())
    }

    pub(super) fn render_volume_indicator(&mut self) {
        let value = self.volume_indicator.active(Instant::now());
        let surface = self.overlay_role().or_else(|| {
            self.focus
                .active()
                .and_then(|owner| owner.role)
                .map(|role| self.focus.page_host(role))
        });
        let next = surface.zip(value);
        let role = next.map(|(role, _)| role);
        if let Some(prior) = self
            .volume_indicator
            .rendered_on
            .filter(|&prior| Some(prior) != role)
        {
            self.ui.emit(prior, Event::VolumeIndicator(None));
        }
        self.volume_indicator.rendered_on = role;
        if let Some((role, value)) = next {
            self.ui.emit(role, Event::VolumeIndicator(Some(value)));
        }
    }

    pub(super) fn expire_volume_indicator(&mut self) -> anyhow::Result<()> {
        if self.volume_indicator.expire(Instant::now()) {
            self.render_volume_indicator();
            self.hide_unused_passive_shell()?;
        }
        Ok(())
    }

    pub(super) fn cancel_passive_volume_indicator(&mut self) {
        if self.volume_needs_passive_shell() {
            self.volume_indicator.value = None;
            self.render_volume_indicator();
        }
    }
}

impl Controls {
    pub fn begin_hold(
        &mut self,
        target: AudioTarget,
        up: bool,
        seat: crate::scene::PowerSeat,
    ) -> StepPermit {
        // Taps survive ordinary release and can batch within one input lease.
        // Each hold has its own, shorter lifetime.
        if !self.presses.live() {
            self.presses = Scope::default();
        }
        self.hold = Some(Hold {
            target,
            up,
            repeat: StepPermit {
                scope: Scope::default(),
                seat: seat.clone(),
            },
        });
        StepPermit {
            scope: self.presses.clone(),
            seat,
        }
    }

    pub fn retire_steps(&mut self) {
        self.presses.revoke();
        self.stop_hold();
    }

    pub fn stop_hold(&mut self) {
        self.hold = None;
    }

    pub fn observe_output(&mut self, current: Option<&AudioTarget>) {
        if self
            .hold
            .as_ref()
            .is_some_and(|held| Some(&held.target) != current || !held.repeat.live())
        {
            self.stop_hold();
        }
    }

    pub fn repeat(
        &mut self,
        current: Option<&AudioTarget>,
    ) -> Option<(AudioTarget, bool, StepPermit)> {
        self.observe_output(current);
        let held = self.hold.as_ref()?;
        // Only one extra reference can be in the queue, worker or readback.
        // Skip elapsed ticks instead of queuing a burst behind slow audio I/O.
        (Arc::strong_count(&held.repeat.scope.0) == 1)
            .then(|| (held.target.clone(), held.up, held.repeat.clone()))
    }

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
        let input = target.device.input();
        let (slot, other) = if input {
            (&mut self.inputs, &mut self.outputs)
        } else {
            (&mut self.outputs, &mut self.inputs)
        };
        if !target.scope.live() || !slot.request(ticket, target, level, enqueue) {
            return false;
        }
        other.seal();
        if !input {
            self.stop_hold();
        }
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
    fn slow_audio_has_one_repeat_until_readback_and_never_retargets() {
        let mut controls = Controls::default();
        let seat = crate::scene::SeatEvidence::new(false).power_seat().unwrap();
        let output = target(47);
        let first = controls.begin_hold(output.clone(), true, seat.clone());
        let (bound, up, pending) = controls.repeat(Some(&output)).unwrap();
        assert!(up && pending.live());
        assert_eq!(bound, output);
        assert_ne!(first.scope, pending.scope);
        for _ in 0..100 {
            assert!(controls.repeat(Some(&output)).is_none());
        }
        let readback = pending.scope;
        assert!(controls.repeat(Some(&output)).is_none());
        drop(readback);
        let (_, _, pending) = controls.repeat(Some(&output)).unwrap();
        let second = controls.begin_hold(output.clone(), false, seat.clone());
        assert_eq!(first.scope, second.scope);
        assert!(first.live() && !pending.live());
        let (_, up, reverse) = controls.repeat(Some(&output)).unwrap();
        assert!(!up);
        controls.stop_hold();
        assert!(first.live() && second.live() && !reverse.live());
        assert!(controls.repeat(Some(&output)).is_none());
        for next in [Some(target(48)), None] {
            controls.begin_hold(output.clone(), false, seat.clone());
            let (_, _, pending) = controls.repeat(Some(&output)).unwrap();
            controls.observe_output(next.as_ref());
            assert!(!pending.live());
            assert!(controls.repeat(Some(&output)).is_none());
        }
        controls.retire_steps();
        let fresh = controls.begin_hold(output, true, seat);
        assert!(fresh.live() && !first.live() && !second.live());
        assert_ne!(first.scope, fresh.scope);
        drop(controls);
        assert!(!fresh.live());
    }

    #[test]
    fn volume_indicator_only_uses_hardware_step_readback() {
        let mut reply = Readback {
            input: false,
            ticket: Some(1),
            scope: Some(Scope::default()),
            reading: Some(AudioReading {
                target: target(47),
                level: AudioLevel {
                    percent: 45,
                    muted: true,
                },
            }),
            error: None,
            output_stepped: false,
        };
        assert_eq!(reply.indicator(), None);
        reply.ticket = None;
        reply.scope = None;
        reply.error = Some(DeviceError::Changed);
        assert_eq!(reply.indicator(), None);
        reply.error = None;
        assert_eq!(reply.indicator(), None);
        reply.output_stepped = true;
        assert_eq!(
            reply.indicator(),
            Some(VolumeIndicator {
                percent: 45,
                muted: true
            })
        );
    }

    #[test]
    fn successive_readbacks_extend_the_indicator_deadline() {
        let mut indicator = Indicator::default();
        let start = Instant::now();
        let value = VolumeIndicator {
            percent: 45,
            muted: false,
        };
        let latest = VolumeIndicator {
            percent: 50,
            muted: false,
        };
        indicator.update(value, start);
        let second = start + Duration::from_millis(100);
        indicator.update(latest, second);
        let first_deadline = start + INDICATOR_DURATION;
        assert!(!indicator.expire(first_deadline));
        assert_eq!(indicator.active(first_deadline), Some(latest));
        let second_deadline = second + INDICATOR_DURATION;
        assert!(indicator.expire(second_deadline));
        assert_eq!(indicator.active(second_deadline), None);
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
