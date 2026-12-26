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
    fn keyboard_output(&mut self, key: Key, pressed: bool) -> Result<(), String> {
        self.output(OutputEvent::Button(OutputButton::Key(key), pressed))
    }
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
    fn reclaim_controller(&mut self) -> Result<Vec<PhysicalEvent>, String> {
        self.passthrough(false)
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
            let mut next_keyboard_focus_check = Instant::now();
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
                let mut output_fault = backend.take_output_fault();
                if output_fault.is_some() {
                    engine.close_gate();
                }
                let mut retired: std::collections::BTreeSet<_> = batch
                    .iter()
                    .filter_map(|event| {
                        if let Ok(PhysicalEvent::Disconnect { device }) = event {
                            Some(*device)
                        } else {
                            None
                        }
                    })
                    .collect();
                for &device in &retired {
                    engine.physical(PhysicalEvent::Disconnect { device }, now);
                }
                engine.tick_timeouts(now);
                for event in batch {
                    match event {
                        Ok(PhysicalEvent::Disconnect { .. }) => (),
                        Ok(PhysicalEvent::Connect { ref info, .. })
                            if retired.contains(&info.id) => {}
                        Ok(
                            PhysicalEvent::Button { device, .. }
                            | PhysicalEvent::Axis { device, .. },
                        ) if retired.contains(&device) => (),
                        Ok(event) => engine.physical(event, now),
                        Err(message) => engine.event(InputEvent::Error { message }),
                    }
                    if engine.passthrough_active && !engine.wants_passthrough() {
                        match reclaim_controller(&mut engine, &mut backend, now) {
                            Ok(Some(device)) => {
                                // This batch was read before the grab. Only subsequent
                                // polls can supply new edges for the reclaimed device.
                                retired.insert(device);
                            }
                            Ok(None) => (),
                            Err(message) => {
                                output_fault = Some(message);
                                break;
                            }
                        }
                    }
                }
                engine.tick_game_output(now);
                engine.repeat_navigation(now);
                let result = output_fault.map_or(Ok(()), Err).and_then(|()| {
                    if engine.keyboard_captured() && now >= next_keyboard_focus_check {
                        backend.verify_focus()?;
                        next_keyboard_focus_check = now + Duration::from_millis(50);
                    }
                    refresh_passthrough(&mut engine, &mut backend, now)?;
                    drain(&mut engine, &mut backend, &event_tx)
                });
                if let Err(message) = result {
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
            keyboard_capture,
        } if engine.pending && generation == engine.generation => {
            let confirmed = preset
                .validate()
                .map_err(|error| error.to_string())
                .and_then(|()| backend.prepare(target, preset.mode))
                .and_then(|()| {
                    engine
                        .confirm_focus(generation, target, preset, keyboard_capture)
                        .map_err(str::to_owned)
                });
            if confirmed.is_err() {
                if let Some(token) = keyboard_capture.filter(|&token| token != 0) {
                    engine.event(InputEvent::KeyboardPadReset { generation, token });
                }
            }
            confirmed
        }
        InputCommand::SetPreset(preset) => {
            if let Err(error) = preset.validate() {
                engine.passthrough_requested = false;
                if let Err(message) = change_passthrough(engine, backend, false, now) {
                    fault(engine, backend, events, message);
                }
                engine.event(InputEvent::Error {
                    message: error.to_string(),
                });
                return;
            }
            let target = engine.target;
            let keep_passthrough =
                engine.passthrough_requested && preset.mode == OutputMode::Native;
            engine.close_gate();
            change_passthrough(engine, backend, false, now)
                .and_then(|()| drain(engine, backend, events))
                .and_then(|()| backend.prepare(target, preset.mode))
                .map(|()| {
                    engine.apply_preset(preset, target);
                    engine.passthrough_requested = keep_passthrough;
                })
        }
        InputCommand::ConfigureDevices(selectors) => {
            engine.passthrough_requested = false;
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
            engine.passthrough_requested = enabled;
            if enabled {
                refresh_passthrough(engine, backend, now)
            } else {
                change_passthrough(engine, backend, false, now)
            }
        }
        InputCommand::KeyboardCapture { generation, token } => {
            let accepted = engine.keyboard_capture(generation, token);
            if token == 0 {
                Ok(())
            } else if accepted {
                refresh_passthrough(engine, backend, now).map(|()| {
                    engine.event(InputEvent::KeyboardCaptureReady { generation, token });
                })
            } else {
                engine.event(InputEvent::KeyboardPadReset { generation, token });
                Ok(())
            }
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
    let result = result.and_then(|()| {
        if engine.passthrough_active && !engine.wants_passthrough() {
            refresh_passthrough(engine, backend, now)?;
        }
        drain(engine, backend, events)
    });
    if let Err(message) = result {
        fault(engine, backend, events, message);
    }
}

fn change_passthrough(
    engine: &mut Engine,
    backend: &mut impl Backend,
    enabled: bool,
    now: Instant,
) -> Result<(), String> {
    engine.passthrough_active = false;
    let physical = backend.passthrough(enabled)?;
    engine.passthrough_active = enabled;
    for event in physical {
        engine.physical(event, now);
    }
    Ok(())
}

fn refresh_passthrough(
    engine: &mut Engine,
    backend: &mut impl Backend,
    now: Instant,
) -> Result<(), String> {
    let wanted = engine.wants_passthrough();
    if wanted == engine.passthrough_active {
        return Ok(());
    }
    if wanted {
        return change_passthrough(engine, backend, true, now);
    }
    reclaim_controller(engine, backend, now).map(|_| ())
}

fn reclaim_controller(
    engine: &mut Engine,
    backend: &mut impl Backend,
    now: Instant,
) -> Result<Option<u64>, String> {
    engine.passthrough_active = false;
    let mut reclaimed = None;
    for event in backend.reclaim_controller()? {
        if let PhysicalEvent::Resync { device, .. } = event {
            reclaimed = Some(device);
        }
        engine.physical(event, now);
    }
    Ok(reclaimed)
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
            Effect::KeyboardOutput { key, pressed } if result.is_ok() => {
                result = backend.keyboard_output(key, pressed);
                wrote = true;
            }
            Effect::Output(_) | Effect::KeyboardOutput { .. } => (),
        }
    }
    if wrote && result.is_ok() {
        result = backend.flush();
    }
    if result.is_ok()
        && outgoing.iter().any(|event| {
            matches!(
                event,
                InputEvent::Navigate { pressed: true, .. }
                    | InputEvent::KeyboardPad { pressed: true, .. }
                    | InputEvent::KeyboardCaptureReady { .. }
                    | InputEvent::BottomEditorKey { .. }
                    | InputEvent::System { .. }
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
                    | InputEvent::KeyboardPad { pressed: false, .. }
                    | InputEvent::KeyboardPadReset { .. }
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
    // These actions may have been queued before a failed native reclaim or focus check.
    engine.effects.retain(|effect| match effect {
        Effect::Event(event) => !matches!(
            event,
            InputEvent::Navigate { pressed: true, .. }
                | InputEvent::KeyboardPad { pressed: true, .. }
                | InputEvent::KeyboardCaptureReady { .. }
                | InputEvent::BottomEditorKey { .. }
                | InputEvent::System { .. }
                | InputEvent::Stopped { .. }
                | InputEvent::FocusReady { .. }
        ),
        Effect::Output(OutputEvent::Button(_, false)) => true,
        Effect::Output(OutputEvent::Axis(_, center)) => *center == 0.0,
        Effect::Output(_) => false,
        Effect::KeyboardOutput { pressed, .. } => !pressed,
    });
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
        reject_verify: bool,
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

        fn verify_focus(&self) -> Result<(), String> {
            if self.reject_verify {
                Err("focus changed after prepare".into())
            } else {
                Ok(())
            }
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
        engine
            .confirm_focus(7, Target::Game { window: 46 }, Preset::desktop(), None)
            .unwrap();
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
        handle(
            &mut engine,
            &mut backend,
            &send,
            InputCommand::TouchKey {
                generation: 7,
                key: Key::A,
                ctrl: false,
                alt: false,
                shift: false,
            },
            now,
        );
        assert_eq!(
            backend.sent,
            [
                OutputEvent::Button(OutputButton::Key(Key::A), true),
                OutputEvent::Button(OutputButton::Key(Key::A), false),
            ]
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
            InputEvent::Stopped { .. }
                | InputEvent::FocusReady { .. }
                | InputEvent::KeyboardCaptureReady { .. }
        )));
    }

    #[test]
    fn atomic_capture_failure_keeps_the_game_route_closed() {
        let now = Instant::now();
        for (token, awake, reject_prepare, reject_verify, diagnostic) in [
            (
                0,
                true,
                false,
                false,
                "keyboard capture is unavailable for the confirmed target",
            ),
            (
                18,
                false,
                false,
                false,
                "keyboard capture is unavailable for the confirmed target",
            ),
            (18, true, true, false, "prepare failed"),
            (18, true, false, true, "focus changed after prepare"),
        ] {
            let (send, events) = mpsc::channel();
            let mut engine = Engine::default();
            let mut backend = FailingOutput {
                reject_prepare,
                reject_verify,
                ..Default::default()
            };
            assert!(engine.begin_focus(7));
            engine.configure(InputCommand::SetMainAwake(awake), now);
            handle(
                &mut engine,
                &mut backend,
                &send,
                InputCommand::ConfirmFocus {
                    generation: 7,
                    target: Target::Game { window: 46 },
                    preset: Preset::native(),
                    keyboard_capture: Some(token),
                },
                now,
            );
            let observed: Vec<_> = events.try_iter().collect();
            assert_eq!(engine.target, Target::Disabled);
            assert!(!engine.pending && !engine.keyboard_captured());
            assert_eq!(backend.fences, 1);
            assert!(observed.contains(&InputEvent::OutputLost { generation: 7 }));
            assert!(observed.contains(&InputEvent::Error {
                message: diagnostic.into()
            }));
            if token != 0 {
                assert!(observed.contains(&InputEvent::KeyboardPadReset {
                    generation: 7,
                    token
                }));
            }
            assert!(!observed.iter().any(|event| matches!(
                event,
                InputEvent::FocusReady { .. } | InputEvent::KeyboardCaptureReady { .. }
            )));
            handle(
                &mut engine,
                &mut backend,
                &send,
                InputCommand::SetMainAwake(true),
                now,
            );
            handle(
                &mut engine,
                &mut backend,
                &send,
                InputCommand::PassThrough {
                    generation: 7,
                    enabled: true,
                },
                now,
            );
            assert!(backend.passthrough.iter().all(|enabled| !enabled));
        }
    }

    #[test]
    fn atomic_capture_handoff_routes_fresh_buttons_and_gates_held_controls() {
        let now = Instant::now();
        let device = 1;
        let game = Target::Game { window: 46 };
        let pad = |button, pressed| PhysicalEvent::Button {
            device,
            button,
            pressed,
        };
        let stick = |normalized| PhysicalEvent::Axis {
            device,
            axis: Axis::LeftX,
            raw: 0,
            normalized,
        };
        let capture_event = |action, pressed| InputEvent::KeyboardPad {
            generation: 2,
            token: 18,
            action,
            pressed,
        };
        for preset in [Preset::desktop(), Preset::native()] {
            let native = preset.mode == OutputMode::Native;
            let (send, events) = mpsc::channel();
            let mut engine = Engine::default();
            let mut backend = FailingOutput::default();
            assert!(engine.begin_focus(1));
            engine
                .confirm_focus(1, Target::Ui { window: 47 }, Preset::desktop(), None)
                .unwrap();
            engine.physical(
                PhysicalEvent::Connect {
                    info: DeviceInfo {
                        id: device,
                        name: "Xbox".into(),
                        path: "inputplumber:xb360".into(),
                        buttons: vec![],
                        axes: vec![],
                    },
                    held: vec![],
                    axes: [0.0; 6],
                },
                now,
            );
            engine.physical(pad(Button::South, true), now);
            engine.physical(stick(1.0), now);
            drain(&mut engine, &mut backend, &send).unwrap();
            let _ = events.try_iter().count();

            handle(
                &mut engine,
                &mut backend,
                &send,
                InputCommand::BeginFocus { generation: 2 },
                now,
            );
            assert!(events
                .try_iter()
                .any(|event| event == InputEvent::Stopped { generation: 2 }));
            engine.physical(pad(Button::East, true), now);
            handle(
                &mut engine,
                &mut backend,
                &send,
                InputCommand::ConfirmFocus {
                    generation: 2,
                    target: game,
                    preset,
                    keyboard_capture: Some(18),
                },
                now,
            );
            assert_eq!(
                events.try_iter().collect::<Vec<_>>(),
                [
                    InputEvent::KeyboardCaptureReady {
                        generation: 2,
                        token: 18
                    },
                    InputEvent::FocusReady { generation: 2 },
                ]
            );
            handle(
                &mut engine,
                &mut backend,
                &send,
                InputCommand::PassThrough {
                    generation: 2,
                    enabled: true,
                },
                now,
            );
            assert!(backend.passthrough.iter().all(|enabled| !enabled));
            handle(
                &mut engine,
                &mut backend,
                &send,
                InputCommand::KeyboardCapture {
                    generation: 1,
                    token: 0,
                },
                now,
            );
            engine.physical(stick(0.9), now);
            engine.physical(pad(Button::South, false), now);
            engine.physical(pad(Button::East, false), now);
            engine.physical(pad(Button::South, true), now);
            engine.physical(stick(0.0), now);
            engine.physical(stick(1.0), now);
            drain(&mut engine, &mut backend, &send).unwrap();
            assert_eq!(
                events.try_iter().collect::<Vec<_>>(),
                [
                    capture_event(Navigation::Confirm, true),
                    capture_event(Navigation::Right, true),
                ]
            );
            assert!(backend.sent.is_empty());

            handle(
                &mut engine,
                &mut backend,
                &send,
                InputCommand::KeyboardCapture {
                    generation: 2,
                    token: 0,
                },
                now,
            );
            refresh_passthrough(&mut engine, &mut backend, now).unwrap();
            assert!(backend.passthrough.iter().all(|enabled| !enabled));
            assert_eq!(
                events.try_iter().collect::<Vec<_>>(),
                [
                    capture_event(Navigation::Right, false),
                    capture_event(Navigation::Confirm, false),
                ]
            );
            engine.physical(stick(0.9), now);
            engine.tick_game_output(now + Duration::from_millis(10));
            engine.physical(pad(Button::South, false), now);
            drain(&mut engine, &mut backend, &send).unwrap();
            assert!(backend.sent.is_empty());
            engine.physical(stick(0.0), now);
            refresh_passthrough(&mut engine, &mut backend, now).unwrap();
            assert_eq!(backend.passthrough.last(), Some(&native));
            if !native {
                engine.physical(pad(Button::South, true), now);
                drain(&mut engine, &mut backend, &send).unwrap();
                assert_eq!(
                    backend.sent,
                    [OutputEvent::Button(OutputButton::Key(Key::Enter), true)]
                );
            }
        }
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
                keyboard_capture: None,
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
        engine
            .confirm_focus(8, Target::Game { window: 46 }, Preset::desktop(), None)
            .unwrap();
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
        engine
            .confirm_focus(7, Target::Game { window: 46 }, Preset::desktop(), None)
            .unwrap();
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

    #[test]
    fn failed_native_reclaim_fences_capture_and_never_delivers_its_queued_actions() {
        let now = Instant::now();
        let (send, events) = mpsc::channel();
        let mut engine = Engine::default();
        let mut backend = FailingOutput::default();
        assert!(engine.begin_focus(7));
        engine
            .confirm_focus(7, Target::Game { window: 46 }, Preset::native(), None)
            .unwrap();
        handle(
            &mut engine,
            &mut backend,
            &send,
            InputCommand::PassThrough {
                generation: 7,
                enabled: true,
            },
            now,
        );
        let _ = events.try_iter().count();
        backend.reject_next_revoke = true;
        handle(
            &mut engine,
            &mut backend,
            &send,
            InputCommand::KeyboardCapture {
                generation: 7,
                token: 14,
            },
            now,
        );
        let observed: Vec<_> = events.try_iter().collect();
        assert!(observed.contains(&InputEvent::OutputLost { generation: 7 }));
        assert!(observed.contains(&InputEvent::KeyboardPadReset {
            generation: 7,
            token: 14
        }));
        assert!(observed.contains(&InputEvent::Error {
            message: "Xbox regrab failed".into()
        }));
        assert!(!observed
            .iter()
            .any(|event| matches!(event, InputEvent::KeyboardCaptureReady { .. })));
        assert_eq!(engine.target, Target::Disabled);
        assert!(!engine.passthrough_requested);
        assert!(!engine.keyboard_captured());
    }
}

#[cfg(test)]
mod controller_tests {
    use super::*;
    use std::collections::BTreeSet;

    struct NativeLease {
        physical: Receiver<Vec<PhysicalEvent>>,
        ownership: Sender<bool>,
        game: Sender<OutputEvent>,
        game_held: BTreeSet<Button>,
        game_axes: [f32; 6],
        released: bool,
    }

    impl Backend for NativeLease {
        fn poll(&mut self, _: Instant) -> Vec<Result<PhysicalEvent, String>> {
            let Ok(batch) = self.physical.try_recv() else {
                return vec![];
            };
            // Exercise the worker's batch boundary by returning raw copies for
            // the batch containing the modifier, even though Linux drops them.
            let mirror = batch
                .iter()
                .any(|event| matches!(event, PhysicalEvent::Button { device: 1, .. }));
            batch
                .into_iter()
                .filter_map(|event| {
                    if self.released {
                        match event {
                            PhysicalEvent::Button {
                                device: 2,
                                button,
                                pressed,
                            } => {
                                if pressed {
                                    self.game_held.insert(button);
                                } else {
                                    self.game_held.remove(&button);
                                }
                                self.game
                                    .send(OutputEvent::Button(
                                        OutputButton::Gamepad(button),
                                        pressed,
                                    ))
                                    .unwrap();
                                return mirror.then_some(Ok(event));
                            }
                            PhysicalEvent::Axis {
                                device: 2,
                                axis,
                                normalized,
                                ..
                            } => {
                                self.game_axes[axis.index()] = normalized;
                                self.game.send(OutputEvent::Axis(axis, normalized)).unwrap();
                                return mirror.then_some(Ok(event));
                            }
                            _ => (),
                        }
                    }
                    Some(Ok(event))
                })
                .collect()
        }

        fn prepare(&mut self, _: Target, _: OutputMode) -> Result<(), String> {
            Ok(())
        }

        fn output(&mut self, event: OutputEvent) -> Result<(), String> {
            panic!("unexpected output {event:?} during test");
        }

        fn passthrough(&mut self, enabled: bool) -> Result<Vec<PhysicalEvent>, String> {
            let old = std::mem::replace(&mut self.released, enabled);
            if old != enabled {
                self.ownership.send(enabled).unwrap();
            }
            Ok(if old && !enabled {
                for button in std::mem::take(&mut self.game_held) {
                    self.game
                        .send(OutputEvent::Button(OutputButton::Gamepad(button), false))
                        .unwrap();
                }
                for &axis in Axis::ALL {
                    if std::mem::take(&mut self.game_axes[axis.index()]) != 0.0 {
                        self.game.send(OutputEvent::Axis(axis, 0.0)).unwrap();
                    }
                }
                vec![PhysicalEvent::Resync {
                    device: 2,
                    held: vec![],
                    axes: [0.; 6],
                }]
            } else {
                vec![]
            })
        }
    }

    #[test]
    fn native_worker_reclaims_before_the_shortcut_and_restores_only_after_neutral() {
        let (physical, physical_rx) = mpsc::channel();
        let (ownership_tx, ownership) = mpsc::channel();
        let (game_tx, game) = mpsc::channel();
        let worker = start(NativeLease {
            physical: physical_rx,
            ownership: ownership_tx,
            game: game_tx,
            game_held: BTreeSet::new(),
            game_axes: [0.; 6],
            released: false,
        })
        .unwrap();
        let deadline = Duration::from_secs(2);
        let poll_budget = Duration::from_millis(100);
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
        physical
            .send(
                vec![(1, "keyboard"), (2, "xb360")]
                    .into_iter()
                    .map(|(id, name)| PhysicalEvent::Connect {
                        info: DeviceInfo {
                            id,
                            name: name.into(),
                            path: format!("inputplumber:{name}"),
                            buttons: vec![],
                            axes: vec![],
                        },
                        held: vec![],
                        axes: [0.; 6],
                    })
                    .collect(),
            )
            .unwrap();
        worker
            .send(InputCommand::BeginFocus { generation: 7 })
            .unwrap();
        wait(InputEvent::Stopped { generation: 7 });
        worker
            .send(InputCommand::ConfirmFocus {
                generation: 7,
                target: Target::Game { window: 46 },
                preset: Preset::native(),
                keyboard_capture: None,
            })
            .unwrap();
        wait(InputEvent::FocusReady { generation: 7 });
        worker
            .send(InputCommand::PassThrough {
                generation: 7,
                enabled: true,
            })
            .unwrap();
        assert!(ownership.recv_timeout(deadline).unwrap());

        let pad = |device, button, pressed| PhysicalEvent::Button {
            device,
            button,
            pressed,
        };
        let game_pad =
            |button, pressed| OutputEvent::Button(OutputButton::Gamepad(button), pressed);
        let axis = |axis, normalized| PhysicalEvent::Axis {
            device: 2,
            axis,
            raw: 32767,
            normalized,
        };
        let toggle = InputEvent::System {
            generation: 7,
            action: SystemAction::ToggleKeyboard,
        };
        // An Xbox edge copied to this fd before the reclaim already belongs to the game.
        physical
            .send(vec![
                pad(1, Button::BackLeft, true),
                pad(2, Button::Up, true),
                pad(2, Button::Up, false),
            ])
            .unwrap();
        assert!(!ownership.recv_timeout(poll_budget).unwrap());
        assert_eq!(
            game.recv_timeout(deadline).unwrap(),
            game_pad(Button::Up, true)
        );
        assert_eq!(
            game.recv_timeout(deadline).unwrap(),
            game_pad(Button::Up, false)
        );
        assert!(worker.events.try_iter().all(|event| event != toggle));
        physical
            .send(vec![pad(1, Button::BackLeft, false)])
            .unwrap();
        assert!(ownership.recv_timeout(poll_budget).unwrap());

        // Reclaim a controller with native A, hat, LT and stick held. The
        // synthetic releases set kernel state to neutral and real repeats of
        // those releases can be coalesced. Resume without relying on them.
        physical
            .send(vec![
                pad(2, Button::South, true),
                pad(2, Button::Left, true),
                axis(Axis::LeftTrigger, 1.),
                axis(Axis::LeftX, 0.7),
            ])
            .unwrap();
        for expected in [
            game_pad(Button::South, true),
            game_pad(Button::Left, true),
            OutputEvent::Axis(Axis::LeftTrigger, 1.),
            OutputEvent::Axis(Axis::LeftX, 0.7),
        ] {
            assert_eq!(game.recv_timeout(deadline).unwrap(), expected);
        }
        physical.send(vec![pad(1, Button::BackLeft, true)]).unwrap();
        assert!(!ownership.recv_timeout(poll_budget).unwrap());
        for expected in [
            game_pad(Button::South, false),
            game_pad(Button::Left, false),
            OutputEvent::Axis(Axis::LeftX, 0.),
            OutputEvent::Axis(Axis::LeftTrigger, 0.),
        ] {
            assert_eq!(game.recv_timeout(deadline).unwrap(), expected);
        }
        physical
            .send(vec![pad(1, Button::BackLeft, false)])
            .unwrap();
        assert!(ownership.recv_timeout(poll_budget).unwrap());
        physical
            .send(vec![
                pad(2, Button::North, true),
                pad(2, Button::North, false),
            ])
            .unwrap();
        assert_eq!(
            game.recv_timeout(deadline).unwrap(),
            game_pad(Button::North, true)
        );
        assert_eq!(
            game.recv_timeout(deadline).unwrap(),
            game_pad(Button::North, false)
        );

        physical.send(vec![pad(1, Button::BackLeft, true)]).unwrap();
        assert!(!ownership.recv_timeout(poll_budget).unwrap());
        physical
            .send(vec![
                pad(2, Button::Up, true),
                pad(1, Button::BackLeft, false),
                pad(2, Button::Up, false),
            ])
            .unwrap();
        wait(toggle.clone());
        assert!(ownership.recv_timeout(Duration::from_millis(30)).is_err());
        worker
            .send(InputCommand::KeyboardCapture {
                generation: 7,
                token: 12,
            })
            .unwrap();
        wait(InputEvent::KeyboardCaptureReady {
            generation: 7,
            token: 12,
        });
        physical
            .send(vec![pad(2, Button::LeftTrigger, true)])
            .unwrap();
        let lt = |pressed| InputEvent::KeyboardPad {
            generation: 7,
            token: 12,
            action: Navigation::Top,
            pressed,
        };
        wait(lt(true));
        assert!(game.try_recv().is_err());
        physical
            .send(vec![
                pad(1, Button::BackLeft, true),
                pad(2, Button::Up, true),
            ])
            .unwrap();
        wait(toggle);
        worker
            .send(InputCommand::KeyboardCapture {
                generation: 7,
                token: 0,
            })
            .unwrap();
        wait(lt(false));
        physical
            .send(vec![
                pad(1, Button::BackLeft, false),
                pad(2, Button::Up, false),
            ])
            .unwrap();
        assert!(ownership.recv_timeout(Duration::from_millis(30)).is_err());
        physical
            .send(vec![pad(2, Button::LeftTrigger, false)])
            .unwrap();
        assert!(ownership.recv_timeout(poll_budget).unwrap());
        physical.send(vec![pad(2, Button::South, true)]).unwrap();
        assert_eq!(
            game.recv_timeout(deadline).unwrap(),
            game_pad(Button::South, true)
        );
        worker.send(InputCommand::Shutdown).unwrap();
        worker.thread.join().unwrap();
    }
}
