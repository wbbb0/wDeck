//! The input worker sees only an epoch and dense indices. Desktop identities,
//! launch admission and handoff authority stay on the Session thread.
use super::*;
use wdeck_input::SystemAction;

#[derive(Default)]
pub(crate) struct Targets {
    version: u64,
    ids: Vec<String>,
}

impl Targets {
    pub(super) fn compile(&mut self, preset: &mut Preset, version: u64) -> Result<()> {
        *self = Self::default();
        ensure!(version != 0);
        let ids = preset
            .compile_applications(version)
            .map_err(|_| anyhow::anyhow!("invalid application shortcut"))?;
        *self = Self { version, ids };
        Ok(())
    }

    pub(super) fn direction(&mut self, id: String) -> Result<SystemAction> {
        let index = self
            .ids
            .iter()
            .position(|known| *known == id)
            .unwrap_or_else(|| {
                self.ids.push(id);
                self.ids.len() - 1
            });
        Ok(SystemAction::SwitchApplication {
            version: self.version,
            index: index.try_into()?,
        })
    }

    fn get(&self, generation: u64, version: u64, index: u16) -> Option<&str> {
        if version != generation || self.version != version {
            return None;
        }
        self.ids.get(usize::from(index)).map(String::as_str)
    }
}

pub(super) enum Destination {
    Previous,
    Switch,
    Wait,
    Launch,
    Unavailable(&'static str),
}

// Does not participate in previous-task history. Recheck the same input
// authority before promoting a newly launched application.
#[derive(Clone, Copy)]
pub(crate) struct Origin {
    generation: u64,
    request: Option<u64>,
    index: u16,
    page: u64,
}

impl Core {
    pub(crate) fn refresh_shortcut_route(&mut self) -> Result<()> {
        if self.focus.confirmed
            && self.focus.phase == Phase::Idle
            && self.waiting.is_none()
            && self.monitor.seat.accepts_input()
            && !self.switching.blocks_commands()
            && self.control.leaving.is_none()
        {
            if let Some(scene) = self.focus.current.clone() {
                self.request_focus(scene)?;
            }
        }
        Ok(())
    }

    pub(crate) fn remote_shortcut_allowed(&self) -> bool {
        self.shortcut_page(self.focus.epoch, false).is_some()
    }

    pub(crate) fn remote_input_allowed(&self) -> bool {
        self.stable_page(self.focus.epoch, false, true).is_some()
    }

    pub(super) fn shortcut_page(&self, generation: u64, keyboard: bool) -> Option<u64> {
        self.stable_page(generation, keyboard, false)
    }

    fn stable_page(&self, generation: u64, keyboard: bool, allow_editor: bool) -> Option<u64> {
        if generation != self.focus.epoch
            || !self.focus.confirmed
            || self.focus.phase != Phase::Idle
            || !self.managed
            || !self.monitor.interactive(self.managed)
            || !self.monitor.seat.accepts_input()
            || self.switching.blocks_commands()
            || !self.launch_handoff_allowed()
            || self.control.idle.sleep_in_progress(Instant::now())
            || self.control.transition.is_some()
            || self.waiting.is_some()
            || self.monitor.motion.closing(generation)
            || self.waiting_launch().is_some()
            || self.layouts.observing_device()
            || !keyboard
                && (self.control.keyboard.holds_surface()
                    || !allow_editor && self.has_internal_editor())
        {
            return None;
        }
        let scene = self.focus.current.as_ref()?;
        let target = &scene.base;
        let closing_keyboard =
            keyboard && (self.control.keyboard.holds_surface() || self.editor_keyboard_visible());
        if !(scene.base_exposed()
            || closing_keyboard && scene.layer.as_ref().is_some_and(Layer::passive))
            || target.task.starts_with("window:")
            || !owns_target(&self.ui, &self.tasks, target, &self.tasks.windows)
        {
            return None;
        }
        match target.role {
            Some(role) if self.task_role(&target.task) == Some(role) && self.ui.alive(role) => {
                if closing_keyboard {
                    return Some(0);
                }
                self.pages.shortcut_page(role, &target.task)
            }
            None if !closing_keyboard
                && self
                    .tasks
                    .windows
                    .iter()
                    .any(|w| w.window == target.window && w.modal) =>
            {
                None
            }
            None => Some(0),
            _ => None,
        }
    }

    fn shortcut_source(&self, generation: u64, request: Option<u64>, index: u16) -> Option<Origin> {
        let page = self.shortcut_page(generation, false)?;
        let action = SystemAction::SwitchApplication {
            version: generation,
            index,
        };
        match request {
            Some(request) if !self.accepts_mapped_system(generation, request, action) => {
                return None
            }
            None if self.monitor.route.epoch() == Some(generation) => return None,
            _ => {}
        }
        Some(Origin {
            generation,
            request,
            index,
            page,
        })
    }

    pub(crate) fn shortcut_live(&self, source: Origin, task: &str) -> bool {
        self.shortcut_source(source.generation, source.request, source.index)
            .is_some_and(|live| live.page == source.page)
            && self
                .monitor
                .shortcuts
                .get(source.generation, source.generation, source.index)
                .is_some_and(|id| applications::application_id(task) == Some(id))
    }

    // The guide reads the maintained window inventory. A real press resolves
    // ownership again, including the selected window and current catalog.
    pub(super) fn shortcut_destination(
        &self,
        task: &str,
        has_window: impl FnOnce() -> bool,
        discovered: impl FnOnce() -> bool,
    ) -> Destination {
        if self
            .focus
            .base()
            .is_some_and(|base| base.role.is_none() && base.task == task)
        {
            Destination::Previous
        } else if self.task_role(task).is_some() {
            Destination::Unavailable("应用暂不可用")
        } else if self.ending_task(task) || self.activity.closing_task(task) {
            Destination::Unavailable("应用正在退出，请稍后再试")
        } else if has_window() {
            Destination::Switch
        } else if let Some(start) = self.pending_launch.get(task) {
            if start.elapsed() < run::LAUNCH_TIMEOUT {
                Destination::Wait
            } else {
                Destination::Unavailable("应用仍在启动，请稍后再试")
            }
        } else if self.tasks.present(task) || (task == "steam" && self.run.steam_starting) {
            Destination::Unavailable("应用正在运行，暂时没有可切换的窗口")
        } else if discovered() {
            Destination::Launch
        } else {
            Destination::Unavailable("应用暂不可用")
        }
    }

    pub(super) fn switch_application(
        &mut self,
        generation: u64,
        request: Option<u64>,
        version: u64,
        index: u16,
    ) -> Result<()> {
        let Some(source) = self.shortcut_source(generation, request, index) else {
            return Ok(());
        };
        let Some(id) = self
            .monitor
            .shortcuts
            .get(generation, version, index)
            .map(str::to_owned)
        else {
            return Ok(());
        };
        self.cancel_shortcut_launch();
        let task = applications::task_id(&id);
        match self.shortcut_destination(
            &task,
            || self.switchable_task(&task),
            || self.has_application(&id),
        ) {
            Destination::Previous => return self.previous(),
            Destination::Switch => return self.open_task(&task),
            Destination::Wait => return self.wait_for_shortcut(task, source),
            Destination::Launch => return self.start_application(&id, Some(source)),
            Destination::Unavailable(reason) => self.inform(reason),
        }
        Ok(())
    }
}
