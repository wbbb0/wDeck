//! Cosmetic handoffs retain stable task keys. Scene changes still use the normal
//! release, compositor, output and verification sequence.
use super::*;

#[derive(Default)]
pub(super) struct Motion {
    pub timer: Option<Receiver<Instant>>,
    exit: Option<Exit>,
    pending: Option<(u64, Move)>,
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
    game_target: Option<focus::Target>,
}
struct Move {
    role: Role,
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

    pub fn game_to_refocus(&self, epoch: u64) -> Option<&str> {
        self.waiting_game_at(epoch)
            .or_else(|| {
                let exit = self.exit.as_ref()?;
                (exit.generation == epoch && exit.game_target.is_some())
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
            exit.generation == epoch && exit.game_target.is_some() && exit.destination == task
        });
        if expanding {
            self.finish(epoch, Some(Role::Home));
        }
        if waiting {
            self.waiting_launch = None;
        }
        waiting || expanding
    }

    pub fn pending_for(&self, epoch: u64) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|(generation, _)| *generation == epoch)
    }
    pub fn closing(&self, epoch: u64) -> bool {
        self.exit.as_ref().is_some_and(|e| e.generation == epoch)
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
        let pending = self
            .pending
            .take()
            .filter(|(old, _)| cold_switcher && *old == epoch);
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
    fn start(&mut self, exit: Exit) -> u64 {
        self.serial = self.serial.wrapping_add(1);
        self.exit = Some(exit);
        self.timer = Some(crossbeam_channel::after(Duration::from_millis(500)));
        self.serial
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
    pub(super) fn waiting_game(&self) -> Option<&str> {
        let generation = self.focus.epoch;
        self.focus
            .valid(generation, Role::Home)
            .then(|| self.monitor.motion.waiting_game_at(generation))
            .flatten()
    }

    pub(super) fn show_launch_card(&mut self, id: &str, status: Option<&'static str>) -> bool {
        if !self.focus.valid(self.focus.epoch, Role::Home)
            || (status.is_none() && self.theme.reduced)
        {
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
        if let Some(status) = status {
            let Some(game) = self.games.iter().find(|r| r.id() == id) else {
                return false;
            };
            spec.launch = Some(Box::new(LaunchArt {
                title: game.install.name.clone(),
                art: game.install.art.clone(),
                status: status.into(),
            }));
        } else {
            spec.art = self.task_identity(id).1;
        }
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
        game_target: Option<focus::Target>,
    ) -> Result<()> {
        if self.theme.reduced
            || !self.ui.alive(self.focus.page_host(role))
            || self.control.leaving.is_some()
        {
            return self.complete_departure(destination);
        }
        let generation = self.focus.epoch;
        let token = self.monitor.motion.start(Exit {
            generation,
            role,
            destination: destination.into(),
            direction,
            visual: visual.clone(),
            game_target,
        });
        self.emit_page(
            role,
            Event::Transition {
                generation,
                token,
                destination: destination.into(),
                direction,
                visual,
            },
        );
        Ok(())
    }

    pub(super) fn reverse_exit(&mut self, role: Role) -> Result<bool> {
        let generation = self.focus.epoch;
        let Some(exit) = self.monitor.motion.finish(generation, Some(role)) else {
            return Ok(false);
        };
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
        if let Some(v) = exit.visual {
            if v.source != "home"
                && self.owner_task().as_deref() == Some("home")
                && self.switchable_task(&v.source)
            {
                if v.kind == MotionKind::RevealHome {
                    self.switcher_over(&v.source)?;
                } else if v.kind == MotionKind::ShrinkHome {
                    self.go(&v.source)?;
                }
            }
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
        if id == "home" && role == Role::Switcher {
            return self.show_home();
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

    pub(super) fn open_ready_game(&mut self, target: focus::Target) -> Result<()> {
        let task = target.task.clone();
        self.open_task_to(&task, Some(target))
    }

    fn open_task_to(&mut self, id: &str, game_target: Option<focus::Target>) -> Result<()> {
        if id != "home"
            && self.switchable_task(id)
            && self
                .focus
                .active()
                .is_some_and(|t| t.role == Some(Role::Home))
        {
            let (_, art) = self.task_identity(id);
            let mut spec = visual(MotionKind::ExpandFromHome, "home", Some(id));
            self.monitor.motion.waiting_launch = None;
            spec.art = art;
            spec.rect = self.monitor.motion.anchor_for(id);
            return self.motion_exit_to(Role::Home, id, 0, Some(spec), game_target);
        }
        self.go(id)
    }

    pub(super) fn show_home(&mut self) -> Result<()> {
        let Some(owner) = self.focus.active() else {
            return self.go("home");
        };
        let source = self.owner_task().unwrap_or_else(|| "home".into());
        if owner.role == Some(Role::Home) {
            if !self.reverse_exit(Role::Home)? && self.waiting_game().is_some() {
                self.dismiss_launch_card();
            }
            return Ok(());
        }
        if self.theme.reduced || (owner.role == Some(Role::Shell) && source == "home") {
            return self.go("home");
        }
        if source == "home" {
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
        let (kind, anchor) = if owner.role == Some(Role::Switcher) {
            (MotionKind::RevealHome, None)
        } else {
            (MotionKind::ShrinkHome, Some(source.as_str()))
        };
        let pending = Move {
            role: Role::Switcher,
            destination: "home".into(),
            direction: 0,
            visual: visual(kind, &source, anchor),
        };
        // The switcher remains opaque until the compositor has switched to a
        // verified Home base. Fading over the outgoing game would expose it again.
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
        self.switcher_over("home")?;
        self.monitor.motion.pending = Some((self.focus.epoch, pending));
        Ok(())
    }

    fn complete_departure(&mut self, destination: &str) -> Result<()> {
        if destination == Role::Switcher.task() && self.focus.nested_sidebar() {
            return self.switcher_sidebar(false);
        }
        if let Some(next) = self.keyboard_return_scene(destination) {
            return self.request_focus(next);
        }
        self.go(destination)
    }
    pub(super) fn finish_motion(&mut self) -> Result<()> {
        let role = self.focus.active().and_then(|t| t.role);
        if let Some(exit) = self.monitor.motion.finish(self.focus.epoch, role) {
            if let Some(target) = &exit.game_target {
                if !self.game_launch_active(&target.task, Instant::now()) {
                    self.emit_home_motion(None);
                    return self.expire_launches();
                }
                if self
                    .tasks
                    .target(&target.task, |w, p| self.ui.owns(w, p))
                    .as_ref()
                    != Some(target)
                {
                    if !self.wait_for_game(&exit.destination)? {
                        self.emit_home_motion(None);
                    }
                    return Ok(());
                }
            }
            if self.switchable_task(&exit.destination)
                || exit.destination == Role::Switcher.task() && self.focus.nested_sidebar()
            {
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
    pub(super) fn return_from_layer(&mut self) -> Result<()> {
        if self.focus.nested_sidebar() {
            return self.motion_exit(Role::Shell, Role::Switcher.task(), 0, None);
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
        if self.owner_task().as_deref() == Some("home") {
            return self.open_task(id);
        }
        if self.theme.reduced
            || self.focus.active().is_none()
            || self.focus.overlay.is_some()
            || self.owner_task().as_deref() == Some(id)
        {
            return self.go(id);
        }
        let direction = if self.monitor.motion.reverse { -1 } else { 1 };
        self.monitor.motion.reverse = !self.monitor.motion.reverse;
        let source = self.owner_task().unwrap_or_else(|| "home".into());
        self.layer(Role::Switcher, false)?;
        self.monitor.motion.pending = Some((
            self.focus.epoch,
            Move {
                role: Role::Switcher,
                destination: id.into(),
                direction,
                visual: visual(MotionKind::Slide, &source, Some(id)),
            },
        ));
        Ok(())
    }
    pub(super) fn animate_switcher(&mut self) -> Result<()> {
        if let Some((epoch, mut pending)) = self.monitor.motion.pending.take() {
            if epoch == self.focus.epoch && self.switchable_task(&pending.destination) {
                if pending.visual.kind == MotionKind::ShrinkHome {
                    pending.visual.rect = self.monitor.motion.anchor_for(&pending.visual.source);
                }
                return self.motion_exit(
                    pending.role,
                    &pending.destination,
                    pending.direction,
                    Some(pending.visual),
                );
            }
            return self.resume();
        }
        let source = self.owner_task().unwrap_or_else(|| "home".into());
        let generation = self.focus.epoch;
        self.ui.emit(
            Role::Switcher,
            Event::Transition {
                generation,
                token: 0,
                destination: String::new(),
                direction: 0,
                visual: Some(visual(
                    MotionKind::Enter,
                    &source,
                    (source != "home").then_some(source.as_str()),
                )),
            },
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn focus_revalidation_only_restores_the_exact_saved_generation() {
        let mut motion = Motion::default();
        motion.restore_launch_after_refocus(4, "game".into());
        assert_eq!(motion.game_to_refocus(4), Some("game"));
        assert_eq!(motion.game_to_refocus(5), None);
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
            game_target: Some(target),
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
    fn cancelled_exit_cannot_hide_reopened_layer() {
        let mut motion = Motion::default();
        let exit = |generation| Exit {
            generation,
            role: Role::Shell,
            destination: "home".into(),
            direction: 0,
            visual: None,
            game_target: None,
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
