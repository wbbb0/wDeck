use super::*;

fn with_idle(check: impl FnOnce(&mut Core) -> Result<()>) -> Result<()> {
    ensure!(enabled("WD_ISOLATED"), "isolated checks only");
    let temp = tempfile::tempdir()?;
    let (signals, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(pages::fixture_paths(temp.path())?, false, signals, updates)?;
    pages::present_actor(&mut core, Role::Home)?;
    core.ui.fixture_window(Role::Home, Role::Home.app_id());
    core.managed = true;
    core.monitor
        .controller_nodes
        .insert("inputplumber:xb360".into(), 1);
    core.monitor
        .controller_nodes
        .insert("inputplumber:keyboard".into(), 2);
    let now = Instant::now();
    let idle = &mut core.control.idle;
    idle.settings.enabled = true;
    idle.settings.battery_display = 60;
    idle.probe_at = Some(now);
    idle.coverage = Some(wdeck_input::ActivityCoverage {
        observed_at: now,
        reliable: true,
        direct: true,
        proxy: false,
    });
    idle.display.dark = true;
    idle.display.gate_closed = true;
    core.idle_power(now, power(Some(false)));
    core.control.idle.probe = Some(SeatPlayback {
        active: true,
        playing: Some(false),
    });
    let result = check(&mut core);
    core.managed = false;
    result
}

fn power(plugged: Option<bool>) -> wdeck_device::PowerState {
    wdeck_device::PowerState {
        plugged,
        ..Default::default()
    }
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_delayed_volume_press_does_not_survive_bridge_recovery() -> Result<()> {
    use hardware::Button;
    with_idle(|core| {
        let pending = core.workers.fixture_audio();
        let now = || clock_time(libc::CLOCK_BOOTTIME).unwrap();
        core.control.snapshot.output_volume = Some(wdeck_device::AudioReading {
            target: audio::tests::target(47),
            level: wdeck_device::AudioLevel {
                percent: 20,
                muted: false,
            },
        });
        let dark = now();
        core.chassis(Button::VolumePress(true, dark))?;
        core.idle_main(MainReply::Woke(false))?;
        // Independent activity can complete the wake before the pipe delivers a press.
        core.chassis(Button::VolumePress(true, dark))?;
        core.chassis(Button::VolumeRepeat(now()))?;
        assert!(pending.try_recv().is_err());
        core.chassis(Button::VolumePress(true, now()))?;
        core.chassis(Button::VolumeStop)?;
        let Work::VolumeStep { permit, .. } = pending.try_recv()? else {
            panic!("expected first step");
        };
        let permit = permit.unwrap();
        assert!(permit.live());
        core.chassis(Button::PowerLost)?;
        core.chassis(Button::PowerReady)?;
        assert!(!permit.live());
        core.chassis(Button::VolumeRepeat(now()))?;
        assert!(pending.try_recv().is_err());
        let step = |direction| -> Result<audio::StepPermit> {
            let Work::VolumeStep {
                up,
                permit: Some(p),
                ..
            } = pending.try_recv()?
            else {
                panic!("expected physical volume step");
            };
            assert_eq!(up, direction);
            Ok(p)
        };
        core.chassis(Button::VolumePress(false, now()))?;
        let tap = step(false)?;
        core.chassis(Button::VolumeRepeat(now() - Duration::from_secs(1)))?;
        assert!(pending.try_recv().is_err());
        for _ in 0..100 {
            core.chassis(Button::VolumeRepeat(now()))?;
        }
        let repeat = step(false)?;
        assert!(pending.try_recv().is_err());
        core.chassis(Button::VolumeStop)?;
        assert!(tap.live() && !repeat.live());
        for up in [true, true, false, true] {
            core.chassis(Button::VolumePress(up, now()))?;
            core.chassis(Button::VolumeStop)?;
            assert_eq!(step(up)?.scope, tap.scope);
        }
        core.control.idle.display.dark = true;
        core.idle_sync_main()?;
        core.idle_main(MainReply::Woke(false))?;
        assert!(!tap.live());
        core.chassis(Button::VolumePress(true, now()))?;
        let tap = step(true)?;
        core.chassis(Button::VolumeLost)?;
        assert!(!tap.live());
        core.volume_step(false, None);
        assert!(matches!(
            pending.try_recv()?,
            Work::VolumeStep {
                up: false,
                permit: None,
                ..
            }
        ));
        core.chassis(Button::VolumeRepeat(now()))?;
        assert!(pending.try_recv().is_err());
        Ok(())
    })
}

fn close_host(core: &mut Core, role: Role, seq: u64, ticket: u64) -> Result<()> {
    core.request(
        role,
        core.ui.epoch(role).unwrap(),
        Request {
            generation: 0,
            seq,
            command: Command::MainInputClosed { ticket },
        },
    )
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_unknown_power_does_not_wake_a_dark_panel() -> Result<()> {
    with_idle(|core| {
        core.idle_tick()?;
        assert_eq!(core.control.idle.diagnostic.unwrap().display, 0);
        core.work(workers::Update::Local(Instant::now(), Default::default()))?;
        core.idle_tick()?;
        assert_eq!(core.control.snapshot.power.plugged, None);
        assert!(core.control.idle.display.wake.is_none());
        assert!(core.control.idle.blocked);

        let t = Instant::now();
        let seat = core.monitor.seat.power_seat().unwrap();
        let probe = |sampled_at, plugged| {
            workers::Update::IdleProbe(
                seat.clone(),
                Probe {
                    started_at: sampled_at,
                    sampled_at,
                    active: true,
                    playing: Some(false),
                    power: power(plugged),
                },
            )
        };
        let local = |at, plugged| {
            workers::Update::Local(
                at,
                wdeck_device::LocalStatus {
                    power: power(plugged),
                    ..Default::default()
                },
            )
        };
        let at = |n| t + Duration::from_millis(n);
        core.work(probe(at(2), Some(false)))?;
        core.work(local(at(1), Some(true)))?;
        core.idle_tick()?;
        assert_eq!(core.control.snapshot.power.plugged, Some(false));
        assert!(!core.control.idle.blocked);
        assert!(core.control.idle.last >= t);
        assert!(core.control.idle.display.wake.is_none());

        core.work(local(at(4), None))?;
        core.work(probe(at(3), Some(true)))?;
        core.idle_tick()?;
        assert_eq!(core.control.snapshot.power.plugged, None);
        assert!(core.control.idle.display.wake.is_none());
        core.work(probe(at(5), Some(true)))?;
        core.idle_tick()?;
        assert_eq!(core.control.idle.display.wake, Some(Wake::Running));
        core.idle_main(MainReply::Woke(false))?;
        core.control.idle.display.dark = true;
        core.work(local(at(6), Some(true)))?;
        core.idle_tick()?;
        assert!(core.control.idle.display.wake.is_none());
        Ok(())
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_local_power_cannot_supersede_seat_or_playback() -> Result<()> {
    with_idle(|core| {
        let t = Instant::now();
        let at = |n| t + Duration::from_millis(n);
        let seat = core.monitor.seat.power_seat().unwrap();
        let probe = |n, active, playing| {
            workers::Update::IdleProbe(
                seat.clone(),
                Probe {
                    started_at: at(n),
                    sampled_at: at(n),
                    active,
                    playing,
                    power: power(Some(true)),
                },
            )
        };
        core.work(workers::Update::Local(
            at(5100),
            wdeck_device::LocalStatus {
                power: power(Some(false)),
                ..Default::default()
            },
        ))?;
        for (n, active, playing) in [
            (4800, false, Some(false)),
            (4900, true, None),
            (5000, true, Some(true)),
        ] {
            core.work(probe(n, active, playing))?;
            core.work(probe(n - 1, true, Some(false)))?;
            core.idle_tick()?;
            let idle = &core.control.idle;
            assert_eq!(core.control.snapshot.power.plugged, Some(false));
            assert!(idle.blocked);
            let latest = idle.fresh_probe(Instant::now()).unwrap();
            assert_eq!((latest.active, latest.playing), (active, playing));
            assert_eq!(idle.display.wake.is_some(), playing == Some(true));
        }
        core.control.idle.seat_changed(false, at(5200));
        core.control.idle.seat_changed(true, at(5300));
        core.work(probe(5250, true, Some(false)))?;
        assert!(core.control.idle.probe.is_none());
        core.work(probe(5400, true, Some(false)))?;
        assert!(core.control.idle.probe.is_some());
        let offset = core.control.idle.suspend_offset + Duration::from_secs(2);
        assert!(core.control.idle.observe_resume(offset, at(5500)));
        core.work(probe(5450, true, Some(false)))?;
        assert!(core.control.idle.probe.is_none());
        Ok(())
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_cancelled_gate_drains_while_seat_is_lost() -> Result<()> {
    with_idle(|core| {
        let idle = &mut core.control.idle;
        idle.display.dark = false;
        idle.display.blank = Some(Blank::Gate {
            expected: idle.generation.load(Ordering::Acquire),
            plugged: false,
        });
        core.monitor.seat = scene::SeatEvidence::new(true);
        core.input(InputEvent::MainGate { awake: false })?;
        assert!(!core.control.idle.input_blocked());
        assert!(!core.control.idle.display.gate_closed);
        Ok(())
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_sleep_reply_is_not_resume() -> Result<()> {
    with_idle(|core| {
        for accepted in [false, true] {
            let idle = &mut core.control.idle;
            idle.sleeping = Some(PendingSleep::new(idle.suspend_offset));
            core.idle_sleep_report(SleepReply::Requested(accepted), true);
            assert!(core.control.idle.display.wake.is_none());
        }
        let idle = &mut core.control.idle;
        assert!(idle.sleep_in_progress(Instant::now()));
        let offset = idle.suspend_offset + Duration::from_secs(5);
        assert!(idle.observe_resume(offset, Instant::now()));
        assert!(!idle.sleep_in_progress(Instant::now()));
        assert!(idle.display.wake_due(Instant::now()));
        let wake = idle.display.wake;
        core.idle_power(Instant::now(), power(Some(true)));
        assert_eq!(core.control.idle.display.wake, wake);
        Ok(())
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_loss_of_evidence_does_not_substitute_for_activity() -> Result<()> {
    with_idle(|core| {
        core.control.idle.settings.enabled = false;
        core.work(workers::Update::Local(Instant::now(), Default::default()))?;
        core.idle_tick()?;
        assert!(core.control.idle.display.wake.is_none());
        core.control.idle.settings.enabled = true;
        core.idle_probe(Probe {
            active: true,
            playing: None,
            power: power(Some(false)),
            ..Default::default()
        });
        core.idle_tick()?;
        assert!(core.control.idle.blocked);
        core.focus.confirmed = false;
        core.control.idle.observed_at = Instant::now() - PROBE_VALID;
        core.input(InputEvent::DeviceRemoved { device: 2 })?;
        core.input(InputEvent::ActivityCoverage(
            wdeck_input::ActivityCoverage {
                observed_at: Instant::now(),
                reliable: false,
                direct: true,
                proxy: false,
            },
        ))?;
        core.idle_tick()?;
        assert!(core.control.idle.display.wake.is_none());
        assert!(core.control.idle.no_wake_since.is_none());
        core.chassis(hardware::Button::PowerReady)?;
        core.input(InputEvent::ActivityCoverage(
            wdeck_input::ActivityCoverage {
                observed_at: Instant::now(),
                reliable: true,
                direct: false,
                proxy: false,
            },
        ))?;
        core.idle_tick()?;
        assert!(core.control.idle.no_wake_since.is_none());
        core.chassis(hardware::Button::PowerLost)?;
        core.idle_tick()?;
        assert!(core.control.idle.no_wake_since.is_some());
        assert!(core.control.idle.display.wake.is_none());
        core.chassis(hardware::Button::PowerReady)?;
        core.chassis(hardware::Button::PowerCancel)?;
        core.idle_tick()?;
        assert!(core.control.idle.no_wake_since.is_none());
        core.chassis(hardware::Button::StockPower)?;
        core.idle_tick()?;
        assert!(core.control.idle.no_wake_since.is_some());
        core.control.idle.no_wake_since = Some(Instant::now() - COVERAGE_VALID);
        core.idle_tick()?;
        assert_eq!(core.control.idle.display.wake, Some(Wake::Running));
        Ok(())
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_gate_cancellation_running_wake_and_startup_recovery() -> Result<()> {
    with_idle(|core| {
        let idle = &mut core.control.idle;
        idle.display.dark = false;
        idle.display.blank = Some(Blank::Gate {
            expected: idle.generation.load(Ordering::Acquire),
            plugged: false,
        });
        core.input(InputEvent::Activity)?;
        assert!(core.control.idle.input_blocked());
        core.input(InputEvent::MainGate { awake: false })?;
        core.input(InputEvent::MainGate { awake: false })?;
        assert!(!core.control.idle.input_blocked());
        core.control.idle.last = Instant::now() - Duration::from_secs(61);
        core.idle_tick()?;
        assert!(matches!(
            core.control.idle.display.blank,
            Some(Blank::Gate { .. })
        ));
        core.input(InputEvent::MainGate { awake: true })?;
        assert!(matches!(
            core.control.idle.display.blank,
            Some(Blank::Gate { .. })
        ));
        let ticket = core.ui.main_input_ticket().unwrap();
        close_host(core, Role::Home, 1, ticket)?;
        assert!(matches!(
            core.control.idle.display.blank,
            Some(Blank::Gate { .. })
        ));
        core.input(InputEvent::MainGate { awake: false })?;
        assert_eq!(core.control.idle.display.blank, Some(Blank::Running));
        core.input(InputEvent::Activity)?;
        core.input(InputEvent::MainGate { awake: false })?;
        assert_eq!(core.control.idle.display.blank, Some(Blank::Running));
        assert_eq!(core.control.idle.display.wake, Some(Wake::Running));
        core.idle_main(MainReply::Blanked(true))?;
        core.idle_main(MainReply::Woke(true))?;
        assert!(core.control.idle.input_blocked());
        assert_eq!(core.ui.main_input_ticket(), Some(ticket));
        assert!(core
            .control
            .idle
            .display
            .wake_due(Instant::now() + WAKE_RETRY));
        core.idle_main(MainReply::Woke(false))?;
        assert!(!core.control.idle.input_blocked());
        assert!(core.ui.main_input_ticket().is_none());
        core.control.idle.settings.enabled = false;
        core.idle_main(MainReply::Recovery(true))?;
        core.idle_tick()?;
        assert!(core.control.idle.display.gate_closed);
        assert_eq!(core.control.idle.display.wake, Some(Wake::Running));
        core.idle_main(MainReply::Woke(false))?;
        assert!(!core.control.idle.display.gate_closed);
        Ok(())
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home and Shell"]
fn frame_actor_close_requires_all_main_clients_and_a_current_ack() -> Result<()> {
    with_idle(|core| {
        core.idle_main(MainReply::Woke(false))?;
        core.ui
            .start(&core.paths.bin, Role::Shell, &core.theme, &core.status)?;
        core.ui.fixture_window(Role::Shell, 820);
        core.focus.current.as_mut().unwrap().layer = Some(focus::Layer::keyboard(820));
        core.control.idle.last = Instant::now() - Duration::from_secs(61);
        core.idle_tick()?;
        let ticket = core.ui.main_input_ticket().unwrap();
        core.input(InputEvent::MainGate { awake: false })?;
        close_host(core, Role::Home, 1, ticket)?;
        assert!(matches!(
            core.control.idle.display.blank,
            Some(Blank::Hosts { .. })
        ));
        let old = core.ui.epoch(Role::Shell).unwrap();
        assert!(core.ui.lost(Role::Shell, old));
        core.ui
            .start(&core.paths.bin, Role::Shell, &core.theme, &core.status)?;
        core.ui.fixture_window(Role::Shell, 820);
        assert!(!core.ui.main_input_closed(Role::Shell, old, ticket));
        assert!(!core.ui.main_input_closed(Role::Bottom, old, ticket));
        close_host(core, Role::Shell, 1, ticket + 1)?;
        core.ui
            .standby_switcher(&core.paths.bin, &core.theme, &core.status)?;
        close_host(core, Role::Shell, 2, ticket)?;
        assert!(matches!(
            core.control.idle.display.blank,
            Some(Blank::Hosts { .. })
        ));
        close_host(core, Role::Switcher, 1, ticket)?;
        assert_eq!(core.control.idle.display.blank, Some(Blank::Running));
        core.idle_main(MainReply::Blanked(true))?;
        core.input(InputEvent::Activity)?;
        assert!(core.ui.main_input_ticket().is_some());
        core.idle_main(MainReply::Woke(false))?;
        assert!(core.ui.main_input_ticket().is_none());
        Ok(())
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_missing_host_receipt_or_lost_focus_cannot_hold_or_reuse_the_gate() -> Result<()> {
    with_idle(|core| {
        core.idle_main(MainReply::Woke(false))?;
        let mut prior = 0;
        for n in 1..=3 {
            core.focus.confirmed = true;
            core.control.idle.blocked = false;
            core.control.idle.last = Instant::now() - Duration::from_secs(61);
            core.idle_tick()?;
            let ticket = core.ui.main_input_ticket().unwrap();
            assert_ne!(ticket, prior);
            core.input(InputEvent::MainGate { awake: false })?;
            close_host(core, Role::Home, n, prior)?;
            let Some(Blank::Hosts { until, .. }) = &mut core.control.idle.display.blank else {
                panic!("missing host close");
            };
            match n {
                1 => *until = Instant::now(),
                2 => core.focus.confirmed = false,
                _ => core.input(InputEvent::Activity)?,
            }
            core.idle_tick()?;
            assert!(!core.control.idle.input_blocked());
            assert!(core.ui.main_input_ticket().is_none());
            prior = ticket;
        }
        Ok(())
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_confirmed_playback_and_external_foreground_can_wake() -> Result<()> {
    with_idle(|core| {
        core.focus.confirmed = false;
        core.focus.current.as_mut().unwrap().base.role = None;
        core.idle_tick()?;
        assert!(core.control.idle.display.wake.is_none());
        core.focus.confirmed = true;
        core.idle_tick()?;
        assert_eq!(core.control.idle.display.wake, Some(Wake::Running));
        core.idle_main(MainReply::Woke(false))?;
        core.focus.current.as_mut().unwrap().base.role = Some(Role::Home);
        core.control.idle.display.dark = true;
        core.control.idle.probe.as_mut().unwrap().playing = Some(true);
        core.idle_tick()?;
        assert_eq!(core.control.idle.display.wake, Some(Wake::Running));
        Ok(())
    })
}

#[test]
fn coverage_is_not_a_count_of_usable_sources() {
    let mut idle = State::default();
    let now = Instant::now();
    for (direct, proxy, grabbed, expected) in [
        (false, false, true, false),
        (true, false, false, true),
        (false, true, false, false),
        (false, true, true, true),
    ] {
        for reliable in [false, true] {
            idle.coverage = Some(wdeck_input::ActivityCoverage {
                observed_at: now,
                direct,
                proxy,
                reliable,
            });
            assert_eq!(idle.has_wake_source(now, grabbed), expected);
            assert!(!idle.has_wake_source(now + COVERAGE_VALID, grabbed));
        }
    }
    idle.power_key = true;
    assert!(idle.has_wake_source(now + COVERAGE_VALID, false));
}
