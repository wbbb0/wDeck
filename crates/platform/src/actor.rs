use crate::{
    shortcuts::{Shortcuts, SidebarClock},
    x11::{Display, ExpectedFocus, FocusSignature, Hover, WindowChange},
    Command, Event, Platform, WindowChanges,
};
use std::{
    collections::BTreeSet,
    io::{self, Read, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    sync::mpsc::{self, Sender},
    thread,
    time::{Duration, Instant},
};
use x11rb::{connection::SequenceNumber, protocol::Event as XEvent};

const FOCUS_TIMEOUT: Duration = Duration::from_millis(1400);
const COMMAND_BATCH: usize = 16;
pub(super) const X11_EVENT_BATCH: usize = 64;

struct Pending {
    generation: u64,
    expected: ExpectedFocus,
    deadline: Instant,
}

struct Verification {
    generation: u64,
    fence: SequenceNumber,
    deadline: Instant,
}

impl Verification {
    // A busy display may never drain. Events whose sequence reached our
    // round trip already follow every map that preceded verification.
    fn waiting(&self, full: bool, last: SequenceNumber, now: Instant) -> bool {
        full && last < self.fence && now < self.deadline
    }
}

pub(crate) fn spawn(display: Option<String>, control: crate::FocusControl) -> io::Result<Platform> {
    let mut display = Display::connect(display.as_deref()).map_err(io::Error::other)?;
    display.focus_control = control;
    let (mut wake_read, mut wake_write) = UnixStream::pair()?;
    wake_read.set_nonblocking(true)?;
    wake_write.set_nonblocking(true)?;
    let (commands, command_rx) = mpsc::channel();
    let (bridge_tx, bridge_rx) = mpsc::channel();
    let (event_tx, events) = mpsc::channel();
    let _bridge = thread::Builder::new()
        .name("wdeck-platform-wake".into())
        .spawn(move || {
            for command in command_rx {
                let stop = command == Command::Shutdown;
                if bridge_tx.send(command).is_err() {
                    break;
                }
                match wake_write.write(&[1]) {
                    Ok(_) => (),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => (),
                    Err(_) => break,
                }
                if stop {
                    break;
                }
            }
        })?;
    let thread = thread::Builder::new()
        .name("wdeck-platform-x11".into())
        .spawn(move || {
            let mut actor = Actor {
                display,
                events: event_tx,
                shortcuts: Shortcuts::default(),
                sidebar_clock: SidebarClock::default(),
                generation: 0,
                pending: None,
                confirmed: None,
                follow_menus: false,
                hover: Hover::default(),
                last_focus: FocusSignature::default(),
                scan_requested: false,
                verify_requested: None,
            };
            actor.register_shortcuts();
            actor.scan(None);
            actor.observe_focus(false, None, &mut None, None);
            loop {
                let mut handled = 0;
                for command in bridge_rx.try_iter().take(COMMAND_BATCH) {
                    if command == Command::Shutdown {
                        return;
                    }
                    actor.command(command);
                    handled += 1;
                }
                let more_x11 = match actor.receive_x11() {
                    Ok(more) => more,
                    Err(error) => {
                        actor.report(Event::Error(error));
                        actor.report(Event::ExternalFocus { window: None });
                        return;
                    }
                };
                if more_x11 || handled == COMMAND_BATCH {
                    continue;
                }
                let timeout = actor
                    .pending
                    .as_ref()
                    .map(|pending| pending.deadline)
                    .into_iter()
                    .chain(actor.hover.deadline())
                    .min()
                    .map(|deadline| deadline.saturating_duration_since(Instant::now()));
                let ready = wait(actor.display.fd(), wake_read.as_raw_fd(), timeout);
                match ready {
                    Ok((readable, closed)) => {
                        if readable {
                            let mut buffer = [0; 1024];
                            match wake_read.read(&mut buffer) {
                                Ok(0) => return,
                                Ok(_) => (),
                                Err(error) if error.kind() == io::ErrorKind::WouldBlock => (),
                                Err(_) => return,
                            }
                        }
                        if closed {
                            if let Ok(Command::Shutdown) = bridge_rx.try_recv() {
                                return;
                            }
                            // Treat a disconnected command channel as a request to exit.
                            return;
                        }
                    }
                    Err(error) => {
                        actor.report(Event::Error(format!("listen on X11 display: {error}")));
                        actor.report(Event::ExternalFocus { window: None });
                        return;
                    }
                }
            }
        })?;
    Ok(Platform {
        commands,
        events,
        thread,
    })
}

struct Actor {
    display: Display,
    events: Sender<Event>,
    shortcuts: Shortcuts,
    sidebar_clock: SidebarClock,
    generation: u64,
    pending: Option<Pending>,
    confirmed: Option<(u64, ExpectedFocus)>,
    follow_menus: bool,
    hover: Hover,
    last_focus: FocusSignature,
    scan_requested: bool,
    verify_requested: Option<Verification>,
}

impl Actor {
    fn report(&self, event: Event) {
        let _ = self.events.send(event);
    }

    fn register_shortcuts(&mut self) {
        for error in self
            .shortcuts
            .install(&self.display.connection, self.display.root)
        {
            self.report(Event::Error(error));
        }
    }

    fn inventory(
        &self,
        windows: Vec<crate::WindowInfo>,
        request: Option<crate::Activation>,
        changes: Option<WindowChanges>,
    ) {
        self.report(match (changes, request) {
            (Some(changes), request) => Event::WindowChanges {
                changes,
                request,
                windows,
            },
            (None, Some(request)) => Event::ActivationRequested { request, windows },
            (None, None) => Event::Windows(windows),
        });
    }

    fn scan(&mut self, changes: Option<WindowChanges>) {
        match self.display.scan() {
            Ok(Some(windows)) => self.inventory(windows, None, changes),
            Ok(None) => (),
            Err(message) => self.report(Event::Error(message)),
        }
    }

    fn command(&mut self, command: Command) {
        let (generation, request) = match command {
            Command::Focus {
                generation,
                window,
                app_id,
            } if generation > self.generation => (generation, self.display.focus(window, app_id)),
            Command::Layer {
                generation,
                window,
                base,
                app_id,
                mode,
            } if generation > self.generation => {
                (generation, self.display.layer(window, base, app_id, mode))
            }
            Command::BannerInput { window, ticket } => {
                if let Err(message) = self.display.banner_input(window, ticket) {
                    self.report(Event::Error(message));
                }
                return;
            }
            Command::Close {
                window,
                lifetime,
                pid,
                start_time,
            } => {
                if let Err(message) = self.display.close(window, lifetime, pid, start_time) {
                    self.report(Event::Error(message));
                }
                return;
            }
            Command::CheckedClose {
                generation,
                window,
                lifetime,
                pid,
                start_time,
                request,
            } => {
                let sent = self.generation == generation
                    && self
                        .display
                        .close_checked(window, lifetime, pid, start_time, || request.check())
                        .is_ok();
                request.complete(sent);
                if !sent {
                    self.report(Event::CloseRejected(request));
                }
                return;
            }
            Command::FollowMenus { generation }
                if self.confirmed.is_some_and(|(g, _)| g == generation) =>
            {
                self.follow_menus = true;
                return;
            }
            Command::VerifyFocus { generation } => {
                // Fence all earlier maps and property changes. Their events
                // must update the inventory before output can be committed.
                let fence = if self.display.focus_control == crate::FocusControl::SessionOwner {
                    match self.display.inventory_fence() {
                        Ok(sequence) => sequence,
                        Err(message) => {
                            self.report(Event::Failed {
                                generation,
                                message,
                            });
                            return;
                        }
                    }
                } else {
                    0
                };
                self.verify_requested = Some(Verification {
                    generation,
                    fence,
                    deadline: Instant::now() + FOCUS_TIMEOUT,
                });
                return;
            }
            Command::Scan => {
                self.display.force_scan();
                self.scan_requested = true;
                return;
            }
            _ => return,
        };
        self.generation = generation;
        self.hover = Hover::default();
        self.follow_menus = self.follow_menus
            && self
                .confirmed
                .is_some_and(|(_, old)| matches!(&request, Ok(next) if old.same_client(next)));
        self.confirmed = None;
        if let Some(old) = self.pending.take() {
            self.report(Event::Failed {
                generation: old.generation,
                message: "focus request superseded".into(),
            });
        }
        match request {
            Ok(expected) => {
                self.pending = Some(Pending {
                    generation,
                    expected,
                    deadline: Instant::now() + FOCUS_TIMEOUT,
                })
            }
            Err(message) => self.report(Event::Failed {
                generation,
                message,
            }),
        }
        self.observe_focus(false, None, &mut None, None);
    }

    fn verify_focus(&mut self, generation: u64) {
        let Some((_, expected)) = self.confirmed.filter(|(current, _)| *current == generation)
        else {
            self.report(Event::Failed {
                generation,
                message: "focus confirmation no longer current".into(),
            });
            return;
        };
        let windows = self.display.focus_windows(expected);
        self.observe_focus(false, None, &mut None, None);
        match windows {
            Ok(windows)
                if self
                    .confirmed
                    .is_some_and(|(current, _)| current == generation) =>
            {
                self.report(Event::FocusVerified {
                    generation,
                    windows,
                });
            }
            Ok(_) => self.report(Event::Failed {
                generation,
                message: "focus changed before output verification".into(),
            }),
            Err(message) => self.report(Event::Failed {
                generation,
                message,
            }),
        }
    }

    fn receive_x11(&mut self) -> Result<bool, String> {
        let mut scan = std::mem::take(&mut self.scan_requested);
        let mut titles = BTreeSet::new();
        let mut inspect_focus = scan;
        let mut activation = None;
        let mut changes = WindowChanges {
            generation: self.generation,
            ..Default::default()
        };
        let mut keyboard_mapping = false;
        let mut shortcuts = Vec::new();
        let mut full_batch = true;
        let mut last_sequence = 0;
        let mut sampled = None;
        let mut focus_fenced = false;
        // If an activation straddles the batch boundary, allow at most one
        // more batch to observe a following unmap, destroy or reparent.
        for index in 0..2 * X11_EVENT_BATCH {
            if index == X11_EVENT_BATCH && activation.is_none() {
                break;
            }
            let mut event = self.display.next_event()?;
            if event.is_none() && !focus_fenced && (inspect_focus || activation.is_some()) {
                // The focus reply can read earlier X events off the socket. Include
                // them in this bounded batch before publishing a fallback or an
                // activation whose window may already have been retired.
                focus_fenced = true;
                let focus = self.observed_focus();
                event = self.display.next_event()?;
                // A new focus edge can itself postdate the reply. Reuse the
                // sample only when the reply left no events to process.
                if event.is_none() {
                    sampled = Some(focus);
                }
            }
            let Some((event, sequence)) = event else {
                full_batch = false;
                break;
            };
            last_sequence = sequence;
            // Collapse inventory churn, never a window lifetime boundary.
            let retired = Display::retirement(&event);
            if let Some(window) = retired {
                self.display.retire(window);
            }
            if activation.is_some() && retired == activation {
                activation = None;
            }
            // StructureNotify also arrives on each selected child. Only the
            // server's root SubstructureNotify is an ordered lifetime edge.
            if self.generation != 0
                && self.display.focus_control == crate::FocusControl::SessionOwner
            {
                let root = self.display.root;
                match &event {
                    XEvent::MapNotify(e)
                        if e.event == root
                            && e.response_type & 0x80 == 0
                            && !e.override_redirect =>
                    {
                        changes.mapped.push(e.window)
                    }
                    XEvent::UnmapNotify(e) if e.event == root && e.response_type & 0x80 == 0 => {
                        self.display.retire_display_id(e.window);
                        changes.retire(e.window)
                    }
                    XEvent::DestroyNotify(e) if e.event == root && e.response_type & 0x80 == 0 => {
                        changes.retire(e.window)
                    }
                    XEvent::ReparentNotify(e) if e.event == root && e.response_type & 0x80 == 0 => {
                        self.display.retire_display_id(e.window);
                        changes.retire(e.window)
                    }
                    _ => (),
                }
            }
            match &event {
                // A pinned Gamescope base can take focus back before the end
                // of this batch. Keep the last explicit client request separate
                // from the actual keyboard focus and refresh its identity first.
                XEvent::ClientMessage(event) if self.display.client_activation(event) => {
                    changes.before_request = changes.mapped.len();
                    activation =
                        (self.generation != 0 && self.pending.is_none()).then_some(event.window);
                }
                XEvent::FocusIn(_) | XEvent::FocusOut(_) => inspect_focus = true,
                XEvent::DestroyNotify(event) => {
                    self.display.forget(event.window);
                    scan = true;
                    inspect_focus = true;
                }
                XEvent::CreateNotify(_) => scan = true,
                XEvent::MapNotify(_) | XEvent::UnmapNotify(_) | XEvent::ReparentNotify(_) => {
                    scan = true;
                    inspect_focus = true;
                }
                XEvent::PropertyNotify(event) => {
                    if let Some(press) = self.sidebar_clock.finish(event) {
                        shortcuts.push(Event::Sidebar(press));
                        continue;
                    }
                    if let Some((_, expected)) = self.confirmed.filter(|_| self.follow_menus) {
                        self.display
                            .cursor_feedback(event, expected, &mut self.hover);
                    }
                    let (change, affects_focus) =
                        self.display
                            .property_interest(event.window, event.atom, event.state);
                    match change {
                        WindowChange::Inventory => {
                            scan = true;
                            inspect_focus |= self.follow_menus;
                        }
                        WindowChange::Title => {
                            titles.insert(event.window);
                        }
                        WindowChange::None => (),
                    }
                    inspect_focus |= affects_focus;
                }
                XEvent::MappingNotify(_) => keyboard_mapping = true,
                XEvent::Error(error) => {
                    self.report(Event::Error(format!("X11 event error: {error:?}")))
                }
                _ => (),
            }
            if let Some(shortcut) = self.shortcuts.event(&event) {
                if shortcut == crate::Shortcut::Quick {
                    if let XEvent::KeyPress(edge) = &event {
                        if edge.response_type & 0x80 != 0 {
                            continue;
                        }
                        if let Err(error) = self.sidebar_clock.start(
                            &self.display.connection,
                            self.display.root,
                            self.generation,
                            edge.time,
                        ) {
                            self.report(Event::Error(error));
                        }
                    }
                } else {
                    shortcuts.push(Event::Shortcut(shortcut));
                }
            }
        }
        // A still full queue cannot vouch for the target's lifetime. Drop
        // the hint instead of carrying it across command turns.
        if full_batch {
            activation = None;
        }
        inspect_focus |= activation.is_some()
            || self
                .pending
                .as_ref()
                .is_some_and(|pending| !shortcuts.is_empty() || Instant::now() >= pending.deadline);
        // A real user switch in this batch owns the original input epoch,
        // even if X focus moved before we can report its shortcut.
        if !shortcuts.is_empty() {
            activation = None;
            if !changes.mapped.is_empty()
                && shortcuts.iter().any(|e| matches!(e, Event::Sidebar(_)))
            {
                // A completed press already carries its generation and time
                // proof. Preserve shortcut order before ExternalFocus can
                // revoke that generation. Session still checks both proofs.
                for shortcut in shortcuts.drain(..) {
                    self.report(shortcut);
                }
            }
            changes.mapped.clear();
        }
        let mut changes =
            (!changes.mapped.is_empty() || !changes.retired.is_empty()).then_some(changes);
        if changes.is_some() {
            self.display.force_scan();
        }
        if inspect_focus {
            scan = self.observe_focus(scan, activation, &mut changes, sampled);
        }
        for shortcut in shortcuts {
            self.report(shortcut);
        }
        if keyboard_mapping {
            self.register_shortcuts();
        }
        let renamed = !titles.is_empty();
        if scan || (renamed && full_batch) {
            self.scan(changes);
        } else if renamed {
            match self.display.refresh_titles(titles) {
                Ok(Some(windows)) => self.report(Event::Windows(windows)),
                Ok(None) => (),
                Err(_) => self.scan(None),
            }
        }
        let now = Instant::now();
        let verify = self
            .verify_requested
            .take_if(|v| !v.waiting(full_batch, last_sequence, now));
        if let Some(request) = &verify {
            if now >= request.deadline {
                self.report(Event::Failed {
                    generation: request.generation,
                    message: "X11 inventory verification timed out".into(),
                });
            } else {
                self.verify_focus(request.generation);
            }
        }
        if self.hover.deadline().is_some_and(|at| at <= Instant::now()) {
            let hover = std::mem::take(&mut self.hover);
            if let Some((_, expected)) = self.confirmed.filter(|_| self.follow_menus) {
                self.display.finish_hover(expected, hover);
            }
            return Ok(true);
        }
        // Round trips can move new X11 events into x11rb's user-space queue.
        // Give commands another turn and inspect that queue before polling the fd.
        Ok(full_batch || inspect_focus || keyboard_mapping || scan || renamed || verify.is_some())
    }

    fn observed_focus(&mut self) -> FocusSignature {
        match self.display.focus_signature() {
            Ok(mut actual) => {
                // Keep the base confirmation while the same application owns
                // an interactive native menu. The X server retains real focus.
                if let Some((_, expected)) = self.confirmed.filter(|_| self.follow_menus) {
                    if actual.keyboard != Some(expected.keyboard)
                        && self.display.in_menu(actual, expected)
                    {
                        actual.keyboard = Some(expected.keyboard);
                    }
                }
                actual
            }
            Err(message) => {
                if let Some(pending) = self.pending.take() {
                    self.report(Event::Failed {
                        generation: pending.generation,
                        message,
                    });
                } else {
                    self.report(Event::Error(message));
                }
                FocusSignature::default()
            }
        }
    }

    fn observe_focus(
        &mut self,
        mut scan: bool,
        activation: Option<u32>,
        changes: &mut Option<WindowChanges>,
        sampled: Option<FocusSignature>,
    ) -> bool {
        let mut actual = sampled.unwrap_or_else(|| self.observed_focus());
        if let Some(pending) = &self.pending {
            if self.display.matches_focus(actual, pending.expected) {
                let pending = self.pending.take().expect("active focus request");
                self.last_focus = actual;
                self.confirmed = Some((pending.generation, pending.expected));
                self.report(Event::Focused {
                    generation: pending.generation,
                    window: pending.expected.keyboard,
                });
                return scan;
            }
            if Instant::now() >= pending.deadline {
                let pending = self.pending.take().expect("active focus request");
                self.report(Event::Failed {
                    generation: pending.generation,
                    message: format!(
                        "focus was not confirmed for window {}",
                        pending.expected.keyboard
                    ),
                });
            } else if !pending.expected.visibility_only {
                return scan;
            }
        }
        let request =
            activation.and_then(|window| self.display.activation(actual, self.generation, window));
        if self.last_focus != actual || request.is_some() {
            // When a newly mapped child has become the focus, the catalog must
            // identify it before the session attempts to recover its owner.
            self.display.force_scan();
            let windows = self.display.scan();
            scan = false;
            actual = self.observed_focus();
            match windows {
                Ok(Some(windows)) => {
                    let request = request.filter(|r| {
                        windows.iter().any(|w| w.window == r.window && w.mapped)
                            && self.display.activation(actual, r.generation, r.window) == Some(*r)
                    });
                    self.inventory(windows, request, changes.take());
                }
                Ok(None) => (),
                Err(message) => self.report(Event::Error(message)),
            }
        }
        if self.last_focus != actual {
            self.last_focus = actual;
            self.hover = Hover::default();
            self.confirmed = None;
            self.report(Event::ExternalFocus {
                window: actual.keyboard,
            });
        }
        scan
    }
}

impl WindowChanges {
    fn retire(&mut self, window: u32) {
        if let Some(index) = self.mapped.iter().position(|w| *w == window) {
            self.mapped.remove(index);
            if index < self.before_request {
                self.before_request -= 1;
            }
        }
        self.retired.push(window);
    }
}

fn wait(x11: i32, wake: i32, timeout: Option<Duration>) -> io::Result<(bool, bool)> {
    let mut fds = [
        libc::pollfd {
            fd: x11,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: wake,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let timeout = timeout.map_or(-1, |timeout| {
        timeout.as_millis().max(1).min(i32::MAX as u128) as i32
    });
    // The descriptors are borrowed from the living connection and wake stream.
    let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout) };
    if ready < 0 {
        let error = io::Error::last_os_error();
        return if error.kind() == io::ErrorKind::Interrupted {
            Ok((false, false))
        } else {
            Err(error)
        };
    }
    if fds[0].revents & (libc::POLLERR | libc::POLLNVAL | libc::POLLHUP) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "X11 display disconnected",
        ));
    }
    Ok((
        fds[1].revents & libc::POLLIN != 0,
        fds[1].revents & (libc::POLLERR | libc::POLLNVAL | libc::POLLHUP) != 0,
    ))
}

#[test]
fn verification_only_waits_for_events_before_the_fence() {
    let now = Instant::now();
    let request = Verification {
        generation: 1,
        fence: 70_000,
        deadline: now + FOCUS_TIMEOUT,
    };
    assert!(request.waiting(true, 69_999, now));
    assert!(!request.waiting(true, 70_000, now));
    assert!(!request.waiting(false, 69_999, now));
    assert!(!request.waiting(true, 69_999, request.deadline));
    assert!(!Verification {
        fence: 0,
        ..request
    }
    .waiting(true, 0, now));
}
