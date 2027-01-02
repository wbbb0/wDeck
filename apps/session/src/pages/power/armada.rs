//! Only the update-specific restart carries a deployment grant. Verify the
//! selected deployment before offering the button, before closing any app,
//! and after the (possibly long) cooperative shutdown.
use super::*;
use crate::updater::{Reboot, Screen};
use wdeck_device::armada as os;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Offer,
    Confirm,
    Commit,
}

struct Check {
    phase: Phase,
    entry: u64,
    revision: u64,
    epoch: u64,
    client: Option<u64>,
    seat: PowerSeat,
    result: crossbeam_channel::Receiver<Option<os::Local>>,
}

#[derive(Default)]
pub(crate) struct RebootCheck {
    reading: Option<Check>,
    reviewed: Option<u64>,
    commit: Option<u64>,
    #[cfg(test)]
    pub(crate) fixture: Option<os::Local>,
}

impl RebootCheck {
    pub(crate) fn reading(&self) -> bool {
        self.reading.is_some()
    }
}

fn read() -> Option<os::Local> {
    crate::update_guard::armada_check().ok()?;
    let local = os::deployment().ok()?;
    crate::update_guard::armada_check().ok()?;
    Some(local)
}

impl Core {
    pub(in crate::pages) fn armada_reviewed(&self) -> bool {
        self.updater
            .reboot_check
            .reviewed
            .is_some_and(|id| self.pages.tool_entry(UPDATES) == Some(id))
    }

    pub(in crate::pages) fn open_armada_reboot(&mut self, reboot: Reboot) -> Result<()> {
        if self.updater.reboot_check.reading() {
            self.inform("正在核实待重启版本");
            return Ok(());
        }
        self.updater.reboot_check.reviewed = None;
        self.updater.reboot_check.commit = None;
        self.push(UPDATES, View::Updates(Screen::Reboot(reboot)))?;
        self.check_armada(Phase::Offer)?;
        self.render_page(UPDATES)
    }

    pub(in crate::pages) fn confirm_armada_reboot(&mut self) -> Result<()> {
        if self.armada_reviewed() && !self.updater.reboot_check.reading() {
            let review = self
                .pages
                .permits
                .get(&UPDATES)
                .and_then(|p| p.power.clone());
            if review.is_none() {
                return self.render_page(UPDATES);
            }
            self.check_armada(Phase::Confirm)?;
            // Revoke the action while waiting. Keep only the already-reviewed
            // application list for the ordinary power path to recheck.
            self.updater.reboot_check.reviewed = None;
            self.render_page(UPDATES)?;
            if let (Some(check), Some(permit)) = (
                &mut self.updater.reboot_check.reading,
                self.pages.permits.get_mut(&UPDATES),
            ) {
                check.revision = permit.wire.revision;
                permit.power = review;
            }
        }
        Ok(())
    }

    pub(super) fn armada_commit_ready(&mut self) -> Result<bool> {
        if self
            .updater
            .reboot_check
            .commit
            .take()
            .is_some_and(|id| self.pages.tool_entry(UPDATES) == Some(id))
        {
            return Ok(true);
        }
        if !self.updater.reboot_check.reading() {
            self.check_armada(Phase::Commit)?;
        }
        Ok(false)
    }

    fn check_armada(&mut self, phase: Phase) -> Result<()> {
        let (Some(entry), Some(permit), Some(seat)) = (
            self.pages.tool_entry(UPDATES),
            self.pages.permits.get(&UPDATES),
            self.monitor.seat.power_seat(),
        ) else {
            return self.reject_power(CHANGED);
        };
        let (tx, result) = crossbeam_channel::bounded(1);
        let check = Check {
            phase,
            entry,
            revision: permit.wire.revision,
            epoch: self.focus.epoch,
            client: self.ui.epoch(self.focus.page_host(UPDATES)),
            seat,
            result,
        };
        #[cfg(test)]
        if let Some(fixture) = &self.updater.reboot_check.fixture {
            tx.send(Some(fixture.clone()))?;
            self.updater.reboot_check.reading = Some(check);
            return Ok(());
        }
        if std::thread::Builder::new()
            .name("armada-reboot".into())
            .spawn(move || {
                let _ = tx.send(read());
            })
            .is_err()
        {
            self.updater.reboot_check.reviewed = None;
            self.reject_power(CHANGED)?;
            return self.render_page(UPDATES);
        }
        self.updater.reboot_check.reading = Some(check);
        Ok(())
    }

    pub(super) fn poll_armada_reboot(&mut self) -> Result<()> {
        let Some(check) = self.updater.reboot_check.reading.as_ref() else {
            return Ok(());
        };
        let result = match check.result.try_recv() {
            Ok(value) => value,
            Err(crossbeam_channel::TryRecvError::Empty) => return Ok(()),
            Err(_) => None,
        };
        let check = self.updater.reboot_check.reading.take().unwrap();
        let Some(View::Updates(Screen::Reboot(reboot))) = self.pages.view_ref(UPDATES) else {
            return Ok(());
        };
        if self.pages.tool_entry(UPDATES) != Some(check.entry) {
            return Ok(());
        }
        let host = self.focus.page_host(UPDATES);
        let current = self.focus.confirmed
            && self.focus.page_receiver(check.epoch, host) == Some(UPDATES)
            && self.ui.epoch(host) == check.client
            && check.seat.current()
            && self.monitor.seat.accepts_input()
            && self.pages.permits.get(&UPDATES).is_some_and(|p| {
                check.phase != Phase::Confirm || p.wire.revision == check.revision
            })
            && self.reboot_current(reboot);
        let Reboot::Armada(expected) = reboot;
        let observed = result.map(|mut l| {
            l.helper = expected.helper;
            l
        });
        if !current || observed.as_ref() != Some(expected.as_ref()) {
            self.updater.reboot_check.reviewed = None;
            if current {
                self.updater.system.local = observed;
                self.updater.invalidate(true, false);
                if self.updater.system.local.is_none() {
                    self.updater.os_probe(updater::Request::Local);
                }
            }
            self.reject_power(CHANGED)?;
            return self.render_page(UPDATES);
        }
        match check.phase {
            Phase::Offer => {
                self.updater.reboot_check.reviewed = Some(check.entry);
                self.render_page(UPDATES)
            }
            Phase::Confirm => self.execute(UPDATES, "restart"),
            Phase::Commit => {
                if self.control.power_exit.is_some() {
                    self.updater.reboot_check.commit = Some(check.entry);
                }
                Ok(())
            }
        }
    }
}
