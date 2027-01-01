use super::{
    wire::{Frame, Link, Message},
    Commit, Completion, Event, Queue, Slot, REPORT_LIMIT,
};
use anyhow::{bail, ensure, Result};
use crossbeam_channel::{after, never, select, Receiver, Sender};
use http_download_engine::{Error, Replay};
use std::{
    io,
    os::{
        fd::OwnedFd,
        unix::{net::UnixStream, process::CommandExt},
    },
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const STOP: Duration = Duration::from_secs(2);
const SAVE: Duration = Duration::from_secs(15);

struct Process {
    child: Child,
    link: Link,
}

impl Process {
    fn start() -> io::Result<Self> {
        let (parent, peer) = UnixStream::pair()?;
        let link = Link::new(parent)?;
        let mut command = Command::new("/proc/self/exe");
        #[cfg(not(test))]
        command.arg("--download-worker");
        #[cfg(test)]
        command.args([
            "--ignored",
            "--exact",
            "downloads::transfer::tests::worker_entry",
            "--test-threads=1",
        ]);
        command
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::from(OwnedFd::from(peer)))
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let pid = std::process::id() as libc::pid_t;
        // SAFETY: only async-signal-safe operations between fork and exec.
        // CLOEXEC also covers descriptors other subsystems might have opened
        // without the flag. The exec error pipe remains usable until exec.
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0
                    || libc::syscall(
                        libc::SYS_close_range,
                        3u32,
                        u32::MAX,
                        libc::CLOSE_RANGE_CLOEXEC,
                    ) != 0
                {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() != pid {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                Ok(())
            });
        }
        let child = command.spawn()?;
        Ok(Self { child, link })
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // In particular, a blocked getaddrinfo can outlive its curl timeout.
        // Never detach a possibly live writer or report loss before wait.
        let _ = self.child.kill();
        loop {
            match self.child.wait() {
                Ok(_) => break,
                Err(e) if e.raw_os_error() == Some(libc::ECHILD) => break,
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }
}

type Shared = Arc<Mutex<Queue>>;

fn finish(slot: Slot, result: Completion, lost: bool) -> Event {
    // Cancellation can race an already sealed reply in the IPC queue.
    let result = if slot.cancelled && lost && result.is_err() {
        Err(Error::Cancelled)
    } else {
        result
    };
    Event::Finished {
        token: slot.token,
        result,
        lost,
    }
}

#[test]
fn late_cancel_preserves_sealed_success() {
    let slot = Slot {
        token: 1,
        job: None,
        cancelled: true,
        stop_by: Some(Instant::now() + STOP),
        commit: None,
    };
    let outcome = super::Outcome {
        bytes: 0,
        workers: 1,
        filename: None,
    };
    let seal = super::Seal::capture(&tempfile::tempfile().unwrap(), 0).unwrap();
    let done = finish(slot, Ok((outcome, Box::new(seal.clone()))), false);
    assert!(matches!(done, Event::Finished {
        token: 1, result: Ok((_, proof)), lost: false
    } if *proof == seal));
}

fn receive(state: &Shared, events: &Sender<Event>, frame: Frame) -> Result<()> {
    let mut queue = state.lock().unwrap();
    let event = match frame.message {
        Message::Progress { token, progress } => {
            let slot = queue.find(token).ok_or(Error::InvalidRequest)?;
            if slot.cancelled || events.len() >= REPORT_LIMIT {
                return Ok(());
            }
            Event::Progress { token, progress }
        }
        Message::Save {
            token,
            sequence,
            bytes,
        } => {
            let slot = queue.find(token).ok_or(Error::InvalidRequest)?;
            ensure!(slot.job.is_none() && slot.commit.is_none() && !frame.data.is_empty());
            slot.commit = Some(Commit {
                sequence,
                deadline: Instant::now() + SAVE,
                accepted: None,
            });
            Event::Checkpoint {
                token,
                sequence,
                bytes,
                data: frame.data,
            }
        }
        Message::Done { token, .. } | Message::Failed { token, .. } => {
            let index = queue
                .slots
                .iter()
                .position(|s| s.token == token && s.job.is_none() && s.commit.is_none())
                .ok_or(Error::InvalidRequest)?;
            let result = match frame.message {
                Message::Done { outcome, seal, .. } => Ok((outcome, seal)),
                Message::Failed { error, .. } => Err(error),
                _ => unreachable!(),
            };
            finish(queue.slots.swap_remove(index), result, false)
        }
        _ => bail!("无效的下载回执"),
    };
    ensure!(events.try_send(event).is_ok());
    Ok(())
}

fn send_next(state: &Shared, events: &Sender<Event>, link: &mut Link) -> Result<bool> {
    let mut queue = state.lock().unwrap();
    ensure!(!queue.closed);
    let now = Instant::now();
    for slot in &queue.slots {
        ensure!(slot.stop_by.is_none_or(|end| now < end));
        ensure!(slot
            .commit
            .as_ref()
            .is_none_or(|commit| now < commit.deadline));
    }
    if let Some(index) = queue
        .slots
        .iter()
        .position(|s| s.cancelled && s.job.is_some())
    {
        let slot = queue.slots.swap_remove(index);
        drop(queue);
        ensure!(events
            .try_send(finish(slot, Err(Error::Cancelled), false))
            .is_ok());
        return Ok(true);
    }
    let frame = if let Some(slot) = queue
        .slots
        .iter_mut()
        .find(|s| s.cancelled && s.stop_by.is_none())
    {
        slot.stop_by = Some(now + STOP);
        Message::Cancel(slot.token).into()
    } else if let Some(slot) = queue
        .slots
        .iter_mut()
        .find(|s| s.commit.as_ref().is_some_and(|c| c.accepted.is_some()))
    {
        let commit = slot.commit.take().unwrap();
        Message::Ack {
            token: slot.token,
            sequence: commit.sequence,
            accepted: commit.accepted.unwrap(),
        }
        .into()
    } else if queue.changed {
        queue.changed = false;
        let limits = queue.limits;
        Message::Configure {
            connections: limits.connections,
            per_origin: limits.per_origin,
            bytes_per_second: limits.bytes_per_second,
        }
        .into()
    } else if let Some(slot) = queue.slots.iter_mut().find(|s| s.job.is_some()) {
        let job = slot.job.take().unwrap();
        Frame {
            message: Message::Start {
                token: slot.token,
                url: job.url,
                replay: job.replay == Replay::Allowed,
                direct: job.direct,
                proxy: job.proxy,
                no_proxy: job.no_proxy,
                max_bytes: job.max_bytes,
                fallback: job.fallback.is_some(),
            },
            file: Some(job.file),
            data: job.resume.or(job.fallback).unwrap_or_default(),
        }
    } else {
        return Ok(false);
    };
    drop(queue);
    frame.send(&mut link.writer)?;
    Ok(true)
}

fn batch(state: &Shared, events: &Sender<Event>, ready: &Receiver<()>) -> Result<()> {
    let mut process = Process::start()?;
    state.lock().unwrap().changed = true;
    loop {
        while send_next(state, events, &mut process.link)? {}
        let deadline = {
            let queue = state.lock().unwrap();
            if queue.slots.is_empty() {
                return Ok(());
            }
            queue
                .slots
                .iter()
                .flat_map(|s| [s.stop_by, s.commit.as_ref().map(|c| c.deadline)])
                .flatten()
                .min()
        };
        let timeout = deadline.map_or_else(never, |t| {
            after(t.saturating_duration_since(Instant::now()))
        });
        select! {
            recv(ready) -> signal => { signal?; }
            recv(process.link.incoming) -> message => receive(state, events, message?)?,
            recv(timeout) -> _ => bail!("下载工作进程未及时退出"),
        }
    }
}

pub(super) fn run(state: Shared, events: Sender<Event>, ready: Receiver<()>) {
    loop {
        {
            let mut queue = state.lock().unwrap();
            if queue.closed {
                return;
            }
            if queue.slots.is_empty() {
                drop(queue);
                if ready.recv().is_err() {
                    return;
                }
                continue;
            }
            queue.running = true;
        }
        let result = batch(&state, &events, &ready);
        // A final receipt may precede Process::drop and waitpid.
        state.lock().unwrap().running = false;
        if result.is_err() {
            // Process has already been reaped. Do not recreate or retry a
            // request whose dispatch or response is uncertain.
            let failed = std::mem::take(&mut state.lock().unwrap().slots);
            for slot in failed {
                if events
                    .try_send(finish(slot, Err(Error::Network), true))
                    .is_err()
                {
                    return;
                }
            }
        }
    }
}
