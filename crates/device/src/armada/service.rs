//! Installation ownership and the ability to start a job are separate facts.
//! The service can outlive its manager. No write, authorization prompt or
//! vendor update command is used as a capability probe.
use super::{command, jobs::HELPER};
use std::{fs, io::ErrorKind, os::unix::fs::MetadataExt, path::Path, time::Duration};

const UNIT: &str = "/etc/systemd/system/wdeck-armada-update.service";
const RULE: &str = "/etc/polkit-1/rules.d/49-wdeck-update.rules";
const DEPENDENCIES: [&str; 8] = [
    "/usr/libexec/armada/armada-tools-priv",
    "/usr/libexec/armada/armada-update",
    "/usr/bin/bootc",
    "/usr/bin/rpm-ostree",
    "/usr/bin/skopeo",
    "/usr/bin/pkexec",
    "/usr/bin/systemd-inhibit",
    "/usr/bin/loginctl",
];

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Registration {
    Enabled,
    Absent,
    Missing,
    Conflict,
    Recovering,
    #[default]
    Unknown,
}
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Health {
    Ready,
    Absent,
    Incomplete,
    Unsupported,
    #[default]
    Unknown,
}
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Service {
    pub registration: Registration,
    pub health: Health,
    /// Fixed desktop entries were verified. This is not evidence of an
    /// operable GUI inside the handheld session.
    pub desktop_available: bool,
}
impl Service {
    pub fn ready(self) -> bool {
        self.health == Health::Ready
            && matches!(
                self.registration,
                Registration::Enabled | Registration::Unknown
            )
    }
}

// Use the same owner-pinned, bounded System1.Inventory reader as the release
// relay. Resolve it beside the running binary, never via a mutable current link.
fn release() -> Option<std::path::PathBuf> {
    let path = std::env::current_exe().ok()?;
    if path.file_name()? != "wdeck-session" || path.parent()?.file_name()? != "bin" {
        return None;
    }
    Some(path.parent()?.parent()?.to_owned())
}

fn registration() -> Registration {
    let Some(root) = release() else {
        return Registration::Unknown;
    };
    let relay = root.join("platform/armada/wdeck-update.py");
    let Some(path) = relay.to_str() else {
        return Registration::Unknown;
    };
    let script = "import runpy,sys; inv=runpy.run_path(sys.argv[1])['system_inventory'](); print(inv['components']['armada-update']['status'] if inv else 'unknown')";
    let Ok(output) = command::run(
        "python3",
        &["-IB", "-c", script, path],
        Duration::from_secs(7),
    ) else {
        return Registration::Unknown;
    };
    match output.trim_ascii() {
        b"enabled" => Registration::Enabled,
        b"absent" => Registration::Absent,
        b"missing" => Registration::Missing,
        b"conflict" => Registration::Conflict,
        b"recovering" => Registration::Recovering,
        _ => Registration::Unknown,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum File {
    Valid,
    Absent,
    Invalid,
    Unknown,
}

fn file(path: &str, executable: bool) -> File {
    let path = Path::new(path);
    let actual = match path.canonicalize() {
        Ok(path) => path,
        Err(e) if e.kind() == ErrorKind::NotFound => return File::Absent,
        Err(_) => return File::Unknown,
    };
    if actual != path
        && !(path == Path::new(HELPER) && actual == Path::new("/var/usrlocal/libexec/wdeck-update"))
    {
        return File::Invalid;
    }
    for entry in actual.ancestors() {
        let Ok(info) = fs::symlink_metadata(entry) else {
            return File::Unknown;
        };
        if info.uid() != 0
            || info.mode() & 0o022 != 0
            || if entry == actual {
                !info.is_file() || info.len() == 0 || (executable && info.mode() & 0o111 == 0)
            } else {
                !info.is_dir()
            }
        {
            return File::Invalid;
        }
    }
    File::Valid
}

fn bounded(path: &Path) -> Option<Vec<u8>> {
    use std::{io::Read, os::unix::fs::OpenOptionsExt};
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(4097).read_to_end(&mut bytes).ok()?;
    (1..=4096).contains(&bytes.len()).then_some(bytes)
}

fn desktop_entry(raw: &[u8], expected: &str) -> bool {
    let Ok(text) = std::str::from_utf8(raw) else {
        return false;
    };
    let mut main = false;
    let mut seen = false;
    let mut command = None;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            main = line == "[Desktop Entry]";
            if main && seen {
                return false;
            }
            seen |= main;
        } else if main {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            match key.trim() {
                "Exec" if command.replace(value.trim()).is_some() => return false,
                "Hidden" | "NoDisplay" if value.trim().eq_ignore_ascii_case("true") => {
                    return false
                }
                _ => (),
            }
        }
    }
    command == Some(expected)
}

fn desktop_available() -> bool {
    const TOOLS: &str = "/usr/share/applications/org.armada.Tools.desktop";
    const SESSION: &str = "/usr/share/wayland-sessions/armada-plasma.desktop";
    [
        "/usr/bin/steamos-session-select",
        "/usr/bin/armada-tools",
        "/usr/libexec/armada/armada-tools-priv",
        "/usr/libexec/armada/armada-plasma-session",
    ]
    .iter()
    .all(|path| file(path, true) == File::Valid)
        && [
            (TOOLS, "/usr/bin/armada-tools"),
            (
                SESSION,
                "/usr/libexec/armada/armada-plasma-session standalone",
            ),
        ]
        .iter()
        .all(|(path, expected)| {
            file(path, false) == File::Valid
                && bounded(Path::new(path)).is_some_and(|data| desktop_entry(&data, expected))
        })
}

fn loaded(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let mut lines = text.lines();
    const DROP_IN: &str = "/usr/lib/systemd/system/service.d/10-timeout-abort.conf";
    lines.clone().any(|v| v == "LoadState=loaded")
        && lines.clone().any(|v| {
            v == "DropInPaths="
                || (v.strip_prefix("DropInPaths=") == Some(DROP_IN)
                    && file(DROP_IN, false) == File::Valid)
        })
        && lines.clone().any(|v| v == "NeedDaemonReload=no")
        && lines.any(|v| v.strip_prefix("FragmentPath=") == Some(UNIT))
}

fn health(
    reg: Registration,
    files: [File; 3],
    dependencies: impl FnOnce() -> File,
    query: impl FnOnce() -> Option<bool>,
) -> Health {
    use Registration as R;
    if matches!(reg, R::Recovering) {
        return Health::Unknown;
    }
    if matches!(reg, R::Missing | R::Conflict) {
        return Health::Incomplete;
    }
    if reg == R::Unknown
        && files
            .iter()
            .all(|f| matches!(f, File::Unknown | File::Absent))
    {
        return Health::Unknown;
    }
    if reg == R::Absent && files[..2] == [File::Absent; 2] && files[2] == File::Unknown {
        return Health::Absent;
    }
    if files == [File::Absent; 3] {
        return if reg == R::Absent {
            Health::Absent
        } else if reg == R::Enabled {
            Health::Incomplete
        } else {
            Health::Unknown
        };
    }
    if files.contains(&File::Invalid) || files.contains(&File::Absent) || reg == R::Absent {
        return Health::Incomplete;
    }
    // System1 validates the exact files including protected polkit rules.
    // Permission denied without that evidence is not proof of absence.
    if files[..2].contains(&File::Unknown) || (files[2] == File::Unknown && reg != R::Enabled) {
        return Health::Unknown;
    }
    match dependencies() {
        File::Unknown => return Health::Unknown,
        File::Valid => (),
        _ => return Health::Unsupported,
    }
    match query() {
        Some(true) => Health::Ready,
        Some(false) => Health::Incomplete,
        None => Health::Unknown,
    }
}

pub(super) fn inspect() -> Service {
    let registration = registration();
    let files = [file(HELPER, true), file(UNIT, false), file(RULE, false)];
    let health = health(
        registration,
        files,
        || {
            DEPENDENCIES
                .iter()
                .map(|p| file(p, true))
                .find(|v| *v != File::Valid)
                .unwrap_or(File::Valid)
        },
        || {
            if registration == Registration::Unknown {
                // Without a manager, verify the two static files against the
                // running release. The helper itself advertises its protocol.
                let templates = release()?.join("system/armada-update");
                for (actual, source) in [(UNIT, "service"), (RULE, "policy.rules")] {
                    if bounded(Path::new(actual))? != bounded(&templates.join(source))? {
                        return Some(false);
                    }
                }
            }
            let timeout = Duration::from_secs(3);
            let state = command::run(
                "systemctl",
                &[
                    "--system",
                    "show",
                    "--all",
                    "wdeck-armada-update.service",
                    "--property=LoadState,FragmentPath,DropInPaths,NeedDaemonReload",
                ],
                timeout,
            )
            .ok()?;
            if !loaded(&state) {
                return Some(false);
            }
            let version = command::run("python3", &["-IBS", HELPER, "--protocol"], timeout).ok()?;
            Some(version == b"2\n")
        },
    );
    Service {
        registration,
        health,
        desktop_available: desktop_available(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn desktop_fallback_requires_the_exact_supported_main_command() {
        let expected = "/usr/bin/armada-tools";
        let entry = format!("[Desktop Entry]\nExec={expected}\n");
        assert!(desktop_entry(entry.as_bytes(), expected));
        for invalid in [
            entry.replace("Entry", "Action"),
            format!("{entry}Hidden=true"),
            format!("{entry}NoDisplay=true"),
            format!("{entry}Exec={expected}"),
            format!("{} --other", entry.trim()),
        ] {
            assert!(!desktop_entry(invalid.as_bytes(), expected));
        }
    }

    #[test]
    fn registration_does_not_substitute_for_the_live_service() {
        use File::*;
        let inspect = |reg, files| health(reg, files, || Valid, || Some(true));
        assert_eq!(inspect(Registration::Absent, [Absent; 3]), Health::Absent);
        assert_eq!(inspect(Registration::Unknown, [Absent; 3]), Health::Unknown);
        assert_eq!(
            inspect(Registration::Unknown, [Absent, Absent, Unknown]),
            Health::Unknown
        );
        assert_eq!(
            inspect(Registration::Absent, [Absent, Absent, Unknown]),
            Health::Absent
        );
        assert_eq!(inspect(Registration::Unknown, [Valid; 3]), Health::Ready);
        for index in 0..3 {
            let mut files = [Valid; 3];
            files[index] = Absent;
            assert_eq!(inspect(Registration::Enabled, files), Health::Incomplete);
        }
        let restricted = [Valid, Valid, Unknown];
        assert_eq!(inspect(Registration::Enabled, restricted), Health::Ready);
        assert_eq!(inspect(Registration::Unknown, restricted), Health::Unknown);
        assert_eq!(
            health(Registration::Enabled, [Valid; 3], || Absent, || panic!()),
            Health::Unsupported
        );
        assert_eq!(
            health(Registration::Enabled, [Valid; 3], || Valid, || None),
            Health::Unknown
        );
        assert_eq!(
            health(Registration::Enabled, [Valid; 3], || Valid, || Some(false)),
            Health::Incomplete
        );
    }
    #[test]
    fn stale_or_overridden_system_units_are_not_available() {
        let unit =
            format!("LoadState=loaded\nDropInPaths=\nNeedDaemonReload=no\nFragmentPath={UNIT}\n");
        assert!(loaded(unit.as_bytes()));
        for broken in [
            unit.replace("loaded", "masked"),
            unit.replace("=no", "=yes"),
            unit.replace("Paths=", "Paths=other"),
            unit.replace(UNIT, "/etc/other"),
        ] {
            assert!(!loaded(broken.as_bytes()));
        }
    }
}
