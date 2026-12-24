//! One cancellable visual handoff. Never keep an XID or grant input here.
//! The outgoing layer owns the keyboard until the normal focus handshake.
use super::*;

#[derive(Default)]
pub(super) struct Motion {
    pub timer: Option<Receiver<Instant>>,
    exit: Option<Exit>,
    slide: Option<(u64, String, i8)>,
    reverse: bool,
    serial: u64,
}
struct Exit {
    generation: u64,
    role: Role,
    destination: String,
}

impl Motion {
    pub fn closing(&self, epoch: u64) -> bool {
        self.exit.as_ref().is_some_and(|e| e.generation == epoch)
    }
    pub fn take_cold_slide(&mut self, epoch: u64) -> Option<(String, i8)> {
        self.slide
            .take()
            .filter(|s| s.0 == epoch)
            .map(|(_, id, sign)| (id, sign))
    }
    pub fn continue_slide(&mut self, epoch: u64, slide: Option<(String, i8)>) {
        self.slide = slide.map(|(id, sign)| (epoch, id, sign));
    }
    pub fn cancel(&mut self) {
        self.slide = None;
        self.timer = None;
        self.exit = None;
    }
    pub fn accepts(&self, generation: u64, role: Role, token: u64) -> bool {
        self.serial == token
            && self
                .exit
                .as_ref()
                .is_some_and(|e| e.generation == generation && e.role == role)
    }
    fn start(&mut self, epoch: u64, role: Role, destination: String) -> u64 {
        self.serial = self.serial.wrapping_add(1);
        self.exit = Some(Exit {
            generation: epoch,
            role,
            destination,
        });
        // Normally dismissed by the UI after painting its last frame. Never
        // depend indefinitely on a wedged window or an unavailable notifier.
        self.timer = Some(crossbeam_channel::after(Duration::from_millis(500)));
        self.serial
    }
    fn finish(&mut self, epoch: u64, role: Option<Role>) -> Option<String> {
        self.timer = None;
        self.exit
            .take()
            .filter(|e| e.generation == epoch && Some(e.role) == role)
            .map(|e| e.destination)
    }
}

impl Core {
    pub(super) fn reverse_exit(&mut self, role: Role) -> bool {
        let generation = self.focus.epoch;
        if !self.monitor.motion.closing(generation) {
            return false;
        }
        self.monitor.motion.cancel();
        self.ui.emit(
            role,
            Event::Transition {
                generation,
                token: 0,
                destination: String::new(),
                direction: 0,
            },
        );
        true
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
        if self.theme.reduced || !self.ui.alive(role) || self.control.leaving.is_some() {
            return self.go(id);
        }
        let generation = self.focus.epoch;
        let token = self.monitor.motion.start(generation, role, id.into());
        self.ui.emit(
            role,
            Event::Transition {
                generation,
                token,
                destination: id.into(),
                direction,
            },
        );
        Ok(())
    }
    pub(super) fn finish_motion(&mut self) -> Result<()> {
        let role = self.focus.active().and_then(|t| t.role);
        if let Some(task) = self.monitor.motion.finish(self.focus.epoch, role) {
            // Resolve from the fresh inventory. A task may have closed mid-animation.
            if self.known_task(&task) {
                return self.go(&task);
            }
            return self.resume();
        }
        Ok(())
    }
    pub(super) fn return_from_layer(&mut self) -> Result<()> {
        let key = self
            .owner_task()
            .filter(|k| self.known_task(k))
            .unwrap_or_else(|| "home".into());
        self.depart(&key, 0)
    }
    pub(super) fn slide_task(&mut self, id: &str) -> Result<()> {
        if self.theme.reduced
            || self.focus.active().is_none()
            || self.focus.overlay.is_some()
            || self.owner_task().as_deref() == Some(id)
        {
            return self.go(id);
        }
        let direction = if self.monitor.motion.reverse { -1 } else { 1 };
        self.monitor.motion.reverse = !self.monitor.motion.reverse;
        self.layer(Role::Switcher, false)?;
        self.monitor.motion.slide = Some((self.focus.epoch, id.into(), direction));
        Ok(())
    }
    pub(super) fn animate_slide(&mut self) -> Result<()> {
        if let Some((epoch, task, direction)) = self.monitor.motion.slide.take() {
            if epoch == self.focus.epoch && self.known_task(&task) {
                self.depart(&task, direction)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cancelled_exit_cannot_hide_reopened_layer() {
        let mut motion = Motion::default();
        motion.start(1, Role::Shell, "home".into());
        assert!(motion.closing(1));
        motion.cancel();
        assert!(motion.timer.is_none());
        assert!(motion.finish(1, Some(Role::Shell)).is_none());
        let previous = motion.start(1, Role::Shell, "home".into());
        motion.cancel();
        let active = motion.start(1, Role::Shell, "home".into());
        assert!(!motion.accepts(1, Role::Shell, previous));
        assert!(!motion.accepts(1, Role::Switcher, active));
        assert!(motion.accepts(1, Role::Shell, active));
        motion.start(2, Role::Switcher, "files".into());
        assert!(motion.finish(3, Some(Role::Switcher)).is_none());
        motion.start(4, Role::Switcher, "files".into());
        assert!(motion.finish(4, Some(Role::Shell)).is_none());
        motion.start(5, Role::Shell, "home".into());
        assert_eq!(motion.finish(5, Some(Role::Shell)).as_deref(), Some("home"));
        assert!(motion.finish(5, Some(Role::Shell)).is_none());
    }
}
