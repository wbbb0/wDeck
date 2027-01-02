use super::*;
use std::{os::unix::net::UnixDatagram, process::Command};
use wdeck_proxy::{Scope, Settings};

#[test]
fn desktop_launch_keeps_the_x11_session_route_and_run_identity() -> anyhow::Result<()> {
    // Exercise the command prepared by Start::Desktop, including the real
    // GIO handoff, without changing the test runner's XDG directories.
    const CHILD: &str = "WD_DESKTOP_FIXTURE";
    let Some(home) = std::env::var_os(CHILD) else {
        let home = tempfile::tempdir()?;
        let thread = thread::current();
        let result = Command::new(std::env::current_exe()?)
            .args(["--exact", thread.name().unwrap()])
            .env_clear()
            .env(CHILD, home.path())
            .env("HOME", home.path())
            .env("XDG_DATA_HOME", home.path())
            .env("XDG_DATA_DIRS", home.path())
            .env("XDG_CONFIG_HOME", home.path())
            .env("XDG_RUNTIME_DIR", home.path())
            .env("PATH", "/usr/bin:/bin")
            .env("DISPLAY", ":199")
            .env("XDG_SESSION_TYPE", "x11")
            .env("XAUTHORITY", "/fixture/xauth")
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/fixture/bus")
            .env("WAYLAND_DISPLAY", "gamescope-0")
            .env("WAYLAND_SOCKET", "17")
            .env("GAMESCOPE_WAYLAND_DISPLAY", "gamescope-primary")
            .env("GDK_BACKEND", "wayland")
            .env("QT_QPA_PLATFORM", "wayland")
            .env("MOZ_ENABLE_WAYLAND", "1")
            .env("QT_SCALE_FACTOR", "1.75")
            .env("STEAM_COMPAT_DATA_PATH", "/fixture/prefix")
            .env("https_proxy", "http://inherited.test:8080")
            .env("WDECK_APP_RUN_ID", "stale")
            .env("WDECK_FIXTURE_PARENT", "private")
            .output()?;
        assert!(
            result.status.success() && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
            "{result:?}"
        );
        return Ok(());
    };
    for key in [
        "HOME",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_DATA_DIRS",
        "XDG_RUNTIME_DIR",
    ] {
        assert_eq!(std::env::var_os(key).as_ref(), Some(&home), "{key}");
    }
    let paths = Paths::open()?;
    let root = &paths.home;
    let apps = root.join("applications");
    fs::create_dir(&apps)?;
    fs::write(
        apps.join("probe.desktop"),
        format!("[Desktop Entry]\nType=Application\nName=Probe\nExec=/usr/bin/python3 -I -B \"{}\" %u\n", root.join("probe.py").display()),
    )?;
    fs::write(
        root.join("probe.py"),
        r#"
import os, socket, sys
os.chdir(os.environ['HOME'])
with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as s:
    s.settimeout(5)
    s.bind(str(os.getpid()))
    s.sendto((str(os.getpid()) + " " + " ".join(sys.argv[1:])).encode(), 'ready')
    s.recv(1)
"#,
    )?;
    let socket = UnixDatagram::bind(root.join("ready"))?;
    let timeout = Duration::from_secs(5);
    socket.set_read_timeout(Some(timeout))?;
    let app = wdeck_browse::scan_apps()
        .into_iter()
        .find(|a| a.id == "probe.desktop")
        .unwrap();
    for proxy in [None, Some("http://proxy.test:7890")] {
        let runtime = Runtime::spawn(paths.clone(), None);
        let mut settings = Settings::legacy();
        if let Some(url) = proxy {
            let id = settings.put_profile(None, "fixture", url)?;
            settings.assign(Scope::System, Some(&id))?;
        }
        fs::write(
            root.join("wdeck/proxy.json"),
            serde_json::to_vec(&settings)?,
        )?;
        let url = url::Url::parse("https://example.org/firefox.xpi")?;
        let page = |existing| {
            Some(InstallPage {
                url: url.clone(),
                existing,
            })
        };
        let cold = if proxy.is_some() { page(None) } else { None };
        runtime
            .requests
            .send(Start::Desktop(app.clone(), Instant::now() + timeout, cold))?;
        let receive = |expected: &str| -> anyhow::Result<u32> {
            let mut bytes = [0; 128];
            let n = socket.recv(&mut bytes)?;
            let (pid, arg) = std::str::from_utf8(&bytes[..n])?.split_once(' ').unwrap();
            assert_eq!(arg, expected);
            Ok(pid.parse()?)
        };
        let pid = receive(if proxy.is_some() { url.as_str() } else { "" })?;
        let id = launch::inspect_process(pid)?;
        let env = fs::read_to_string(format!("/proc/{pid}/environ"))?;
        let value = |key: &str| {
            env.split('\0')
                .find_map(|pair| pair.strip_prefix(key)?.strip_prefix('='))
        };
        let token = desktop_token(id).unwrap();
        runtime.observe_windows(vec![id]);
        let Update::DesktopRun {
            task,
            run: Some(run),
        } = runtime.messages.recv_timeout(timeout)?
        else {
            anyhow::bail!("desktop did not acquire its observed process");
        };
        // A stale request must not replace the observed run. The next request
        // must hand off exactly one URL and keep the same run marker.
        runtime.requests.send(Start::Desktop(
            app.clone(),
            Instant::now() + timeout,
            page(Some(Uuid::new_v4())),
        ))?;
        assert!(matches!(
            runtime.messages.recv_timeout(timeout)?,
            Update::Warning(_)
        ));
        runtime.requests.send(Start::Desktop(
            app.clone(),
            Instant::now() + timeout,
            page(Some(token)),
        ))?;
        let forwarded = receive(url.as_str())?;
        assert_ne!(forwarded, pid);
        assert_eq!(
            desktop_token(launch::inspect_process(forwarded)?),
            Some(token)
        );
        socket.send_to(b"done", root.join(forwarded.to_string()))?;
        socket.send_to(b"done", root.join(pid.to_string()))?;
        runtime.drain_for_switch()?;
        assert_eq!(task, "app:probe.desktop");
        assert_eq!(run.token, token);
        assert_eq!(run.members, [id]);
        for key in [
            "WAYLAND_DISPLAY",
            "WAYLAND_SOCKET",
            "GAMESCOPE_WAYLAND_DISPLAY",
            "WDECK_FIXTURE_PARENT",
        ] {
            assert_eq!(value(key), None, "{key}");
        }
        for (key, expected) in [
            ("DISPLAY", ":199"),
            ("XDG_SESSION_TYPE", "x11"),
            ("XAUTHORITY", "/fixture/xauth"),
            ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/fixture/bus"),
            ("GDK_BACKEND", "x11"),
            ("QT_QPA_PLATFORM", "xcb"),
            ("MOZ_ENABLE_WAYLAND", "0"),
            ("QT_SCALE_FACTOR", "1.75"),
            ("STEAM_COMPAT_DATA_PATH", "/fixture/prefix"),
            ("https_proxy", proxy.unwrap_or("http://inherited.test:8080")),
        ] {
            assert_eq!(value(key), Some(expected), "{key}");
        }
        assert_eq!(std::env::var("WAYLAND_DISPLAY")?, "gamescope-0");
    }
    Ok(())
}
