use super::{
    wire::{Frame, Link, Message},
    Completion, Seal, ACTIVE,
};
use anyhow::{bail, ensure, Result};
use crossbeam_channel::{bounded, select, Sender};
use http_download_engine::{
    self as engine, Cancellation, Checkpoint, Error, Limits, Replay, Request,
};
use std::{
    collections::HashMap,
    mem::{self, size_of},
    os::{fd::FromRawFd, unix::net::UnixStream},
    thread,
};

struct Running {
    cancel: Cancellation,
    ack: Sender<(u64, bool)>,
    handle: thread::JoinHandle<()>,
}

fn execute(
    frame: Frame,
    cancel: &Cancellation,
    reports: &Sender<Frame>,
    approvals: crossbeam_channel::Receiver<(u64, bool)>,
) -> Completion {
    let Message::Start {
        token,
        url,
        replay,
        direct,
        proxy,
        no_proxy,
        max_bytes,
        fallback,
    } = frame.message
    else {
        return Err(Error::InvalidRequest);
    };
    let file = frame.file.ok_or(Error::InvalidTarget)?;
    let mut request = Request::new(url);
    request.replay = if replay {
        Replay::Allowed
    } else {
        Replay::Once
    };
    request.deny_redirects = direct;
    request.max_bytes = max_bytes;
    request.proxy = proxy;
    request.no_proxy = no_proxy;
    let checkpoint = (!frame.data.is_empty())
        .then(|| Checkpoint::decode(&frame.data))
        .transpose()?;
    let resume = if fallback {
        request.require_same_resource(checkpoint.as_ref().ok_or(Error::InvalidCheckpoint)?);
        None
    } else {
        checkpoint.as_ref()
    };
    let outcome = engine::download(
        &request,
        &file,
        resume,
        cancel,
        |progress| {
            if reports.len() < ACTIVE {
                let _ = reports.try_send(Message::Progress { token, progress }.into());
            }
        },
        |cp| {
            let sequence = cp.sequence();
            let frame = Frame {
                message: Message::Save {
                    token,
                    sequence,
                    bytes: cp.bytes(),
                },
                data: cp.encode(),
                file: None,
            };
            reports.send(frame).is_ok() && approvals.recv() == Ok((sequence, true))
        },
    )?;
    // Capture the exact writer's identity while its exclusive lock is held.
    // The parent must be able to reopen and verify it as soon as Done arrives.
    let seal = Seal::capture(&file, outcome.bytes).map_err(|error| {
        error
            .downcast_ref::<std::io::Error>()
            .map_or(Error::InvalidTarget, |e| Error::Io(e.kind()))
    })?;
    drop(file);
    Ok((outcome, Box::new(seal)))
}

fn start(token: u64, frame: Frame, reports: Sender<Frame>) -> Result<Running> {
    let cancel = Cancellation::default();
    let stop = cancel.clone();
    let (ack, approvals) = bounded(1);
    let handle = thread::Builder::new()
        .name("download-file".into())
        .spawn(move || {
            let result = execute(frame, &stop, &reports, approvals);
            let done = match result {
                Ok((outcome, seal)) => Message::Done {
                    token,
                    outcome,
                    seal,
                },
                Err(error) => Message::Failed { token, error },
            };
            let _ = reports.send(done.into());
        })?;
    Ok(Running {
        cancel,
        ack,
        handle,
    })
}

fn parent_channel() -> Result<UnixStream> {
    // SAFETY: the peer credentials are written to a correctly sized struct.
    // fd 0 is the private socket installed by the broker before exec. Only
    // this early entrypoint takes ownership of it, before any stdin access.
    unsafe {
        let mut peer: libc::ucred = mem::zeroed();
        let mut size = size_of::<libc::ucred>() as libc::socklen_t;
        ensure!(
            libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) == 0
                && libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) == 0
                && libc::getsockopt(
                    0,
                    libc::SOL_SOCKET,
                    libc::SO_PEERCRED,
                    (&mut peer as *mut libc::ucred).cast(),
                    &mut size
                ) == 0
                && size as usize == size_of::<libc::ucred>()
                && peer.pid > 1
                && peer.pid == libc::getppid()
                && peer.uid == libc::getuid(),
            "无效的下载通道"
        );
        Ok(UnixStream::from_raw_fd(0))
    }
}

/// Called only by the private child entrypoint, before session initialization.
pub(crate) fn worker() -> Result<()> {
    let mut link = Link::new(parent_channel()?)?;
    // A panic in any job must disconnect the whole process. The broker will
    // reap it and account for every in-flight token before releasing writers.
    std::panic::set_hook(Box::new(|_| std::process::abort()));
    let (reports, outgoing) = bounded::<Frame>(ACTIVE * 3);
    let mut running = HashMap::<u64, Running>::new();
    loop {
        select! {
            recv(link.incoming) -> input => {
                let Ok(frame) = input else { return Ok(()) };
                match frame.message {
                    Message::Start { token, .. } => {
                        ensure!(running.len() < ACTIVE && !running.contains_key(&token));
                        running.insert(token, start(token, frame, reports.clone())?);
                    }
                    Message::Configure { connections, per_origin, bytes_per_second } => {
                        engine::configure(Limits { connections, per_origin, bytes_per_second })?;
                    }
                    Message::Cancel(token) => {
                        if let Some(job) = running.get(&token) { job.cancel.cancel(); }
                    }
                    Message::Ack { token, sequence, accepted } => {
                        if let Some(job) = running.get(&token) {
                            ensure!(job.ack.try_send((sequence, accepted)).is_ok());
                        }
                    }
                    _ => bail!("无效的下载请求"),
                }
            }
            recv(outgoing) -> event => {
                let frame = event?;
                if let Message::Done {token, ..} | Message::Failed {token, ..} = frame.message {
                    let job = running.remove(&token).ok_or(Error::InvalidRequest)?;
                    ensure!(job.handle.join().is_ok());
                }
                frame.send(&mut link.writer)?;
            }
        }
    }
}
