mod activity;
mod devices;
mod gamepad;
mod output;
mod seat;
#[cfg(target_arch = "x86_64")]
pub(crate) use seat::ticket_active;

use crate::{
    wake::{readable, wait, Wake},
    worker::{Backend, Batch},
    *,
};
pub use gamepad::Gamepad;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

const SOURCE_RECHECK: Duration = Duration::from_millis(750);
const FOCUS_RECHECK: Duration = Duration::from_millis(50);

struct PrivateGamepad {
    pad: Arc<Gamepad>,
    source: devices::NativeSource,
    physical: gamepad::Controls,
    emitted: gamepad::Controls,
    mapped: gamepad::MappedReport,
    active: bool,
    check_at: Instant,
}

impl PrivateGamepad {
    fn suspend(&mut self, wake: Arc<Wake>) -> (Option<gamepad::Retiring>, Result<(), OutputLoss>) {
        self.active = false;
        self.mapped = gamepad::MappedReport::default();
        let retiring = self.pad.stop_feedback(wake);
        let result = self
            .emitted
            .neutralize(&self.pad)
            .map_err(|error| OutputLoss::Backend(format!("neutralize private Xbox: {error}")));
        if result.is_err() {
            self.pad.invalidate();
        }
        (retiring, result)
    }
}

pub(crate) struct LinuxBackend {
    devices: devices::Devices,
    seat: Option<seat::Seat>,
    observe_activity: bool,
    observe_remote: bool,
    output: output::Output,
    output_seat: Option<u64>,
    output_fault: Option<OutputLoss>,
    activity: Option<activity::Monitor>,
    wake: Option<Arc<Wake>>,
    poll_fds: Vec<libc::pollfd>,
    private: Option<PrivateGamepad>,
    retiring: Option<gamepad::Retiring>,
}

impl LinuxBackend {
    fn authorized(&self) -> bool {
        self.seat.as_ref().is_none_or(seat::Seat::active)
    }

    fn record_cleanup(&mut self, result: &Result<(), OutputLoss>) {
        if result.is_err() {
            if let Some(seat) = &mut self.seat {
                seat.cleanup_failed();
            }
        }
    }

    pub fn new(options: InputOptions) -> std::io::Result<Self> {
        Ok(Self {
            devices: devices::Devices::new(options.devices),
            seat: seat::Seat::managed()?,
            observe_activity: false,
            observe_remote: false,
            output: output::Output::new(options.display),
            output_seat: None,
            output_fault: None,
            activity: None,
            wake: None,
            poll_fds: Vec::new(),
            private: None,
            retiring: None,
        })
    }
}

impl LinuxBackend {
    fn remote_output<T>(
        &mut self,
        valid: &dyn Fn() -> bool,
        submit: impl FnOnce(&mut output::Output, &mut dyn FnMut() -> bool) -> Result<T, OutputLoss>,
    ) -> Result<T, OutputLoss> {
        let expected = self.output_seat;
        submit(&mut self.output, &mut || {
            valid()
                && self.seat.as_mut().is_none_or(|s| s.can_inject(expected))
                && wait(&mut self.poll_fds, Some(Duration::ZERO)).is_ok()
                && self.poll_fds.iter().all(|fd| fd.revents == 0)
        })
    }
}

impl Backend for LinuxBackend {
    fn set_wake(&mut self, wake: Arc<Wake>) {
        self.wake = Some(wake);
    }

    fn wait_for_input(&mut self, wake: &Wake, interval: Duration) -> bool {
        self.poll_fds.clear();
        self.poll_fds.push(readable(wake.fd()));
        if let Some(seat) = &self.seat {
            if seat.refresh_due() {
                return true;
            }
            self.poll_fds.extend(seat.fds().map(readable));
        }
        self.poll_fds.extend(self.devices.fds().map(readable));
        if let Some(d) = self.activity.as_ref().and_then(|m| m.direct.as_ref()) {
            d.extend(&mut self.poll_fds);
        }
        self.poll_fds.extend(self.output.focus_fd().map(readable));
        let timeout = if self.authorized() {
            interval.min(self.devices.scan_wait(Instant::now()))
        } else {
            interval
        };
        if let Err(error) = wait(&mut self.poll_fds, Some(timeout)) {
            self.output_fault = Some(OutputLoss::Backend(format!("wait for input: {error}")));
        }
        true
    }

    fn seat_active(&self) -> bool {
        self.authorized() && self.devices.pair_ready()
    }

    fn seat_authorized(&self) -> bool {
        self.seat.as_ref().is_none_or(seat::Seat::authority_active)
    }

    fn active_seat_sequence(&self) -> Option<u64> {
        self.seat.as_ref().and_then(seat::Seat::active_sequence)
    }

    fn seat_activity(&mut self) -> Option<crate::SeatActivity> {
        self.seat.as_mut().and_then(seat::Seat::activity)
    }

    fn seat_revoked(&mut self, now: Instant) -> bool {
        let Some(seat) = &mut self.seat else {
            return false;
        };
        match seat.refresh(now) {
            seat::Change::Same => false,
            seat::Change::Issue(targets) => {
                self.devices.issue(targets);
                self.idle_tracking(self.observe_activity);
                false
            }
            seat::Change::Revoke => {
                self.activity = None;
                true
            }
        }
    }

    fn detach_seat(&mut self) {
        self.devices.issue(devices::Targets::default());
        self.devices.detach();
    }

    fn released_seat(&mut self, clean: bool) {
        if let Some(seat) = &mut self.seat {
            if !clean || self.retiring.is_none() {
                seat.finish(clean)
            }
        }
    }

    fn open_gamepad(&mut self, pad: Arc<Gamepad>) -> Result<(), OutputLoss> {
        if !pad.usable() {
            return Err("private Xbox device is unavailable".into());
        }
        let (source, physical) = self.devices.native_source()?;
        self.output.watch_native()?;
        let sources = [source.xbox, source.keyboard];
        self.private = Some(PrivateGamepad {
            pad,
            source,
            physical,
            emitted: gamepad::Controls::default(),
            mapped: gamepad::MappedReport::default(),
            active: false,
            check_at: Instant::now() + SOURCE_RECHECK,
        });
        self.devices.capture_private(Some(sources));
        Ok(())
    }

    fn close_gamepad(&mut self) -> Result<(), OutputLoss> {
        let Some(mut route) = self.private.take() else {
            return Ok(());
        };
        self.devices.capture_private(None);
        let (retiring, result) = route.suspend(self.wake.as_ref().expect("input wake").clone());
        if retiring.is_some() {
            self.retiring = retiring;
        }
        let watch = self.output.stop_native_watch();
        self.record_cleanup(&result);
        result.and(watch)
    }

    fn gamepad_quiet(&self) -> bool {
        self.retiring.is_none() && self.private.as_ref().is_none_or(|route| !route.active)
    }
    fn gamepad_settled(&self) -> bool {
        self.retiring.is_none()
    }

    fn managed_sources(&self) -> Option<[u64; 2]> {
        self.private
            .as_ref()
            .map(|route| [route.source.xbox, route.source.keyboard])
    }

    fn gamepad_off_center(&self) -> bool {
        self.private
            .as_ref()
            .is_some_and(|route| !route.physical.centered())
    }

    fn update_gamepad(
        &mut self,
        wanted: bool,
        released: bool,
        now: Instant,
    ) -> Result<Option<bool>, OutputLoss> {
        if let Some(retiring) = &self.retiring {
            // A removed evdev source cannot keep vibrating. For the managed
            // seat it must not turn a physical unplug into an authority fault.
            match retiring.settled(now, self.seat.is_some()) {
                Ok(false) => return Ok(None),
                Ok(true) => {
                    self.retiring = None;
                    self.released_seat(true);
                }
                Err(error) => {
                    self.retiring = None;
                    if let Some(seat) = &mut self.seat {
                        seat.cleanup_failed();
                    }
                    self.released_seat(false);
                    return Err(OutputLoss::Backend(error.to_string()));
                }
            }
        }
        let Some(route) = &mut self.private else {
            return Ok(Some(false));
        };
        if route.active && !wanted {
            let (retiring, result) = route.suspend(self.wake.as_ref().expect("input wake").clone());
            self.retiring = retiring;
            if result.is_err() {
                if let Some(seat) = &mut self.seat {
                    seat.cleanup_failed();
                }
                result?;
            }
        }
        if !route.active && wanted && released && route.physical.centered() {
            // The two grabbed nodes may have more data queued independently.
            // Finish reading both before every first report and every rearm.
            if !self.devices.native_queue_drained(&route.source)? {
                return Ok(Some(false));
            }
            route.pad.play_on(
                route.source.feedback.clone(),
                self.wake.as_ref().expect("input wake").clone(),
            );
            route.active = true;
        }
        Ok(self.retiring.is_none().then_some(route.active))
    }

    fn native_control(
        &mut self,
        device: u64,
        kind: u16,
        code: u16,
        value: i32,
    ) -> Result<(), OutputLoss> {
        let Some(route) = self
            .private
            .as_mut()
            .filter(|route| route.source.xbox == device)
        else {
            return Ok(());
        };
        route.physical.update(kind, code, value);
        Ok(())
    }

    fn recovered_axes(&self) -> Option<[i32; 6]> {
        self.devices.recovered_axes()
    }

    fn keyboard_read_before(&self) -> Option<(u64, Duration)> {
        self.devices.keyboard_read_before()
    }
    fn retire_reports(&mut self) {
        self.devices.retire_reports();
    }
    fn idle_tracking(&mut self, enabled: bool) {
        self.observe_activity = enabled;
        let enabled = (enabled || self.observe_remote) && self.authorized();
        if self.activity.is_some() == enabled {
            return;
        }
        self.activity =
            enabled.then(|| activity::Monitor::start(self.wake.clone(), self.observe_remote));
    }
    fn remote_tracking(&mut self, enabled: bool) {
        self.observe_remote = enabled;
        self.activity = None;
        self.idle_tracking(self.observe_activity);
    }
    fn remote_observation(&self) -> remote::Observation {
        let mut observation = self
            .activity
            .as_ref()
            .and_then(|m| m.direct.as_ref())
            .map_or_else(Default::default, |d| d.observation);
        observation.pending = !self.devices.remote_boundary();
        observation
    }
    fn remote_drained(&mut self) -> bool {
        if !self.devices.remote_boundary() {
            return false;
        }
        self.poll_fds.clear();
        self.poll_fds.extend(self.devices.fds().map(readable));
        if let Some(d) = self.activity.as_ref().and_then(|m| m.direct.as_ref()) {
            d.extend(&mut self.poll_fds);
        }
        wait(&mut self.poll_fds, Some(Duration::ZERO)).is_ok()
            && self.poll_fds.iter().all(|fd| fd.revents == 0)
    }
    fn remote_plan(&mut self, text: &str) -> Result<Option<Vec<remote::Step>>, OutputLoss> {
        self.output.remote_plan(text)
    }
    fn remote_point(
        &mut self,
        button: MouseButton,
        valid: &dyn Fn() -> bool,
    ) -> Result<Option<(i16, i16)>, OutputLoss> {
        self.remote_output(valid, |out, ready| out.remote_point(button, ready))
    }
    fn remote_write(
        &mut self,
        step: remote::Step,
        valid: &dyn Fn() -> bool,
    ) -> Result<bool, OutputLoss> {
        self.remote_output(valid, |out, ready| out.remote_write(step, ready))
    }
    fn poll(&mut self, now: Instant, modifier: Option<Button>, batch: &mut Batch) {
        if !self.authorized() {
            return;
        }
        let preceding_fault = self.output_fault.take();
        self.devices.poll(now, modifier, batch);
        if let Some(activity) = &mut self.activity {
            if let Some(d) = &mut activity.direct {
                d.poll(&self.devices, now, self.observe_activity, batch);
            } else {
                batch.extend(activity.events.try_iter().map(Ok));
            }
        }
        if let Some(route) = &mut self.private {
            let resynced = batch.iter().any(|event| {
                matches!(event, Ok(PhysicalEvent::Resynchronized { device, .. }) if *device == route.source.xbox)
            });
            let recheck = resynced || now >= route.check_at;
            self.output_fault = self
                .devices
                .verify_native_source(&route.source, recheck)
                .and_then(|()| {
                    if recheck {
                        route.check_at = now + SOURCE_RECHECK;
                        if !route.pad.usable() {
                            return Err("private Xbox device disappeared".into());
                        }
                    }
                    self.output.check_native_focus(now, resynced)
                })
                .err();
        }
        if preceding_fault.is_some() {
            self.output_fault = preceding_fault;
        }
    }
    fn prepare(&mut self, target: Target, mode: OutputMode) -> Result<(), OutputLoss> {
        let expected = self.active_seat_sequence();
        self.output.prepare(target, mode)?;
        if expected.is_some() && self.seat.as_mut().is_some_and(|s| !s.can_inject(expected)) {
            return Err(OutputLoss::SeatUnavailable);
        }
        self.output_seat = expected;
        Ok(())
    }
    fn output(&mut self, event: OutputEvent) -> Result<(), OutputLoss> {
        match event {
            OutputEvent::RawAxis(..) | OutputEvent::Button(OutputButton::Gamepad(_), _) => {
                if let Some(report) = self
                    .private
                    .as_mut()
                    .filter(|route| route.active)
                    .map(|route| &mut route.mapped)
                {
                    report.accept(event)
                } else if matches!(
                    event,
                    OutputEvent::RawAxis(_, 0)
                        | OutputEvent::Button(OutputButton::Gamepad(_), false)
                ) {
                    // close_gamepad already neutralized this instance.
                    Ok(())
                } else {
                    Err("mapped Xbox output has no live private route".into())
                }
            }
            _ => self.output.write(event),
        }
    }
    fn keyboard_output(&mut self, key: Key, pressed: bool) -> Result<(), OutputLoss> {
        self.output.write_keyboard(key, pressed)
    }
    fn flush(&mut self) -> Result<(), OutputLoss> {
        let expected = self.output_seat;
        self.output
            .flush_if(|| self.seat.as_mut().is_none_or(|s| s.can_inject(expected)))?;
        // The final XTest reply may span a revocation. No queued Xbox
        // report may cross that edge, including a mixed keyboard/pad frame.
        self.check_output_seat()?;
        if let Some(route) = self.private.as_mut().filter(|route| route.active) {
            route
                .mapped
                .flush(&mut route.emitted, &route.pad)
                .map_err(|error| OutputLoss::Backend(format!("write mapped Xbox: {error}")))?;
        }
        Ok(())
    }
    fn verify_focus(&self) -> Result<(), OutputLoss> {
        self.output.verify_focus()
    }
    fn check_output_seat(&mut self) -> Result<(), OutputLoss> {
        if self
            .seat
            .as_mut()
            .is_some_and(|s| !s.can_inject(self.output_seat))
        {
            return Err(OutputLoss::SeatUnavailable);
        }
        Ok(())
    }
    fn begin_output_batch(&self) {
        self.output.begin_batch();
    }
    fn output_ready(&self) -> Result<(), OutputLoss> {
        self.output.ready()
    }
    fn fence_owns_releases(&self) -> bool {
        true
    }
    fn fence(&mut self) -> Result<(), OutputLoss> {
        let expected = self.output_seat;
        let result = self
            .output
            .retire(|| self.seat.as_mut().is_none_or(|s| s.owns_output(expected)));
        self.record_cleanup(&result);
        result
    }
    fn take_output_fault(&mut self) -> Option<OutputLoss> {
        self.output_fault.take()
    }
    fn devices(&mut self, selectors: Vec<DeviceSelector>) -> Vec<PhysicalEvent> {
        self.devices.configure(selectors)
    }
    fn calibrate(
        &mut self,
        device: u64,
        axis: Axis,
        calibration: AxisCalibration,
    ) -> Result<Vec<PhysicalEvent>, String> {
        self.devices.calibrate(device, axis, calibration)
    }
    fn poll_interval(&self) -> Duration {
        if self.private.is_some() || self.retiring.is_some() {
            return FOCUS_RECHECK;
        }
        SOURCE_RECHECK
    }
}
