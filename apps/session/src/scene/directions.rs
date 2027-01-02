//! One ordered table drives the worker's prefix matcher and the Shell projection.
//! No UI acknowledgement is needed to authorize a completed gesture.
use super::shortcuts::{Destination, Targets};
use super::*;
use wdeck_input::{
    Binding, Button, DirectionEntry, DirectionTable, DirectionToken, InputLayer, InputOwner,
    SystemAction as Action,
};
use wdeck_layouts::{direction_title, validate_directions, DirectionBinding};

struct Application {
    task: String,
    // Refresh at discovery, never scan the application catalog on input.
    title: Option<String>,
}

struct Instruction {
    action: Action,
    steps: Vec<Button>,
    application: Option<Application>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Grant {
    generation: u64,
    keyboard: u64,
    pad: u64,
    request: Option<u64>,
    // Masks use the saved order. Only the filtered, dense order goes on the wire.
    available: u8,
    returning: u8,
}

impl Grant {
    fn entries(self, rows: &[Instruction]) -> impl Iterator<Item = (usize, &Instruction)> {
        rows.iter()
            .enumerate()
            .filter(move |(index, _)| self.available & (1 << index) != 0)
    }

    fn table(self, rows: &[Instruction]) -> DirectionTable {
        DirectionTable {
            entries: self
                .entries(rows)
                .map(|(_, row)| DirectionEntry {
                    sequence: row.steps.clone(),
                    keyboard: row.action == Action::ToggleKeyboard,
                })
                .collect(),
        }
    }

    fn hint(
        self,
        rows: &[Instruction],
        entered: u8,
        candidates: u8,
        mistake: bool,
    ) -> DirectionHint {
        let rows = self
            .entries(rows)
            .enumerate()
            .filter(|(idx, _)| candidates & (1 << idx) != 0)
            .map(|(_, (index, row))| DirectionRow {
                title: if self.returning & (1 << index) != 0 {
                    "返回上一应用"
                } else if let Some(application) = &row.application {
                    application
                        .title
                        .as_deref()
                        .or_else(|| applications::application_id(&application.task))
                        .unwrap_or("应用")
                } else {
                    direction_title(row.action).expect("validated direction")
                }
                .into(),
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
    rows: Vec<Instruction>,
    grant: Option<Grant>,
    version: u64,
    finished: u64,
    showing: Option<u64>,
}

impl Directions {
    fn configure(
        &mut self,
        generation: u64,
        bindings: Vec<DirectionBinding>,
        targets: &mut Targets,
    ) -> Result<()> {
        self.enabled = None;
        self.rows.clear();
        validate_directions(&bindings)?;
        for DirectionBinding {
            sequence: steps,
            binding,
        } in bindings
        {
            let (action, application) = match binding {
                Binding::System { action } => (action, None),
                Binding::SwitchApplication { id } => {
                    let task = applications::task_id(&id);
                    (
                        targets.direction(id)?,
                        Some(Application { task, title: None }),
                    )
                }
                _ => anyhow::bail!("invalid direction action"),
            };
            self.rows.push(Instruction {
                action,
                steps,
                application,
            });
        }
        self.enabled = (!self.rows.is_empty()).then_some(generation);
        Ok(())
    }

    pub(crate) fn refresh_catalog(&mut self, apps: &[wdeck_browse::DesktopApp], steam: bool) {
        for app in self
            .rows
            .iter_mut()
            .filter_map(|row| row.application.as_mut())
        {
            app.title = applications::application_id(&app.task).and_then(|id| {
                if id == STEAM_APP_ID {
                    steam.then(|| "Steam".to_owned())
                } else {
                    apps.iter()
                        .find(|entry| entry.id == id)
                        .map(|entry| entry.title.clone())
                }
            });
        }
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
            table: grant.map(|g| Box::new(g.table(&self.rows))),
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
    pub(super) fn compile_shortcuts(
        &mut self,
        layout: &mut RuntimeLayout,
        generation: u64,
    ) -> Result<()> {
        let directions = if self.layouts.system_keys().direction_button().is_some()
            && !layout.preset.direction_conflict()
        {
            std::mem::take(&mut layout.directions)
        } else {
            Vec::new()
        };
        let monitor = &mut self.monitor;
        monitor.shortcuts.compile(&mut layout.preset, generation)?;
        monitor
            .directions
            .configure(generation, directions, &mut monitor.shortcuts)?;
        monitor
            .directions
            .refresh_catalog(&self.apps, self.steam_icon.is_some());
        Ok(())
    }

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
        let mut grant = Grant {
            generation,
            request,
            keyboard: *nodes.get("inputplumber:keyboard")?,
            pad: *nodes.get("inputplumber:xb360")?,
            available: 0,
            returning: 0,
        };
        let mut previous = None;
        for (index, row) in self.monitor.directions.rows.iter().enumerate() {
            let available = if let Some(app) = &row.application {
                match self.shortcut_destination(
                    &app.task,
                    || self.tasks.revision(&app.task).is_some(),
                    || app.title.is_some(),
                ) {
                    Destination::Unavailable(_) => false,
                    Destination::Previous => {
                        grant.returning |= 1 << index;
                        true
                    }
                    _ => true,
                }
            } else {
                match row.action {
                    Action::Mute => self.mute_available(),
                    Action::Home => !home,
                    Action::Previous => {
                        !home
                            || *previous.get_or_insert_with(|| {
                                self.focus.history.iter().any(|task| {
                                    if task.starts_with("window:") || self.task_role(task).is_some()
                                    {
                                        self.switchable_task(task) && !self.import_hidden(task)
                                    } else {
                                        self.tasks.revision(task).is_some()
                                            && !self.ending_task(task)
                                    }
                                })
                            })
                    }
                    _ => true,
                }
            };
            if available {
                grant.available |= 1 << index;
            }
        }
        Some(grant)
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
        self.set_direction_hint(Some(grant.hint(
            &self.monitor.directions.rows,
            entered,
            candidates,
            error,
        )))
    }

    pub(super) fn direction_complete(
        &mut self,
        token: DirectionToken,
        entry: u8,
        keyboard: bool,
    ) -> Result<()> {
        let source = self.direction_source(&token);
        let action = source.and_then(|grant| {
            let (_, row) = grant
                .entries(&self.monitor.directions.rows)
                .nth(entry as usize)?;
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
        if let Some(Action::SwitchApplication { version, index }) = action {
            self.switch_application(token.generation, token.request, version, index)
        } else if let Some(action) = action {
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
pub(crate) mod tests;
