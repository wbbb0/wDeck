use crate::{
    engine::{Effect, Engine},
    *,
};
use std::{
    io,
    sync::mpsc::{self, Receiver, Sender},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[cfg(all(test, target_os = "linux"))]
mod x11_tests;

pub struct InputWorker {
    pub commands: Sender<InputCommand>,
    pub events: Receiver<InputEvent>,
    pub thread: JoinHandle<()>,
}

impl InputWorker {
    #[allow(
        clippy::result_large_err,
        reason = "the channel returns the original unsent command"
    )]
    pub fn send(&self, command: InputCommand) -> Result<(), mpsc::SendError<InputCommand>> {
        self.commands.send(command)
    }
}

pub fn spawn(options: InputOptions) -> io::Result<InputWorker> {
    #[cfg(target_os = "linux")]
    {
        start(crate::linux::LinuxBackend::new(options))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = options;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "native input requires Linux",
        ))
    }
}

pub fn spawn_simulated() -> io::Result<(InputWorker, Sender<PhysicalEvent>, Receiver<OutputEvent>)>
{
    let (physical_tx, physical_rx) = mpsc::channel();
    let (output_tx, output_rx) = mpsc::channel();
    let worker = start(FakeBackend {
        physical: physical_rx,
        output: output_tx,
    })?;
    Ok((worker, physical_tx, output_rx))
}

pub(crate) trait Backend: Send + 'static {
    fn idle_tracking(&mut self, _enabled: bool) {}
    fn poll(&mut self, now: Instant) -> Vec<Result<PhysicalEvent, String>>;
    fn prepare(&mut self, target: Target, mode: OutputMode) -> Result<(), String>;
    fn output(&mut self, event: OutputEvent) -> Result<(), String>;
    fn flush(&mut self) -> Result<(), String> {
        Ok(())
    }
    fn verify_focus(&self) -> Result<(), String> {
        Ok(())
    }
    fn fence(&mut self) {}
    fn passthrough(&mut self, _enabled: bool) -> Result<Vec<PhysicalEvent>, String> {
        Ok(Vec::new())
    }
    fn take_output_fault(&mut self) -> Option<String> {
        None
    }
    fn devices(&mut self, _selectors: Vec<DeviceSelector>) -> Vec<PhysicalEvent> {
        Vec::new()
    }
    fn calibrate(
        &mut self,
        _device: u64,
        _axis: Axis,
        _calibration: AxisCalibration,
    ) -> Result<Vec<PhysicalEvent>, String> {
        Err("calibration requires an attached Linux device".into())
    }
    fn poll_interval(&self) -> Duration {
        Duration::from_millis(8)
    }
}

struct FakeBackend {
    physical: Receiver<PhysicalEvent>,
    output: Sender<OutputEvent>,
}

impl Backend for FakeBackend {
    fn poll(&mut self, _: Instant) -> Vec<Result<PhysicalEvent, String>> {
        self.physical.try_iter().take(512).map(Ok).collect()
    }
    fn prepare(&mut self, _: Target, _: OutputMode) -> Result<(), String> {
        Ok(())
    }
    fn output(&mut self, event: OutputEvent) -> Result<(), String> {
        self.output.send(event).map_err(|error| error.to_string())
    }
}

fn start(mut backend: impl Backend) -> io::Result<InputWorker> {
    let (commands, command_rx) = mpsc::channel();
    let (event_tx, events) = mpsc::channel();
    let thread = thread::Builder::new()
        .name("wdeck-input".into())
        .spawn(move || {
            let mut engine = Engine::default();
            let mut next_command = None;
            loop {
                let now = Instant::now();
                let mut commands = next_command
                    .take()
                    .into_iter()
                    .chain(command_rx.try_iter())
                    .take(128);
                let stop = commands.any(|command| {
                    if matches!(command, InputCommand::Shutdown) {
                        return true;
                    }
                    handle(&mut engine, &mut backend, &event_tx, command, now);
                    false
                });
                if stop {
                    break;
                }
                let batch = backend.poll(now);
                let output_fault = backend.take_output_fault();
                if output_fault.is_some() {
                    engine.close_gate();
                }
                let disconnected: std::collections::BTreeSet<_> = batch
                    .iter()
                    .filter_map(|event| {
                        if let Ok(PhysicalEvent::Disconnect { device }) = event {
                            Some(*device)
                        } else {
                            None
                        }
                    })
                    .collect();
                for &device in &disconnected {
                    engine.physical(PhysicalEvent::Disconnect { device }, now);
                }
                engine.tick_timeouts(now);
                for event in batch {
                    match event {
                        Ok(PhysicalEvent::Disconnect { .. }) => (),
                        Ok(PhysicalEvent::Connect { ref info, .. })
                            if disconnected.contains(&info.id) => {}
                        Ok(
                            PhysicalEvent::Button { device, .. }
                            | PhysicalEvent::Axis { device, .. },
                        ) if disconnected.contains(&device) => (),
                        Ok(event) => engine.physical(event, now),
                        Err(message) => engine.event(InputEvent::Error { message }),
                    }
                }
                engine.tick_game_output(now);
                engine.repeat_navigation(now);
                if let Some(message) = output_fault {
                    fault(&mut engine, &mut backend, &event_tx, message);
                } else if let Err(message) = drain(&mut engine, &mut backend, &event_tx) {
                    fault(&mut engine, &mut backend, &event_tx, message);
                }
                match command_rx.recv_timeout(backend.poll_interval()) {
                    Ok(command) => next_command = Some(command),
                    Err(mpsc::RecvTimeoutError::Timeout) => (),
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            engine.close_gate();
            let _ = change_passthrough(&mut engine, &mut backend, false, Instant::now());
            let _ = drain(&mut engine, &mut backend, &event_tx);
            backend.fence();
        })?;
    Ok(InputWorker {
        commands,
        events,
        thread,
    })
}

fn handle(
    engine: &mut Engine,
    backend: &mut impl Backend,
    events: &Sender<InputEvent>,
    command: InputCommand,
    now: Instant,
) {
    let result = match command {
        InputCommand::SuspendFocus { generation }
            if engine.begin_focus(generation)
                || (generation == engine.generation
                    && engine.pending
                    && engine.target == Target::Disabled) =>
        {
            let result = change_passthrough(engine, backend, false, now)
                .and_then(|()| drain(engine, backend, events));
            if result.is_ok() {
                engine.suspend_controls();
                engine.event(InputEvent::Stopped { generation });
                engine.event(InputEvent::FocusReady { generation });
            }
            result
        }
        InputCommand::BeginFocus { generation } if engine.begin_focus(generation) => {
            let result = change_passthrough(engine, backend, false, now)
                .and_then(|()| drain(engine, backend, events));
            if result.is_ok() {
                engine.event(InputEvent::Stopped { generation });
            }
            result
        }
        InputCommand::ConfirmFocus {
            generation,
            target,
            preset,
        } if engine.pending && generation == engine.generation => {
            match preset
                .validate()
                .map_err(|error| error.to_string())
                .and_then(|()| backend.prepare(target, preset.mode))
            {
                Ok(()) => {
                    engine.confirm_focus(generation, target, preset);
                    Ok(())
                }
                Err(message) => Err(message),
            }
        }
        InputCommand::SetPreset(preset) => {
            if let Err(error) = preset.validate() {
                if let Err(message) = change_passthrough(engine, backend, false, now) {
                    fault(engine, backend, events, message);
                }
                engine.event(InputEvent::Error {
                    message: error.to_string(),
                });
                return;
            }
            let target = engine.target;
            engine.close_gate();
            change_passthrough(engine, backend, false, now)
                .and_then(|()| drain(engine, backend, events))
                .and_then(|()| backend.prepare(target, preset.mode))
                .map(|()| {
                    engine.apply_preset(preset, target);
                })
        }
        InputCommand::ConfigureDevices(selectors) => {
            change_passthrough(engine, backend, false, now).map(|()| {
                for event in backend.devices(selectors) {
                    engine.physical(event, now);
                }
            })
        }
        InputCommand::PassThrough {
            generation,
            enabled,
        } if generation == engine.generation
            && (!enabled
                || !engine.pending
                    && matches!(engine.target, Target::Game { .. })
                    && engine.native()) =>
        {
            change_passthrough(engine, backend, enabled, now)
        }
        InputCommand::SetIdleTracking(enabled) => {
            backend.idle_tracking(enabled);
            engine.configure(InputCommand::SetIdleTracking(enabled), now);
            Ok(())
        }
        InputCommand::SetCalibration {
            device,
            axis,
            calibration,
        } => {
            match backend.calibrate(device, axis, calibration) {
                Ok(physical) => {
                    for event in physical {
                        engine.physical(event, now);
                    }
                }
                Err(message) => engine.event(InputEvent::Error { message }),
            }
            Ok(())
        }
        other => {
            engine.configure(other, now);
            Ok(())
        }
    };
    if let Err(message) = result.and_then(|()| drain(engine, backend, events)) {
        fault(engine, backend, events, message);
    }
}

fn change_passthrough(
    engine: &mut Engine,
    backend: &mut impl Backend,
    enabled: bool,
    now: Instant,
) -> Result<(), String> {
    for event in backend.passthrough(enabled)? {
        engine.physical(event, now);
    }
    Ok(())
}

fn drain(
    engine: &mut Engine,
    backend: &mut impl Backend,
    events: &Sender<InputEvent>,
) -> Result<(), String> {
    let mut outgoing = Vec::new();
    let mut wrote = false;
    let mut result = Ok(());
    for effect in engine.effects.drain(..) {
        match effect {
            Effect::Event(event) => outgoing.push(event),
            Effect::Output(event) if result.is_ok() => {
                result = backend.output(event);
                wrote = true;
            }
            Effect::Output(_) => (),
        }
    }
    if wrote && result.is_ok() {
        result = backend.flush();
    }
    if result.is_ok()
        && outgoing.iter().any(|event| {
            matches!(
                event,
                InputEvent::Navigate { pressed: true, .. } | InputEvent::System { .. }
            )
        })
    {
        result = backend.verify_focus();
    }
    for event in outgoing {
        if result.is_ok()
            || matches!(
                event,
                InputEvent::Navigate { pressed: false, .. }
                    | InputEvent::DeviceAdded(_)
                    | InputEvent::DeviceRemoved { .. }
                    // The backlight handshake is independent of the current
                    // game output lease. Dropping either edge strands touch.
                    | InputEvent::BottomIdle
                    | InputEvent::BottomWake { .. }
                    | InputEvent::Activity
                    | InputEvent::ActivityCoverage { .. }
                    | InputEvent::MainGate { .. }
            )
        {
            let _ = events.send(event);
        }
    }
    result
}

fn fault(
    engine: &mut Engine,
    backend: &mut impl Backend,
    events: &Sender<InputEvent>,
    mut message: String,
) {
    engine.close_gate();
    engine.pending = false;
    if let Err(error) = change_passthrough(engine, backend, false, Instant::now()) {
        message.push_str(&format!(". {error}"));
    }
    // Try to neutralize the previously owned output before closing the lease.
    let _ = drain(engine, backend, events);
    backend.fence();
    let _ = events.send(InputEvent::OutputLost {
        generation: engine.generation,
    });
    let _ = events.send(InputEvent::Error { message });
}

#[cfg(test)]
mod fault_tests {
    use super::*;

    #[derive(Default)]
    struct FailingOutput {
        reject_prepare: bool,
        reject_next_flush: bool,
        fences: usize,
        sent: Vec<OutputEvent>,
        passthrough: Vec<bool>,
        reject_next_revoke: bool,
    }

    impl Backend for FailingOutput {
        fn poll(&mut self, _: Instant) -> Vec<Result<PhysicalEvent, String>> {
            Vec::new()
        }

        fn prepare(&mut self, _: Target, _: OutputMode) -> Result<(), String> {
            if self.reject_prepare {
                Err("prepare failed".into())
            } else {
                Ok(())
            }
        }

        fn output(&mut self, event: OutputEvent) -> Result<(), String> {
            self.sent.push(event);
            Ok(())
        }

        fn flush(&mut self) -> Result<(), String> {
            if std::mem::take(&mut self.reject_next_flush) {
                Err("flush failed".into())
            } else {
                Ok(())
            }
        }

        fn fence(&mut self) {
            self.fences += 1;
        }

        fn passthrough(&mut self, enabled: bool) -> Result<Vec<PhysicalEvent>, String> {
            self.passthrough.push(enabled);
            if !enabled && std::mem::take(&mut self.reject_next_revoke) {
                return Err("Xbox regrab failed".into());
            }
            Ok(Vec::new())
        }
    }

    #[test]
    fn switch_only_window_confirms_current_stopped_epoch_without_preparing_output() {
        let now = Instant::now();
        let (send, events) = mpsc::channel();
        let mut engine = Engine::default();
        let mut backend = FailingOutput {
            reject_prepare: true,
            ..Default::default()
        };
        handle(
            &mut engine,
            &mut backend,
            &send,
            InputCommand::BeginFocus { generation: 9 },
            now,
        );
        let _ = events.try_iter().count();
        handle(
            &mut engine,
            &mut backend,
            &send,
            InputCommand::SuspendFocus { generation: 9 },
            now,
        );
        assert_eq!(engine.target, Target::Disabled);
        assert!(!engine.pending);
        assert!(events
            .try_iter()
            .any(|event| event == InputEvent::FocusReady { generation: 9 }));
        handle(
            &mut engine,
            &mut backend,
            &send,
            InputCommand::SuspendFocus { generation: 8 },
            now,
        );
        assert!(events.try_iter().next().is_none());
        assert_eq!(engine.generation, 9);
    }

    #[test]
    fn menu_suspend_revokes_passthrough_and_acknowledges_only_after_neutralization() {
        let now = Instant::now();
        for fail in [false, true] {
            let (send, events) = mpsc::channel();
            let (mut engine, mut backend) = held_button(now);
            backend.reject_next_flush = fail;
            handle(
                &mut engine,
                &mut backend,
                &send,
                InputCommand::SuspendFocus { generation: 8 },
                now,
            );
            assert_eq!(engine.target, Target::Disabled);
            assert!(!backend.passthrough.is_empty());
            assert!(!backend.passthrough.iter().any(|enabled| *enabled));
            if fail {
                assert_loss(&events, 8, "flush failed");
            } else {
                assert!(events
                    .try_iter()
                    .any(|event| event == InputEvent::Stopped { generation: 8 }));
                assert!(!engine.pending);
            }
        }
    }

    #[test]
    fn passthrough_requires_the_confirmed_native_game_generation() {
        let now = Instant::now();
        let (send, events) = mpsc::channel();
        let mut engine = Engine::default();
        let mut backend = FailingOutput::default();
        assert!(engine.begin_focus(7));
        let enable = || InputCommand::PassThrough {
            generation: 7,
            enabled: true,
        };
        handle(&mut engine, &mut backend, &send, enable(), now);
        assert!(backend.passthrough.is_empty());
        engine.confirm_focus(7, Target::Game { window: 46 }, Preset::desktop());
        handle(&mut engine, &mut backend, &send, enable(), now);
        assert!(backend.passthrough.is_empty());
        engine.apply_preset(Preset::native(), Target::Ui { window: 94 });
        handle(&mut engine, &mut backend, &send, enable(), now);
        assert!(backend.passthrough.is_empty());
        engine.apply_preset(Preset::native(), Target::Game { window: 46 });
        handle(&mut engine, &mut backend, &send, enable(), now);
        handle(
            &mut engine,
            &mut backend,
            &send,
            InputCommand::PassThrough {
                generation: 6,
                enabled: false,
            },
            now,
        );
        assert_eq!(backend.passthrough, [true]);
        let _ = events.try_iter().count();
        backend.reject_next_revoke = true;
        handle(
            &mut engine,
            &mut backend,
            &send,
            InputCommand::BeginFocus { generation: 8 },
            now,
        );
        assert_loss(&events, 8, "Xbox regrab failed");
        assert_eq!(backend.passthrough, [true, false, false]);
    }

    fn assert_loss(events: &Receiver<InputEvent>, generation: u64, diagnostic: &str) {
        let events: Vec<_> = events.try_iter().collect();
        assert!(events.contains(&InputEvent::OutputLost { generation }));
        assert!(events.contains(&InputEvent::Error {
            message: diagnostic.into()
        }));
        assert!(!events.iter().any(|e| matches!(
            e,
            InputEvent::Stopped { .. } | InputEvent::FocusReady { .. }
        )));
    }

    #[test]
    fn rejected_confirmation_revokes_lease_and_reports_generation() {
        let now = Instant::now();
        let (send, events) = mpsc::channel();
        let mut engine = Engine::default();
        let mut backend = FailingOutput {
            reject_prepare: true,
            ..FailingOutput::default()
        };
        assert!(engine.begin_focus(7));
        handle(
            &mut engine,
            &mut backend,
            &send,
            InputCommand::ConfirmFocus {
                generation: 7,
                target: Target::Game { window: 46 },
                preset: Preset::desktop(),
            },
            now,
        );
        assert_loss(&events, 7, "prepare failed");
        assert_eq!(backend.fences, 1);
        assert_eq!(engine.target, Target::Disabled);
        assert!(!engine.pending);
    }

    #[test]
    fn neutralization_failure_during_begin_focus_never_acknowledges_stopped() {
        let now = Instant::now();
        let (send, events) = mpsc::channel();
        let (mut engine, mut backend) = held_button(now);
        backend.reject_next_flush = true;
        handle(
            &mut engine,
            &mut backend,
            &send,
            InputCommand::BeginFocus { generation: 8 },
            now,
        );
        assert_loss(&events, 8, "flush failed");
        assert_eq!(backend.fences, 1);
        assert_eq!(
            backend.sent.last(),
            Some(&OutputEvent::Button(OutputButton::Key(Key::Enter), false))
        );
    }

    #[test]
    fn touch_handshake_survives_a_failed_game_output_batch() {
        let now = Instant::now();
        let (send, events) = mpsc::channel();
        let (mut engine, mut backend) = held_button(now);
        engine.configure(InputCommand::SetBottomState(BottomState::On), now);
        let at = now + Duration::from_secs(60);
        engine.tick(at);
        backend.reject_next_flush = true;
        let message = drain(&mut engine, &mut backend, &send).unwrap_err();
        fault(&mut engine, &mut backend, &send, message);
        assert_eq!(events.try_recv().unwrap(), InputEvent::BottomIdle);
        assert_loss(&events, 7, "flush failed");
        assert!(engine.begin_focus(8));
        engine.confirm_focus(8, Target::Game { window: 46 }, Preset::desktop());
        let contacts = |sequence, count| InputCommand::BottomContacts {
            generation: 8,
            sequence,
            count,
        };
        engine.configure(InputCommand::SetBottomState(BottomState::Off), at);
        engine.configure(contacts(1, 1), at);
        engine.configure(contacts(1, 0), at);
        drain(&mut engine, &mut backend, &send).unwrap();
        let wake: Vec<_> = events
            .try_iter()
            .filter(|e| matches!(e, InputEvent::BottomWake { .. } | InputEvent::BottomIdle))
            .collect();
        assert_eq!(wake, [InputEvent::BottomWake { request: 1 }]);
        engine.configure(
            InputCommand::BottomBrightness {
                request: 1,
                restored: true,
            },
            at,
        );
        engine.configure(contacts(2, 1), at);
        engine.configure(
            InputCommand::BottomAction {
                generation: 8,
                sequence: 2,
                action: BottomAction::Move { dx: 12, dy: 6 },
            },
            at,
        );
        drain(&mut engine, &mut backend, &send).unwrap();
        assert_eq!(backend.sent.last(), Some(&OutputEvent::Move(12, 6)));
    }

    #[test]
    fn stable_flush_failure_tries_to_release_held_output_before_fencing() {
        let now = Instant::now();
        let (send, events) = mpsc::channel();
        let (mut engine, mut backend) = held_button(now);
        backend.reject_next_flush = true;
        let message = drain(&mut engine, &mut backend, &send).unwrap_err();
        fault(&mut engine, &mut backend, &send, message);
        assert_loss(&events, 7, "flush failed");
        let target = OutputButton::Key(Key::Enter);
        assert_eq!(
            backend.sent,
            [
                OutputEvent::Button(target, true),
                OutputEvent::Button(target, false)
            ]
        );
        assert_eq!(backend.fences, 1);
        assert_eq!(engine.target, Target::Disabled);
    }

    fn held_button(now: Instant) -> (Engine, FailingOutput) {
        let mut engine = Engine::default();
        assert!(engine.begin_focus(7));
        engine.confirm_focus(7, Target::Game { window: 46 }, Preset::desktop());
        engine.physical(
            PhysicalEvent::Connect {
                info: DeviceInfo {
                    id: 1,
                    name: "fixture".into(),
                    path: "test".into(),
                    buttons: vec![Button::South],
                    axes: vec![],
                },
                held: vec![],
                axes: [0.0; 6],
            },
            now,
        );
        engine.effects.clear();
        engine.physical(
            PhysicalEvent::Button {
                device: 1,
                button: Button::South,
                pressed: true,
            },
            now,
        );
        (engine, FailingOutput::default())
    }
}
