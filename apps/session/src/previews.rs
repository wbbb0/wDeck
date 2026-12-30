//! Capture only the confirmed application base. Opening the switcher is not
//! a prerequisite: it can run its existing capture worker without a surface.
use super::*;

const PREVIEW_DELAY: Duration = Duration::from_millis(350);

type Candidate = (tasks::WindowIdentity, FilesFrame);

/// A closed editor is not evidence of a public buffer. Only the presentation
/// path can supply a new public frame; the default for a new client is denial.
#[derive(Default)]
pub(super) struct FilesPreview {
    client: u64,
    token: u64,
    private: bool,
    waiting_for: Option<u64>,
    pending: Option<Candidate>,
    public: Option<Candidate>,
}

impl FilesPreview {
    pub(super) fn authorized(&self, epoch: u64, id: u64) -> bool {
        self.private && self.client == epoch && self.token == id && self.waiting_for.is_none()
    }
    pub(super) fn shielded(&self) -> bool {
        self.private
    }

    fn begin(&mut self, request: PreviewShield, switcher: Option<u64>) -> bool {
        if request.token == 0 || (request.client == self.client && request.token <= self.token) {
            return false;
        }
        *self = Self {
            client: request.client,
            token: request.token,
            private: true,
            waiting_for: switcher,
            ..Self::default()
        };
        true
    }

    fn cleared(&mut self, request: PreviewShield, switcher: u64) -> bool {
        if self.client != request.client
            || self.token != request.token
            || !self.private
            || self.waiting_for != Some(switcher)
        {
            return false;
        }
        self.waiting_for = None;
        true
    }

    fn end(&mut self, client: u64, token: u64) -> bool {
        if !self.private || self.client != client || self.token != token {
            return false;
        }
        self.private = false;
        self.waiting_for = None;
        true
    }

    fn invalidate(&mut self) {
        self.pending = None;
        self.public = None;
    }

    fn stage(&mut self, candidate: Candidate) {
        self.invalidate();
        let frame = candidate.1;
        if !self.private
            && frame.privacy == self.token
            && (self.token == 0 || self.client == frame.client)
        {
            self.client = frame.client;
            self.pending = Some(candidate);
        }
    }

    fn publish(&mut self, candidate: Candidate) -> bool {
        if self.private || self.pending != Some(candidate) {
            return false;
        }
        self.public = self.pending.take();
        true
    }

    pub(super) fn source(
        &self,
        client: u64,
        window: &platform::WindowInfo,
        blurred: bool,
    ) -> Option<WindowPreview> {
        let (identity, frame) = self.public?;
        if self.private
            || frame.client != client
            || frame.privacy != self.token
            || identity != window.into()
        {
            return None;
        }
        let mut source = tasks::preview(window, blurred)?;
        source.files = Some(frame);
        Some(source)
    }
}

fn eligible(role: Option<Role>, task: &str) -> bool {
    // Import multiplexes several unrelated drafts through a single XID.
    // A foreign window has neither a verified launch owner nor a blur policy.
    match role {
        None => !task.starts_with("window:"),
        Some(Role::Files) => task == "files",
        _ => false,
    }
}

fn source(
    cards: &[Card],
    windows: &[platform::WindowInfo],
    base: &focus::Target,
    stable: bool,
) -> Option<(WindowPreview, bool)> {
    let card = cards.iter().find(|c| c.id == base.task && !c.paused)?;
    let preview = card.preview.as_ref().filter(|p| p.window == base.window)?;
    if !eligible(base.role, &base.task)
        || (base.role == Some(Role::Files)) != preview.files.is_some()
    {
        return None;
    }
    let window = windows.iter().find(|w| {
        w.window == preview.window
            && w.pid == preview.pid
            && w.start_time == Some(preview.start_time)
    })?;
    let implicit = window.kind == platform::WindowKind::ImplicitNormal;
    // An untyped window may be a short-lived surface from the same game.
    // Its first capture must have survived the normal foreground dwell.
    (!implicit || stable).then(|| (preview.clone(), implicit))
}

impl Core {
    pub(super) fn retire_files_preview(&mut self) {
        self.monitor.files_preview = FilesPreview::default();
        self.invalidate_files_preview();
    }

    pub(super) fn invalidate_files_preview(&mut self) {
        self.monitor.files_preview.invalidate();
        self.ui
            .emit(Role::Switcher, Event::ForgetPreview { id: "files".into() });
    }

    fn files_candidate(&self, scene: &focus::Scene) -> Option<Candidate> {
        let window = self.window_for(Role::Files)?;
        if scene.active_host() != Some(Role::Files)
            || scene.base.task != "files"
            || scene.base.window != window
        {
            return None;
        }
        let identity = self.tasks.windows.iter().find(|w| w.window == window)?;
        Some((
            identity.into(),
            FilesFrame {
                client: self.ui.epoch(Role::Files)?,
                generation: self.focus.epoch,
                content: self.ui.content(Role::Files)?,
                privacy: self.monitor.files_preview.token,
            },
        ))
    }

    // Snapshot the private epoch before the first-frame request. A shield,
    // client replacement or later activation invalidates this exact ticket.
    pub(super) fn stage_files_preview(&mut self, scene: &focus::Scene) {
        if let Some(candidate) = self.files_candidate(scene) {
            self.monitor.files_preview.stage(candidate);
        }
    }

    fn current_files_candidate(&self) -> Option<Candidate> {
        if !self.focus.confirmed
            || !self.monitor.seat.accepts_input()
            || self.control.leaving.is_some()
            || self.control.idle.input_blocked()
        {
            return None;
        }
        self.files_candidate(self.focus.current.as_ref()?)
    }

    pub(super) fn commit_files_preview(&mut self) {
        if let Some(candidate) = self.current_files_candidate() {
            self.monitor.files_preview.publish(candidate);
        }
    }

    pub(super) fn preview_privacy(
        &mut self,
        role: Role,
        epoch: u64,
        generation: u64,
        change: Privacy,
    ) {
        match (role, change) {
            (Role::Home | pages::SETTINGS, change) => {
                self.capture_privacy(role, epoch, generation, change);
            }
            (Role::Files, Privacy::Begin(token)) => {
                let request = PreviewShield {
                    client: epoch,
                    token,
                };
                let switcher = self.ui.epoch(Role::Switcher);
                if !self.monitor.files_preview.begin(request, switcher) {
                    return;
                }
                if self
                    .focus
                    .base()
                    .is_some_and(|target| target.role == Some(Role::Files))
                {
                    self.monitor.preview_timer = None;
                    self.monitor.departing_preview = None;
                }
                if switcher.is_some() {
                    // Revoke before publishing the placeholder card. The
                    // consumer acknowledges only after its capture has drained.
                    self.ui.emit(Role::Switcher, Event::ShieldPreview(request));
                    self.cards();
                } else {
                    self.ui.emit(Role::Files, Event::PreviewShielded(token));
                }
            }
            (Role::Switcher, Privacy::Cleared(request))
                if self.ui.epoch(Role::Files) == Some(request.client)
                    && self.monitor.files_preview.cleared(request, epoch) =>
            {
                self.ui
                    .emit(Role::Files, Event::PreviewShielded(request.token));
            }
            (Role::Files, Privacy::End(token)) if self.monitor.files_preview.end(epoch, token) => {
                if let Some((identity, frame)) = self.current_files_candidate() {
                    self.monitor.files_preview.stage((identity, frame));
                    self.ui.emit(
                        Role::Files,
                        Event::PresentFilesPreview(FilesPresentation {
                            window: identity.window,
                            frame,
                        }),
                    );
                }
            }
            (Role::Files, Privacy::Presented(proof)) => {
                let Some((identity, frame)) = self.current_files_candidate() else {
                    return;
                };
                if generation == frame.generation
                    && epoch == frame.client
                    && proof.window == identity.window
                    && proof.frame == frame
                    && self.monitor.files_preview.publish((identity, frame))
                {
                    self.monitor.preview_timer = Some(crossbeam_channel::after(PREVIEW_DELAY));
                }
            }
            _ => {}
        }
    }

    pub(super) fn schedule_preview(&mut self, scene: &focus::Scene) {
        self.monitor.preview_timer = None;
        if scene.layer.is_none() && eligible(scene.base.role, &scene.base.task) {
            // Let the first real content replace loading frames. No periodic sampling.
            self.monitor.preview_timer = Some(crossbeam_channel::after(PREVIEW_DELAY));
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
            self.capture_base(true);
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
            self.capture_base(false);
        }
    }

    fn capture_base(&mut self, stable: bool) {
        let Some(base) = self.focus.base().filter(|b| {
            eligible(b.role, &b.task)
                && self.control.leaving.is_none()
                && !self.control.idle.input_blocked()
        }) else {
            return;
        };
        let cards = self.card_list();
        let Some((source, allow_implicit_normal)) =
            source(&cards, &self.tasks.windows, base, stable && self.managed)
        else {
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
            self.ui.emit(
                Role::Switcher,
                Event::CapturePreview {
                    id,
                    source,
                    allow_implicit_normal,
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_current_consumer_and_editor_can_complete_the_shield() {
        let mut gate = FilesPreview::default();
        let first = PreviewShield {
            client: 7,
            token: 1,
        };
        let next = PreviewShield {
            client: 7,
            token: 2,
        };
        assert!(gate.begin(first, Some(3)));
        assert!(!gate.cleared(first, 4));
        gate.end(7, 1);
        assert!(!gate.cleared(first, 3));
        assert!(!gate.begin(first, Some(3)));
        assert!(gate.begin(next, Some(3)));
        gate.end(7, 1);
        assert!(!gate.cleared(first, 3));
        assert!(gate.cleared(next, 3));
        assert!(!gate.cleared(next, 3));
        let replacement = PreviewShield {
            client: 8,
            token: 2,
        };
        assert!(gate.begin(replacement, Some(4)));
        assert!(!gate.cleared(next, 4));
        assert!(gate.cleared(replacement, 4));
        assert!(gate.private && gate.public.is_none());
        gate.end(8, 2);
        assert!(!gate.private && gate.public.is_none());
    }

    #[test]
    fn files_need_new_public_pixels_from_the_same_instance_after_a_secret() {
        let mut gate = FilesPreview::default();
        let window = tasks::WindowIdentity {
            window: 12,
            pid: 8,
            start_time: Some(7),
        };
        let first = FilesFrame {
            client: 7,
            generation: 1,
            content: 2,
            privacy: 0,
        };
        gate.stage((window, first));
        assert!(gate.publish((window, first)));
        assert!(!gate.publish((window, first)));
        assert!(gate.begin(
            PreviewShield {
                client: 7,
                token: 4
            },
            Some(3)
        ));
        let frame = FilesFrame {
            privacy: 4,
            ..first
        };
        gate.stage((window, frame));
        assert!(!gate.publish((window, frame)));
        assert!(!gate.end(7, 3));
        assert!(gate.end(7, 4));
        assert!(gate.public.is_none());
        assert!(!gate.publish((window, frame)));
        gate.stage((window, frame));
        for stale in [
            first,
            FilesFrame { client: 8, ..frame },
            FilesFrame {
                generation: 2,
                ..frame
            },
            FilesFrame {
                content: 3,
                ..frame
            },
        ] {
            assert!(!gate.publish((window, stale)));
        }
        let reused = tasks::WindowIdentity {
            start_time: Some(8),
            ..window
        };
        assert!(!gate.publish((reused, frame)));
        assert!(gate.public.is_none());
        assert!(gate.publish((window, frame)));
        assert!(!gate.end(7, 4));
        assert_eq!(gate.public, Some((window, frame)));

        // Interruption between submission and receipt retires either kind
        // of proof, including a genuine first frame for a previous visit.
        gate.stage((window, frame));
        assert!(gate.begin(
            PreviewShield {
                client: 7,
                token: 5
            },
            None
        ));
        assert!(gate.end(7, 5));
        assert!(!gate.publish((window, frame)));
        assert!(gate.public.is_none());
    }

    #[test]
    fn only_the_live_confirmed_application_can_refresh_a_preview() {
        let base = focus::Target::ui(Role::Files, 12, "files".into());
        let mut card = Card {
            id: base.task.clone(),
            preview: Some(WindowPreview {
                files: Some(FilesFrame {
                    client: 1,
                    generation: 2,
                    content: 3,
                    privacy: 0,
                }),
                window: 12,
                pid: 4,
                start_time: 45,
                blurred: true,
            }),
            ..Default::default()
        };
        let mut window = platform::WindowInfo {
            window: 12,
            pid: 4,
            start_time: Some(45),
            app_id: 0,
            class: String::new(),
            title: String::new(),
            transient_for: None,
            kind: platform::WindowKind::Normal,
            override_redirect: false,
            modal: false,
            mapped: true,
            supports_delete: true,
            pid_verified: true,
            overlay: false,
        };
        let plan = |card: &Card, window: &platform::WindowInfo, stable| {
            source(
                std::slice::from_ref(card),
                std::slice::from_ref(window),
                &base,
                stable,
            )
        };
        let mut gate = FilesPreview::default();
        assert!(gate.source(1, &window, true).is_none());
        let frame = card.preview.as_mut().unwrap().files.take().unwrap();
        assert!(plan(&card, &window, false).is_none());
        gate.stage(((&window).into(), frame));
        assert!(gate.publish(((&window).into(), frame)));
        assert!(gate.source(2, &window, true).is_none());
        card.preview = gate.source(1, &window, true);
        window.start_time = Some(46);
        assert!(gate.source(1, &window, true).is_none());
        window.start_time = Some(45);
        gate.begin(
            PreviewShield {
                client: 1,
                token: 1,
            },
            None,
        );
        gate.end(1, 1);
        assert!(gate.source(1, &window, true).is_none());
        let (preview, implicit) = plan(&card, &window, false).unwrap();
        assert!(preview.blurred && !implicit);
        window.kind = platform::WindowKind::ImplicitNormal;
        assert!(plan(&card, &window, false).is_none());
        assert!(plan(&card, &window, true).unwrap().1);
        card.paused = true;
        assert!(plan(&card, &window, true).is_none());
        card.paused = false;
        window.start_time = Some(46);
        assert!(plan(&card, &window, true).is_none());
        window.start_time = Some(45);
        card.preview.as_mut().unwrap().window = 13;
        assert!(plan(&card, &window, true).is_none());
        assert!(!eligible(Some(Role::Import), "import:1"));
        assert!(!eligible(None, "window:12:4:45"));
        assert!(eligible(None, "steam"));
        assert!(eligible(None, "app:browser"));
    }
}
