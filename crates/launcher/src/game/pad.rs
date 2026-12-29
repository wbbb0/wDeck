use super::{bwrap_command, executable, Command, File, LaunchedGame, LauncherError, Path, Result};
use crate::{
    steam_game::{FileIdentity, PrivateNode},
    ProcessIdentity,
};
use std::{fs, sync::Arc};
use wdeck_input::Gamepad;

// Keep the existing runner/host and its environment inside the device view. The
// launcher still owns the outer PID and scope. No separate PID or network tree.
pub(super) fn isolate(
    inner: Command,
    node: Option<&Path>,
    input: Option<(&File, &Path)>,
    hide_input: bool,
    mounts: &[super::SaveMount<'_>],
) -> Result<Command> {
    let path =
        executable(Path::new("/usr/bin/bwrap")).map_err(|_| LauncherError::ControllerIsolation)?;
    Ok(wrap(&path, inner, node, input, hide_input, mounts))
}

fn wrap(
    path: &Path,
    inner: Command,
    node: Option<&Path>,
    input: Option<(&File, &Path)>,
    hide_input: bool,
    mounts: &[super::SaveMount<'_>],
) -> Command {
    let mut command = bwrap_command(path, &["--dev-bind", "/", "/"], input);
    if hide_input {
        command.args(["--tmpfs", "/dev/input"]);
    }
    for mount in mounts {
        command.arg("--bind").arg(mount.source).arg(mount.target);
    }
    if let Some(device) = node {
        command.arg("--dev-bind").arg(device).arg(device);
    }
    command
        .arg("--")
        .arg(inner.get_program())
        .args(inner.get_args());
    for (key, value) in inner.get_envs() {
        if let Some(value) = value {
            command.env(key, value);
        } else {
            command.env_remove(key);
        }
    }
    command
}

pub(super) struct LocalPad {
    pub(super) device: Arc<Gamepad>,
    node: PrivateNode,
}
impl LocalPad {
    pub(super) fn create() -> Option<Self> {
        let device = Gamepad::create().ok()?;
        let node = PrivateNode::capture(device.node())?;
        Some(Self { device, node })
    }
}

impl LaunchedGame {
    pub fn has_input_wrapper(&self) -> bool {
        self.input_wrapper
    }

    /// Only a verified window process can receive the route. In particular the
    /// outer bwrap parent and unrelated processes with an inherited run token
    /// cannot establish that the game sees this controller.
    pub fn gamepad(&self) -> Option<Arc<Gamepad>> {
        self.gamepad.as_ref().map(|p| p.device.clone())
    }

    pub fn controller_members(&self, members: &[ProcessIdentity]) -> Vec<ProcessIdentity> {
        let Some(pad) = self.gamepad.as_ref() else {
            return vec![];
        };
        if !pad.node.is_current() {
            return vec![];
        }
        let Ok(mounts) = fs::metadata("/proc/self/ns/mnt") else {
            return vec![];
        };
        let host = FileIdentity::from(&mounts);
        members
            .iter()
            .copied()
            .filter(|p| pad.node.visible_to(*p, host))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn player_paths_are_separate_literal_arguments_before_the_game() {
        let mount = super::super::SaveMount {
            source: Path::new("/private/slot A"),
            target: Path::new("/game/--save"),
            directory: true,
        };
        let cmd = wrap(
            Path::new("/usr/bin/bwrap"),
            Command::new("/game/start"),
            None,
            None,
            false,
            &[mount],
        );
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            [
                "--dev-bind",
                "/",
                "/",
                "--bind",
                "/private/slot A",
                "/game/--save",
                "--",
                "/game/start"
            ]
        );
    }

    #[test]
    fn isolated_view_preserves_runner_argv_and_environment() {
        let mut inner = Command::new("/games/a b");
        inner
            .args(["--arg", "a;b", "--dev-bind"])
            .env("STEAM_COMPAT_DATA_PATH", "/prefix")
            .env_remove("WAYLAND_DISPLAY");
        let cmd = wrap(
            Path::new("/bin/bwrap"),
            inner,
            Some(Path::new("/dev/input/event99")),
            None,
            true,
            &[],
        );
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            [
                "--dev-bind",
                "/",
                "/",
                "--tmpfs",
                "/dev/input",
                "--dev-bind",
                "/dev/input/event99",
                "/dev/input/event99",
                "--",
                "/games/a b",
                "--arg",
                "a;b",
                "--dev-bind"
            ]
        );
        assert!(cmd
            .get_envs()
            .any(|(k, v)| k == "STEAM_COMPAT_DATA_PATH" && v == Some("/prefix".as_ref())));
        assert!(cmd
            .get_envs()
            .any(|(k, v)| k == "WAYLAND_DISPLAY" && v.is_none()));
        let empty = wrap(
            Path::new("/bin/bwrap"),
            Command::new("/game"),
            None,
            None,
            true,
            &[],
        );
        assert_eq!(
            empty.get_args().collect::<Vec<_>>(),
            [
                "--dev-bind",
                "/",
                "/",
                "--tmpfs",
                "/dev/input",
                "--",
                "/game"
            ]
        );
    }

    #[test]
    fn unrelated_nodes_never_authorize_a_pad() {
        assert!(PrivateNode::capture(Path::new("/dev/null")).is_none());
    }
}
