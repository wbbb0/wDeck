//! One ordered table drives the worker's prefix matcher and the Shell projection.
//! No UI acknowledgement is needed to authorize a completed gesture.
use super::*;
use wdeck_input::{
    Button, DirectionEntry, DirectionTable, DirectionToken, InputLayer, InputOwner,
    SystemAction as Action,
};

struct Instruction {
    action: Action,
    title: &'static str,
    steps: [Button; 3],
}

const DEFAULTS: &[Instruction] = {
    use Button::{Down, Left, Right, Up};
    &[
        Instruction {
            action: Action::Switcher,
            title: "多任务",
            steps: [Up, Right, Down],
        },
        Instruction {
            action: Action::Previous,
            title: "上一个应用",
            steps: [Up, Right, Left],
        },
        Instruction {
            action: Action::ToggleKeyboard,
            title: "主屏键盘",
            steps: [Up, Left, Up],
        },
        Instruction {
            action: Action::Mute,
            title: "切换静音",
            steps: [Down, Left, Down],
        },
        Instruction {
            action: Action::DoNotDisturb,
            title: "免打扰",
            steps: [Down, Left, Up],
        },
        Instruction {
            action: Action::Home,
            title: "返回主页",
            steps: [Left, Up, Left],
        },
    ]
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Grant {
    generation: u64,
    keyboard: u64,
    pad: u64,
    request: Option<u64>,
    mute: bool,
    home: bool,
    previous: bool,
}

impl Grant {
    fn entries(self) -> impl Iterator<Item = &'static Instruction> {
        DEFAULTS.iter().filter(move |row| match row.action {
            Action::Mute => self.mute,
            Action::Home => !self.home,
            Action::Previous => self.previous,
            _ => true,
        })
    }

    fn table(self) -> DirectionTable {
        DirectionTable {
            entries: self
                .entries()
                .map(|row| DirectionEntry {
                    sequence: row.steps.to_vec(),
                    keyboard: row.action == Action::ToggleKeyboard,
                })
                .collect(),
        }
    }

    fn hint(self, entered: u8, candidates: u8, mistake: bool) -> DirectionHint {
        let rows = self
            .entries()
            .enumerate()
            .filter(|(idx, _)| candidates & (1 << idx) != 0)
            .map(|(_, row)| DirectionRow {
                title: row.title.into(),
                steps: row
                    .steps
                    .iter()
                    .map(|step| match step {
                        Button::Up => DirectionStep::Up,
                        Button::Right => DirectionStep::Right,
                        Button::Down => DirectionStep::Down,
                        Button::Left => DirectionStep::Left,
                        _ => unreachable!("validated physical direction"),
                    })
                    .collect(),
            })
            .collect();
        DirectionHint {
            rows,
            entered,
            mistake,
        }
    }
}

#[derive(Default)]
pub(crate) struct Directions {
    enabled: Option<u64>,
    grant: Option<Grant>,
    version: u64,
    finished: u64,
    showing: Option<u64>,
}

impl Directions {
    pub(super) fn configure(&mut self, generation: u64, enabled: bool) {
        self.enabled = enabled.then_some(generation);
    }

    fn publish(&mut self, generation: u64, grant: Option<Grant>) -> Option<Input> {
        if self.grant == grant {
            return None;
        }
        self.version = self
            .version
            .checked_add(1)
            .expect("direction version exhausted");
        self.finished = 0;
        self.showing = None;
        self.grant = grant;
        Some(Input::SetDirections {
            generation,
            version: self.version,
            table: grant.map(|g| Box::new(g.table())),
        })
    }

    fn finish(&mut self, gesture: u64) -> bool {
        if gesture <= self.finished || self.showing.is_some_and(|active| active > gesture) {
            return false;
        }
        self.finished = gesture;
        self.showing = None;
        true
    }
}

impl Core {
    fn direction_grant(&self) -> Option<Grant> {
        let generation = self.focus.epoch;
        if self.monitor.directions.enabled != Some(generation)
            || !self.monitor.controls_ready()
            || !self.monitor.pad_routes.accepts(
                generation,
                InputOwner {
                    layer: InputLayer::Foreground,
                    instance: generation,
                },
            )
        {
            return None;
        }
        let home = match self.focus.base()?.role {
            Some(Role::Home) => true,
            None => false,
            _ => return None,
        };
        // Home must still be at its root. A dialog can take over without
        // changing the input epoch.
        if self.shortcut_page(generation, false)? != 0 {
            return None;
        }
        let route = &self.monitor.route;
        let request = if route.epoch() == Some(generation) {
            Some(route.forwarding_request()?)
        } else {
            None
        };
        let nodes = &self.monitor.controller_nodes;
        Some(Grant {
            generation,
            request,
            home,
            keyboard: *nodes.get("inputplumber:keyboard")?,
            pad: *nodes.get("inputplumber:xb360")?,
            mute: self.mute_available(),
            // The hint needs existence only. Use the current window inventory,
            // without sorting each game's windows or cloning a launch target.
            // The action itself still resolves previous() at dispatch.
            previous: !home
                || self.focus.history.iter().any(|task| {
                    if task.starts_with("window:") || self.task_role(task).is_some() {
                        self.switchable_task(task) && !self.import_hidden(task)
                    } else {
                        self.tasks.revision(task).is_some() && !self.ending_task(task)
                    }
                }),
        })
    }

    pub(crate) fn sync_directions(&mut self) -> Result<()> {
        let grant = self.direction_grant();
        let was_showing = self.monitor.directions.showing.is_some();
        if let Some(command) = self.monitor.directions.publish(self.focus.epoch, grant) {
            self.send_input(command)?;
            if was_showing {
                self.set_direction_hint(None)?;
            }
        }
        Ok(())
    }

    fn direction_source(&self, token: &DirectionToken) -> Option<Grant> {
        let state = &self.monitor.directions;
        let grant = state.grant?;
        (token.generation == grant.generation
            && token.version == state.version
            && token.device == grant.keyboard
            && token.request == grant.request
            && token.owner.layer == InputLayer::Foreground
            && token.owner.instance == grant.generation
            && token.gesture > state.finished
            && state.showing.is_none_or(|active| active <= token.gesture))
        .then_some(grant)
    }

    pub(super) fn direction_progress(
        &mut self,
        token: DirectionToken,
        entered: u8,
        candidates: u8,
        visible: bool,
        error: bool,
    ) -> Result<()> {
        let Some(grant) = self.direction_source(&token) else {
            return Ok(());
        };
        if !visible || !token.current() || self.direction_grant() != Some(grant) {
            self.monitor.directions.finish(token.gesture);
            return self.set_direction_hint(None);
        }
        self.monitor.directions.showing = Some(token.gesture);
        self.set_direction_hint(Some(grant.hint(entered, candidates, error)))
    }

    pub(super) fn direction_complete(
        &mut self,
        token: DirectionToken,
        entry: u8,
        keyboard: bool,
    ) -> Result<()> {
        let source = self.direction_source(&token);
        let action = source.and_then(|grant| {
            let row = grant.entries().nth(entry as usize)?;
            let action = row.action;
            (keyboard == (action == Action::ToggleKeyboard)
                && token.current()
                && self.direction_grant() == Some(grant)
                && token.request.is_none_or(|request| {
                    self.accepts_mapped_system(token.generation, request, action)
                }))
            .then_some(action)
        });
        if source.is_some() {
            self.monitor.directions.finish(token.gesture);
            self.set_direction_hint(None)?;
        }
        if let Some(action) = action {
            if keyboard {
                self.cancel_shortcut_launch();
            }
            self.mapped_action(action)
        } else if keyboard {
            self.send_input(Input::CancelDirectionKeyboard { token })
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wdeck_input::{DeviceInfo, DeviceSample, PhysicalEvent, SystemKeys};

    #[test]
    fn grant_and_hint_share_dense_indices_when_capabilities_change() {
        let game = Grant {
            generation: 2,
            keyboard: 7,
            pad: 8,
            request: Some(4),
            mute: true,
            home: false,
            previous: true,
        };
        let table = game.table();
        assert!(table.validate().is_ok());
        assert_eq!(table.entries.len(), 6);
        assert!(table.entries[2].keyboard);
        let matched = game.hint(2, 0b11, false);
        assert_eq!(matched.rows.len(), 2);
        assert_eq!(matched.rows[1].title, "上一个应用");
        let home = Grant {
            home: true,
            previous: false,
            mute: false,
            request: None,
            ..game
        };
        assert!(home.table().validate().is_ok());
        assert_eq!(home.table().entries.len(), 3);
        assert!(home.table().entries[1].keyboard);
        assert_eq!(home.hint(1, 4, false).rows[0].title, "免打扰");
        let mut state = Directions::default();
        assert!(state.publish(2, Some(game)).is_some());
        state.showing = Some(9);
        assert!(!state.finish(8));
        assert!(state.publish(2, Some(game)).is_none());
        assert_eq!(state.showing, Some(9));
        assert!(state.finish(9));
        assert!(!state.finish(9));
        assert!(state.publish(2, Some(home)).is_some());
        assert!(state.publish(3, None).is_some());
        assert!(state.publish(3, None).is_none());
    }

    #[test]
    #[ignore = "requires isolated X11 and built Home and Shell"]
    fn frame_actor_directions_complete_without_a_display_and_reject_a_stale_grant() -> Result<()> {
        ensure!(enabled("WD_ISOLATED"));
        let temp = tempfile::tempdir()?;
        let (tx, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(pages::fixture_paths(temp.path())?, false, tx, updates)?;
        pages::present_actor(&mut core, Role::Home)?;
        core.layouts = wdeck_layouts::Layouts::default().with_device(DeviceKind::PocketDs);
        core.managed = true;
        core.monitor.sequence = 1;
        let home = core.focus.base().unwrap().clone();
        let identity = core.ui.fixture_window(Role::Home, home.window);
        core.tasks.windows.push(WindowInfo {
            window: home.window,
            app_id: home.app_id,
            pid: identity.pid,
            start_time: Some(identity.start_ticks),
            ..tasks::tests::window()
        });
        core.focus.retire_input();
        let generation = core.focus.epoch;
        core.focus.target = core.focus.current.clone();
        core.focus.phase = Phase::Verify;
        core.focus.commit(core.focus.compositor).unwrap();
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
            .send(Input::BeginFocus {
                generation,
                seat_sequence: None,
            })
            .unwrap();
        assert!(matches!(receive(), InputEvent::Stopped { .. }));
        worker
            .send(
                core.monitor
                    .pad_routes
                    .publish(generation, Some(Role::Home), None),
            )
            .unwrap();
        worker
            .send(Input::ConfirmFocus {
                generation,
                seat_sequence: None,
                target: ReceiverTarget::Ui {
                    window: home.window,
                },
                preset: wdeck_layouts::system_shortcuts(&core.db)?,
                keyboard_capture: None,
            })
            .unwrap();
        for _ in 0..2 {
            match receive() {
                InputEvent::FocusReady { .. } => {}
                receipt @ InputEvent::RoutesReady { .. } => core.input(receipt)?,
                event => panic!("unexpected receipt {event:?}"),
            }
        }
        core.monitor.directions.configure(generation, true);
        // Send the production snapshot to a simulated worker. The original
        // X11 input thread remains owned by Services for orderly shutdown.
        let original = std::mem::replace(&mut core.services.input, worker.commands.clone());
        core.sync_directions()?;
        assert!(core.monitor.directions.grant.is_some());
        let press = |device, button, pressed| {
            physical
                .send(PhysicalEvent::Timed {
                    device,
                    at: Instant::now(),
                    sample: DeviceSample::Button { button, pressed },
                })
                .unwrap()
        };
        let gesture = |steps: [Button; 3]| {
            press(2, Button::BackRight, true);
            let shown = receive();
            assert!(
                matches!(shown, InputEvent::DirectionProgress { visible: true, .. }),
                "{shown:?}"
            );
            for button in steps {
                press(1, button, true);
                press(1, button, false);
            }
            press(2, Button::BackRight, false);
            let completed = loop {
                match receive() {
                    event @ InputEvent::DirectionComplete { .. } => break event,
                    InputEvent::DirectionProgress { visible: true, .. } => {}
                    event => panic!("unexpected input {event:?}"),
                }
            };
            assert!(matches!(
                receive(),
                InputEvent::DirectionProgress { visible: false, .. }
            ));
            (shown, completed)
        };
        let quiet = || gesture([Button::Down, Button::Left, Button::Up]);
        let before = core.theme.quiet;
        let (late, fast) = quiet();
        core.input(fast.clone())?;
        core.sync_directions()?;
        assert_ne!(core.theme.quiet, before);
        core.input(fast)?;
        core.input(late)?;
        assert_ne!(core.theme.quiet, before);
        assert!(core.monitor.directions.showing.is_none());
        let keyboard = || gesture([Button::Up, Button::Left, Button::Up]);
        let bin = std::mem::replace(&mut core.paths.bin, temp.path().join("missing"));
        let (_, failed) = keyboard();
        core.input(failed)?;
        assert!(!core.control.keyboard.holds_surface());
        let ready = receive();
        assert!(matches!(ready, InputEvent::RoutesReady { .. }), "{ready:?}");
        core.input(ready)?;
        core.sync_directions()?;
        core.paths.bin = bin;

        let (progress, stale) = quiet();
        core.input(progress)?;
        core.sync_directions()?;
        assert!(core.monitor.directions.showing.is_some());
        assert!(core.overlays.needed());
        core.push(Role::Home, pages::View::Power)?;
        core.sync_directions()?;
        assert!(core.monitor.directions.grant.is_none());
        assert!(core.monitor.directions.showing.is_none());
        assert!(!core.overlays.needed());
        core.input(stale.clone())?;
        core.back(Role::Home)?;
        core.sync_directions()?;
        assert!(core.monitor.directions.grant.is_some());
        core.input(stale)?;
        assert_ne!(core.theme.quiet, before);
        // A delayed action cannot survive a paired source loss, even if
        // the next report has the same dense indices.
        let (_, stale) = quiet();
        core.monitor
            .controller_nodes
            .remove("inputplumber:keyboard");
        core.sync_directions()?;
        core.monitor
            .controller_nodes
            .insert("inputplumber:keyboard".into(), 2);
        core.sync_directions()?;
        core.input(stale)?;
        assert_ne!(core.theme.quiet, before);
        let (_, request) = keyboard();
        assert!(matches!(
            request,
            InputEvent::DirectionComplete { keyboard: true, .. }
        ));
        core.input(request.clone())?;
        assert!(core.control.keyboard.holds_surface());
        core.sync_directions()?;
        assert!(core.monitor.directions.grant.is_none());
        core.input(request)?;
        assert!(core.control.keyboard.holds_surface());
        core.services.input = original;
        worker.send(Input::Shutdown).unwrap();
        worker.thread.join().unwrap();
        Ok(())
    }
}
