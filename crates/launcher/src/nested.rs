use crate::{
    game::{executable, sanitize_environment},
    LauncherError, Result,
};
use std::{
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use wdeck_performance::{LaunchGraphics, NestedCapabilities};

#[derive(Eq, PartialEq)]
pub struct NestedWindows {
    pub display: String,
    pub owners: Vec<crate::ProcessIdentity>,
}

/// The inner display comes from our own live subreaper, never a title,
/// game-supplied path, or an arbitrary process exporting a run token.
pub(crate) fn windows(run: &crate::RunIdentity, host: &Path) -> Result<NestedWindows> {
    use crate::process::{environment, is_descendant, snapshot, GAME_TOKEN};
    let processes = snapshot()?;
    let denied = LauncherError::ProcessUnavailable;
    let root = processes
        .get(&run.root.pid)
        .filter(|p| p.identity == run.root && !p.dead())
        .ok_or(denied.clone())?;
    let mut hosts = processes.values().filter(|p| {
        !p.dead()
            && p.identity != root.identity
            && is_descendant(&processes, p, run.root)
            && p.exe().as_deref() == Some(host)
    });
    let service = hosts.next().ok_or(denied.clone())?;
    if hosts.next().is_some() {
        return Err(denied);
    }
    let env = environment(service).ok_or(denied.clone())?;
    let token = run.run_id.to_string();
    let outer = std::env::var("DISPLAY").map_err(|_| denied.clone())?;
    let display = env
        .get("DISPLAY")
        .filter(|d| x11_display(d) && d.split('.').next() != outer.split('.').next())
        .ok_or(denied.clone())?;
    if !env.matches(GAME_TOKEN, &token) || !crate::process::same_process(root.identity) {
        return Err(denied);
    }
    let owners: Vec<_> = processes
        .values()
        .filter(|p| {
            !p.dead()
                && p.identity != service.identity
                && is_descendant(&processes, p, service.identity)
        })
        .map(|p| p.identity)
        .collect();
    if owners.is_empty() || !crate::process::same_process(service.identity) {
        return Err(denied);
    }
    Ok(NestedWindows {
        display: display.to_owned(),
        owners,
    })
}

/// Probe by the same rules used at launch. Absence is an availability result.
pub fn nested_capabilities() -> NestedCapabilities {
    if host_program().is_err() {
        return NestedCapabilities::default();
    }
    let Ok(path) = executable(Path::new("/usr/bin/gamescope")) else {
        return NestedCapabilities::default();
    };
    let Ok(help) = read_help(&path) else {
        return NestedCapabilities::default();
    };
    let available = Nested::from_help(path, &help, &LaunchGraphics::default(), 1920, 1080).is_ok();
    NestedCapabilities::from_help(&help, available)
}

pub(crate) fn host_program() -> Result<PathBuf> {
    let path = std::env::current_exe()
        .map_err(|_| LauncherError::GraphicsUnavailable)?
        .with_file_name("wdeck-game-host");
    let actual = executable(&path).map_err(|_| LauncherError::GraphicsUnavailable)?;
    if path != actual {
        return Err(LauncherError::GraphicsUnavailable);
    }
    Ok(path)
}

pub(crate) struct Nested {
    path: PathBuf,
    args: Vec<String>,
}

impl Nested {
    pub(crate) fn probe(graphics: &LaunchGraphics, width: u32, height: u32) -> Result<Self> {
        let display = std::env::var("DISPLAY").map_err(|_| LauncherError::GraphicsUnavailable)?;
        if !x11_display(&display) {
            return Err(LauncherError::GraphicsUnavailable);
        }
        let path = executable(Path::new("/usr/bin/gamescope"))
            .map_err(|_| LauncherError::GraphicsUnavailable)?;
        let help = read_help(&path)?;
        Self::from_help(path, &help, graphics, width, height)
    }

    fn from_help(
        path: PathBuf,
        help: &str,
        graphics: &LaunchGraphics,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        let mut lines = help.lines();
        let backend_line = lines
            .find(|line| line.trim_start().starts_with("--backend"))
            .ok_or(LauncherError::GraphicsUnavailable)?;
        let sdl_backend = backend_line.contains(" sdl")
            || lines
                .take_while(|line| line.starts_with("    ") && !line.trim_start().starts_with('-'))
                .any(|line| line.trim_start().starts_with("sdl =>"));
        let fullscreen = help
            .lines()
            .any(|line| line.trim_start().starts_with("-f, --fullscreen"));
        let capabilities = NestedCapabilities::from_help(help, sdl_backend && fullscreen);
        if !sdl_backend || !fullscreen {
            return Err(LauncherError::GraphicsUnavailable);
        }
        if !(256..=16384).contains(&width)
            || !(256..=16384).contains(&height)
            || !capabilities.render_size
        {
            return Err(LauncherError::InvalidGraphics);
        }
        let mut args = vec!["--backend".into(), "sdl".into(), "-f".into()];
        if graphics.render_percent.is_none() {
            args.extend([
                "-W".into(),
                width.to_string(),
                "-H".into(),
                height.to_string(),
            ]);
        }
        args.extend(
            graphics
                .arguments(&capabilities, width, height)
                .map_err(|_| LauncherError::InvalidGraphics)?,
        );
        Ok(Self { path, args })
    }

    pub(crate) fn wrap(self, host: &Path, inner: Command) -> Command {
        let mut command = Command::new(self.path);
        command
            .args(self.args)
            .arg("--")
            .arg(host)
            .arg(inner.get_program())
            .args(inner.get_args());
        for (key, value) in inner.get_envs() {
            if let Some(value) = value {
                command.env(key, value);
            } else {
                command.env_remove(key);
            }
        }
        for (key, _) in std::env::vars_os() {
            if key
                .to_str()
                .is_some_and(|key| key.starts_with("gamescope_") || key.starts_with("GAMESCOPE_"))
            {
                command.env_remove(key);
            }
        }
        command
            .env("SDL_VIDEODRIVER", "x11")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("ENABLE_GAMESCOPE_WSI");
        command
    }
}

fn x11_display(display: &str) -> bool {
    display.strip_prefix(':').is_some_and(|value| {
        !value.is_empty()
            && value.len() <= 12
            && value.split('.').count() <= 2
            && value
                .split('.')
                .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
    })
}

fn read_help(path: &Path) -> Result<String> {
    const MAX_HELP: u64 = 128 * 1024;
    let mut command = Command::new(path);
    sanitize_environment(&mut command);
    command
        .arg("--help")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .map_err(|_| LauncherError::GraphicsUnavailable)?;
    let (sender, receiver) = mpsc::channel();
    let collect = |pipe: Box<dyn Read + Send>, sender: mpsc::Sender<Option<Vec<u8>>>| {
        thread::spawn(move || {
            let mut bytes = Vec::new();
            let ok = pipe.take(MAX_HELP + 1).read_to_end(&mut bytes).is_ok();
            let _ = sender.send((ok && bytes.len() <= MAX_HELP as usize).then_some(bytes));
        });
    };
    if let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) {
        collect(Box::new(stdout), sender.clone());
        collect(Box::new(stderr), sender);
    } else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(LauncherError::GraphicsUnavailable);
    }
    let limit = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < limit => thread::sleep(Duration::from_millis(20)),
            _ => {
                #[cfg(unix)]
                unsafe {
                    libc::kill(-(child.id() as i32), libc::SIGKILL);
                }
                let _ = child.kill();
                let _ = child.wait();
                return Err(LauncherError::GraphicsUnavailable);
            }
        }
    }
    let mut output = Vec::new();
    for _ in 0..2 {
        let stream = receiver
            .recv_timeout(limit.saturating_duration_since(Instant::now()))
            .ok()
            .flatten()
            .ok_or(LauncherError::GraphicsUnavailable)?;
        output.extend(stream);
        output.push(b'\n');
    }
    String::from_utf8(output).map_err(|_| LauncherError::GraphicsUnavailable)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wdeck_performance::{Filter, Scaler};

    #[test]
    fn wraps_only_with_verified_nested_sdl_backend_and_keeps_inner_argv() {
        let help = "  -W, --output-width\n  -H, --output-height\n  -w, --nested-width\n  -h, --nested-height\n  -f, --fullscreen\n  --backend select rendering backend\n    sdl => use SDL backend\n  -S, --scaler (auto, fit)\n  -F, --filter (linear, nearest)";
        let config = LaunchGraphics {
            render_percent: Some(75),
            scaler: Some(Scaler::Fit),
            filter: Some(Filter::Nearest),
        };
        let scope =
            Nested::from_help("/usr/bin/gamescope".into(), help, &config, 1920, 1080).unwrap();
        let mut inner = Command::new("/usr/bin/java");
        inner
            .args([
                "-jar",
                "/tmp/検証 game.jar",
                "--backend",
                "does not change compositor",
            ])
            .env("STEAM_COMPAT_DATA_PATH", "/prefix/uuid");
        let command = scope.wrap(Path::new("/test/wdeck-game-host"), inner);
        let args = command
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            args,
            [
                "--backend",
                "sdl",
                "-f",
                "-w",
                "1440",
                "-h",
                "810",
                "-W",
                "1920",
                "-H",
                "1080",
                "-S",
                "fit",
                "-F",
                "nearest",
                "--",
                "/test/wdeck-game-host",
                "/usr/bin/java",
                "-jar",
                "/tmp/検証 game.jar",
                "--backend",
                "does not change compositor"
            ]
        );
        assert!(command
            .get_envs()
            .any(|(key, value)| key == "STEAM_COMPAT_DATA_PATH"
                && value.is_some_and(|value| value == "/prefix/uuid")));
        assert!(Nested::from_help(
            "/usr/bin/gamescope".into(),
            &help.replace("sdl =>", "drm =>"),
            &config,
            1920,
            1080
        )
        .is_err());
        assert!(!x11_display("remote:0"));
        assert!(x11_display(":12.0"));
    }
}
