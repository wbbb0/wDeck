//! Capture only the confirmed application base. Opening the switcher is not
//! a prerequisite: it can run its existing capture worker without a surface.
use super::*;

fn eligible(role: Option<Role>, task: &str) -> bool {
    // Import multiplexes several unrelated drafts through a single XID.
    // A foreign window has neither a verified launch owner nor a blur policy.
    match role {
        None => !task.starts_with("window:"),
        Some(Role::Files) => true,
        _ => false,
    }
}

fn source(cards: &[Card], base: &focus::Target) -> Option<WindowPreview> {
    let card = cards.iter().find(|c| c.id == base.task && !c.paused)?;
    card.preview
        .as_ref()
        .filter(|p| p.window == base.window)
        .cloned()
}

impl Core {
    pub(super) fn schedule_preview(&mut self, scene: &focus::Scene) {
        self.monitor.preview_timer = None;
        if scene.layer.is_none() && eligible(scene.base.role, &scene.base.task) {
            // Let the first real content replace loading frames. No periodic sampling.
            self.monitor.preview_timer = Some(crossbeam_channel::after(Duration::from_millis(350)));
        }
    }

    pub(super) fn plan_departure_preview(&mut self, departing: bool) {
        self.monitor.preview_timer = None;
        self.monitor.departing_preview =
            (self.focus.confirmed && departing).then_some(self.focus.epoch);
    }

    pub(super) fn capture_stable_preview(&mut self) {
        self.monitor.preview_timer = None;
        if self.focus.confirmed {
            self.capture_base();
        }
    }

    pub(super) fn capture_departure_preview(&mut self) {
        // Output release always precedes capture work, even on a cold launch.
        // The last committed base is still selected until the compositor step.
        if self
            .monitor
            .departing_preview
            .take()
            .and_then(|epoch| epoch.checked_add(1))
            == Some(self.focus.epoch)
        {
            self.capture_base();
        }
    }

    fn capture_base(&mut self) {
        let Some(base) = self.focus.base().filter(|b| {
            eligible(b.role, &b.task)
                && self.control.leaving.is_none()
                && !self.control.idle.input_blocked()
        }) else {
            return;
        };
        let cards = self.card_list();
        let Some(source) = source(&cards, base) else {
            return;
        };
        let id = base.task.clone();
        if self
            .ui
            .standby_switcher(&self.paths.bin, &self.theme, &self.status)
            .is_ok()
        {
            // Authorize the same identity in the worker before issuing a capture.
            self.ui.emit(Role::Switcher, Event::Tasks(cards));
            self.ui
                .emit(Role::Switcher, Event::CapturePreview { id, source });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_live_confirmed_application_can_refresh_a_preview() {
        let base = focus::Target::ui(Role::Files, 12, "files".into());
        let mut card = Card {
            id: base.task.clone(),
            preview: Some(WindowPreview {
                window: 12,
                pid: 4,
                start_time: 45,
                blurred: true,
            }),
            ..Default::default()
        };
        assert!(source(std::slice::from_ref(&card), &base).unwrap().blurred);
        card.paused = true;
        assert!(source(std::slice::from_ref(&card), &base).is_none());
        card.paused = false;
        card.preview.as_mut().unwrap().window = 13;
        assert!(source(&[card], &base).is_none());
        assert!(!eligible(Some(Role::Import), "import:1"));
        assert!(!eligible(None, "window:12:4:45"));
        assert!(eligible(None, "steam"));
        assert!(eligible(None, "app:browser"));
    }
}
