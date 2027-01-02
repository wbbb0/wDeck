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

pub(crate) fn command(program: &'static str, args: &[&str]) -> Command {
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

pub(crate) fn ally_platform() -> bool {
    cfg!(target_arch = "x86_64")
        && std::env::var_os("WDECK_PLATFORM").is_some_and(|value| value == "gamescope-x86_64")
}

pub(crate) fn managed_ally() -> bool {
    ally_platform() && std::env::var_os("WDECK_MANAGED").is_some_and(|value| value == "1")
}

fn ally_helper() -> Result<std::path::PathBuf> {
    let configured = std::env::var_os("WDECK_RELEASE_DIR").ok_or(DeviceError::Inactive)?;
    let executable = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .map_err(|_| DeviceError::Inactive)?;
    let bin = executable.parent().ok_or(DeviceError::Inactive)?;
    let release = bin.parent().ok_or(DeviceError::Inactive)?;
    if bin.file_name().is_none_or(|name| name != "bin")
        || executable
            .file_name()
            .is_none_or(|name| name != "wdeck-session")
        || release != std::path::Path::new(&configured)
    {
        return Err(DeviceError::Inactive);
    }
    let helper = release.join("platform/armada/ally.py");
    if helper.canonicalize().as_ref().ok() != Some(&helper) || !helper.is_file() {
        return Err(DeviceError::Unavailable);
    }
    Ok(helper)
}

fn backend_command() -> Command {
    platform_command(ADAPTER)
}

pub(crate) fn platform_command(adapter: &str) -> Command {
    let mut cmd = command("python3", &["-I", "-B", "-c", adapter]);
    cmd.env_remove("WDECK_DEVICE_ALLY")
        .env_remove("WDECK_DEVICE_ALLY_HELPER");
    if ally_platform() {
        let managed = managed_ally();
        cmd.env(
            "WDECK_DEVICE_ALLY",
            if managed { "managed" } else { "blocked" },
        );
        if managed {
            if let Ok(helper) = ally_helper() {
                cmd.env("WDECK_DEVICE_ALLY_HELPER", helper);
            }
        }
    }
    cmd
}

#[derive(Default)]
pub(crate) struct WritePermit {
    expires_at_ms: Option<u64>,
}

impl WritePermit {
    pub(crate) fn consume(self) -> Result<()> {
        if let Some(expires_at_ms) = self.expires_at_ms {
            if boottime_ms()? >= expires_at_ms {
                return Err(DeviceError::Timeout);
            }
        }
        Ok(())
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn expired() -> Self {
        Self {
            expires_at_ms: Some(0),
        }
    }
}

#[cfg(target_os = "linux")]
fn boottime_ms() -> Result<u64> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // CLOCK_BOOTTIME shares the adapter's clock domain and includes suspend.
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut time) } != 0 {
        return Err(DeviceError::Inactive);
    }
    let seconds = u64::try_from(time.tv_sec).map_err(|_| DeviceError::Inactive)?;
    let nanos = u64::try_from(time.tv_nsec).map_err(|_| DeviceError::Inactive)?;
    Ok(seconds
        .saturating_mul(1000)
        .saturating_add(nanos / 1_000_000))
}

#[cfg(not(target_os = "linux"))]
fn boottime_ms() -> Result<u64> {
    Err(DeviceError::Inactive)
}

pub(crate) fn audio_write_permit() -> Result<WritePermit> {
    if !ally_platform() {
        return Ok(WritePermit::default());
    }
    let session = std::env::var("WDECK_SESSION_ID").map_err(|_| DeviceError::Inactive)?;
    session_write_permit(&session)
}

pub(crate) fn session_write_permit(session: &str) -> Result<WritePermit> {
    if ally_platform()
        && (!managed_ally() || std::env::var("WDECK_SESSION_ID").as_deref() != Ok(session))
    {
        return Err(DeviceError::Inactive);
    }
    let proof: Value = backend(
        serde_json::json!({"op":"session","session":session}),
        Duration::from_secs(5),
    )?;
    if !ally_platform() {
        return Ok(WritePermit::default());
    }
    let expires_at_ms = proof["expires_at_ms"]
        .as_u64()
        .ok_or(DeviceError::Inactive)?;
    Ok(WritePermit {
        expires_at_ms: Some(expires_at_ms),
    })
}

pub(crate) fn backend<T: DeserializeOwned>(request: Value, timeout: Duration) -> Result<T> {
    backend_scoped(request, timeout, || true)
}

pub(crate) fn backend_scoped<T: DeserializeOwned>(
    request: Value,
    timeout: Duration,
    live: impl Fn() -> bool,
) -> Result<T> {
    let output = run_command_scoped(backend_command(), Some(request), timeout, live)?;
    decode(&output)
}

fn decode<T: DeserializeOwned>(output: &[u8]) -> Result<T> {
    let mut result: Value = serde_json::from_slice(output).map_err(|_| DeviceError::Unavailable)?;
    if let Some(error) = result.get("error").and_then(Value::as_str) {
        return Err(DeviceError::from_backend(error));
    }
    let value = result.get_mut("ok").ok_or(DeviceError::Unavailable)?.take();
    serde_json::from_value(value).map_err(|_| DeviceError::Unavailable)
}

/// A Wi-Fi request has a single writer. EOF revokes uncommitted work, but
/// a write may already have reached NM. Always collect the terminal receipt.
pub(crate) fn wifi_job<T: DeserializeOwned>(request: Value, live: impl Fn() -> bool) -> Result<T> {
    let output = run_process(
        backend_command(),
        Some(request),
        Duration::from_secs(90),
        live,
        true,
    )?;
    decode(&output)
}

pub(crate) fn run_command(
    command: Command,
    request: Option<Value>,
    timeout: Duration,
) -> Result<Vec<u8>> {
    run_command_scoped(command, request, timeout, || true)
}

fn run_command_scoped(
    command: Command,
    request: Option<Value>,
    timeout: Duration,
    live: impl Fn() -> bool,
) -> Result<Vec<u8>> {
    run_process(command, request, timeout, live, false)
}

fn run_process(
    mut command: Command,
    request: Option<Value>,
    timeout: Duration,
    live: impl Fn() -> bool,
    cooperative: bool,
) -> Result<Vec<u8>> {
    if !live() {
        return Err(DeviceError::Inactive);
    }
    #[cfg(unix)]
    if command.get_program() == "/usr/bin/pkexec" {
        return privileged::run(command, request, timeout);
    }
    if request.is_some() {
        command.stdin(Stdio::piped());
    }
    let mut child = command.spawn().map_err(|_| DeviceError::Unavailable)?;
    if !live() {
        terminate(&mut child);
        return Err(DeviceError::Inactive);
    }
    let mut control = None;
    if let Some(request) = request {
        let Some(mut input) = child.stdin.take() else {
            terminate(&mut child);
            return Err(DeviceError::Unavailable);
        };
        if write_request(&mut input, request).is_err() {
            terminate(&mut child);
            return Err(DeviceError::Unavailable);
        }
        if cooperative {
            control = Some(input);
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
        if !live() {
            if cooperative {
                control.take();
            } else {
                terminate(&mut child);
                return Err(DeviceError::Inactive);
            }
        }
        match child.try_wait() {
            Ok(Some(status)) if status.success() => {
                let output = receiver
                    .recv_timeout(end.saturating_duration_since(Instant::now()))
                    .ok()
                    .flatten();
                return if cooperative || live() {
                    output.ok_or(DeviceError::Unavailable)
                } else {
                    Err(DeviceError::Inactive)
                };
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

#[cfg(all(test, unix))]
#[test]
fn wifi_cancellation_closes_control_and_collects_the_final_receipt() {
    let fixture = tempfile::tempdir().unwrap();
    let started = fixture.path().join("started");
    let mut cmd = command(
        "sh",
        &[
            "-c",
            r#"read -r request; touch "$1"; if ! read -r next; then printf '{"ok":{"status":"saved"}}'; fi"#,
            "fixture",
        ],
    );
    cmd.arg(&started);
    let output = run_process(
        cmd,
        Some(serde_json::json!({"op":"wifi.connect"})),
        Duration::from_secs(3),
        || !started.exists(),
        true,
    )
    .unwrap();
    assert!(started.exists());
    assert_eq!(decode::<Value>(&output).unwrap()["status"], "saved");
}

#[cfg(all(test, unix))]
#[test]
fn revoked_command_does_not_spawn_and_reaps_a_running_child() {
    assert_eq!(
        run_command_scoped(
            Command::new("/nonexistent/wdeck-test-command"),
            None,
            Duration::from_secs(1),
            || false,
        ),
        Err(DeviceError::Inactive)
    );

    let fixture = tempfile::tempdir().unwrap();
    let started = fixture.path().join("started");
    let mut cmd = command(
        "sh",
        &[
            "-c",
            r#"printf '%s\n' "$$" > "$1"; exec /usr/bin/sleep 30"#,
            "fixture",
        ],
    );
    cmd.arg(&started);
    let child_pid = std::cell::Cell::new(None);
    let result = run_command_scoped(cmd, None, Duration::from_secs(5), || {
        let pid = std::fs::read_to_string(&started)
            .ok()
            .and_then(|contents| contents.trim().parse::<libc::pid_t>().ok());
        child_pid.set(pid);
        pid.is_none()
    });
    assert_eq!(result, Err(DeviceError::Inactive));
    let pid = child_pid.get().unwrap();
    // SAFETY: signal 0 queries the fixture child without delivering a signal.
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}

// Once pkexec changes uid the caller may be unable to signal the child.
// Bound these calls independently of the device queue. On timeout the sole
// I/O worker closes both pipes, then keeps the permit until the child exits.
#[cfg(unix)]
pub(crate) use privileged::{dispatch, DispatchError};

#[cfg(unix)]
mod privileged {
    use super::*;
    use std::{
        os::fd::AsRawFd,
        sync::{
            atomic::{AtomicUsize, Ordering},
            mpsc::RecvTimeoutError,
        },
    };

    static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
    struct Permit;
    impl Drop for Permit {
        fn drop(&mut self) {
            IN_FLIGHT.fetch_sub(1, Ordering::Relaxed);
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    pub(crate) enum DispatchError {
        NotStarted(DeviceError),
        Unconfirmed(DeviceError),
    }

    pub(super) fn run(cmd: Command, request: Option<Value>, timeout: Duration) -> Result<Vec<u8>> {
        dispatch(cmd, request, timeout).map_err(|error| match error {
            DispatchError::NotStarted(e) | DispatchError::Unconfirmed(e) => e,
        })
    }

    /// Keep pre-spawn rejection distinct from any possibly delivered request.
    /// A caller timeout cannot prove how far the I/O worker got.
    pub(crate) fn dispatch(
        mut cmd: Command,
        request: Option<Value>,
        timeout: Duration,
    ) -> std::result::Result<Vec<u8>, DispatchError> {
        use DispatchError::{NotStarted, Unconfirmed};
        if request.is_some() {
            cmd.stdin(Stdio::piped());
        }
        let active = IN_FLIGHT.fetch_add(1, Ordering::Relaxed);
        let permit = Permit;
        if active >= 2 {
            return Err(NotStarted(DeviceError::Busy));
        }
        let end = Instant::now() + timeout;
        let (tx, rx) = channel();
        thread::Builder::new()
            .name("device-pkexec".into())
            .spawn(move || {
                let _permit = permit;
                if Instant::now() >= end {
                    let _ = tx.send(Err(Unconfirmed(DeviceError::Timeout)));
                    return;
                }
                let Ok(mut child) = cmd.spawn() else {
                    let _ = tx.send(Err(NotStarted(DeviceError::Unavailable)));
                    return;
                };
                let reply = exchange(&mut child, request, end);
                let status = child.wait();
                let _ = tx.send(
                    reply
                        .and_then(|out| match status {
                            Ok(s) if s.success() => Ok(out),
                            _ => Err(DeviceError::Unavailable),
                        })
                        .map_err(Unconfirmed),
                );
            })
            .map_err(|_| NotStarted(DeviceError::Unavailable))?;
        rx.recv_timeout(end.saturating_duration_since(Instant::now()))
            .map_err(|e| {
                Unconfirmed(match e {
                    RecvTimeoutError::Timeout => DeviceError::Timeout,
                    RecvTimeoutError::Disconnected => DeviceError::Unavailable,
                })
            })?
    }

    fn exchange(child: &mut Child, request: Option<Value>, end: Instant) -> Result<Vec<u8>> {
        let mut output = child.stdout.take().ok_or(DeviceError::Unavailable)?;
        if let Some(request) = request {
            let mut input = child.stdin.take().ok_or(DeviceError::Unavailable)?;
            if Instant::now() >= end {
                return Err(DeviceError::Timeout);
            }
            // A pending authorization must never leave the writer blocked.
            // SAFETY: this is our live, private writable pipe descriptor.
            if unsafe { libc::fcntl(input.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
                return Err(DeviceError::Unavailable);
            }
            write_request(&mut input, request)?;
        }
        let mut fd = libc::pollfd {
            fd: output.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let mut reply = Vec::new();
        let mut buf = [0; 8192];
        loop {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(DeviceError::Timeout);
            }
            let ms = i32::try_from(left.as_millis()).unwrap_or(i32::MAX);
            // SAFETY: the single writable pollfd and its only reader stay live.
            match unsafe { libc::poll(&mut fd, 1, ms) } {
                0 => return Err(DeviceError::Timeout),
                -1 if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => {
                    continue
                }
                -1 => return Err(DeviceError::Unavailable),
                _ => {}
            }
            match output.read(&mut buf) {
                Ok(0) => return Ok(reply),
                Ok(n) if reply.len() + n <= MAX_OUTPUT as usize => {
                    reply.extend_from_slice(&buf[..n])
                }
                _ => return Err(DeviceError::Unavailable),
            }
        }
    }

    #[test]
    fn request_deadline_covers_open_pipes_and_wait_and_limits_pending_reapers() {
        // Exercise only ordinary child processes. No pkexec or system service.
        let fixture = tempfile::tempdir().unwrap();
        let release = fixture.path().join("release");
        let delayed = |close: &str| {
            let mut cmd = command(
                "sh",
                &[
                    "-c",
                    r#"
                if [ "$1" = close ]; then exec >/dev/null; fi
                n=0
                while [ ! -e "$2" ] && [ "$n" -lt 200 ]; do
                    n=$((n+1))
                    sleep .01
                done
            "#,
                    "fixture",
                    close,
                ],
            );
            cmd.arg(&release);
            run(cmd, None, Duration::from_millis(100))
        };
        let open = delayed("open");
        let closed = delayed("close");
        let third = run(command("true", &[]), None, Duration::from_secs(1));
        let not_sent = dispatch(command("true", &[]), None, Duration::from_secs(1));
        std::fs::write(&release, b"go").unwrap();
        assert_eq!(open, Err(DeviceError::Timeout));
        assert_eq!(closed, Err(DeviceError::Timeout));
        assert_eq!(third, Err(DeviceError::Busy));
        assert_eq!(not_sent, Err(DispatchError::NotStarted(DeviceError::Busy)));
        let until = Instant::now() + Duration::from_secs(3);
        while IN_FLIGHT.load(Ordering::Relaxed) != 0 && Instant::now() < until {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(IN_FLIGHT.load(Ordering::Relaxed), 0);
        assert_eq!(
            dispatch(
                Command::new(fixture.path().join("no-program")),
                None,
                Duration::from_secs(2)
            ),
            Err(DispatchError::NotStarted(DeviceError::Unavailable))
        );
        assert_eq!(
            dispatch(command("false", &[]), None, Duration::from_secs(2)),
            Err(DispatchError::Unconfirmed(DeviceError::Unavailable))
        );
        let echo = command("cat", &[]);
        assert_eq!(
            run(
                echo,
                Some(serde_json::json!({"ok":true})),
                Duration::from_secs(2)
            )
            .unwrap(),
            b"{\"ok\":true}\n"
        );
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
        let mut cmd = backend_command();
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
