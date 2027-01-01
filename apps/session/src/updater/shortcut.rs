//! The packaged Plasma helper owns template matching, conflict and file creation.
use super::{Core, Reply};
use crate::scene::PowerSeat;
use std::{
    path::Path,
    process::{Command, Stdio},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum State {
    #[default]
    Unavailable,
    Reading,
    Installed,
    Absent,
    Incomplete,
    Conflict,
    Writing,
}

impl State {
    pub fn writing(self) -> bool {
        self == Self::Writing
    }
    pub fn busy(self) -> bool {
        matches!(self, Self::Reading | Self::Writing)
    }
    pub fn action(self) -> Option<&'static str> {
        match self {
            Self::Absent => Some("安装桌面入口"),
            Self::Incomplete => Some("修复桌面入口"),
            _ => None,
        }
    }
}

fn run(script: &Path, home: &Path, request: Option<(State, PowerSeat)>) -> State {
    let invoke = |inspect: bool| {
        if !script.symlink_metadata().ok()?.is_file() {
            return None;
        }
        let mut cmd = Command::new("/usr/bin/timeout");
        cmd.args(["-k", "2", "15", "/usr/bin/python3", "-I", "-B"])
            .arg(script)
            .env_clear()
            .env("HOME", home)
            .env("PATH", "/usr/bin:/bin")
            .env("LC_ALL", "C.UTF-8")
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        for key in ["XDG_DATA_HOME", "XDG_CONFIG_HOME"] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        if inspect {
            cmd.arg("--status");
        }
        let result = cmd.output().ok()?;
        result.status.success().then_some(result.stdout)
    };
    let inspect = || match invoke(true).as_deref() {
        Some(b"installed\n") => State::Installed,
        Some(b"absent\n") => State::Absent,
        Some(b"incomplete\n") => State::Incomplete,
        Some(b"conflict\n") => State::Conflict,
        _ => State::Unavailable,
    };
    let before = inspect();
    let Some((expected, seat)) = request else {
        return before;
    };
    if expected != before || before.action().is_none() {
        return before;
    }
    if !std::env::var("WDECK_SESSION_ID")
        .ok()
        .and_then(|id| wdeck_device::Device::for_session(id).ok())
        .is_some_and(|device| {
            device.active_for(|| {
                seat.still_active() && !crate::STOP.load(std::sync::atomic::Ordering::Acquire)
            })
        })
    {
        return State::Unavailable;
    }
    // Even a failed or interrupted install can have created some of the missing files.
    invoke(false);
    inspect()
}

impl Core {
    pub(crate) fn shortcut_current(&self) -> bool {
        let frontend = &self.updater.frontend;
        frontend.status.as_ref().is_some_and(|s| {
            Some(s.selected.as_str()) == frontend.running()
                && s.active.as_ref() == Some(&s.selected)
        })
    }

    pub(crate) fn shortcut_supported(&self) -> bool {
        self.startup_supported() && self.updater.frontend.running().is_some()
    }

    pub(crate) fn shortcut_task(&mut self, expected: Option<State>) {
        if !self.shortcut_supported() || self.updater.shortcut.busy() {
            return;
        }
        let request = if let Some(expected) = expected {
            let Some(seat) = self.monitor.seat.power_seat().filter(|_| {
                expected == self.updater.shortcut
                    && expected.action().is_some()
                    && self.frontend_available()
                    && !self.updater.frontend.busy()
                    && self.shortcut_current()
            }) else {
                self.inform("入口或会话已变化，请重新检查");
                return;
            };
            Some((expected, seat))
        } else {
            None
        };
        let home = self.paths.home.clone();
        let script = self.paths.platform.join("desktop-shortcut.py");
        self.updater.shortcut = if self
            .updater
            .spawn(move || Reply::Shortcut(run(&script, &home, request)))
        {
            if expected.is_some() {
                State::Writing
            } else {
                State::Reading
            }
        } else {
            State::Unavailable
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn read_only_probe_rejects_unexpected_output_and_rechecks_before_writing() {
        let root = tempfile::tempdir().unwrap();
        let script = root.path().join("desktop-shortcut.py");
        let probe = |request| run(&script, root.path(), request);
        assert_eq!(probe(None), State::Unavailable);
        for (raw, expected) in [
            ("absent", State::Absent),
            ("installed", State::Installed),
            ("incomplete", State::Incomplete),
            ("conflict", State::Conflict),
            ("unknown", State::Unavailable),
        ] {
            std::fs::write(&script,format!("import sys, pathlib\nif sys.argv[1:]==['--status']: print('{raw}')\nelse: pathlib.Path.home().joinpath('written').touch()")).unwrap();
            assert_eq!(probe(None), expected);
            if expected != State::Absent {
                let seat = crate::scene::SeatEvidence::new(false).power_seat().unwrap();
                assert_eq!(probe(Some((State::Absent, seat))), expected);
            }
            assert!(!root.path().join("written").exists());
        }
    }
}
