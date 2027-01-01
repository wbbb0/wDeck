//! Re-execute just the affected libtest case, leaving sibling cases parallel.
use anyhow::{ensure, Context, Result};
use std::{env, ffi::OsStr, path::PathBuf, process::Command, sync::OnceLock, thread};

/// A sibling test can fork while a writer or flock is live. CLOEXEC only
/// releases the duplicate at exec, potentially after our next open or watch.
pub(crate) fn isolated() -> Result<bool> {
    enter(Command::new)
}

/// Occupancy checks also walk /proc. Other test processes must not be
/// mistaken for open files or an external Steam client.
pub(crate) fn isolated_proc() -> Result<bool> {
    enter(with_private_proc)
}

fn namespace() -> Command {
    let mut command = Command::new("unshare");
    if unsafe { libc::geteuid() } != 0 {
        command.arg("--map-current-user");
    }
    command.args(["--pid", "--fork", "--mount-proc", "--"]);
    command
}

/// Probe once, before running any fixture. A restricted builder still runs
/// the full test in a separate process, with the original occupancy checks.
pub(crate) fn with_private_proc(program: impl AsRef<OsStr>) -> Command {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    if *AVAILABLE.get_or_init(|| {
        namespace()
            .arg("true")
            .output()
            .is_ok_and(|output| output.status.success())
    }) {
        let mut command = namespace();
        command.arg(program);
        command
    } else {
        eprintln!("Private PID namespace unavailable, checking the visible processes");
        Command::new(program)
    }
}

pub(crate) fn enter(command: impl FnOnce(PathBuf) -> Command) -> Result<bool> {
    const CHILD: &str = "WDECK_SESSION_TEST_CHILD";
    let thread = thread::current();
    let test = thread.name().context("expected a named test thread")?;
    if let Some(expected) = env::var_os(CHILD) {
        ensure!(expected == test, "unexpected child test {test}");
        // --exact also succeeds for zero matching cases. Prove entry.
        eprintln!("{test}");
        return Ok(true);
    }
    let output = command(env::current_exe()?)
        .args(["--include-ignored", "--exact", test, "--nocapture"])
        .env(CHILD, test)
        .output()?;
    ensure!(
        output.status.success()
            && String::from_utf8_lossy(&output.stderr)
                .lines()
                .any(|line| line == test),
        "{test}: {output:?}"
    );
    Ok(false)
}
