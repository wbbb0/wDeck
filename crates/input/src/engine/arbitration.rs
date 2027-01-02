//! The only clock granting a fresh remote epoch lives on the seat thread.
use super::*;
use crate::remote::{self, Action, Control, Host, Outcome, Reason, Step, Work};
use crate::worker::{Backend, Batch};

const QUIET: Duration = Duration::from_secs(3);
#[derive(Default)]
pub(super) struct Arbitration {
    active: bool,
    epoch: u64,
    until: Option<Instant>,
    next: Option<Instant>,
    held: bool,
    trusted: bool,
    work: Option<Work>,
    drag: Option<(remote::Target, remote::Button)>,
    sticks: BTreeMap<u64, StickState>,
}

#[derive(Default)]
struct StickState {
    held: [bool; 2],
    axes: [f32; 4],
}
impl Arbitration {
    pub(super) fn deadline(&self) -> Option<Instant> {
        self.next
    }
}
impl Engine {
    pub(crate) fn remote_active(&self) -> bool {
        self.remote.active
    }
    fn remote_stop(&mut self, c: &Control) {
        let epoch = std::mem::take(&mut self.remote.epoch);
        c.cancel_epoch(epoch);
        if let Some((target, button)) = self.remote.drag.take() {
            self.event(InputEvent::RemotePointer {
                generation: target.generation,
                window: target.window,
                epoch,
                button,
                pressed: false,
                point: None,
            });
        }
        self.cancel(|s| s == Source::Remote);
        if let Some(w) = self.remote.work.take() {
            let result = if w.sent != 0 {
                Outcome::Partial
            } else {
                Outcome::Rejected
            };
            c.finish(w, result);
        }
    }
    pub(crate) fn remote_toggle(&mut self, c: &Control, backend: &mut impl Backend, now: Instant) {
        let active = c.enabled();
        if self.remote.active != active {
            self.remote_stop(c);
            c.set_held(true);
            self.remote = Arbitration {
                active,
                until: active.then_some(now + QUIET),
                ..Default::default()
            };
            backend.remote_tracking(active);
        } else if active && self.remote.epoch != 0 && self.remote.epoch != c.revision() {
            self.remote_stop(c);
        }
    }
    pub(crate) fn remote_command(&mut self, c: &Control, cmd: &InputCommand, now: Instant) {
        if !self.remote.active {
            return;
        }
        match cmd {
            InputCommand::BottomContacts { .. }
            | InputCommand::TouchKey { .. }
            | InputCommand::Contact {
                contact:
                    Contact {
                        kind: ContactKind::Touch(_),
                        ..
                    },
                ..
            } => {
                self.remote.until = Some(now + QUIET);
                self.remote_stop(c);
            }
            InputCommand::BeginFocus { .. }
            | InputCommand::SuspendFocus { .. }
            | InputCommand::SetMainAwake(false)
            | InputCommand::ConfigureDevices(_) => self.remote_stop(c),
            _ => (),
        }
    }
    // Inspect the entire raw batch before mapped frames, Fn handling, or native forwarding.
    pub(crate) fn remote_physical(
        &mut self,
        c: &Control,
        batch: &Batch,
        observation: remote::Observation,
        now: Instant,
    ) {
        if !self.remote.active {
            return;
        }
        if observation.pending {
            // A partial report is not evidence of activity yet. Retire the
            // old lease now, but let decoded levels decide the quiet period.
            c.set_held(true);
            self.remote_stop(c);
        }
        let mut active = observation.activity;
        for event in batch {
            let Ok(event) = event else {
                active = true;
                continue;
            };
            match event {
                PhysicalEvent::Connect { .. }
                | PhysicalEvent::Resynchronized { .. }
                | PhysicalEvent::QuickEdge { .. } => active = true,
                PhysicalEvent::Disconnect { device } => {
                    self.remote.sticks.remove(device);
                    active = true;
                }
                _ => {}
            }
            if let Some((id, sample)) = event.sample() {
                match sample {
                    DeviceSample::Button { .. } => active = true,
                    DeviceSample::Axis {
                        axis, normalized, ..
                    } => {
                        if axis.trigger() {
                            active |= normalized >= self.preset.triggers.press;
                        } else {
                            let index = axis.index() / 2;
                            let d = self.devices.get(&id);
                            let config = self
                                .preset
                                .stick_for_layer(index, d.is_some_and(|d| d.fn_active));
                            // Several reports can arrive before Engine::physical
                            // updates Device. Include earlier axes in this batch.
                            let state = self.remote.sticks.entry(id).or_insert_with(|| {
                                let mut state = StickState::default();
                                if let Some(d) = d {
                                    state.axes.copy_from_slice(&d.axes[..4]);
                                }
                                state
                            });
                            state.axes[axis.index()] = normalized;
                            let m = normalized.hypot(state.axes[axis.index() ^ 1]);
                            state.held[index] = stick_engaged(config, m, state.held[index]);
                            active |= state.held[index];
                        }
                    }
                }
            }
        }
        if active || observation.held || !observation.trusted {
            c.set_held(true);
        }
        if active
            || !observation.trusted
            || self.remote.trusted != observation.trusted
            || observation.held
        {
            self.remote_stop(c);
            self.remote.until = Some(now + QUIET);
        }
        self.remote.trusted = observation.trusted;
    }
    fn pads_held(&mut self) -> bool {
        let mut held = self.bottom.touching() || self.touching();
        for (&id, d) in &self.devices {
            held |= !d.held.is_empty();
            let state = self.remote.sticks.entry(id).or_default();
            state.axes.copy_from_slice(&d.axes[..4]);
            for (i, pressed) in state.held.iter_mut().enumerate() {
                let cfg = self.preset.stick_for_layer(i, d.fn_active);
                let (x, y) = vector(d, i);
                let m = x.hypot(y);
                *pressed = stick_engaged(cfg, m, *pressed);
                // An already active mapping can predate remote observation.
                held |= *pressed || d.stick_active[i];
            }
        }
        held
    }
    pub(crate) fn remote_dispatch(
        &mut self,
        c: &Control,
        backend: &mut impl Backend,
        now: Instant,
    ) -> Result<bool, OutputLoss> {
        if !self.remote.active {
            return Ok(false);
        }
        let observation = backend.remote_observation();
        let held = self.pads_held() || observation.held;
        if self.remote.held && !held {
            self.remote.until = Some(now + QUIET);
        }
        self.remote.held = held;
        let until = self.remote.until.filter(|&t| t > now && !held);
        let window = match self.target {
            Target::Disabled => None,
            Target::Game { window } | Target::Ui { window } => Some(window),
        };
        // A late readable fd or poll error invalidates an offered editor just
        // like a partial report, without inventing a physical activity edge.
        let unread = observation.pending || !backend.remote_drained();
        let reason = if !self.remote.trusted || !backend.seat_active() || !backend.seat_authorized()
        {
            Reason::Untrusted
        } else if held || until.is_some() {
            Reason::Local
        } else if unread
            || self.pending
            || self.suspended
            || !self.main_awake
            || self.focus_seat_sequence != backend.active_seat_sequence()
        {
            Reason::Unavailable
        } else {
            Reason::Ready
        };
        c.set_held(
            unread
                || held
                || reason == Reason::Untrusted
                || self.focus_seat_sequence != backend.active_seat_sequence(),
        );
        let (epoch, target) = c.publish(reason, until, self.generation, window);
        self.remote.next = until;
        if self.remote.epoch != epoch {
            self.remote_stop(c);
            self.remote.epoch = epoch;
        }
        let Some(target) = target else {
            return Ok(false);
        };
        let mut work = if let Some(w) = self.remote.work.take() {
            w
        } else {
            let (work, wait) = c.take(epoch, now);
            self.remote.next = wait;
            let Some(w) = work else { return Ok(false) };
            w
        };
        let valid = || c.revision() == epoch;
        if !valid() || work.expired(now) {
            self.remote.work = Some(work);
            self.remote_stop(c);
            return Ok(true);
        }
        if matches!(work.action(), Action::Text(_)) {
            if let Host::Internal { editor } = target.host {
                self.remote.next = Some(c.insert(work, target, editor, now));
                return Ok(false);
            }
            if work.plan.is_none() {
                let alphabet = work.alphabet();
                if alphabet.is_empty() {
                    c.finish(work, Outcome::Rejected);
                    return Ok(true);
                }
                match backend.remote_plan(&alphabet) {
                    Ok(Some(plan)) if plan.len() == alphabet.len() => work.plan = Some(plan),
                    Ok(_) => {
                        c.finish(work, Outcome::Rejected);
                        return Ok(true);
                    }
                    Err(e) => {
                        c.finish(work, Outcome::Rejected);
                        return Err(e);
                    }
                }
            }
        }
        if let (Host::Internal { .. }, Action::Button(button, pressed)) =
            (target.host, work.action())
        {
            let (button, pressed) = (*button, *pressed);
            let destination = Destination::Output(OutputButton::Mouse(button.into()));
            let allowed = if pressed {
                self.remote.drag.is_none()
                    && !self.holds.iter().any(|h| h.destination == destination)
            } else {
                self.remote.drag == Some((target, button))
            };
            let point = if allowed {
                backend.remote_point(button.into(), &valid)
            } else {
                Ok(None)
            };
            return match point {
                Ok(Some(point)) if valid() => {
                    self.remote.drag = pressed.then_some((target, button));
                    self.event(InputEvent::RemotePointer {
                        generation: target.generation,
                        window: target.window,
                        epoch,
                        button,
                        pressed,
                        point: Some(point),
                    });
                    c.finish(work, Outcome::Sent);
                    Ok(true)
                }
                Ok(_) => {
                    self.remote.work = Some(work);
                    self.remote_stop(c);
                    Ok(true)
                }
                Err(e) => {
                    c.finish(work, Outcome::Rejected);
                    self.remote_stop(c);
                    Err(e)
                }
            };
        }
        let step = match *work.action() {
            Action::Text(ref text) => work.character(text),
            Action::Move(x, y) => Step::Move(x, y),
            Action::Scroll(x, y) => {
                if x != 0 {
                    Step::Scroll(x.signum() as i8, 0)
                } else {
                    Step::Scroll(0, y.signum() as i8)
                }
            }
            Action::Click(b) => Step::Click(b.into()),
            Action::Button(b, down) => Step::Mouse(b.into(), down),
        };
        let mouse = match step {
            Step::Click(b) | Step::Mouse(b, _) => Some(Destination::Output(OutputButton::Mouse(b))),
            _ => None,
        };
        let occupied = mouse.is_some_and(|d| self.holds.iter().any(|h| h.destination == d));
        let owned = mouse.is_some_and(|d| {
            self.holds
                .iter()
                .any(|h| h.source == Source::Remote && h.destination == d)
        });
        let reject = match step {
            Step::Mouse(_, true) => occupied || observation.direct_mouse,
            Step::Mouse(_, false) => !owned,
            Step::Click(_) => occupied || self.remote.drag.is_some(),
            _ => false,
        };
        let result = if reject || !valid() {
            Ok(false)
        } else {
            backend.remote_write(step, &valid)
        };
        match result {
            Ok(true) => {
                if let Step::Mouse(_, down) = step {
                    let destination = mouse.unwrap();
                    if down {
                        self.holds.push(Held {
                            source: Source::Remote,
                            destination,
                            exact_focus: true,
                        });
                    } else {
                        self.holds.retain(|h| {
                            !(h.source == Source::Remote && h.destination == destination)
                        });
                    }
                }
                if work.advance() {
                    c.finish(work, Outcome::Sent);
                } else {
                    self.remote.work = Some(work);
                }
            }
            Ok(false) => {
                self.remote.work = Some(work);
                self.remote_stop(c);
            }
            Err(e) => {
                c.finish(work, Outcome::Unknown);
                self.remote_stop(c);
                return Err(e);
            }
        }
        // Yield after every complete key group or wheel notch, even on a single wake.
        Ok(true)
    }
}

#[cfg(test)]
mod tests;
