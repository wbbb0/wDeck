use super::*;
use remote::{Button as Mouse, Observation};

struct Sim {
    obs: Observation,
    delivered: Vec<Step>,
    engine: Engine,
    control: Control,
    now: Instant,
}
#[derive(Default)]
struct Sink {
    drained: bool,
    obs: Observation,
    delivered: Vec<Step>,
}
impl Backend for Sink {
    fn remote_drained(&mut self) -> bool {
        self.drained
    }
    fn remote_point(
        &mut self,
        _button: MouseButton,
        valid: &dyn Fn() -> bool,
    ) -> Result<Option<(i16, i16)>, OutputLoss> {
        Ok(valid().then_some((51, 20)))
    }
    fn remote_observation(&self) -> Observation {
        self.obs
    }
    fn poll(&mut self, _: Instant, _: Option<Button>, _: &mut Batch) {}
    fn prepare(&mut self, _: Target, _: OutputMode) -> Result<(), OutputLoss> {
        Ok(())
    }
    fn output(&mut self, _: OutputEvent) -> Result<(), OutputLoss> {
        Ok(())
    }
    fn remote_write(&mut self, s: Step, valid: &dyn Fn() -> bool) -> Result<bool, OutputLoss> {
        assert!(valid());
        self.delivered.push(s);
        Ok(true)
    }
    fn remote_plan(&mut self, t: &str) -> Result<Option<Vec<Step>>, OutputLoss> {
        Ok(t.bytes()
            .map(|code| {
                code.is_ascii_alphabetic().then_some(Step::Character {
                    code,
                    shift: None,
                    symbol: code,
                })
            })
            .collect())
    }
}
fn target(host: Host) -> remote::Target {
    remote::Target {
        generation: 3,
        window: 100,
        host,
        pointer: true,
        text: true,
    }
}
impl Sim {
    fn new(host: Host) -> Self {
        let control = Control::new(
            #[cfg(target_os = "linux")]
            std::sync::Arc::new(crate::wake::Wake::new().unwrap()),
        );
        assert!(control.local_held());
        control.configure(true, 4, Some(target(host)));
        let now = Instant::now() - Duration::from_secs(45);
        let mut engine = Engine {
            generation: 3,
            target: Target::Ui { window: 100 },
            ..Default::default()
        };
        engine.remote_toggle(&control, &mut Sink::default(), now);
        let mut s = Self {
            engine,
            control,
            obs: Observation {
                trusted: true,
                ..Default::default()
            },
            delivered: Vec::new(),
            now,
        };
        s.tick(0, vec![]);
        assert!(!s.control.local_held());
        s.tick(2999, vec![]);
        assert_eq!(s.epoch(), 0);
        s.tick(1, vec![]);
        assert_ne!(s.epoch(), 0);
        s
    }
    fn tick(&mut self, ms: u64, batch: Batch) {
        self.tick_boundary(ms, batch, true);
    }
    fn tick_boundary(&mut self, ms: u64, batch: Batch, drained: bool) {
        self.now += Duration::from_millis(ms);
        let mut sink = Sink {
            drained,
            obs: self.obs,
            delivered: std::mem::take(&mut self.delivered),
        };
        let e = &mut self.engine;
        e.remote_toggle(&self.control, &mut sink, self.now);
        e.remote_physical(&self.control, &batch, self.obs, self.now);
        for event in batch.into_iter().flatten() {
            e.physical(event, self.now);
        }
        e.remote_dispatch(&self.control, &mut sink, self.now)
            .unwrap();
        self.delivered = sink.delivered;
        self.obs.activity = false;
    }
    fn epoch(&self) -> u64 {
        self.control.status().epoch
    }
    fn submit(&self, sequence: u64, action: Action) -> std::sync::mpsc::Receiver<Outcome> {
        self.control
            .sender(4)
            .submit(self.epoch(), sequence, action)
            .unwrap()
    }
}

#[test]
fn local_batch_preempts_output_and_last_release_starts_one_quiet_period() {
    let mut s = Sim::new(Host::External);
    let old = s.epoch();
    let down = s.submit(1, Action::Button(Mouse::Left, true));
    s.tick(0, vec![]);
    assert_eq!(down.try_recv().unwrap(), Outcome::Sent);
    assert_eq!(s.engine.holds.len(), 1);
    let blocked = s.submit(2, Action::Move(2, 1));
    s.tick(
        0,
        vec![Ok(PhysicalEvent::Connect {
            info: DeviceInfo {
                id: 1,
                name: "pad".into(),
                path: "pad".into(),
                buttons: Button::ALL.to_vec(),
                axes: Axis::ALL.to_vec(),
            },
            held: vec![Button::West],
            axes: [0.0; 6],
        })],
    );
    assert_eq!(blocked.try_recv().unwrap(), Outcome::Rejected);
    assert!(s.engine.holds.iter().all(|h| h.source != Source::Remote));
    assert!(s.control.local_held());
    s.tick(10_000, vec![]);
    assert_eq!(s.epoch(), 0);
    s.obs.held = true;
    s.tick(
        0,
        vec![Ok(PhysicalEvent::Button {
            device: 1,
            button: Button::West,
            pressed: false,
        })],
    );
    s.tick(4000, vec![]);
    assert!(s.control.local_held());
    s.obs.held = false;
    s.tick(0, vec![]);
    assert!(!s.control.local_held());
    s.tick(2999, vec![]);
    assert_eq!(s.epoch(), 0);
    s.tick(1, vec![]);
    assert_ne!(s.epoch(), old);
    assert_ne!(s.epoch(), 0);
    s.obs.trusted = false;
    s.tick(0, vec![]);
    assert_eq!(s.control.status().reason, Reason::Untrusted);
    assert!(s.control.local_held());
    s.obs.trusted = true;
    s.tick(10_000, vec![]);
    assert_eq!(s.epoch(), 0);
    s.tick(3000, vec![]);
    assert_ne!(s.epoch(), 0);
}

#[test]
fn partial_text_cannot_cross_a_local_edge_or_be_replayed() {
    let mut s = Sim::new(Host::External);
    let bad = s.submit(1, Action::Text("a中文".into()));
    s.tick(0, vec![]);
    assert_eq!(bad.try_recv().unwrap(), Outcome::Rejected);
    assert!(s.delivered.is_empty());
    let text = s.submit(2, Action::Text("AbC".into()));
    s.tick(0, vec![]);
    assert_eq!(s.delivered.len(), 1);
    s.obs.activity = true;
    s.tick(0, vec![]);
    assert_eq!(text.try_recv().unwrap(), Outcome::Partial);
    s.tick(3000, vec![]);
    assert_eq!(s.delivered.len(), 1);
    let tx = s.control.sender(4);
    assert!(tx
        .submit(s.epoch(), 2, Action::Click(Mouse::Right))
        .is_err());
    for (seq, action) in [
        (3, Action::Move(i16::MIN, 0)),
        (4, Action::Scroll(33, 0)),
        (5, Action::Text("a\nb".into())),
        (6, Action::Text("a".repeat(remote::MAX_TEXT_BYTES + 1))),
    ] {
        assert!(tx.submit(s.epoch(), seq, action).is_err());
    }
}

#[test]
fn editor_ready_is_one_shot_cancel_and_timeout_preserve_uncertainty() {
    let mut s = Sim::new(Host::Internal { editor: 17 });
    let send = s.submit(1, Action::Text("🧭!".into()));
    s.tick(0, vec![]);
    // Use real monotonic time for the cross-thread offer.
    assert!(s.control.take_editor_offer().is_none());
    s.tick(2000, vec![]);
    assert_eq!(send.try_recv().unwrap(), Outcome::Rejected);
    s.now = Instant::now();
    let send = s.submit(2, Action::Text("🧭!".into()));
    s.tick(0, vec![]);
    let offer = s.control.take_editor_offer().unwrap();
    assert!(s.control.take_editor_offer().is_none());
    assert_eq!(s.control.editor_text(offer).unwrap(), "🧭!");
    assert!(s.control.editor_text(offer).is_none());
    s.control.sender(4).cancel();
    assert_eq!(send.try_recv().unwrap(), Outcome::Unknown);
    s.tick(0, vec![]);
    let current = s.submit(3, Action::Text("hello".into()));
    s.tick(0, vec![]);
    let next = s.control.take_editor_offer().unwrap();
    s.control.finish_editor(offer, Outcome::Sent);
    assert!(current.try_recv().is_err());
    assert_eq!(s.control.editor_text(next).unwrap(), "hello");
    s.control.finish_editor(next, Outcome::Sent);
    assert_eq!(current.try_recv().unwrap(), Outcome::Sent);
    let _click = s.submit(4, Action::Click(Mouse::Left));
    assert!(!s.control.status().text);
    s.tick(0, vec![]);
    assert!(!s.control.status().text);
    s.control
        .configure(true, 4, Some(target(Host::Internal { editor: 18 })));
    s.tick(0, vec![]);
    assert!(s.control.status().text);
}

#[test]
fn queue_merges_only_adjacent_compatible_deltas_and_overflow_revokes_the_connection_epoch() {
    let mut s = Sim::new(Host::External);
    let tx = s.control.sender(4);
    let first = s.submit(1, Action::Move(3, 0));
    let second = s.submit(2, Action::Move(2, 1));
    let third = s.submit(3, Action::Move(-2, 1));
    s.tick(0, vec![]);
    assert!(matches!(&s.delivered[..], [Step::Move(5, 1)]));
    for r in [first, second] {
        assert_eq!(r.try_recv().unwrap(), Outcome::Sent);
    }
    assert!(third.try_recv().is_err());
    s.tick(0, vec![]);
    let scroll = s.submit(4, Action::Scroll(1, -1));
    s.tick(0, vec![]);
    assert!(scroll.try_recv().is_err());
    s.tick(0, vec![]);
    assert_eq!(scroll.try_recv().unwrap(), Outcome::Sent);
    assert!(matches!(
        &s.delivered[2..],
        [Step::Scroll(1, 0), Step::Scroll(0, -1)]
    ));
    let epoch = s.epoch();
    let rx: Vec<_> = (0..remote::MAX_QUEUE)
        .map(|i| s.submit(i as u64 + 5, Action::Click(Mouse::Middle)))
        .collect();
    assert!(tx
        .submit(epoch, 200, Action::Button(Mouse::Right, false))
        .is_err());
    assert!(rx
        .iter()
        .all(|r| r.try_recv().unwrap() == Outcome::Rejected));
    assert_eq!(s.epoch(), 0);
    s.control.configure(true, 5, Some(target(Host::External)));
    s.control.configure(true, 4, Some(target(Host::External)));
    s.tick(0, vec![]);
    tx.cancel();
    assert_ne!(s.epoch(), 0);
    assert!(tx
        .submit(s.epoch(), 201, Action::Click(Mouse::Right))
        .is_err());
}

fn stick_sim() -> Sim {
    let mut s = Sim::new(Host::External);
    s.tick(
        0,
        vec![Ok(PhysicalEvent::Connect {
            info: DeviceInfo {
                id: 1,
                name: "stick".into(),
                path: "stick".into(),
                buttons: Button::ALL.to_vec(),
                axes: Axis::ALL.to_vec(),
            },
            held: vec![],
            axes: [0.0; 6],
        })],
    );
    s.tick(3000, vec![]);
    s
}

#[test]
fn same_batch_must_keep_the_stick_latched_inside_hysteresis() {
    let mut s = stick_sim();
    let config = s.engine.preset.stick_for_layer(0, false);
    let start = config.deadzone + config.hysteresis + 0.01;
    let between = config.deadzone + config.hysteresis / 2.;
    assert!(between > config.deadzone && start < 1.);
    let axis = |normalized| {
        Ok(PhysicalEvent::Axis {
            device: 1,
            axis: Axis::LeftX,
            raw: 0,
            normalized,
        })
    };
    s.tick(0, vec![axis(start), axis(between)]);
    assert!(s.engine.devices[&1].stick_active[0]);
    s.tick(3000, vec![]);
    assert_eq!(s.epoch(), 0);
    assert!(s.control.local_held());
    s.tick(0, vec![axis(config.deadzone)]);
    assert!(!s.control.local_held());
    s.tick(2999, vec![]);
    assert_eq!(s.epoch(), 0);
    s.tick(1, vec![]);
    assert_ne!(s.epoch(), 0);
    // A brief excursion that actually returns to center must not latch
    // again on subsequent sub-threshold drift in this same batch.
    s.tick(0, vec![axis(start), axis(0.), axis(between)]);
    assert!(!s.control.local_held());
    s.tick(3000, vec![]);
    assert_ne!(s.epoch(), 0);
}

#[test]
fn unread_fd_retires_the_offer_without_starting_a_fresh_quiet_period() {
    let mut s = Sim::new(Host::Internal { editor: 5 });
    s.now = Instant::now();
    let sent = s.submit(1, Action::Text("test".into()));
    s.tick(0, vec![]);
    let offer = s.control.take_editor_offer().unwrap();
    let old = s.epoch();
    assert!(!s.obs.pending);
    s.tick_boundary(0, vec![], false);
    assert!(s.control.editor_text(offer).is_none());
    assert_eq!(sent.try_recv().unwrap(), Outcome::Rejected);
    assert_eq!(s.epoch(), 0);
    assert_eq!(s.control.status().reason, Reason::Unavailable);
    assert!(s.control.local_held());
    for _ in 0..64 {
        s.tick_boundary(1, vec![], false);
    }
    s.tick(0, vec![]);
    assert_ne!(s.epoch(), old);
    assert_ne!(s.epoch(), 0);
    assert!(!s.control.local_held());
    // A subsequent genuine edge still starts the usual quiet period.
    s.obs.activity = true;
    s.tick_boundary(0, vec![], false);
    s.tick_boundary(2999, vec![], false);
    s.tick(1, vec![]);
    assert_ne!(s.epoch(), 0);
}

#[test]
fn diagonal_excursion_and_return_in_one_batch_cancel_queued_output() {
    let mut s = stick_sim();
    let old = s.epoch();
    let blocked = s.submit(1, Action::Click(Mouse::Middle));
    let config = s.engine.preset.stick_for_layer(0, false);
    let v = 0.8 * (config.deadzone + config.hysteresis);
    let axis = |axis, normalized| {
        Ok(PhysicalEvent::Axis {
            device: 1,
            axis,
            normalized,
            raw: 0,
        })
    };
    s.tick(
        0,
        vec![
            axis(Axis::LeftX, v),
            axis(Axis::LeftY, v),
            axis(Axis::LeftX, 0.),
            axis(Axis::LeftY, 0.),
        ],
    );
    assert_eq!(blocked.try_recv().unwrap(), Outcome::Rejected);
    assert_eq!(s.epoch(), 0);
    s.tick(2999, vec![]);
    assert_eq!(s.epoch(), 0);
    s.tick(1, vec![]);
    assert_ne!(s.epoch(), old);
    assert_ne!(s.epoch(), 0);
    let drift = s.submit(2, Action::Click(Mouse::Middle));
    s.tick(
        0,
        vec![
            axis(Axis::LeftX, v),
            axis(Axis::LeftY, 0.),
            axis(Axis::LeftX, 0.),
        ],
    );
    assert_eq!(drift.try_recv().unwrap(), Outcome::Sent);
}

#[test]
fn incomplete_reports_revoke_editor_and_drag_before_waiting_for_order() {
    let mut s = Sim::new(Host::Internal { editor: 5 });
    s.now = Instant::now();
    let old = s.epoch();
    let text = s.submit(1, Action::Text("x".into()));
    s.tick(0, vec![]);
    let offer = s.control.take_editor_offer().unwrap();
    s.obs.pending = true;
    s.tick(1, vec![]);
    assert!(s.control.editor_text(offer).is_none());
    assert_eq!(text.try_recv().unwrap(), Outcome::Rejected);
    assert_eq!(s.epoch(), 0);
    assert!(s.control.local_held());
    s.tick(1, vec![]);
    assert_eq!(s.epoch(), 0);
    s.obs.pending = false;
    s.tick(0, vec![]);
    assert_ne!(s.epoch(), 0);
    assert_ne!(s.epoch(), old);
    let down = s.submit(2, Action::Button(Mouse::Left, true));
    s.tick(0, vec![]);
    assert_eq!(down.try_recv().unwrap(), Outcome::Sent);
    let blocked = s.submit(3, Action::Move(3, 1));
    s.obs.pending = true;
    s.tick(0, vec![]);
    assert_eq!(blocked.try_recv().unwrap(), Outcome::Rejected);
    assert_eq!(s.epoch(), 0);
    assert!(s.engine.holds.is_empty());
    assert!(s.engine.remote.drag.is_none());
    assert!(matches!(
        s.engine.effects.last(),
        Some(Effect::Event(InputEvent::RemotePointer {
            point: None,
            pressed: false,
            ..
        }))
    ));
    s.obs.pending = false;
    s.obs.activity = true;
    s.tick(0, vec![]);
    assert_eq!(s.control.status().reason, Reason::Local);
    s.tick(2999, vec![]);
    assert_eq!(s.epoch(), 0);
    s.tick(1, vec![]);
    assert_ne!(s.epoch(), 0);
}

#[test]
fn simulated_worker_releases_drag_on_cancel_and_shutdown() {
    let (worker, _physical, output) = spawn_simulated().unwrap();
    let timeout = Duration::from_secs(4);
    let control = worker.commands.remote();
    control.configure(true, 4, Some(target(Host::External)));
    let tx = control.sender(4);
    worker
        .send(InputCommand::BeginFocus {
            generation: 3,
            seat_sequence: None,
        })
        .unwrap();
    worker
        .send(InputCommand::ConfirmFocus {
            generation: 3,
            seat_sequence: None,
            target: Target::Ui { window: 100 },
            preset: Preset::desktop(),
            keyboard_capture: None,
        })
        .unwrap();
    let press = || {
        let start = Instant::now();
        while tx.status().epoch == 0 {
            assert!(start.elapsed() < timeout);
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    let check = |down| {
        assert_eq!(
            output.recv_timeout(timeout).unwrap(),
            OutputEvent::Button(OutputButton::Mouse(MouseButton::Left), down)
        )
    };
    for seq in [1, 2] {
        press();
        let submit = tx
            .submit(tx.status().epoch, seq, Action::Button(Mouse::Left, true))
            .unwrap();
        check(true);
        assert_eq!(submit.recv_timeout(timeout).unwrap(), Outcome::Sent);
        if seq == 1 {
            tx.cancel();
            check(false);
        }
    }
    worker.send(InputCommand::Shutdown).unwrap();
    worker.thread.join().unwrap();
    check(false);
    assert_eq!(control.status().epoch, 0);
    assert!(control.local_held());
}

#[test]
fn external_plan_preserves_repeated_characters_and_group_order() {
    let mut s = Sim::new(Host::External);
    let text = s.submit(1, Action::Text("zAaAz".into()));
    for _ in 0..5 {
        s.tick(0, vec![]);
    }
    assert_eq!(text.try_recv().unwrap(), Outcome::Sent);
    let sent: Vec<_> = s
        .delivered
        .iter()
        .map(|step| match step {
            Step::Character { symbol, .. } => *symbol,
            _ => panic!(),
        })
        .collect();
    assert_eq!(sent, b"zAaAz");
    let long = s.submit(2, Action::Text("z".repeat(remote::MAX_TEXT_BYTES)));
    s.tick(0, vec![]);
    assert_eq!(
        s.engine
            .remote
            .work
            .as_ref()
            .unwrap()
            .plan
            .as_ref()
            .unwrap()
            .len(),
        1
    );
    s.control.sender(4).cancel();
    s.tick(0, vec![]);
    assert_eq!(long.try_recv().unwrap(), Outcome::Partial);
}
#[test]
fn releasing_one_of_several_panel_contacts_cannot_end_local_priority() {
    let mut s = Sim::new(Host::External);
    let mut routes = InputRoutes::new(1);
    routes
        .set(
            InputOwner {
                layer: InputLayer::Foreground,
                instance: 7,
            },
            &[InputRule::receive(InputMask::ALL)],
        )
        .unwrap();
    s.engine.configure(
        InputCommand::SetRoutes {
            generation: 3,
            routes: Box::new(routes),
        },
        s.now,
    );
    s.engine
        .configure(InputCommand::SetBottomState(BottomState::On), s.now);
    let main = |press, phase| InputCommand::Contact {
        generation: 3,
        revision: 1,
        contact: Contact {
            press,
            device: 3,
            kind: ContactKind::Touch(press),
            bottom_group: None,
            point: (0, 0),
        },
        phase,
    };
    let bottom = |count| InputCommand::BottomContacts {
        generation: 3,
        sequence: 1,
        count,
        editor: None,
    };
    let cmd = |s: &mut Sim, cmd| {
        s.engine.remote_command(&s.control, &cmd, s.now);
        s.engine.configure(cmd, s.now);
        s.tick(0, vec![]);
    };
    cmd(&mut s, main(1, InputPhase::Press));
    cmd(&mut s, main(2, InputPhase::Press));
    cmd(&mut s, bottom(2));
    cmd(&mut s, main(1, InputPhase::Release));
    cmd(&mut s, bottom(1));
    s.tick(4000, vec![]);
    assert!(s.control.local_held());
    cmd(&mut s, bottom(0));
    s.tick(4000, vec![]);
    assert!(s.control.local_held());
    cmd(&mut s, main(2, InputPhase::Cancel));
    assert!(!s.control.local_held());
    s.tick(2999, vec![]);
    assert_eq!(s.epoch(), 0);
    s.tick(1, vec![]);
    assert_ne!(s.epoch(), 0);
}
