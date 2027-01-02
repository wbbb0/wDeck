//! Read-only preflight for system deployment activity at session transitions.
use std::{
    fs,
    io::{self, Read},
    path::Path,
};
use wdeck_launcher::LauncherError;

pub(crate) const BUSY: &str = "正在检查或安装系统更新，请完成后重试";
pub(crate) const UNKNOWN: &str = "暂时无法确认系统更新状态，请稍后重试";

pub(crate) fn armada_supported() -> bool {
    std::env::var_os("WDECK_PLATFORM").is_none_or(|value| value != "gamescope-x86_64")
}

/// Unclaimed requests exclude a second Armada operation. A stale handoff
/// must not prevent ordinary logout or power actions after the unit stopped.
pub(crate) fn armada_check() -> wdeck_launcher::Result<()> {
    match wdeck_device::armada::handoff_pending() {
        Ok(false) => check(),
        Ok(true) => Err(LauncherError::SystemUpdating),
        Err(_) => Err(LauncherError::SystemActivityUnknown),
    }
}

pub(crate) fn check() -> wdeck_launcher::Result<()> {
    let armada = armada_supported();
    if armada {
        match wdeck_device::armada::job() {
            Ok(Some(job)) if job.state == "running" => {
                match wdeck_device::armada::worker_active() {
                    Ok(true) => return Err(LauncherError::SystemUpdating),
                    Err(_) => return Err(LauncherError::SystemActivityUnknown),
                    Ok(false) => {}
                }
            }
            Err(_) => return Err(LauncherError::SystemActivityUnknown),
            _ => {}
        }
    }
    system_idle(armada)
}

pub(crate) fn vendor_idle() -> wdeck_launcher::Result<()> {
    if armada_supported() {
        return system_idle(true);
    }
    Ok(())
}

fn system_idle(armada: bool) -> wdeck_launcher::Result<()> {
    match updating(Path::new("/proc"), armada) {
        Ok(false) => Ok(()),
        Ok(true) => Err(LauncherError::SystemUpdating),
        Err(_) => Err(LauncherError::SystemActivityUnknown),
    }
}

fn live_root(path: &Path) -> io::Result<bool> {
    let data = fs::read(path.join("status"))?;
    let zombie = data
        .split(|b| *b == b'\n')
        .filter_map(|line| line.strip_prefix(b"State:"))
        .any(|line| {
            line.trim_ascii_start()
                .split(u8::is_ascii_whitespace)
                .next()
                == Some(b"Z")
        });
    let uid = data
        .split(|b| *b == b'\n')
        .find_map(|line| line.strip_prefix(b"Uid:"))
        .and_then(|line| {
            line.split(u8::is_ascii_whitespace)
                .filter(|s| !s.is_empty())
                .nth(1)
        })
        .and_then(|word| std::str::from_utf8(word).ok()?.parse::<u32>().ok())
        .ok_or(io::ErrorKind::InvalidData)?;
    Ok(uid == 0 && !zombie)
}

fn updater(path: &Path, armada: bool) -> io::Result<bool> {
    // comm may contain non-UTF-8 bytes. Only inspect command arguments for
    // the OS image manager, and only enough to identify its subcommand.
    let name = fs::read(path.join("comm"))?;
    let name = name.strip_suffix(b"\n").unwrap_or(&name);
    let vendor = armada && matches!(name, b"armada-update" | b"steamos-update");
    if !(vendor || name == b"bootc") || !live_root(path)? {
        return Ok(false);
    }
    if name != b"bootc" {
        return Ok(true);
    }
    let mut args = Vec::new();
    fs::File::open(path.join("cmdline"))?
        .take(4096)
        .read_to_end(&mut args)?;
    let mut args = args.split(|b| *b == 0);
    if args.next().is_none_or(|argv0| argv0.is_empty()) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    match (args.next(), args.next()) {
        (Some(b"status"), Some(_)) => Ok(false),
        (Some(cmd), Some(_)) if !cmd.is_empty() => Ok(true),
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

fn updating(root: &Path, armada: bool) -> io::Result<bool> {
    // A restricted process view must not look like an idle device.
    if !live_root(&root.join("1"))? {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    for d in fs::read_dir(root)? {
        let d = d?;
        if !d
            .file_name()
            .as_encoded_bytes()
            .iter()
            .all(u8::is_ascii_digit)
        {
            continue;
        }
        match updater(&d.path(), armada) {
            Ok(true) => return Ok(true),
            Ok(false) => {}
            Err(e)
                if (e.kind() == io::ErrorKind::NotFound
                    || e.raw_os_error() == Some(libc::ESRCH))
                    && !d.path().try_exists()? => {}
            Err(e) => return Err(e),
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process(
        root: &Path,
        pid: u32,
        name: &[u8],
        effective: u32,
    ) -> io::Result<std::path::PathBuf> {
        let path = root.join(pid.to_string());
        fs::create_dir(&path)?;
        fs::write(path.join("comm"), name)?;
        fs::write(
            path.join("status"),
            format!("Name:\tfixture\nUid:\t1000\t{effective}\t0\t0\n"),
        )?;
        Ok(path)
    }

    #[test]
    fn exact_name_and_effective_root_are_required() -> io::Result<()> {
        let d = tempfile::tempdir()?;
        let root = d.path();
        assert!(updating(root, true).is_err());
        let init = process(root, 1, b"systemd\n", 1000)?;
        assert!(updating(root, true).is_err());
        fs::write(init.join("status"), "Uid:\t0\t0\t0\t0\n")?;
        process(root, 2, b"armada-update\n", 1000)?;
        process(root, 3, b"armada-update-x\n", 0)?;
        process(root, 4, b"\xff\n", 0)?;
        let p = process(root, 5, b"steam\n", 0)?;
        assert!(!updating(root, true)?);
        for name in ["steamos-update\n", "armada-update\n"] {
            fs::write(p.join("comm"), name)?;
            assert!(updating(root, true)?);
        }
        fs::write(p.join("status"), "State:\tZ (zombie)\nUid:\t0\t0\t0\t0\n")?;
        assert!(!updating(root, true)?);
        process(root, 6, b"steamos-update\n", 0)?;
        assert!(updating(root, true)?);
        fs::remove_dir_all(root.join("6"))?;
        fs::write(p.join("status"), "Uid:\t0\n")?;
        assert!(updating(root, true).is_err());
        Ok(())
    }

    #[test]
    fn generic_guard_ignores_vendor_processes_and_still_detects_real_deployment() -> io::Result<()>
    {
        let d = tempfile::tempdir()?;
        let root = d.path();
        process(root, 1, b"systemd\n", 0)?;
        let vendor = process(root, 2, b"armada-update\n", 0)?;
        process(root, 3, b"steamos-update\n", 0)?;
        fs::remove_file(vendor.join("status"))?;
        assert!(!updating(root, false)?);

        let bootc = process(root, 4, b"bootc\n", 0)?;
        fs::write(bootc.join("cmdline"), b"bootc\0status\0--json\0")?;
        assert!(!updating(root, false)?);
        fs::write(bootc.join("cmdline"), b"bootc\0upgrade\0")?;
        assert!(updating(root, false)?);
        fs::remove_file(bootc.join("status"))?;
        assert!(updating(root, false).is_err());
        Ok(())
    }

    #[test]
    fn a_status_reader_cannot_hide_a_concurrent_deployment() -> io::Result<()> {
        let d = tempfile::tempdir()?;
        let root = d.path();
        process(root, 1, b"systemd\n", 0)?;
        let p = process(root, 2, b"bootc\n", 0)?;
        assert!(updating(root, true).is_err());
        fs::write(p.join("cmdline"), b"bootc\0status")?;
        assert!(updating(root, true).is_err());
        fs::write(p.join("cmdline"), b"/usr/bin/bootc\0status\0--json\0")?;
        assert!(!updating(root, true)?);
        let other = process(root, 3, b"bootc\n", 0)?;
        for args in [
            "bootc\0switch\0status\0",
            "bootc\0upgrade\0",
            "bootc\0rollback\0",
        ] {
            fs::write(other.join("cmdline"), args)?;
            assert!(updating(root, true)?);
        }
        Ok(())
    }
}
