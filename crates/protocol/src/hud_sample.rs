//! Read-only measurements, already filtered for source identity and freshness.
//! None is unavailable. Zero is a reading. No sample implies no display work.
use serde::{Deserialize, Serialize};

/// Separate ages are maintained by Session, never by a host's repaint timer.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct HudSample {
    /// Frames per second in tenths, from the mean presentation interval.
    pub fps_tenths: Option<u32>,
    /// Mean interval between presentations in microseconds.
    pub frame_us: Option<u32>,
    /// Consecutive presentation intervals, oldest first. Empty after a gap.
    pub intervals_us: Vec<u32>,
    /// GPU engine use, normalized to the reported engine capacity (0..=100).
    pub gpu_percent: Option<u8>,
    /// Mean GPU engine work per observed frame, in microseconds.
    pub gpu_frame_us: Option<u32>,
    /// Busiest verified thread as a percentage of one CPU (0..=100).
    pub cpu_percent: Option<u8>,
    /// Runnable queue wait of that same thread, in milliseconds per second.
    pub queue_ms_per_sec: Option<u32>,
    /// Battery sensor, in tenths of a degree Celsius. Not SoC temperature.
    pub temperature_tenths_c: Option<i32>,
    pub battery_percent: Option<u8>,
    /// Hottest available CPU or GPU thermal zone, in tenths of a degree Celsius.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_temperature_tenths_c: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_temperature_tenths_c: Option<i32>,
}

impl HudSample {
    pub const MAX_INTERVALS: usize = 120;
}
