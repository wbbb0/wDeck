#![cfg(target_os = "linux")]

use async_io::Timer;
use futures_lite::future::block_on;
use serde_json::{json, Value};
use std::{
    env, fs,
    io::{self, BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use wdeck_performance::{self as perf, Event, Options, Profile, ProfileStatus, Settings};
use zbus::{connection::Builder, Connection};

const USER_NAME: &str = "com.steampowered.SteamOSManager1";
const USER_PATH: &str = "/com/steampowered/SteamOSManager1";
const ARMADA_NAME: &str = "org.armada.Power";
const ARMADA_PATH: &str = "/org/armada/Power";
const READER_TEST: &str = "performance_profiles_on_private_buses";
const CHILD_CASE: &str = "WDECK_PROFILE_TEST_CASE";
const CHILD_JOURNAL: &str = "WDECK_PROFILE_TEST_JOURNAL";

struct Bus {
    server: Child,
    address: String,
}
impl Bus {
    fn start() -> io::Result<Self> {
        let mut server = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .spawn()?;
        let mut address = String::new();
        BufReader::new(server.stdout.take().unwrap()).read_line(&mut address)?;
        assert!(address.starts_with("unix:"));
        Ok(Self {
            server,
            address: address.trim().into(),
        })
    }

    fn connect(&self) -> Connection {
        block_on(Builder::address(self.address.as_str()).unwrap().build()).unwrap()
    }

    fn id(&self) -> String {
        block_on(async {
            self.connect()
                .call_method(
                    Some("org.freedesktop.DBus"),
                    "/org/freedesktop/DBus",
                    Some("org.freedesktop.DBus"),
                    "GetId",
                    &(),
                )
                .await
                .unwrap()
                .body()
                .deserialize()
                .unwrap()
        })
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

#[derive(Clone)]
struct Service(Arc<Mutex<Fixture>>);

struct Fixture {
    current: String,
    read_delay: Duration,
    reading: Option<PathBuf>,
    write_delay: Duration,
    ignore_write: bool,
    reject_write: bool,
    writes: Vec<String>,
}

impl Service {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Fixture {
            current: "Balanced".into(),
            read_delay: Duration::ZERO,
            reading: None,
            write_delay: Duration::ZERO,
            ignore_write: false,
            reject_write: false,
            writes: Vec::new(),
        })))
    }

    fn serve(&self, bus: &Bus, name: &'static str, path: &'static str) -> Connection {
        block_on(
            Builder::address(bus.address.as_str())
                .unwrap()
                .name(name)
                .unwrap()
                .serve_at(path, self.clone())
                .unwrap()
                .build(),
        )
        .unwrap()
    }

    fn values(&self) -> (String, Vec<String>) {
        let state = self.0.lock().unwrap();
        (state.current.clone(), state.writes.clone())
    }
}

#[zbus::interface(name = "com.steampowered.SteamOSManager1.PerformanceProfile1")]
impl Service {
    #[zbus(property(emits_changed_signal = "false"))]
    async fn performance_profile(&self) -> String {
        let (delay, reading) = {
            let fixture = self.0.lock().unwrap();
            (fixture.read_delay, fixture.reading.clone())
        };
        if let Some(path) = reading {
            fs::write(path, b"").unwrap();
        }
        if !delay.is_zero() {
            Timer::after(delay).await;
        }
        self.0.lock().unwrap().current.clone()
    }

    #[zbus(property)]
    fn available_performance_profiles(&self) -> Vec<&str> {
        vec!["Eco", "Balanced", "Performance"]
    }

    #[zbus(property)]
    async fn set_performance_profile(&self, profile: String) -> zbus::fdo::Result<()> {
        let delay = self.0.lock().unwrap().write_delay;
        if !delay.is_zero() {
            Timer::after(delay).await;
        }
        let mut state = self.0.lock().unwrap();
        if state.reject_write {
            return Err(zbus::fdo::Error::AccessDenied(
                "fixture rejects profile".into(),
            ));
        }
        if !state.ignore_write {
            state.current.clone_from(&profile);
        }
        state.writes.push(profile);
        Ok(())
    }
}

struct OtherService;

#[zbus::interface(name = "org.armada.Test")]
impl OtherService {
    fn ready(&self) -> bool {
        true
    }
}

fn bind(command: &mut Command, platform: &str, session: &Bus, system: &Bus) {
    command
        .env("WDECK_PLATFORM", platform)
        .env("DBUS_SESSION_BUS_ADDRESS", &session.address)
        .env("DBUS_SYSTEM_BUS_ADDRESS", &system.address)
        .env_remove("WDECK_FPS_EXCLUSIVE")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY");
}

fn worker(platform: &str, case: &str, journal: &Path, session: &Bus, system: &Bus) {
    let mut command = Command::new(env::current_exe().unwrap());
    bind(&mut command, platform, session, system);
    let output = command
        .args(["--exact", READER_TEST, "--nocapture"])
        .env(CHILD_CASE, case)
        .env(CHILD_JOURNAL, journal)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{case}: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn restore(journal: &Path, session: &Bus, system: &Bus) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_wdeck-performance-recover"));
    bind(&mut command, "armada-aarch64", session, system);
    command.arg(journal).output().unwrap()
}

fn read(journal: &Path) -> Value {
    serde_json::from_slice(&fs::read(journal).unwrap()).unwrap()
}

fn child_worker(case: &str, journal: PathBuf) {
    let worker = perf::spawn(Options::from_environment(journal.clone(), false)).unwrap();
    let receive = || worker.events.recv_timeout(Duration::from_secs(4)).unwrap();
    let started = Instant::now();
    worker.commands.send(perf::Command::Probe).unwrap();
    assert!(matches!(receive(), Event::Capabilities(_)));
    let event = receive();
    if case == "reconnect" {
        assert!(matches!(
            event,
            Event::Profiles {
                generation: 1,
                status: ProfileStatus::Unavailable,
                ..
            }
        ));
        fs::write(journal.with_extension("unavailable"), b"").unwrap();
        assert!(matches!(
            receive(),
            Event::Profiles {
                generation: 2,
                status: ProfileStatus::Ready {
                    current: Profile::Balanced,
                    ..
                },
                reapply: true,
            }
        ));
        return;
    }
    let generation = match event {
        Event::Profiles {
            status: ProfileStatus::Unavailable,
            ..
        } if case == "unavailable" => {
            assert!(started.elapsed() < Duration::from_secs(2));
            return;
        }
        Event::Profiles {
            status: ProfileStatus::Unsupported,
            ..
        } if case == "unsupported" => return,
        Event::Profiles {
            generation,
            status: ProfileStatus::Ready { current, profiles },
            reapply: true,
        } => {
            assert_eq!(profiles, Profile::ALL);
            assert_eq!(current, Profile::Balanced);
            generation
        }
        _ => panic!("unexpected profile result {event:?}"),
    };
    let target = if case == "mismatch-existing" {
        Profile::Performance
    } else {
        Profile::Eco
    };
    let slow = matches!(case, "slow" | "slow-success");
    if slow {
        fs::write(journal.with_extension("ready"), b"").unwrap();
        let until = Instant::now() + Duration::from_secs(3);
        while !journal.with_extension("slow-fixture").exists() {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    let sent = Instant::now();
    let apply = |command_generation, profile| perf::Command::Apply {
        generation: command_generation,
        profile_generation: Some(generation),
        target: None,
        settings: Settings {
            profile: Some(profile),
            frame_limit: None,
        },
    };
    let mut failed_generation = 1;
    if case == "mismatch-existing" {
        worker.commands.send(apply(1, Profile::Eco)).unwrap();
        assert!(matches!(receive(), Event::Applied { .. }));
        fs::write(journal.with_extension("lease-ready"), b"").unwrap();
        wait_for(&journal.with_extension("mismatch-fixture"));
        failed_generation = 2;
    }
    worker
        .commands
        .send(apply(failed_generation, target))
        .unwrap();
    if slow {
        let until = Instant::now() + Duration::from_secs(2);
        while !journal.with_extension("reading").exists() {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(10));
        }
        worker.commands.send(apply(2, Profile::Balanced)).unwrap();
        worker
            .commands
            .send(apply(3, Profile::Performance))
            .unwrap();
        worker
            .commands
            .send(perf::Command::Fan(perf::fan::Request {
                ticket: 4,
                lease: 1,
                action: perf::fan::Action::Renew { epoch: 1 },
            }))
            .unwrap();
        if case == "slow-success" {
            assert!(matches!(
                receive(),
                Event::Applied {
                    generation: 1,
                    state: perf::State {
                        profile: Some(Profile::Eco),
                        ..
                    },
                }
            ));
        } else {
            assert!(
                matches!(receive(), Event::Error { generation: Some(1), message } if message.contains("operation deadline"))
            );
            assert!(matches!(
                receive(),
                Event::Profiles {
                    status: ProfileStatus::Unavailable,
                    ..
                }
            ));
        }
        let next = receive();
        assert!(
            matches!(next, Event::Fan(perf::fan::Reply { ticket: 4, .. })),
            "fan request must precede queued writes, got {next:?} at {:?}",
            sent.elapsed(),
        );
        assert!(
            sent.elapsed() < Duration::from_millis(1000),
            "queued fan request exceeded the audition window"
        );
        if case == "slow-success" {
            assert!(matches!(
                receive(),
                Event::Applied {
                    generation: 3,
                    state: perf::State {
                        profile: Some(Profile::Performance),
                        ..
                    },
                }
            ));
        } else {
            assert!(matches!(
                receive(),
                Event::Error {
                    generation: Some(3),
                    ..
                }
            ));
        }
        std::process::exit(0);
    }
    match case {
        "success" => assert!(matches!(
            receive(),
            Event::Applied {
                state: perf::State {
                    profile: Some(Profile::Eco),
                    ..
                },
                ..
            }
        )),
        "late" | "mismatch" | "mismatch-online" | "mismatch-existing" | "reject" => {
            let Event::Error {
                message,
                generation: Some(reported_generation),
            } = receive()
            else {
                panic!("missing transaction error")
            };
            assert_eq!(reported_generation, failed_generation);
            assert!(matches!(
                receive(),
                Event::Profiles {
                    status: ProfileStatus::Unavailable,
                    reapply: false,
                    ..
                }
            ));
            let expected = match case {
                "late" => "operation deadline",
                "reject" => "fixture rejects profile",
                _ => "readback differs",
            };
            assert!(message.contains(expected), "{message}");
            assert!(started.elapsed() < Duration::from_secs(2));
        }
        _ => panic!("unknown test case {case}"),
    }
    if case == "mismatch-online" {
        fs::write(journal.with_extension("failed"), b"").unwrap();
        assert!(matches!(
            receive(),
            Event::Profiles {
                status: ProfileStatus::Ready {
                    current: Profile::Eco,
                    ..
                },
                reapply: false,
                ..
            }
        ));
        assert!(!journal.exists());
    }
    // Simulate sudden session exit. The supervisor must recover without this worker.
    std::process::exit(0);
}

fn wait_for(path: &Path) {
    let until = Instant::now() + Duration::from_secs(4);
    while !path.exists() {
        assert!(
            Instant::now() < until,
            "worker did not create {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn wait_for_profile(service: &Service, profile: &str) {
    let until = Instant::now() + Duration::from_secs(4);
    while service.values().0 != profile {
        assert!(Instant::now() < until, "fixture did not apply {profile}");
        std::thread::sleep(Duration::from_millis(15));
    }
}

#[test]
fn performance_profiles_on_private_buses() {
    if let Ok(case) = env::var(CHILD_CASE) {
        child_worker(&case, env::var_os(CHILD_JOURNAL).unwrap().into());
        return;
    }
    let session = match Bus::start() {
        Ok(bus) => bus,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            eprintln!("skipping private profile bus fixture without dbus-daemon");
            return;
        }
        Err(error) => panic!("starting private session bus: {error}"),
    };
    let system = Bus::start().unwrap();
    let files = tempfile::tempdir().unwrap();
    let journal = files.path().join("performance.json");

    let forwarding = Service::new();
    forwarding.0.lock().unwrap().read_delay = Duration::from_secs(3);
    let forwarding_owner = forwarding.serve(&session, USER_NAME, USER_PATH);
    let native = Service::new();
    let native_owner = native.serve(&system, ARMADA_NAME, ARMADA_PATH);

    worker("steamos-test", "unavailable", &journal, &session, &system);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let until = Instant::now() + Duration::from_secs(4);
            while !journal.with_extension("unavailable").exists() {
                assert!(
                    Instant::now() < until,
                    "worker did not report the transient outage"
                );
                std::thread::sleep(Duration::from_millis(15));
            }
            forwarding.0.lock().unwrap().read_delay = Duration::ZERO;
        });
        worker("steamos-test", "reconnect", &journal, &session, &system);
    });
    worker("armada-aarch64", "success", &journal, &session, &system);
    let record = read(&journal);
    assert_eq!(record["schema"], 2);
    assert_eq!(record["power"]["authority"]["endpoint"], "armada");
    assert_eq!(
        record["power"]["authority"]["owner"],
        native_owner.unique_name().unwrap().as_str()
    );
    assert_eq!(native.values(), ("Eco".into(), vec!["Eco".into()]));
    let result = restore(&journal, &session, &system);
    assert!(result.status.success(), "{:?}", result);
    assert!(!journal.exists());
    assert_eq!(
        native.values(),
        ("Balanced".into(), vec!["Eco".into(), "Balanced".into()])
    );
    assert!(forwarding.values().1.is_empty());

    native.0.lock().unwrap().reject_write = true;
    worker("armada-aarch64", "reject", &journal, &session, &system);
    assert!(!journal.exists());
    {
        let mut state = native.0.lock().unwrap();
        state.reject_write = false;
        state.current = "Eco".into();
    }
    assert!(restore(&journal, &session, &system).status.success());
    assert_eq!(native.values().0, "Eco");
    native.0.lock().unwrap().current = "Balanced".into();

    native.0.lock().unwrap().ignore_write = true;
    std::thread::scope(|scope| {
        scope.spawn(|| {
            wait_for(&journal.with_extension("failed"));
            native.0.lock().unwrap().current = "Eco".into();
        });
        worker(
            "armada-aarch64",
            "mismatch-online",
            &journal,
            &session,
            &system,
        );
    });
    assert_eq!(native.values().0, "Eco");
    {
        let mut state = native.0.lock().unwrap();
        state.ignore_write = false;
        state.current = "Balanced".into();
    }
    let earlier_lease = std::thread::scope(|scope| {
        let save = scope.spawn(|| {
            wait_for(&journal.with_extension("lease-ready"));
            let earlier = fs::read(&journal).unwrap();
            native.0.lock().unwrap().ignore_write = true;
            fs::write(journal.with_extension("mismatch-fixture"), b"").unwrap();
            earlier
        });
        worker(
            "armada-aarch64",
            "mismatch-existing",
            &journal,
            &session,
            &system,
        );
        save.join().unwrap()
    });
    assert_eq!(fs::read(&journal).unwrap(), earlier_lease);
    {
        let mut state = native.0.lock().unwrap();
        state.ignore_write = false;
        state.current = "Performance".into();
    }
    assert!(restore(&journal, &session, &system).status.success());
    assert_eq!(native.values().0, "Performance");
    assert!(!journal.exists());
    native.0.lock().unwrap().current = "Balanced".into();

    let success = files.path().join("slow-success.json");
    let previous_writes = native.values().1.len();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            wait_for(&success.with_extension("ready"));
            {
                let mut state = native.0.lock().unwrap();
                state.read_delay = Duration::from_millis(200);
                state.reading = Some(success.with_extension("reading"));
            }
            fs::write(success.with_extension("slow-fixture"), b"").unwrap();
        });
        worker(
            "armada-aarch64",
            "slow-success",
            &success,
            &session,
            &system,
        );
    });
    assert_eq!(
        &native.values().1[previous_writes..],
        ["Eco", "Performance"]
    );
    {
        let mut state = native.0.lock().unwrap();
        state.read_delay = Duration::ZERO;
        state.reading = None;
    }
    assert!(restore(&success, &session, &system).status.success());
    assert_eq!(native.values().0, "Balanced");

    std::thread::scope(|scope| {
        scope.spawn(|| {
            wait_for(&journal.with_extension("ready"));
            {
                let mut state = native.0.lock().unwrap();
                state.read_delay = Duration::from_millis(200);
                state.reading = Some(journal.with_extension("reading"));
                state.write_delay = Duration::from_millis(950);
            }
            fs::write(journal.with_extension("slow-fixture"), b"").unwrap();
        });
        worker("armada-aarch64", "slow", &journal, &session, &system);
    });
    assert!(read(&journal)["power"]["pending"].as_bool().unwrap());
    wait_for_profile(&native, "Eco");
    {
        let mut state = native.0.lock().unwrap();
        state.read_delay = Duration::ZERO;
        state.reading = None;
        state.write_delay = Duration::ZERO;
    }
    assert!(restore(&journal, &session, &system).status.success());
    assert_eq!(native.values().0, "Balanced");

    native.0.lock().unwrap().write_delay = Duration::from_secs(3);
    worker("armada-aarch64", "late", &journal, &session, &system);
    assert_eq!(read(&journal)["power"]["pending"], true);
    assert!(!restore(&journal, &session, &system).status.success());
    assert!(journal.exists());
    let until = Instant::now() + Duration::from_secs(3);
    while native.values().0 != "Eco" {
        assert!(
            Instant::now() < until,
            "fixture did not complete its late write"
        );
        std::thread::sleep(Duration::from_millis(15));
    }
    native.0.lock().unwrap().write_delay = Duration::ZERO;
    assert!(restore(&journal, &session, &system).status.success());
    assert!(!journal.exists());
    assert_eq!(native.values().0, "Balanced");

    worker("armada-aarch64", "success", &journal, &session, &system);
    let before_restore = native.values().1.len();
    native.0.lock().unwrap().write_delay = Duration::from_secs(4);
    assert!(!restore(&journal, &session, &system).status.success());
    let restoring = read(&journal);
    assert_eq!(restoring["power"]["pending"], true);
    assert_eq!(restoring["power"]["restoring"], true);
    let pending_restore = fs::read(&journal).unwrap();
    assert!(!restore(&journal, &session, &system).status.success());
    assert_eq!(fs::read(&journal).unwrap(), pending_restore);
    {
        let mut state = native.0.lock().unwrap();
        state.current = "Performance".into();
        assert_eq!(state.writes.len(), before_restore);
    }
    assert!(!restore(&journal, &session, &system).status.success());
    assert_eq!(fs::read(&journal).unwrap(), pending_restore);
    let until = Instant::now() + Duration::from_secs(5);
    while native.values().0 != "Balanced" {
        assert!(
            Instant::now() < until,
            "fixture did not complete its late restoration"
        );
        std::thread::sleep(Duration::from_millis(15));
    }
    native.0.lock().unwrap().write_delay = Duration::ZERO;
    assert!(restore(&journal, &session, &system).status.success());
    assert!(!journal.exists());
    assert_eq!(native.values().1.len(), before_restore + 1);

    worker("armada-aarch64", "success", &journal, &session, &system);
    let previous_record = fs::read(&journal).unwrap();
    block_on(native_owner.release_name(ARMADA_NAME)).unwrap();
    let wrong_interface = block_on(
        Builder::address(system.address.as_str())
            .unwrap()
            .name(ARMADA_NAME)
            .unwrap()
            .serve_at(ARMADA_PATH, OtherService)
            .unwrap()
            .build(),
    )
    .unwrap();
    worker(
        "armada-aarch64",
        "unsupported",
        &files.path().join("other.json"),
        &session,
        &system,
    );
    block_on(wrong_interface.release_name(ARMADA_NAME)).unwrap();
    let replacement = Service::new();
    replacement.0.lock().unwrap().current = "Eco".into();
    let replacement_owner = replacement.serve(&system, ARMADA_NAME, ARMADA_PATH);
    let failure = restore(&journal, &session, &system);
    assert!(!failure.status.success());
    assert!(String::from_utf8_lossy(&failure.stderr).contains("owner or bus no longer matches"));
    assert_eq!(fs::read(&journal).unwrap(), previous_record);
    assert_eq!(replacement.values(), ("Eco".into(), Vec::new()));

    // A unique name alone can be reused when a bus is replaced.
    let mut reused_owner = read(&journal);
    reused_owner["power"]["authority"]["owner"] =
        json!(replacement_owner.unique_name().unwrap().as_str());
    reused_owner["power"]["authority"]["bus"] = json!(session.id());
    let wrong_bus = serde_json::to_vec(&reused_owner).unwrap();
    fs::write(&journal, &wrong_bus).unwrap();
    assert!(!restore(&journal, &session, &system).status.success());
    assert_eq!(fs::read(&journal).unwrap(), wrong_bus);
    assert!(replacement.values().1.is_empty());

    {
        let mut state = forwarding.0.lock().unwrap();
        state.read_delay = Duration::ZERO;
        state.current = "Eco".into();
    }
    fs::write(&journal, serde_json::to_vec(&json!({
        "schema": 1,
        "frames": null,
        "power": {
            "authority": { "bus": session.id(), "owner": forwarding_owner.unique_name().unwrap().as_str() },
            "original": "balanced",
            "value": "eco",
            "prior": null
        }
    })).unwrap()).unwrap();
    assert!(restore(&journal, &session, &system).status.success());
    assert!(!journal.exists());
    assert_eq!(
        forwarding.values(),
        ("Balanced".into(), vec!["Balanced".into()])
    );
    assert!(replacement.values().1.is_empty());
}
