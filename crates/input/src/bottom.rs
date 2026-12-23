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
        }
    }
}

impl BottomGate {
    pub fn invalidate(&mut self) {
        self.accepted = None;
        self.drain |= self.contacts != 0;
    }

    pub fn set_state(&mut self, state: BottomState, now: Instant) -> Option<u64> {
        self.state = state;
        self.wake = None;
        self.invalidate();
        self.idle_since = (state == BottomState::On && self.contacts == 0).then_some(now);
        if state == BottomState::Off && self.contacts > 0 {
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

    pub fn accepts(&self, sequence: u64) -> bool {
        self.state == BottomState::On && !self.drain && self.accepted == Some(sequence)
    }

    pub fn idle(&mut self, now: Instant) -> bool {
        if self
            .idle_since
            .is_some_and(|at| now.saturating_duration_since(at) >= Duration::from_secs(60))
        {
            self.idle_since = None;
            return true;
        }
        false
    }
}
