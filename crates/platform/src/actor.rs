use crate::{
    shortcuts::Shortcuts,
    x11::{Display, ExpectedFocus, FocusSignature},
    Command, Event, Platform,
};
use std::{
    io::{self, Read, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    sync::mpsc::{self, Sender},
    thread,
    time::{Duration, Instant},
};
use x11rb::{connection::Connection, protocol::Event as XEvent};

const FOCUS_TIMEOUT: Duration = Duration::from_millis(1400);

struct Pending {
    generation: u64,
    expected: ExpectedFocus,
    deadline: Instant,
}

pub(crate) fn spawn(display: Option<String>) -> io::Result<Platform> {
    let display = Display::connect(display.as_deref()).map_err(io::Error::other)?;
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
                generation: 0,
                pending: None,
                last_focus: FocusSignature::default(),
            };
            actor.register_shortcuts();
            actor.scan();
            actor.observe_focus(true);
            loop {
                let mut handled = 0;
                for command in bridge_rx.try_iter().take(128) {
                    if command == Command::Shutdown {
                        return;
                    }
                    actor.command(command);
                    handled += 1;
                }
                if let Some(pending) = &actor.pending {
                    if Instant::now() >= pending.deadline {
                        actor.observe_focus(true);
                    }
                }
                if let Err(error) = actor.receive_x11() {
                    actor.report(Event::Error(error));
                    actor.report(Event::ExternalFocus { window: None });
                    return;
                }
                if handled == 128 {
                    continue;
                }
                let timeout = actor
                    .pending
                    .as_ref()
                    .map(|pending| pending.deadline.saturating_duration_since(Instant::now()));
                let ready = wait(actor.display.fd(), wake_read.as_raw_fd(), timeout);
                match ready {
                    Ok((readable, closed)) => {
                        if readable {
                            let mut buffer = [0; 1024];
                            loop {
                                match wake_read.read(&mut buffer) {
                                    Ok(0) => break,
                                    Ok(_) => (),
                                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                                        break
                                    }
                                    Err(_) => return,
                                }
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
    generation: u64,
    pending: Option<Pending>,
    last_focus: FocusSignature,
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

    fn scan(&mut self) {
        match self.display.scan() {
            Ok(Some(windows)) => self.report(Event::Windows(windows)),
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
            Command::Close { window, pid } => {
                if let Err(message) = self.display.close(window, pid) {
                    self.report(Event::Error(message));
                }
                return;
            }
            Command::Scan => {
                self.display.force_scan();
                self.scan();
                self.observe_focus(true);
                return;
            }
            _ => return,
        };
        self.generation = generation;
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
        self.observe_focus(true);
    }

    fn receive_x11(&mut self) -> Result<(), String> {
        loop {
            let mut inspect_focus = false;
            let mut scan = false;
            while let Some(event) = self
                .display
                .connection
                .poll_for_event()
                .map_err(|error| error.to_string())?
            {
                match &event {
                    XEvent::FocusIn(_) | XEvent::FocusOut(_) => inspect_focus = true,
                    XEvent::DestroyNotify(event) => {
                        self.display.forget(event.window);
                        scan = true;
                        inspect_focus = true;
                    }
                    XEvent::CreateNotify(_)
                    | XEvent::MapNotify(_)
                    | XEvent::UnmapNotify(_)
                    | XEvent::ReparentNotify(_) => {
                        scan = true;
                        inspect_focus = true;
                    }
                    XEvent::PropertyNotify(event) => {
                        let (affects_windows, affects_focus) =
                            self.display.property_interest(event.window, event.atom);
                        scan |= affects_windows;
                        inspect_focus |= affects_focus;
                    }
                    XEvent::MappingNotify(_) => self.register_shortcuts(),
                    XEvent::Error(error) => {
                        self.report(Event::Error(format!("X11 event error: {error:?}")))
                    }
                    _ => (),
                }
                if let Some(shortcut) = self.shortcuts.event(&event) {
                    self.report(Event::Shortcut(shortcut));
                }
            }
            if !scan && !inspect_focus {
                return Ok(());
            }
            if scan {
                self.scan();
            }
            if inspect_focus {
                self.observe_focus(true);
            }
            // Synchronous queries may have read more events into x11rb's internal queue.
            // Drain those before waiting on the socket descriptor again.
        }
    }

    fn observe_focus(&mut self, allow_external: bool) {
        let actual = match self.display.focus_signature() {
            Ok(window) => window,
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
        };
        if let Some(pending) = &self.pending {
            if self.display.matches_focus(actual, pending.expected) {
                let pending = self.pending.take().expect("active focus request");
                self.last_focus = actual;
                self.report(Event::Focused {
                    generation: pending.generation,
                    window: pending.expected.keyboard,
                });
                return;
            }
            if Instant::now() < pending.deadline {
                return;
            }
            let pending = self.pending.take().expect("active focus request");
            self.report(Event::Failed {
                generation: pending.generation,
                message: format!(
                    "focus was not confirmed for window {}",
                    pending.expected.keyboard
                ),
            });
        }
        if allow_external && self.last_focus != actual {
            self.last_focus = actual;
            self.report(Event::ExternalFocus {
                window: actual.keyboard,
            });
        }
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
