//! Use the same fixture in both trees, alternating A/B then B/A for at
//! least three rounds per version. Build outside the measurement interval.
//! `cargo test --locked --release -p wdeck-input --lib --no-run --message-format=json`
//! emits the test executable path. For arm64 add `--target aarch64-unknown-linux-gnu`
//! and use the matching linker and target runtime.
//!
//! Run `<test> tests::replay:: --ignored --nocapture --test-threads=1` without
//! devices. For isolated kernel runs only, set WDECK_TEST_UINPUT=1 and
//! WDECK_XBOX_MEASURE=1 and run each tests::native::kernel_xbox_handoffs
//! and tests::native::kernel_xbox_mapped_handoffs with --exact instead.
//! Require five seconds each of idle, axis and six-axes, 1250 + 7500 checked
//! axis changes, 64 verified edges and 500 timed readbacks per layout.
//! Report scheduler wakeups only when enabled. Voluntary switches are separate.
//! Keep allocator instrumentation separate from CPU and latency measurements.
use super::*;
use std::thread;

pub(super) mod load;

const WAIT: Duration = Duration::from_secs(3);

#[test]
#[ignore = "release input replay"]
fn chords() {
    for mapped in [false, true] {
        let mut engine = Engine::default();
        let now = Instant::now();
        let mut preset = if mapped {
            Preset::mapped_xbox()
        } else {
            Preset::desktop()
        };
        preset.bindings.insert(
            Button::West,
            Binding::Chord {
                keys: vec![Key::Control, Key::S],
            },
        );
        attach(&mut engine, 1, vec![], [0.; 6], now);
        focus(&mut engine, GAME, preset);
        if mapped {
            engine.set_mapped_sources(Some([1, 2]));
            engine.private_route.request = Some(1);
            engine.set_mapped_active(true);
        }
        engine.effects.clear();
        let mut press = || {
            button(&mut engine, 1, Button::West, true, now);
            button(&mut engine, 1, Button::West, false, now);
            let keys = engine.effects.drain(..).map(|effect| match effect {
                Effect::Output(output) => output,
                Effect::KeyboardOutput { key: k, pressed } => key(k, pressed),
                Effect::Event(e) | Effect::Shortcut { event: e, .. } => {
                    panic!("unexpected event {e:?}")
                }
            });
            assert!(keys.eq([
                key(Key::Control, true),
                key(Key::S, true),
                key(Key::S, false),
                key(Key::Control, false)
            ]));
        };
        for _ in 0..100 {
            press();
        }
        let start = Instant::now();
        for _ in 0..10_000 {
            press();
        }
        println!(
            "chord mapped={mapped} pairs=10000 elapsed_us={}",
            start.elapsed().as_micros()
        );
    }
}

fn connect(id: u64) -> PhysicalEvent {
    PhysicalEvent::Connect {
        info: DeviceInfo {
            id,
            name: "replay".into(),
            path: "synthetic".into(),
            buttons: Button::ALL.to_vec(),
            axes: Axis::ALL.to_vec(),
        },
        held: vec![],
        axes: [0.; 6],
    }
}

fn activate(w: &InputWorker, target: Target, preset: Preset) {
    w.send(InputCommand::BeginFocus {
        generation: 1,
        seat_sequence: None,
    })
    .unwrap();
    assert_eq!(
        w.events.recv_timeout(WAIT).unwrap(),
        InputEvent::Stopped { generation: 1 }
    );
    w.send(InputCommand::ConfirmFocus {
        generation: 1,
        seat_sequence: None,
        target,
        preset,
        keyboard_capture: None,
    })
    .unwrap();
    assert_eq!(
        w.events.recv_timeout(WAIT).unwrap(),
        InputEvent::FocusReady { generation: 1 }
    );
}

#[test]
#[ignore = "five second simulated pointer load"]
fn pointer() {
    let (w, tx, outputs) = spawn_simulated().unwrap();
    activate(&w, GAME, Preset::desktop());
    tx.send(connect(1)).unwrap();
    assert!(matches!(
        w.events.recv_timeout(WAIT).unwrap(),
        InputEvent::DeviceAdded(_)
    ));
    tx.send(PhysicalEvent::Axis {
        device: 1,
        axis: Axis::LeftX,
        raw: 24000,
        normalized: 0.75,
    })
    .unwrap();
    let movement = || {
        assert!(matches!(outputs.recv_timeout(WAIT).unwrap(), OutputEvent::Move(dx, 0) if dx > 0));
    };
    movement();
    let mut gaps = Vec::with_capacity(1500);
    load::phase("simulated-pointer", |start| {
        let mut last = start;
        while start.elapsed() < Duration::from_secs(5) {
            movement();
            let now = Instant::now();
            gaps.push((now - last).as_micros());
            last = now;
        }
    });
    gaps.sort_unstable();
    let n = gaps.len();
    println!(
        "pointer output_intervals={n} p50_us={} p95_us={} p99_us={}",
        gaps[n / 2],
        gaps[n * 95 / 100],
        gaps[n * 99 / 100]
    );
    w.send(InputCommand::Shutdown).unwrap();
    w.thread.join().unwrap();
    assert!(w.events.try_iter().next().is_none());
}

// Input send to final receive, including the simulated backend's poll wait.
// This is an end-to-end count, not a measurement of individual channel depth.
fn backlog(label: &str, sent: &[Instant], received: &[Instant], resume: Instant) {
    assert_eq!(sent.len(), received.len());
    let mut peak = 0;
    let mut oldest = Duration::ZERO;
    let mut recovery = None;
    for (i, &end) in received.iter().enumerate() {
        let pending = sent.partition_point(|&t| t <= end) - i;
        peak = peak.max(pending);
        oldest = oldest.max(end - sent[i]);
        if end >= resume && pending == 1 {
            recovery.get_or_insert(end - resume);
        }
    }
    println!(
        "{label} count={} pending_peak={peak} oldest_us={} drain_after_resume_us={}",
        sent.len(),
        oldest.as_micros(),
        recovery.unwrap().as_micros()
    );
}

#[test]
#[ignore = "simulated calibration, stalled receiver and command burst"]
fn backlog_and_reconnect() {
    let (w, tx, outputs) = spawn_simulated().unwrap();
    activate(&w, UI, Preset::desktop());
    tx.send(connect(1)).unwrap();
    assert!(matches!(
        w.events.recv_timeout(WAIT).unwrap(),
        InputEvent::DeviceAdded(_)
    ));
    let observation = Observation {
        device: 1,
        generation: 1,
    };
    // Install the same foreground owner twice. The second receipt fences
    // StartObservation without allowing a sample to race ahead of it.
    for revision in 1..=2 {
        if revision == 2 {
            w.send(InputCommand::StartObservation {
                generation: 1,
                observation,
            })
            .unwrap();
        }
        let mut routes = InputRoutes::new(revision);
        routes
            .set(
                InputOwner {
                    layer: InputLayer::Foreground,
                    instance: 1,
                },
                &[InputRule::receive(InputMask::ALL)],
            )
            .unwrap();
        w.send(InputCommand::SetRoutes {
            generation: 1,
            routes: Box::new(routes),
        })
        .unwrap();
        assert_eq!(
            w.events.recv_timeout(WAIT).unwrap(),
            InputEvent::RoutesReady {
                generation: 1,
                revision
            }
        );
    }
    let InputWorker {
        commands,
        events,
        thread: worker,
    } = w;
    let reports = 1250;
    // Six complete ramps also cross both digital trigger thresholds.
    let count = reports * 6 + 2 + 6 * 4;
    let start = Instant::now();
    let producer = thread::spawn(move || {
        let mut sent = Vec::with_capacity(count);
        let mut samples = Vec::with_capacity(count);
        let mut triggers = [false; 2];
        let thresholds = TriggerConfig::default();
        let mut send = |sample| {
            let at = Instant::now();
            sent.push(at);
            samples.push(sample);
            tx.send(PhysicalEvent::Timed {
                device: 1,
                at,
                sample,
            })
            .unwrap();
            let DeviceSample::Axis {
                axis, normalized, ..
            } = sample
            else {
                return;
            };
            let (held, button) = match axis {
                Axis::LeftTrigger => (&mut triggers[0], Button::LeftTrigger),
                Axis::RightTrigger => (&mut triggers[1], Button::RightTrigger),
                _ => return,
            };
            if !*held && normalized >= thresholds.press || *held && normalized <= thresholds.release
            {
                *held = !*held;
                sent.push(at);
                samples.push(DeviceSample::Button {
                    button,
                    pressed: *held,
                });
            }
        };
        for n in 0..reports {
            if n == 12 || n == 120 {
                send(DeviceSample::Button {
                    button: Button::South,
                    pressed: n == 12,
                });
            }
            for &axis in Axis::ALL {
                let raw = (n % 200 + 1) as i32;
                send(DeviceSample::Axis {
                    axis,
                    raw,
                    normalized: raw as f32 / 255.,
                });
            }
            thread::sleep(
                (start + Duration::from_millis((n as u64 + 1) * 4))
                    .saturating_duration_since(Instant::now()),
            );
        }
        (sent, samples, tx)
    });
    let mut received = Vec::with_capacity(count);
    let mut actual = Vec::with_capacity(count);
    thread::sleep(Duration::from_millis(600));
    let resume = Instant::now();
    for _ in 0..count {
        let event = events.recv_timeout(WAIT).unwrap();
        received.push(Instant::now());
        let InputEvent::Observed {
            observation: tag,
            sample,
        } = event
        else {
            panic!("{event:?}")
        };
        assert_eq!(tag, observation);
        actual.push(sample);
    }
    let (sent, expected, tx) = producer.join().unwrap();
    for (i, (a, b)) in actual.iter().zip(&expected).enumerate() {
        assert_eq!(a, b, "sample {i}");
    }
    backlog("sample_to_receiver", &sent, &received, resume);

    load::resources("before-reconnect");
    tx.send(PhysicalEvent::Resynchronized {
        device: 1,
        held: vec![],
        axes: [0.; 6],
    })
    .unwrap();
    assert_eq!(
        events.recv_timeout(WAIT).unwrap(),
        InputEvent::ObservationLost(observation)
    );
    tx.send(PhysicalEvent::Disconnect { device: 1 }).unwrap();
    assert_eq!(
        events.recv_timeout(WAIT).unwrap(),
        InputEvent::DeviceRemoved { device: 1 }
    );
    for id in 2..=33 {
        tx.send(connect(id)).unwrap();
        assert!(
            matches!(events.recv_timeout(WAIT).unwrap(),InputEvent::DeviceAdded(info) if info.id == id)
        );
        if id == 33 {
            break;
        }
        tx.send(PhysicalEvent::Disconnect { device: id }).unwrap();
        assert_eq!(
            events.recv_timeout(WAIT).unwrap(),
            InputEvent::DeviceRemoved { device: id }
        );
    }
    load::resources("after-reconnect");
    let mut sent = Vec::with_capacity(4096);
    let mut received = Vec::with_capacity(4096);
    for generation in 2..=4097 {
        sent.push(Instant::now());
        commands
            .send(InputCommand::BeginFocus {
                generation,
                seat_sequence: None,
            })
            .unwrap();
    }
    let resume = Instant::now();
    for generation in 2..=4097 {
        assert_eq!(
            events.recv_timeout(WAIT).unwrap(),
            InputEvent::Stopped { generation }
        );
        received.push(Instant::now());
    }
    backlog("command_to_receipt", &sent, &received, resume);
    commands.send(InputCommand::Shutdown).unwrap();
    worker.join().unwrap();
    assert!(events.try_iter().next().is_none());
    assert!(outputs.try_iter().next().is_none());
}
