//! Only an unconsumed absolute write may absorb a later value for the same target.
use std::sync::{
    atomic::{AtomicU8, Ordering},
    Arc,
};

const TAKEN: u8 = u8::MAX;

pub(super) struct Pending<T> {
    write: Option<(u64, T, u8)>,
    slot: Option<Arc<AtomicU8>>,
}

impl<T> Default for Pending<T> {
    fn default() -> Self {
        Self {
            write: None,
            slot: None,
        }
    }
}

pub(super) struct Write<T> {
    pub ticket: u64,
    pub target: T,
    level: Arc<AtomicU8>,
}

impl<T: Clone + Eq> Pending<T> {
    pub fn displayed(&self, target: &T) -> Option<u8> {
        self.write
            .as_ref()
            .filter(|(_, assigned, _)| assigned == target)
            .map(|(_, _, level)| *level)
    }

    pub fn request(
        &mut self,
        ticket: u64,
        target: T,
        level: u8,
        enqueue: impl FnOnce(Write<T>) -> bool,
    ) -> bool {
        if level > 100 {
            return false;
        }
        if let (Some(slot), Some((_, assigned, optimistic))) = (&self.slot, &mut self.write) {
            if *assigned == target
                && slot
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |prior| {
                        (prior != TAKEN).then_some(level)
                    })
                    .is_ok()
            {
                *optimistic = level;
                return true;
            }
        }
        let slot = Arc::new(AtomicU8::new(level));
        if !enqueue(Write {
            ticket,
            target: target.clone(),
            level: slot.clone(),
        }) {
            return false;
        }
        self.write = Some((ticket, target, level));
        self.slot = Some(slot);
        true
    }

    pub fn seal(&mut self) {
        self.slot = None;
    }

    pub fn finish(&mut self, ticket: u64) -> bool {
        if self.write.as_ref().is_some_and(|(id, _, _)| *id == ticket) {
            self.write = None;
            self.seal();
            true
        } else {
            false
        }
    }
}

impl<T> Write<T> {
    pub fn take(self) -> (u64, T, u8) {
        let level = self.level.swap(TAKEN, Ordering::Relaxed);
        debug_assert!(level != TAKEN);
        (self.ticket, self.target, level)
    }
}
