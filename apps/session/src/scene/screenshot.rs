//! The actor owns the gesture and the screen grant. The worker owns all
//! resources and never publishes a file without a final actor decision.
use super::*;
use uuid::Uuid;
use wdeck_input::{Button, ScreenshotPress, ScreenshotSource, SystemAction, SystemControl};
use wdeck_storage::{media, Cancellation};

mod worker;

const MAX_DELAY: Duration = Duration::from_millis(250);
const DEADLINE: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Subject {
    Public(Role, PublicFrame),
    Game {
        install: Uuid,
        run: Option<Uuid>,
        steam: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Screen {
    generation: u64,
    compositor: u64,
    window: u32,
    app_id: u32,
    pid: u32,
    start: u64,
    subject: Subject,
}

#[derive(Default)]
struct Presentation {
    requested: Option<(Role, PublicPresentation)>,
    public: Option<(Role, PublicPresentation)>,
}

impl Presentation {
    fn acknowledge(&mut self, role: Role, proof: PublicPresentation) {
        if self.requested == Some((role, proof)) {
            self.public = self.requested.take();
        }
    }
}

pub(crate) struct Capture {
    presentation: Presentation,
    ticket: u64,
    interval: Option<(Screen, Instant)>,
    in_flight: Option<Flight>,
    pub(crate) events: Receiver<Report>,
}

impl Default for Capture {
    fn default() -> Self {
        Self {
            presentation: Presentation::default(),
            ticket: 0,
            interval: None,
            in_flight: None,
            events: crossbeam_channel::never(),
        }
    }
}

impl Capture {
    fn observe(&mut self, screen: Option<Screen>, now: Instant) {
        if self.interval.map(|(s, _)| s) != screen {
            self.interval = screen.map(|s| (s, now));
        }
    }

    fn accepts(&self, screen: Screen, press: Instant, due: Instant, now: Instant) -> bool {
        self.in_flight.is_none()
            && self
                .interval
                .is_some_and(|(s, since)| s == screen && press >= since)
            && press <= now
            && now.saturating_duration_since(due) <= MAX_DELAY
    }
}

struct Flight {
    screen: Screen,
    press: ScreenshotPress,
    cancel: Cancellation,
    stage: Stage,
}

enum Stage {
    Starting,
    Requested(perf::ScreenshotCancel),
    Checking(Role, Sender<()>),
    Preparing,
    Publishing,
}

impl Flight {
    fn revoke(&mut self) {
        self.cancel.cancel();
        if let Stage::Requested(socket) = &self.stage {
            socket.cancel();
        }
        if matches!(self.stage, Stage::Checking(..)) {
            self.stage = Stage::Starting;
        }
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        self.revoke();
    }
}

pub(crate) enum Report {
    Request(perf::ScreenshotCancel, Sender<()>),
    Received(Sender<()>),
    Commit(Sender<()>),
    Finished(Option<Box<media::Entry>>),
}

impl Core {
    pub(crate) fn capture_privacy(
        &mut self,
        role: Role,
        client: u64,
        generation: u64,
        change: Privacy,
    ) {
        if self.ui.epoch(role) != Some(client)
            || self.focus.page_receiver(generation, role) != Some(role)
        {
            return;
        }
        let state = &mut self.overlays.capture;
        match change {
            Privacy::Begin(token) => {
                state.presentation = Presentation::default();
                if let Some(job) = &mut state.in_flight {
                    job.revoke();
                }
                self.ui.emit(role, Event::PreviewShielded(token));
            }
            Privacy::End(_) => state.presentation = Presentation::default(),
            Privacy::Visibility {
                serial,
                content,
                public,
            } => {
                state.presentation = Presentation::default();
                let Some(window) = self.ui.window(role) else {
                    return;
                };
                if public
                    && serial != 0
                    && self.pages.capture_page(role)
                    && self.ui.content(role) == Some(content)
                {
                    let proof = PublicPresentation {
                        window,
                        frame: PublicFrame {
                            client,
                            generation,
                            content,
                            privacy: serial,
                        },
                    };
                    state.presentation.requested = Some((role, proof));
                    self.ui.emit(role, Event::PresentPublicFrame(proof));
                }
            }
            Privacy::Presented(proof) => state.presentation.acknowledge(role, proof),
            Privacy::CaptureChecked { ticket, public } if ticket == state.ticket => {
                let Some(job) = state.in_flight.as_mut() else {
                    return;
                };
                if let Stage::Checking(host, grant) = &job.stage {
                    if *host != role {
                        return;
                    }
                    if public && !job.cancel.is_cancelled() && grant.try_send(()).is_ok() {
                        job.stage = Stage::Preparing;
                    } else {
                        job.revoke();
                    }
                }
            }
            Privacy::CaptureChecked { .. } => {}
            Privacy::Cleared(_)
            | Privacy::Sampled(_)
            | Privacy::Frozen(_)
            | Privacy::Approved(_)
            | Privacy::Withdraw(_) => {}
        }
    }

    fn public_proof(&self, role: Role, window: u32) -> Option<PublicFrame> {
        let (host, proof) = self.overlays.capture.presentation.public?;
        (host == role
            && proof.window == window
            && self.ui.window(role) == Some(window)
            && proof.frame.client == self.ui.epoch(role)?
            && proof.frame.generation == self.focus.epoch
            && proof.frame.content == self.ui.content(role)?
            && self.pages.capture_page(role))
        .then_some(proof.frame)
    }

    pub(crate) fn editing_screen(&self) -> bool {
        self.has_internal_editor()
            || self.bottom_keyboard_active()
            || self.control.keyboard.holds_surface()
            || self.hud_keyboard().is_some()
    }

    pub(crate) fn allows_notice_thumbnail(&self) -> bool {
        if !self.focus.confirmed || self.editing_screen() || self.control.idle.input_blocked() {
            return false;
        }
        let Some(scene) = self.focus.current.as_ref() else {
            return false;
        };
        if scene.base.role == Some(Role::Files) && self.monitor.files_preview.shielded() {
            return false;
        }
        match scene.active_host() {
            Some(role @ (Role::Home | pages::SETTINGS)) => {
                self.public_proof(role, scene.base.window).is_some()
            }
            Some(Role::Switcher | Role::Shell) => true,
            None => !scene.base.task.starts_with("window:"),
            _ => false,
        }
    }

    fn capture_screen(&self) -> Option<Screen> {
        if !self.managed
            || !self.focus.unobstructed()
            || !self.monitor.interactive(self.managed)
            || !self.monitor.seat.accepts_input()
            || self.control.leaving.is_some()
            || self.control.transition.is_some()
            || self.switching.blocks_commands()
            || self.control.idle.input_blocked()
            || self.control.idle.sleep_in_progress(Instant::now())
            || self.monitor.motion.closing(self.focus.epoch)
            || self.waiting_launch().is_some()
            || self.editing_screen()
            || self.overlays.needed()
            || self.volume_needs_passive_shell()
        {
            return None;
        }
        let base = &self.focus.current.as_ref()?.base;
        let window = self
            .tasks
            .windows
            .iter()
            .find(|w| w.window == base.window)?;
        if !window.mapped
            || !window.pid_verified
            || window.pid == 0
            || window.overlay
            || window.dialog()
            || window.override_redirect
            || base.app_id == 0
            || window.app_id != base.app_id
        {
            return None;
        }
        let subject = match base.role {
            Some(role @ (Role::Home | pages::SETTINGS)) => {
                Subject::Public(role, self.public_proof(role, base.window)?)
            }
            Some(_) => return None,
            None => {
                let id = base.task.as_str();
                let steam = self.tasks.steam_games.contains(id);
                if !window.previewable_with_implicit(!steam)
                    || self.monitor.game_launches.contains_key(id)
                    || self.pending_player.contains_key(id)
                    || self.activity.closing(id)
                    || !self.pause.awake(id)
                {
                    return None;
                }
                let run = if steam {
                    if !self.tasks.steam_census_current
                        || !self.tasks.steam_ready
                        || self.tasks.steam_app_id(id) != Some(base.app_id)
                    {
                        return None;
                    }
                    // Some Steam games have no isolated controller. Their
                    // verified window process is still bound to this run.
                    self.tasks.pads.get(id).map(|binding| binding.run)
                } else {
                    if self.tasks.local_census_lost {
                        return None;
                    }
                    Some(*self.tasks.local_runs.get(id)?)
                };
                Subject::Game {
                    install: Uuid::try_parse(id).ok()?,
                    run,
                    steam,
                }
            }
        };
        Some(Screen {
            generation: self.focus.epoch,
            compositor: self.focus.compositor,
            window: base.window,
            app_id: base.app_id,
            pid: window.pid,
            start: window.start_time?,
            subject,
        })
    }

    fn capture_metadata(&self, subject: Subject) -> Option<media::Shot> {
        let game = match subject {
            Subject::Public(..) => None,
            Subject::Game { install, steam, .. } => {
                let record = self.games.iter().find(|r| r.install.id == install)?;
                let (platform, game_id) = match (&record.steam, steam) {
                    (Some(app), true) if db::steam_id(app) == Some(install) => {
                        (Some("Steam".into()), Some(app.clone()))
                    }
                    (None, false) => {
                        let platform = record.install.runner.platform();
                        (
                            platform.map(|p| p.label().into()),
                            platform
                                .and(record.install.native_id)
                                .map(|id| format!("{id:016X}")),
                        )
                    }
                    _ => return None,
                };
                Some(media::Game {
                    title: record.install.name.clone(),
                    platform,
                    game_id,
                    installation: Some(install),
                })
            }
        };
        Some(media::Shot {
            captured_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_millis()
                .try_into()
                .ok()?,
            game,
        })
    }

    fn still_authorized(&self, job: &Flight, now: Instant) -> bool {
        !job.cancel.is_cancelled()
            && job.press.current()
            && now.saturating_duration_since(job.press.due_at()) <= DEADLINE
            && self
                .overlays
                .capture
                .interval
                .is_some_and(|(s, since)| s == job.screen && job.press.pressed_at >= since)
            && self.accepts_screenshot_source(&job.press)
    }

    pub(crate) fn refresh_capture(&mut self) {
        let now = Instant::now();
        let screen = self.capture_screen();
        self.overlays.capture.observe(screen, now);
        if let Some(job) = &self.overlays.capture.in_flight {
            if !job.cancel.is_cancelled() && !self.still_authorized(job, now) {
                self.overlays.capture.in_flight.as_mut().unwrap().revoke();
            }
        }
    }

    /// After leaving the select loop only. A grant not yet consumed is
    /// declined by dropping its sender. A granted commit finishes in storage
    /// and will be visible on the next index refresh, without a late banner.
    pub(crate) fn shutdown_capture(&mut self) {
        let capture = &mut self.overlays.capture;
        if let Some(mut job) = capture.in_flight.take() {
            job.revoke();
            let deadline = Instant::now() + Duration::from_secs(5);
            while let Ok(report) = capture.events.recv_deadline(deadline) {
                if matches!(report, Report::Finished(_)) {
                    break;
                }
            }
            capture.events = crossbeam_channel::never();
        }
    }

    pub(crate) fn capture_report(&mut self, report: Option<Report>) -> Result<()> {
        self.refresh_capture();
        let capture = &mut self.overlays.capture;
        let Some(job) = &mut capture.in_flight else {
            return Ok(());
        };
        let valid = !job.cancel.is_cancelled();
        match report {
            Some(Report::Request(socket, grant))
                if valid
                    && matches!(job.stage, Stage::Starting)
                    && Instant::now().saturating_duration_since(job.press.due_at())
                        <= MAX_DELAY =>
            {
                job.stage = Stage::Requested(socket);
                let _ = grant.try_send(());
            }
            Some(Report::Received(grant)) if valid && matches!(job.stage, Stage::Requested(_)) => {
                // Check the same UI incarnation again after capture, behind
                // any local visibility changes queued on its client channel.
                if let Subject::Public(role, frame) = job.screen.subject {
                    capture.ticket = capture.ticket.wrapping_add(1);
                    job.stage = Stage::Checking(role, grant);
                    self.ui.emit(
                        role,
                        Event::CheckCapture {
                            ticket: capture.ticket,
                            proof: PublicPresentation {
                                window: job.screen.window,
                                frame,
                            },
                        },
                    );
                } else {
                    job.stage = Stage::Preparing;
                    let _ = grant.try_send(());
                }
            }
            Some(Report::Commit(grant)) if valid && matches!(job.stage, Stage::Preparing) => {
                if grant.try_send(()).is_ok() {
                    job.stage = Stage::Publishing;
                }
            }
            None | Some(Report::Finished(_)) => {
                let job = capture.in_flight.take().unwrap();
                capture.events = crossbeam_channel::never();
                // A press queued while the worker was busy is never replayed.
                capture.interval = None;
                if let Some(Report::Finished(Some(entry))) = report {
                    if matches!(job.stage, Stage::Publishing) {
                        self.screenshot_saved(*entry, valid)?;
                    }
                } else if !job.cancel.is_cancelled() && self.overlays.live().is_none() {
                    self.inform("截图未保存，请检查可用空间和屏幕状态");
                }
            }
            _ => job.revoke(),
        }
        Ok(())
    }
}

impl Core {
    fn accepts_screenshot_source(&self, press: &ScreenshotPress) -> bool {
        if !self
            .monitor
            .controller_nodes
            .values()
            .any(|&device| device == press.device)
        {
            return false;
        }
        match press.source {
            ScreenshotSource::Chassis => {
                let keys = self.layouts.system_keys();
                self.monitor.controls_ready()
                    && self.monitor.controller_nodes.get("inputplumber:keyboard")
                        == Some(&press.device)
                    && match press.control {
                        SystemControl::Button(Button::QuickAccess) => keys.quick_hold(),
                        SystemControl::Button(Button::Extra) => {
                            keys.default_action(Button::Extra, None)
                                == Some(SystemAction::Screenshot)
                        }
                        _ => false,
                    }
                    && self.focus.current.as_ref().is_some_and(|scene| {
                        owns_scene(&self.ui, &self.tasks, scene, &self.tasks.windows)
                    })
            }
            ScreenshotSource::Layout => self.accepts_layout_system(press.generation),
            ScreenshotSource::Mapped { request } => {
                self.accepts_mapped_system(press.generation, request, SystemAction::Screenshot)
            }
        }
    }

    pub(super) fn receive_screenshot(&mut self, press: ScreenshotPress, interactive: bool) {
        let now = Instant::now();
        // Claim before rejecting. Never defer until an unconfirmed scene
        // gains focus, and never turn a rejected hold into a sidebar press.
        if !self.overlays.claim_terminal(press.gesture, false)
            || !interactive
            || !self.managed
            || !press.current()
            || self.control.idle.input_blocked()
            || self.monitor.motion.closing(press.generation)
            || self.focus.epoch != press.generation
            || press.pressed_at > now
            || !self.focus.accepts_confirmed_press(press.pressed_at)
            || !self.accepts_screenshot_source(&press)
        {
            return;
        }
        #[cfg(test)]
        self.overlays.received_screenshots.push(press.clone());
        let Some(screen) = self.capture_screen() else {
            return;
        };
        if !self
            .overlays
            .capture
            .accepts(screen, press.pressed_at, press.due_at(), now)
        {
            return;
        }
        let Some(shot) = self.capture_metadata(screen.subject) else {
            return;
        };
        let (jpeg, quality) = self.capture_options();
        let format = if jpeg {
            media::Format::Jpeg(quality)
        } else {
            media::Format::Png
        };
        let job = Flight {
            screen,
            press,
            cancel: Cancellation::default(),
            stage: Stage::Starting,
        };
        let run = worker::Work {
            screen,
            due: job.press.due_at(),
            runtime: self.paths.runtime.clone(),
            library: self.media_library(),
            shot,
            format,
            cancel: job.cancel.clone(),
        };
        match run.spawn() {
            Ok(events) => {
                self.overlays.capture.events = events;
                self.overlays.capture.in_flight = Some(job);
            }
            Err(_) => self.inform("无法启动截图任务"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wdeck_input::{DeviceInfo, DeviceSample, InputCommand, PhysicalEvent, SystemKeys};

    fn public_frame() -> PublicFrame {
        PublicFrame {
            client: 9,
            generation: 1,
            content: 2,
            privacy: 7,
        }
    }

    fn home_screen() -> Screen {
        Screen {
            generation: 1,
            compositor: 4,
            window: 31,
            app_id: Role::Home.app_id(),
            pid: 48,
            start: 123,
            subject: Subject::Public(Role::Home, public_frame()),
        }
    }

    #[test]
    fn hold_time_is_not_backlog_and_public_intervals_never_resume_old_presses() {
        let now = Instant::now();
        let due = now + Duration::from_millis(400);
        let home = home_screen();
        let mut capture = Capture::default();
        assert!(!capture.accepts(home, now, due, due));
        capture.observe(Some(home), now);
        assert!(capture.accepts(home, now, due, due));
        assert!(capture.accepts(home, now, due, due + MAX_DELAY));
        assert!(!capture.accepts(home, now, due, due + MAX_DELAY + Duration::from_millis(1)));
        assert!(!capture.accepts(home, now, now, due));
        capture.observe(None, now + Duration::from_millis(5));
        capture.observe(Some(home), due);
        assert!(!capture.accepts(home, now, due, due));
        assert!(capture.accepts(home, due, due, due));
    }

    #[test]
    fn reused_windows_content_and_process_birth_each_end_a_capture_interval() {
        let home = home_screen();
        let now = Instant::now();
        let later = now + Duration::from_millis(1);
        let mut capture = Capture::default();
        for replacement in [
            Screen {
                pid: home.pid + 1,
                ..home
            },
            Screen {
                start: home.start + 1,
                ..home
            },
            Screen {
                compositor: home.compositor + 1,
                ..home
            },
            Screen {
                subject: Subject::Public(
                    Role::Home,
                    PublicFrame {
                        content: 3,
                        ..public_frame()
                    },
                ),
                ..home
            },
            Screen {
                subject: Subject::Public(
                    Role::Home,
                    PublicFrame {
                        privacy: 8,
                        ..public_frame()
                    },
                ),
                ..home
            },
        ] {
            capture.observe(Some(home), now);
            assert!(!capture.accepts(replacement, now, now, now));
            capture.observe(Some(replacement), later);
            assert!(!capture.accepts(replacement, now, now, later));
            assert!(capture.accepts(replacement, later, later, later));
        }
    }

    #[test]
    fn a_private_editor_retires_even_an_already_requested_frame() {
        let proof = PublicPresentation {
            window: 4,
            frame: public_frame(),
        };
        let mut presentation = Presentation::default();
        presentation.acknowledge(Role::Home, proof);
        assert!(presentation.public.is_none());
        presentation.requested = Some((Role::Home, proof));
        presentation.acknowledge(pages::SETTINGS, proof);
        for frame in [
            PublicFrame {
                client: 10,
                ..proof.frame
            },
            PublicFrame {
                privacy: 8,
                ..proof.frame
            },
            PublicFrame {
                content: 3,
                ..proof.frame
            },
            PublicFrame {
                generation: 2,
                ..proof.frame
            },
        ] {
            presentation.acknowledge(Role::Home, PublicPresentation { frame, ..proof });
            assert!(presentation.public.is_none());
        }
        presentation.acknowledge(Role::Home, proof);
        assert_eq!(presentation.public, Some((Role::Home, proof)));
        presentation = Presentation::default();
        presentation.acknowledge(Role::Home, proof);
        assert!(presentation.public.is_none());
    }

    #[test]
    #[ignore = "requires isolated X11 and built Home"]
    fn frame_actor_screenshot_waits_for_home_pixels_after_a_local_editor() -> Result<()> {
        ensure!(enabled("WD_ISOLATED"));
        let dir = tempfile::tempdir()?;
        let (tx, signals) = crossbeam_channel::unbounded();
        let (updates, requests) = crossbeam_channel::unbounded();
        let mut core = Core::create(pages::fixture_paths(dir.path())?, false, tx, updates)?;
        core.theme.reduced = true;
        let pump = frame::frame_pump(signals, requests.clone());
        pump(&mut core, false)?;
        let role = Role::Home;
        let window = core.ui.window(role).unwrap();
        let keyboard = std::cell::Cell::new(false);
        let next = |core: &mut Core| -> Result<Option<Privacy>> {
            let clients::Update::Request(host, epoch, request) =
                requests.recv_timeout(Duration::from_secs(6))?
            else {
                anyhow::bail!("lost Home");
            };
            let change = match request.command {
                Command::PrivateSurface(change) => Some(change),
                Command::Editor { visible, .. } => {
                    keyboard.set(visible);
                    None
                }
                _ => None,
            };
            core.request(host, epoch, request)?;
            Ok(change)
        };
        core.status.capture_guard = true;
        core.status.keyboard_routing = true;
        core.ui.emit(role, Event::Status(core.status.clone()));
        core.ui.emit(role, Event::HomeTab(HomeTab::Library));
        while core.public_proof(role, window).is_none() {
            next(&mut core).context("first public frame")?;
        }
        let original = core.public_proof(role, window).unwrap();
        let check = Event::CheckCapture {
            ticket: 23,
            proof: PublicPresentation {
                window,
                frame: original,
            },
        };
        core.ui.emit(role, check.clone());
        while !matches!(
            next(&mut core).context("recheck")?,
            Some(Privacy::CaptureChecked {
                ticket: 23,
                public: true
            })
        ) {}
        core.ui.emit(role, Event::Navigate(Nav::Search));
        while !matches!(next(&mut core).context("begin")?, Some(Privacy::Begin(_))) {}
        while !keyboard.get() {
            next(&mut core).context("keyboard visible")?;
        }
        core.ui.emit(role, Event::Navigate(Nav::B));
        while keyboard.get() {
            next(&mut core).context("keyboard hidden")?;
        }
        assert!(core.public_proof(role, window).is_none());
        core.ui.emit(role, Event::Navigate(Nav::B));
        while !matches!(next(&mut core).context("end")?, Some(Privacy::End(_))) {}
        assert!(core.public_proof(role, window).is_none());
        while core.public_proof(role, window).is_none() {
            next(&mut core).context("renewed public frame")?;
        }
        let renewed = core.public_proof(role, window).unwrap();
        assert_eq!(renewed.generation, original.generation);
        assert_ne!(renewed.privacy, original.privacy);
        core.ui.emit(role, check);
        while !matches!(
            next(&mut core).context("expired")?,
            Some(Privacy::CaptureChecked {
                ticket: 23,
                public: false
            })
        ) {}
        Ok(())
    }

    #[test]
    #[ignore = "requires isolated X11 and built Home, Shell and Switcher"]
    fn frame_actor_screenshot_terminals_do_not_replace_a_banner_or_replay_rejections() -> Result<()>
    {
        ensure!(enabled("WD_ISOLATED"));
        let temp = tempfile::tempdir()?;
        let (tx, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(pages::fixture_paths(temp.path())?, false, tx, updates)?;
        pages::present_actor(&mut core, Role::Home)?;
        core.layouts =
            wdeck_layouts::Layouts::default().with_device(wdeck_protocol::DeviceKind::PocketDs);
        core.monitor.sequence = 1;
        core.managed = true;
        let home = core.focus.base().unwrap().clone();
        let process = core.ui.fixture_window(Role::Home, home.window);
        core.tasks.windows.push(WindowInfo {
            window: home.window,
            app_id: home.app_id,
            pid: process.pid,
            start_time: Some(process.start_ticks),
            ..tasks::tests::window()
        });
        core.focus.retire_input();
        let generation = core.focus.epoch;
        core.focus.target = core.focus.current.clone();
        core.focus.phase = Phase::Verify;
        let unconfirmed = Instant::now();
        core.focus.commit(core.focus.compositor).unwrap();
        core.theme.quiet = false;
        core.local_banner("existing", "untouched");
        let original = core.overlays.live().unwrap().clone();
        let (worker, physical, _output) =
            wdeck_input::spawn_simulated_with_keys(SystemKeys::PocketDs)?;
        let receive = || worker.events.recv_timeout(Duration::from_secs(3)).unwrap();
        for (id, path) in [(1, "inputplumber:xb360"), (2, "inputplumber:keyboard")] {
            physical
                .send(PhysicalEvent::Connect {
                    info: DeviceInfo {
                        id,
                        path: path.into(),
                        name: "fixture".into(),
                        buttons: Button::ALL.to_vec(),
                        axes: vec![],
                    },
                    held: vec![],
                    axes: [0.; 6],
                })
                .unwrap();
            assert!(matches!(receive(), InputEvent::DeviceAdded(_)));
            core.monitor.controller_nodes.insert(path.into(), id);
        }
        worker
            .send(InputCommand::BeginFocus {
                generation,
                seat_sequence: None,
            })
            .unwrap();
        assert!(matches!(receive(), InputEvent::Stopped { .. }));
        worker
            .send(InputCommand::ConfirmFocus {
                generation,
                seat_sequence: None,
                target: ReceiverTarget::Ui {
                    window: home.window,
                },
                preset: Preset::desktop(),
                keyboard_capture: None,
            })
            .unwrap();
        assert!(matches!(receive(), InputEvent::FocusReady { .. }));
        let quick = |pressed, ms| {
            physical
                .send(PhysicalEvent::QuickEdge {
                    device: 2,
                    pressed,
                    stamp: Duration::from_millis(ms),
                    at: Instant::now(),
                })
                .unwrap()
        };
        let extra = || {
            for pressed in [true, false] {
                physical
                    .send(PhysicalEvent::Timed {
                        device: 2,
                        at: Instant::now(),
                        sample: DeviceSample::Button {
                            button: Button::Extra,
                            pressed,
                        },
                    })
                    .unwrap();
            }
            let InputEvent::Screenshot(press) = receive() else {
                panic!()
            };
            press
        };
        quick(true, 0);
        let first = extra();
        quick(false, 400);
        let InputEvent::Screenshot(second) = receive() else {
            panic!()
        };
        assert!(first.gesture < second.gesture);
        for press in [&first, &second, &first, &second] {
            core.input(InputEvent::Screenshot(press.clone()))?;
        }
        assert_eq!(core.overlays.received_screenshots, [first, second]);
        assert_eq!(core.overlays.live(), Some(&original));
        assert!(core.overlays.capture.in_flight.is_none());
        assert!(core.focus.valid(generation, Role::Home));
        let mut early = extra();
        early.pressed_at = unconfirmed;
        core.input(InputEvent::Screenshot(early))?;
        let denied = extra();
        core.focus.confirmed = false;
        core.input(InputEvent::Screenshot(denied.clone()))?;
        core.focus.confirmed = true;
        core.input(InputEvent::Screenshot(denied))?;
        let stale = extra();
        core.monitor
            .controller_nodes
            .insert("inputplumber:keyboard".into(), 3);
        core.input(InputEvent::Screenshot(stale.clone()))?;
        core.monitor
            .controller_nodes
            .insert("inputplumber:keyboard".into(), 2);
        core.input(InputEvent::Screenshot(stale))?;
        let mut layout = extra();
        layout.source = ScreenshotSource::Layout;
        core.input(InputEvent::Screenshot(layout))?;
        core.input(InputEvent::System {
            generation,
            action: SystemAction::Screenshot,
        })?;
        core.input(InputEvent::MappedSystem {
            generation,
            request: 1,
            action: SystemAction::Screenshot,
        })?;
        assert_eq!(core.overlays.received_screenshots.len(), 2);
        // A live foreground application must still own the mapped window.
        let task = "app:fixture";
        let mut window = tasks::tests::window();
        window.app_id = 42;
        core.tasks.groups.insert(
            task.into(),
            vec![wdeck_launcher::ProcessIdentity {
                pid: window.pid,
                start_ticks: window.start_time.unwrap(),
            }],
        );
        core.tasks.windows = vec![window.clone()];
        core.tasks.select(task, window.window);
        core.focus.current = Some(Scene {
            base: core.tasks.target(task, |_| false).unwrap(),
            layer: None,
        });
        let mut mapping = extra();
        mapping.source = ScreenshotSource::Layout;
        core.input(InputEvent::Screenshot(mapping.clone()))?;
        assert_eq!(core.overlays.received_screenshots.last(), Some(&mapping));
        let mut stale_run = extra();
        stale_run.source = ScreenshotSource::Mapped { request: 1 };
        core.input(InputEvent::Screenshot(stale_run))?;
        core.tasks.groups.clear();
        let mut expired = extra();
        expired.source = ScreenshotSource::Layout;
        core.input(InputEvent::Screenshot(expired))?;
        core.input(InputEvent::Screenshot(extra()))?;
        assert_eq!(core.overlays.received_screenshots.len(), 3);
        assert_eq!(core.overlays.live(), Some(&original));
        assert!(core.overlays.capture.in_flight.is_none());

        // A verified external window can use chassis keys, never a game's
        // mapping. A second-screen keyboard leaves that primary owner intact.
        core.focus.current.as_mut().unwrap().base.task = Tasks::foreign_id(&window);
        core.theme.quiet = true;
        core.control.keyboard =
            crate::osk::Keyboard::load(&core.db, wdeck_protocol::DeviceKind::PocketDs)?;
        core.keyboard_hint(Some((generation, crate::osk::Hint::Show)))?;
        assert!(core.bottom_keyboard_active());
        let mut foreign = extra();
        foreign.source = ScreenshotSource::Layout;
        core.input(InputEvent::Screenshot(foreign))?;
        core.input(InputEvent::Screenshot(extra()))?;
        assert_eq!(core.overlays.received_screenshots.len(), 4);
        core.bottom_keyboard_disconnected()?;
        assert!(core.overlays.capture.in_flight.is_none());

        let settings = Role::App(wdeck_protocol::ManagementKind::Settings);
        for role in [settings, Role::Shell, Role::Switcher] {
            core.ui
                .start(&core.paths.bin, role, &core.theme, &core.status)?;
            let process = core.ui.fixture_window(role, role.app_id());
            core.tasks.windows.push(WindowInfo {
                window: role.app_id(),
                app_id: role.app_id(),
                pid: process.pid,
                start_time: Some(process.start_ticks),
                ..tasks::tests::window()
            });
        }
        let base = Target::ui(settings, settings.app_id(), settings.task().into());
        let grid = Scene {
            base: base.clone(),
            layer: Some(Layer::new(Role::Switcher, Role::Switcher.app_id(), false)),
        };
        for scene in [
            Scene {
                base: base.clone(),
                layer: None,
            },
            Scene {
                base: base.clone(),
                layer: Some(Layer::keyboard(Role::Shell.app_id())),
            },
            Scene {
                base,
                layer: Some(Layer::new(Role::Shell, Role::Shell.app_id(), false)),
            },
            grid.clone(),
            grid.with_sidebar(true).unwrap(),
        ] {
            core.focus.current = Some(scene.clone());
            let press = extra();
            core.input(InputEvent::Screenshot(press.clone()))?;
            assert_eq!(core.overlays.received_screenshots.last(), Some(&press));
            assert_eq!(core.focus.current.as_ref(), Some(&scene));
        }
        assert_eq!(core.overlays.live(), Some(&original));
        assert!(core.overlays.capture.in_flight.is_none());
        core.hide_toast()?;
        let count = core.overlays.received_screenshots.len();
        core.input(InputEvent::Screenshot(extra()))?;
        assert!(core.overlays.capture.in_flight.is_none());
        core.input(InputEvent::Screenshot(extra()))?;
        assert!(core.overlays.capture.in_flight.is_none());
        assert_eq!(core.overlays.received_screenshots.len(), count + 2);
        assert!(core.overlays.live().is_none());
        let stale_device = extra();
        physical
            .send(PhysicalEvent::Disconnect { device: 1 })
            .unwrap();
        assert!(matches!(receive(), InputEvent::DeviceRemoved { device: 1 }));
        assert!(!stale_device.current());
        worker.send(InputCommand::Shutdown).unwrap();
        worker.thread.join().unwrap();
        Ok(())
    }
}
