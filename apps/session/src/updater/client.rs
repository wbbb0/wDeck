//! Steam owns installation. The observer only supplies display events and
//! evidence to the local probe, never a shutdown or launch instruction.
use super::*;
use std::{cell::Cell, path::Path};
use wdeck_launcher::SteamClientLease;

#[derive(Default)]
pub(super) struct Observation {
    generation: u64,
    stop: Option<Sender<()>>,
    lease: Option<SteamClientLease>,
    watch: Option<Box<steam::Watch>>,
    pub(super) restart: Option<Box<SteamRestart>>,
    pub(super) expected: Option<(Instant, Box<SteamRestart>)>,
}

pub(super) struct Inspection {
    pub status: steam::Status,
    pub completed: Option<u64>,
    pub restart: Option<Box<SteamRestart>>,
    pub report: Report<steam::Local, u64>,
}

impl Center {
    pub fn client_probe(&mut self, home: &Path, req: Request) {
        if self.steam_updating() || !self.client.begin(req) {
            return;
        }
        let home = home.to_owned();
        let generation = self.client.generation;
        let lease = self.observation.lease.clone();
        let watch = self.observation.watch.clone();
        let pending = self.phase == Some(Phase::Pending);
        let expected =
            self.observation.expected.clone().filter(|(deadline, _)| {
                *deadline > Instant::now() && self.phase == Some(Phase::Ready)
            });
        if !self.spawn(move || {
            let status = Cell::new(steam::Status::Verified);
            let mut report = probe(
                || {
                    steam::inspect(&home, lease.as_ref(), watch.as_deref()).map_err(|state| {
                        status.set(state);
                        String::new()
                    })
                },
                || route(Scope::Steam),
                client_key,
                req,
                steam::check_observed,
            );
            if report.local.is_none() {
                // Absence and ambiguous mirrors are local facts, not a failed
                // connection to Valve. There is no remote result to publish.
                report.online = Ok(None);
            }
            let restart = if pending {
                lease
                    .as_ref()
                    .zip(watch.as_deref())
                    .zip(report.local.as_ref())
                    .and_then(|((lease, watch), local)| SteamRestart::offer(lease, watch, local))
                    .map(Box::new)
            } else {
                None
            };
            let completed = expected.and_then(|(_, old)| {
                let local = report.local.as_ref()?;
                old.completed(lease.as_ref()?, watch.as_deref()?, local)
                    .then_some(local.version)
            });
            Reply::Steam(
                generation,
                Box::new(Inspection {
                    status: if report.local.is_some() {
                        steam::Status::Verified
                    } else {
                        status.get()
                    },
                    completed,
                    restart,
                    report,
                }),
            )
        }) {
            self.client.pending = None;
            self.client.error = "无法启动检查".into();
        }
    }

    pub fn stop_watching(&mut self) {
        self.observation = Observation {
            generation: self.observation.generation.wrapping_add(1),
            ..Default::default()
        };
        self.phase = None;
        self.retire_client();
    }

    fn retire_client(&mut self) {
        self.client.invalidate();
        self.client.local = None;
        self.steam_status = steam::Status::Unread;
        self.observation.restart = None;
    }

    pub fn steam_lease(&mut self, lease: Option<&SteamClientLease>, home: &Path) {
        if self.observation.lease.as_ref() == lease {
            return;
        }
        self.observation.lease = lease.cloned();
        self.retire_client();
        self.client_probe(home, Request::Local);
    }

    pub fn steam_close_failed(&mut self, home: &Path) {
        self.restart = None;
        if self.phase == Some(Phase::Pending) {
            self.refresh_restart(home);
        }
    }

    fn refresh_restart(&mut self, home: &Path) {
        self.observation.restart = None;
        if self.client.busy() {
            self.client.invalidate();
        }
        self.client_probe(home, Request::Local);
    }

    pub fn expect_steam_restart(&mut self, restart: Option<(Instant, Box<SteamRestart>)>) {
        self.observation.expected =
            restart.map(|(_, offer)| (Instant::now() + Duration::from_secs(300), offer));
    }

    pub fn watch_steam(&mut self, watch: Box<steam::Watch>) {
        let expected = self.observation.expected.take();
        self.stop_watching();
        self.observation.expected = expected;
        self.observation.watch = Some(watch);
        self.resume_steam();
    }

    pub fn resume_steam(&mut self) {
        if self.observation.stop.is_some() {
            return;
        }
        let Some(mut watch) = self.observation.watch.clone() else {
            return;
        };
        let generation = self.observation.generation;
        let tx = self.tx.clone();
        let (stop, rx) = bounded::<()>(0);
        if thread::Builder::new()
            .name("steam-update-log".into())
            .spawn(move || {
                let mut last = Instant::now();
                while matches!(
                    rx.recv_timeout(Duration::from_secs(2)),
                    Err(crossbeam_channel::RecvTimeoutError::Timeout)
                ) {
                    if let Some(phase) = watch.poll() {
                        last = Instant::now();
                        if tx
                            .send(Reply::Log(generation, Some((phase, watch.clone()))))
                            .is_err()
                        {
                            return;
                        }
                    } else if last.elapsed() > Duration::from_secs(300) {
                        break;
                    }
                }
                let _ = tx.send(Reply::Log(generation, None));
            })
            .is_ok()
        {
            self.observation.stop = Some(stop);
        }
    }

    pub(super) fn observe_steam(
        &mut self,
        generation: u64,
        event: Option<(Phase, Box<steam::Watch>)>,
        home: &Path,
    ) -> bool {
        if generation != self.observation.generation {
            return false;
        }
        if let Some((phase, watch)) = event {
            self.observation.watch = Some(watch);
            if self.phase == Some(phase) && self.steam_updating() {
                return false;
            }
            self.phase = Some(phase);
        } else {
            self.observation.stop = None;
            if matches!(self.phase, Some(Phase::Failed | Phase::Ready))
                || self.phase == Some(Phase::Pending)
                    && self
                        .observation
                        .watch
                        .as_deref()
                        .is_some_and(steam::Watch::has_pending_version)
            {
                return false;
            }
            self.phase = None;
        }
        if self.steam_updating() {
            if self.steam_status != steam::Status::Unread || self.client.busy() {
                self.retire_client();
            }
        } else {
            self.refresh_restart(home);
        }
        true
    }
}

impl Core {
    pub(crate) fn steam_restart_offer(&self) -> Option<&SteamRestart> {
        let u = &self.updater;
        let pending = u.observation.restart.as_deref()?;
        (u.phase == Some(Phase::Pending)
            && !u.active()
            && !u.frontend.writing()
            && u.restart.is_none()
            && self.tasks.steam_ready
            && self.tasks.steam_census_current
            && self.tasks.steam_lease.as_ref() == Some(&pending.lease)
            && !self.ending_task("steam")
            && !self.patch_jobs.busy()
            && !self.steam_install_pending()
            && !self.tasks.steam_busy(&self.games, &self.pending_launch)
            && self.tasks.unassigned_steam.is_empty())
        .then_some(pending)
    }

    pub(crate) fn confirm_steam_restart(&mut self, offer: &SteamRestart) -> Result<()> {
        if self.steam_restart_offer() != Some(offer) || !self.admit_task() {
            self.inform("客户端状态已变化，请重新检查");
            return Ok(());
        }
        let ticket = Instant::now() + wdeck_launcher::STEAM_SHUTDOWN_TIMEOUT;
        self.request_steam_exit(Some((ticket, Box::new(offer.clone()))), None)?;
        self.updater.observation.restart = None;
        self.updater.restart = Some((ticket, Box::new(offer.clone())));
        Ok(())
    }
}
