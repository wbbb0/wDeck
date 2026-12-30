//! AP transitions use the wireless writer's lease. The HTTP worker owns
//! the established AP and its private bus, never the queue or a slot.

use crate::{workers::Work, Core};
use crossbeam_channel::{bounded, Receiver, Sender};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, OnceLock, Weak,
    },
    thread,
    time::Duration,
};
use wdeck_device::{
    links::{Hotspot, HotspotTarget},
    DeviceError,
};

pub(crate) type Grant = Result<(String, Arc<()>), DeviceError>;

#[derive(Default)]
pub(crate) struct State {
    transition: Weak<AtomicBool>,
    owner: Option<Owner>,
}

struct Owner {
    live: Arc<AtomicBool>,
    activation: Arc<OnceLock<Weak<()>>>,
}

impl State {
    pub(crate) fn busy(&self) -> bool {
        self.transition.strong_count() != 0
    }

    fn retire(&mut self) {
        if !self.busy()
            && self.owner.as_ref().is_some_and(|o| {
                o.activation
                    .get()
                    .is_none_or(|token| token.strong_count() == 0)
            })
        {
            self.owner = None;
        }
    }
}

fn acquire(rx: Receiver<Grant>) -> Grant {
    rx.recv_timeout(Duration::from_secs(6))
        .map_err(|_| DeviceError::Busy)?
}

impl Core {
    fn share_ap_lease(&mut self) -> Result<(Receiver<Grant>, Arc<AtomicBool>), DeviceError> {
        if !self.managed || !self.share_session_active() {
            return Err(DeviceError::Inactive);
        }
        if !self.pages.can_switch_wifi() || self.share.hotspot.busy() {
            return Err(DeviceError::Busy);
        }
        let (reply, rx) = bounded(1);
        if !self.workers.queue(Work::HotspotLease(reply)) {
            return Err(DeviceError::Busy);
        }
        let transition = Arc::new(AtomicBool::new(true));
        self.share.hotspot.transition = Arc::downgrade(&transition);
        Ok((rx, transition))
    }

    pub(crate) fn share_ap_start(
        &mut self,
        target: HotspotTarget,
        live: Arc<AtomicBool>,
        reply: Sender<Result<Hotspot, String>>,
    ) {
        self.share_ap_tick();
        let current = self.share.current.as_ref().is_some_and(|s| {
            Arc::ptr_eq(&s.gate.live, &live) && s.gate.open() && self.share_owner_valid(s)
        });
        if !current || self.share.hotspot.owner.is_some() {
            let _ = reply.try_send(Err(DeviceError::Changed.to_string()));
            return;
        }
        let (grant, transition) = match self.share_ap_lease() {
            Ok(job) => job,
            Err(error) => {
                let _ = reply.try_send(Err(error.to_string()));
                return;
            }
        };
        let activation = Arc::new(OnceLock::new());
        self.share.hotspot.owner = Some(Owner {
            live: live.clone(),
            activation: activation.clone(),
        });
        let failure = reply.clone();
        let started = thread::Builder::new()
            .name("share-ap".into())
            .spawn(move || {
                let result = acquire(grant).and_then(|(session, _lease)| {
                    let current =
                        || live.load(Ordering::Acquire) && transition.load(Ordering::Acquire);
                    let ap = Hotspot::start(&target, &session, current)?;
                    if !current() {
                        return Err(DeviceError::Cancelled);
                    }
                    let _ = activation.set(ap.activation());
                    Ok(ap)
                });
                drop(transition);
                if reply.try_send(result.map_err(|e| e.to_string())).is_err() {
                    live.store(false, Ordering::Release);
                }
            });
        if started.is_err() {
            let _ = failure.try_send(Err(DeviceError::Busy.to_string()));
        }
    }

    pub(crate) fn share_ap_stop(&mut self, ap: Hotspot, restore: bool, reply: Sender<()>) {
        let state = &mut self.share.hotspot;
        let ours = state
            .owner
            .as_ref()
            .and_then(|o| o.activation.get())
            .is_some_and(|token| token.ptr_eq(&ap.activation()));
        if ours {
            state.owner = None;
        }
        let job = if ours && restore {
            self.share_ap_lease().ok()
        } else {
            None
        };
        let fallback = reply.clone();
        let started = thread::Builder::new()
            .name("share-ap-stop".into())
            .spawn(move || {
                if let Some((grant, transition)) = job {
                    if let Ok((_session, _lease)) = acquire(grant) {
                        let _ = ap.stop_if(|| transition.load(Ordering::Acquire));
                    } else {
                        drop(ap);
                    }
                } else {
                    // A stale receipt, changed owner or denied lease authorizes
                    // only disconnecting the client that owns this activation.
                    drop(ap);
                }
                let _ = reply.try_send(());
            });
        if started.is_err() {
            let _ = fallback.try_send(());
        }
    }

    pub(crate) fn share_ap_tick(&mut self) {
        if let Some(transition) = self.share.hotspot.transition.upgrade() {
            if !self.managed || !self.share_session_active() {
                transition.store(false, Ordering::Release);
            }
        }
        self.share.hotspot.retire();
    }

    /// Called for an accepted Wi-Fi mutation, never list reads or proxy edits.
    /// Discard restoration rights before the old AP can report its shutdown.
    pub(crate) fn supersede_hotspot(&mut self) {
        self.share.hotspot.retire();
        if let Some(owner) = self.share.hotspot.owner.take() {
            owner.live.store(false, Ordering::Release);
            if self
                .share
                .current
                .as_ref()
                .is_some_and(|s| Arc::ptr_eq(&s.gate.live, &owner.live))
            {
                self.end_share(false);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_survives_the_short_lease_but_not_a_discarded_activation() {
        let transition = Arc::new(AtomicBool::new(true));
        let activation = Arc::new(OnceLock::new());
        let mut state = State {
            transition: Arc::downgrade(&transition),
            owner: Some(Owner {
                live: Arc::new(AtomicBool::new(true)),
                activation: activation.clone(),
            }),
        };
        state.retire();
        assert!(state.busy() && state.owner.is_some());
        let token = Arc::new(());
        activation.set(Arc::downgrade(&token)).unwrap();
        drop(transition);
        state.retire();
        assert!(!state.busy() && state.owner.is_some());
        drop(token);
        state.retire();
        assert!(state.owner.is_none());
    }
}
