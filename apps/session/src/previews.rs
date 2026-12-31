//! Capture only the confirmed application base. Opening the switcher is not
//! a prerequisite: it can run its existing capture worker without a surface.
use super::*;

const PREVIEW_DELAY: Duration = Duration::from_millis(350);

#[derive(Default)]
pub(super) struct BuiltinPreviews {
    slots: VecDeque<Slot>,
    flight: Option<Flight>,
}

// A window may host multiple independent tasks. Re-entering one replaces
// its authority but leaves the last safe image available until revocation.
struct Slot {
    task: String,
    window: tasks::WindowIdentity,
    client: u64,
    generation: u64,
    serial: u64,
    last: Option<PublicFrame>,
}

struct Flight {
    proof: PublicPresentation,
    consumer: u64,
    frozen: bool,
    deadline: Instant,
}

impl BuiltinPreviews {
    fn watch(&mut self, task: &str, window: tasks::WindowIdentity, client: u64, generation: u64) {
        let last = self
            .slots
            .iter()
            .find(|s| s.task == task && s.window == window && s.client == client)
            .and_then(|s| s.last);
        self.slots.retain(|s| s.task != task);
        self.slots.push_front(Slot {
            task: task.into(),
            window,
            client,
            generation,
            serial: 0,
            last,
        });
        self.slots.truncate(32);
    }

    fn report(&mut self, proof: PublicPresentation, public: bool) -> Option<&str> {
        let frame = proof.frame;
        let slot = self.slots.iter_mut().find(|s| {
            s.window.window == proof.window
                && s.client == frame.client
                && s.generation == frame.generation
        })?;
        if frame.privacy <= slot.serial {
            return None;
        }
        slot.serial = frame.privacy;
        slot.last = public.then_some(frame);
        Some(&slot.task)
    }

    fn lookup(
        &self,
        task: &str,
        client: u64,
        windows: &[platform::WindowInfo],
        verified: impl FnOnce(&platform::WindowInfo) -> bool,
    ) -> Option<WindowPreview> {
        let slot = self
            .slots
            .iter()
            .find(|s| s.task == task && s.client == client)?;
        let window = windows
            .iter()
            .find(|w| slot.window == (*w).into())
            .filter(|w| verified(w))?;
        let mut source = tasks::preview(window, false)?;
        source.builtin = Some(slot.last?);
        Some(source)
    }
}

/// Files must drain the switcher before opening a password or share surface.
#[derive(Default)]
pub(super) struct FilesPreview {
    client: u64,
    token: u64,
    private: bool,
    waiting_for: Option<u64>,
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
}

fn eligible(role: Option<Role>, task: &str) -> bool {
    // A foreign window has neither a verified launch owner nor a blur policy.
    role.map_or_else(
        || !task.starts_with("window:"),
        |r| r.is_builtin_app() && r != Role::Home,
    )
}

fn source(
    cards: &[Card],
    windows: &[platform::WindowInfo],
    base: &focus::Target,
    stable: bool,
) -> Option<(WindowPreview, bool)> {
    let card = cards.iter().find(|c| c.id == base.task && !c.paused)?;
    let preview = card.preview.as_ref().filter(|p| p.window == base.window)?;
    if !eligible(base.role, &base.task) || base.role.is_some() != preview.builtin.is_some() {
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
    pub(super) fn builtin_preview(&self, task: &str) -> Option<WindowPreview> {
        let role = self.task_role(task)?;
        let client = self.ui.epoch(role)?;
        if !self.switchable_task(task)
            || self.share.sharing_window(role, client)
            || (role == Role::Files && self.monitor.files_preview.shielded())
        {
            return None;
        }
        self.monitor
            .builtin_previews
            .lookup(task, client, &self.tasks.windows, |w| {
                self.ui.verified(role, w)
            })
    }

    fn preview_owner(&self, proof: PublicPresentation) -> Option<(Role, &focus::Target)> {
        let base = self.focus.base()?;
        let role = base.role?;
        let frame = proof.frame;
        (eligible(Some(role), &base.task)
            && self.focus.unobstructed()
            && !self.editing_screen()
            && !self.share.sharing_window(role, frame.client)
            && (role != pages::SETTINGS || self.pages.capture_page(role))
            && self.monitor.seat.accepts_input()
            && self.control.leaving.is_none()
            && !self.control.idle.input_blocked()
            && self.focus.epoch == frame.generation
            && base.window == proof.window
            && self.ui.epoch(role) == Some(frame.client)
            && self.ui.content(role) == Some(frame.content)
            && self.task_role(&base.task) == Some(role)
            && self.switchable_task(&base.task)
            && self.window_for(role) == Some(proof.window))
        .then_some((role, base))
    }

    fn sample_builtin(&mut self, sender: Role, proof: PublicPresentation) {
        let Some((role, base)) = self.preview_owner(proof) else {
            return;
        };
        if role != sender {
            return;
        }
        let id = base.task.clone();
        if self.monitor.builtin_previews.report(proof, true) != Some(id.as_str()) {
            return;
        }
        self.capture_base(true, Some(proof));
    }

    fn check_builtin(&mut self, sender: Role, proof: PublicPresentation, frozen: bool) {
        let Some((role, base)) = self.preview_owner(proof) else {
            return;
        };
        if sender != if frozen { Role::Switcher } else { role }
            || self.builtin_preview(&base.task).and_then(|w| w.builtin) != Some(proof.frame)
        {
            return;
        }
        let Some(flight) = self.monitor.builtin_previews.flight.as_mut() else {
            return;
        };
        if flight.proof != proof
            || flight.frozen == frozen
            || self.ui.epoch(Role::Switcher) != Some(flight.consumer)
            || Instant::now() >= flight.deadline
        {
            return;
        }
        if frozen {
            flight.frozen = true;
            self.ui.emit(role, Event::VerifyPreview(proof));
        } else {
            self.monitor.builtin_previews.flight = None;
            self.ui.emit(Role::Switcher, Event::ReadPreview(proof));
        }
    }

    pub(super) fn retire_files_preview(&mut self) {
        self.monitor.files_preview = FilesPreview::default();
        self.monitor
            .builtin_previews
            .slots
            .retain(|s| s.task != "files");
        self.ui
            .emit(Role::Switcher, Event::ForgetPreview { id: "files".into() });
    }

    pub(super) fn retire_preview_windows(&mut self, changes: Option<&platform::WindowChanges>) {
        self.monitor.builtin_previews.slots.retain(|s| {
            !changes.is_some_and(|c| c.retired.contains(&s.window.window))
                && self
                    .tasks
                    .windows
                    .iter()
                    .any(|w| s.window == w.into() && w.previewable())
        });
    }

    pub(super) fn preview_privacy(
        &mut self,
        role: Role,
        epoch: u64,
        generation: u64,
        change: Privacy,
    ) {
        match (role, change) {
            (_, Privacy::Withdraw(proof))
                if proof.frame.client == epoch && proof.frame.generation == generation =>
            {
                // A withdrawal can arrive after the switcher has taken focus.
                if self.ui.epoch(role) == Some(epoch) {
                    if let Some(id) = self.monitor.builtin_previews.report(proof, false) {
                        self.ui
                            .emit(Role::Switcher, Event::ForgetPreview { id: id.into() });
                    }
                }
            }
            (_, Privacy::Sampled(proof))
                if proof.frame.client == epoch && proof.frame.generation == generation =>
            {
                self.sample_builtin(role, proof);
            }
            (Role::Switcher, Privacy::Frozen(proof)) => self.check_builtin(role, proof, true),
            (_, Privacy::Approved(proof))
                if proof.frame.client == epoch && proof.frame.generation == generation =>
            {
                self.check_builtin(role, proof, false);
            }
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
                for slot in &mut self.monitor.builtin_previews.slots {
                    if slot.task == "files" {
                        slot.last = None;
                    }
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
            (Role::Files, Privacy::End(token)) => {
                self.monitor.files_preview.end(epoch, token);
            }
            _ => {}
        }
    }

    pub(super) fn schedule_preview(&mut self, scene: &focus::Scene) {
        self.monitor.preview_timer = None;
        self.monitor.builtin_previews.flight = None;
        if scene.layer.is_some() || !eligible(scene.base.role, &scene.base.task) {
            return;
        }
        let Some(role) = scene.base.role else {
            self.monitor.preview_timer = Some(crossbeam_channel::after(PREVIEW_DELAY));
            return;
        };
        let Some(client) = self.ui.epoch(role) else {
            return;
        };
        let Some(window) = self.tasks.windows.iter().find(|w| {
            w.window == scene.base.window && self.ui.verified(role, w) && w.previewable()
        }) else {
            return;
        };
        self.monitor.builtin_previews.watch(
            &scene.base.task,
            window.into(),
            client,
            self.focus.epoch,
        );
        self.ui.emit(
            role,
            Event::WatchPreview {
                client,
                target: FrameTarget {
                    task: scene.base.task.clone(),
                    generation: self.focus.epoch,
                    window: scene.base.window,
                    sidebar: false,
                },
            },
        );
    }

    pub(super) fn plan_departure_preview(&mut self, departing: bool) {
        self.monitor.preview_timer = None;
        self.monitor.departing_preview =
            (self.focus.confirmed && departing).then_some(self.focus.epoch);
    }

    pub(super) fn capture_stable_preview(&mut self) {
        self.monitor.preview_timer = None;
        if self.focus.confirmed {
            self.capture_base(true, None);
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
            self.capture_base(false, None);
        }
    }

    fn capture_base(&mut self, stable: bool, grant: Option<PublicPresentation>) {
        let Some(base) = self.focus.base().filter(|b| {
            b.role.is_some() == grant.is_some()
                && eligible(b.role, &b.task)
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
        if source.builtin != grant.map(|proof| proof.frame) {
            return;
        }
        let id = base.task.clone();
        if self
            .ui
            .standby_switcher(&self.paths.bin, &self.theme, &self.status)
            .is_ok()
        {
            if let Some(proof) = grant {
                let Some(consumer) = self.ui.epoch(Role::Switcher) else {
                    return;
                };
                self.monitor.builtin_previews.flight = Some(Flight {
                    proof,
                    consumer,
                    frozen: false,
                    deadline: Instant::now() + Duration::from_millis(550),
                });
            }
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
    #[ignore = "requires isolated X11 and built builtin applications"]
    fn frame_actor_builtin_previews_follow_the_committed_task() -> Result<()> {
        ensure!(enabled("WD_ISOLATED"));
        let dir = tempfile::tempdir()?;
        let (tx, signals) = crossbeam_channel::unbounded();
        let (updates, requests) = crossbeam_channel::unbounded();
        let mut core = Core::create(pages::fixture_paths(dir.path())?, false, tx, updates)?;
        core.theme.reduced = true;
        let pump = frame::frame_pump(signals, requests.clone());
        pump(&mut core, false)?;
        let sample = |core: &mut Core| -> Result<(String, WindowPreview)> {
            pump(core, false)?;
            let task = core.owner_task().context("missing owner")?;
            let role = core.task_role(&task).context("missing host")?;
            for _ in 0..32 {
                let clients::Update::Request(host, epoch, msg) = requests
                    .recv_timeout(Duration::from_secs(4))
                    .with_context(|| format!("no preview from {role:?}"))?
                else {
                    anyhow::bail!("lost host")
                };
                let ready = matches!(msg.command, Command::PrivateSurface(Privacy::Sampled(_)));
                core.request(host, epoch, msg)?;
                if ready && host == role {
                    let card = core
                        .card_list()
                        .into_iter()
                        .find(|c| c.id == task)
                        .context("missing card")?;
                    let preview = card.preview.context("no authorized public frame")?;
                    assert!(!preview.blurred);
                    assert_eq!(preview.window, core.ui.window(role).unwrap());
                    assert_eq!(preview.builtin.unwrap().client, epoch);
                    assert_eq!(preview.builtin.unwrap().generation, core.focus.epoch);
                    return Ok((task, preview));
                }
            }
            anyhow::bail!("no sample")
        };
        core.open(Role::Home, Route::Gallery)?;
        let gallery = sample(&mut core)?;
        core.open(Role::Home, Route::System)?;
        let settings = sample(&mut core)?;
        core.open(Role::Home, Route::Updates)?;
        let updates = sample(&mut core)?;
        let mut drafts = Vec::new();
        for name in ["one", "two"] {
            let result = core.workflow.add_from(
                &core.db,
                PickedPath {
                    path: dir.path().join(name),
                    directory: true,
                    entry_hint: None,
                },
            )?;
            core.import_result(result, true)?;
            drafts.push(sample(&mut core)?);
        }
        assert_ne!(drafts[0].0, drafts[1].0);
        assert_eq!(drafts[0].1.window, drafts[1].1.window);
        assert_ne!(drafts[0].1.builtin, drafts[1].1.builtin);
        for (task, source) in drafts.into_iter().chain([gallery, settings, updates]) {
            assert_eq!(core.builtin_preview(&task), Some(source));
        }
        Ok(())
    }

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
        assert!(gate.private);
        gate.end(8, 2);
        assert!(!gate.private);
    }

    #[test]
    fn windows_and_tasks_have_independent_one_shot_authority() {
        let mut book = BuiltinPreviews::default();
        let window = tasks::WindowIdentity {
            window: 42,
            pid: 7,
            start_time: Some(88),
        };
        let sibling = tasks::WindowIdentity {
            window: 43,
            ..window
        };
        let proof = |window, generation, privacy| PublicPresentation {
            window,
            frame: PublicFrame {
                client: 4,
                generation,
                content: 5,
                privacy,
            },
        };
        // Same host, two windows. Reusing one window for another task
        // must not replace the two previously confirmed public frames.
        for (task, target, generation) in [("a", window, 1), ("b", sibling, 2), ("c", window, 3)] {
            book.watch(task, target, 4, generation);
            let grant = proof(target.window, generation, 1);
            assert_eq!(book.report(grant, true), Some(task));
            assert_eq!(book.report(grant, true), None);
        }
        assert_eq!(book.report(proof(43, 1, 2), true), None);
        assert_eq!(book.report(proof(42, 2, 2), true), None);
        assert_eq!(book.report(proof(42, 3, 2), false), Some("c"));
        assert_eq!(book.report(proof(42, 3, 1), true), None);
        assert_eq!(book.slots.iter().filter(|s| s.last.is_some()).count(), 2);
        book.watch("a", window, 4, 4);
        assert_eq!(book.slots[0].last, Some(proof(42, 1, 1).frame));
        assert_eq!(book.report(proof(42, 1, 3), false), None);
        book.watch(
            "a",
            tasks::WindowIdentity {
                start_time: Some(89),
                ..window
            },
            5,
            5,
        );
        assert!(book.slots[0].last.is_none());
        assert_eq!(book.report(proof(42, 4, 3), true), None);
        assert_eq!(book.report(proof(42, 5, 3), true), None);
        for i in 6..100 {
            book.watch(&i.to_string(), window, 4, i);
        }
        assert_eq!(book.slots.len(), 32);
        assert_eq!(book.report(proof(42, 3, 4), true), None);
    }

    #[test]
    fn only_the_live_confirmed_application_can_refresh_a_preview() {
        let base = focus::Target::ui(Role::Files, 12, "files".into());
        let mut card = Card {
            id: base.task.clone(),
            preview: Some(WindowPreview {
                life: 0,
                builtin: Some(PublicFrame {
                    client: 1,
                    generation: 2,
                    content: 3,
                    privacy: 1,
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
            lifetime: 0,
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
        let mut book = BuiltinPreviews::default();
        let first = card.preview.take().unwrap();
        assert!(plan(&card, &window, false).is_none());
        book.watch("files", (&window).into(), 1, 2);
        assert_eq!(
            book.report(
                PublicPresentation {
                    window: 12,
                    frame: first.builtin.unwrap()
                },
                true
            ),
            Some("files")
        );
        let mut sibling = window.clone();
        sibling.window += 1;
        let both = [sibling, window.clone()];
        assert!(book.lookup("files", 2, &both, |_| true).is_none());
        assert!(book.lookup("files", 1, &both, |_| false).is_none());
        card.preview = book.lookup("files", 1, &both, |_| true);
        window.start_time = Some(46);
        assert!(book
            .lookup("files", 1, std::slice::from_ref(&window), |_| true)
            .is_none());
        window.start_time = Some(45);
        let (preview, implicit) = plan(&card, &window, false).unwrap();
        assert!(!preview.blurred && !implicit);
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
        assert!(eligible(Some(Role::Import), "import:1"));
        assert!(!eligible(None, "window:12:4:45"));
        assert!(eligible(None, "steam"));
        assert!(eligible(None, "app:browser"));
    }
}
