use crate::{DeviceError, Result};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Read, Write},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{channel, Receiver, TryRecvError},
    thread,
    time::{Duration, Instant},
};

const ADAPTER: &str = include_str!("platform.py");
const MAX_OUTPUT: u64 = 2 * 1024 * 1024;

fn command(program: &'static str, args: &[&str]) -> Command {
    let mut command = Command::new(format!("/usr/bin/{program}"));
    command
        .args(args)
        .env("LC_ALL", "C.UTF-8")
        .env("PATH", "/usr/bin:/usr/sbin")
        .env_remove("LD_PRELOAD")
        .env_remove("LD_AUDIT")
        .env_remove("DBUS_SYSTEM_BUS_ADDRESS")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command
}

pub(crate) fn run(program: &'static str, args: &[&str], timeout: Duration) -> Result<Vec<u8>> {
    run_command(command(program, args), None, timeout)
}

pub(crate) fn backend<T: DeserializeOwned>(request: Value, timeout: Duration) -> Result<T> {
    let output = run_command(
        command("python3", &["-I", "-c", ADAPTER]),
        Some(request),
        timeout,
    )?;
    let mut result: Value =
        serde_json::from_slice(&output).map_err(|_| DeviceError::Unavailable)?;
    if let Some(error) = result.get("error").and_then(Value::as_str) {
        return Err(DeviceError::from_backend(error));
    }
    let value = result.get_mut("ok").ok_or(DeviceError::Unavailable)?.take();
    serde_json::from_value(value).map_err(|_| DeviceError::Unavailable)
}

fn run_command(mut command: Command, request: Option<Value>, timeout: Duration) -> Result<Vec<u8>> {
    if request.is_some() {
        command.stdin(Stdio::piped());
    }
    let mut child = command.spawn().map_err(|_| DeviceError::Unavailable)?;
    if let Some(request) = request {
        let Some(mut input) = child.stdin.take() else {
            terminate(&mut child);
            return Err(DeviceError::Unavailable);
        };
        if write_request(&mut input, request).is_err() {
            terminate(&mut child);
            return Err(DeviceError::Unavailable);
        }
    }
    let Some(stdout) = child.stdout.take() else {
        terminate(&mut child);
        return Err(DeviceError::Unavailable);
    };
    let (sender, receiver) = channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = stdout.take(MAX_OUTPUT + 1).read_to_end(&mut bytes);
        let _ = sender.send(if result.is_ok() && bytes.len() <= MAX_OUTPUT as usize {
            Some(bytes)
        } else {
            None
        });
    });
    let end = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => {
                return receiver
                    .recv_timeout(end.saturating_duration_since(Instant::now()))
                    .ok()
                    .flatten()
                    .ok_or(DeviceError::Unavailable);
            }
            Ok(Some(_)) => return Err(DeviceError::Unavailable),
            Ok(None) if Instant::now() < end => thread::sleep(Duration::from_millis(20)),
            _ => {
                terminate(&mut child);
                return Err(DeviceError::Timeout);
            }
        }
    }
}

fn write_request(input: &mut ChildStdin, request: Value) -> Result<()> {
    let mut bytes = serde_json::to_vec(&request).map_err(|_| DeviceError::Invalid)?;
    if bytes.len() >= 16_383 {
        return Err(DeviceError::Invalid);
    }
    bytes.push(b'\n');
    let result = input.write_all(&bytes);
    bytes.fill(0);
    result.map_err(|_| DeviceError::Unavailable)
}

fn terminate(child: &mut Child) {
    #[cfg(unix)]
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

pub(crate) struct PairProcess {
    child: Child,
    input: Option<ChildStdin>,
    events: Receiver<Value>,
    started: Instant,
}

impl PairProcess {
    pub(crate) fn start(request: Value) -> Result<Self> {
        let mut cmd = command("python3", &["-I", "-c", ADAPTER]);
        let mut child = cmd
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|_| DeviceError::Unavailable)?;
        let (Some(mut input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
            terminate(&mut child);
            return Err(DeviceError::Unavailable);
        };
        if write_request(&mut input, request).is_err() {
            terminate(&mut child);
            return Err(DeviceError::Unavailable);
        }
        let (sender, events) = channel();
        thread::spawn(move || {
            let mut output = BufReader::new(output);
            for _ in 0..128 {
                let mut line = Vec::new();
                let count = (&mut output).take(2049).read_until(b'\n', &mut line);
                if !matches!(count, Ok(1..=2048)) {
                    break;
                }
                let Ok(value) = serde_json::from_slice(&line) else {
                    break;
                };
                if sender.send(value).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            input: Some(input),
            events,
            started: Instant::now(),
        })
    }

    pub(crate) fn send(&mut self, request: Value) -> Result<()> {
        write_request(self.input.as_mut().ok_or(DeviceError::Changed)?, request)
    }

    pub(crate) fn event(&mut self) -> Result<Option<Value>> {
        match self.events.try_recv() {
            Ok(value) => Ok(Some(value)),
            Err(TryRecvError::Empty) if self.started.elapsed() < Duration::from_secs(65) => {
                Ok(None)
            }
            Err(TryRecvError::Empty) => Err(DeviceError::Timeout),
            Err(TryRecvError::Disconnected) => Err(DeviceError::Unavailable),
        }
    }
}

impl Drop for PairProcess {
    fn drop(&mut self) {
        self.input.take();
        for _ in 0..10 {
            if self.child.try_wait().is_ok_and(|status| status.is_some()) {
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        terminate(&mut self.child);
    }
}
