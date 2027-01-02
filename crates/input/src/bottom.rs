use crate::BottomState;
use std::time::{Duration, Instant};

pub(crate) struct BottomGate {
    state: BottomState,
    contacts: usize,
    sequence: Option<u64>,
    accepted: Option<u64>,
    drain: bool,
    wake: Option<u64>,
    serial: u64,
    idle_since: Option<Instant>,
    timeout: Option<Duration>,
    // A complete tap can be shorter than a sysfs write and its reply.
    sleep_in_flight: bool,
    touched_during_sleep: bool,
}

impl Default for BottomGate {
    fn default() -> Self {
        Self {
            state: BottomState::Suspended,
            contacts: 0,
            sequence: None,
            accepted: None,
            drain: false,
            wake: None,
            serial: 0,
            idle_since: None,
            timeout: Some(Duration::from_secs(60)),
            sleep_in_flight: false,
            touched_during_sleep: false,
        }
    }
}

impl BottomGate {
    pub(crate) fn touching(&self) -> bool {
        self.contacts != 0
    }
    pub fn invalidate(&mut self) {
        self.accepted = None;
        self.drain |= self.contacts != 0;
    }

    pub fn set_state(&mut self, state: BottomState, now: Instant) -> Option<u64> {
        let touched = std::mem::take(&mut self.touched_during_sleep);
        self.sleep_in_flight = false;
        if state == BottomState::Suspended {
            // The old touch client went away, so its last release cannot arrive.
            self.contacts = 0;
            self.drain = false;
            self.sequence = None;
        }
        self.state = state;
        self.wake = None;
        self.accepted = None;
        self.drain = self.contacts != 0;
        self.idle_since = (state == BottomState::On && self.contacts == 0).then_some(now);
        if state == BottomState::Off && (self.contacts > 0 || touched) {
            return self.request_wake();
        }
        None
    }

    fn request_wake(&mut self) -> Option<u64> {
        if self.wake.is_some() {
            return None;
        }
        self.serial = self.serial.wrapping_add(1);
        self.wake = Some(self.serial);
        self.wake
    }

    pub fn brightness(&mut self, request: u64, restored: bool, now: Instant) {
        if self.wake != Some(request) {
            return;
        }
        self.wake = None;
        if restored {
            self.state = BottomState::On;
            self.drain = self.contacts != 0;
            self.idle_since = (self.contacts == 0).then_some(now);
        }
    }

    pub fn contacts(
        &mut self,
        sequence: u64,
        count: usize,
        permitted: bool,
        now: Instant,
    ) -> Option<u64> {
        if self.sequence.is_some_and(|prior| sequence < prior) {
            return None;
        }
        let first = self.contacts == 0 && count != 0;
        if first && self.sequence == Some(sequence) {
            return None;
        }
        if self.contacts != 0 && self.sequence != Some(sequence) {
            self.invalidate();
        }
        self.sequence = Some(sequence);
        if self.contacts != 0 && count == 0 && self.state == BottomState::On {
            self.idle_since = Some(now);
        }
        self.contacts = count;
        if first {
            self.accepted = None;
            self.idle_since = None;
            self.touched_during_sleep |= self.sleep_in_flight && permitted;
        }
        if !permitted || self.state != BottomState::On || self.drain {
            if self.state == BottomState::On && self.contacts == 0 {
                self.drain = false;
            }
            if first && permitted && self.state == BottomState::Off {
                return self.request_wake();
            }
            return None;
        }
        if first {
            self.accepted = Some(sequence);
        }
        None
    }

    pub fn accepted(&self) -> Option<u64> {
        self.accepted.filter(|&seq| self.accepts(seq))
    }

    pub fn accepts(&self, sequence: u64) -> bool {
        self.state == BottomState::On && !self.drain && self.accepted == Some(sequence)
    }

    pub fn set_timeout(&mut self, seconds: u32, now: Instant) {
        self.timeout = (seconds != 0).then(|| Duration::from_secs(seconds.into()));
        self.idle_since = (self.state == BottomState::On && self.contacts == 0).then_some(now);
    }

    pub fn idle(&mut self, now: Instant) -> bool {
        if self
            .idle_since
            .zip(self.timeout)
            .is_some_and(|(at, timeout)| now.saturating_duration_since(at) >= timeout)
        {
            // Close the gate on the input thread before publishing BottomIdle.
            // The worker may turn the light off before its reply reaches us.
            self.set_state(BottomState::Suspended, now);
            self.sleep_in_flight = true;
            return true;
        }
        false
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.idle_since
            .zip(self.timeout)
            .map(|(at, timeout)| at + timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_sleep_and_replaced_client_leave_the_next_gesture_usable() {
        let mut gate = BottomGate::default();
        let now = Instant::now();
        gate.set_state(BottomState::On, now);
        assert!(gate.idle(now + Duration::from_secs(60)));
        gate.contacts(7, 1, true, now);
        assert_eq!(gate.set_state(BottomState::On, now), None);
        assert!(!gate.accepts(7));
        gate.contacts(7, 0, true, now);
        gate.contacts(8, 1, true, now);
        assert!(gate.accepts(8));
        gate.set_state(BottomState::Suspended, now);
        gate.set_state(BottomState::On, now);
        gate.contacts(1, 1, true, now);
        assert!(gate.accepts(1));
    }

    #[test]
    fn changing_interval_preserves_contacts_and_restarts_deadline() {
        let mut gate = BottomGate::default();
        let now = Instant::now();
        let at = |s| now + Duration::from_secs(s);
        gate.set_state(BottomState::On, at(0));
        assert!(!gate.idle(at(59)));
        gate.set_timeout(0, at(59));
        assert!(!gate.idle(at(999)));
        gate.contacts(1, 1, true, at(1000));
        gate.set_timeout(30, at(1001));
        assert!(gate.accepts(1));
        assert!(!gate.idle(at(1040)));
        gate.contacts(1, 0, true, at(1050));
        assert!(!gate.idle(at(1079)));
        assert!(gate.idle(at(1080)));
        assert!(!gate.idle(at(1081)));
    }
}
