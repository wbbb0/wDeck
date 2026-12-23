//! Gamescope ends its nested session when its primary child exits. Stay as
//! that child until even a double-forked game has exited. No shell parsing,
//! background polling, access to the session socket or global process scan.
#[cfg(target_os = "linux")]
fn hold(mut args: impl Iterator<Item = std::ffi::OsString>) -> std::io::Result<u8> {
    use std::{io, os::unix::process::ExitStatusExt, process::Command};
    let program = args.next().ok_or(io::ErrorKind::InvalidInput)?;
    if !std::path::Path::new(&program).is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // The process is single-threaded, and this is the only child we start.
    // waitpid(-1) reaps the launcher as well as any adopted descendants.
    let first = Command::new(program).args(args).spawn()?.id();
    let mut status = None;
    let mut abnormal = false;
    loop {
        let mut raw = 0;
        let pid = unsafe { libc::waitpid(-1, &mut raw, 0) };
        if pid < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if error.raw_os_error() == Some(libc::ECHILD) {
                break;
            }
            return Err(error);
        }
        let exit = std::process::ExitStatus::from_raw(raw);
        if pid as u32 == first {
            status = Some(exit.code().map_or(1, |code| code as u8));
        } else if !exit.success() {
            abnormal = true;
        }
    }
    Ok(if abnormal { 1 } else { status.unwrap_or(1) })
}

fn main() -> std::process::ExitCode {
    #[cfg(target_os = "linux")]
    if let Ok(code) = hold(std::env::args_os().skip(1)) {
        return std::process::ExitCode::from(code);
    }
    std::process::ExitCode::from(125)
}
