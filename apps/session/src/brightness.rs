//! Quick controls and settings share the device FIFO. Keep the latest selected
//! level separate from hardware readings until its own write has completed.
use std::{
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc,
    },
    time::Instant,
};
use wdeck_device::{Backlight, Device, DeviceError};

#[derive(Default)]
pub(super) struct Quick {
    pending: Option<(u64, u8)>,
    slot: Option<Arc<AtomicU8>>,
}

pub(super) struct Write {
    ticket: u64,
    level: Arc<AtomicU8>,
}

pub(super) struct Readback {
    pub ticket: u64,
    pub light: Option<Backlight>,
    pub error: Option<DeviceError>,
}

impl Quick {
    pub fn displayed(&self, confirmed: Option<&Backlight>) -> u8 {
        self.pending
            .map(|(_, level)| level)
            .or_else(|| confirmed.map(|v| v.percent))
            .unwrap_or(0)
    }

    pub fn request(&mut self, ticket: u64, level: u8, enqueue: impl FnOnce(Write) -> bool) -> bool {
        // Zero marks a consumed slot. Never resurrect one already taken by
        // the worker, or merge a later gesture across a display settings job.
        if !(1..=100).contains(&level) {
            return false;
        }
        if let (Some(slot), Some((_, target))) = (&self.slot, &mut self.pending) {
            let before = slot.load(Ordering::Relaxed);
            if before != 0
                && slot
                    .compare_exchange(before, level, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
            {
                *target = level;
                return true;
            }
        }
        let slot = Arc::new(AtomicU8::new(level));
        if !enqueue(Write {
            ticket,
            level: slot.clone(),
        }) {
            return false;
        }
        self.pending = Some((ticket, level));
        self.slot = Some(slot);
        true
    }

    pub fn seal(&mut self) {
        self.slot = None;
    }

    pub fn finish(&mut self, ticket: u64) -> bool {
        if self.pending.is_some_and(|(id, _)| id == ticket) {
            self.pending = None;
            self.seal();
            true
        } else {
            false
        }
    }
}

impl Write {
    fn take(self) -> (u64, u8) {
        (self.ticket, self.level.swap(0, Ordering::Relaxed))
    }

    pub fn apply(self, device: &Device) -> Readback {
        let (ticket, level) = self.take();
        let start = Instant::now();
        let result = device
            .main_backlight()
            .ok_or(DeviceError::Unavailable)
            .and_then(|v| device.set_main_brightness_percent(v.requested, level));
        let (light, error) = match result {
            Ok(v) => (Some(v), None),
            Err(e) => (device.main_backlight(), Some(e)),
        };
        log("quick", ticket, level, light.as_ref(), error, start);
        Readback {
            ticket,
            light,
            error,
        }
    }
}

pub(super) fn log(
    source: &str,
    ticket: u64,
    target: u8,
    light: Option<&Backlight>,
    error: Option<DeviceError>,
    start: Instant,
) {
    let result = error.map_or_else(|| "ok".into(), |e| format!("{e:?}"));
    let state = light.map_or_else(
        || "readback=unavailable".into(),
        |v| {
            format!(
                "requested={} actual={} percent={}",
                v.requested, v.actual, v.percent
            )
        },
    );
    let line = format!(
        "wDeck brightness source={source} ticket={ticket} target={target} {state} result={result} elapsed_ms={}\n",
        start.elapsed().as_millis());
    let _ = std::io::Write::write_all(&mut std::io::stderr(), line.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    fn backlight(percent: u8) -> Backlight {
        let raw = (u32::from(percent) * 4096).div_ceil(100);
        Backlight {
            max: 4096,
            actual: raw,
            requested: raw,
            percent,
            write_blocked: false,
        }
    }

    #[test]
    fn slow_device_burst_keeps_the_last_target_during_old_readbacks() {
        let mut quick = Quick::default();
        let mut jobs = VecDeque::new();
        let mut confirmed = backlight(9);
        assert!(quick.request(1, 10, |w| {
            jobs.push_back(w);
            true
        }));
        let (first, level) = jobs.pop_front().unwrap().take();
        assert_eq!((first, level), (1, 10));
        for value in 11..=95 {
            assert!(quick.request(u64::from(value), value, |w| {
                jobs.push_back(w);
                true
            }));
            // A status poll or an older volume snapshot must not move the slider.
            assert_eq!(quick.displayed(Some(&confirmed)), value);
        }
        assert_eq!(jobs.len(), 1);
        confirmed = backlight(level);
        assert!(!quick.finish(first));
        assert_eq!(quick.displayed(Some(&confirmed)), 95);
        let (latest, final_level) = jobs.pop_front().unwrap().take();
        assert_eq!((latest, final_level), (11, 95));
        assert!(quick.finish(latest));
        assert_eq!(quick.displayed(Some(&backlight(final_level))), 95);
        assert_eq!(quick.displayed(Some(&backlight(21))), 21);
    }

    #[test]
    fn settings_are_a_barrier_and_queue_failure_preserves_the_last_accepted_write() {
        let mut quick = Quick::default();
        let mut jobs = Vec::new();
        assert!(quick.request(1, 11, |w| {
            jobs.push(w);
            true
        }));
        quick.seal();
        assert!(!quick.request(2, 50, |_| false));
        assert_eq!(quick.displayed(None), 11);
        assert!(quick.request(3, 99, |w| {
            jobs.push(w);
            true
        }));
        assert!(quick.request(4, 8, |_| panic!("already queued")));
        let writes: Vec<_> = jobs.into_iter().map(Write::take).collect();
        assert_eq!(writes, [(1, 11), (3, 8)]);
        assert!(!quick.finish(1));
        assert_eq!(quick.displayed(Some(&backlight(11))), 8);
        // A failed final write returns its actual reading, even if it is off.
        assert!(quick.finish(3));
        assert_eq!(quick.displayed(Some(&backlight(0))), 0);
        assert_eq!(quick.displayed(Some(&backlight(11))), 11);
    }

    #[test]
    fn no_phantom_target_on_bad_input_or_full_queue() {
        let mut quick = Quick::default();
        for level in [0, 101, 255] {
            assert!(!quick.request(1, level, |_| panic!("out of range")));
        }
        assert!(!quick.request(2, 55, |_| false));
        assert!(!quick.finish(2));
        assert_eq!(quick.displayed(Some(&backlight(9))), 9);
    }
}
