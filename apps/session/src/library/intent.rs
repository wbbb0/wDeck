//! Only an explicit Play may create a continuation. A page, a running task
//! and a launch request have different identities and different lifetimes.
use super::*;
use crate::focus::Target;
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    Runtime,
    Layout,
    Home,
    Sync,
}

impl Step {
    fn role(self) -> Role {
        match self {
            Self::Runtime => pages::GAME,
            Self::Layout => pages::LAYOUTS,
            Self::Home | Self::Sync => Role::Home,
        }
    }
}

pub(crate) struct LaunchIntent {
    pub(crate) id: Uuid,
    source: Target,
    previous: Option<Target>,
    game: db::Record,
    steam_root: Option<wdeck_launcher::SteamRoot>,
    pub(super) step: Option<Step>,
    destination: Option<String>,
    active: Option<(Target, u64)>,
}

impl LaunchIntent {
    pub(crate) fn new(game: &db::Record, source: Target) -> Self {
        Self {
            id: Uuid::new_v4(),
            source,
            previous: None,
            game: game.clone(),
            steam_root: None,
            step: None,
            destination: None,
            active: None,
        }
    }

    pub(crate) fn applies(&self, game: &db::Record) -> bool {
        let before = &self.game;
        !game.hidden
            && game.install.id == before.install.id
            && game.install.position_version == before.install.position_version
            && game.install.root == before.install.root
            && game.install.entry == before.install.entry
            && game.install.origin == before.install.origin
            && game.install.managed == before.install.managed
            && game.install.native_id == before.install.native_id
            && game.install.runner == before.install.runner
            && game.steam == before.steam
            && game.options == before.options
            && game.available == before.available
            && game.last_played == before.last_played
    }

    pub(super) fn repeated(&self, game: &db::Record, source: &Target) -> bool {
        &self.source == source && self.applies(game)
    }

    pub(crate) fn plan(&mut self, step: Step) {
        self.previous = self.active.take().map(|(target, _)| target);
        self.step = Some(step);
        self.destination = None;
    }

    pub(crate) fn depends_on_task(&self, task: &str) -> bool {
        self.source.task == task
            || self.destination.as_deref() == Some(task)
            || self.previous.as_ref().is_some_and(|t| t.task == task)
    }

    pub(crate) fn depends_on_role(&self, role: Role) -> bool {
        self.source.role == Some(role)
            || self.step.map(Step::role) == Some(role)
            || self.previous.as_ref().is_some_and(|t| t.role == Some(role))
    }

    pub(crate) fn awaiting(&self, role: Role, task: &str) -> bool {
        self.active.is_none()
            && self.step.map(Step::role) == Some(role)
            && self.destination.as_deref() == Some(task)
    }

    pub(crate) fn register(&mut self, role: Role, task: &str) -> bool {
        if self.step.map(Step::role) != Some(role) || self.destination.is_some() {
            return false;
        }
        self.destination = Some(task.to_owned());
        true
    }

    pub(crate) fn activate(&mut self, target: &Target, epoch: u64) -> bool {
        if target.role != self.step.map(Step::role)
            || self.destination.as_deref() != Some(target.task.as_str())
        {
            return false;
        }
        if let Some((active, generation)) = &self.active {
            return active == target && *generation == epoch;
        }
        self.active = Some((target.clone(), epoch));
        true
    }

    pub(crate) fn accepts(&self, id: Uuid, step: Step, target: &Target, epoch: u64) -> bool {
        self.id == id
            && self.step == Some(step)
            && self
                .active
                .as_ref()
                .is_some_and(|(active, generation)| active == target && *generation == epoch)
    }
}

impl Core {
    pub(crate) fn cancel_launch_intent(&mut self) {
        self.cancel_sync_launch();
        if let Some(launch) = self
            .monitor
            .launch_intent
            .take()
            .filter(|launch| launch.step == Some(Step::Layout))
        {
            self.retire_launch_layout(launch.game.install.id, launch.id);
        }
    }

    pub(crate) fn cancel_launch_task(&mut self, task: &str) {
        if self
            .monitor
            .launch_intent
            .as_ref()
            .is_some_and(|launch| launch.depends_on_task(task))
        {
            self.cancel_launch_intent();
        }
    }

    pub(crate) fn cancel_launch_host(&mut self, role: Role) {
        if self
            .monitor
            .launch_intent
            .as_ref()
            .is_some_and(|launch| launch.depends_on_role(role))
        {
            self.cancel_launch_intent();
        }
    }

    pub(crate) fn planned_launch_step(&self, install: Uuid, id: Uuid, step: Step) -> bool {
        self.monitor.launch_intent.as_ref().is_some_and(|launch| {
            launch.id == id && launch.game.install.id == install && launch.step == Some(step)
        })
    }

    pub(crate) fn launch_window_registered(&self, id: Uuid) -> bool {
        self.monitor
            .launch_intent
            .as_ref()
            .is_some_and(|launch| launch.id == id && launch.destination.is_some())
    }

    pub(crate) fn launch_step_foreground(&self, install: Uuid, id: Uuid, step: Step) -> bool {
        self.monitor.launch_intent.as_ref().is_some_and(|launch| {
            launch.game.install.id == install
                && self.focus.confirmed
                && self.focus.phase == focus::Phase::Idle
                && self.accepts_page_reply(step.role(), self.focus.epoch)
                && self
                    .focus
                    .active()
                    .is_some_and(|active| launch.accepts(id, step, &active, self.focus.epoch))
        })
    }

    pub(crate) fn current_launch_step(&self, install: Uuid, id: Uuid, step: Step) -> bool {
        self.launch_step_foreground(install, id, step)
            && self.monitor.launch_intent.as_ref().is_some_and(|launch| {
                (step == Step::Runtime
                    || launch.steam_root.as_ref() == self.launch_root(&launch.game))
                    && self.games.iter().any(|game| launch.applies(game))
            })
    }

    pub(crate) fn launch_step_available(&self, game: &db::Record) -> bool {
        let install = game.install.id;
        let id = game.id();
        !game.hidden
            && !self.patch_reserves(game)
            && !self.disk.blocks(install)
            && !self.transfers.blocks(install)
            && !self.workflow.reserves_install(&game.install)
            && !self.repairing(install)
            && !self.preparing_game(install)
            && !self.pending_player.contains_key(&id)
            && !self.archives.busy_for_repair(install)
            && !self.tasks.present(&id)
            && !self.dispatched.contains(&id)
            && !self.pending_launch.contains_key(&id)
            && !self.monitor.game_launches.contains_key(&id)
    }

    pub(crate) fn cancel_launch_step(&mut self, install: Uuid, id: Uuid, step: Step) {
        if self.planned_launch_step(install, id, step) {
            self.cancel_launch_intent();
        }
    }

    // Only go() can register the next task. The cold-window callback resumes
    // the already registered request without registering another navigation.
    pub(crate) fn launch_window_requested(&mut self, role: Role, task: &str) {
        if self
            .monitor
            .launch_intent
            .as_mut()
            .is_some_and(|launch| !launch.register(role, task))
        {
            self.cancel_launch_intent();
        }
    }

    pub(crate) fn launch_focus_to(&mut self, role: Option<Role>, task: &str) {
        if self
            .monitor
            .launch_intent
            .as_ref()
            .is_some_and(|launch| !role.is_some_and(|role| launch.awaiting(role, task)))
        {
            self.cancel_launch_intent();
        }
    }

    // Called after the selected instance and its page have been installed,
    // with input enabled for this generation. Replaying a page never calls it.
    pub(crate) fn launch_window_focused(&mut self) -> Result<()> {
        if self.monitor.launch_intent.is_none()
            || !self.focus.confirmed
            || self.focus.phase != focus::Phase::Idle
        {
            return Ok(());
        }
        let Some(target) = self.focus.active() else {
            self.cancel_launch_intent();
            return Ok(());
        };
        let Some(launch) = self.monitor.launch_intent.as_mut() else {
            return Ok(());
        };
        if !launch.activate(&target, self.focus.epoch) {
            self.cancel_launch_intent();
            return Ok(());
        }
        let install = launch.game.install.id;
        let id = launch.id;
        let step = launch.step;
        let task = launch.game.id();
        let unchanged = self.games.iter().any(|game| launch.applies(game));
        let wrong_review = step == Some(Step::Runtime)
            && (self.management_install(pages::GAME) != Some(install)
                || !matches!(self.pages.view(pages::GAME),
                    Some(View::Runtime(review)) if review.launches(install, id)));
        let wrong_layout = step == Some(Step::Layout)
            && self.pages.view(pages::LAYOUTS)
                != Some(View::LaunchLayout {
                    install,
                    intent: id,
                });
        if wrong_review
            || wrong_layout
            || !target
                .role
                .is_some_and(|role| self.accepts_page_reply(role, self.focus.epoch))
        {
            self.cancel_launch_intent();
            return Ok(());
        }
        if self.known_task(&task) {
            self.cancel_launch_intent();
            return self.open_task(&task);
        }
        if !unchanged {
            self.cancel_launch_intent();
            return Ok(());
        }
        if step == Some(Step::Home) {
            if let Some(launch) = self.take_launch_step(install, id, Step::Home) {
                self.continue_play(launch)?;
            }
        }
        Ok(())
    }

    fn launch_root(&self, game: &db::Record) -> Option<&wdeck_launcher::SteamRoot> {
        if !wdeck_launcher::gamescope_x86() {
            None
        } else if game.steam.is_some() {
            self.monitor.catalog.steam_root.as_ref()
        } else if game.install.runner == Runner::Proton {
            self.control
                .runtime
                .steam
                .as_ref()
                .and_then(|state| state.ready())
        } else {
            None
        }
    }

    pub(super) fn plan_launch(&mut self, mut launch: LaunchIntent, step: Step) -> Result<()> {
        let install = launch.game.install.id;
        let id = launch.id;
        // The runtime chooser validates its own selected root, including
        // discovery during the first scan. Preserve it for all later steps.
        launch.steam_root = self.launch_root(&launch.game).cloned();
        launch.plan(step);
        if step == Step::Sync {
            let Some(home) = self.focus.active().filter(|t| t.role == Some(Role::Home)) else {
                return Ok(());
            };
            launch.game = self.game(&install.to_string())?;
            if !launch.register(Role::Home, &home.task) || !launch.activate(&home, self.focus.epoch)
            {
                return Ok(());
            }
            self.monitor.launch_intent = Some(launch);
            return self.sync_launch(install, id);
        }
        self.monitor.launch_intent = Some(launch);
        let result = match step {
            Step::Sync => unreachable!(),
            Step::Runtime => self.review_before_play(install, id),
            Step::Layout => self.open_launch_layout(install, id),
            Step::Home => self.go("home"),
        };
        // A rejected entry must not be claimable by a future task activation.
        if result.is_err()
            || self.monitor.launch_intent.as_ref().is_some_and(|pending| {
                pending.id == id && pending.step == Some(step) && pending.destination.is_none()
            })
        {
            self.cancel_launch_step(install, id, step);
        }
        result
    }

    pub(crate) fn take_launch_step(
        &mut self,
        install: Uuid,
        id: Uuid,
        step: Step,
    ) -> Option<LaunchIntent> {
        if !self.planned_launch_step(install, id, step) {
            return None;
        }
        if !self.current_launch_step(install, id, step) {
            self.cancel_launch_intent();
            return None;
        }
        self.monitor.launch_intent.take()
    }

    pub(crate) fn finish_launch_layout(
        &mut self,
        install: Uuid,
        intent: Uuid,
        accepted: bool,
    ) -> Result<()> {
        if self.pages.view(pages::LAYOUTS) != Some(View::LaunchLayout { install, intent }) {
            return Ok(());
        }
        let Some(launch) = self.take_launch_step(install, intent, Step::Layout) else {
            return Ok(());
        };
        self.enter_layout(View::Layout(Some(install.to_string())))?;
        if accepted {
            self.continue_play(launch)
        } else {
            self.back_from_app(pages::LAYOUTS)
        }
    }

    pub(crate) fn finish_launch_runtime(
        &mut self,
        mut launch: LaunchIntent,
        game: &db::Record,
    ) -> Result<()> {
        launch.game.options.runtime = game.options.runtime.clone();
        self.continue_play(launch)
    }

    pub(crate) fn continue_play(&mut self, launch: LaunchIntent) -> Result<()> {
        let id = launch.game.id();
        if self.game(&id).is_ok_and(|game| launch.applies(&game)) {
            self.game_action_inner(&id, GameAction::Play, Some(launch))?;
        }
        Ok(())
    }
}
