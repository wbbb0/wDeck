use super::{Backend, Controller, Event, Profile, ProfileStatus, LEGACY_SCHEMA, SCHEMA};
use crate::linux::profile::{deadline, Endpoint, PowerAuthority, ReadError, Snapshot};
use serde::{Deserialize, Serialize};
use std::{
    sync::mpsc::Sender,
    time::{Duration, Instant},
};

const HEALTH_INTERVAL: Duration = Duration::from_secs(5);
const RETRY_INITIAL: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct ProfileLease {
    authority: PowerAuthority,
    original: Profile,
    value: Profile,
    prior: Option<Profile>,
    #[serde(default)]
    pending: bool,
    #[serde(default)]
    restoring: bool,
}

impl ProfileLease {
    pub(super) fn is_legacy(&self) -> bool {
        self.authority.endpoint == Endpoint::SteamOs && !self.pending && !self.restoring
    }
}

enum Observation {
    Unsupported(Option<Snapshot>),
    Unavailable(Option<Snapshot>),
    Ready(Snapshot),
}

impl Observation {
    fn status(&self) -> ProfileStatus {
        match self {
            Self::Unsupported(_) => ProfileStatus::Unsupported,
            Self::Unavailable(_) => ProfileStatus::Unavailable,
            Self::Ready(snapshot) => ProfileStatus::Ready {
                profiles: snapshot.profiles.clone(),
                current: snapshot.current,
            },
        }
    }

    fn same_capability(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Unsupported(_), Self::Unsupported(_))
            | (Self::Unavailable(_), Self::Unavailable(_)) => true,
            (Self::Ready(old), Self::Ready(new)) => {
                old.authority == new.authority && old.profiles == new.profiles
            }
            _ => false,
        }
    }
}

pub(super) struct Control {
    observation: Option<Observation>,
    generation: u64,
    due: Option<Instant>,
    backoff: Duration,
    recovery: bool,
    warning: Option<String>,
    reapply: bool,
    event: Option<Event>,
}

impl Control {
    pub(super) fn new(recovery: bool) -> Self {
        Self {
            observation: None,
            generation: 0,
            due: None,
            backoff: RETRY_INITIAL,
            recovery,
            warning: None,
            reapply: true,
            event: None,
        }
    }

    pub(super) fn due(&self) -> Option<Instant> {
        self.due
    }

    pub(super) fn start(&mut self) {
        if self.due.is_none() {
            self.due = Some(Instant::now());
        }
    }

    pub(super) fn refresh(&mut self) {
        if self.due.is_some() {
            self.due = Some(Instant::now());
        }
    }

    fn ready(&self) -> Option<&Snapshot> {
        match &self.observation {
            Some(Observation::Ready(snapshot)) => Some(snapshot),
            _ => None,
        }
    }

    fn last_ready(&self) -> Option<&Snapshot> {
        match self.observation.as_ref()? {
            Observation::Ready(snapshot) => Some(snapshot),
            Observation::Unavailable(snapshot) | Observation::Unsupported(snapshot) => {
                snapshot.as_ref()
            }
        }
    }

    pub(super) fn current(&self) -> Option<Profile> {
        self.ready().map(|snapshot| snapshot.current)
    }

    fn update(&mut self, mut next: Observation, external: bool) {
        if external {
            self.reapply = false;
        }
        if external
            || self
                .observation
                .as_ref()
                .is_none_or(|old| !old.same_capability(&next))
        {
            self.generation += 1;
            let reapply = self.reapply && matches!(next, Observation::Ready(_));
            self.event = Some(Event::Profiles {
                generation: self.generation,
                status: next.status(),
                reapply,
            });
        }
        if let Observation::Unavailable(snapshot) | Observation::Unsupported(snapshot) = &mut next {
            *snapshot = self.last_ready().cloned();
        }
        self.observation = Some(next);
    }

    fn retry(&mut self) {
        self.due = Some(Instant::now() + self.backoff);
        self.backoff = (self.backoff * 2).min(RETRY_MAX);
    }

    fn healthy(&mut self) {
        self.due = Some(Instant::now() + HEALTH_INTERVAL);
        self.backoff = RETRY_INITIAL;
        self.warning = None;
    }

    pub(super) fn send(&mut self, events: &Sender<Event>) {
        if let Some(event) = self.event.take() {
            let _ = events.send(event);
        }
    }

    fn report_recovery_error(&mut self, message: String, events: &Sender<Event>) {
        if self.warning.is_none() {
            let _ = events.send(Event::Error {
                generation: None,
                message: format!("performance profile recovery remains pending: {message}"),
            });
        }
        self.warning = Some(message);
    }
}

impl<B: Backend> Controller<B> {
    pub(super) fn poll_profiles(&mut self, events: &Sender<Event>) {
        if self.profiles.recovery {
            match self.restore_profile() {
                Ok(()) => {
                    self.profiles.recovery = false;
                    self.profiles.warning = None;
                    self.profiles.refresh();
                }
                Err(message) => {
                    self.profiles.update(Observation::Unavailable(None), false);
                    self.profiles.retry();
                    self.profiles.report_recovery_error(message, events);
                }
            }
            self.profiles.send(events);
            return;
        }

        let endpoint = self.backend.profile_endpoint();
        match self.backend.power(endpoint, deadline()) {
            Ok(snapshot) => {
                if let Err(message) = self.accept_snapshot(snapshot) {
                    self.profiles.report_recovery_error(message, events);
                } else {
                    self.profiles.healthy();
                }
            }
            Err(ReadError::Unsupported) => {
                if self.journal.power.is_some() {
                    self.profiles.recovery = true;
                    self.profiles.update(Observation::Unavailable(None), false);
                    self.profiles.report_recovery_error(
                        "the recorded performance profile API is unavailable".into(),
                        events,
                    );
                } else {
                    self.profiles.update(Observation::Unsupported(None), false);
                }
                self.profiles.retry();
            }
            Err(ReadError::Unavailable(_)) => {
                self.profiles.update(Observation::Unavailable(None), false);
                self.profiles.retry();
            }
        }
        self.profiles.send(events);
    }

    fn accept_snapshot(&mut self, snapshot: Snapshot) -> Result<(), String> {
        let external = if let Some(lease) = &self.journal.power {
            if lease.authority != snapshot.authority {
                self.profiles.recovery = true;
                self.profiles.update(Observation::Unavailable(None), false);
                self.profiles.retry();
                return Err("recorded power service owner or bus no longer matches".into());
            }
            if lease.value != snapshot.current {
                if let Err(message) = self.clear_profile() {
                    self.profiles.recovery = true;
                    self.profiles.update(Observation::Unavailable(None), true);
                    self.profiles.retry();
                    return Err(message);
                }
                true
            } else {
                false
            }
        } else {
            self.profiles.last_ready().is_some_and(|old| {
                old.authority != snapshot.authority || old.current != snapshot.current
            })
        };
        self.profiles.update(Observation::Ready(snapshot), external);
        Ok(())
    }

    pub(super) fn apply_profile(
        &mut self,
        generation: u64,
        profile: Option<Profile>,
    ) -> Result<(), String> {
        if self.profiles.generation != generation || self.profiles.ready().is_none() {
            return Err("performance profile capability changed".into());
        }
        let endpoint = self.backend.profile_endpoint();
        let until = deadline();
        let snapshot = match self.backend.power(endpoint, until) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                let next = match error {
                    ReadError::Unsupported => Observation::Unsupported(None),
                    ReadError::Unavailable(_) => Observation::Unavailable(None),
                };
                self.profiles.update(next, false);
                self.profiles.retry();
                return Err(error.to_string());
            }
        };
        self.accept_snapshot(snapshot.clone())?;
        if self.profiles.generation != generation {
            return Err("performance profile capability or current value changed".into());
        }

        let Some(value) = profile else {
            let result = self.restore_profile_until(until);
            if result.is_ok() {
                self.profiles.refresh();
            } else {
                self.profiles.recovery = true;
                self.profiles.update(Observation::Unavailable(None), false);
                self.profiles.retry();
            }
            return result;
        };
        if !snapshot.profiles.contains(&value) {
            return Err("requested performance profile is unavailable".into());
        }
        if snapshot.current == value {
            self.profiles.reapply = true;
            return Ok(());
        }

        let previous = self.journal.power.clone();
        let previous_schema = self.journal.schema;
        let original = previous
            .as_ref()
            .map_or(snapshot.current, |lease| lease.original);
        let prior = previous.as_ref().map(|lease| lease.value);
        self.journal.schema = SCHEMA;
        self.journal.power = Some(ProfileLease {
            authority: snapshot.authority.clone(),
            original,
            value,
            prior,
            pending: true,
            restoring: false,
        });
        if let Err(message) = self.store.save(&self.journal) {
            self.journal.power = previous;
            self.journal.schema = previous_schema;
            let saved = self.store.save(&self.journal);
            self.profiles.recovery = saved.is_err();
            self.profiles.update(Observation::Unavailable(None), false);
            self.profiles.retry();
            return Err(super::recovery_error(message, saved));
        }

        let result = self
            .backend
            .set_profile(&snapshot.authority, snapshot.current, value, until);
        let lease = self.journal.power.as_mut().expect("saved profile lease");
        match result {
            Ok(()) => {
                lease.pending = false;
                lease.prior = None;
                if let Err(message) = self.store.save(&self.journal) {
                    self.profiles.recovery = true;
                    self.profiles.update(Observation::Unavailable(None), false);
                    self.profiles.retry();
                    return Err(message);
                }
                self.profiles.update(
                    Observation::Ready(Snapshot {
                        current: value,
                        ..snapshot
                    }),
                    false,
                );
                self.profiles.reapply = true;
                Ok(())
            }
            Err(error) => {
                if !error.pending {
                    // A rejected or disproved intent never becomes a recoverable
                    // write. Keep only the last profile this session actually set.
                    self.journal.power = previous;
                    self.journal.schema = previous_schema;
                }
                let saved = self.store.save(&self.journal);
                self.profiles.recovery = error.pending || saved.is_err();
                // A successfully probed service may still reject this write. Only a
                // fresh user choice can retry a write with an unsuccessful outcome.
                let suppress = error.sent || error.external;
                self.profiles
                    .update(Observation::Unavailable(None), suppress);
                self.profiles.retry();
                Err(super::recovery_error(error.message, saved))
            }
        }
    }

    pub(super) fn restore_profile(&mut self) -> Result<(), String> {
        self.restore_profile_until(deadline())
    }

    fn restore_profile_until(&mut self, until: Instant) -> Result<(), String> {
        let Some(mut lease) = self.journal.power.clone() else {
            return Ok(());
        };
        let mut snapshot = self
            .backend
            .power(lease.authority.endpoint, until)
            .map_err(|error| error.to_string())?;
        if snapshot.authority != lease.authority {
            return Err("recorded power service owner or bus no longer matches".into());
        }
        let actual = snapshot.current;
        let submitted = if lease.restoring {
            lease.original
        } else {
            lease.value
        };
        if lease.pending {
            if actual != submitted {
                return Err("the service has not resolved the previous profile write".into());
            }
            // The newly observed value supersedes any older value owned by
            // this lease, even if restoration is rejected before dispatch.
            lease.pending = false;
            lease.prior = None;
        }
        let external =
            actual != lease.original && actual != lease.value && lease.prior != Some(actual);
        if actual != lease.original && !external {
            if !snapshot.profiles.contains(&lease.original) {
                return Err("the original performance profile is no longer supported".into());
            }

            // Persist the restoration before dispatch. An unanswered restoration
            // must never be sent a second time, even by a different recovery process.
            let previous_schema = self.journal.schema;
            self.journal.schema = SCHEMA;
            self.journal.power = Some(ProfileLease {
                pending: true,
                restoring: true,
                ..lease.clone()
            });
            if let Err(message) = self.store.save(&self.journal) {
                self.journal.power = Some(lease);
                self.journal.schema = previous_schema;
                return Err(super::recovery_error(
                    message,
                    self.store.save(&self.journal),
                ));
            }

            if let Err(error) =
                self.backend
                    .set_profile(&lease.authority, actual, lease.original, until)
            {
                if error.pending {
                    return Err(error.message);
                }
                self.journal.power = Some(ProfileLease {
                    pending: false,
                    restoring: false,
                    ..lease
                });
                self.journal.schema = previous_schema;
                return Err(super::recovery_error(
                    error.message,
                    self.store.save(&self.journal),
                ));
            }
            snapshot.current = lease.original;
        }
        self.clear_profile()?;
        if self
            .profiles
            .ready()
            .is_some_and(|old| old.authority == snapshot.authority)
        {
            self.profiles.update(Observation::Ready(snapshot), external);
        } else if external {
            self.profiles.reapply = false;
        }
        Ok(())
    }

    fn clear_profile(&mut self) -> Result<(), String> {
        let previous = self.journal.power.take();
        let previous_schema = self.journal.schema;
        // A frame-only record still has the original format and can be recovered
        // by an older release after a requested rollback.
        self.journal.schema = LEGACY_SCHEMA;
        if let Err(message) = self.store.save(&self.journal) {
            self.journal.power = previous;
            self.journal.schema = previous_schema;
            return Err(message);
        }
        Ok(())
    }
}
