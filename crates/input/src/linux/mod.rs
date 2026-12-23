mod devices;
mod output;

use crate::{worker::Backend, *};
use std::time::{Duration, Instant};

pub(crate) struct LinuxBackend {
    devices: devices::Devices,
    output: output::Output,
}

impl LinuxBackend {
    pub fn new(options: InputOptions) -> Self {
        Self {
            devices: devices::Devices::new(options.devices),
            output: output::Output::new(options.display, options.allow_virtual_gamepad),
        }
    }
}

impl Backend for LinuxBackend {
    fn poll(&mut self, now: Instant) -> Vec<Result<PhysicalEvent, String>> {
        self.devices.poll(now)
    }
    fn prepare(&mut self, target: Target, mode: OutputMode) -> Result<(), String> {
        self.output.prepare(target, mode)
    }
    fn output(&mut self, event: OutputEvent) -> Result<(), String> {
        self.output.write(event)
    }
    fn flush(&mut self) -> Result<(), String> {
        self.output.flush()
    }
    fn before_navigation(&self) -> Result<(), String> {
        self.output.verify_navigation()
    }
    fn fence(&mut self) {
        self.output.fence();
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
