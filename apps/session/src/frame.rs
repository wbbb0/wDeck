//! The compositor has selected the physical window, but BeginFocus still
//! holds all input. A successful UI submission only advances to the existing
//! input/output verification. That verification commits the navigation.
use super::*;
use focus::{Phase, Scene};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Preparing,
    WaitingSettings,
    Presenting(u64),
    Ready(u64),
    Verifying(u64),
}

pub(super) struct Plan {
    pub host: Role,
    epoch: u64,
    target: FrameTarget,
    source_epoch: Option<u64>,
    stage: Stage,
    output: Option<Input>,
}

impl Plan {
    pub(super) fn drawing(&self) -> Option<(Role, u64)> {
        matches!(self.stage, Stage::Preparing | Stage::Presenting(_))
            .then_some((self.host, self.epoch))
    }

    fn matches(&self, role: Role, epoch: u64, target: &FrameTarget) -> bool {
        self.host == role && self.epoch == epoch && &self.target == target
    }

    fn accept(&mut self, role: Role, epoch: u64, generation: u64, frame: &Frame) -> bool {
        if !self.matches(role, epoch, &frame.target)
            || generation != self.target.generation
            || self.stage != Stage::Presenting(frame.content)
        {
            return false;
        }
        self.stage = Stage::Ready(frame.content);
        true
    }

    fn bound(&self, focus: &Focus, ui: &clients::Clients) -> bool {
        focus.epoch == self.target.generation
            && ui.epoch(self.host) == Some(self.epoch)
            && ui.window(self.host) == Some(self.target.window)
            && focus.target.as_ref().is_some_and(|s| {
                s.active_host() == Some(self.host)
                    && s.owner().window == self.target.window
                    && s.sidebar_over_switcher() == self.target.sidebar
                    && (self.host.is_layer() || s.base.task == self.target.task)
            })
    }
}

impl Core {
    pub(super) fn prepare_frame(&mut self, output: Input) -> Result<()> {
        let Some(scene) = self.focus.target.as_ref() else {
            return Ok(());
        };
        let Some(host) = scene.active_host() else {
            return Ok(());
        };
        let Some(epoch) = self.ui.epoch(host) else {
            return self.go("home");
        };
        let target = FrameTarget {
            generation: self.focus.epoch,
            window: scene.owner().window,
            task: if host.is_layer() {
                host.task().into()
            } else {
                scene.base.task.clone()
            },
            sidebar: scene.sidebar_over_switcher(),
        };
        if self.window_for(host) != Some(target.window) {
            return self.go("home");
        }
        let source_epoch = self
            .focus
            .current
            .as_ref()
            .and_then(Scene::active_host)
            .and_then(|r| self.ui.epoch(r));
        self.focus.phase = Phase::Preparing;
        self.monitor.frame = Some(Plan {
            host,
            epoch,
            target: target.clone(),
            source_epoch,
            stage: Stage::Preparing,
            output: Some(output),
        });
        if host == Role::Files {
            self.invalidate_files_preview();
        }
        self.ui.emit(host, Event::PrepareFrame(target));
        Ok(())
    }

    pub(super) fn frame_prepared(
        &mut self,
        role: Role,
        epoch: u64,
        target: FrameTarget,
    ) -> Result<()> {
        let Some(plan) = &self.monitor.frame else {
            return Ok(());
        };
        if !plan.matches(role, epoch, &target)
            || plan.stage != Stage::Preparing
            || !plan.bound(&self.focus, &self.ui)
            || !self.monitor.seat.accepts_input()
        {
            return Ok(());
        }
        let Some(scene) = self.focus.target.clone() else {
            return Ok(());
        };
        if (role == Role::Import || role.is_management()) && !self.switchable_task(&target.task) {
            return self.abort_frame();
        }
        // Only the page builders see this provisional target. current, history,
        // page_receiver and input confirmation stay on the uncommitted path.
        self.focus.phase = Phase::Present;
        if role == pages::SETTINGS {
            self.pages.begin_settings_frame(target.generation);
        }
        if let Err(error) = self.present_scene(&scene) {
            self.abort_frame()?;
            return Err(error);
        }
        if self.focus.epoch == target.generation {
            self.focus.phase = Phase::Frame;
            if role == pages::SETTINGS {
                if let Some(plan) = self.monitor.frame.as_mut() {
                    plan.stage = Stage::WaitingSettings;
                }
                return self.resume_settings_frame();
            }
            if role == Role::Files {
                self.stage_files_preview(&scene);
            }
            self.present_frame();
        }
        Ok(())
    }

    /// A device read may finish after Activation. A mapped window or its
    /// previous sheet is not the first frame of this Settings destination.
    pub(super) fn resume_settings_frame(&mut self) -> Result<()> {
        let Some(plan) =
            self.monitor.frame.as_ref().filter(|plan| {
                plan.host == pages::SETTINGS && plan.stage == Stage::WaitingSettings
            })
        else {
            return Ok(());
        };
        if !plan.bound(&self.focus, &self.ui) || !self.monitor.seat.accepts_input() {
            return self.abort_frame();
        }
        let ready = self.pages.settings_projection_ready(plan.target.generation);
        if ready && self.ui.content(plan.host) == Some(0) {
            // An unchanged device read may have been coalesced by present().
            // Re-emit the current grant after this generation's Activation.
            self.replay(plan.host);
        }
        if ready
            && self
                .ui
                .content(plan.host)
                .is_some_and(|content| content > 0)
        {
            self.present_frame();
        } else if !self.pages.settings_read_pending() {
            return self.abort_frame();
        }
        Ok(())
    }

    fn present_frame(&mut self) {
        let Some(plan) = &mut self.monitor.frame else {
            return;
        };
        let Some(content) = self.ui.content(plan.host) else {
            return;
        };
        plan.stage = Stage::Presenting(content);
        self.ui.emit(
            plan.host,
            Event::PresentFrame(Frame {
                target: plan.target.clone(),
                content,
            }),
        );
    }

    pub(super) fn frame_ready(
        &mut self,
        role: Role,
        epoch: u64,
        generation: u64,
        frame: Frame,
    ) -> Result<()> {
        let Some(plan) = &mut self.monitor.frame else {
            return Ok(());
        };
        if !plan.bound(&self.focus, &self.ui)
            || !self.monitor.seat.accepts_input()
            || !plan.accept(role, epoch, generation, &frame)
        {
            return Ok(());
        }
        if self.managed && role == Role::Home && self.monitor.sequence == 0 {
            // Start the existing controller reconnect deadline. A missing
            // controller must not consume the Home client restart budget.
            self.monitor.home_focused = true;
        }
        self.ui.frame_received(role, epoch);
        self.trace("frame-ready");
        self.release_frame_output()
    }

    pub(super) fn release_frame_output(&mut self) -> Result<()> {
        let controls_ready = self.monitor.controls_ready() && !self.switching.restore_pending;
        let Some(plan) = &mut self.monitor.frame else {
            return Ok(());
        };
        let Stage::Ready(content) = plan.stage else {
            return Ok(());
        };
        if !plan.bound(&self.focus, &self.ui) || !self.monitor.seat.accepts_input() {
            return Ok(());
        }
        if plan.host == pages::SETTINGS
            && !self.pages.settings_projection_ready(plan.target.generation)
        {
            return self.abort_frame();
        }
        if self.managed && self.monitor.sequence == 0 && plan.host == Role::Home && !controls_ready
        {
            // check_controls() owns this wait. Resume the normal focus
            // deadline only after both exclusive device grabs have arrived.
            self.focus.since = None;
            return Ok(());
        }
        self.focus.since.get_or_insert_with(Instant::now);
        if self.ui.content(plan.host) != Some(content) {
            self.present_frame();
            return Ok(());
        }
        if self.managed && self.monitor.sequence == 0 && plan.host != Role::Home {
            return self.abort_frame();
        }
        plan.stage = Stage::Verifying(content);
        self.focus.phase = Phase::Output;
        if let Some(output) = plan.output.take() {
            self.send_input(output)?;
        } else if let Some(generation) = self.focus.output_ready(self.focus.epoch) {
            // A replacement page arrived during final verification. The same
            // output was already prepared, but its window must be rechecked.
            self.send_x(platform::Command::VerifyFocus { generation })?;
        }
        Ok(())
    }

    pub(super) fn frame_failed(
        &mut self,
        role: Role,
        epoch: u64,
        target: FrameTarget,
        failed: Option<u64>,
    ) -> Result<()> {
        let Some(plan) = &self.monitor.frame else {
            return Ok(());
        };
        if !plan.matches(role, epoch, &target) || !plan.bound(&self.focus, &self.ui) {
            return Ok(());
        }
        match (plan.stage, failed) {
            (Stage::Presenting(content), Some(reported)) if content != reported => Ok(()),
            (Stage::Presenting(content), Some(_)) if self.ui.content(role) != Some(content) => {
                self.present_frame();
                Ok(())
            }
            (Stage::Preparing | Stage::WaitingSettings, None) | (Stage::Presenting(_), Some(_)) => {
                self.abort_frame()
            }
            _ => Ok(()),
        }
    }

    pub(super) fn commit_scene(&mut self, generation: u64) -> Result<()> {
        let Some(scene) = self.focus.target.as_ref() else {
            return Ok(());
        };
        if let Some(host) = scene.active_host() {
            let Some(plan) = &self.monitor.frame else {
                return Ok(());
            };
            let Stage::Verifying(content) = plan.stage else {
                return Ok(());
            };
            if !plan.bound(&self.focus, &self.ui)
                || !self.monitor.seat.accepts_input()
                || ((host == Role::Import || host.is_management())
                    && !self.switchable_task(&plan.target.task))
                || (host.is_management()
                    && !self
                        .management_target_live(host, &plan.target.task)
                        .unwrap_or(false))
                || (host == pages::SETTINGS
                    && !self.pages.settings_projection_ready(plan.target.generation))
            {
                return self.abort_frame();
            }
            if self.managed && self.monitor.sequence == 0 && !self.monitor.controls_ready() {
                return self.request_focus(scene.clone());
            }
            if self.ui.content(host) != Some(content) {
                // Keep the navigation, pending setup and transition token.
                // Only the superseded frame proof needs replacing.
                self.focus.phase = Phase::Frame;
                self.present_frame();
                return Ok(());
            }
        }
        let same_task = self
            .focus
            .current
            .as_ref()
            .is_some_and(|old| old.base.task == scene.base.task);
        let Some(scene) = self.focus.commit(generation) else {
            return Ok(());
        };
        if matches!(scene.active_host(), Some(Role::Home | Role::App(_))) {
            self.management
                .commit(&scene.base.task, same_task.then_some(&scene.base.task));
        }
        self.finish_hidden_frame(generation, true);
        self.pages.finish_tool_frame(generation, true);
        self.trace("active");
        if let Some(plan) = self.monitor.frame.take() {
            if plan.host == Role::Home {
                self.monitor.home_focused = true;
                self.checkpoint(true)?;
            }
            let Stage::Verifying(content) = plan.stage else {
                anyhow::bail!("invalid frame commit");
            };
            ensure!(
                self.monitor.interactive(self.managed),
                "startup not confirmed"
            );
            if plan.host == pages::SETTINGS {
                self.pages
                    .finish_settings_frame(plan.target.generation, true);
            }
            self.ui.emit(
                plan.host,
                Event::CommitFrame(Frame {
                    target: plan.target,
                    content,
                }),
            );
            self.monitor.motion.arm(self.focus.epoch);
            self.trace("input-ready");
        }
        // Returning can publish a new Page or restore a Files tab. Commit
        // the verified content first, or the client rejects the old proof
        // and keeps input gated for the rest of this activation.
        if scene.layer.is_none() {
            self.finish_app_return(&scene.base.task)?;
        }
        if scene.active_host() == Some(Role::Files) {
            self.commit_files_preview();
        }
        self.activated(scene)
    }

    pub(super) fn cancel_frame_on_seat_loss(&mut self) {
        // Before presentation the previously committed client may still be
        // editing. Once projected, cancel_frame retires the new target instead.
        if self
            .monitor
            .frame
            .as_ref()
            .is_none_or(|p| p.stage == Stage::Preparing)
        {
            if let Some(scene) = self.focus.current.as_ref() {
                if let Some(host) = scene.active_host().filter(|role| role.is_management()) {
                    self.suspend_management(host, &scene.base.task, self.focus.epoch);
                }
            }
        }
        self.cancel_frame();
    }

    fn suspend_management(&self, role: Role, task: &str, generation: u64) {
        // Inactive Activation also ends a credential editor without discarding
        // ordinary drafts. Seat loss may have no subsequent scene to do this.
        self.ui.emit(
            role,
            Event::Activation {
                task: task.to_owned(),
                generation,
                active: false,
                visible: false,
                sidebar: false,
            },
        );
    }

    pub(super) fn cancel_frame(&mut self) {
        if let Some(plan) = self.monitor.frame.take() {
            self.finish_hidden_frame(plan.target.generation, false);
            self.pages.finish_tool_frame(plan.target.generation, false);
            if plan.host == pages::SETTINGS {
                self.pages
                    .finish_settings_frame(plan.target.generation, false);
            }
            // In particular, seat loss may leave the target around for
            // recovery. It no longer owns a displayed page or verification.
            let projected = self.focus.phase == Phase::Present || plan.stage != Stage::Preparing;
            self.focus.phase = Phase::Idle;
            if self.ui.epoch(plan.host) == Some(plan.epoch) {
                self.ui
                    .emit(plan.host, Event::CancelFrame(plan.target.clone()));
                if projected && plan.host.is_management() {
                    self.suspend_management(plan.host, &plan.target.task, plan.target.generation);
                }
            }
        }
    }

    pub(super) fn abort_frame(&mut self) -> Result<()> {
        let Some(plan) = &self.monitor.frame else {
            return Ok(());
        };
        let source = self.focus.current.clone().filter(|s| {
            s.active_host().and_then(|r| self.ui.epoch(r)) == plan.source_epoch
                && self.switcher_target(&s.base.task).as_ref() == Some(&s.base)
                && s.layer
                    .as_ref()
                    .is_none_or(|layer| self.window_for(layer.host()) == Some(layer.window))
                && self.focus.target.as_ref() != Some(s)
        });
        let restart = (plan.host == Role::Home && self.ui.epoch(plan.host) == Some(plan.epoch))
            .then_some(plan.epoch);
        self.cancel_launch_intent();
        self.cancel_frame();
        self.abandon_management_entry("")?;
        self.monitor.motion.cancel();
        if let Some(scene) = source {
            self.request_focus(scene)
        } else if let Some(epoch) = restart {
            // No Home proof at startup. Reuse the bounded crash supervisor.
            self.lost(Role::Home, epoch)
        } else {
            self.go("home")
        }
    }

    pub(super) fn check_frame_timeout(&mut self) -> Result<()> {
        if self.monitor.frame.is_some()
            && self.monitor.seat.checks_focus_timeout()
            && self
                .focus
                .since
                .is_some_and(|t| t.elapsed() >= Duration::from_secs(15))
        {
            return self.abort_frame();
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) use tests::frame_pump;

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn frame_pump(
        signals: Receiver<Signal>,
        requests: Receiver<clients::Update>,
    ) -> impl Fn(&mut Core, bool) -> Result<Option<(Role, u64, Request)>> {
        move |core, hold| {
            let timeout = crossbeam_channel::after(Duration::from_secs(15));
            let exits = core.ui.exits.clone();
            while !core.focus.confirmed {
                crossbeam_channel::select! {
                    recv(exits) -> exit => core.client_reaped(exit?)?,
                    recv(timeout) -> _ => anyhow::bail!("no frame at {:?}", core.focus.phase),
                    recv(requests) -> event => match event? {
                        clients::Update::Request(r, epoch, msg) => {
                            if hold && matches!(msg.command, Command::FrameReady(_)) {
                                return Ok(Some((r, epoch, msg)));
                            }
                            core.request(r, epoch, msg)?;
                        }
                        // A deliberately retired importer can report its old
                        // disconnect after the user already reopened the tile.
                        clients::Update::Lost(r, e) if core.ui.epoch(r) != Some(e) => {}
                        clients::Update::Lost(r, _) => anyhow::bail!("lost client {r:?}"),
                    },
                    recv(signals) -> event => match event? {
                        Signal::Controller(x) => core.input(x)?,
                        Signal::Display(x) => core.display(x)?,
                        Signal::Power(x) => core.power(x)?,
                        Signal::Ended(name) => anyhow::bail!("lost {name} service"),
                        Signal::Chassis(_) | Signal::Network => unreachable!(),
                    },
                }
            }
            Ok(None)
        }
    }

    #[test]
    #[ignore = "requires isolated X11 and built Home, Files and Import"]
    fn frame_actor_back_releases_the_host_after_home_and_keeps_import_work() -> Result<()> {
        ensure!(enabled("WD_ISOLATED"), "isolated checks only");
        for role in [Role::Files, Role::Import] {
            let dir = tempfile::tempdir()?;
            let (tx, signals) = crossbeam_channel::unbounded();
            let (updates, requests) = crossbeam_channel::unbounded();
            let mut core = Core::create(pages::fixture_paths(dir.path())?, false, tx, updates)?;
            core.theme.reduced = true;
            let pump = frame_pump(signals, requests);
            pump(&mut core, false)?;
            let path = dir.path().join("draft");
            if role == Role::Files {
                core.open(Role::Home, Route::Files(None))?;
            } else {
                let out = core.workflow.add_from(
                    &core.db,
                    PickedPath {
                        path: path.clone(),
                        directory: true,
                        entry_hint: None,
                    },
                )?;
                core.import_result(out, true)?;
            }
            pump(&mut core, false)?;
            let task = core.owner_task().context("missing app")?;
            assert!(core.focus.valid(core.focus.epoch, role));
            if role == Role::Files {
                // Sent only after the ordinary root confirmation is accepted.
                core.open(role, Route::Library)?;
            } else {
                core.back(role)?;
            }
            let (host, epoch, proof) = pump(&mut core, true)?.context("missing Home proof")?;
            assert_eq!(host, Role::Home);
            assert!(core.ui.alive(role));
            core.request(host, epoch, proof)?;
            pump(&mut core, false)?;
            assert!(!core.ui.alive(role));
            assert!(!core.focus.history.contains(&task));
            if role == Role::Files {
                assert!(!core.known_task(&task));
            } else {
                assert!(!core.imports.any_open());
                assert_eq!(
                    core.workflow.local_draft_source(&task),
                    Some(path.as_path())
                );
                assert!(core.known_task(&task), "draft must remain accessible");
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires isolated X11 and built Home and Import"]
    fn frame_actor_submission_returns_to_home_and_reopens_only_the_current_job() -> Result<()> {
        ensure!(enabled("WD_ISOLATED"), "isolated checks only");
        let dir = tempfile::tempdir()?;
        let (tx, signals) = crossbeam_channel::unbounded();
        let (updates, requests) = crossbeam_channel::unbounded();
        let mut core = Core::create(pages::fixture_paths(dir.path())?, false, tx, updates)?;
        core.theme.reduced = true;
        let pump = frame_pump(signals, requests);
        pump(&mut core, false)?;
        let source = dir.path().join("Synthetic");
        fs::create_dir(&source)?;
        fs::write(source.join("game.exe"), b"fixture")?;
        let out = core.workflow.add_from(
            &core.db,
            PickedPath {
                path: source.clone(),
                directory: true,
                entry_hint: None,
            },
        )?;
        core.import_result(out, true)?;
        pump(&mut core, false)?;
        let key = core.owner_task().context("missing importer")?;
        let choose = |core: &mut Core, field: &str, value: &str| -> Result<()> {
            let page = core.workflow.page(&key).context("missing import page")?;
            ensure!(
                page.accepts(page.revision, field, value),
                "unexpected field {field}"
            );
            let out = core.workflow.field(
                &core.db,
                &key,
                page.revision,
                field,
                value.into(),
                db::register_workflow,
            )?;
            core.import_reply(&key, field, out)
        };
        let drain = |core: &mut Core| -> Result<()> {
            while core.workflow.busy() {
                let event = core
                    .workflow
                    .events()
                    .recv_timeout(Duration::from_secs(10))?;
                let out = core
                    .workflow
                    .handle(&core.db, event, db::register_workflow)?;
                core.import_result(out, false)?;
            }
            Ok(())
        };
        choose(&mut core, "mode", "1")?;
        choose(&mut core, "start", "")?;
        drain(&mut core)?;
        assert!(core.monitor.home_imports.is_empty());
        assert!(!core.notices.links_to_task(&key));
        choose(&mut core, "confirm", "")?;
        // Hold the worker receipts so the submitted tile is observable even
        // with a tiny local fixture. Returning must not need a worker result.
        pump(&mut core, false)?;
        assert_eq!(core.owner_task().as_deref(), Some("home"));
        assert!(!core.imports.any_open());
        assert!(!core.card_list().iter().any(|c| c.id == key));
        let tile = &core.monitor.home_imports[&key];
        let id = tile.id.clone();
        assert_eq!(tile.primary_action(), GameAction::ImportTask);
        core.game_action(&id, GameAction::ImportTask)?;
        pump(&mut core, false)?;
        assert_eq!(core.owner_task().as_deref(), Some(key.as_str()));
        assert!(matches!(
            core.import_close_action(&key),
            Some(TaskClose::Import {
                action: ImportClose::CloseView,
                ..
            })
        ));
        core.back(Role::Import)?;
        pump(&mut core, false)?;
        assert!(!core.imports.any_open());
        assert!(core.monitor.home_imports.contains_key(&key));

        // Follow the notification route above a different draft in the
        // same process. Returning must not revoke that draft's page.
        let out = core.workflow.add_from(
            &core.db,
            PickedPath {
                path: source.clone(),
                directory: true,
                entry_hint: None,
            },
        )?;
        core.import_result(out, true)?;
        pump(&mut core, false)?;
        let draft = core.owner_task().context("missing second draft")?;
        assert_ne!(draft, key);
        core.visit_task(&key)?;
        pump(&mut core, false)?;
        assert_eq!(core.owner_task().as_ref(), Some(&key));
        core.back(Role::Import)?;
        pump(&mut core, false)?;
        assert_eq!(core.owner_task().as_ref(), Some(&draft));
        assert_eq!(
            core.pages.view(Role::Import),
            Some(pages::View::Import(draft.clone()))
        );
        core.back(Role::Import)?;
        pump(&mut core, false)?;
        assert!(core.workflow.has_card(&draft));
        assert_eq!(core.owner_task().as_deref(), Some("home"));
        drain(&mut core)?;
        assert!(!core.workflow.has_card(&key));
        assert!(core.monitor.home_imports.is_empty());
        assert_eq!(core.games.len(), 1);
        assert_eq!(core.games[0].id(), id);
        assert_eq!(fs::read(source.join("game.exe"))?, b"fixture");
        let notices = core.notices.page(false);
        assert_eq!(
            notices
                .fields
                .iter()
                .filter(|f| f.detail == "已添加到游戏库")
                .count(),
            1
        );
        core.game_action(&id, GameAction::ImportTask)?;
        assert!(core.pending_launch.is_empty() && !core.imports.any_open());
        assert_eq!(core.owner_task().as_deref(), Some("home"));
        Ok(())
    }

    #[test]
    #[ignore = "requires isolated X11 and built Home and Shell"]
    fn frame_actor_requires_home_proof_and_restores_on_missing_sidebar_frame() -> Result<()> {
        ensure!(enabled("WD_ISOLATED"), "isolated checks only");
        for devices_first in [true, false] {
            let dir = tempfile::tempdir()?;
            let (tx, signals) = crossbeam_channel::unbounded();
            let (updates, requests) = crossbeam_channel::unbounded();
            let mut core = Core::create(pages::fixture_paths(dir.path())?, false, tx, updates)?;
            // Use the normal preview services. Only simulate the managed
            // startup gate, with a disposable heartbeat and no device writes.
            core.managed = true;
            core.control.bottom_disabled = true;
            core.theme.reduced = true;
            let heartbeat = dir.path().join("heartbeat");
            core.monitor.heartbeat = Some(heartbeat.clone());
            let devices = |core: &mut Core| -> Result<()> {
                core.monitor
                    .controller_nodes
                    .insert("inputplumber:xb360".into(), 1);
                core.monitor
                    .controller_nodes
                    .insert("inputplumber:keyboard".into(), 2);
                core.release_frame_output()
            };
            if devices_first {
                devices(&mut core)?;
            }
            let pump = frame_pump(signals, requests);
            let (home, epoch, msg) = pump(&mut core, true)?.unwrap();
            assert_eq!(home, Role::Home);
            assert!(core.focus.page_receiver(msg.generation, home).is_none());
            let Command::FrameReady(frame) = msg.command.clone() else {
                unreachable!()
            };
            core.frame_ready(home, epoch + 1, msg.generation, frame.clone())?;
            core.frame_ready(Role::Shell, epoch, msg.generation, frame)?;
            core.checkpoint(false)?;
            assert!(!heartbeat.exists());
            assert!(!core.monitor.accepts(true, &Command::Open(Route::Add)));
            // A newer page has to be presented even if the previous
            // acknowledgement was already queued in the session.
            core.ui.emit(home, Event::HomeTab(HomeTab::System));
            let generation = msg.generation;
            core.request(home, epoch, msg)?;
            assert!(!heartbeat.exists());
            if !devices_first {
                assert_eq!(core.focus.phase, Phase::Frame);
                assert!(core.focus.since.is_none());
                core.check_controls();
                assert!(core.monitor.controller_missing.is_some());
                devices(&mut core)?;
                assert!(core.focus.since.is_some());
            }
            let (role, client, msg) = pump(&mut core, true)?.unwrap();
            assert_eq!((role, client, msg.generation), (home, epoch, generation));
            core.checkpoint(false)?;
            assert!(!heartbeat.exists());
            assert!(!core.monitor.accepts(true, &Command::Open(Route::Add)));
            assert_eq!(core.focus.phase, Phase::Frame);
            core.request(home, epoch, msg)?;
            assert!(!heartbeat.exists());
            if devices_first {
                // Replace the page *after* ConfirmFocus was sent. Reuse that
                // preparation, but require fresh frame and display evidence.
                core.ui.emit(home, Event::HomeTab(HomeTab::Library));
                let (role, client, next) = pump(&mut core, true)?.unwrap();
                assert_eq!((role, client, next.generation), (home, epoch, generation));
                assert!(!heartbeat.exists());
                core.request(role, client, next)?;
            }
            pump(&mut core, false)?;
            assert_eq!(core.monitor.sequence, 1);
            assert!(heartbeat.is_file());
            assert!(core.monitor.interactive(true));
            let original = core.focus.current.clone();
            core.layer(Role::Shell, false)?;
            let (host, epoch, late) = pump(&mut core, true)?.unwrap();
            assert_eq!(host, Role::Shell);
            assert!(!core.monitor.accepts(true, &Command::Home));
            assert_eq!(core.focus.current, original);
            core.focus.since = Some(Instant::now() - Duration::from_secs(16));
            core.check_frame_timeout()?;
            let recovery = core.focus.epoch;
            assert!(recovery > late.generation);
            core.request(host, epoch, late)?;
            pump(&mut core, false)?;
            assert_eq!(core.focus.epoch, recovery);
            assert_eq!(core.focus.current, original);
            assert_eq!(core.focus.page_receiver(recovery, home), Some(home));
        }
        Ok(())
    }

    #[test]
    fn a_settings_window_cannot_confirm_its_old_content_during_a_device_read() {
        let target = FrameTarget {
            generation: 6,
            window: 19,
            task: "settings:3".into(),
            sidebar: false,
        };
        let mut plan = Plan {
            host: pages::SETTINGS,
            epoch: 8,
            target: target.clone(),
            source_epoch: None,
            stage: Stage::WaitingSettings,
            output: None,
        };
        let mut frame = Frame { target, content: 0 };
        assert!(!plan.accept(pages::SETTINGS, 8, 6, &frame));
        frame.content = 1;
        assert!(!plan.accept(pages::SETTINGS, 8, 6, &frame));
        plan.stage = Stage::Presenting(2);
        assert!(!plan.accept(pages::SETTINGS, 8, 6, &frame));
        frame.content = 2;
        assert!(plan.accept(pages::SETTINGS, 8, 6, &frame));
    }

    #[test]
    fn only_the_requested_frame_can_advance_a_same_window_return() {
        let target = FrameTarget {
            generation: 15,
            window: 12,
            task: "import:a".into(),
            sidebar: false,
        };
        let mut plan = Plan {
            host: Role::Import,
            epoch: 2,
            target: target.clone(),
            source_epoch: Some(2),
            stage: Stage::Preparing,
            output: None,
        };
        let frame = Frame { target, content: 3 };
        assert!(!plan.accept(Role::Import, 2, 15, &frame));
        plan.stage = Stage::Presenting(3);
        for old in [
            Frame {
                content: 2,
                ..frame.clone()
            },
            Frame {
                target: FrameTarget {
                    generation: 13,
                    ..frame.target.clone()
                },
                ..frame.clone()
            },
            Frame {
                target: FrameTarget {
                    task: "import:b".into(),
                    ..frame.target.clone()
                },
                ..frame.clone()
            },
            Frame {
                target: FrameTarget {
                    window: 14,
                    ..frame.target.clone()
                },
                ..frame.clone()
            },
        ] {
            assert!(!plan.accept(Role::Import, 2, 15, &old));
        }
        assert!(!plan.accept(Role::Home, 2, 15, &frame));
        assert!(!plan.accept(Role::Import, 1, 15, &frame));
        assert!(!plan.accept(Role::Import, 2, 14, &frame));
        assert!(plan.accept(Role::Import, 2, 15, &frame));
        assert!(!plan.accept(Role::Import, 2, 15, &frame));
    }
}
