use super::*;

type NativeReport = (u16, u16, i32);

struct NativeLease {
    physical: Receiver<Vec<PhysicalEvent>>,
    reports: Sender<NativeReport>,
    contacts: [i32; 2],
    emitted: [i32; 2],
    open: bool,
    active: bool,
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
    fn poll(&mut self, _: Instant) -> Vec<Result<PhysicalEvent, String>> {
        self.physical
            .try_recv()
            .unwrap_or_default()
            .into_iter()
            .map(Ok)
            .collect()
    }

    fn prepare(&mut self, _: Target, _: OutputMode) -> Result<(), OutputLoss> {
        Ok(())
    }

    fn output(&mut self, event: OutputEvent) -> Result<(), OutputLoss> {
        panic!("unexpected output {event:?} during test");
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

    fn update_gamepad(
        &mut self,
        wanted: bool,
        released: bool,
        _: Instant,
    ) -> Result<Option<bool>, OutputLoss> {
        if self.active && !wanted {
            self.neutralize();
        }
        if self.open && wanted && released && self.contacts == [0; 2] {
            self.active = true;
        }
        Ok(Some(self.active))
    }

    fn native_control(
        &mut self,
        device: u64,
        kind: u16,
        code: u16,
        value: i32,
    ) -> Result<(), OutputLoss> {
        assert_eq!(device, 2);
        let index = usize::from(code == 17);
        self.contacts[index] = value;
        if self.active {
            self.emitted[index] = value;
            self.reports.send((kind, code, value)).unwrap();
        }
        Ok(())
    }
}

#[test]
fn worker_suspends_before_same_batch_fn_reports_and_waits_for_raw_center() {
    let (physical, physical_rx) = mpsc::channel();
    let (reports_tx, reports) = mpsc::channel();
    let worker = start(NativeLease {
        physical: physical_rx,
        reports: reports_tx,
        contacts: [0; 2],
        emitted: [0; 2],
        open: false,
        active: false,
    })
    .unwrap();
    let send = |command| worker.send(command).unwrap();
    let deadline = Duration::from_secs(2);
    let wait = |expected| loop {
        let event = worker.events.recv_timeout(deadline).unwrap();
        assert!(
            !matches!(
                event,
                InputEvent::Error { .. } | InputEvent::OutputLost { .. }
            ),
            "{event:?}"
        );
        if event == expected {
            break;
        }
    };
    let state = |request, active| InputEvent::GamepadState {
        generation: 7,
        request,
        active,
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
    send(InputCommand::BeginFocus { generation: 7 });
    wait(InputEvent::Stopped { generation: 7 });
    // A route offered before confirmation cannot authorize any pad.
    send(InputCommand::RouteGamepad {
        generation: 7,
        request: 9,
        pad: Some(Gamepad::test_handle()),
    });
    send(InputCommand::ConfirmFocus {
        generation: 7,
        target: Target::Game { window: 46 },
        preset: Preset::native(),
        keyboard_capture: None,
    });
    wait(InputEvent::FocusReady { generation: 7 });
    send(InputCommand::RouteGamepad {
        generation: 7,
        request: 6,
        pad: Some(Gamepad::test_handle()),
    });
    wait(state(6, false));
    wait(state(6, true));
    physical.send(vec![raw(0, 2187)]).unwrap();
    assert_eq!(reports.recv_timeout(deadline).unwrap(), (3, 0, 2187));

    physical
        .send(vec![
            button(1, Button::BackLeft, true),
            button(2, Button::Up, true),
            raw(17, -1),
        ])
        .unwrap();
    wait(state(6, false));
    wait(InputEvent::System {
        generation: 7,
        action: SystemAction::ToggleKeyboard,
    });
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
    assert!(worker
        .events
        .recv_timeout(Duration::from_millis(60))
        .is_err());
    physical.send(vec![raw(0, 0)]).unwrap();
    wait(state(6, true));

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
    send(InputCommand::BeginFocus { generation: 8 });
    wait(InputEvent::Stopped { generation: 8 });
    assert_eq!(reports.try_iter().collect::<Vec<_>>(), [(3, 17, 0)]);
    send(InputCommand::Shutdown);
    worker.thread.join().unwrap();
}
