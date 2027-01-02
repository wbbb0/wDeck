use crate::{
    engine::{Effect, Engine},
    *,
};
use std::{
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[cfg(test)]
mod gamepad_tests;
#[cfg(all(test, target_os = "linux"))]
mod x11_tests;

pub struct InputWorker {
    pub commands: InputCommands,
    pub events: Receiver<InputEvent>,
    pub thread: JoinHandle<()>,
}

/// Command channel that also wakes the Linux input descriptor wait.
#[derive(Clone)]
pub struct InputCommands {
    remote: remote::Control,
    channel: Sender<InputCommand>,
    stopping: Arc<AtomicBool>,
    #[cfg(target_os = "linux")]
    wake: Arc<crate::wake::Wake>,
}

impl InputCommands {
    pub fn remote(&self) -> remote::Control {
        self.remote.clone()
    }
    #[allow(
        clippy::result_large_err,
        reason = "returns the original unsent command"
    )]
    pub fn send(&self, command: InputCommand) -> Result<(), mpsc::SendError<InputCommand>> {
        let shutdown = matches!(command, InputCommand::Shutdown);
        self.channel.send(command)?;
        if shutdown {
            // An exit is a cancellation barrier, not another queued route.
            self.stopping.store(true, Ordering::Release);
        }
        #[cfg(target_os = "linux")]
        self.wake.notify();
        Ok(())
    }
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
        let keys = options.system_keys;
        start_with_keys(crate::linux::LinuxBackend::new(options)?, keys)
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
    spawn_simulated_with_keys(SystemKeys::Generic)
}

pub fn spawn_simulated_with_keys(
    keys: SystemKeys,
) -> io::Result<(InputWorker, Sender<PhysicalEvent>, Receiver<OutputEvent>)> {
    let (physical_tx, physical_rx) = mpsc::channel();
    let (output_tx, output_rx) = mpsc::channel();
    let worker = start_with_keys(
        FakeBackend {
            physical: physical_rx,
            output: output_tx,
        },
        keys,
    )?;
    Ok((worker, physical_tx, output_rx))
}

pub(crate) type Batch = Vec<Result<PhysicalEvent, String>>;

// Retain at most one simulated poll's worth of scratch space between reads.
// This is a storage limit only. Never shorten a live batch or pending report.
const RETAINED_EVENTS: usize = 512;

fn release_peak<T>(buffer: &mut Vec<T>) {
    debug_assert!(buffer.is_empty());
    if buffer.capacity() > RETAINED_EVENTS {
        *buffer = Vec::new();
    }
}

pub(crate) trait Backend: Send + 'static {
    fn seat_active(&self) -> bool {
        true
    }
    fn seat_authorized(&self) -> bool {
        true
    }
    fn active_seat_sequence(&self) -> Option<u64> {
        None
    }
    fn seat_activity(&mut self) -> Option<crate::SeatActivity> {
        None
    }
    fn seat_revoked(&mut self, _now: Instant) -> bool {
        false
    }
    fn detach_seat(&mut self) {}
    fn released_seat(&mut self, _clean: bool) {}
    #[cfg(target_os = "linux")]
    fn set_wake(&mut self, _wake: Arc<crate::wake::Wake>) {}
    #[cfg(target_os = "linux")]
    fn wait_for_input(&mut self, _wake: &crate::wake::Wake, _interval: Duration) -> bool {
        false
    }
    fn open_gamepad(&mut self, _pad: Arc<Gamepad>) -> Result<(), OutputLoss> {
        Err("private Xbox routing is unavailable".into())
    }
    fn close_gamepad(&mut self) -> Result<(), OutputLoss> {
        Ok(())
    }
    fn gamepad_quiet(&self) -> bool {
        true
    }
    /// A route revision may deliberately preserve an active foreground pad.
    fn gamepad_settled(&self) -> bool {
        self.gamepad_quiet()
    }
    fn gamepad_off_center(&self) -> bool {
        false
    }
    fn managed_sources(&self) -> Option<[u64; 2]> {
        None
    }
    fn update_gamepad(
        &mut self,
        _wanted: bool,
        _released: bool,
        _now: Instant,
    ) -> Result<Option<bool>, OutputLoss> {
        Ok(Some(false))
    }
    fn native_control(
        &mut self,
        _device: u64,
        _kind: u16,
        _code: u16,
        _value: i32,
    ) -> Result<(), OutputLoss> {
        Ok(())
    }
    fn recovered_axes(&self) -> Option<[i32; 6]> {
        None
    }
    fn keyboard_read_before(&self) -> Option<(u64, Duration)> {
        None
    }
    fn retire_reports(&mut self) {}
    fn idle_tracking(&mut self, _enabled: bool) {}
    fn remote_tracking(&mut self, _enabled: bool) {}
    fn remote_observation(&self) -> remote::Observation {
        remote::Observation::default()
    }
    fn remote_drained(&mut self) -> bool {
        true
    }
    fn remote_plan(&mut self, _text: &str) -> Result<Option<Vec<remote::Step>>, OutputLoss> {
        Ok(None)
    }
    fn remote_point(
        &mut self,
        _button: MouseButton,
        _valid: &dyn Fn() -> bool,
    ) -> Result<Option<(i16, i16)>, OutputLoss> {
        Ok(None)
    }
    fn remote_write(
        &mut self,
        _step: remote::Step,
        _valid: &dyn Fn() -> bool,
    ) -> Result<bool, OutputLoss> {
        Ok(false)
    }

    /// Append to an empty worker-owned batch. Partial reports stay in the backend.
    fn poll(&mut self, now: Instant, modifier: Option<Button>, batch: &mut Batch);
    fn prepare(&mut self, target: Target, mode: OutputMode) -> Result<(), OutputLoss>;
    fn output(&mut self, event: OutputEvent) -> Result<(), OutputLoss>;
    fn keyboard_output(&mut self, key: Key, pressed: bool) -> Result<(), OutputLoss> {
        self.output(OutputEvent::Button(OutputButton::Key(key), pressed))
    }
    fn flush(&mut self) -> Result<(), OutputLoss> {
        Ok(())
    }
    fn verify_focus(&self) -> Result<(), OutputLoss> {
        Ok(())
    }
    fn check_output_seat(&mut self) -> Result<(), OutputLoss> {
        Ok(())
    }
    fn begin_output_batch(&self) {}
    fn output_ready(&self) -> Result<(), OutputLoss> {
        Ok(())
    }
    // Linux remembers the actual injected codes, including uncertain presses.
    fn fence_owns_releases(&self) -> bool {
        false
    }
    fn fence(&mut self) -> Result<(), OutputLoss> {
        Ok(())
    }
    fn take_output_fault(&mut self) -> Option<OutputLoss> {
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
    fn remote_point(
        &mut self,
        _button: MouseButton,
        valid: &dyn Fn() -> bool,
    ) -> Result<Option<(i16, i16)>, OutputLoss> {
        Ok(valid().then_some((0, 0)))
    }
    fn remote_observation(&self) -> remote::Observation {
        remote::Observation {
            trusted: true,
            ..Default::default()
        }
    }
    fn remote_plan(&mut self, text: &str) -> Result<Option<Vec<remote::Step>>, OutputLoss> {
        Ok(text
            .bytes()
            .map(|symbol| {
                symbol
                    .is_ascii_alphabetic()
                    .then_some(remote::Step::Character {
                        code: symbol.to_ascii_lowercase(),
                        shift: symbol.is_ascii_uppercase().then_some(1),
                        symbol,
                    })
            })
            .collect())
    }
    fn remote_write(
        &mut self,
        step: remote::Step,
        valid: &dyn Fn() -> bool,
    ) -> Result<bool, OutputLoss> {
        use remote::Step::*;
        if !valid() {
            return Ok(false);
        }
        match step {
            Move(x, y) => self.output(OutputEvent::Move(x, y))?,
            Scroll(x, y) => self.output(OutputEvent::Scroll(x, y))?,
            Mouse(b, down) => self.output(OutputEvent::Button(OutputButton::Mouse(b), down))?,
            Click(b) => {
                for down in [true, false] {
                    self.output(OutputEvent::Button(OutputButton::Mouse(b), down))?;
                }
            }
            Character { code, shift, .. } => {
                let k = Key::ALL[Key::A as usize + usize::from(code - b'a')];
                if shift.is_some() {
                    self.keyboard_output(Key::Shift, true)?;
                }
                self.keyboard_output(k, true)?;
                self.keyboard_output(k, false)?;
                if shift.is_some() {
                    self.keyboard_output(Key::Shift, false)?;
                }
            }
        }
        Ok(true)
    }

    fn poll(&mut self, _: Instant, _: Option<Button>, batch: &mut Batch) {
        batch.extend(self.physical.try_iter().take(512).map(Ok));
    }
    fn prepare(&mut self, _: Target, _: OutputMode) -> Result<(), OutputLoss> {
        Ok(())
    }
    fn output(&mut self, event: OutputEvent) -> Result<(), OutputLoss> {
        self.output
            .send(event)
            .map_err(|error| error.to_string().into())
    }
}

#[cfg(test)]
pub(crate) fn start(backend: impl Backend) -> io::Result<InputWorker> {
    start_with_keys(backend, SystemKeys::Generic)
}

fn start_with_keys(mut backend: impl Backend, keys: SystemKeys) -> io::Result<InputWorker> {
    let (channel, command_rx) = mpsc::channel();
    let stopping = Arc::new(AtomicBool::new(false));
    #[cfg(target_os = "linux")]
    let wake = Arc::new(crate::wake::Wake::new()?);
    #[cfg(target_os = "linux")]
    backend.set_wake(wake.clone());
    let commands = InputCommands {
        remote: remote::Control::new(
            #[cfg(target_os = "linux")]
            wake.clone(),
        ),
        channel,
        stopping: stopping.clone(),
        #[cfg(target_os = "linux")]
        wake: wake.clone(),
    };
    let remote = commands.remote();
    let (event_tx, events) = mpsc::channel();
    let thread = thread::Builder::new()
        .name("wdeck-input".into())
        .spawn(move || {
            let mut engine = Engine::default();
            engine.keys = keys;
            let mut next_command = None;
            let mut mapped_frame = Vec::new();
            let mut batch = Batch::new();
            let mut next_keyboard_focus_check = Instant::now();
            'input: while !stopping.load(Ordering::Acquire) {
                #[cfg(target_os = "linux")]
                wake.clear();
                let now = Instant::now();
                backend.begin_output_batch();
                refresh_seat(&mut engine, &mut backend, &event_tx, now);
                engine.remote_toggle(&remote, &mut backend, now);
                let mut command_count = 0;
                for _ in 0..128 {
                    if stopping.load(Ordering::Acquire) {
                        break 'input;
                    }
                    let command = match next_command
                        .take()
                        .map_or_else(|| command_rx.try_recv(), Ok)
                    {
                        Ok(InputCommand::Shutdown) | Err(mpsc::TryRecvError::Disconnected) => {
                            break 'input;
                        }
                        Err(mpsc::TryRecvError::Empty) => break,
                        Ok(command) => command,
                    };
                    refresh_seat(&mut engine, &mut backend, &event_tx, now);
                    engine.remote_command(&remote, &command, now);
                    handle(&mut engine, &mut backend, &event_tx, command, now);
                    command_count += 1;
                }
                if stopping.load(Ordering::Acquire) {
                    break;
                }
                backend.begin_output_batch();
                let read_started = Instant::now();
                backend.poll(read_started, engine.modifier(), &mut batch);
                // A device edge can arrive during poll. Validate against the
                // end of this read, never against the preceding wakeup.
                let now = Instant::now();
                if refresh_seat(&mut engine, &mut backend, &event_tx, now) {
                    // Discard the entire old batch, including partial mapped reports.
                    batch.clear();
                    mapped_frame.clear();
                    continue;
                }
                if engine.remote_active() {
                    engine.remote_physical(&remote, &batch, backend.remote_observation(), now);
                    if !engine.effects.is_empty() {
                        if let Err(reason) = drain(&mut engine, &mut backend, &event_tx) {
                            fault(&mut engine, &mut backend, &event_tx, reason);
                        }
                    }
                }
                let full_read = batch.len() >= RETAINED_EVENTS;
                let mut output_fault = backend.take_output_fault();
                if output_fault.is_some() {
                    engine.close_gate();
                    // Revoke before considering any other events from this poll.
                    engine.private_route.wanted = false;
                    if let Err(cleanup) = backend.close_gamepad() {
                        output_fault = Some(cleanup);
                    }
                }
                let mut retired = std::collections::BTreeSet::new();
                let mut lost_pair = None;
                for event in &batch {
                    let device = match event {
                        Ok(PhysicalEvent::Disconnect { device }) => {
                            retired.insert(*device);
                            *device
                        }
                        Ok(PhysicalEvent::Resynchronized { device, .. }) => *device,
                        _ => continue,
                    };
                    if engine.managed_controller(device) {
                        lost_pair = Some(device);
                    }
                }
                if let Some(device) = lost_pair {
                    // The backend verified both sources and the window after
                    // the snapshot. Never carry it across a queued handoff.
                    let route = &engine.private_route;
                    let axes = backend.recovered_axes().filter(|_| {
                        output_fault.is_none()
                            && backend.seat_active()
                            && engine.focus_seat_sequence == backend.active_seat_sequence()
                            && route.generation == engine.generation
                            && route.request.is_some()
                            && route.forwarding()
                            && !stopping.load(Ordering::Acquire)
                            && match command_rx.try_recv() {
                                Ok(command) => {
                                    next_command = Some(command);
                                    false
                                }
                                Err(mpsc::TryRecvError::Empty) => true,
                                Err(mpsc::TryRecvError::Disconnected) => false,
                            }
                    });
                    if engine.recover_managed_pair(device, &mut batch, axes)
                        && engine.private_route.wanted
                        && output_fault.is_none()
                    {
                        // Suspend before the first recovered raw level. Only
                        // the end of the batch may authorize a fresh start.
                        engine.set_mapped_active(false);
                        if let Err(error) = backend.update_gamepad(false, false, now) {
                            engine.close_gate();
                            output_fault = Some(error);
                        }
                    }
                }
                for &device in &retired {
                    engine.physical(PhysicalEvent::Disconnect { device }, now);
                }
                if engine.private_route.wanted && !backend.gamepad_quiet() {
                    // A shortcut can be waiting for asynchronous rumble cleanup.
                    // Its capture timeout starts after the request can be delivered.
                    engine.hold_keyboard_request(now);
                }
                engine.tick_timeouts(now);
                let mut frame_device = None;
                // A fault closes the gate immediately, but the backend has
                // already consumed this batch. Keep reconciling physical levels
                // so the next route cannot wait for a release we threw away.
                for event in batch.drain(..) {
                    // A large burst can span a login transition. Each mapped
                    // report is atomic. Raw levels only update the rearm gate.
                    if matches!(event, Ok(PhysicalEvent::MappedFrameEnd { .. }))
                        && refresh_seat(&mut engine, &mut backend, &event_tx, now)
                    {
                        mapped_frame.clear();
                        continue 'input;
                    }
                    match event {
                        Ok(PhysicalEvent::Disconnect { .. }) => (),
                        Ok(PhysicalEvent::Connect { ref info, .. })
                            if retired.contains(&info.id) => {}
                        Ok(
                            PhysicalEvent::Timed { device, .. }
                            | PhysicalEvent::Buffered { device, .. }
                            | PhysicalEvent::QuickEdge { device, .. }
                            | PhysicalEvent::Button { device, .. }
                            | PhysicalEvent::Axis { device, .. }
                            | PhysicalEvent::NativeControl { device, .. }
                            | PhysicalEvent::MappedFrameStart { device }
                            | PhysicalEvent::MappedFrameEnd { device },
                        ) if retired.contains(&device) => (),
                        Ok(PhysicalEvent::MappedFrameStart { device }) => {
                            mapped_frame.clear();
                            frame_device = Some(device);
                            continue;
                        }
                        Ok(PhysicalEvent::MappedFrameEnd { device }) => {
                            if frame_device.take() != Some(device) {
                                engine.close_gate();
                                output_fault.get_or_insert_with(|| {
                                    OutputLoss::Device("invalid mapped input frame".into())
                                });
                                continue;
                            }
                            engine.mapped_frame(device, &mut mapped_frame, now);
                            if output_fault.is_none() {
                                if let Err(error) =
                                    sync_gamepad(&mut engine, &mut backend, now, false)
                                        .and_then(|()| drain(&mut engine, &mut backend, &event_tx))
                                {
                                    engine.close_gate();
                                    output_fault = Some(error);
                                }
                            }
                            continue;
                        }
                        Ok(
                            event @ (PhysicalEvent::Timed { .. }
                            | PhysicalEvent::Buffered { .. }
                            | PhysicalEvent::QuickEdge { .. }
                            | PhysicalEvent::Button { .. }
                            | PhysicalEvent::Axis { .. }),
                        ) if frame_device.is_some() => {
                            mapped_frame.push(event);
                            continue;
                        }
                        Ok(PhysicalEvent::NativeControl {
                            device,
                            kind,
                            code,
                            value,
                        }) => {
                            if engine.private_route.wanted && output_fault.is_none() {
                                if let Err(error) =
                                    backend.native_control(device, kind, code, value)
                                {
                                    engine.close_gate();
                                    output_fault = Some(error);
                                }
                            }
                            if frame_device.is_some() {
                                continue;
                            }
                        }
                        Ok(event) => engine.physical(event, now),
                        Err(message) => engine.event(InputEvent::Error {
                            kind: InputErrorKind::Device,
                            message,
                        }),
                    }
                    if output_fault.is_none() && engine.private_route.wanted {
                        if let Err(error) = sync_gamepad(&mut engine, &mut backend, now, false) {
                            engine.close_gate();
                            output_fault = Some(error);
                        }
                    }
                }
                release_peak(&mut batch);
                mapped_frame.clear();
                release_peak(&mut mapped_frame);
                if refresh_seat(&mut engine, &mut backend, &event_tx, now) {
                    continue;
                }
                if let Some((id, before)) = backend.keyboard_read_before() {
                    engine.settle_quick(id, before, read_started);
                }
                engine.tick_game_output(now);
                engine.repeat_navigation(now);
                let result = output_fault.map_or(Ok(()), Err).and_then(|()| {
                    if engine.keyboard_intercepting() && now >= next_keyboard_focus_check {
                        backend.verify_focus()?;
                        next_keyboard_focus_check = now + Duration::from_millis(50);
                    }
                    sync_gamepad(&mut engine, &mut backend, now, true)?;
                    drain(&mut engine, &mut backend, &event_tx)
                });
                if let Err(message) = result {
                    fault(&mut engine, &mut backend, &event_tx, message);
                }
                if command_count == 128 || next_command.is_some() {
                    continue;
                }
                if engine.remote_active() {
                    if full_read {
                        continue;
                    }
                    match command_rx.try_recv() {
                        Ok(command) => {
                            next_command = Some(command);
                            continue;
                        }
                        Err(mpsc::TryRecvError::Disconnected) => break,
                        Err(mpsc::TryRecvError::Empty) => (),
                    }
                    if stopping.load(Ordering::Acquire) {
                        break;
                    }
                    backend.begin_output_batch();
                    let result = engine.remote_dispatch(&remote, &mut backend, Instant::now());
                    let result = result.and_then(|more| {
                        if !engine.effects.is_empty() {
                            drain(&mut engine, &mut backend, &event_tx)?;
                        }
                        Ok(more)
                    });
                    match result {
                        Ok(true) => continue,
                        Ok(false) => (),
                        Err(e) => {
                            fault(&mut engine, &mut backend, &event_tx, e);
                            continue;
                        }
                    }
                }
                let interval = backend
                    .poll_interval()
                    .min(engine.next_tick(Instant::now()));
                #[cfg(target_os = "linux")]
                if backend.wait_for_input(&wake, interval) {
                    continue;
                }
                match command_rx.recv_timeout(interval) {
                    Ok(command) => next_command = Some(command),
                    Err(mpsc::RecvTimeoutError::Timeout) => (),
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            remote.configure(false, 0, None);
            engine.remote_toggle(&remote, &mut backend, Instant::now());
            backend.begin_output_batch();
            if let Err(reason) = retire_output(&mut engine, &mut backend, &event_tx) {
                // The session may already have stopped consuming events.
                eprintln!("wDeck input: output neutralization incomplete at shutdown");
                let _ = event_tx.send(InputEvent::OutputLost {
                    generation: engine.generation,
                    reason,
                });
            }
        })?;
    Ok(InputWorker {
        commands,
        events,
        thread,
    })
}

#[derive(Default)]
pub(crate) struct GamepadRoute {
    generation: u64,
    pub(crate) request: Option<u64>,
    wanted: bool,
    // The last public state can still be Forwarding while rumble stops.
    // Only a positive backend result authorizes new private-pad actions.
    output_active: bool,
    acknowledged: Option<PadState>,
}

impl GamepadRoute {
    pub(crate) fn forwarding(&self) -> bool {
        self.wanted && self.output_active
    }
}

fn sync_gamepad(
    engine: &mut Engine,
    backend: &mut impl Backend,
    now: Instant,
    can_arm: bool,
) -> Result<(), OutputLoss> {
    if engine.private_route.wanted
        && (engine.private_route.generation != engine.generation || !engine.can_route_gamepad())
    {
        engine.private_route.wanted = false;
        engine.revoke_mapped(false);
        backend.close_gamepad()?;
        engine.set_mapped_sources(None);
    }
    let wanted = engine.private_route.wanted && engine.wants_private_gamepad();
    let released = can_arm && engine.private_gamepad_released();
    let state = backend.update_gamepad(wanted, released, now)?;
    engine.private_route.output_active = wanted && state == Some(true);
    engine.set_mapped_active(state == Some(true));
    if let (Some(request), Some(active)) = (engine.private_route.request, state) {
        // Intermediate events cannot arm the route. Do not alternate between
        // waiting and neutral on every event of a continuous stick movement.
        if !can_arm
            && wanted
            && !active
            && engine.private_route.acknowledged == Some(PadState::WaitingRelease)
        {
            return Ok(());
        }
        let state = if active {
            if engine.private_fn_held() {
                PadState::MappedFunctionLayer
            } else {
                PadState::Forwarding
            }
        } else if wanted && can_arm && (!released || backend.gamepad_off_center()) {
            PadState::WaitingRelease
        } else if !wanted && engine.private_route.wanted && engine.private_fn_held() {
            PadState::FunctionLayer
        } else {
            PadState::Neutral
        };
        let route = &mut engine.private_route;
        if route.acknowledged != Some(state) {
            route.acknowledged = Some(state);
            let generation = route.generation;
            engine.event(InputEvent::GamepadState {
                generation,
                request,
                state,
            });
        }
    }
    Ok(())
}

fn route_gamepad(
    engine: &mut Engine,
    backend: &mut impl Backend,
    generation: u64,
    request: u64,
    pad: Option<Arc<Gamepad>>,
    events: &Sender<InputEvent>,
    now: Instant,
) -> Result<(), OutputLoss> {
    if generation != engine.generation
        || engine.private_route.generation == generation
            && engine
                .private_route
                .request
                .is_some_and(|last| request <= last)
        || pad.is_some() && !engine.can_route_gamepad()
    {
        return Ok(());
    }
    if engine.mapped_mode() {
        engine.revoke_mapped(false);
        backend.close_gamepad()?;
        engine.set_mapped_sources(None);
        drain(engine, backend, events)?;
    } else {
        backend.close_gamepad()?;
    }
    engine.private_route = GamepadRoute {
        generation,
        request: Some(request),
        wanted: pad.is_some(),
        output_active: false,
        acknowledged: None,
    };
    if let Some(pad) = pad {
        backend.open_gamepad(pad)?;
        if backend.managed_sources().is_none() {
            return Err("mapped input requires verified source identities".into());
        }
        engine.set_mapped_sources(backend.managed_sources());
    }
    sync_gamepad(engine, backend, now, false)
}

fn refresh_seat(
    engine: &mut Engine,
    backend: &mut impl Backend,
    events: &Sender<InputEvent>,
    now: Instant,
) -> bool {
    let revoked = backend.seat_revoked(now);
    while let Some(activity) = backend.seat_activity() {
        let _ = events.send(InputEvent::SeatActivity(activity));
    }
    if !revoked {
        return false;
    }
    // The engine may already have consumed part of a report, or a scan may
    // have removed an fd whose Disconnect is still in the discarded batch.
    engine.disconnect_all(now);
    engine.private_route.wanted = false;
    // poll() may have detected the same removal just before the watch fired.
    // Its fault belongs to the discarded grant, never to a subsequent one.
    let previous_fault = backend.take_output_fault();
    let seat_lost = !backend.seat_authorized();
    let pending = seat_lost && engine.pending;
    let reason = if seat_lost {
        OutputLoss::SeatUnavailable
    } else if let Some(reason @ OutputLoss::Backend(_)) = previous_fault {
        reason
    } else {
        OutputLoss::Device("controller lease withdrawn".into())
    };
    let clean = fault(engine, backend, events, reason);
    backend.detach_seat();
    backend.released_seat(clean);
    if pending && clean {
        engine.pending = true;
        let _ = events.send(InputEvent::Stopped {
            generation: engine.generation,
        });
    }
    true
}

fn handle(
    engine: &mut Engine,
    backend: &mut impl Backend,
    events: &Sender<InputEvent>,
    command: InputCommand,
    now: Instant,
) {
    backend.begin_output_batch();
    let result = match command {
        InputCommand::RoutedKey { .. }
        | InputCommand::Contact { .. }
        | InputCommand::TouchKey { .. }
        | InputCommand::BottomAction { .. }
        | InputCommand::BottomEditorKey { .. }
        | InputCommand::RouteGamepad { pad: Some(_), .. }
            if !backend.seat_active() =>
        {
            return
        }
        InputCommand::SuspendFocus { generation }
            if engine.begin_focus(generation)
                || (generation == engine.generation
                    && engine.pending
                    && engine.target == Target::Disabled) =>
        {
            let result = stop_output(engine, backend, events, now);
            if result.is_ok() {
                engine.suspend_controls();
                engine.event(InputEvent::Stopped { generation });
                engine.event(InputEvent::FocusReady { generation });
            }
            result
        }
        InputCommand::BeginFocus {
            generation,
            seat_sequence,
        } if engine.begin_focus(generation) => {
            engine.focus_seat_sequence = seat_sequence;
            let result = stop_output(engine, backend, events, now);
            if result.is_ok() {
                engine.event(InputEvent::Stopped { generation });
            }
            result
        }
        InputCommand::ConfirmFocus {
            generation,
            seat_sequence,
            preset,
            keyboard_capture,
            ..
        } if engine.pending
            && generation == engine.generation
            && (!backend.seat_authorized()
                || seat_sequence != backend.active_seat_sequence()
                || seat_sequence != engine.focus_seat_sequence) =>
        {
            if let Some(token) = keyboard_capture.filter(|&token| token != 0) {
                engine.event(InputEvent::KeyboardPadReset { generation, token });
            }
            engine
                .confirm_focus(generation, Target::Disabled, preset, None)
                .map_err(OutputLoss::from)
        }
        InputCommand::ConfirmFocus {
            generation,
            target,
            preset,
            keyboard_capture,
            ..
        } if engine.pending && generation == engine.generation => {
            backend.retire_reports();
            let confirmed = preset
                .validate()
                .map_err(|error| error.to_string().into())
                .and_then(|()| backend.prepare(target, preset.mode))
                .and_then(|()| {
                    engine
                        .confirm_focus(generation, target, preset, keyboard_capture)
                        .map_err(OutputLoss::from)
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
                engine.private_route.wanted = false;
                if let Err(message) = backend.close_gamepad() {
                    fault(engine, backend, events, message);
                }
                engine.event(InputEvent::Error {
                    kind: InputErrorKind::Preset,
                    message: error.to_string(),
                });
                return;
            }
            let target = engine.target;
            backend.retire_reports();
            engine.close_gate();
            sync_gamepad(engine, backend, now, false)
                .and_then(|()| drain(engine, backend, events))
                .and_then(|()| backend.prepare(target, preset.mode))
                .map(|()| {
                    engine.apply_preset(preset, target);
                })
        }
        InputCommand::SetRoutes { generation, routes } => {
            let previous = engine.foreground_instance();
            // Other commands in this batch may have waited for the output fence.
            engine.configure(
                InputCommand::SetRoutes { generation, routes },
                Instant::now(),
            );
            if engine.private_route.wanted && engine.foreground_instance() != previous {
                // A private pad names a particular application, even if the XID is shared.
                engine.private_route.wanted = false;
                engine.revoke_mapped(false);
                engine.set_mapped_sources(None);
                backend.close_gamepad()
            } else {
                Ok(())
            }
        }
        InputCommand::ConfigureDevices(selectors) => {
            engine.private_route.wanted = false;
            engine.revoke_mapped(false);
            engine.set_mapped_sources(None);
            backend.close_gamepad().map(|()| {
                for event in backend.devices(selectors) {
                    engine.physical(event, now);
                }
            })
        }
        InputCommand::RouteGamepad {
            generation,
            request,
            pad,
        } => route_gamepad(engine, backend, generation, request, pad, events, now),
        InputCommand::KeyboardCapture { generation, token } => {
            let accepted = backend.seat_authorized() && engine.keyboard_capture(generation, token);
            if token == 0 {
                Ok(())
            } else if accepted {
                engine.event(InputEvent::KeyboardCaptureReady { generation, token });
                Ok(())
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
                Err(message) => engine.event(InputEvent::Error {
                    kind: InputErrorKind::Calibration,
                    message,
                }),
            }
            Ok(())
        }
        other => {
            if matches!(
                other,
                InputCommand::SetMainAwake(_)
                    | InputCommand::StartObservation { .. }
                    | InputCommand::StartDirectionRecording { .. }
                    | InputCommand::StopObservation(_)
            ) {
                backend.retire_reports();
            }
            engine.configure(other, now);
            Ok(())
        }
    };
    let result = result.and_then(|()| {
        sync_gamepad(engine, backend, now, false)?;
        drain(engine, backend, events)
    });
    if let Err(message) = result {
        fault(engine, backend, events, message);
    }
}

fn stop_output(
    engine: &mut Engine,
    backend: &mut impl Backend,
    events: &Sender<InputEvent>,
    now: Instant,
) -> Result<(), OutputLoss> {
    sync_gamepad(engine, backend, now, false)?;
    match drain(engine, backend, events) {
        Err(reason) if reason.target_invalid() => backend.fence(),
        result => result,
    }
}

pub(crate) fn drain(
    engine: &mut Engine,
    backend: &mut impl Backend,
    events: &Sender<InputEvent>,
) -> Result<(), OutputLoss> {
    let mut outgoing = Vec::new();
    let mut wrote = false;
    let mut result = Ok(());
    for effect in engine.effects.drain(..) {
        match effect {
            Effect::Event(event) => outgoing.push(event),
            Effect::Shortcut { event, lease } => {
                if lease.current() && backend.seat_active() {
                    outgoing.push(event);
                }
            }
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
    release_peak(&mut engine.effects);
    if wrote && result.is_ok() {
        result = backend.flush();
    }
    if result.is_ok()
        && outgoing.iter().any(|e| {
            matches!(
                e,
                InputEvent::Stopped { .. }
                    | InputEvent::FocusReady { .. }
                    | InputEvent::RoutesReady { .. }
                    | InputEvent::KeyboardCaptureReady { .. }
            )
        })
    {
        result = backend.output_ready();
    }
    let mut deferred_direction = None;
    outgoing.retain(|event| {
        if let InputEvent::DirectionComplete {
            token, keyboard, ..
        } = event
        {
            if !engine.direction_current(token, *keyboard) || !backend.seat_active() {
                return false;
            }
        }
        if let InputEvent::DirectionProgress {
            token,
            visible: true,
            ..
        } = event
        {
            return engine.direction_current(token, false) && backend.seat_active();
        }
        if let InputEvent::DirectionProgress {
            token,
            visible: false,
            ..
        } = event
        {
            if deferred_direction == Some((token.generation, token.gesture)) {
                engine.event(event.clone());
                return false;
            }
        }
        if let InputEvent::GamepadState { generation, .. } = event {
            if deferred_direction.is_some_and(|(deferred, _)| deferred == *generation) {
                // The physical fence completes first, but Session must receive
                // the authorized keyboard terminal before the fence receipt
                // can retire its available instruction table.
                engine.event(event.clone());
                return false;
            }
        }
        if let InputEvent::SidebarGesture { press, .. } = event {
            return engine.sidebar_current(press) && backend.seat_active();
        }
        if let InputEvent::Screenshot(press) = event {
            return engine.screenshot_current(press) && backend.seat_active();
        }
        // A later edge in the same batch may already have requested the keyboard.
        if let InputEvent::System {
            generation,
            action: SystemAction::SwitchApplication { .. } | SystemAction::RemoteInput,
        }
        | InputEvent::MappedSystem {
            generation,
            action: SystemAction::SwitchApplication { .. } | SystemAction::RemoteInput,
            ..
        } = event
        {
            return *generation == engine.generation && engine.can_switch_application();
        }
        let generation = match event {
            InputEvent::Stopped { generation }
            | InputEvent::RoutesReady { generation, .. }
            | InputEvent::FocusReady { generation }
            | InputEvent::KeyboardCaptureReady { generation, .. }
            | InputEvent::System {
                generation,
                action: SystemAction::ToggleKeyboard,
            }
            | InputEvent::MappedSystem {
                generation,
                action: SystemAction::ToggleKeyboard,
                ..
            } => *generation,
            InputEvent::DirectionComplete {
                token,
                keyboard: true,
                ..
            } => token.generation,
            _ => return true,
        };
        if generation != engine.generation {
            return false;
        }
        if let InputEvent::RoutesReady { revision, .. } = event {
            if engine.route_revision() != Some(*revision) {
                return false;
            }
            if backend.gamepad_settled() {
                return true;
            }
        }
        if result.is_ok() && !backend.gamepad_quiet() {
            if let InputEvent::DirectionComplete { token, .. } = event {
                deferred_direction = Some((token.generation, token.gesture));
            }
            engine.event(event.clone());
            return false;
        }
        true
    });
    if result.is_ok()
        && outgoing.iter().any(|event| {
            matches!(
                event,
                InputEvent::Navigate { pressed: true, .. }
                    | InputEvent::Routed {
                        phase: InputPhase::Press
                            | InputPhase::Repeat
                            | InputPhase::Move
                            | InputPhase::Release,
                        ..
                    }
                    | InputEvent::RoutesReady { .. }
                    | InputEvent::KeyboardPad { pressed: true, .. }
                    | InputEvent::KeyboardCaptureReady { .. }
                    | InputEvent::BottomEditorContact { .. }
                    | InputEvent::BottomEditorKey { .. }
                    | InputEvent::System { .. }
                    | InputEvent::Screenshot(_)
                    | InputEvent::SidebarGesture {
                        press: SidebarPress {
                            source: SidebarSource::Mapping { .. },
                            ..
                        },
                        ..
                    }
                    | InputEvent::MappedSystem { .. }
                    | InputEvent::DirectionComplete { .. }
                    | InputEvent::DirectionProgress { visible: true, .. }
            ) || matches!(event, InputEvent::Observed { observation, .. } if engine.recording_observation(*observation))
        })
    {
        result = backend.verify_focus();
    }
    for mut event in outgoing {
        // A successful X11 reply says nothing about a concurrent seat
        // withdrawal. Stop the whole remainder on the first failed check.
        let requires_seat = match &event {
            InputEvent::Stopped { .. } => false,
            InputEvent::FocusReady { .. } => engine.target != Target::Disabled,
            _ => !safe_after_loss(&event),
        };
        if result.is_ok() && requires_seat {
            result = backend.check_output_seat();
        }
        if result.is_err() {
            // A release was already removed from the hold table. It cannot
            // be reconstructed when fault() cancels the remaining presses.
            if let InputEvent::Routed { phase, .. } = &mut event {
                if *phase == InputPhase::Release {
                    *phase = InputPhase::Cancel;
                }
            }
        }
        if result.is_ok() || safe_after_loss(&event) {
            if let Some(gesture) = match &mut event {
                InputEvent::SidebarGesture { press, .. } => Some(&mut press.gesture),
                InputEvent::Screenshot(press) => Some(&mut press.gesture),
                _ => None,
            } {
                // One sequence for worker terminals, independent of X. Issued
                // after verification in actual send order, never on key down.
                use std::sync::atomic::{AtomicU64, Ordering};
                static NEXT: AtomicU64 = AtomicU64::new(1);
                if *gesture == 0 {
                    let Ok(serial) =
                        NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
                    else {
                        continue;
                    };
                    *gesture = serial;
                }
            }
            let _ = events.send(event);
        }
    }
    result
}

fn safe_after_loss(event: &InputEvent) -> bool {
    matches!(
        event,
        InputEvent::Navigate { pressed: false, .. }
            | InputEvent::DirectionProgress { visible: false, .. }
            | InputEvent::Routed { phase: InputPhase::Cancel, .. }
            | InputEvent::KeyboardPad { pressed: false, .. }
            | InputEvent::KeyboardPadReset { .. }
            | InputEvent::DeviceAdded(_)
            | InputEvent::DeviceRemoved { .. }
            | InputEvent::ObservationLost(_)
            | InputEvent::Error { .. }
            | InputEvent::GamepadState {
                state: PadState::Neutral | PadState::FunctionLayer | PadState::WaitingRelease,
                ..
            }
            // The backlight handshake is independent of the current
            // game output lease. Dropping either edge strands touch.
            | InputEvent::BottomIdle
            | InputEvent::BottomWake { .. }
            | InputEvent::Activity
            | InputEvent::ActivityCoverage(_)
            | InputEvent::MainGate { .. }
    )
}

fn fault(
    engine: &mut Engine,
    backend: &mut impl Backend,
    events: &Sender<InputEvent>,
    reason: OutputLoss,
) -> bool {
    let cleanup = retire_output(engine, backend, events);
    let clean = cleanup.is_ok();
    let _ = events.send(InputEvent::OutputLost {
        generation: engine.generation,
        reason: cleanup.err().unwrap_or(reason),
    });
    clean
}

fn retire_output(
    engine: &mut Engine,
    backend: &mut impl Backend,
    events: &Sender<InputEvent>,
) -> Result<(), OutputLoss> {
    engine.close_gate();
    engine.pending = false;
    // These actions may have been queued before the route failed.
    engine.effects.retain(|effect| match effect {
        Effect::Shortcut { .. } => false,
        Effect::Event(event) => !matches!(
            event,
            InputEvent::Navigate { pressed: true, .. }
                | InputEvent::RoutesReady { .. }
                | InputEvent::Routed {
                    phase: InputPhase::Press
                        | InputPhase::Repeat
                        | InputPhase::Move
                        | InputPhase::Release,
                    ..
                }
                | InputEvent::Observed { .. }
                | InputEvent::KeyboardPad { pressed: true, .. }
                | InputEvent::KeyboardCaptureReady { .. }
                | InputEvent::Home { .. }
                | InputEvent::QuickAccess { .. }
                | InputEvent::SidebarGesture { .. }
                | InputEvent::Screenshot(_)
                | InputEvent::BottomEditorContact { .. }
                | InputEvent::BottomEditorKey { .. }
                | InputEvent::System { .. }
                | InputEvent::MappedSystem { .. }
                | InputEvent::DirectionComplete { .. }
                | InputEvent::DirectionProgress { visible: true, .. }
                | InputEvent::GamepadState {
                    state: PadState::Forwarding | PadState::MappedFunctionLayer,
                    ..
                }
                | InputEvent::Stopped { .. }
                | InputEvent::FocusReady { .. }
        ),
        Effect::Output(_) | Effect::KeyboardOutput { .. } if backend.fence_owns_releases() => false,
        Effect::Output(OutputEvent::Button(_, false)) => true,
        Effect::Output(OutputEvent::Axis(_, center)) => *center == 0.0,
        Effect::Output(OutputEvent::RawAxis(_, center)) => *center == 0,
        Effect::Output(_) => false,
        Effect::KeyboardOutput { pressed, .. } => !pressed,
    });
    let gamepad = backend.close_gamepad();
    // Try to neutralize the previously owned output before closing the lease.
    let neutralize = drain(engine, backend, events);
    let fence = backend.fence();
    // A stale target is harmless only after the actual fence succeeded.
    gamepad.and(fence).and(match neutralize {
        Err(error) if error.target_invalid() => Ok(()),
        other => other,
    })
}

#[cfg(test)]
mod fault_tests {
    use super::*;

    #[test]
    fn direction_recording_verifies_focus_before_delivering_a_sample() {
        let now = Instant::now();
        let mut engine =
            crate::tests::gestures::handheld(now, Target::Ui { window: 3 }, Preset::desktop());
        let observation = Observation {
            device: 1,
            generation: 1,
        };
        engine.configure(
            InputCommand::StartDirectionRecording {
                generation: engine.generation,
                observation,
            },
            now,
        );
        engine.physical(
            PhysicalEvent::Button {
                device: 1,
                button: Button::Up,
                pressed: true,
            },
            now,
        );
        let mut backend = FailingOutput {
            reject_verify: true,
            ..Default::default()
        };
        let (tx, rx) = mpsc::channel();
        let error = drain(&mut engine, &mut backend, &tx).unwrap_err();
        assert!(rx.try_iter().next().is_none());
        fault(&mut engine, &mut backend, &tx, error);
        assert!(rx
            .try_iter()
            .any(|e| e == InputEvent::ObservationLost(observation)));
    }

    #[test]
    fn direction_keyboard_terminal_precedes_hide_and_retirement_after_delayed_cleanup() {
        let now = Instant::now();
        let (mut engine, mut backend) = active_xbox(Preset::mapped_xbox(), now);
        engine.keys = SystemKeys::Odin3;
        engine.configure(
            InputCommand::SetDirections {
                generation: engine.generation,
                version: 1,
                table: Some(Box::new(DirectionTable {
                    entries: vec![DirectionEntry {
                        sequence: vec![Button::Up, Button::Right],
                        keyboard: true,
                    }],
                })),
            },
            now,
        );
        let key = |device, button, pressed| PhysicalEvent::Button {
            device,
            button,
            pressed,
        };
        engine.physical(key(2, Button::BackRight, true), now);
        engine.physical(key(1, Button::Up, true), now);
        engine.physical(key(1, Button::Up, false), now);
        engine.physical(key(1, Button::Right, true), now);
        backend.gamepad_stopping = true;
        sync_gamepad(&mut engine, &mut backend, now, false).unwrap();
        let (tx, rx) = mpsc::channel();
        drain(&mut engine, &mut backend, &tx).unwrap();
        assert!(
            rx.try_iter().next().is_none(),
            "terminal and hide must await physical cleanup together"
        );
        backend.gamepad_stopping = false;
        sync_gamepad(&mut engine, &mut backend, now, false).unwrap();
        drain(&mut engine, &mut backend, &tx).unwrap();
        let events: Vec<_> = rx.try_iter().collect();
        let [InputEvent::DirectionComplete {
            token,
            keyboard: true,
            ..
        }, InputEvent::DirectionProgress { visible: false, .. }, InputEvent::GamepadState {
            state: PadState::Neutral,
            ..
        }] = events.as_slice()
        else {
            panic!("{events:?}")
        };
        assert!(token.current());
        let terminal = events[0].clone();
        engine.configure(
            InputCommand::CancelDirectionKeyboard {
                token: token.clone(),
            },
            now,
        );
        engine.event(terminal);
        drain(&mut engine, &mut backend, &tx).unwrap();
        assert!(!rx
            .try_iter()
            .any(|e| matches!(e, InputEvent::DirectionComplete { .. })));
    }

    fn active_xbox(mut preset: Preset, now: Instant) -> (Engine, FailingOutput) {
        // The generic handheld fixture advertises every button, including
        // BackLeft, on the Xbox node. Omit that ambiguous modifier here.
        if preset.fn_button == Some(Button::BackLeft) {
            preset.fn_button = None;
        }
        let mut engine = crate::tests::gestures::handheld(now, Target::Game { window: 3 }, preset);
        engine.private_route.generation = engine.generation;
        engine.private_route.request = Some(1);
        engine.private_route.wanted = true;
        engine.set_mapped_sources(Some([1, 2]));
        let mut backend = FailingOutput {
            gamepad_open: true,
            ..Default::default()
        };
        sync_gamepad(&mut engine, &mut backend, now, true).unwrap();
        engine.effects.clear();
        (engine, backend)
    }

    #[test]
    fn same_report_recovery_keeps_the_active_route() {
        let now = Instant::now();
        let (mut engine, mut backend) = active_xbox(Preset::mapped_xbox(), now);
        let (tx, rx) = mpsc::channel();
        let snapshot = || {
            vec![Ok(PhysicalEvent::Resynchronized {
                device: 1,
                held: vec![Button::South, Button::Left],
                axes: [0.5, 0., 0., 0., 0., 0.8],
            })]
        };
        for round in 0..2 {
            let mut batch = snapshot();
            assert!(!engine.recover_managed_pair(1, &mut batch, Some([16384, 0, 0, 0, 0, 204])));
            assert!(batch.is_empty());
            drain(&mut engine, &mut backend, &tx).unwrap();
            assert!(rx.try_recv().is_err());
            if round == 0 {
                assert_eq!(
                    backend.sent,
                    [
                        OutputEvent::Button(OutputButton::Gamepad(Button::South), true),
                        OutputEvent::Button(OutputButton::Gamepad(Button::Left), true),
                        OutputEvent::RawAxis(Axis::LeftX, 16384),
                        OutputEvent::RawAxis(Axis::RightTrigger, 204)
                    ]
                );
                backend.sent.clear();
            } else {
                assert!(backend.sent.is_empty());
            }
        }
        let mut frame = vec![
            PhysicalEvent::Button {
                device: 1,
                button: Button::South,
                pressed: false,
            },
            PhysicalEvent::Button {
                device: 1,
                button: Button::Left,
                pressed: false,
            },
            PhysicalEvent::Axis {
                device: 1,
                axis: Axis::LeftX,
                raw: 0,
                normalized: 0.,
            },
            PhysicalEvent::Axis {
                device: 1,
                axis: Axis::RightTrigger,
                raw: 0,
                normalized: 0.,
            },
        ];
        engine.mapped_frame(1, &mut frame, now);
        drain(&mut engine, &mut backend, &tx).unwrap();
        assert!(engine.private_gamepad_released());
        assert_eq!(
            backend.sent,
            [
                OutputEvent::Button(OutputButton::Gamepad(Button::South), false),
                OutputEvent::Button(OutputButton::Gamepad(Button::Left), false),
                OutputEvent::RawAxis(Axis::LeftX, 0),
                OutputEvent::RawAxis(Axis::RightTrigger, 0)
            ]
        );
    }

    #[test]
    fn recovery_needs_fresh_xbox_history_after_a_partial_capture() {
        let now = Instant::now();
        for fresh in [false, true] {
            let (mut engine, _) = active_xbox(Preset::mapped_xbox(), now);
            let sidebar = InputOwner {
                layer: InputLayer::Sidebar,
                instance: 2,
            };
            let mut table = InputRoutes::new(1);
            table
                .set(
                    InputOwner {
                        layer: InputLayer::Foreground,
                        instance: 1,
                    },
                    &[InputRule::receive(InputMask::ALL)],
                )
                .unwrap();
            let mut install = |table: &InputRoutes| {
                engine.configure(
                    InputCommand::SetRoutes {
                        generation: engine.generation,
                        routes: Box::new(table.clone()),
                    },
                    now,
                )
            };
            install(&table);
            table.revision = 2;
            table
                .set(
                    sidebar,
                    &[InputRule::receive(InputMask::button(Button::South))],
                )
                .unwrap();
            install(&table);
            table.revision = 3;
            table.disable(sidebar).unwrap();
            install(&table);
            engine.mapped_frame(
                1,
                &mut vec![PhysicalEvent::Timed {
                    device: 1,
                    at: if fresh {
                        now
                    } else {
                        now - Duration::from_millis(1)
                    },
                    sample: DeviceSample::Button {
                        button: Button::East,
                        pressed: false,
                    },
                }],
                now,
            );
            let mut batch = vec![Ok(PhysicalEvent::Resynchronized {
                device: 1,
                held: vec![Button::South],
                axes: [0.; 6],
            })];
            assert_eq!(
                engine.recover_managed_pair(1, &mut batch, Some([0; 6])),
                !fresh
            );
        }
    }

    #[test]
    fn snapshots_never_arm_output_or_replay_ambiguous_actions() {
        for case in 0..8 {
            let now = Instant::now();
            let mut preset = Preset::mapped_xbox();
            match case {
                0 => preset.fn_button = Some(Button::LeftTrigger),
                1 => preset.fn_button = Some(Button::South),
                2 => preset.right_stick = StickConfig::for_mode(StickMode::Mouse),
                3 => {
                    preset.bindings.insert(
                        Button::South,
                        Binding::System {
                            action: SystemAction::Screenshot,
                        },
                    );
                }
                4 => {
                    preset.bindings.insert(
                        Button::RightTrigger,
                        Binding::GamepadButton {
                            button: Button::South,
                        },
                    );
                }
                5 => {
                    preset.bindings.insert(
                        Button::South,
                        Binding::GamepadButton {
                            button: Button::East,
                        },
                    );
                }
                _ => (),
            }
            let (mut engine, _) = active_xbox(preset, now);
            if case == 6 {
                engine.private_route.output_active = false;
            }
            let mut batch = vec![Ok(PhysicalEvent::Resynchronized {
                device: 1,
                held: vec![Button::South],
                axes: [0.; 6],
            })];
            assert!(engine.recover_managed_pair(1, &mut batch, (case != 7).then_some([0; 6])));
            for event in batch {
                engine.physical(event.unwrap(), now);
            }
            assert!(!engine.private_gamepad_released());
            assert!(engine.effects.is_empty());
        }
    }

    #[test]
    fn chassis_extra_uses_live_forwarding_not_the_last_ack_during_rumble_stop() {
        use crate::tests::gestures::*;
        let preset = Preset::mapped_xbox();
        let now = Instant::now();
        let mut engine = handheld(now, Target::Game { window: 2 }, preset);
        engine.keys = SystemKeys::PocketDs;
        engine.set_mapped_sources(Some([1, 2]));
        engine.private_route.generation = engine.generation;
        engine.private_route.request = Some(5);
        engine.private_route.wanted = true;
        let mut backend = FailingOutput {
            gamepad_open: true,
            ..Default::default()
        };
        let (tx, rx) = mpsc::channel();
        sync_gamepad(&mut engine, &mut backend, now, true).unwrap();
        assert_eq!(
            engine.private_route.acknowledged,
            Some(PadState::Forwarding)
        );
        let tap = |engine: &mut Engine| {
            timed(engine, 2, Button::Extra, true, now);
            timed(engine, 2, Button::Extra, false, now);
        };
        tap(&mut engine);
        drain(&mut engine, &mut backend, &tx).unwrap();
        assert_eq!(
            rx.try_iter()
                .filter(|event| matches!(event, InputEvent::Screenshot(_)))
                .count(),
            1
        );
        tap(&mut engine);
        backend.gamepad_active = false;
        backend.gamepad_stopping = true;
        sync_gamepad(&mut engine, &mut backend, now, false).unwrap();
        tap(&mut engine);
        drain(&mut engine, &mut backend, &tx).unwrap();
        assert!(!rx
            .try_iter()
            .any(|event| matches!(event, InputEvent::Screenshot(_))));
        // Restoring output before the next drain cannot bless a key
        // pressed while the backend was still retiring its old route.
        tap(&mut engine);
        backend.gamepad_stopping = false;
        sync_gamepad(&mut engine, &mut backend, now, true).unwrap();
        drain(&mut engine, &mut backend, &tx).unwrap();
        assert!(!rx
            .try_iter()
            .any(|event| matches!(event, InputEvent::Screenshot(_))));
    }

    #[test]
    fn local_keyboard_handoff_keeps_only_still_owned_button_and_stick_actions() {
        use crate::tests::gestures::*;
        for mapped in [false, true] {
            for action in [SystemAction::Sidebar, SystemAction::Screenshot] {
                let now = Instant::now();
                let mut preset = if mapped {
                    Preset::mapped_xbox()
                } else {
                    Preset::desktop()
                };
                preset
                    .bindings
                    .insert(Button::South, Binding::System { action });
                preset.left_stick = StickConfig::for_mode(StickMode::Directions);
                preset.stick_directions[0][0] = Binding::System { action };
                let mut engine = handheld(now, Target::Game { window: 2 }, preset);
                engine.set_mapped_sources(Some([1, 2]));
                engine.private_route.request = Some(5);
                engine.set_mapped_active(true);
                let (tx, rx) = mpsc::channel();
                let mut backend = FailingOutput::default();
                let keyboard = InputOwner {
                    layer: InputLayer::Keyboard,
                    instance: 3,
                };
                let mut table = InputRoutes::new(1);
                table
                    .set(
                        InputOwner {
                            layer: InputLayer::Foreground,
                            instance: 1,
                        },
                        &[InputRule::receive(InputMask::ALL)],
                    )
                    .unwrap();
                table
                    .set(
                        keyboard,
                        &[InputRule::receive(InputMask::button(Button::LeftShoulder))],
                    )
                    .unwrap();
                let install = |engine: &mut Engine, table: InputRoutes| {
                    engine.configure(
                        InputCommand::SetRoutes {
                            generation: 1,
                            routes: Box::new(table),
                        },
                        now,
                    )
                };
                install(&mut engine, table.clone());
                let trigger = |engine: &mut Engine| {
                    for pressed in [true, false] {
                        timed(engine, 1, Button::South, pressed, now);
                        engine.physical(
                            PhysicalEvent::Timed {
                                device: 1,
                                at: now,
                                sample: DeviceSample::Axis {
                                    axis: Axis::LeftY,
                                    raw: if pressed { -32768 } else { 0 },
                                    normalized: if pressed { -1. } else { 0. },
                                },
                            },
                            now,
                        );
                    }
                };
                let count = || {
                    rx.try_iter()
                        .filter(|e| {
                            matches!(
                                e,
                                InputEvent::SidebarGesture { .. } | InputEvent::Screenshot(_)
                            )
                        })
                        .count()
                };
                trigger(&mut engine);
                drain(&mut engine, &mut backend, &tx).unwrap();
                assert_eq!(count(), 2);
                trigger(&mut engine);
                table.revision = 2;
                table
                    .set(keyboard, &[InputRule::receive(InputMask::LEFT_STICK)])
                    .unwrap();
                install(&mut engine, table);
                drain(&mut engine, &mut backend, &tx).unwrap();
                assert_eq!(count(), 1);
            }
        }
    }

    #[test]
    fn keyboard_request_revokes_a_switch_from_the_same_batch() {
        for remote in [false, true] {
            use crate::tests::gestures::*;
            let now = Instant::now();
            let mut preset = crate::tests::mapped_shortcuts(Preset::desktop(), 1);
            if remote {
                preset.fn_bindings.insert(
                    Button::Down,
                    crate::Binding::System {
                        action: SystemAction::RemoteInput,
                    },
                );
            }
            let mut engine = handheld(now, Target::Ui { window: 1 }, preset);
            timed(&mut engine, 2, Button::BackLeft, true, now);
            timed(&mut engine, 1, Button::Down, true, now);
            timed(&mut engine, 1, Button::Up, true, now);
            let (tx, rx) = mpsc::channel();
            drain(&mut engine, &mut FailingOutput::default(), &tx).unwrap();
            assert_eq!(
                rx.try_iter().collect::<Vec<_>>(),
                [InputEvent::System {
                    generation: 1,
                    action: SystemAction::ToggleKeyboard
                }]
            );
        }
    }

    #[test]
    fn remote_input_before_drain_cannot_borrow_a_reused_device_id() {
        use crate::tests::gestures::*;
        for (target, mapped) in [
            (Target::Game { window: 2 }, false),
            (Target::Game { window: 2 }, true),
            (Target::Ui { window: 2 }, false),
        ] {
            for lost in [None, Some(1), Some(2)] {
                let now = Instant::now();
                let mut preset = if mapped {
                    Preset::mapped_xbox()
                } else {
                    Preset::desktop()
                };
                let ui = matches!(target, Target::Ui { .. });
                let binding = Binding::System {
                    action: SystemAction::RemoteInput,
                };
                if ui {
                    preset.fn_bindings.insert(Button::Up, binding);
                } else {
                    preset.bindings.insert(Button::Up, binding);
                    preset.left_stick = StickConfig::for_mode(StickMode::Directions);
                    preset.stick_directions[0][0] = Binding::System {
                        action: SystemAction::RemoteInput,
                    };
                }
                let mut engine = handheld(now, target, preset);
                if mapped {
                    engine.set_mapped_sources(Some([1, 2]));
                    engine.private_route.request = Some(7);
                    engine.set_mapped_active(true);
                }
                if ui {
                    timed(&mut engine, 2, Button::BackLeft, true, now);
                }
                timed(&mut engine, 1, Button::Up, true, now);
                timed(&mut engine, 1, Button::Up, false, now);
                if !ui {
                    for normalized in [-1., 0.] {
                        engine.physical(
                            PhysicalEvent::Axis {
                                device: 1,
                                axis: Axis::LeftY,
                                raw: 0,
                                normalized,
                            },
                            now,
                        );
                    }
                }
                if let Some(device) = lost {
                    reconnect(&mut engine, device, now);
                }
                let (tx, rx) = mpsc::channel();
                drain(&mut engine, &mut FailingOutput::default(), &tx).unwrap();
                let count = rx
                    .try_iter()
                    .filter(|e| {
                        matches!(
                            e,
                            InputEvent::System {
                                action: SystemAction::RemoteInput,
                                ..
                            } | InputEvent::MappedSystem {
                                action: SystemAction::RemoteInput,
                                ..
                            }
                        )
                    })
                    .count();
                assert_eq!(
                    count,
                    if lost.is_some() {
                        0
                    } else if ui {
                        1
                    } else {
                        2
                    },
                    "target={target:?} mapped={mapped} lost={lost:?}"
                );
            }
        }
    }

    #[test]
    fn sidebar_before_drain_cannot_borrow_a_reused_device_id() {
        use crate::tests::gestures::*;
        for mapped in [true, false] {
            let now = Instant::now();
            let mut preset = Preset::desktop();
            preset.bindings.insert(
                Button::South,
                Binding::System {
                    action: SystemAction::Sidebar,
                },
            );
            let mut engine = handheld(now, Target::Game { window: 2 }, preset);
            let (tx, rx) = mpsc::channel();
            let button = if mapped {
                Button::South
            } else {
                Button::QuickAccess
            };
            timed(&mut engine, 2, button, true, now);
            timed(&mut engine, 2, button, false, now);
            assert!(engine
                .effects
                .iter()
                .any(|e| matches!(e, Effect::Event(InputEvent::SidebarGesture { .. }))));
            engine.physical(PhysicalEvent::Disconnect { device: 2 }, now);
            engine.physical(
                PhysicalEvent::Connect {
                    info: DeviceInfo {
                        id: 2,
                        path: "inputplumber:keyboard".into(),
                        name: "new".into(),
                        buttons: vec![button],
                        axes: vec![],
                    },
                    held: vec![],
                    axes: [0.; 6],
                },
                now,
            );
            drain(&mut engine, &mut FailingOutput::default(), &tx).unwrap();
            assert!(!rx
                .try_iter()
                .any(|event| matches!(event, InputEvent::SidebarGesture { .. })));
        }
    }

    #[test]
    fn terminal_order_follows_completion_and_replay_keeps_the_number() {
        use crate::tests::gestures::*;
        let now = Instant::now();
        for us in [399_999, 400_000] {
            let mut engine = handheld(now, Target::Ui { window: 1 }, Preset::desktop());
            engine.keys = SystemKeys::PocketDs;
            let (tx, rx) = mpsc::channel();
            let mut backend = FailingOutput::default();
            quick(&mut engine, true, 0, now, now);
            timed(&mut engine, 2, Button::Extra, true, now);
            timed(&mut engine, 2, Button::Extra, false, now);
            drain(&mut engine, &mut backend, &tx).unwrap();
            let first = rx.try_recv().unwrap();
            let InputEvent::Screenshot(first_press) = &first else {
                panic!()
            };
            assert_eq!(first_press.control, SystemControl::Button(Button::Extra));
            let released = now + Duration::from_micros(us);
            quick(&mut engine, false, us, released, released);
            engine.event(first.clone());
            drain(&mut engine, &mut backend, &tx).unwrap();
            let second = rx.try_recv().unwrap();
            let second_id = match second {
                InputEvent::Screenshot(press) if us == 400_000 => press.gesture,
                InputEvent::SidebarGesture { press, .. } if us < 400_000 => press.gesture,
                other => panic!("{other:?}"),
            };
            assert!(first_press.gesture > 0 && second_id > first_press.gesture);
            assert_eq!(rx.try_recv().unwrap(), first);
            assert!(rx.try_recv().is_err());
            engine.physical(PhysicalEvent::Disconnect { device: 1 }, now);
            assert!(!first_press.current());
        }
    }

    #[test]
    fn screenshot_delivery_checks_focus_and_never_replays_failed_reports() {
        use crate::tests::gestures::*;
        for mapped in [false, true] {
            for first_delivered in [false, true] {
                let mut preset = if mapped {
                    Preset::mapped_xbox()
                } else {
                    Preset::desktop()
                };
                preset.bindings.insert(
                    Button::South,
                    Binding::System {
                        action: SystemAction::Screenshot,
                    },
                );
                let now = Instant::now();
                let mut engine = handheld(now, Target::Game { window: 2 }, preset);
                engine.set_mapped_sources(Some([1, 2]));
                engine.private_route.request = Some(7);
                engine.set_mapped_active(true);
                let (tx, rx) = mpsc::channel();
                let mut backend = FailingOutput::default();
                for succeed in [first_delivered, false] {
                    timed(&mut engine, 1, Button::South, true, now);
                    timed(&mut engine, 1, Button::South, false, now);
                    backend.reject_verify = !succeed;
                    let result = drain(&mut engine, &mut backend, &tx);
                    if !succeed {
                        fault(&mut engine, &mut backend, &tx, result.unwrap_err());
                        break;
                    }
                    result.unwrap();
                }
                let shots: Vec<_> = rx
                    .try_iter()
                    .filter_map(|event| match event {
                        InputEvent::Screenshot(press) => Some(press.source),
                        _ => None,
                    })
                    .collect();
                assert_eq!(shots.len(), usize::from(first_delivered));
                if first_delivered {
                    assert_eq!(
                        shots[0],
                        if mapped {
                            ScreenshotSource::Mapped { request: 7 }
                        } else {
                            ScreenshotSource::Layout
                        }
                    );
                }
            }
        }
    }

    #[test]
    fn mapped_keyboard_revoke_discards_mappings_but_not_chassis_terminals() {
        use crate::tests::gestures::*;
        let now = Instant::now();
        let mut preset = Preset::mapped_xbox();
        preset.bindings.insert(
            Button::South,
            Binding::System {
                action: SystemAction::Screenshot,
            },
        );
        preset.bindings.insert(
            Button::East,
            Binding::System {
                action: SystemAction::ToggleKeyboard,
            },
        );
        let mut engine = handheld(now, Target::Game { window: 2 }, preset);
        engine.keys = SystemKeys::PocketDs;
        engine.set_mapped_sources(Some([1, 2]));
        engine.private_route.request = Some(5);
        engine.private_route.wanted = true;
        engine.private_route.acknowledged = Some(PadState::Forwarding);
        engine.private_route.output_active = true;
        engine.set_mapped_active(true);
        timed(&mut engine, 2, Button::Extra, true, now);
        timed(&mut engine, 1, Button::South, true, now);
        timed(&mut engine, 1, Button::East, true, now);
        engine.revoke_mapped(true);
        let (tx, rx) = mpsc::channel();
        drain(&mut engine, &mut FailingOutput::default(), &tx).unwrap();
        assert!(matches!(
            rx.try_iter().collect::<Vec<_>>().as_slice(),
            [
                InputEvent::Screenshot(ScreenshotPress {
                    source: ScreenshotSource::Chassis,
                    ..
                }),
                InputEvent::MappedSystem {
                    action: SystemAction::ToggleKeyboard,
                    ..
                }
            ]
        ));
    }

    #[test]
    fn reused_batch_discards_revoked_events_and_releases_peak_storage() {
        struct Polls {
            round: usize,
            revoke: bool,
        }
        impl Backend for Polls {
            fn seat_revoked(&mut self, _: Instant) -> bool {
                std::mem::take(&mut self.revoke)
            }
            fn poll(&mut self, _: Instant, _: Option<Button>, batch: &mut Batch) {
                assert!(batch.is_empty());
                self.round += 1;
                match self.round {
                    1 => {
                        batch.push(Err("retired".into()));
                        self.revoke = true;
                    }
                    2 => {
                        assert!(batch.capacity() > 0);
                        batch.extend((0..=RETAINED_EVENTS).map(|i| Err(i.to_string())));
                    }
                    3 => {
                        assert!(batch.capacity() <= RETAINED_EVENTS);
                        batch.push(Err("done".into()));
                    }
                    _ => (),
                }
            }
            fn prepare(&mut self, _: Target, _: OutputMode) -> Result<(), OutputLoss> {
                unreachable!()
            }
            fn output(&mut self, _: OutputEvent) -> Result<(), OutputLoss> {
                unreachable!()
            }
        }
        let w = start(Polls {
            round: 0,
            revoke: false,
        })
        .unwrap();
        let read = || w.events.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(read(), InputEvent::OutputLost { .. }));
        for message in (0..=RETAINED_EVENTS)
            .map(|i| i.to_string())
            .chain(["done".into()])
        {
            assert_eq!(
                read(),
                InputEvent::Error {
                    kind: InputErrorKind::Device,
                    message
                }
            );
        }
        w.send(InputCommand::Shutdown).unwrap();
        w.thread.join().unwrap();
    }

    #[test]
    fn losing_output_discards_queued_shortcuts() {
        let (send, recv) = mpsc::channel();
        let mut engine = Engine::default();
        engine.event(InputEvent::QuickAccess {
            generation: 0,
            fn_held: false,
        });
        engine.event(InputEvent::Home {
            generation: 0,
            action: HomeAction::ShowHome,
        });
        assert!(fault(
            &mut engine,
            &mut FailingOutput::default(),
            &send,
            OutputLoss::Device("withdrawn".into())
        ));
        assert!(matches!(
            recv.try_iter().collect::<Vec<_>>().as_slice(),
            [InputEvent::OutputLost { .. }]
        ));
    }

    #[test]
    fn seat_retirement_requires_a_successful_fence_after_the_window_changes() {
        for reject_next_fence in [false, true] {
            let mut engine = Engine::default();
            let (send, receive) = mpsc::channel();
            let mut backend = FailingOutput {
                target_lost_on_flush: Some(OutputLoss::FocusChanged),
                reject_next_fence,
                ..Default::default()
            };
            engine.effects.push(Effect::Output(OutputEvent::Button(
                OutputButton::Key(Key::Control),
                false,
            )));
            assert_eq!(
                fault(
                    &mut engine,
                    &mut backend,
                    &send,
                    OutputLoss::SeatUnavailable
                ),
                !reject_next_fence
            );
            assert_eq!(backend.fences, 1);
            assert!(matches!(
                receive.try_recv().unwrap(),
                InputEvent::OutputLost { reason, .. }
                    if (reason == OutputLoss::SeatUnavailable) != reject_next_fence
            ));
        }
    }

    #[test]
    fn unavailable_seat_acknowledges_focus_without_binding_real_output() {
        let mut engine = Engine::default();
        let mut backend = FailingOutput {
            seat_blocked: true,
            reject_prepare: true,
            ..Default::default()
        };
        let (send, receive) = mpsc::channel();
        let now = Instant::now();
        handle(
            &mut engine,
            &mut backend,
            &send,
            InputCommand::BeginFocus {
                generation: 7,
                seat_sequence: None,
            },
            now,
        );
        handle(
            &mut engine,
            &mut backend,
            &send,
            InputCommand::ConfirmFocus {
                seat_sequence: None,
                generation: 7,
                target: Target::Disabled,
                preset: Preset::default(),
                keyboard_capture: Some(4),
            },
            now,
        );
        assert!(matches!(
            receive.try_iter().collect::<Vec<_>>().as_slice(),
            [
                InputEvent::Stopped { generation: 7 },
                InputEvent::KeyboardPadReset {
                    generation: 7,
                    token: 4
                },
                InputEvent::FocusReady { generation: 7 },
            ]
        ));
        assert_eq!(engine.target, Target::Disabled);
        assert!(backend.sent.is_empty());
    }

    #[test]
    fn old_confirmation_and_queued_begin_cannot_bind_the_recovered_seat() {
        let mut engine = Engine::default();
        let mut backend = FailingOutput {
            seat_sequence: Some(1),
            ..Default::default()
        };
        let (send, _) = mpsc::channel();
        let now = Instant::now();
        let begin = |generation, seat_sequence| InputCommand::BeginFocus {
            generation,
            seat_sequence,
        };
        let confirm = |generation, seat_sequence| InputCommand::ConfirmFocus {
            generation,
            seat_sequence,
            target: Target::Game { window: 42 },
            preset: Preset::mapped_xbox(),
            keyboard_capture: None,
        };
        handle(&mut engine, &mut backend, &send, begin(7, Some(1)), now);
        backend.seat_blocked = true;
        backend.seat_sequence = None;
        fault(
            &mut engine,
            &mut backend,
            &send,
            OutputLoss::SeatUnavailable,
        );
        engine.pending = true;
        backend.seat_blocked = false;
        backend.seat_sequence = Some(3);
        handle(&mut engine, &mut backend, &send, confirm(7, Some(1)), now);
        handle(&mut engine, &mut backend, &send, begin(8, Some(1)), now);
        handle(&mut engine, &mut backend, &send, confirm(8, Some(3)), now);
        assert_eq!(backend.prepared, 0);
        assert_eq!(engine.target, Target::Disabled);
        handle(&mut engine, &mut backend, &send, begin(9, Some(3)), now);
        handle(&mut engine, &mut backend, &send, confirm(9, Some(3)), now);
        assert_eq!(backend.prepared, 1);
        assert_eq!(engine.target, Target::Game { window: 42 });
    }

    #[derive(Default)]
    struct FailingOutput {
        reject_prepare: bool,
        seat_blocked: bool,
        seat_sequence: Option<u64>,
        prepared: usize,
        reject_verify: bool,
        reject_next_flush: bool,
        target_lost_on_flush: Option<OutputLoss>,
        reject_next_fence: bool,
        gamepad_stopping: bool,
        fences: usize,
        sent: Vec<OutputEvent>,
        gamepad_open: bool,
        gamepad_active: bool,
        reject_next_pad_stop: bool,
    }

    impl Backend for FailingOutput {
        fn poll(&mut self, _: Instant, _: Option<Button>, _: &mut Batch) {}

        fn seat_authorized(&self) -> bool {
            !self.seat_blocked
        }

        fn active_seat_sequence(&self) -> Option<u64> {
            self.seat_sequence
        }

        fn prepare(&mut self, _: Target, _: OutputMode) -> Result<(), OutputLoss> {
            self.prepared += 1;
            if self.reject_prepare {
                Err("prepare failed".into())
            } else {
                Ok(())
            }
        }

        fn output(&mut self, event: OutputEvent) -> Result<(), OutputLoss> {
            self.sent.push(event);
            Ok(())
        }

        fn verify_focus(&self) -> Result<(), OutputLoss> {
            if self.reject_verify {
                Err("focus changed after prepare".into())
            } else {
                Ok(())
            }
        }

        fn flush(&mut self) -> Result<(), OutputLoss> {
            if std::mem::take(&mut self.reject_next_flush) {
                Err("flush failed".into())
            } else if let Some(reason) = self.target_lost_on_flush.take() {
                Err(reason)
            } else {
                Ok(())
            }
        }

        fn fence(&mut self) -> Result<(), OutputLoss> {
            self.fences += 1;
            if std::mem::take(&mut self.reject_next_fence) {
                return Err("emergency neutralization failed".into());
            }
            Ok(())
        }

        fn gamepad_quiet(&self) -> bool {
            !self.gamepad_stopping && !self.gamepad_active
        }

        fn gamepad_settled(&self) -> bool {
            !self.gamepad_stopping
        }

        fn managed_sources(&self) -> Option<[u64; 2]> {
            self.gamepad_open.then_some([1, 2])
        }

        fn open_gamepad(&mut self, _pad: Arc<Gamepad>) -> Result<(), OutputLoss> {
            self.gamepad_open = true;
            Ok(())
        }

        fn close_gamepad(&mut self) -> Result<(), OutputLoss> {
            self.gamepad_open = false;
            self.stop_test_gamepad()
        }

        fn update_gamepad(
            &mut self,
            wanted: bool,
            released: bool,
            _now: Instant,
        ) -> Result<Option<bool>, OutputLoss> {
            if self.gamepad_active && !wanted {
                self.stop_test_gamepad()?;
            } else if self.gamepad_open && wanted && released {
                self.gamepad_active = true;
            }
            Ok((!self.gamepad_stopping).then_some(self.gamepad_active))
        }
    }

    impl FailingOutput {
        fn stop_test_gamepad(&mut self) -> Result<(), OutputLoss> {
            self.gamepad_active = false;
            if std::mem::take(&mut self.reject_next_pad_stop) {
                return Err("Xbox neutralization failed".into());
            }
            Ok(())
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
            InputCommand::BeginFocus {
                generation: 9,
                seat_sequence: None,
            },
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
    fn menu_suspend_acknowledges_only_after_neutralization() {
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

    fn assert_loss(events: &Receiver<InputEvent>, generation: u64, diagnostic: &str) {
        let events: Vec<_> = events.try_iter().collect();
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(
                    event,
                    InputEvent::OutputLost { .. } | InputEvent::Error { .. }
                ))
                .cloned()
                .collect::<Vec<_>>(),
            [InputEvent::OutputLost {
                generation,
                reason: diagnostic.into(),
            }],
        );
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
                    seat_sequence: None,
                    generation: 7,
                    target: Target::Game { window: 46 },
                    preset: Preset::mapped_xbox(),
                    keyboard_capture: Some(token),
                },
                now,
            );
            let observed: Vec<_> = events.try_iter().collect();
            assert_eq!(engine.target, Target::Disabled);
            assert!(!engine.pending && !engine.keyboard_captured());
            assert_eq!(backend.fences, 1);
            assert!(observed.contains(&InputEvent::OutputLost {
                generation: 7,
                reason: diagnostic.into(),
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
                InputCommand::RouteGamepad {
                    generation: 7,
                    request: 1,
                    pad: Some(Gamepad::test_handle()),
                },
                now,
            );
            assert!(!backend.gamepad_active);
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
        for preset in [Preset::desktop(), Preset::mapped_xbox()] {
            let mapped = preset.mode == OutputMode::MappedXbox;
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
                InputCommand::BeginFocus {
                    generation: 2,
                    seat_sequence: None,
                },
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
                    seat_sequence: None,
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
                InputCommand::RouteGamepad {
                    generation: 2,
                    request: 1,
                    pad: Some(Gamepad::test_handle()),
                },
                now,
            );
            assert!(!backend.gamepad_active);
            let _ = events.try_iter().count();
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
            sync_gamepad(&mut engine, &mut backend, now, true).unwrap();
            assert!(!backend.gamepad_active);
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
            sync_gamepad(&mut engine, &mut backend, now, true).unwrap();
            assert_eq!(backend.gamepad_active, mapped);
            if !mapped {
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
                seat_sequence: None,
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
            InputCommand::BeginFocus {
                generation: 8,
                seat_sequence: None,
            },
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
    fn an_invalid_old_target_is_fenced_before_acknowledging_the_new_handoff() {
        let now = Instant::now();
        for reason in [OutputLoss::TargetGone, OutputLoss::FocusChanged] {
            for failed_cleanup in [false, true] {
                let (send, events) = mpsc::channel();
                let (mut engine, mut backend) = held_button(now);
                drain(&mut engine, &mut backend, &send).unwrap();
                backend.target_lost_on_flush = Some(reason.clone());
                backend.reject_next_fence = failed_cleanup;
                handle(
                    &mut engine,
                    &mut backend,
                    &send,
                    InputCommand::BeginFocus {
                        generation: 8,
                        seat_sequence: None,
                    },
                    now,
                );
                if failed_cleanup {
                    assert_loss(&events, 8, "emergency neutralization failed");
                    assert!(!engine.pending);
                } else {
                    assert_eq!(backend.fences, 1);
                    assert_eq!(
                        events.try_iter().collect::<Vec<_>>(),
                        [InputEvent::Stopped { generation: 8 }],
                    );
                    assert!(engine.pending);
                    handle(
                        &mut engine,
                        &mut backend,
                        &send,
                        InputCommand::ConfirmFocus {
                            seat_sequence: None,
                            generation: 8,
                            target: Target::Game { window: 94 },
                            preset: Preset::desktop(),
                            keyboard_capture: None,
                        },
                        now,
                    );
                    assert_eq!(
                        events.try_iter().collect::<Vec<_>>(),
                        [InputEvent::FocusReady { generation: 8 }],
                    );
                }
            }
        }
    }

    #[test]
    fn cleanup_failure_takes_precedence_over_normal_target_loss() {
        let (send, events) = mpsc::channel();
        let (mut engine, mut backend) = held_button(Instant::now());
        backend.reject_next_pad_stop = true;
        backend.reject_next_fence = true;
        fault(&mut engine, &mut backend, &send, OutputLoss::TargetGone);
        assert_loss(&events, 7, "Xbox neutralization failed");
        assert_eq!(backend.fences, 1);
        assert_eq!(engine.target, Target::Disabled);
    }

    #[test]
    fn gamepad_stop_defers_receipts_and_retires_old_generations() {
        let now = Instant::now();
        let (send, events) = mpsc::channel();
        let mut engine = Engine::default();
        let mut backend = FailingOutput {
            gamepad_stopping: true,
            ..Default::default()
        };
        assert!(engine.begin_focus(7));
        engine.event(InputEvent::FocusReady { generation: 7 });
        drain(&mut engine, &mut backend, &send).unwrap();
        assert!(events.try_recv().is_err());

        handle(
            &mut engine,
            &mut backend,
            &send,
            InputCommand::BeginFocus {
                generation: 8,
                seat_sequence: None,
            },
            now,
        );
        assert!(events.try_recv().is_err());
        backend.gamepad_stopping = false;
        drain(&mut engine, &mut backend, &send).unwrap();
        assert_eq!(
            events.try_iter().collect::<Vec<_>>(),
            [InputEvent::Stopped { generation: 8 }],
        );
    }

    #[test]
    fn invalid_configuration_preserves_its_error_kind_and_the_output_lease() {
        let now = Instant::now();
        let (send, events) = mpsc::channel();
        let (mut engine, mut backend) = held_button(now);
        drain(&mut engine, &mut backend, &send).unwrap();
        let mut preset = Preset::desktop();
        preset.fn_button = Some(Button::Home);
        handle(
            &mut engine,
            &mut backend,
            &send,
            InputCommand::SetPreset(preset),
            now,
        );
        handle(
            &mut engine,
            &mut backend,
            &send,
            InputCommand::SetCalibration {
                device: 1,
                axis: Axis::LeftX,
                calibration: AxisCalibration::default(),
            },
            now,
        );
        let observed = events.try_iter().collect::<Vec<_>>();
        assert!(matches!(
            observed.as_slice(),
            [
                InputEvent::Error {
                    kind: InputErrorKind::Preset,
                    ..
                },
                InputEvent::Error {
                    kind: InputErrorKind::Calibration,
                    ..
                },
            ]
        ));
        assert_eq!(engine.target, Target::Game { window: 46 });
        assert_eq!(backend.fences, 0);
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
            editor: None,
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
    fn private_route_updates_wait_for_neutralization_and_never_reuse_an_old_instance() {
        let now = Instant::now();
        let (send, events) = mpsc::channel();
        let mut engine = Engine::default();
        let mut backend = FailingOutput::default();
        let mut table = InputRoutes::new(1);
        let foreground = InputOwner {
            layer: InputLayer::Foreground,
            instance: 1,
        };
        let keyboard = InputOwner {
            layer: InputLayer::Keyboard,
            instance: 2,
        };
        let snapshot = |table: &InputRoutes| InputCommand::SetRoutes {
            generation: 7,
            routes: Box::new(table.clone()),
        };
        table
            .set(foreground, &[InputRule::receive(InputMask::ALL)])
            .unwrap();
        engine.begin_focus(7);
        handle(&mut engine, &mut backend, &send, snapshot(&table), now);
        engine
            .confirm_focus(7, Target::Game { window: 46 }, Preset::mapped_xbox(), None)
            .unwrap();
        handle(
            &mut engine,
            &mut backend,
            &send,
            InputCommand::RouteGamepad {
                generation: 7,
                request: 1,
                pad: Some(Gamepad::test_handle()),
            },
            now,
        );
        sync_gamepad(&mut engine, &mut backend, now, true).unwrap();
        drain(&mut engine, &mut backend, &send).unwrap();
        let _ = events.try_iter().count();
        assert!(backend.gamepad_active);
        table.revision = 2;
        handle(&mut engine, &mut backend, &send, snapshot(&table), now);
        assert!(backend.gamepad_active);
        assert_eq!(
            events.try_recv().unwrap(),
            InputEvent::RoutesReady {
                generation: 7,
                revision: 2
            }
        );
        table.revision = 3;
        table
            .set(keyboard, &[InputRule::receive(InputMask::GAMEPAD)])
            .unwrap();
        backend.gamepad_stopping = true;
        handle(&mut engine, &mut backend, &send, snapshot(&table), now);
        assert!(!backend.gamepad_active);
        assert!(!events
            .try_iter()
            .any(|e| matches!(e, InputEvent::RoutesReady { .. })));
        table.revision = 4;
        handle(&mut engine, &mut backend, &send, snapshot(&table), now);
        backend.gamepad_stopping = false;
        drain(&mut engine, &mut backend, &send).unwrap();
        assert_eq!(
            events.try_iter().collect::<Vec<_>>(),
            [InputEvent::RoutesReady {
                generation: 7,
                revision: 4
            }]
        );
        table.revision = 5;
        table.disable(keyboard).unwrap();
        table
            .set(
                InputOwner {
                    instance: 2,
                    ..foreground
                },
                &[InputRule::receive(InputMask::ALL)],
            )
            .unwrap();
        handle(&mut engine, &mut backend, &send, snapshot(&table), now);
        sync_gamepad(&mut engine, &mut backend, now, true).unwrap();
        assert!(!backend.gamepad_open);
        assert!(!backend.gamepad_active);
    }

    #[test]
    fn failed_private_neutralization_never_delivers_queued_capture_actions() {
        let now = Instant::now();
        let (send, events) = mpsc::channel();
        let mut engine = Engine::default();
        let mut backend = FailingOutput::default();
        assert!(engine.begin_focus(7));
        engine
            .confirm_focus(7, Target::Game { window: 46 }, Preset::mapped_xbox(), None)
            .unwrap();
        handle(
            &mut engine,
            &mut backend,
            &send,
            InputCommand::RouteGamepad {
                generation: 7,
                request: 1,
                pad: Some(Gamepad::test_handle()),
            },
            now,
        );
        sync_gamepad(&mut engine, &mut backend, now, true).unwrap();
        let _ = events.try_iter().count();
        backend.reject_next_pad_stop = true;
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
        assert!(observed.contains(&InputEvent::OutputLost {
            generation: 7,
            reason: "Xbox neutralization failed".into(),
        }));
        assert!(observed.contains(&InputEvent::KeyboardPadReset {
            generation: 7,
            token: 14
        }));
        assert!(!observed
            .iter()
            .any(|event| matches!(event, InputEvent::Error { .. })));
        assert!(!observed
            .iter()
            .any(|event| matches!(event, InputEvent::KeyboardCaptureReady { .. })));
        assert_eq!(engine.target, Target::Disabled);
        assert!(!backend.gamepad_open);
        assert!(!engine.keyboard_captured());
    }
}
