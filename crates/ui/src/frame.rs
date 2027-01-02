//! Presentation for a mapped winit/X11 window. Slint's AfterRendering still
//! runs *inside* render(), before swap_buffers. Dispatch one real redraw via
//! the backend, require success, then check fresh X damage on that drawable.
//! This is a window update fence, not scanout timing or permission to capture.
use super::*;
use anyhow::{ensure, Result};
use crossbeam_channel::{bounded, Sender};
use i_slint_backend_winit::{
    invoke_from_active_event_loop, winit::event::WindowEvent, WinitWindowAccessor,
};
use std::os::fd::AsRawFd;
use x11rb::{
    connection::Connection,
    protocol::{
        damage::{ConnectionExt as _, ReportLevel},
        xproto::{ConnectionExt as _, MapState},
        Event as XEvent,
    },
};

enum Submission {
    First(Frame),
    Public(PublicPresentation),
}

struct Watch {
    target: FrameTarget,
    client: u64,
    state: Option<WatchState>,
    ready: Option<PublicPresentation>,
    timer: slint::Timer,
}

#[derive(PartialEq)]
struct WatchState {
    content: u64,
    open: bool,
    browser: Option<(u64, u64)>,
}

#[derive(Default)]
pub(super) struct Gate {
    main: Option<u64>,
    target: Option<FrameTarget>,
    ready: Option<Frame>,
    content: u64,
    draw: bool,
    worker: Option<Sender<Submission>>,
    setup: Vec<Command>,
    management_editor: Option<(u64, String, u64)>,
    opening_add: Option<(u64, u64)>,
    visibility: Option<(u64, u64, i32, bool)>,
    serial: u64,
    deferred: Option<PublicPresentation>,
    watch: Option<Watch>,
    preview_serial: u64,
    preview_drawing: bool,
    badge: BadgeProof,
}

// A badge is passive. It cannot commit a page or authorize screenshots.
// Only one bounded X damage fence runs, even across rapid host changes.
#[derive(Default)]
struct BadgeProof {
    ticket: Option<(u64, u64)>,
    revision: u64,
    visible: bool,
    pending: bool,
    drawing: bool,
}

impl Context {
    pub(super) fn badge_ticket(&mut self, view: Option<BadgeView>) {
        let ticket = view.map(|v| (v.badge.service, v.ticket));
        let proof = &mut self.frame.badge;
        if proof.ticket != ticket {
            proof.ticket = ticket;
            proof.visible = false;
            proof.pending = false;
            proof.revision = proof.revision.wrapping_add(1);
        }
        self.check_badge();
    }

    fn badge_current(&self, revision: u64) -> bool {
        !self.frame.pending() && self.frame.badge.revision == revision && self.w.get_badge_visible()
    }

    pub(super) fn check_badge(&mut self) {
        // A candidate may bind its own badge early. Its first proof must
        // come from a new draw after the host has actually committed.
        if self.frame.pending() {
            return;
        }
        let proof = &mut self.frame.badge;
        let Some((service, ticket)) = proof.ticket else {
            return;
        };
        let visible = self.w.get_badge_visible();
        if visible != proof.visible {
            proof.visible = visible;
            proof.pending = visible;
            proof.revision = proof.revision.wrapping_add(1);
            if !visible {
                self.link.send(Command::BadgePresented {
                    service,
                    ticket,
                    visible: false,
                });
            }
        }
        if !proof.pending || proof.drawing {
            return;
        }
        proof.pending = false;
        let revision = proof.revision;
        let Ok(window) = window::window_id(&self.w) else {
            return;
        };
        let until = Instant::now() + Duration::from_secs(1);
        proof.drawing = std::thread::Builder::new()
            .name("badge-frame".into())
            .spawn(move || {
                let presented = draw_window(
                    window,
                    move |c| Instant::now() < until && c.badge_current(revision),
                    Some(until),
                )
                .is_ok();
                let _ = slint::invoke_from_event_loop(move || {
                    RT.with(|slot| {
                        let mut rt = slot.borrow_mut();
                        let Some(rt) = rt.as_mut() else { return };
                        let c = &mut rt.c;
                        c.frame.badge.drawing = false;
                        if c.badge_current(revision) {
                            c.link.send(Command::BadgePresented {
                                service,
                                ticket,
                                visible: presented
                                    && Instant::now() < until
                                    && window::window_id(&c.w).ok() == Some(window),
                            });
                        }
                        c.check_badge();
                    })
                });
            })
            .is_ok();
    }
}

impl Gate {
    pub(super) fn input_open(&self) -> bool {
        self.main.is_none() && !self.pending()
    }

    pub fn pending(&self) -> bool {
        self.target.is_some()
    }

    fn clear_setup(&mut self) {
        self.setup.clear();
        self.management_editor = None;
    }

    fn take_management_editor(
        &mut self,
        edit: Option<&Edit>,
        token: u64,
        page: Option<u64>,
    ) -> bool {
        let Some((revision, field, issued)) = self.management_editor.take() else {
            return false;
        };
        issued == token
            && page == Some(revision)
            && matches!(edit, Some(Edit::Field { remote: true, key, revision: r, conflicted: false })
                if *r == revision && key == &field)
    }

    fn discard(&mut self, app: &mut dyn Application) {
        self.opening_add = None;
        for command in self.setup.drain(..) {
            app.discard_setup(&command);
        }
        self.clear_setup();
    }

    // Only application setup traffic is retained. Native presses and navigation
    // are discarded at ingress and cannot become commands on commit.
    pub fn outgoing(&mut self, cmd: Command) -> Option<Command> {
        if !self.pending() {
            return Some(cmd);
        }
        match &cmd {
            Command::Pong(_)
            | Command::PrivateSurface(_)
            | Command::Share(ShareCommand::Close { .. }) => return Some(cmd),
            Command::FileTab(tab) if !matches!(tab, FileTabCommand::Finish { .. }) => {
                return Some(cmd)
            }
            Command::CancelBrowse { browser, serial } => {
                let before = self.setup.len();
                self.setup.retain(|queued| {
                    !matches!(queued, Command::Browse(read)
                    if read.browser == *browser && read.serial == *serial)
                });
                return (before == self.setup.len()).then_some(cmd);
            }
            Command::ManagementEditor {
                task,
                revision,
                field,
                token,
                ..
            } => {
                // Activation can publish an old token before the renewed page
                // arrives. Recompute visibility only for the surviving edit.
                if self
                    .target
                    .as_ref()
                    .is_some_and(|target| &target.task == task)
                {
                    self.management_editor =
                        (*revision != 0 && *token != 0).then(|| (*revision, field.clone(), *token));
                }
                return None;
            }
            Command::Network(command) => match command.as_ref() {
                NetworkCommand::Cancel(serial) => {
                    let before = self.setup.len();
                    self.setup.retain(|queued| !matches!(queued, Command::Network(read)
                        if matches!(read.as_ref(), NetworkCommand::Query { serial: id, .. } if id == serial)));
                    return (before == self.setup.len()).then_some(cmd);
                }
                // Only Files opening the delegated Add page can initiate this
                // read or refuse the handoff. Never retain a login or write.
                NetworkCommand::Query {
                    browser,
                    query: NetworkQuery::Discover,
                    password: None,
                    ..
                } if self.opening_add.is_some_and(|(id, _)| *browser == id) => {}
                NetworkCommand::CancelAdd { browser, request }
                    if self.opening_add == Some((*browser, *request)) => {}
                NetworkCommand::Close { .. }
                | NetworkCommand::EndDiscovery(_)
                | NetworkCommand::Release { .. } => return Some(cmd),
                _ => return None,
            },
            Command::Browse(_)
            | Command::FileAction(FileActionCommand::Browser(_))
            | Command::Editor { .. }
            | Command::TransitionDone(_) => {}
            _ => return None,
        }
        if self.setup.len() < 32 {
            self.setup.push(cmd);
        } else {
            let _ = slint::quit_event_loop();
        }
        None
    }
}

pub(super) fn blocked(event: &WindowEvent) -> bool {
    RT.with(|slot| {
        let Ok(runtime) = slot.try_borrow() else {
            return false;
        };
        let Some(rt) = runtime.as_ref() else {
            return false;
        };
        let gate = &rt.c.frame;
        (gate.pending() || gate.main.is_some())
            && match event {
                // Keep software renderer damage until the fenced draw. The
                // backend otherwise consumes it on an earlier partial redraw.
                WindowEvent::RedrawRequested => {
                    gate.pending() && !gate.draw && gate.ready.is_none()
                }
                // Winit uses its last cursor position for the next button
                // event. The panel gate cancels the grab, so passive moves
                // can keep that position fresh without committing a press.
                WindowEvent::CursorMoved { .. } => gate.pending(),
                WindowEvent::KeyboardInput { .. }
                | WindowEvent::MouseInput { .. }
                | WindowEvent::MouseWheel { .. }
                | WindowEvent::Touch(_)
                | WindowEvent::Ime(_) => true,
                _ => false,
            }
    })
}

impl Context {
    fn release_input(&mut self) {
        self.insertion = Default::default();
        window::cancel_slider(&self.w);
        self.cancel_order();
        self.cancel_tune();
        self.keyboard.cancel_touch();
        self.w
            .global::<ScrollInput>()
            .set_stopped_surface(Default::default());
        self.contacts.interrupt(&self.w);
    }

    fn preview_open(&self) -> bool {
        self.public_surface()
            && !self.remote_suspended()
            && self.remote.as_ref().is_none_or(Panel::can_park)
            && match self.role {
                Role::App(ManagementKind::Settings) => self.public_page(),
                Role::App(kind) => self.remote.as_ref().is_some_and(|p| {
                    p.page
                        .management_navigation
                        .as_ref()
                        .is_some_and(|n| n.task == self.task)
                        && (kind != ManagementKind::Gallery
                            || p.page.gallery.as_ref().is_some_and(|g| {
                                !g.frozen
                                    && !g.busy
                                    && g.opening.is_none()
                                    && g.viewer.is_none()
                                    && g.locate.is_none()
                                    && !self.w.get_gallery_marking()
                                    && !self.w.get_viewer().open
                            }))
                }),
                Role::Import | Role::Files => true,
                _ => false,
            }
    }

    fn preview_matches(&self, proof: PublicPresentation) -> bool {
        self.frame.watch.as_ref().is_some_and(|watch| {
            watch.client == proof.frame.client
                && watch.target.window == proof.window
                && watch.target.task == self.task
                && watch.target.generation == proof.frame.generation
                && watch.state.as_ref().is_some_and(|s| s.open)
        }) && self.link.generation == proof.frame.generation
            && self.frame.content == proof.frame.content
            && self.frame.preview_serial == proof.frame.privacy
            && self.preview_open()
            && window::window_id(&self.w).ok() == Some(proof.window)
    }

    pub(super) fn report_preview(&mut self, app: &dyn Application) {
        let Some(watch) = self.frame.watch.as_ref() else {
            return;
        };
        if !self.active
            || self.frame.pending()
            || self.link.generation != watch.target.generation
            || self.task != watch.target.task
        {
            self.frame.watch = None;
            return;
        }
        let browser = app.browser();
        let open = self.preview_open()
            && browser.is_none_or(|b| !b.network_active() && !b.loading)
            && (self.role != Role::Files || browser.is_some())
            && (self.role != Role::Import || browser.is_some() || self.remote.is_some());
        let state = WatchState {
            content: self.frame.content,
            open,
            browser: browser.map(browser::Browser::browser_ref),
        };
        if watch.state.as_ref() == Some(&state) {
            return;
        }
        self.frame.preview_serial = self.frame.preview_serial.wrapping_add(1).max(1);
        let watch = self.frame.watch.as_mut().unwrap();
        let previously = watch.state.replace(state);
        watch.ready = None;
        let proof = PublicPresentation {
            window: watch.target.window,
            frame: PublicFrame {
                client: watch.client,
                generation: watch.target.generation,
                content: self.frame.content,
                privacy: self.frame.preview_serial,
            },
        };
        if !open {
            watch.timer.stop();
            if previously.is_none_or(|s| s.open) {
                self.link
                    .send(Command::PrivateSurface(Privacy::Withdraw(proof)));
            }
            return;
        }
        // Only public navigation changes arm a single draw. No sampling
        // during motion, while hidden, or on periodic status updates.
        watch.timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(350),
            move || {
                RT.with(|slot| {
                    let mut runtime = slot.borrow_mut();
                    let Some(rt) = runtime.as_mut() else { return };
                    let c = &mut rt.c;
                    if !c.frame.preview_drawing && c.preview_matches(proof) {
                        c.frame.preview_drawing = draw_preview(proof);
                    }
                })
            },
        );
    }
    fn matches_frame(&self, frame: &Frame) -> bool {
        self.frame.target.as_ref() == Some(&frame.target)
            && self.active
            && self.link.generation == frame.target.generation
            && self.task == frame.target.task
            && self.w.get_nested_sidebar() == frame.target.sidebar
            && self.frame.content == frame.content
            && window::window_id(&self.w).ok() == Some(frame.target.window)
    }

    pub(super) fn screenshot_host(&self) -> bool {
        matches!(self.role, Role::Home | Role::App(ManagementKind::Settings))
            && self.status.capture_guard
    }

    fn public_surface(&self) -> bool {
        self.active
            && !self.frame.pending()
            && self.edit.is_none()
            && self.pending_secret.is_none()
            && self.private_surface.is_none()
            && self.local.is_none()
            && self.picker.is_none()
            && !self.w.get_secret()
            && !self.w.get_capture_covered()
            && !self.w.get_share_open()
    }

    fn public_page(&self) -> bool {
        self.public_surface()
            && match self.role {
                Role::Home => self.remote.is_none(),
                Role::App(ManagementKind::Settings) => {
                    !self.remote_suspended()
                        && !self.settings_waiting()
                        && self
                            .remote
                            .as_ref()
                            .is_some_and(|p| p.page.settings.is_some())
                }
                _ => false,
            }
    }

    pub(super) fn report_visibility(&mut self) {
        if !self.screenshot_host() || !self.active || self.frame.pending() {
            self.frame.visibility = None;
            return;
        }
        let public = self.public_page();
        let state = (
            self.link.generation,
            self.frame.content,
            self.w.get_tab(),
            public,
        );
        if self.frame.visibility == Some(state) {
            return;
        }
        self.frame.visibility = Some(state);
        self.frame.serial = self.frame.serial.wrapping_add(1).max(1);
        self.link.send(Command::PrivateSurface(Privacy::Visibility {
            serial: self.frame.serial,
            content: self.frame.content,
            public,
        }));
    }

    fn public_frame(&self, proof: PublicPresentation) -> bool {
        self.active
            && !self.frame.pending()
            && self.link.generation == proof.frame.generation
            && self.frame.content == proof.frame.content
            && proof.frame.privacy != 0
            && self.pending_secret.is_none()
            && self.private_surface.is_none()
            && !self.w.get_secret()
            && window::window_id(&self.w).ok() == Some(proof.window)
            && self.screenshot_host()
            && self.frame.serial == proof.frame.privacy
            && self.public_page()
    }

    fn present_public(&mut self, proof: PublicPresentation) {
        if !self.public_frame(proof) {
            return;
        }
        let tx = self.frame.worker.get_or_insert_with(start_worker);
        // Keep one slot for focus and coalesce superseded page updates.
        if tx.is_empty() {
            let _ = tx.try_send(Submission::Public(proof));
        } else {
            self.frame.deferred = Some(proof);
        }
    }

    pub(super) fn frame_event(&mut self, event: &Event, app: &mut dyn Application) -> bool {
        self.frame.content = event.frame_content(self.frame.content);
        match event {
            Event::MainInput { ticket, blocked } => {
                if self.role != Role::Bottom && *ticket != 0 {
                    if *blocked {
                        self.frame.main = Some(*ticket);
                        self.release_input();
                        self.w.invoke_cancel_popups();
                        self.cancel_picker_press();
                        self.contact = None;
                        if let Some((surface, _)) = self.fling.take() {
                            self.scroll_timer.stop();
                            app.finish_scroll(surface);
                        }
                        self.link.send(Command::MainInputClosed { ticket: *ticket });
                    } else if self.frame.main == Some(*ticket) {
                        self.frame.main = None;
                    }
                }
            }
            Event::WatchPreview { target, client } => {
                if self.active
                    && !self.frame.pending()
                    && !target.sidebar
                    && self.task == target.task
                    && self.link.generation == target.generation
                    && window::window_id(&self.w).ok() == Some(target.window)
                {
                    self.frame.watch = Some(Watch {
                        target: target.clone(),
                        client: *client,
                        state: None,
                        ready: None,
                        timer: Default::default(),
                    });
                }
            }
            Event::VerifyPreview(proof) => {
                if self.preview_matches(*proof)
                    && self.frame.watch.as_mut().and_then(|w| w.ready.take()) == Some(*proof)
                {
                    self.link
                        .send(Command::PrivateSurface(Privacy::Approved(*proof)));
                }
            }
            Event::PrepareFrame(target) => {
                if target.generation < self.link.generation
                    || window::window_id(&self.w).ok() != Some(target.window)
                {
                    self.link.send(Command::FrameFailed {
                        target: target.clone(),
                        content: None,
                    });
                    return true;
                }
                self.release_input();
                if self.frame.pending() {
                    // A new preparation supersedes an uncommitted navigation.
                    self.active = false;
                    app.finish_frame(self, false);
                }
                self.frame.discard(app);
                // Revoke the old proof even if the same window stays mapped.
                // The in-flight worker owns its slot until it returns.
                self.badge_ticket(None);
                self.frame.draw = false;
                self.frame.target = Some(target.clone());
                self.frame.ready = None;
                self.link.send(Command::FramePrepared(target.clone()));
            }
            Event::PresentPublicFrame(proof) => {
                self.present_public(*proof);
            }
            Event::CheckCapture { ticket, proof } => {
                self.link
                    .send(Command::PrivateSurface(Privacy::CaptureChecked {
                        ticket: *ticket,
                        public: self.screenshot_host() && self.public_frame(*proof),
                    }));
            }
            Event::PresentFrame(frame) if self.matches_frame(frame) => {
                self.frame.ready = None;
                self.frame.draw = false;
                let tx = self.frame.worker.get_or_insert_with(start_worker);
                if tx.try_send(Submission::First(frame.clone())).is_err() {
                    self.link.send(Command::FrameFailed {
                        target: frame.target.clone(),
                        content: Some(frame.content),
                    });
                }
            }
            Event::CommitFrame(frame)
                if self.frame.ready.as_ref() == Some(frame) && self.matches_frame(frame) =>
            {
                self.frame.target = None;
                self.frame.ready = None;
                self.frame.opening_add = None;
                app.finish_frame(self, true);
                self.check_badge();
                if self.timed {
                    window::timing(self.role, "input-ready");
                }
                for command in self.frame.setup.drain(..) {
                    self.link.send(command);
                }
                if self.frame.take_management_editor(
                    self.edit.as_ref(),
                    self.editor_token,
                    self.remote.as_ref().map(|p| p.page.revision),
                ) && self.role.is_management()
                    && !self.remote_suspended()
                {
                    self.publish_editor();
                }
            }
            Event::CancelFrame(target) if self.frame.target.as_ref() == Some(target) => {
                self.badge_ticket(None);
                self.frame.target = None;
                self.frame.ready = None;
                self.frame.discard(app);
                self.active = false;
                app.finish_frame(self, false);
            }
            Event::PresentFrame(_) | Event::CommitFrame(_) | Event::CancelFrame(_) => {}
            Event::Activation {
                active: true,
                generation,
                task,
                sidebar,
                ..
            } if self.role != Role::Bottom
                && !self.frame.target.as_ref().is_some_and(|target| {
                    target.generation == *generation
                        && target.task == *task
                        && target.sidebar == *sidebar
                }) => {}
            Event::Activation { active: true, .. } if self.frame.pending() => {
                // Work queued by the previous page between Prepare and
                // Activation cannot inherit the new generation on commit.
                self.frame.discard(app);
                return false;
            }
            Event::Network(NetworkEvent::Add { browser, request }) if self.frame.pending() => {
                if self.role == Role::Files
                    && self.active
                    && self
                        .frame
                        .target
                        .as_ref()
                        .is_some_and(|target| target.generation == self.link.generation)
                {
                    self.frame.opening_add = Some((*browser, *request));
                    return false;
                }
            }
            Event::Navigate(_) if self.frame.pending() => {}
            Event::Navigate(_)
            | Event::KeyboardPad { .. }
            | Event::EditorContact { .. }
            | Event::EditorKey { .. }
            | Event::ToggleKeyboard
                if self.frame.main.is_some() => {}
            _ => return false,
        }
        true
    }
}

fn start_worker() -> Sender<Submission> {
    let (tx, rx) = bounded::<Submission>(2);
    std::thread::spawn(move || {
        for submission in rx {
            let presented = match &submission {
                Submission::First(frame) => present(frame),
                Submission::Public(proof) => {
                    let ticket = *proof;
                    draw_window(ticket.window, move |c| c.public_frame(ticket), None)
                }
            }
            .is_ok();
            if slint::invoke_from_event_loop(move || {
                RT.with(|slot| {
                    let mut runtime = slot.borrow_mut();
                    let Some(rt) = runtime.as_mut() else { return };
                    let c = &mut rt.c;
                    let frame = match submission {
                        Submission::First(frame) => frame,
                        Submission::Public(proof) => {
                            if presented && c.public_frame(proof) {
                                c.link
                                    .send(Command::PrivateSurface(Privacy::Presented(proof)));
                            }
                            if let Some(next) = c.frame.deferred.take() {
                                c.present_public(next);
                            }
                            return;
                        }
                    };
                    if c.frame.target.as_ref() != Some(&frame.target) {
                        return;
                    }
                    if presented && c.matches_frame(&frame) {
                        c.frame.ready = Some(frame.clone());
                        c.link.send(Command::FrameReady(frame));
                    } else {
                        c.link.send(Command::FrameFailed {
                            target: frame.target,
                            content: Some(frame.content),
                        });
                    }
                });
            })
            .is_err()
            {
                break;
            }
        }
    });
    tx
}

fn present(frame: &Frame) -> Result<()> {
    let ticket = frame.clone();
    draw_window(
        ticket.target.window,
        move |c| {
            if !c.matches_frame(&ticket) {
                return false;
            }
            // Only this exact first-frame submission may open the draw gate.
            c.frame.draw = true;
            true
        },
        None,
    )
}

// A best-effort draw must never sit ahead of the next focus handoff or
// screenshot check. At most one short-lived fence per host, no pixel reads.
fn draw_preview(proof: PublicPresentation) -> bool {
    let until = Instant::now() + Duration::from_millis(180);
    std::thread::Builder::new()
        .name("preview-draw".into())
        .spawn(move || {
            let presented = draw_window(
                proof.window,
                move |c| Instant::now() < until && c.preview_matches(proof),
                Some(until),
            )
            .is_ok();
            let _ = slint::invoke_from_event_loop(move || {
                RT.with(|slot| {
                    let mut runtime = slot.borrow_mut();
                    let Some(rt) = runtime.as_mut() else { return };
                    let c = &mut rt.c;
                    c.frame.preview_drawing = false;
                    if presented && Instant::now() < until && c.preview_matches(proof) {
                        c.frame.watch.as_mut().unwrap().ready = Some(proof);
                        c.link
                            .send(Command::PrivateSurface(Privacy::Sampled(proof)));
                    }
                });
            });
        })
        .is_ok()
}

/// Call on a bounded worker. The predicate runs on the UI thread immediately
/// before drawing. Callers must revalidate their own content on completion.
fn draw_window(
    window: u32,
    current: impl FnOnce(&mut Context) -> bool + Send + 'static,
    until: Option<Instant>,
) -> Result<()> {
    let (conn, _) = x11rb::connect(None)?;
    conn.damage_query_version(1, 1)?.reply()?;
    ensure!(
        conn.get_window_attributes(window)?.reply()?.map_state == MapState::VIEWABLE,
        "unmapped target"
    );
    let damage = conn.generate_id()?;
    conn.damage_create(damage, window, ReportLevel::NON_EMPTY)?
        .check()?;
    conn.damage_subtract(damage, 0u32, 0u32)?.check()?;
    // Creation reports the previous contents. Drain through a round trip
    // before allowing any candidate redraw.
    while conn.poll_for_event()?.is_some() {}
    let (tx, rx) = bounded(1);
    invoke_from_active_event_loop(move |event_loop| {
        let window = RT.with(|slot| {
            let mut runtime = slot.borrow_mut();
            let rt = runtime.as_mut()?;
            if window::window_id(&rt.c.w).ok() != Some(window) || !current(&mut rt.c) {
                return None;
            }
            Some(rt.c.w.clone_strong())
        });
        let Some(w) = window else { return };
        let drawn = w
            .window()
            .dispatch_winit_window_event(event_loop, &WindowEvent::RedrawRequested)
            .is_ok();
        // Leave normal redraws enabled after this submission. Suppressing
        // another requested redraw here could strand winit's pending flag.
        let _ = tx.send(drawn);
    })?;
    ensure!(
        rx.recv_deadline(until.unwrap_or_else(|| Instant::now() + Duration::from_secs(12)))?,
        "draw failed"
    );
    let deadline = until.unwrap_or_else(|| Instant::now() + Duration::from_secs(2));
    loop {
        while let Some(event) = conn.poll_for_event()? {
            if matches!(event, XEvent::DamageNotify(e) if e.damage == damage && e.drawable == window)
            {
                ensure!(
                    conn.get_window_attributes(window)?.reply()?.map_state == MapState::VIEWABLE,
                    "hidden window"
                );
                return Ok(());
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        let mut fd = libc::pollfd {
            fd: conn.stream().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // The worker owns the connection and the pollfd until poll returns.
        ensure!(
            unsafe { libc::poll(&mut fd, 1, remaining.as_millis() as i32) } > 0
                && fd.revents & libc::POLLIN != 0,
            "no drawable update"
        );
    }
}

#[cfg(test)]
mod settings_tests {
    use super::*;

    #[test]
    fn editor_delivery_closes_with_main_input() {
        let mut gate = Gate::default();
        assert!(gate.input_open());
        gate.main = Some(7);
        assert!(!gate.input_open());
    }

    #[test]
    fn handoff_allows_revoking_a_share_but_not_starting_one() {
        let mut gate = Gate {
            target: Some(FrameTarget {
                generation: 2,
                window: 9,
                task: "files".into(),
                sidebar: false,
            }),
            ..Gate::default()
        };
        assert!(gate
            .outgoing(Command::Share(ShareCommand::Files { id: 1, browser: 3 }))
            .is_none());
        assert!(matches!(
            gate.outgoing(Command::Share(ShareCommand::Close { id: 1 })),
            Some(Command::Share(ShareCommand::Close { id: 1 }))
        ));
        assert!(gate.setup.is_empty());
    }

    #[test]
    fn only_the_latest_management_editor_is_registered_once_after_a_matching_frame() {
        let mut gate = Gate {
            target: Some(FrameTarget {
                generation: 2,
                window: 9,
                task: "settings:1".into(),
                sidebar: false,
            }),
            ..Gate::default()
        };
        let register = |revision, token| Command::ManagementEditor {
            task: "settings:1".into(),
            revision,
            field: "bottom.seconds".into(),
            token,
            visible: true,
            top: true,
        };
        let edit = Edit::Field {
            revision: 23,
            key: "bottom.seconds".into(),
            remote: true,
            conflicted: false,
        };
        for token in 1..50 {
            assert!(gate.outgoing(register(22, token)).is_none());
        }
        assert!(gate.outgoing(register(23, 50)).is_none());
        assert!(gate.setup.is_empty());
        assert!(gate.take_management_editor(Some(&edit), 50, Some(23)));
        assert!(!gate.take_management_editor(Some(&edit), 50, Some(23)));
        assert!(gate.outgoing(register(22, 50)).is_none());
        assert!(!gate.take_management_editor(Some(&edit), 50, Some(23)));
        assert!(gate.outgoing(register(23, 50)).is_none());
        assert!(!gate.take_management_editor(Some(&edit), 51, Some(23)));
        assert!(gate.outgoing(register(23, 50)).is_none());
        assert!(gate
            .outgoing(Command::ManagementEditor {
                task: "settings:1".into(),
                revision: 0,
                field: String::new(),
                token: 50,
                visible: false,
                top: false,
            })
            .is_none());
        assert!(!gate.take_management_editor(Some(&edit), 50, Some(23)));
        assert!(gate.outgoing(register(23, 50)).is_none());
        gate.clear_setup();
        assert!(!gate.take_management_editor(Some(&edit), 50, Some(23)));

        // A recycled host can see the same edit key and token in two tasks.
        assert!(gate
            .outgoing(Command::ManagementEditor {
                task: "settings:2".into(),
                revision: 23,
                field: "bottom.seconds".into(),
                token: 50,
                visible: true,
                top: false,
            })
            .is_none());
        assert!(!gate.take_management_editor(Some(&edit), 50, Some(23)));
        let conflicted = Edit::Field {
            revision: 23,
            key: "bottom.seconds".into(),
            remote: true,
            conflicted: true,
        };
        assert!(gate.outgoing(register(23, 50)).is_none());
        assert!(!gate.take_management_editor(Some(&conflicted), 50, Some(23)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_delegated_discovery_and_its_refusal_can_wait_for_commit() {
        let mut gate = Gate {
            target: Some(FrameTarget {
                generation: 7,
                window: 3,
                task: "files".into(),
                sidebar: false,
            }),
            ..Default::default()
        };
        let network = |cmd| Command::Network(Box::new(cmd));
        let discover = |serial, password| {
            network(NetworkCommand::Query {
                browser: 17,
                serial,
                query: NetworkQuery::Discover,
                password,
            })
        };
        assert!(gate.outgoing(discover(1, None)).is_none());
        assert!(gate.setup.is_empty());
        gate.opening_add = Some((17, 3));
        assert!(gate.outgoing(discover(2, Some(String::new()))).is_none());
        assert!(gate.outgoing(Command::Open(Route::Add)).is_none());
        assert!(gate.setup.is_empty());
        assert!(gate.outgoing(discover(3, None)).is_none());
        assert_eq!(gate.setup.len(), 1);
        assert!(gate.outgoing(network(NetworkCommand::Cancel(3))).is_none());
        assert!(gate.setup.is_empty());
        assert!(gate
            .outgoing(network(NetworkCommand::CancelAdd {
                browser: 17,
                request: 3
            }))
            .is_none());
        assert!(matches!(gate.setup.as_slice(), [Command::Network(cmd)]
            if matches!(cmd.as_ref(), NetworkCommand::CancelAdd { browser: 17, request: 3 })));
    }
}
