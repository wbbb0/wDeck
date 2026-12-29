//! Banana's host, packer and installer share a small filesystem view. The
//! user's library is never mounted. Only the selected inode is visible.
use super::{regular_file, Command, File, LauncherError, Path, PathBuf, Result};
use serde::{Deserialize, Serialize};
use std::os::unix::fs::MetadataExt;
use wdeck_proxy::Route;

const BWRAP: &str = "/usr/bin/bwrap";
const HOME: &str = "/home/player";
const DATA: &str = "/home/player/data/banananative";
const TOOLS: &str = "/home/player/data/banananative/packer";
const APP_RUN: &str = "/app/AppRun";
pub const STAGE_OWNER: &str = ".wdeck-banana";

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Identity {
    dev: u64,
    ino: u64,
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Identity {
    pub fn capture(file: &File) -> std::io::Result<Self> {
        let m = file.metadata()?;
        if !m.is_file() || m.len() == 0 {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        Ok(Self {
            dev: m.dev(),
            ino: m.ino(),
            len: m.len(),
            modified: (m.mtime(), m.mtime_nsec()),
            changed: (m.ctime(), m.ctime_nsec()),
        })
    }
}

/// Absolute roots belong to the session, never to a library record.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Game {
    pub app: PathBuf,
    pub tools: PathBuf,
    pub pack: PathBuf,
    pub data: PathBuf,
    pub title: u64,
    pub input: Identity,
}

fn alias(title: u64) -> String {
    format!("/game/Game [{title:016X}].nup")
}

fn base(file: Option<(&File, &Path)>, headless: bool) -> Command {
    let mut cmd = super::bwrap_command(Path::new(BWRAP), &[], file);
    cmd.args(["--die-with-parent", "--unshare-uts"]);
    // XRes reports the host PID. Keep the graphical client's _NET_WM_PID
    // in that namespace so the session can verify and route its window.
    if headless {
        cmd.args(["--unshare-pid", "--unshare-ipc"]);
    }
    for path in ["/usr", "/bin", "/sbin", "/lib", "/lib64", "/etc"] {
        cmd.args(["--ro-bind-try", path, path]);
    }
    cmd.args([
        "--dev",
        "/dev",
        "--proc",
        "/proc",
        "--tmpfs",
        "/tmp",
        "--tmpfs",
        "/home",
        "--dir",
        HOME,
        "--chdir",
        HOME,
        "--setenv",
        "HOME",
        HOME,
        "--setenv",
        "XDG_CONFIG_HOME",
        "/home/player/config",
        "--setenv",
        "XDG_DATA_HOME",
        "/home/player/data",
        "--setenv",
        "XDG_CACHE_HOME",
        "/home/player/cache",
        "--setenv",
        "XDG_RUNTIME_DIR",
        "/run/player",
        "--dir",
        "/run/player",
        "--setenv",
        "PATH",
        "/usr/bin:/bin:/usr/sbin:/sbin",
        "--setenv",
        "APPDIR",
        "/app",
        "--setenv",
        "NX_GOVERNOR",
        "0",
    ]);
    cmd
}

/// Builds a clean, offline environment for archive extraction and --list.
pub fn offline() -> Command {
    let mut cmd = base(None, true);
    cmd.env_clear().args(["--unshare-net", "--new-session"]);
    cmd
}

/// Keep recovery from reclaiming a stage until bwrap has reaped its writers,
/// including the short interval after an unexpected session exit.
pub fn guard_stage(cmd: &mut Command, stage: &Path) {
    cmd.arg("--ro-bind")
        .arg(stage.join(STAGE_OWNER))
        .arg("/run/player/job")
        .args(["--lock-file", "/run/player/job"]);
}

/// Ask the installed shader builder whether this tools tree actually works.
/// An empty manifest requires a working dynamic builder, even when another
/// game's existing pack happens to include precompiled shaders.
pub fn check_tools(app: &Path, tools: &Path, title: u64) -> Command {
    let mut cmd = offline();
    cmd.arg("--ro-bind")
        .arg(app)
        .arg("/app")
        .arg("--ro-bind")
        .arg(tools)
        .arg(TOOLS)
        .args([
            "--",
            "/bin/sh",
            "-ec",
            r#"
            : > /tmp/pack.tsv
            PATH="$PATH:/app/usr/share/banananative/tools"
            exec python3 /app/usr/share/banananative/layer_watch.py --resolve \
                --game "$1" --pack /tmp --temp /tmp --env "$2" \
                --source /app/usr/share/banananative/source"#,
            "tools",
            &format!("{title:016X}"),
            TOOLS,
        ]);
    cmd
}

/// Only the packer's writable roots and network route survive this invocation.
/// AppRun can rename directories under packs; its desktop entries disappear
/// with the private HOME. No saves, graphics, input or session sockets.
pub fn prepare(
    app: &Path,
    tools: &Path,
    packs: &Path,
    title: u64,
    file: &File,
    route: &Route,
) -> Command {
    let target = alias(title);
    let mut cmd = base(Some((file, Path::new(&target))), true);
    cmd.env_clear();
    guard_stage(&mut cmd, packs);
    route.apply(&mut cmd);
    for path in [
        "/run/systemd/resolve",
        "/run/NetworkManager",
        "/run/resolvconf",
    ] {
        cmd.args(["--ro-bind-try", path, path]);
    }
    cmd.arg("--ro-bind")
        .arg(app)
        .arg("/app")
        .arg("--bind")
        .arg(tools)
        .arg(TOOLS)
        .arg("--bind")
        .arg(packs)
        .arg("/home/player/Games/BananaNative/packs")
        .args([
            "--lock-file",
            APP_RUN,
            "--new-session",
            "--",
            APP_RUN,
            "--prepare",
            &target,
        ]);
    cmd
}

impl Game {
    pub(super) fn launch(
        &self,
        entry: &Path,
        input_mount: Option<&Path>,
    ) -> Result<(Command, File)> {
        if self.title == 0
            || !entry
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("nup"))
        {
            return Err(LauncherError::InvalidEntry);
        }
        let file = regular_file(entry).map_err(|_| LauncherError::InvalidEntry)?;
        if Identity::capture(&file).ok().as_ref() != Some(&self.input) {
            return Err(LauncherError::InvalidEntry);
        }
        for root in [&self.app, &self.pack, &self.data, &self.tools] {
            if !root.is_absolute()
                || !root.is_dir()
                || root.canonicalize().as_ref().ok() != Some(root)
            {
                return Err(LauncherError::RuntimeUnavailable);
            }
        }
        let target = alias(self.title);
        let mut cmd = base(
            input_mount.is_none().then_some((&file, Path::new(&target))),
            false,
        );
        if let Some(source) = input_mount {
            cmd.arg("--ro-bind").arg(source).arg(&target);
        }
        // The outer wrappers preserve individual env_remove directives. Keep
        // the X server address and locale, and let launch_with set run tokens.
        for (key, _) in std::env::vars_os() {
            if !matches!(
                key.to_str(),
                Some(
                    "DISPLAY"
                        | "XAUTHORITY"
                        | "XDG_RUNTIME_DIR"
                        | "LANG"
                        | "LC_ALL"
                        | "LC_CTYPE"
                        | "PATH"
                )
            ) {
                cmd.env_remove(key);
            }
        }
        cmd.args([
            "--unshare-net",
            "--ro-bind-try",
            "/tmp/.X11-unix",
            "/tmp/.X11-unix",
            "--ro-bind-try",
            "/sys",
            "/sys",
            "--ro-bind-try",
            "/run/udev",
            "/run/udev",
        ]);
        if let Some(auth) = std::env::var_os("XAUTHORITY")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".Xauthority"))
            })
            .filter(|p| p.is_absolute() && p.is_file())
        {
            cmd.arg("--ro-bind").arg(auth).args([
                "/run/player/auth",
                "--setenv",
                "XAUTHORITY",
                "/run/player/auth",
            ]);
        } else {
            cmd.args(["--unsetenv", "XAUTHORITY"]);
        }
        if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
        {
            for socket in ["pulse/native", "pipewire-0"] {
                cmd.arg("--ro-bind-try")
                    .arg(runtime.join(socket))
                    .arg(format!("/run/player/{socket}"));
            }
        }
        for node in ["/dev/dri", "/dev/kgsl-3d0", "/dev/dma_heap", "/dev/snd"] {
            cmd.args(["--dev-bind-try", node, node]);
        }
        // The game's outer input view exposes only its assigned virtual pad.
        if input_mount.is_some() {
            cmd.args(["--dev-bind-try", "/dev/input", "/dev/input"]);
        }
        cmd.arg("--ro-bind")
            .arg(&self.app)
            .arg("/app")
            .arg("--ro-bind")
            .arg(&self.tools)
            .arg(TOOLS)
            .arg("--ro-bind")
            .arg(&self.pack)
            .arg("/pack")
            .arg("--bind")
            .arg(&self.data)
            .arg(format!("{DATA}/{:016X}", self.title))
            .arg("--bind")
            .arg(self.data.join("config"))
            .arg("/home/player/config")
            .args([
                "--lock-file",
                APP_RUN,
                "--lock-file",
                "/pack/pack.tsv",
                "--",
                APP_RUN,
                "/pack",
                &target,
            ]);
        Ok((cmd, file))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preparation_uses_read_only_alias_and_explicit_proxy_without_library_mount() {
        let tmp = tempfile::tempdir().unwrap();
        let nup = tmp.path().join("name --option $(unsafe).nup");
        std::fs::write(&nup, b"data").unwrap();
        let file = File::open(&nup).unwrap();
        let route = Route::Http {
            endpoint: "http://127.0.0.1:1080".parse().unwrap(),
            no_proxy: "localhost".into(),
        };
        let cmd = prepare(
            Path::new("/trusted/app"),
            Path::new("/trusted/tools"),
            Path::new("/cache/packs"),
            0xabc,
            &file,
            &route,
        );
        let args: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
        assert!(args.ends_with(&[APP_RUN, "--prepare", "/game/Game [0000000000000ABC].nup"]));
        assert!(args.windows(2).any(|a| a == ["--ro-bind-fd", "8"]));
        assert!(args
            .windows(3)
            .any(|a| a == ["--setenv", "NX_GOVERNOR", "0"]));
        assert!(
            !args.iter().any(|s| s.contains(tmp.path().to_str().unwrap())
                || s.contains("/dev/input")
                || s.contains("1080"))
        );
        assert!(cmd.get_envs().any(|(key, val)| key == "https_proxy"
            && val.is_some_and(|s| s.to_string_lossy().contains("1080"))));
    }

    #[test]
    fn launching_reopens_only_an_unchanged_input_and_uses_private_save_location() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_owned();
        let nup = dir.join("original name.NUP");
        std::fs::write(&nup, b"data").unwrap();
        let game = Game {
            app: dir.clone(),
            tools: dir.clone(),
            pack: dir.clone(),
            data: dir.clone(),
            title: 1,
            input: Identity::capture(&File::open(&nup).unwrap()).unwrap(),
        };
        let (cmd, _) = game.launch(&nup, None).unwrap();
        let args: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
        assert!(args.ends_with(&[APP_RUN, "/pack", "/game/Game [0000000000000001].nup"]));
        assert!(args.contains(&"/home/player/data/banananative/0000000000000001"));
        assert!(args.contains(&"--unshare-net"));
        assert!(!args.contains(&"--unshare-pid"));

        let relay = dir.join("private mount");
        let (inner, file) = game.launch(&nup, Some(&relay)).unwrap();
        assert_eq!(inner.get_program(), BWRAP);
        let inner_args: Vec<_> = inner.get_args().collect();
        assert!(!inner_args.iter().any(|arg| *arg == "--ro-bind-fd"));
        assert!(inner_args.windows(3).any(|a| {
            a[0] == "--ro-bind" && a[1] == relay && a[2] == "/game/Game [0000000000000001].nup"
        }));
        assert!(!inner_args
            .iter()
            .any(|a| a.to_string_lossy().starts_with("/proc/")));
        assert_eq!(Identity::capture(&file).unwrap(), game.input);
        std::fs::write(&nup, b"new data").unwrap();
        for mount in [None, Some(relay.as_path())] {
            assert_eq!(
                game.launch(&nup, mount).unwrap_err(),
                LauncherError::InvalidEntry
            );
        }
    }

    #[test]
    #[ignore = "requires Bubblewrap with user namespaces"]
    fn mounted_input_survives_an_outer_controller_view_and_closed_fds() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let nup = dir.join("name $(ignored).nup");
        let source = b"selected";
        std::fs::write(&nup, source).unwrap();
        let game = Game {
            app: dir.join("app"),
            pack: dir.join("pack"),
            tools: dir.join("tools"),
            data: dir.join("data"),
            title: 1,
            input: Identity::capture(&File::open(&nup).unwrap()).unwrap(),
        };
        for path in [
            &game.app,
            &game.pack,
            &game.tools,
            &game.data,
            &game.data.join("config"),
        ] {
            std::fs::create_dir(path).unwrap();
        }
        std::fs::write(game.pack.join("pack.tsv"), "fixture").unwrap();
        let app = game.app.join("AppRun");
        std::fs::write(
            &app,
            r#"#!/bin/sh
set -eu
test "$1" = /pack
test "$2" = '/game/Game [0000000000000001].nup'
test "$(cat "$2")" = selected
test "$(ls -A /game)" = 'Game [0000000000000001].nup'
test -d /dev/input
test -z "$(ls -A /dev/input)"
if (echo changed >"$2") 2>/dev/null; then exit 45; fi
echo ok
"#,
        )
        .unwrap();
        std::fs::set_permissions(app, std::fs::Permissions::from_mode(0o700)).unwrap();
        for nested in [false, true] {
            let mount = tempfile::NamedTempFile::new_in("/tmp")
                .unwrap()
                .into_temp_path();
            let (mut command, file) = game.launch(&nup, Some(&mount)).unwrap();
            if nested {
                // A compositor can close inherited descriptors before launching the game.
                let mut wrapper = Command::new("/bin/sh");
                wrapper
                    .args(["-ec", r#"exec 8<&-; exec "$@""#, "display"])
                    .arg(command.get_program())
                    .args(command.get_args());
                command = wrapper;
            }
            let result =
                super::super::pad::isolate(command, None, Some((&file, &mount)), true, vec![])
                    .unwrap()
                    .output()
                    .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            assert_eq!(result.stdout, b"ok\n");
            assert_eq!(std::fs::read(&nup).unwrap(), source);
            assert_eq!(std::fs::metadata(&mount).unwrap().len(), 0);
        }
    }
}
