use crate::{DeviceError, Result};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Read, Write},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        mpsc::{channel, Receiver, TryRecvError},
        Arc, Mutex,
    },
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

/// Revoking the view closes the agent's control pipe immediately, independently
/// of the device worker and any other command it is servicing.
#[derive(Clone, Default)]
pub struct PairingScope {
    state: Arc<Mutex<PairingScopeState>>,
}

#[derive(Default)]
struct PairingScopeState {
    revoked: bool,
    input: Option<(u64, ChildStdin)>,
}

impl PairingScope {
    pub fn revoke(&self) {
        let mut state = self.state.lock().unwrap();
        state.revoked = true;
        state.input.take();
    }

    pub(crate) fn revoked(&self) -> bool {
        self.state.lock().unwrap().revoked
    }

    fn begin(&self, id: u64, mut input: ChildStdin, request: Value) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        if state.revoked {
            return Err(DeviceError::Changed);
        }
        if state.input.is_some() {
            return Err(DeviceError::Busy);
        }
        write_request(&mut input, request)?;
        state.input = Some((id, input));
        Ok(())
    }

    fn send(&self, id: u64, request: Value) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        match state.input.as_mut() {
            Some((current, input)) if *current == id => write_request(input, request),
            _ => Err(DeviceError::Changed),
        }
    }

    fn close_request(&self, id: u64) {
        let mut state = self.state.lock().unwrap();
        if state
            .input
            .as_ref()
            .is_some_and(|(current, _)| *current == id)
        {
            state.input.take();
        }
    }
}

pub(crate) struct PairProcess {
    child: Option<Child>,
    scope: PairingScope,
    id: u64,
    events: Receiver<Value>,
    started: Instant,
}

impl PairProcess {
    pub(crate) fn start(id: u64, scope: PairingScope, request: Value) -> Result<Self> {
        if scope.revoked() {
            return Err(DeviceError::Changed);
        }
        let mut cmd = command("python3", &["-I", "-c", ADAPTER]);
        let mut child = cmd
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|_| DeviceError::Unavailable)?;
        let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
            terminate(&mut child);
            return Err(DeviceError::Unavailable);
        };
        if let Err(error) = scope.begin(id, input, request) {
            terminate(&mut child);
            return Err(error);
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
            child: Some(child),
            scope,
            id,
            events,
            started: Instant::now(),
        })
    }

    pub(crate) fn send(&self, request: Value) -> Result<()> {
        self.scope.send(self.id, request)
    }

    pub(crate) fn event(&self) -> Result<Option<Value>> {
        if self.scope.revoked() {
            return Err(DeviceError::Rejected);
        }
        if self.started.elapsed() >= Duration::from_secs(65) {
            return Err(DeviceError::Timeout);
        }
        match self.events.try_recv() {
            Ok(value) => Ok(Some(value)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(DeviceError::Unavailable),
        }
    }

    #[cfg(test)]
    pub(crate) fn fixture(scope: PairingScope, events: Receiver<Value>) -> Self {
        Self {
            child: None,
            scope,
            id: 1,
            events,
            started: Instant::now(),
        }
    }
}

impl Drop for PairProcess {
    fn drop(&mut self) {
        self.scope.close_request(self.id);
        if let Some(mut child) = self.child.take() {
            thread::spawn(move || {
                let end = Instant::now() + Duration::from_secs(7);
                while Instant::now() < end {
                    match child.try_wait() {
                        Ok(Some(_)) => return,
                        Ok(None) => thread::sleep(Duration::from_millis(50)),
                        Err(_) => break,
                    }
                }
                terminate(&mut child);
            });
        }
    }
}
