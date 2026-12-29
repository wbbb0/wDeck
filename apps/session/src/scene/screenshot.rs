//! Recognition ends here. There is no client command, capture or storage path.
use super::*;
use wdeck_input::{Button, ScreenshotPress, ScreenshotSource, SystemAction, SystemControl};

impl Core {
    fn accepts_screenshot_source(&self, press: &ScreenshotPress) -> bool {
        if !self
            .monitor
            .controller_nodes
            .values()
            .any(|&device| device == press.device)
        {
            return false;
        }
        match press.source {
            ScreenshotSource::Chassis => {
                let keys = self.layouts.system_keys();
                self.monitor.controls_ready()
                    && self.monitor.controller_nodes.get("inputplumber:keyboard")
                        == Some(&press.device)
                    && match press.control {
                        SystemControl::Button(Button::QuickAccess) => keys.quick_hold(),
                        SystemControl::Button(Button::Extra) => {
                            keys.default_action(Button::Extra, None)
                                == Some(SystemAction::Screenshot)
                        }
                        _ => false,
                    }
                    && self.focus.current.as_ref().is_some_and(|scene| {
                        owns_scene(&self.ui, &self.tasks, scene, &self.tasks.windows)
                    })
            }
            ScreenshotSource::Layout => self.accepts_layout_system(press.generation),
            ScreenshotSource::Mapped { request } => {
                self.accepts_mapped_system(press.generation, request, SystemAction::Screenshot)
            }
        }
    }

    pub(super) fn receive_screenshot(&mut self, press: ScreenshotPress, interactive: bool) {
        let now = Instant::now();
        // Claim before rejecting. Never defer until an unconfirmed scene
        // gains focus, and never turn a rejected hold into a sidebar press.
        if !self.overlays.claim_terminal(press.gesture, false)
            || !interactive
            || !self.managed
            || !press.current()
            || self.control.idle.input_blocked()
            || self.monitor.motion.closing(press.generation)
            || self.focus.epoch != press.generation
            || press.pressed_at > now
            || !self.focus.accepts_confirmed_press(press.pressed_at)
            || !self.accepts_screenshot_source(&press)
        {
            return;
        }
        #[cfg(test)]
        self.overlays.received_screenshots.push(press);
        // Only an already visible built-in page has an independent message
        // surface. Never fall back to a banner or replace an existing one.
        if let Some(role) = self.focus.active().and_then(|t| t.role) {
            if self.overlays.live().is_none()
                && self
                    .overlays
                    .screenshot_hint
                    .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(4))
            {
                self.emit_page(role, Event::Message("暂不支持截图".into()));
                self.overlays.screenshot_hint = Some(now);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wdeck_input::{DeviceInfo, DeviceSample, InputCommand, PhysicalEvent, SystemKeys};

    #[test]
    #[ignore = "requires isolated X11 and built Home, Shell and Switcher"]
    fn frame_actor_screenshot_terminals_do_not_replace_a_banner_or_replay_rejections() -> Result<()>
    {
        ensure!(enabled("WD_ISOLATED"));
        let temp = tempfile::tempdir()?;
        let (tx, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(pages::fixture_paths(temp.path())?, false, tx, updates)?;
        pages::present_actor(&mut core, Role::Home)?;
        core.layouts =
            wdeck_layouts::Layouts::default().with_device(wdeck_protocol::DeviceKind::PocketDs);
        core.monitor.sequence = 1;
        core.managed = true;
        let home = core.focus.base().unwrap().clone();
        let process = core.ui.fixture_window(Role::Home, home.window);
        core.tasks.windows.push(WindowInfo {
            window: home.window,
            app_id: home.app_id,
            pid: process.pid,
            start_time: Some(process.start_ticks),
            ..tasks::tests::window()
        });
        core.focus.retire_input();
        let generation = core.focus.epoch;
        core.focus.target = core.focus.current.clone();
        core.focus.phase = Phase::Verify;
        let unconfirmed = Instant::now();
        core.focus.commit(core.focus.compositor).unwrap();
        core.theme.quiet = false;
        core.local_banner("existing", "untouched");
        let original = core.overlays.live().unwrap().clone();
        let (worker, physical, _output) =
            wdeck_input::spawn_simulated_with_keys(SystemKeys::PocketDs)?;
        let receive = || worker.events.recv_timeout(Duration::from_secs(3)).unwrap();
        for (id, path) in [(1, "inputplumber:xb360"), (2, "inputplumber:keyboard")] {
            physical
                .send(PhysicalEvent::Connect {
                    info: DeviceInfo {
                        id,
                        path: path.into(),
                        name: "fixture".into(),
                        buttons: Button::ALL.to_vec(),
                        axes: vec![],
                    },
                    held: vec![],
                    axes: [0.; 6],
                })
                .unwrap();
            assert!(matches!(receive(), InputEvent::DeviceAdded(_)));
            core.monitor.controller_nodes.insert(path.into(), id);
        }
        worker
            .send(InputCommand::BeginFocus {
                generation,
                seat_sequence: None,
            })
            .unwrap();
        assert!(matches!(receive(), InputEvent::Stopped { .. }));
        worker
            .send(InputCommand::ConfirmFocus {
                generation,
                seat_sequence: None,
                target: ReceiverTarget::Ui {
                    window: home.window,
                },
                preset: Preset::desktop(),
                keyboard_capture: None,
            })
            .unwrap();
        assert!(matches!(receive(), InputEvent::FocusReady { .. }));
        let quick = |pressed, ms| {
            physical
                .send(PhysicalEvent::QuickEdge {
                    device: 2,
                    pressed,
                    stamp: Duration::from_millis(ms),
                    at: Instant::now(),
                })
                .unwrap()
        };
        let extra = || {
            for pressed in [true, false] {
                physical
                    .send(PhysicalEvent::Timed {
                        device: 2,
                        at: Instant::now(),
                        sample: DeviceSample::Button {
                            button: Button::Extra,
                            pressed,
                        },
                    })
                    .unwrap();
            }
            let InputEvent::Screenshot(press) = receive() else {
                panic!()
            };
            press
        };
        quick(true, 0);
        let first = extra();
        quick(false, 400);
        let InputEvent::Screenshot(second) = receive() else {
            panic!()
        };
        assert!(first.gesture < second.gesture);
        for press in [&first, &second, &first, &second] {
            core.input(InputEvent::Screenshot(press.clone()))?;
        }
        assert_eq!(core.overlays.received_screenshots, [first, second]);
        assert_eq!(core.overlays.live(), Some(&original));
        assert!(core.overlays.screenshot_hint.is_none());
        assert!(core.focus.valid(generation, Role::Home));
        let mut early = extra();
        early.pressed_at = unconfirmed;
        core.input(InputEvent::Screenshot(early))?;
        let denied = extra();
        core.focus.confirmed = false;
        core.input(InputEvent::Screenshot(denied.clone()))?;
        core.focus.confirmed = true;
        core.input(InputEvent::Screenshot(denied))?;
        let stale = extra();
        core.monitor
            .controller_nodes
            .insert("inputplumber:keyboard".into(), 3);
        core.input(InputEvent::Screenshot(stale.clone()))?;
        core.monitor
            .controller_nodes
            .insert("inputplumber:keyboard".into(), 2);
        core.input(InputEvent::Screenshot(stale))?;
        let mut layout = extra();
        layout.source = ScreenshotSource::Layout;
        core.input(InputEvent::Screenshot(layout))?;
        core.input(InputEvent::System {
            generation,
            action: SystemAction::Screenshot,
        })?;
        core.input(InputEvent::MappedSystem {
            generation,
            request: 1,
            action: SystemAction::Screenshot,
        })?;
        assert_eq!(core.overlays.received_screenshots.len(), 2);
        // A live foreground application must still own the mapped window.
        let task = "app:fixture";
        let mut window = tasks::tests::window();
        window.app_id = 42;
        core.tasks.groups.insert(
            task.into(),
            vec![wdeck_launcher::ProcessIdentity {
                pid: window.pid,
                start_ticks: window.start_time.unwrap(),
            }],
        );
        core.tasks.windows = vec![window.clone()];
        core.tasks.select(task, window.window);
        core.focus.current = Some(Scene {
            base: core.tasks.target(task, |_| false).unwrap(),
            layer: None,
        });
        let mut mapping = extra();
        mapping.source = ScreenshotSource::Layout;
        core.input(InputEvent::Screenshot(mapping.clone()))?;
        assert_eq!(core.overlays.received_screenshots.last(), Some(&mapping));
        let mut stale_run = extra();
        stale_run.source = ScreenshotSource::Mapped { request: 1 };
        core.input(InputEvent::Screenshot(stale_run))?;
        core.tasks.groups.clear();
        let mut expired = extra();
        expired.source = ScreenshotSource::Layout;
        core.input(InputEvent::Screenshot(expired))?;
        core.input(InputEvent::Screenshot(extra()))?;
        assert_eq!(core.overlays.received_screenshots.len(), 3);
        assert_eq!(core.overlays.live(), Some(&original));
        assert!(core.overlays.screenshot_hint.is_none());

        // A verified external window can use chassis keys, never a game's
        // mapping. A second-screen keyboard leaves that primary owner intact.
        core.focus.current.as_mut().unwrap().base.task = Tasks::foreign_id(&window);
        core.theme.quiet = true;
        core.control.keyboard =
            crate::osk::Keyboard::load(&core.db, wdeck_protocol::DeviceKind::PocketDs)?;
        core.keyboard_hint(Some((generation, crate::osk::Hint::Show)))?;
        assert!(core.bottom_keyboard_active());
        let mut foreign = extra();
        foreign.source = ScreenshotSource::Layout;
        core.input(InputEvent::Screenshot(foreign))?;
        core.input(InputEvent::Screenshot(extra()))?;
        assert_eq!(core.overlays.received_screenshots.len(), 4);
        core.bottom_keyboard_disconnected()?;
        assert!(core.overlays.screenshot_hint.is_none());

        let settings = Role::App(wdeck_protocol::ManagementKind::Settings);
        for role in [settings, Role::Shell, Role::Switcher] {
            core.ui
                .start(&core.paths.bin, role, &core.theme, &core.status)?;
            let process = core.ui.fixture_window(role, role.app_id());
            core.tasks.windows.push(WindowInfo {
                window: role.app_id(),
                app_id: role.app_id(),
                pid: process.pid,
                start_time: Some(process.start_ticks),
                ..tasks::tests::window()
            });
        }
        let base = Target::ui(settings, settings.app_id(), settings.task().into());
        let grid = Scene {
            base: base.clone(),
            layer: Some(Layer::new(Role::Switcher, Role::Switcher.app_id(), false)),
        };
        for scene in [
            Scene {
                base: base.clone(),
                layer: None,
            },
            Scene {
                base: base.clone(),
                layer: Some(Layer::keyboard(Role::Shell.app_id())),
            },
            Scene {
                base,
                layer: Some(Layer::new(Role::Shell, Role::Shell.app_id(), false)),
            },
            grid.clone(),
            grid.with_sidebar(true).unwrap(),
        ] {
            core.focus.current = Some(scene.clone());
            let press = extra();
            core.input(InputEvent::Screenshot(press.clone()))?;
            assert_eq!(core.overlays.received_screenshots.last(), Some(&press));
            assert_eq!(core.focus.current.as_ref(), Some(&scene));
        }
        assert_eq!(core.overlays.live(), Some(&original));
        assert!(core.overlays.screenshot_hint.is_none());
        core.hide_toast()?;
        let count = core.overlays.received_screenshots.len();
        core.input(InputEvent::Screenshot(extra()))?;
        let hint = core.overlays.screenshot_hint.expect("built-in message");
        core.input(InputEvent::Screenshot(extra()))?;
        assert_eq!(core.overlays.screenshot_hint, Some(hint));
        assert_eq!(core.overlays.received_screenshots.len(), count + 2);
        assert!(core.overlays.live().is_none());
        let stale_device = extra();
        physical
            .send(PhysicalEvent::Disconnect { device: 1 })
            .unwrap();
        assert!(matches!(receive(), InputEvent::DeviceRemoved { device: 1 }));
        assert!(!stale_device.current());
        worker.send(InputCommand::Shutdown).unwrap();
        worker.thread.join().unwrap();
        Ok(())
    }
}
