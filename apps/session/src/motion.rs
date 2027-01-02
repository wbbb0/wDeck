//! Cosmetic handoffs retain stable task keys. Scene changes still use the normal
//! release, compositor, output and verification sequence.
use super::*;

#[derive(Default)]
pub(super) struct Motion {
    pub timer: Option<Receiver<Instant>>,
    exit: Option<Exit>,
    pending: Option<(u64, Pending)>,
    reverse: bool,
    serial: u64,
    launch_anchors: VecDeque<(String, LaunchRect)>,
    waiting_launch: Option<WaitingLaunch>,
    launch_after_refocus: Option<(u64, String)>,
}
#[derive(PartialEq, Eq)]
struct WaitingLaunch {
    generation: u64,
    task: String,
    status: Option<&'static str>,
}

struct Exit {
    generation: u64,
    role: Role,
    destination: String,
    direction: i8,
    visual: Option<TransitionSpec>,
    launch_target: Option<focus::Target>,
    step: ExitStep,
}

enum ExitStep {
    Depart,
    ReturnWindow,
    RetractSlide,
    Prepared(Move),
    ReplaceBase { source: String },
}

enum Pending {
    Open(Move),
    Base {
        base: focus::Target,
        host: u32,
        finish: AfterBase,
    },
}

enum AfterBase {
    Animate(Move),
    Depart,
}

struct Move {
    destination: String,
    direction: i8,
    visual: TransitionSpec,
}

impl Motion {
    fn waiting_game_at(&self, epoch: u64) -> Option<&str> {
        self.waiting_launch
            .as_ref()
            .filter(|launch| launch.generation == epoch && launch.status.is_some())
            .map(|launch| launch.task.as_str())
    }

    pub fn launch_to_refocus(&self, epoch: u64) -> Option<&str> {
        self.waiting_launch
            .as_ref()
            .filter(|launch| launch.generation == epoch)
            .map(|launch| launch.task.as_str())
            .or_else(|| {
                let exit = self.exit.as_ref()?;
                (exit.generation == epoch && exit.launch_target.is_some())
                    .then_some(exit.destination.as_str())
            })
            .or_else(|| {
                let (generation, task) = self.launch_after_refocus.as_ref()?;
                (*generation == epoch).then_some(task.as_str())
            })
    }

    pub fn restore_launch_after_refocus(&mut self, epoch: u64, task: String) {
        self.launch_after_refocus = Some((epoch, task));
    }

    pub fn take_restored_launch(&mut self, epoch: u64) -> Option<String> {
        self.launch_after_refocus
            .take()
            .filter(|(generation, _)| *generation == epoch)
            .map(|(_, task)| task)
    }

    fn retire_launch(&mut self, task: &str, epoch: u64) -> bool {
        if self
            .launch_after_refocus
            .as_ref()
            .is_some_and(|(generation, id)| *generation == epoch && id == task)
        {
            self.launch_after_refocus = None;
        }
        let waiting = self
            .waiting_launch
            .as_ref()
            .is_some_and(|launch| launch.generation == epoch && launch.task == task);
        let expanding = self.exit.as_ref().is_some_and(|exit| {
            exit.generation == epoch && exit.launch_target.is_some() && exit.destination == task
        });
        if expanding {
            self.finish(epoch, Some(Role::Home));
        }
        if waiting {
            self.waiting_launch = None;
        }
        waiting || expanding
    }

    fn take_pending(&mut self, epoch: u64, scene: &focus::Scene) -> Option<Pending> {
        let (generation, pending) = self.pending.take()?;
        if generation != epoch || scene.owner().role != Some(Role::Switcher) {
            return None;
        }
        match &pending {
            Pending::Open(motion) if motion.visual.source == scene.base.task => Some(pending),
            Pending::Base { base, host, .. }
                if *base == scene.base && scene.switcher() == Some(*host) =>
            {
                Some(pending)
            }
            _ => None,
        }
    }
    pub fn closing(&self, epoch: u64) -> bool {
        self.exit.as_ref().is_some_and(|e| e.generation == epoch)
    }
    // During direct resume the switcher is only a presentation layer.
    // Repeated shortcuts must not treat it as an open task grid.
    fn resuming_from_home(&self, epoch: u64) -> bool {
        self.exit.as_ref().is_some_and(|exit| {
            exit.generation == epoch
                && exit.role == Role::Switcher
                && match &exit.step {
                    ExitStep::Prepared(motion) => motion.visual.kind == MotionKind::ExpandFromHome,
                    ExitStep::Depart | ExitStep::ReturnWindow => exit
                        .visual
                        .as_ref()
                        .is_some_and(|v| v.kind == MotionKind::ExpandFromHome),
                    ExitStep::ReplaceBase { source } => source == "home",
                    ExitStep::RetractSlide => false,
                }
        })
    }
    pub fn set_anchor(&mut self, task: String, rect: Option<LaunchRect>) {
        self.forget_anchor(&task);
        if let Some(rect) = rect.filter(|rect| rect.fits()) {
            if self.launch_anchors.len() == MAX_LAUNCH_ANCHORS {
                let _ = self.launch_anchors.pop_front();
            }
            self.launch_anchors.push_back((task, rect));
        }
    }
    pub fn forget_anchor(&mut self, task: &str) {
        self.launch_anchors.retain(|(id, _)| id != task);
    }
    pub fn clear_anchors(&mut self) {
        self.launch_anchors.clear();
    }
    fn anchor_for(&self, task: &str) -> Option<LaunchRect> {
        self.launch_anchors
            .iter()
            .find(|(id, _)| id == task)
            .map(|(_, rect)| *rect)
    }
    pub fn refresh_focus(&mut self, epoch: u64, generation: u64, cold_switcher: bool) {
        let pending = self.pending.take().filter(|(old, pending)| {
            cold_switcher && *old == epoch && matches!(pending, Pending::Open(_))
        });
        self.cancel();
        self.pending = pending.map(|(_, pending)| (generation, pending));
    }
    pub fn cancel(&mut self) {
        self.pending = None;
        self.timer = None;
        self.exit = None;
        self.waiting_launch = None;
        self.launch_after_refocus = None;
    }
    pub fn accepts(&self, generation: u64, role: Role, token: u64) -> bool {
        self.serial == token
            && self
                .exit
                .as_ref()
                .is_some_and(|e| e.generation == generation && e.role == role)
    }
    fn stage(&mut self, exit: Exit) -> u64 {
        self.serial = self.serial.wrapping_add(1).max(1);
        self.timer = None;
        self.exit = Some(exit);
        self.serial
    }
    fn start(&mut self, exit: Exit) -> u64 {
        let generation = exit.generation;
        let token = self.stage(exit);
        self.arm(generation);
        token
    }
    pub(super) fn arm(&mut self, generation: u64) {
        let Some(exit) = self
            .exit
            .as_ref()
            .filter(|exit| exit.generation == generation)
        else {
            return;
        };
        let timeout = match exit.step {
            ExitStep::Depart | ExitStep::ReturnWindow => Duration::from_millis(500),
            _ => Duration::from_millis(250),
        };
        self.timer
            .get_or_insert_with(|| crossbeam_channel::after(timeout));
    }
    fn finish(&mut self, epoch: u64, role: Option<Role>) -> Option<Exit> {
        self.timer = None;
        self.exit
            .take()
            .filter(|e| e.generation == epoch && Some(e.role) == role)
    }
}

fn visual(kind: MotionKind, source: &str, anchor: Option<&str>) -> TransitionSpec {
    TransitionSpec {
        kind,
        source: source.into(),
        anchor: anchor.map(str::to_owned),
        rect: None,
        art: String::new(),
        launch: None,
    }
}

impl Core {
    fn emit_home_motion(&self, visual: Option<TransitionSpec>) {
        self.ui.emit(
            Role::Home,
            Event::Transition {
                generation: self.focus.epoch,
                token: 0,
                destination: String::new(),
                direction: 0,
                visual,
            },
        );
    }
    pub(super) fn waiting_launch(&self) -> Option<&str> {
        let epoch = self.focus.epoch;
        self.monitor
            .motion
            .waiting_launch
            .as_ref()
            .filter(|waiting| waiting.generation == epoch && self.focus.valid(epoch, Role::Home))
            .map(|waiting| waiting.task.as_str())
    }

    pub(super) fn waiting_game(&self) -> Option<&str> {
        let generation = self.focus.epoch;
        self.focus
            .valid(generation, Role::Home)
            .then(|| self.monitor.motion.waiting_game_at(generation))
            .flatten()
    }

    pub(super) fn show_launch_card(&mut self, id: &str, status: Option<&'static str>) -> bool {
        if !self.focus.valid(self.focus.epoch, Role::Home) {
            return false;
        }
        let waiting = WaitingLaunch {
            generation: self.focus.epoch,
            task: id.to_owned(),
            status,
        };
        if self.monitor.motion.waiting_launch.as_ref() == Some(&waiting) {
            return true;
        }
        let mut spec = visual(MotionKind::LaunchWaiting, "home", Some(id));
        spec.rect = self.monitor.motion.anchor_for(id);
        let launch = if let Some(status) = status {
            let Some(game) = self.games.iter().find(|r| r.id() == id) else {
                return false;
            };
            LaunchArt {
                title: game.install.name.clone(),
                art: game.install.art.clone(),
                status: status.into(),
            }
        } else {
            let (title, icon) = self.task_identity(id);
            LaunchArt {
                title,
                art: wdeck_protocol::Artwork {
                    icon,
                    ..Default::default()
                },
                status: "正在启动…".into(),
            }
        };
        spec.launch = Some(Box::new(launch));
        self.monitor.motion.waiting_launch = Some(waiting);
        self.emit_home_motion(Some(spec));
        true
    }
    pub(super) fn clear_launch_card(&mut self, id: &str) {
        if self.monitor.motion.retire_launch(id, self.focus.epoch) {
            self.emit_home_motion(None);
        }
    }
    pub(super) fn dismiss_launch_card(&mut self) -> bool {
        let Some(launch) = self.monitor.motion.waiting_launch.take() else {
            return false;
        };
        if launch.generation != self.focus.epoch {
            return false;
        }
        self.emit_home_motion(None);
        self.disarm_launch(&launch.task);
        true
    }

    fn disarm_launch(&mut self, task: &str) {
        if self.launching.as_deref() == Some(task) {
            self.launching = None;
            self.monitor.launch_gate = Default::default();
        }
    }
    fn motion_exit(
        &mut self,
        role: Role,
        destination: &str,
        direction: i8,
        visual: Option<TransitionSpec>,
    ) -> Result<()> {
        self.motion_exit_to(role, destination, direction, visual, None)
    }

    fn motion_exit_to(
        &mut self,
        role: Role,
        destination: &str,
        direction: i8,
        visual: Option<TransitionSpec>,
        launch_target: Option<focus::Target>,
    ) -> Result<()> {
        if self.theme.reduced
            || !self.ui.alive(self.focus.page_host(role))
            || self.control.leaving.is_some()
        {
            return self.complete_departure(destination);
        }
        self.start_motion(Exit {
            generation: self.focus.epoch,
            role,
            destination: destination.into(),
            direction,
            visual,
            launch_target,
            step: ExitStep::Depart,
        });
        Ok(())
    }

    fn start_motion(&mut self, exit: Exit) {
        let role = exit.role;
        let generation = exit.generation;
        let destination = exit.destination.clone();
        let direction = exit.direction;
        let visual = exit.visual.clone();
        // The candidate cannot submit TransitionDone until CommitFrame.
        let token = if self.monitor.frame.is_some() {
            self.monitor.motion.stage(exit)
        } else {
            self.monitor.motion.start(exit)
        };
        self.emit_page(
            role,
            Event::Transition {
                generation,
                token,
                destination,
                direction,
                visual,
            },
        );
    }

    fn emit_switcher_motion(&self, visual: Option<TransitionSpec>) {
        self.ui.emit(
            Role::Switcher,
            Event::Transition {
                generation: self.focus.epoch,
                token: 0,
                destination: String::new(),
                direction: 0,
                visual,
            },
        );
    }

    fn prepare_switcher(&mut self, motion: Move) {
        self.start_motion(Exit {
            generation: self.focus.epoch,
            role: Role::Switcher,
            destination: motion.destination.clone(),
            direction: 0,
            visual: Some(visual(MotionKind::HoldTask, &motion.visual.source, None)),
            launch_target: None,
            step: ExitStep::Prepared(motion),
        });
    }

    fn hold_for_base(&mut self, destination: &str, source: String) {
        self.start_motion(Exit {
            generation: self.focus.epoch,
            role: Role::Switcher,
            destination: destination.into(),
            direction: 0,
            visual: Some(visual(MotionKind::HoldTask, destination, None)),
            launch_target: None,
            step: ExitStep::ReplaceBase { source },
        });
    }

    pub(super) fn reverse_exit(&mut self, role: Role) -> Result<bool> {
        let generation = self.focus.epoch;
        // The second Back belongs to the same return. Do not consume its
        // paint token or restart the deadline while the images are moving.
        if self.monitor.motion.exit.as_ref().is_some_and(|e| {
            e.generation == generation && e.role == role && matches!(e.step, ExitStep::RetractSlide)
        }) {
            return Ok(true);
        }
        let Some(exit) = self.monitor.motion.finish(generation, Some(role)) else {
            return Ok(false);
        };
        if role == Role::Switcher {
            self.cancel_switcher_selection();
        }
        if let Some(slide) = exit.visual.as_ref().filter(|v| v.kind == MotionKind::Slide) {
            self.start_motion(Exit {
                generation,
                role,
                destination: slide.source.clone(),
                direction: exit.direction,
                visual: Some(visual(MotionKind::HoldTask, &slide.source, None)),
                launch_target: None,
                step: ExitStep::RetractSlide,
            });
            return Ok(true);
        }
        // The grid is never shown during a direct resume. Retract the
        // pinned frame to Home and wait for that paint before removing the layer.
        if role == Role::Switcher
            && exit
                .visual
                .as_ref()
                .is_some_and(|v| v.kind == MotionKind::ExpandFromHome)
        {
            self.hold_for_base("home", "home".into());
            return Ok(true);
        }
        let source = match &exit.step {
            ExitStep::Prepared(motion) => Some(motion.visual.source.as_str()),
            ExitStep::ReplaceBase { source } => Some(source.as_str()),
            ExitStep::RetractSlide => None,
            ExitStep::Depart | ExitStep::ReturnWindow => exit.visual.as_ref().and_then(|v| {
                (v.source != "home"
                    && matches!(v.kind, MotionKind::ShrinkHome | MotionKind::RevealHome))
                .then_some(v.source.as_str())
            }),
        };
        if let Some(source) = source {
            if self.switcher_target(source).is_none() {
                self.go("home")?;
            } else if self.owner_task().as_deref() == Some(source) {
                self.complete_departure(source)?;
            } else {
                self.hold_for_base(source, self.owner_task().unwrap_or_else(|| "home".into()));
            }
            return Ok(true);
        }
        let reverse = exit.visual.as_ref().filter(|v| match v.kind {
            MotionKind::ExpandTask | MotionKind::ExpandFromHome => true,
            MotionKind::RevealHome => v.source == "home",
            _ => false,
        });
        self.emit_page(
            role,
            Event::Transition {
                generation,
                token: 0,
                destination: String::new(),
                direction: exit.direction,
                visual: reverse.cloned(),
            },
        );
        if role == Role::Home {
            self.disarm_launch(&exit.destination);
        }
        Ok(true)
    }

    pub(super) fn depart(&mut self, id: &str, direction: i8) -> Result<()> {
        let Some(role) = self
            .focus
            .active()
            .and_then(|t| t.role)
            .filter(|r| r.is_layer())
        else {
            return self.go(id);
        };
        if role == Role::Switcher {
            if id == "home" {
                return self.show_home();
            }
            if self.theme.reduced {
                return self.change_switcher_base(id, AfterBase::Depart);
            }
        }
        let spec = (role == Role::Switcher).then(|| {
            visual(
                if direction == 0 {
                    MotionKind::ExpandTask
                } else {
                    MotionKind::Slide
                },
                self.owner_task().as_deref().unwrap_or("home"),
                Some(id),
            )
        });
        self.motion_exit(role, id, direction, spec)
    }

    pub(super) fn open_task(&mut self, id: &str) -> Result<()> {
        self.open_task_to(id, None)
    }

    pub(super) fn open_ready_window(&mut self, target: focus::Target) -> Result<()> {
        let task = target.task.clone();
        self.open_task_to(&task, Some(target))
    }

    fn open_task_to(&mut self, id: &str, launch_target: Option<focus::Target>) -> Result<()> {
        if id != "home"
            && self.switchable_task(id)
            && self
                .focus
                .active()
                .is_some_and(|t| t.role == Some(Role::Home))
        {
            self.monitor.motion.waiting_launch = None;
            if self.theme.reduced || self.control.leaving.is_some() {
                return self.open_without_motion(id, launch_target);
            }
            let mut spec = visual(MotionKind::ExpandFromHome, "home", Some(id));
            spec.rect = self.monitor.motion.anchor_for(id);
            // Only a newly verified launch completes the Home waiting screen.
            // Live tasks use the switcher's identity-checked preview, including
            // when the user double-presses Home instead of selecting a tile.
            if launch_target.is_none() {
                return self.open_switcher(Move {
                    destination: id.into(),
                    direction: 0,
                    visual: spec,
                });
            }
            spec.art = self.task_identity(id).1;
            return self.motion_exit_to(Role::Home, id, 0, Some(spec), launch_target);
        }
        self.open_without_motion(id, launch_target)
    }

    fn open_without_motion(
        &mut self,
        id: &str,
        launch_target: Option<focus::Target>,
    ) -> Result<()> {
        let Some(base) = launch_target else {
            return self.go(id);
        };
        if self.launch_handoff_allowed() && self.switchable_task(id) && !self.activity.closing(id) {
            self.request_window(focus::Scene { base, layer: None })?;
        }
        Ok(())
    }

    pub(super) fn show_home(&mut self) -> Result<()> {
        let Some(owner) = self.focus.active() else {
            return self.go("home");
        };
        let source = self.owner_task().unwrap_or_else(|| "home".into());
        if owner.role == Some(Role::Home) {
            if !self.reverse_exit(Role::Home)? && self.waiting_launch().is_some() {
                self.dismiss_launch_card();
            }
            return Ok(());
        }
        if self.theme.reduced {
            if owner.role == Some(Role::Switcher) {
                return self.change_switcher_base("home", AfterBase::Depart);
            }
            return self.go("home");
        }
        if source == "home" {
            if owner.role != Some(Role::Switcher) {
                return self.go("home");
            }
            if self.monitor.motion.resuming_from_home(self.focus.epoch) {
                self.reverse_exit(Role::Switcher)?;
                return Ok(());
            }
            return self.motion_exit(
                Role::Switcher,
                "home",
                0,
                Some(visual(MotionKind::RevealHome, "home", None)),
            );
        }
        if self.window_for(Role::Home).is_none() {
            return self.go("home");
        }
        if owner.role == Some(Role::Switcher) {
            let motion = Move {
                destination: "home".into(),
                direction: 0,
                visual: visual(MotionKind::RevealHome, &source, None),
            };
            // The existing grid provides the cover while the base changes.
            return self.switch_home_base(motion);
        }
        self.open_switcher(Move {
            destination: "home".into(),
            direction: 0,
            visual: visual(MotionKind::ShrinkHome, &source, Some(&source)),
        })
    }

    fn open_switcher(&mut self, motion: Move) -> Result<()> {
        self.layer(Role::Switcher, false)?;
        self.monitor.motion.pending = Some((self.focus.epoch, Pending::Open(motion)));
        Ok(())
    }

    fn switch_home_base(&mut self, motion: Move) -> Result<()> {
        // Prepare Home behind the cover so its first visible frame can be
        // revealed by the switcher once the new base has been verified.
        self.ui.emit(
            Role::Home,
            Event::Activation {
                sidebar: false,
                generation: self.focus.epoch,
                active: false,
                visible: true,
                task: "home".into(),
            },
        );
        self.change_switcher_base("home", AfterBase::Animate(motion))
    }

    fn change_switcher_base(&mut self, destination: &str, finish: AfterBase) -> Result<()> {
        let Some(base) = self.switcher_target(destination) else {
            // Import tasks can outlive the single UI that presents them.
            return if destination == "home"
                || (destination.starts_with("import:")
                    && self.switchable_task(destination)
                    && self.window_for(Role::Import).is_none())
            {
                self.complete_departure(destination)
            } else {
                self.resume()
            };
        };
        let Some(host) = self
            .focus
            .current
            .as_ref()
            .and_then(focus::Scene::switcher)
            .filter(|host| self.window_for(Role::Switcher) == Some(*host))
        else {
            return self.complete_departure(destination);
        };
        if self.focus.base() == Some(&base) {
            return self.finish_base(finish, &base.task);
        }
        self.request_focus(focus::Scene {
            base: base.clone(),
            layer: Some(focus::Layer::new(Role::Switcher, host, false)),
        })?;
        self.monitor.motion.pending =
            Some((self.focus.epoch, Pending::Base { base, host, finish }));
        Ok(())
    }

    fn finish_base(&mut self, finish: AfterBase, task: &str) -> Result<()> {
        match finish {
            AfterBase::Animate(mut motion) => {
                if motion.visual.kind == MotionKind::ShrinkHome {
                    motion.visual.rect = self.monitor.motion.anchor_for(&motion.visual.source);
                }
                self.motion_exit(Role::Switcher, task, motion.direction, Some(motion.visual))
            }
            AfterBase::Depart => self.complete_departure(task),
        }
    }

    fn complete_departure(&mut self, destination: &str) -> Result<()> {
        if destination == Role::Switcher.task() && self.focus.nested_sidebar() {
            return self.switcher_sidebar(false);
        }
        if let Some(next) = self.keyboard_return_scene(destination) {
            return self.request_focus(next);
        }
        if let Some(scene) = self.focus.current.as_ref().filter(|scene| {
            scene.sidebar_host().is_some()
                && scene.base.role.is_none()
                && scene.base.task == destination
        }) {
            let Some(base) = self.resume_window(scene) else {
                return self.go("home");
            };
            return self.request_focus(focus::Scene { base, layer: None });
        }
        self.go(destination)
    }
    pub(super) fn finish_motion(&mut self) -> Result<()> {
        self.complete_motion(false)
    }

    pub(super) fn motion_painted(&mut self) -> Result<()> {
        self.complete_motion(true)
    }

    fn complete_motion(&mut self, painted: bool) -> Result<()> {
        let role = self.focus.active().and_then(|t| t.role);
        if let Some(exit) = self.monitor.motion.finish(self.focus.epoch, role) {
            match exit.step {
                ExitStep::Prepared(motion) => return self.present_switcher(motion, painted),
                ExitStep::ReplaceBase { .. } => {
                    return self.change_switcher_base(&exit.destination, AfterBase::Depart);
                }
                ExitStep::ReturnWindow => return self.finish_window_return(),
                ExitStep::RetractSlide => {
                    if let Some(target) = self.switcher_return() {
                        return match target {
                            Some(base) if base.task == exit.destination => self.reveal_window(base),
                            _ => self.go("home"),
                        };
                    }
                    if self.owner_task().as_deref() != Some(&exit.destination)
                        || !self.switchable_task(&exit.destination)
                    {
                        return self.go("home");
                    }
                    return self.complete_departure(&exit.destination);
                }
                ExitStep::Depart => {}
            }
            if let Some(target) = &exit.launch_target {
                if !self.launch_handoff_allowed() {
                    self.emit_home_motion(None);
                    return self.find_launch();
                }
                let application = self.application_launch_active(&target.task);
                if !application && !self.game_launch_active(&target.task, Instant::now()) {
                    self.emit_home_motion(None);
                    return self.expire_launches();
                }
                if self.tasks.launch_target(&target.task).as_ref() != Some(target) {
                    if application {
                        self.show_launch_card(&exit.destination, None);
                        return self.find_launch();
                    }
                    if !self.wait_for_game(&exit.destination)? {
                        self.emit_home_motion(None);
                    }
                    return Ok(());
                }
                return self.open_without_motion(&exit.destination, exit.launch_target);
            }
            if self.switchable_task(&exit.destination)
                || exit.destination == Role::Switcher.task() && self.focus.nested_sidebar()
            {
                if exit.role == Role::Switcher
                    && exit.destination != "home"
                    && self.owner_task().as_deref() != Some(exit.destination.as_str())
                {
                    self.hold_for_base(
                        &exit.destination,
                        self.owner_task().unwrap_or_else(|| "home".into()),
                    );
                    return Ok(());
                }
                return self.complete_departure(&exit.destination);
            }
            if exit.role == Role::Home {
                self.disarm_launch(&exit.destination);
                self.ui.emit(
                    Role::Home,
                    Event::Transition {
                        generation: exit.generation,
                        token: 0,
                        destination: String::new(),
                        direction: 0,
                        visual: None,
                    },
                );
                return Ok(());
            }
            return self.resume();
        }
        Ok(())
    }
    pub(super) fn finish_window_return(&mut self) -> Result<()> {
        if let Some(Some(base)) = self.switcher_return() {
            self.reveal_window(base)
        } else {
            self.go("home")
        }
    }

    pub(super) fn return_from_layer(&mut self) -> Result<()> {
        if self.focus.nested_sidebar() {
            return self.motion_exit(Role::Shell, Role::Switcher.task(), 0, None);
        }
        if self.focus.valid(self.focus.epoch, Role::Switcher) {
            if let Some(target) = self.switcher_return() {
                let Some(base) = target else {
                    return self.go("home");
                };
                if self.theme.reduced || self.switcher_target(&base.task).as_ref() != Some(&base) {
                    return self.finish_window_return();
                }
                self.start_motion(Exit {
                    generation: self.focus.epoch,
                    role: Role::Switcher,
                    destination: base.task.clone(),
                    direction: 0,
                    visual: Some(visual(MotionKind::ExpandTask, &base.task, Some(&base.task))),
                    launch_target: None,
                    step: ExitStep::ReturnWindow,
                });
                return Ok(());
            }
        }
        let key = self
            .owner_task()
            .filter(|k| self.switchable_task(k))
            .unwrap_or_else(|| "home".into());
        self.depart(&key, 0)
    }
    pub(super) fn slide_task(&mut self, id: &str) -> Result<()> {
        if id == "home" {
            return self.show_home();
        }
        if self.focus.valid(self.focus.epoch, Role::Switcher) {
            if self.monitor.motion.resuming_from_home(self.focus.epoch) {
                return Ok(());
            }
            return self.depart(id, 0);
        }
        if self.owner_task().as_deref() == Some("home") {
            return self.open_task(id);
        }
        if self.theme.reduced
            || self.focus.active().is_none()
            || self
                .focus
                .overlay
                .as_ref()
                .is_some_and(|layer| !layer.passthrough())
            || self.owner_task().as_deref() == Some(id)
        {
            return self.go(id);
        }
        let direction = if self.monitor.motion.reverse { -1 } else { 1 };
        self.monitor.motion.reverse = !self.monitor.motion.reverse;
        let source = self.owner_task().unwrap_or_else(|| "home".into());
        self.open_switcher(Move {
            destination: id.into(),
            direction,
            visual: visual(MotionKind::Slide, &source, Some(id)),
        })
    }

    fn present_switcher(&mut self, motion: Move, painted: bool) -> Result<()> {
        if motion.visual.kind == MotionKind::Enter {
            self.emit_switcher_motion((painted && !self.theme.reduced).then_some(motion.visual));
            return Ok(());
        }
        if !self.switchable_task(&motion.destination) {
            return self.resume();
        }
        if motion.visual.kind == MotionKind::ShrinkHome {
            if !painted || self.theme.reduced {
                return self.change_switcher_base("home", AfterBase::Depart);
            }
            return self.switch_home_base(motion);
        }
        if !painted || self.theme.reduced {
            return self.change_switcher_base(&motion.destination, AfterBase::Depart);
        }
        self.motion_exit(
            Role::Switcher,
            &motion.destination,
            motion.direction,
            Some(motion.visual),
        )
    }

    pub(super) fn animate_switcher(&mut self, scene: &focus::Scene, retained: bool) -> Result<()> {
        match self.monitor.motion.take_pending(self.focus.epoch, scene) {
            Some(Pending::Open(motion)) => {
                if self.theme.reduced {
                    return self.present_switcher(motion, false);
                }
                self.prepare_switcher(motion);
                return Ok(());
            }
            Some(Pending::Base { base, finish, .. }) => {
                return self.finish_base(finish, &base.task)
            }
            None => {}
        }
        if retained || self.theme.reduced {
            // A normal sidebar return or compositor recovery can keep the
            // window alive after retiring its previous visual and timer.
            self.emit_switcher_motion(None);
        } else {
            let source = &scene.base.task;
            self.prepare_switcher(Move {
                destination: String::new(),
                direction: 0,
                visual: visual(
                    MotionKind::Enter,
                    source,
                    (source != "home").then_some(source),
                ),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn switcher_scene(task: &str, base: u32, host: u32) -> focus::Scene {
        focus::Scene {
            base: focus::Target {
                task: task.into(),
                role: (task == "home").then_some(Role::Home),
                window: base,
                app_id: base,
            },
            layer: Some(focus::Layer::new(Role::Switcher, host, false)),
        }
    }

    fn shrink_home() -> Move {
        Move {
            destination: "home".into(),
            direction: 0,
            visual: visual(MotionKind::ShrinkHome, "game", Some("game")),
        }
    }

    #[test]
    fn direct_resume_is_not_a_task_grid_or_a_new_launch() {
        let mut motion = Motion::default();
        let expanding = visual(MotionKind::ExpandFromHome, "home", Some("game"));
        let exit = |role, visual, step| Exit {
            generation: 7,
            role,
            destination: "game".into(),
            direction: 0,
            visual: Some(visual),
            launch_target: None,
            step,
        };
        motion.start(exit(
            Role::Switcher,
            visual(MotionKind::HoldTask, "home", None),
            ExitStep::Prepared(Move {
                destination: "game".into(),
                direction: 0,
                visual: expanding.clone(),
            }),
        ));
        assert!(motion.resuming_from_home(7));
        motion.start(exit(Role::Switcher, expanding.clone(), ExitStep::Depart));
        assert!(motion.resuming_from_home(7));
        assert!(!motion.resuming_from_home(8));
        motion.start(exit(Role::Home, expanding, ExitStep::Depart));
        assert!(!motion.resuming_from_home(7));
        motion.start(exit(
            Role::Switcher,
            visual(MotionKind::ExpandTask, "home", Some("game")),
            ExitStep::Depart,
        ));
        assert!(!motion.resuming_from_home(7));
    }

    #[test]
    fn only_an_opening_waits_for_a_cold_switcher() {
        let game = switcher_scene("game", 20, 60);
        let home = switcher_scene("home", 1, 60);
        let mut motion = Motion {
            pending: Some((8, Pending::Open(shrink_home()))),
            ..Default::default()
        };
        motion.refresh_focus(8, 9, true);
        assert!(matches!(
            motion.take_pending(9, &game),
            Some(Pending::Open(_))
        ));
        motion.pending = Some((8, Pending::Open(shrink_home())));
        motion.refresh_focus(8, 9, false);
        assert!(motion.take_pending(9, &game).is_none());

        motion.pending = Some((
            8,
            Pending::Base {
                base: home.base.clone(),
                host: 60,
                finish: AfterBase::Animate(shrink_home()),
            },
        ));
        motion.refresh_focus(8, 9, true);
        assert!(motion.take_pending(9, &home).is_none());
    }

    #[test]
    fn a_prepared_move_rejects_delayed_frames_after_its_focus_generation_changes() {
        let mut motion = Motion::default();
        let first = motion.start(Exit {
            generation: 8,
            role: Role::Switcher,
            destination: "home".into(),
            direction: 0,
            visual: Some(visual(MotionKind::HoldTask, "game", None)),
            launch_target: None,
            step: ExitStep::Prepared(shrink_home()),
        });
        assert!(motion.accepts(8, Role::Switcher, first));
        assert!(!motion.accepts(8, Role::Shell, first));
        assert!(!motion.accepts(9, Role::Switcher, first));
        let painted = motion.finish(8, Some(Role::Switcher)).unwrap();
        assert!(matches!(painted.step, ExitStep::Prepared(_)));
        motion.refresh_focus(8, 9, false);
        assert!(!motion.accepts(9, Role::Switcher, first));
        assert!(motion.timer.is_none());
    }

    #[test]
    fn cold_switcher_timeout_is_armed_only_for_the_committed_generation() {
        let mut motion = Motion::default();
        let token = motion.stage(Exit {
            generation: 8,
            role: Role::Switcher,
            destination: "home".into(),
            direction: 0,
            visual: None,
            launch_target: None,
            step: ExitStep::Prepared(shrink_home()),
        });
        assert!(motion.timer.is_none());
        motion.arm(7);
        assert!(motion.timer.is_none());
        motion.arm(8);
        assert!(motion.timer.is_some());
        assert!(motion.accepts(8, Role::Switcher, token));
        motion.cancel();
        motion.arm(8);
        assert!(motion.timer.is_none());
    }

    #[test]
    fn a_base_handoff_requires_the_verified_base_window_and_switcher_host() {
        let mut motion = Motion::default();
        let home = switcher_scene("home", 1, 60);
        for (generation, scene, accepted) in [
            (8, home.clone(), false),
            (9, switcher_scene("game", 20, 60), false),
            (9, switcher_scene("home", 2, 60), false),
            (9, switcher_scene("home", 1, 61), false),
            (9, home.with_sidebar(true).unwrap(), false),
            (9, home.clone(), true),
        ] {
            motion.pending = Some((
                9,
                Pending::Base {
                    base: home.base.clone(),
                    host: 60,
                    finish: AfterBase::Animate(shrink_home()),
                },
            ));
            assert_eq!(motion.take_pending(generation, &scene).is_some(), accepted);
            assert!(motion.take_pending(9, &home).is_none());
        }
    }

    #[test]
    fn each_live_task_keeps_only_its_own_home_entry() {
        let mut motion = Motion::default();
        let first = LaunchRect {
            x: 100,
            y: 200,
            width: 70,
            height: 110,
        };
        let second = LaunchRect { x: 270, ..first };
        motion.set_anchor("app:a".into(), Some(first));
        motion.set_anchor("app:b".into(), Some(second));
        motion.cancel();
        assert_eq!(motion.anchor_for("app:a"), Some(first));
        assert_eq!(motion.anchor_for("app:b"), Some(second));
        assert_eq!(motion.anchor_for("app:c"), None);
        motion.set_anchor("app:a".into(), Some(LaunchRect { x: 990, ..first }));
        assert_eq!(motion.anchor_for("app:a"), None);
        assert_eq!(motion.anchor_for("app:b"), Some(second));
        motion.clear_anchors();
        assert_eq!(motion.anchor_for("app:b"), None);
    }

    #[test]
    fn recent_anchor_writes_survive_the_capacity_limit() {
        let mut motion = Motion::default();
        let rect = LaunchRect {
            x: 100,
            y: 200,
            width: 70,
            height: 110,
        };
        for task in 0..MAX_LAUNCH_ANCHORS {
            motion.set_anchor(task.to_string(), Some(rect));
        }
        let updated = LaunchRect { x: 150, ..rect };
        motion.set_anchor("0".into(), Some(updated));
        assert_eq!(motion.launch_anchors.len(), MAX_LAUNCH_ANCHORS);
        motion.set_anchor("overflow".into(), Some(rect));
        assert_eq!(motion.launch_anchors.len(), MAX_LAUNCH_ANCHORS);
        assert_eq!(motion.anchor_for("0"), Some(updated));
        assert_eq!(motion.anchor_for("1"), None);
        assert_eq!(motion.anchor_for("2"), Some(rect));
        assert_eq!(motion.anchor_for("overflow"), Some(rect));
    }

    #[test]
    fn a_home_wait_does_not_survive_leaving_and_returning() {
        let mut motion = Motion {
            waiting_launch: Some(WaitingLaunch {
                generation: 4,
                task: "game".into(),
                status: Some("waiting"),
            }),
            ..Default::default()
        };
        assert_eq!(motion.waiting_game_at(4), Some("game"));
        assert_eq!(motion.waiting_game_at(5), None);
        assert!(!motion.retire_launch("other", 4));
        motion.refresh_focus(4, 5, false);
        motion.refresh_focus(5, 6, false);
        assert!(motion.waiting_game_at(6).is_none());
        assert!(!motion.retire_launch("game", 4));
    }

    #[test]
    fn application_wait_can_survive_revalidation_but_is_not_a_game_prompt() {
        let motion = Motion {
            waiting_launch: Some(WaitingLaunch {
                task: "app:files".into(),
                generation: 8,
                status: None,
            }),
            ..Default::default()
        };
        assert_eq!(motion.launch_to_refocus(8), Some("app:files"));
        assert_eq!(motion.launch_to_refocus(9), None);
        assert!(motion.waiting_game_at(8).is_none());
    }

    #[test]
    fn focus_revalidation_only_restores_the_exact_saved_generation() {
        let mut motion = Motion::default();
        motion.restore_launch_after_refocus(4, "game".into());
        assert_eq!(motion.launch_to_refocus(4), Some("game"));
        assert_eq!(motion.launch_to_refocus(5), None);
        assert_eq!(motion.take_restored_launch(3), None);
        assert_eq!(motion.take_restored_launch(4), None);
        motion.restore_launch_after_refocus(5, "game".into());
        assert_eq!(motion.take_restored_launch(5).as_deref(), Some("game"));
        assert_eq!(motion.take_restored_launch(5), None);
        motion.restore_launch_after_refocus(6, "game".into());
        motion.refresh_focus(6, 7, false);
        assert_eq!(motion.take_restored_launch(7), None);
        motion.restore_launch_after_refocus(8, "game".into());
        motion.retire_launch("game", 8);
        assert_eq!(motion.take_restored_launch(8), None);
    }

    #[test]
    fn ending_a_launch_retires_its_expansion_timer_and_acknowledgement() {
        let mut motion = Motion::default();
        let target = focus::Target {
            task: "game".into(),
            window: 12,
            app_id: 42,
            role: None,
        };
        let token = motion.start(Exit {
            generation: 3,
            role: Role::Home,
            direction: 0,
            destination: target.task.clone(),
            visual: Some(visual(
                MotionKind::ExpandFromHome,
                "home",
                Some(&target.task),
            )),
            launch_target: Some(target),
            step: ExitStep::Depart,
        });
        assert!(!motion.retire_launch("other", 3));
        assert!(!motion.retire_launch("game", 2));
        assert!(motion.accepts(3, Role::Home, token));
        assert!(motion.timer.is_some());
        assert!(motion.retire_launch("game", 3));
        assert!(motion.timer.is_none());
        assert!(!motion.accepts(3, Role::Home, token));
        assert!(motion.finish(3, Some(Role::Home)).is_none());
    }

    #[test]
    #[ignore = "needs isolated X11"]
    fn frame_actor_slide_waits_for_the_return_paint_and_consumes_back_once() -> Result<()> {
        ensure!(enabled("WD_ISOLATED"));
        let temp = tempfile::tempdir()?;
        let (tx, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(pages::fixture_paths(temp.path())?, false, tx, updates)?;
        pages::present_actor(&mut core, Role::Home)?;
        core.focus.request(switcher_scene("source", 20, 60));
        core.focus.commands();
        core.focus.phase = focus::Phase::Verify;
        core.focus.commit(core.focus.compositor).unwrap();
        let generation = core.focus.epoch;
        let host = Role::Switcher;
        for direction in [-1, 1] {
            let token = core.monitor.motion.start(Exit {
                generation,
                role: host,
                destination: "destination".into(),
                direction,
                visual: Some(visual(MotionKind::Slide, "source", Some("destination"))),
                launch_target: None,
                step: ExitStep::Depart,
            });
            assert!(core.reverse_exit(host)?);
            let returning = core.monitor.motion.serial;
            assert_ne!(token, returning);
            assert!(!core.monitor.motion.accepts(generation, host, token));
            assert!(core.reverse_exit(host)?);
            assert!(core.monitor.motion.accepts(generation, host, returning));
            let exit = core.monitor.motion.finish(generation, Some(host)).unwrap();
            assert_eq!(exit.destination, "source");
            assert!(matches!(exit.visual.unwrap().kind, MotionKind::HoldTask));
            assert!(core.monitor.motion.finish(generation, Some(host)).is_none());
        }
        Ok(())
    }

    #[test]
    fn cancelled_exit_cannot_hide_reopened_layer() {
        let mut motion = Motion::default();
        let exit = |generation| Exit {
            generation,
            role: Role::Shell,
            destination: "home".into(),
            direction: 0,
            visual: None,
            launch_target: None,
            step: ExitStep::Depart,
        };
        let previous = motion.start(exit(1));
        assert!(motion.closing(1));
        motion.cancel();
        assert!(motion.timer.is_none());
        let active = motion.start(exit(1));
        assert!(!motion.accepts(1, Role::Shell, previous));
        assert!(!motion.accepts(1, Role::Switcher, active));
        assert!(motion.accepts(1, Role::Shell, active));
        assert!(motion.finish(2, Some(Role::Shell)).is_none());
        motion.start(exit(3));
        assert_eq!(
            motion.finish(3, Some(Role::Shell)).unwrap().destination,
            "home"
        );
        assert!(motion.finish(3, Some(Role::Shell)).is_none());
    }
}
