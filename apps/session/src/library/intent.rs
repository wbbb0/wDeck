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
}

impl Step {
    fn role(self) -> Role {
        match self {
            Self::Runtime => pages::GAME,
            Self::Layout => Role::App(ManagementKind::Layouts),
            Self::Home => Role::Home,
        }
    }
}

pub(crate) struct LaunchIntent {
    pub(crate) id: Uuid,
    source: Target,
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
        self.step = Some(step);
        self.destination = None;
        self.active = None;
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
            && self.active.as_ref().is_some_and(|(active, generation)| {
                active == target && *generation == epoch
            })
    }
}

impl Core {
    pub(crate) fn cancel_launch_intent(&mut self) {
        self.monitor.launch_intent = None;
    }

    pub(crate) fn current_launch_step(&self, install: Uuid, id: Uuid, step: Step) -> bool {
        self.monitor.launch_intent.as_ref().is_some_and(|launch| {
            launch.game.install.id == install
                && self.focus.active().is_some_and(|active| {
                    launch.accepts(id, step, &active, self.focus.epoch)
                })
        })
    }

    pub(crate) fn cancel_launch_step(&mut self, install: Uuid, id: Uuid, step: Step) {
        if self.monitor.launch_intent.as_ref().is_some_and(|launch| {
            launch.id == id && launch.game.install.id == install && launch.step == Some(step)
        }) {
            self.cancel_launch_intent();
        }
    }

    // Called synchronously by go() after resolving a UI task. ready_window()
    // re-enters go() once for the same cold destination.
    pub(crate) fn launch_window_requested(&mut self, role: Role, task: &str) {
        if let Some(launch) = self.monitor.launch_intent.as_mut() {
            if launch.destination.as_deref() == Some(task)
                && self.waiting.as_ref().is_some_and(|(host, id, passive, _)| {
                    *host == role && id == task && !*passive
                })
            {
                return;
            }
            if !launch.register(role, task) {
                self.cancel_launch_intent();
            }
        }
    }

    // Called after the selected instance and its page have been installed,
    // with input enabled for this generation. Replaying a page never calls it.
    pub(crate) fn launch_window_focused(&mut self) -> Result<()> {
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
        if !unchanged || wrong_review
            || !target.role.is_some_and(|role| self.accepts_page_reply(role, self.focus.epoch))
        {
            self.cancel_launch_intent();
            return Ok(());
        }
        if self.known_task(&task) {
            self.cancel_launch_intent();
            return self.open_task(&task);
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
            self.control.runtime.steam.as_ref().and_then(|state| state.ready())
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
        self.monitor.launch_intent = Some(launch);
        let result = match step {
            Step::Runtime => self.review_before_play(install, id),
            Step::Layout => self.open_launch_layout(install, id),
            Step::Home => self.go("home"),
        };
        // A rejected entry must not be claimable by a future task activation.
        if result.is_err() || self.monitor.launch_intent.as_ref().is_some_and(|pending| {
            pending.id == id && pending.step == Some(step) && pending.destination.is_none()
        }) {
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
        let launch = self.monitor.launch_intent.as_ref()?;
        if launch.id != id || launch.game.install.id != install || launch.step != Some(step) {
            return None;
        }
        let launch = self.monitor.launch_intent.take()?;
        let active = self.focus.active()?;
        (self.accepts_page_reply(step.role(), self.focus.epoch)
            && launch.accepts(id, step, &active, self.focus.epoch)
            && (step == Step::Runtime || launch.steam_root.as_ref() == self.launch_root(&launch.game))
            && self.games.iter().any(|game| launch.applies(game)))
        .then_some(launch)
    }

    pub(crate) fn finish_launch_layout(
        &mut self,
        install: Uuid,
        intent: Uuid,
        accepted: bool,
    ) -> Result<()> {
        if let Some(launch) = self.take_launch_step(install, intent, Step::Layout) {
            if accepted {
                self.continue_play(launch)?;
            }
        }
        Ok(())
    }

    pub(crate) fn finish_launch_runtime(
        &mut self,
        mut launch: LaunchIntent,
        game: &db::Record,
    ) -> Result<()> {
        launch.game.options.runtime = game.options.runtime.clone();
        self.continue_play(launch)
    }

    fn continue_play(&mut self, launch: LaunchIntent) -> Result<()> {
        let id = launch.game.id();
        if self.game(&id).is_ok_and(|game| launch.applies(&game)) {
            self.game_action_inner(&id, GameAction::Play, Some(launch))?;
        }
        Ok(())
    }
}
