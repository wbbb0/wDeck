#![cfg(target_os = "linux")]

use std::{env, fs, path::Path, process::Command, time::Duration};
use wdeck_performance::{
    self as perf, Capabilities, Event, Filter, GameTarget, LaunchGraphics, NestedCapabilities,
    Options, Profile, Scaler, Settings,
};

const CASE: &str = "WDECK_TEST_ALLY_PERFORMANCE";
const JOURNAL: &[u8] = b"pre-existing recovery evidence";

#[test]
fn ally_keeps_session_protocol_and_leaves_recovery_untouched() {
    if let Some(journal) = env::var_os(CASE) {
        verify_worker(Path::new(&journal));
        return;
    }
    let work = tempfile::tempdir().unwrap();
    let journal = work.path().join("performance.json");
    fs::write(&journal, JOURNAL).unwrap();
    let child = Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "ally_keeps_session_protocol_and_leaves_recovery_untouched",
        ])
        .env("WDECK_PLATFORM", "gamescope-x86_64")
        .env("WDECK_FPS_EXCLUSIVE", "1")
        .env(CASE, &journal)
        .output()
        .unwrap();
    assert!(
        child.status.success(),
        "{}",
        String::from_utf8_lossy(&child.stdout)
    );
    let recover = Command::new(env!("CARGO_BIN_EXE_wdeck-performance-recover"))
        .arg(&journal)
        .arg("--exclusive-fps")
        .env("WDECK_PLATFORM", "gamescope-x86_64")
        .status()
        .unwrap();
    assert!(recover.success());
    assert_eq!(fs::read(&journal).unwrap(), JOURNAL);
    assert!(!journal.with_extension("lock").exists());
}

fn verify_worker(journal: &Path) {
    assert!(!perf::system_controls_supported());
    let mut options = Options::from_environment(journal.to_owned(), true);
    assert!(!options.exclusive_fps);
    options.exclusive_fps = true;
    let worker = perf::spawn(options).unwrap();
    let send = |command| worker.commands.send(command).unwrap();
    let receive = || worker.events.recv_timeout(Duration::from_secs(2)).unwrap();

    send(perf::Command::Probe);
    assert_eq!(receive(), Event::Capabilities(Capabilities::default()));
    send(perf::Command::CpuAcceleration(
        perf::CpuAcceleration::Sustained,
    ));
    assert_eq!(receive(), Event::CpuAcceleration(None));
    send(perf::Command::Apply {
        generation: 4,
        profile_generation: None,
        target: Some(GameTarget { app_id: 12 }),
        settings: Settings {
            frame_limit: Some(40),
            profile: Some(Profile::Balanced),
        },
    });
    assert!(matches!(
        receive(),
        Event::Error {
            generation: Some(4),
            ..
        }
    ));
    send(perf::Command::Measure {
        generation: 5,
        target: GameTarget { app_id: 12 },
        samples: 10,
    });
    assert!(matches!(
        receive(),
        Event::Error {
            generation: Some(5),
            ..
        }
    ));
    send(perf::Command::Restore);
    assert_eq!(receive(), Event::Restored);
    send(perf::Command::Shutdown);
    worker.thread.join().unwrap();

    let caps = NestedCapabilities::from_help("-w\n-h\n-W\n-H\n--scaler fit\n--filter fsr", true);
    let graphics = LaunchGraphics {
        render_percent: Some(75),
        scaler: Some(Scaler::Fit),
        filter: Some(Filter::Fsr),
    };
    assert_eq!(
        graphics.arguments(&caps, 1280, 720).unwrap(),
        ["-w", "960", "-h", "540", "-W", "1280", "-H", "720", "-S", "fit", "-F", "fsr"]
    );
}
