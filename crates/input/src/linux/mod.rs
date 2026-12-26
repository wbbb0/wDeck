mod activity;
mod devices;
mod output;

use crate::{worker::Backend, *};
use std::time::{Duration, Instant};

pub(crate) struct LinuxBackend {
    devices: devices::Devices,
    output: output::Output,
    output_fault: Option<String>,
    activity: Option<activity::Monitor>,
}

impl LinuxBackend {
    pub fn new(options: InputOptions) -> Self {
        Self {
            devices: devices::Devices::new(options.devices),
            output: output::Output::new(options.display, options.allow_virtual_gamepad),
            output_fault: None,
            activity: None,
        }
    }
}

impl Backend for LinuxBackend {
    fn idle_tracking(&mut self, enabled: bool) {
        if self.activity.is_some() == enabled {
            return;
        }
        self.activity = enabled.then(activity::Monitor::start);
    }
    fn poll(&mut self, now: Instant) -> Vec<Result<PhysicalEvent, String>> {
        if let Err(error) = self.devices.maintain_passthrough(now, |releasing| {
            self.output.maintain_passthrough(now, releasing)
        }) {
            self.output_fault = Some(error);
            return Vec::new();
        }
        let mut batch = self.devices.poll(now);
        if let Some(activity) = &self.activity {
            batch.extend(activity.events.try_iter().map(Ok));
        }
        if self.devices.has_passthrough()
            && batch
                .iter()
                .any(|event| matches!(event, Err(_) | Ok(PhysicalEvent::Disconnect { .. })))
        {
            self.output_fault =
                Some("controller connection changed during native passthrough".into());
        }
        batch
    }
    fn prepare(&mut self, target: Target, mode: OutputMode) -> Result<(), String> {
        if self.devices.has_passthrough() {
            return Err("Xbox grab has not been reacquired".into());
        }
        self.output.prepare(target, mode)
    }
    fn output(&mut self, event: OutputEvent) -> Result<(), String> {
        self.output.write(event)
    }
    fn keyboard_output(&mut self, key: Key, pressed: bool) -> Result<(), String> {
        self.output.write_keyboard(key, pressed)
    }
    fn flush(&mut self) -> Result<(), String> {
        self.output.flush()
    }
    fn verify_focus(&self) -> Result<(), String> {
        self.output.verify_focus()
    }
    fn fence(&mut self) {
        self.output.fence();
    }
    fn passthrough(&mut self, enabled: bool) -> Result<Vec<PhysicalEvent>, String> {
        if enabled {
            self.devices.request_passthrough()?;
            if self.devices.has_passthrough() {
                self.output.watch_passthrough()?;
            }
            Ok(Vec::new())
        } else {
            let wait = self.devices.has_passthrough() && self.output.verify_passthrough().is_ok();
            let result = self.devices.revoke_passthrough(wait);
            self.output.stop_passthrough_watch();
            result
        }
    }
    fn reclaim_controller(&mut self) -> Result<Vec<PhysicalEvent>, String> {
        let result = self.devices.revoke_passthrough(false);
        self.output.stop_passthrough_watch();
        result
    }
    fn take_output_fault(&mut self) -> Option<String> {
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
        if self.devices.any() {
            Duration::from_millis(5)
        } else {
            Duration::from_millis(35)
        }
    }
}
