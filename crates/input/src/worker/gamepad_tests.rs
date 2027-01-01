use super::*;

type NativeReport = (u16, u16, i32);

struct NativeLease {
    physical: Receiver<Vec<PhysicalEvent>>,
    reports: Sender<NativeReport>,
    activated: Sender<()>,
    contacts: [i32; 2],
    emitted: [i32; 2],
    open: bool,
    active: bool,
    suspending: u8,
    fail_flush: bool,
}

impl NativeLease {
    fn neutralize(&mut self) {
        self.active = false;
        for (code, value) in [0, 17].into_iter().zip(&mut self.emitted) {
            if std::mem::take(value) != 0 {
                self.reports.send((3, code, 0)).unwrap();
            }
        }
    }
}

impl Backend for NativeLease {
    fn poll(&mut self, _: Instant, _: Option<Button>, batch: &mut Batch) {
        if let Ok(events) = self.physical.try_recv() {
            let resync = events
                .iter()
                .any(|event| matches!(event, PhysicalEvent::Resynchronized { .. }));
            for event in events {
                if let PhysicalEvent::NativeControl {
                    device,
                    code: 0,
                    value,
                    ..
                } = event
                {
                    if !resync {
                        batch.push(Ok(PhysicalEvent::MappedFrameStart { device }));
                        batch.push(Ok(PhysicalEvent::Axis {
                            device,
                            axis: Axis::LeftX,
                            raw: value,
                            normalized: value as f32 / 32767.,
                        }));
                        batch.push(Ok(event));
                        batch.push(Ok(PhysicalEvent::MappedFrameEnd { device }));
                        continue;
                    }
                }
                batch.push(Ok(event));
            }
        }
    }

    fn prepare(&mut self, _: Target, _: OutputMode) -> Result<(), OutputLoss> {
        Ok(())
    }

    fn output(&mut self, event: OutputEvent) -> Result<(), OutputLoss> {
        let (index, code, value) = match event {
            OutputEvent::RawAxis(Axis::LeftX, value) => (0, 0, value),
            OutputEvent::Button(OutputButton::Gamepad(Button::Up), down) => {
                (1, 17, -i32::from(down))
            }
            OutputEvent::Button(OutputButton::Gamepad(Button::South), down) => {
                if self.active {
                    self.reports.send((1, 304, i32::from(down))).unwrap();
                }
                return Ok(());
            }
            _ => panic!("unexpected output {event:?} during test"),
        };
        if self.active && std::mem::replace(&mut self.emitted[index], value) != value {
            self.reports.send((3, code, value)).unwrap();
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), OutputLoss> {
        if std::mem::take(&mut self.fail_flush) {
            return Err(OutputLoss::FocusChanged);
        }
        Ok(())
    }

    fn open_gamepad(&mut self, _: Arc<Gamepad>) -> Result<(), OutputLoss> {
        self.open = true;
        Ok(())
    }

    fn close_gamepad(&mut self) -> Result<(), OutputLoss> {
        self.open = false;
        self.neutralize();
        Ok(())
    }

    fn gamepad_off_center(&self) -> bool {
        self.contacts != [0; 2]
    }

    fn managed_sources(&self) -> Option<[u64; 2]> {
        self.open.then_some([2, 1])
    }

    fn gamepad_quiet(&self) -> bool {
        !self.active && self.suspending == 0
    }

    fn update_gamepad(
        &mut self,
        wanted: bool,
        released: bool,
        _: Instant,
    ) -> Result<Option<bool>, OutputLoss> {
        if self.active && !wanted {
            self.neutralize();
            self.suspending = 5;
        }
        if self.suspending != 0 {
            self.suspending -= 1;
            return Ok(None);
        }
        if self.open && !self.active && wanted && released && self.contacts == [0; 2] {
            self.active = true;
            self.activated.send(()).unwrap();
        }
        Ok(Some(self.active))
    }

    fn native_control(
        &mut self,
        device: u64,
        _kind: u16,
        code: u16,
        value: i32,
    ) -> Result<(), OutputLoss> {
        assert_eq!(device, 2);
        let index = usize::from(code == 17);
        self.contacts[index] = value;
        Ok(())
    }
}

struct Fixture {
    worker: InputWorker,
    physical: Sender<Vec<PhysicalEvent>>,
    reports: Receiver<NativeReport>,
    starts: Receiver<()>,
}

fn fixture(fail_flush: bool) -> Fixture {
    let (physical, physical_rx) = mpsc::channel();
    let (reports_tx, reports) = mpsc::channel();
    let (activated, starts) = mpsc::channel();
    let worker = start(NativeLease {
        activated,
        physical: physical_rx,
        reports: reports_tx,
        contacts: [0; 2],
        emitted: [0; 2],
        open: false,
        active: false,
        suspending: 0,
        fail_flush,
    })
    .unwrap();
    physical
        .send(
            [(1, "keyboard"), (2, "xb360")]
                .into_iter()
                .map(|(id, kind)| PhysicalEvent::Connect {
                    info: DeviceInfo {
                        id,
                        name: kind.into(),
                        path: format!("inputplumber:{kind}"),
                        buttons: vec![],
                        axes: vec![],
                    },
                    held: vec![],
                    axes: [0.; 6],
                })
                .collect(),
        )
        .unwrap();
    Fixture {
        worker,
        physical,
        reports,
        starts,
    }
}

#[test]
fn failed_report_reconciles_the_rest_of_the_batch_without_replaying_it() {
    let Fixture {
        worker,
        physical,
        reports,
        starts,
    } = fixture(true);
    let deadline = Duration::from_secs(2);
    let wait = |expected: InputEvent| loop {
        let event = worker
            .events
            .recv_timeout(deadline)
            .unwrap_or_else(|_| panic!("waiting for {expected:?}"));
        if event == expected {
            return;
        }
        assert!(
            !matches!(
                event,
                InputEvent::System { .. }
                    | InputEvent::MappedSystem { .. }
                    | InputEvent::QuickAccess { .. }
                    | InputEvent::SidebarGesture { .. }
                    | InputEvent::OutputLost { .. }
                    | InputEvent::Error { .. }
                    | InputEvent::GamepadState {
                        state: PadState::WaitingRelease,
                        ..
                    }
            ),
            "{event:?}"
        );
    };
    let start = |generation| {
        worker
            .send(InputCommand::BeginFocus {
                generation,
                seat_sequence: None,
            })
            .unwrap();
        wait(InputEvent::Stopped { generation });
        worker
            .send(InputCommand::ConfirmFocus {
                seat_sequence: None,
                generation,
                target: Target::Game { window: 46 },
                preset: Preset::mapped_xbox(),
                keyboard_capture: None,
            })
            .unwrap();
        wait(InputEvent::FocusReady { generation });
        worker
            .send(InputCommand::RouteGamepad {
                generation,
                request: generation,
                pad: Some(Gamepad::test_handle()),
            })
            .unwrap();
        wait(InputEvent::GamepadState {
            generation,
            request: generation,
            state: PadState::Forwarding,
        });
        starts.recv_timeout(deadline).unwrap();
    };
    start(1);
    let button = |button, pressed| PhysicalEvent::Button {
        device: 2,
        button,
        pressed,
    };
    physical
        .send(vec![
            PhysicalEvent::MappedFrameStart { device: 2 },
            button(Button::South, true),
            PhysicalEvent::MappedFrameEnd { device: 2 },
            PhysicalEvent::MappedFrameStart { device: 2 },
            button(Button::South, false),
            button(Button::QuickAccess, true),
            button(Button::QuickAccess, false),
            PhysicalEvent::MappedFrameEnd { device: 2 },
        ])
        .unwrap();
    wait(InputEvent::OutputLost {
        generation: 1,
        reason: OutputLoss::FocusChanged,
    });
    start(2);
    assert_eq!(reports.recv_timeout(deadline).unwrap(), (1, 304, 1));
    assert!(reports.try_recv().is_err());
}

#[test]
fn worker_suspends_before_same_batch_fn_reports_and_waits_for_raw_center() {
    let Fixture {
        worker,
        physical,
        reports,
        starts,
    } = fixture(false);
    let send = |command| worker.send(command).unwrap();
    let deadline = Duration::from_secs(2);
    let wait_for_all = |mut expected: Vec<InputEvent>| loop {
        let event = worker
            .events
            .recv_timeout(deadline)
            .unwrap_or_else(|_| panic!("waiting for {expected:?}"));
        assert!(
            !matches!(
                event,
                InputEvent::Error { .. } | InputEvent::OutputLost { .. }
            ),
            "{event:?}"
        );
        if let Some(index) = expected.iter().position(|e| *e == event) {
            expected.swap_remove(index);
            if expected.is_empty() {
                break;
            }
        } else {
            assert!(
                !matches!(
                    event,
                    InputEvent::System { .. }
                        | InputEvent::MappedSystem { .. }
                        | InputEvent::SidebarGesture { .. }
                ),
                "{event:?}"
            );
        }
    };
    let wait = |expected| wait_for_all(vec![expected]);
    let state = |request, state| InputEvent::GamepadState {
        generation: 7,
        request,
        state,
    };
    let button = |device, button, pressed| PhysicalEvent::Button {
        device,
        button,
        pressed,
    };
    let raw = |code, value| PhysicalEvent::NativeControl {
        device: 2,
        kind: 3,
        code,
        value,
    };
    send(InputCommand::BeginFocus {
        generation: 7,
        seat_sequence: None,
    });
    wait(InputEvent::Stopped { generation: 7 });
    // A route offered before confirmation cannot authorize any pad.
    send(InputCommand::RouteGamepad {
        generation: 7,
        request: 9,
        pad: Some(Gamepad::test_handle()),
    });
    send(InputCommand::ConfirmFocus {
        seat_sequence: None,
        generation: 7,
        target: Target::Game { window: 46 },
        preset: crate::tests::mapped_shortcuts(Preset::mapped_xbox(), 17),
        keyboard_capture: None,
    });
    wait(InputEvent::FocusReady { generation: 7 });
    send(InputCommand::RouteGamepad {
        generation: 7,
        request: 6,
        pad: Some(Gamepad::test_handle()),
    });
    wait(state(6, PadState::Neutral));
    wait(state(6, PadState::Forwarding));
    starts.recv_timeout(deadline).unwrap();
    // Up already belongs to the game. Fn cannot retract it or start a
    // keyboard request. A later axis report proves the whole batch ran.
    physical
        .send(vec![
            button(2, Button::Up, true),
            raw(17, -1),
            button(1, Button::BackLeft, true),
            raw(0, 12345),
            button(1, Button::BackLeft, false),
            raw(0, 0),
            button(2, Button::Up, false),
            raw(17, 0),
        ])
        .unwrap();
    for expected in [(3, 17, -1), (3, 0, 12345), (3, 0, 0), (3, 17, 0)] {
        assert_eq!(reports.recv_timeout(deadline).unwrap(), expected);
    }
    assert!(starts.try_recv().is_err());
    wait(state(6, PadState::MappedFunctionLayer));
    wait(state(6, PadState::Forwarding));
    // A switch request stays on the live route until Session grants a
    // handoff. The game must never see its HAT, including the release.
    physical
        .send(vec![
            button(1, Button::BackLeft, true),
            button(2, Button::Down, true),
            raw(17, 1),
            button(1, Button::BackLeft, false),
            button(2, Button::Down, false),
            raw(17, 0),
        ])
        .unwrap();
    wait_for_all(vec![
        state(6, PadState::MappedFunctionLayer),
        state(6, PadState::Forwarding),
        InputEvent::MappedSystem {
            generation: 7,
            request: 6,
            action: SystemAction::SwitchApplication {
                version: 17,
                index: 0,
            },
        },
    ]);
    assert!(reports.try_recv().is_err());
    assert!(starts.try_recv().is_err());
    for (fn_held, expected) in [(false, PadState::Neutral), (true, PadState::FunctionLayer)] {
        let mut batch = Vec::new();
        if fn_held {
            batch.push(button(1, Button::BackLeft, true));
        }
        batch.push(button(1, Button::QuickAccess, true));
        physical.send(batch).unwrap();
        wait(state(6, expected));
        physical
            .send(vec![button(1, Button::QuickAccess, false)])
            .unwrap();
        wait(InputEvent::QuickAccess {
            generation: 7,
            fn_held,
        });
        if fn_held {
            physical
                .send(vec![button(1, Button::BackLeft, false)])
                .unwrap();
        }
        wait(state(6, PadState::Forwarding));
        starts.recv_timeout(deadline).unwrap();
    }
    // No backend receipt between these edges. The sidebar must still see
    // the actual Fn state, without delaying Quick for rumble teardown.
    for fn_held in [true, false] {
        let mut batch = vec![
            button(1, Button::BackLeft, true),
            button(1, Button::QuickAccess, true),
        ];
        if !fn_held {
            batch.push(button(1, Button::BackLeft, false));
        }
        batch.push(button(1, Button::QuickAccess, false));
        physical.send(batch).unwrap();
        wait(InputEvent::QuickAccess {
            generation: 7,
            fn_held,
        });
        if fn_held {
            // With only Fn left down the mapped route wants to resume,
            // but an inactive pad must wait for the actual release.
            wait(state(6, PadState::WaitingRelease));
            physical
                .send(vec![button(1, Button::BackLeft, false)])
                .unwrap();
            wait(state(6, PadState::Forwarding));
        }
        // During a short chord the worker may coalesce equal Forwarding states.
        // Wait for the real backend restart before sending the next axis value.
        starts.recv_timeout(deadline).unwrap();
    }
    let changed_at = Instant::now();
    let banner = SidebarBanner::Visible(Arc::new(Notice {
        id: "fixture".into(),
        generation: 4,
        visible_until: changed_at + deadline,
    }));
    send(InputCommand::RecordSidebarBanner {
        changed_at,
        banner: banner.clone(),
    });
    let timed = |button, pressed| PhysicalEvent::Timed {
        device: 1,
        at: changed_at,
        sample: DeviceSample::Button { button, pressed },
    };
    physical
        .send(vec![timed(Button::BackLeft, true), raw(0, 2187)])
        .unwrap();
    assert_eq!(reports.recv_timeout(deadline).unwrap(), (3, 0, 2187));
    physical
        .send(vec![
            timed(Button::QuickAccess, true),
            timed(Button::QuickAccess, false),
        ])
        .unwrap();
    let until = Instant::now() + deadline;
    loop {
        let remaining = until.saturating_duration_since(Instant::now());
        match worker.events.recv_timeout(remaining).unwrap() {
            InputEvent::SidebarGesture { press, fn_held } => {
                assert!(fn_held && press.current() && press.lease.is_some());
                assert_eq!(press.generation, 7);
                assert_ne!(press.gesture, 0);
                assert_eq!(press.pressed_at, Some(changed_at));
                assert_eq!(press.source, SidebarSource::QuickAccess { device: 1 });
                assert_eq!(press.banner, banner);
                break;
            }
            event @ (InputEvent::Error { .. }
            | InputEvent::OutputLost { .. }
            | InputEvent::System { .. }
            | InputEvent::MappedSystem { .. }
            | InputEvent::Screenshot(_)) => panic!("{event:?}"),
            _ => {}
        }
    }
    assert_eq!(reports.recv_timeout(deadline).unwrap(), (3, 0, 0));
    physical
        .send(vec![timed(Button::BackLeft, false), raw(0, 0)])
        .unwrap();
    starts.recv_timeout(deadline).unwrap();

    let resync = || PhysicalEvent::Resynchronized {
        device: 2,
        held: vec![Button::Up],
        axes: [0.; 6],
    };
    // Both an observed Fn tap and a lost keyboard report ending with Fn up
    // make the recovered HAT ambiguous. Neither may synthesize a shortcut.
    let buffered = |pressed| PhysicalEvent::Buffered {
        device: 1,
        at: changed_at,
        sample: DeviceSample::Button {
            button: Button::BackLeft,
            pressed,
        },
    };
    for keyboard in [
        vec![buffered(true), buffered(false)],
        vec![
            timed(Button::BackLeft, true),
            timed(Button::BackLeft, false),
        ],
        vec![PhysicalEvent::Resynchronized {
            device: 1,
            held: vec![],
            axes: [0.; 6],
        }],
    ] {
        let mut batch = vec![resync()];
        batch.extend(keyboard);
        for pressed in [true, false] {
            batch.push(PhysicalEvent::QuickEdge {
                device: 1,
                at: changed_at,
                stamp: Duration::from_millis(1),
                pressed,
            });
        }
        batch.push(raw(17, -1));
        physical.send(batch).unwrap();
        wait(state(6, PadState::WaitingRelease));
        assert!(reports.try_recv().is_err());
        physical
            .send(vec![button(2, Button::Up, false), raw(17, 0)])
            .unwrap();
        wait(state(6, PadState::Forwarding));
        starts.recv_timeout(deadline).unwrap();
        assert!(reports.try_recv().is_err());
    }
    for (already_held, untrusted_clock) in [(true, false), (false, false), (false, true)] {
        let modifier = |pressed| {
            if untrusted_clock {
                buffered(pressed)
            } else {
                timed(Button::BackLeft, pressed)
            }
        };
        // A restored HAT and a modifier edge cannot be ordered. Neither
        // releasing Fn in this poll nor pressing it late may leak that HAT.
        if already_held {
            physical.send(vec![modifier(true), raw(0, 2187)]).unwrap();
            assert_eq!(reports.recv_timeout(deadline).unwrap(), (3, 0, 2187));
        }
        physical
            .send(vec![resync(), modifier(!already_held), raw(17, -1)])
            .unwrap();
        if already_held {
            assert_eq!(reports.recv_timeout(deadline).unwrap(), (3, 0, 0));
        } else {
            physical.send(vec![modifier(false)]).unwrap();
        }
        wait(state(6, PadState::WaitingRelease));
        assert!(reports.try_recv().is_err());
        physical
            .send(vec![button(2, Button::Up, false), raw(17, 0), raw(0, 0)])
            .unwrap();
        wait(state(6, PadState::Forwarding));
        starts.recv_timeout(deadline).unwrap();
        assert!(reports.try_recv().is_err());
    }
    physical.send(vec![raw(0, 2187)]).unwrap();
    assert_eq!(reports.recv_timeout(deadline).unwrap(), (3, 0, 2187));

    physical
        .send(vec![
            button(1, Button::BackLeft, true),
            button(2, Button::Up, true),
            raw(17, -1),
        ])
        .unwrap();
    // The system shortcut and backend acknowledgement are independent.
    wait_for_all(vec![
        state(6, PadState::FunctionLayer),
        InputEvent::MappedSystem {
            request: 6,
            generation: 7,
            action: SystemAction::ToggleKeyboard,
        },
    ]);
    assert_eq!(reports.try_iter().collect::<Vec<_>>(), [(3, 0, 0)]);

    send(InputCommand::KeyboardCapture {
        generation: 7,
        token: 12,
    });
    wait(InputEvent::KeyboardCaptureReady {
        generation: 7,
        token: 12,
    });
    send(InputCommand::KeyboardCapture {
        generation: 7,
        token: 0,
    });
    physical
        .send(vec![
            button(1, Button::BackLeft, false),
            button(2, Button::Up, false),
            raw(17, 0),
        ])
        .unwrap();
    // The stick remains off-center even though the decoded buttons are released.
    wait(state(6, PadState::WaitingRelease));
    for value in [2200, 3000, 6600, 12000] {
        physical.send(vec![raw(0, value)]).unwrap();
    }
    assert!(worker
        .events
        .recv_timeout(Duration::from_millis(60))
        .is_err());
    physical.send(vec![raw(0, 0)]).unwrap();
    wait(state(6, PadState::Forwarding));

    send(InputCommand::RouteGamepad {
        generation: 6,
        request: 99,
        pad: None,
    });
    send(InputCommand::RouteGamepad {
        generation: 7,
        request: 5,
        pad: None,
    });
    physical
        .send(vec![button(2, Button::Up, true), raw(17, -1)])
        .unwrap();
    assert_eq!(reports.recv_timeout(deadline).unwrap(), (3, 17, -1));
    send(InputCommand::BeginFocus {
        generation: 8,
        seat_sequence: None,
    });
    wait(InputEvent::Stopped { generation: 8 });
    assert_eq!(reports.try_iter().collect::<Vec<_>>(), [(3, 17, 0)]);
    send(InputCommand::Shutdown);
    worker.thread.join().unwrap();
}
