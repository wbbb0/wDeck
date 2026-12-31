use anyhow::{ensure, Context, Result};
use std::{
    os::{
        fd::{BorrowedFd, OwnedFd},
        unix::net::UnixStream,
    },
    sync::mpsc::{sync_channel, SyncSender},
    thread,
};
use wdeck_protocol::{
    receive, send, Command, Event, EventReader, Request, EVENT_LIMIT, REQUEST_LIMIT,
};

pub(crate) struct Link {
    out: SyncSender<Request>,
    incoming: Option<UnixStream>,
    pub generation: u64,
    pub serial: u64,
}
impl Link {
    pub fn open() -> Result<(Self, Event)> {
        ensure!(
            std::env::var("WDECK_PIPE").as_deref() == Ok("stdin"),
            "请从 wdeck-session 启动应用"
        );
        // Session passes one endpoint of a private SOCK_STREAM as standard input.
        let fd: OwnedFd = unsafe { BorrowedFd::borrow_raw(0) }.try_clone_to_owned()?;
        let mut input = UnixStream::from(fd);
        input.peer_addr().context("session channel")?;
        input.set_read_timeout(Some(std::time::Duration::from_secs(8)))?;
        let welcome = receive(&mut input, EVENT_LIMIT)?;
        input.set_read_timeout(None)?;
        let output = input.try_clone()?;
        let (out, rx) = sync_channel::<Request>(96);
        thread::spawn(move || {
            while let Ok(request) = rx.recv() {
                if send(&output, &request, REQUEST_LIMIT).is_err() {
                    break;
                }
            }
            let _ = output.shutdown(std::net::Shutdown::Both);
        });
        Ok((
            Self {
                out,
                incoming: Some(input),
                serial: 0,
                generation: 0,
            },
            welcome,
        ))
    }
    pub fn listen(&mut self) {
        // Slint cannot queue callbacks until a platform and an event loop exist.
        // The session may already have sent library and activation events.
        let Some(input) = self.incoming.take() else {
            return;
        };
        thread::spawn(move || {
            let mut reader = EventReader::new(input);
            let mut previous: Option<std::sync::mpsc::Receiver<()>> = None;
            while let Ok(event) = reader.receive() {
                // Only gate another snapshot. Input edges, activation and
                // heartbeat can follow immediately in the same FIFO.
                let done = if matches!(event, Event::Library { .. } | Event::Applications { .. }) {
                    if previous.take().is_some_and(|wait| wait.recv().is_err()) {
                        return;
                    }
                    let (tx, rx) = sync_channel(1);
                    previous = Some(rx);
                    Some(tx)
                } else {
                    None
                };
                if slint::invoke_from_event_loop(move || {
                    super::dispatch(super::Action::Receive(event));
                    if let Some(done) = done {
                        let _ = done.send(());
                    }
                })
                .is_err()
                {
                    return;
                }
            }
            let _ = slint::quit_event_loop();
        });
    }
    pub fn send(&mut self, command: Command) {
        self.serial += 1;
        if self
            .out
            .try_send(Request {
                generation: self.generation,
                seq: self.serial,
                command,
            })
            .is_err()
        {
            // Loss of a release edge is unsafe. Close the channel and let the
            // supervisor rebuild this client with a fresh input epoch.
            let _ = slint::quit_event_loop();
        }
    }
}
