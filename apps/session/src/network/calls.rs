//! An import picker delegates only creation of a connection. The Files request
//! owns the temporary tab. Credentials never appear in the return envelope.
use super::*;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Step {
    pub(super) task: String,
    pub(super) revision: u64,
}

#[derive(Clone, Eq, PartialEq)]
struct Owner {
    epoch: u64,
    browser: u64,
    step: Step,
}

struct Call {
    owner: Owner,
    serial: u64,
    provider: Option<(u64, u64)>,
    result: Option<wdeck_remote::Result<String>>,
}

#[derive(Default)]
pub(super) struct Calls {
    next: u64,
    // Browser serials are allocated by the Import process, across all its tasks.
    watermark: Option<(u64, u64)>,
    entries: HashMap<u64, Call>,
    retired: Vec<u64>,
}

impl Calls {
    fn reserve(&mut self, owner: Owner, serial: u64) -> wdeck_remote::Result<u64> {
        if let Some((id, call)) = self
            .entries
            .iter()
            .find(|(_, call)| call.owner.epoch == owner.epoch && call.serial == serial)
        {
            return (call.owner == owner)
                .then_some(*id)
                .ok_or(NetworkError::Changed);
        }
        if serial == 0
            || self
                .watermark
                .is_some_and(|(epoch, last)| epoch == owner.epoch && serial <= last)
        {
            return Err(NetworkError::Changed);
        }
        self.watermark = Some((owner.epoch, serial));
        // Reserve a receipt until it is acknowledged, including cancellation.
        if self.entries.len() + self.retired.len() >= FILE_REQUESTS
            || self.entries.values().any(|call| call.owner == owner)
        {
            return Err(NetworkError::Busy);
        }
        self.next = self.next.checked_add(1).ok_or(NetworkError::Limit)?;
        self.entries.insert(
            self.next,
            Call {
                owner,
                serial,
                provider: None,
                result: None,
            },
        );
        Ok(self.next)
    }

    fn bind(&mut self, id: u64, epoch: u64, browser: u64) -> bool {
        if browser == 0
            || self
                .entries
                .iter()
                .any(|(&other, call)| other != id && call.provider == Some((epoch, browser)))
        {
            return false;
        }
        let Some(call) = self.entries.get_mut(&id) else {
            return false;
        };
        call.result.is_none() && *call.provider.get_or_insert((epoch, browser)) == (epoch, browser)
    }

    pub(super) fn accepts(&self, id: u64, epoch: u64, browser: u64) -> bool {
        self.entries
            .get(&id)
            .is_some_and(|call| call.result.is_none() && call.provider == Some((epoch, browser)))
    }

    pub(super) fn provider(&self, epoch: u64, browser: u64) -> Option<u64> {
        self.entries
            .iter()
            .find_map(|(&id, call)| (call.provider == Some((epoch, browser))).then_some(id))
    }

    fn settle(&mut self, id: u64, result: wdeck_remote::Result<String>) -> bool {
        let Some(call) = self
            .entries
            .get_mut(&id)
            .filter(|call| call.result.is_none())
        else {
            return false;
        };
        call.result = Some(result);
        true
    }

    fn receipt(&self, id: u64) -> Option<NetworkEvent> {
        let call = self.entries.get(&id)?;
        Some(NetworkEvent::AddFinished {
            request: id,
            browser: call.owner.browser,
            serial: call.serial,
            result: call.result.clone()?,
        })
    }

    pub(super) fn ack(&mut self, id: u64, epoch: u64, browser: u64) -> bool {
        if self.entries.get(&id).is_none_or(|call| {
            call.owner.epoch != epoch || call.owner.browser != browser || call.result.is_none()
        }) {
            return false;
        }
        self.entries.remove(&id);
        true
    }

    fn forget(&mut self, matches: impl Fn(&Owner) -> bool) {
        self.entries.retain(|&id, call| {
            if !matches(&call.owner) {
                return true;
            }
            if call.result.is_none() {
                self.retired.push(id);
            }
            false
        });
    }

    pub(super) fn forget_import(&mut self, task: &str) {
        self.forget(|owner| owner.step.task == task);
    }

    pub(super) fn forget_browser(&mut self, epoch: u64, browser: u64) {
        self.forget(|owner| owner.epoch == epoch && owner.browser == browser);
    }

    #[cfg(test)]
    pub(super) fn orphan(&mut self, epoch: u64, browser: u64) {
        let owner = Owner {
            epoch: 99,
            browser: 1,
            step: Step {
                task: "import:closed".into(),
                revision: 1,
            },
        };
        let id = self.reserve(owner, 1).unwrap();
        assert!(self.bind(id, epoch, browser));
    }

    pub(super) fn disconnect(&mut self) {
        self.forget(|_| true);
        self.watermark = None;
    }
}

impl Core {
    fn network_owner(&self, id: u64) -> Option<&Owner> {
        let owner = &self.network.calls.entries.get(&id)?.owner;
        (self.ui.epoch(Role::Import) == Some(owner.epoch)
            && self.workflow.network_source_revision(&owner.step.task) == Some(owner.step.revision)
            && self.network.pickers.get(&(owner.epoch, owner.browser)) == Some(&owner.step))
        .then_some(owner)
    }

    pub(super) fn network_provider(&self, request: u64, epoch: u64, browser: u64) -> bool {
        self.network.calls.accepts(request, epoch, browser)
            && self.network_owner(request).is_some()
            && self.network_tab_active(request, epoch, browser)
    }

    pub(super) fn request_add(&mut self, epoch: u64, browser: u64, serial: u64) -> Result<()> {
        self.flush_network_tabs();
        let reserved = self
            .network_step(Role::Import, epoch, browser)
            .and_then(|step| step.ok_or(NetworkError::Changed))
            .and_then(|step| {
                let task = step.task.clone();
                let owner = Owner {
                    epoch,
                    browser,
                    step,
                };
                self.network
                    .calls
                    .reserve(owner, serial)
                    .map(|id| (id, task))
            });
        let (id, task) = match reserved {
            Ok(reservation) => reservation,
            Err(error) => {
                self.ui.emit(
                    Role::Import,
                    Event::Network(NetworkEvent::AddFinished {
                        request: 0,
                        browser,
                        serial,
                        result: Err(error),
                    }),
                );
                return Ok(());
            }
        };
        if let Some(receipt) = self.network.calls.receipt(id) {
            self.ui.emit(Role::Import, Event::Network(receipt));
            return Ok(());
        }
        match self.request_network_tab(Role::Import, task, id) {
            Ok(true) => Ok(()),
            Ok(false) => self.finish_network_add(id, Err(NetworkError::Busy), false),
            Err(_) => self.network_tab_unavailable(id),
        }
    }

    // Called only after the Files coordinator accepted the tab acknowledgement.
    pub(crate) fn network_tab_ready(&mut self, request: u64, browser: u64) {
        let Some(epoch) = self.ui.epoch(Role::Files) else {
            return;
        };
        if self.network_owner(request).is_none() {
            self.network.calls.entries.remove(&request);
            self.retire_network_tab(request);
            return;
        }
        if self.network.calls.bind(request, epoch, browser) {
            self.network_catalog(Role::Files);
            self.ui.emit(
                Role::Files,
                Event::Network(NetworkEvent::Add { request, browser }),
            );
        }
    }

    pub(crate) fn network_tab_unavailable(&mut self, request: u64) -> Result<()> {
        self.finish_network_add(request, Err(NetworkError::Unavailable), false)
    }

    pub(super) fn finish_network_add(
        &mut self,
        request: u64,
        result: wdeck_remote::Result<String>,
        return_to_owner: bool,
    ) -> Result<()> {
        if !self.network.calls.settle(request, result) {
            return Ok(());
        }
        let owner = self.network_owner(request).cloned();
        self.retire_network_tab(request);
        let Some(owner) = owner else {
            self.network.calls.entries.remove(&request);
            return Ok(());
        };
        if let Some(receipt) = self.network.calls.receipt(request) {
            self.ui.emit(Role::Import, Event::Network(receipt));
        }
        if return_to_owner && self.accepts_page_reply(Role::Files, self.focus.epoch) {
            self.go(&owner.step.task)?;
        }
        Ok(())
    }

    pub(super) fn flush_network_tabs(&mut self) {
        let workflow = &self.workflow;
        self.network.calls.forget(|owner| {
            workflow.network_source_revision(&owner.step.task) != Some(owner.step.revision)
        });
        for id in std::mem::take(&mut self.network.calls.retired) {
            self.retire_network_tab(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner(task: &str, browser: u64) -> Owner {
        Owner {
            epoch: 5,
            browser,
            step: Step {
                task: task.into(),
                revision: 3,
            },
        }
    }

    #[test]
    fn two_adds_finish_in_reverse_order_and_only_the_original_picker_can_ack() {
        let mut calls = Calls::default();
        let a = owner("import:a", 1);
        let b = owner("import:b", 2);
        let first = calls.reserve(a.clone(), 11).unwrap();
        let second = calls.reserve(b.clone(), 12).unwrap();
        assert_ne!(first, second);
        assert_eq!(calls.reserve(a.clone(), 11), Ok(first));
        assert!(calls.reserve(b.clone(), 11).is_err());
        assert!(calls.bind(first, 9, 51));
        assert!(!calls.bind(second, 9, 51));
        assert!(calls.bind(second, 9, 52));
        assert!(!calls.accepts(first, 9, 52));
        assert!(!calls.accepts(first, 10, 51));
        assert!(calls.accepts(first, 9, 51));
        assert!(calls.settle(second, Ok("key-b".into())));
        assert!(!calls.settle(second, Err(NetworkError::Cancelled)));
        assert!(!calls.accepts(second, 9, 52));
        assert!(calls.settle(first, Err(NetworkError::Cancelled)));
        assert_eq!(
            calls.reserve(owner("import:c", 3), 13),
            Err(NetworkError::Busy),
            "unacknowledged receipts still occupy their slots"
        );
        assert!(matches!(
            calls.receipt(second),
            Some(NetworkEvent::AddFinished { browser: 2, serial: 12, result: Ok(key), .. })
                if key == "key-b"
        ));
        assert!(matches!(
            calls.receipt(first),
            Some(NetworkEvent::AddFinished {
                browser: 1,
                result: Err(NetworkError::Cancelled),
                ..
            })
        ));
        assert!(!calls.ack(first, 6, 1));
        assert!(!calls.ack(first, 5, 2));
        assert!(calls.ack(first, 5, 1));
        assert!(!calls.ack(first, 5, 1));
        assert!(calls.reserve(a, 11).is_err());
        assert!(calls.ack(second, 5, 2));
        assert!(calls.entries.is_empty());
        assert!(calls.reserve(owner("import:c", 3), 13).is_err());
        let third = calls.reserve(owner("import:c", 3), 14).unwrap();
        assert_ne!(third, first);
        calls.disconnect();
        assert!(calls.entries.is_empty());
        assert_eq!(calls.retired, [third]);
    }

    #[test]
    fn departed_caller_cannot_release_or_retarget_another_step() {
        let mut calls = Calls::default();
        let a = owner("import:a", 1);
        let b = owner("import:b", 2);
        let first = calls.reserve(a.clone(), 1).unwrap();
        let second = calls.reserve(b.clone(), 2).unwrap();
        assert!(calls.bind(first, 8, 90));
        assert!(calls.bind(second, 8, 91));
        calls.forget(|o| o == &a);
        assert!(!calls.accepts(first, 8, 90));
        assert!(!calls.settle(first, Ok("late".into())));
        assert!(calls.accepts(second, 8, 91));
        assert_eq!(calls.retired, [first]);
        assert!(calls.reserve(a, 1).is_err());
        assert_eq!(calls.reserve(b, 2), Ok(second));
    }
}
