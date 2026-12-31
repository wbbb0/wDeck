use crate::{
    linux::{cpu, Backend, FrameAuthority, System},
    *,
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc,
    },
    thread,
    time::Instant,
};

mod profile;
use profile::ProfileLease;

const LEGACY_SCHEMA: u32 = 1;
const SCHEMA: u32 = 2;
static SERIAL: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, Deserialize, Serialize)]
struct FpsLease {
    authority: FrameAuthority,
    value: u32,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Journal {
    schema: u32,
    power: Option<ProfileLease>,
    frames: Option<FpsLease>,
}

impl Default for Journal {
    fn default() -> Self {
        Self {
            schema: LEGACY_SCHEMA,
            power: None,
            frames: None,
        }
    }
}

struct Store {
    _lock: File,
    path: PathBuf,
}

impl Store {
    fn open(path: PathBuf) -> io::Result<Self> {
        if !path.is_absolute() || path.file_name().is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "performance journal needs an absolute file path",
            ));
        }
        let parent = path.parent().expect("absolute file path has a parent");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
        let metadata = fs::metadata(parent)?;
        // geteuid reads effective process identity without retaining any caller data.
        if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o022 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "performance journal directory is writable by another user",
            ));
        }
        let lock_path = path.with_extension("lock");
        if lock_path == path {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "journal and lock paths must differ",
            ));
        }
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(lock_path)?;
        // The lock is tied to this open file and released when the worker exits.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { _lock: lock, path })
    }

    fn read(&self) -> Result<Journal, String> {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Journal::default()),
            Err(error) => return Err(format!("read performance recovery record: {error}")),
        };
        if !file
            .metadata()
            .map_err(|error| error.to_string())?
            .is_file()
        {
            return Err("performance journal is not a file".into());
        }
        let mut data = Vec::new();
        file.take(16 * 1024 + 1)
            .read_to_end(&mut data)
            .map_err(|error| error.to_string())?;
        if data.len() > 16 * 1024 {
            return Err("performance recovery record is too large".into());
        }
        let invalid = |error| format!("invalid performance recovery record: {error}");
        let document: serde_json::Value = serde_json::from_slice(&data).map_err(invalid)?;
        match document.get("schema").and_then(serde_json::Value::as_u64) {
            Some(schema) if schema == u64::from(LEGACY_SCHEMA) => {}
            Some(schema) if schema == u64::from(SCHEMA) => {
                if document.get("power").is_some_and(|power| !power.is_null())
                    && (document.pointer("/power/authority/endpoint").is_none()
                        || document.pointer("/power/pending").is_none()
                        || document.pointer("/power/restoring").is_none())
                {
                    return Err(
                        "performance recovery record is missing profile authority or write status"
                            .into(),
                    );
                }
            }
            _ => return Err("unsupported performance recovery record version".into()),
        }
        let journal: Journal = serde_json::from_value(document).map_err(invalid)?;
        if journal.schema == LEGACY_SCHEMA
            && journal
                .power
                .as_ref()
                .is_some_and(|lease| !lease.is_legacy())
        {
            return Err("legacy performance recovery record has a newer profile authority".into());
        }
        Ok(journal)
    }

    fn save(&self, journal: &Journal) -> Result<(), String> {
        self.save_atomic(journal)
            .map_err(|error| format!("save performance recovery record: {error}"))
    }

    fn save_atomic(&self, journal: &Journal) -> io::Result<()> {
        let directory = self.path.parent().expect("journal directory verified");
        if journal.power.is_none() && journal.frames.is_none() {
            match fs::remove_file(&self.path) {
                Ok(()) => return File::open(directory)?.sync_all(),
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error),
            }
        }
        let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
        let temp = directory.join(format!(".performance-{}-{serial}.tmp", std::process::id()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        let result = (|| {
            serde_json::to_writer(&mut file, journal).map_err(io::Error::other)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            fs::rename(&temp, &self.path)?;
            File::open(directory)?.sync_all()
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    }
}

struct Controller<B> {
    backend: B,
    store: Store,
    journal: Journal,
    frames_clean_start: bool,
    profiles: profile::Control,
    capabilities: Option<Capabilities>,
}

impl<B: Backend> Controller<B> {
    fn new(backend: B, store: Store) -> Result<Self, String> {
        let journal = store.read()?;
        Ok(Self {
            backend,
            store,
            profiles: profile::Control::new(journal.power.is_some()),
            journal,
            frames_clean_start: false,
            capabilities: None,
        })
    }

    fn probe_frames(&mut self) -> Capabilities {
        let mut capabilities = self.backend.capabilities();
        if self.journal.frames.is_none() && !self.backend.frames().is_ok_and(|(_, active)| !active)
        {
            capabilities.frame_limits.clear();
        }
        self.capabilities = Some(capabilities.clone());
        capabilities
    }

    fn apply(
        &mut self,
        profile_generation: Option<u64>,
        target: Option<GameTarget>,
        settings: Settings,
    ) -> Result<State, String> {
        if !self.frames_clean_start {
            self.restore_fps()?;
            self.frames_clean_start = true;
        }
        if target.is_none() && settings.frame_limit.is_some() {
            return Err("frame limits require a verified foreground game".into());
        }
        if let Some(fps) = settings.frame_limit {
            if !self
                .capabilities
                .clone()
                .unwrap_or_else(|| self.probe_frames())
                .frame_limits
                .contains(&fps)
            {
                return Err("requested frame limit is unsupported in this session".into());
            }
        }
        if let Some(target) = target.filter(|_| settings.frame_limit.is_some()) {
            self.backend.focus(target)?;
        }
        let profile = profile_generation.map_or(Ok(()), |generation| {
            self.apply_profile(generation, settings.profile)
        });
        let frames = self
            .apply_fps(target, settings.frame_limit)
            .map_err(|message| recovery_error(message, self.restore_fps()));
        combined_result(profile, frames)?;
        Ok(State {
            requested_fps: self.journal.frames.as_ref().map(|lease| lease.value),
            limiter_active: self.backend.frames().ok().map(|(_, active)| active),
            profile: self.profiles.current(),
        })
    }

    fn apply_fps(&mut self, target: Option<GameTarget>, fps: Option<u32>) -> Result<(), String> {
        if let (Some(target), Some(value)) = (target, fps) {
            self.backend.focus(target)?;
            let (authority, active) = self.backend.frames()?;
            match &self.journal.frames {
                Some(prior) if prior.authority != authority || !active => {
                    return Err("frame limiter ownership changed outside wDeck".into())
                }
                None if active => return Err("another client owns an active frame limiter".into()),
                Some(prior) if prior.value == value => return Ok(()),
                _ => (),
            }
            self.journal.frames = Some(FpsLease {
                authority: authority.clone(),
                value,
            });
            self.store.save(&self.journal)?;
            self.backend.set_fps(&authority, value)?;
            self.backend.focus(target)?;
        } else {
            self.restore_fps()?;
        }
        Ok(())
    }

    fn restore_fps(&mut self) -> Result<(), String> {
        let Some(lease) = &self.journal.frames else {
            return Ok(());
        };
        let (authority, active) = self.backend.frames()?;
        if authority != lease.authority {
            return Err("recorded compositor no longer matches".into());
        }
        if active {
            self.backend.set_fps(&authority, 0)?;
        }
        self.journal.frames = None;
        self.store.save(&self.journal)
    }

    fn restore(&mut self) -> Result<(), String> {
        let frame = self.restore_fps();
        let power = self.restore_profile();
        combined_result(frame, power)
    }
}

fn recovery_error(message: String, recovery: Result<(), String>) -> String {
    match recovery {
        Ok(()) => message,
        Err(recovery) => format!("{message}. Recovery remains pending: {recovery}"),
    }
}

fn combined_result(first: Result<(), String>, second: Result<(), String>) -> Result<(), String> {
    match (first, second) {
        (Ok(()), result) | (result, Ok(())) => result,
        (Err(first), Err(second)) => Err(format!("{first}. {second}")),
    }
}

const UNSUPPORTED_CONTROLS: &str = "System performance controls are unavailable on this platform";

fn stale_intent(
    current: Option<(u64, Option<GameTarget>)>,
    generation: u64,
    target: Option<GameTarget>,
) -> bool {
    current.is_some_and(|(last, old)| generation < last || generation == last && target != old)
}

// Adjacent Apply commands can replace an intent that has not started. Service
// time-sensitive fan requests before starting that intent, without crossing a
// restore or any other queue boundary.
fn schedule_apply(
    mut command: Command,
    queue: &Receiver<Command>,
    deferred: &mut Option<Command>,
    current: Option<(u64, Option<GameTarget>)>,
) -> Command {
    for _ in 0..64 {
        let Command::Apply {
            generation, target, ..
        } = command
        else {
            break;
        };
        if stale_intent(current, generation, target) {
            break;
        }
        match queue.try_recv() {
            Ok(
                next @ Command::Apply {
                    generation: newer,
                    target: next_target,
                    ..
                },
            ) => {
                if newer > generation || newer == generation && next_target == target {
                    command = next;
                }
            }
            Ok(
                urgent @ Command::Fan(fan::Request {
                    action:
                        fan::Action::Preview { .. } | fan::Action::Renew { .. } | fan::Action::Cancel,
                    ..
                }),
            ) => {
                *deferred = Some(command);
                return urgent;
            }
            Ok(boundary) => {
                *deferred = Some(boundary);
                break;
            }
            Err(_) => break,
        }
    }
    command
}

pub(crate) fn spawn(options: Options, system_controls: bool) -> io::Result<Performance> {
    let mut controller = if system_controls {
        let store = Store::open(options.journal.clone())?;
        Some(Controller::new(System::new(options.clone()), store).map_err(io::Error::other)?)
    } else {
        None
    };
    let (commands, command_rx) = mpsc::channel();
    let (event_tx, events) = mpsc::channel();
    let thread = thread::Builder::new()
        .name("wdeck-performance".into())
        .spawn(move || {
            let mut current: Option<(u64, Option<GameTarget>)> = None;
            let sampling = Arc::new(AtomicBool::new(false));
            let mut cpu = None;
            let mut fan = None;
            let mut deferred = None;
            loop {
                let command = if let Some(command) = deferred.take() {
                    command
                } else if let Some(due) = controller
                    .as_ref()
                    .and_then(|controller| controller.profiles.due())
                {
                    match command_rx.recv_timeout(due.saturating_duration_since(Instant::now())) {
                        Ok(command) => command,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            controller
                                .as_mut()
                                .expect("scheduled controller")
                                .poll_profiles(&event_tx);
                            continue;
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                } else {
                    match command_rx.recv() {
                        Ok(command) => command,
                        Err(_) => break,
                    }
                };
                let command = schedule_apply(command, &command_rx, &mut deferred, current);
                let event = match command {
                    Command::Fan(request) => Event::Fan(fan::handle(
                        &mut fan,
                        request,
                        controller.is_some(),
                        &event_tx,
                    )),
                    Command::Probe => {
                        let mut capabilities = controller
                            .as_mut()
                            .map(|controller| {
                                controller.profiles.start();
                                controller.probe_frames()
                            })
                            .unwrap_or_default();
                        if controller.is_some() && cpu.is_none() {
                            cpu = cpu::Lease::connect().ok();
                        }
                        capabilities.cpu_acceleration = cpu.as_ref().map(|lease| lease.mode);
                        Event::Capabilities(capabilities)
                    }
                    Command::CpuAcceleration(mode) => {
                        if let Some(lease) = &mut cpu {
                            if lease.set(mode).is_err() {
                                cpu = None;
                            }
                        }
                        Event::CpuAcceleration(cpu.as_ref().map(|lease| lease.mode))
                    }
                    Command::Apply {
                        generation,
                        profile_generation,
                        target,
                        settings,
                    } => {
                        if stale_intent(current, generation, target) {
                            continue;
                        }
                        current = Some((generation, target));
                        let result = controller
                            .as_mut()
                            .ok_or_else(|| UNSUPPORTED_CONTROLS.to_owned())
                            .and_then(|controller| {
                                controller.apply(profile_generation, target, settings)
                            });
                        match result {
                            Ok(state) => Event::Applied { generation, state },
                            Err(message) => Event::Error {
                                generation: Some(generation),
                                message,
                            },
                        }
                    }
                    Command::Measure { generation, .. } if controller.is_none() => Event::Error {
                        generation: Some(generation),
                        message: UNSUPPORTED_CONTROLS.into(),
                    },
                    Command::Measure {
                        generation,
                        target,
                        samples,
                    } => {
                        if stale_intent(current, generation, Some(target)) {
                            continue;
                        }
                        if sampling.swap(true, Ordering::AcqRel) {
                            continue;
                        }
                        let (options, responding, busy) =
                            (options.clone(), event_tx.clone(), Arc::clone(&sampling));
                        let spawn = thread::Builder::new()
                            .name("wdeck-frame-sample".into())
                            .spawn(move || {
                                let event = match System::new(options).sample(target, samples) {
                                    Ok(sample) => Event::Measured { generation, sample },
                                    Err(message) => Event::Error {
                                        generation: Some(generation),
                                        message,
                                    },
                                };
                                let _ = responding.send(event);
                                busy.store(false, Ordering::Release);
                            });
                        match spawn {
                            Ok(_) => continue,
                            Err(error) => {
                                sampling.store(false, Ordering::Release);
                                Event::Error {
                                    generation: Some(generation),
                                    message: error.to_string(),
                                }
                            }
                        }
                    }
                    Command::RestoreFrames => Event::FramesRestored(
                        controller.as_mut().map_or(Ok(()), Controller::restore_fps),
                    ),
                    Command::Restore => {
                        let result = controller.as_mut().map_or(Ok(()), |controller| {
                            controller.restore()?;
                            controller.frames_clean_start = true;
                            controller.profiles.refresh();
                            Ok(())
                        });
                        match result {
                            Ok(()) => Event::Restored,
                            Err(message) => Event::Error {
                                generation: None,
                                message,
                            },
                        }
                    }
                    Command::Shutdown => break,
                };
                let _ = event_tx.send(event);
                if let Some(controller) = controller.as_mut() {
                    controller.profiles.send(&event_tx);
                }
            }
            if let Some(controller) = controller.as_mut() {
                if let Err(message) = controller.restore() {
                    let _ = event_tx.send(Event::Error {
                        generation: None,
                        message,
                    });
                }
            }
        })?;
    Ok(Performance {
        commands,
        events,
        thread,
    })
}

pub(crate) fn recover(options: Options) -> Result<(), String> {
    let store = Store::open(options.journal.clone()).map_err(|error| error.to_string())?;
    Controller::new(System::new(options), store)?.restore()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linux::profile::{Endpoint, PowerAuthority, ReadError, Snapshot, WriteError};

    struct Fake {
        power: Profile,
        frames: u32,
        focus: u32,
        active_owner: String,
        fail_profile: Option<Profile>,
        external_on_set: Option<Profile>,
        absent: bool,
        fail_fps: bool,
        writes: Vec<String>,
    }

    impl Default for Fake {
        fn default() -> Self {
            Self {
                power: Profile::Performance,
                frames: 0,
                focus: 123,
                active_owner: ":1.30".into(),
                fail_profile: None,
                external_on_set: None,
                absent: false,
                fail_fps: false,
                writes: Vec::new(),
            }
        }
    }

    impl Backend for Fake {
        fn capabilities(&mut self) -> Capabilities {
            Capabilities {
                frame_limits: vec![30, 40, 60],
                ..Default::default()
            }
        }
        fn profile_endpoint(&self) -> Endpoint {
            Endpoint::SteamOs
        }

        fn power(&mut self, endpoint: Endpoint, _deadline: Instant) -> Result<Snapshot, ReadError> {
            if self.absent {
                return Err(ReadError::Unavailable("fixture disconnects".into()));
            }
            Ok(Snapshot {
                authority: PowerAuthority {
                    endpoint,
                    bus: "fake-bus".into(),
                    owner: self.active_owner.clone(),
                },
                profiles: Profile::ALL.to_vec(),
                current: self.power,
            })
        }

        fn set_profile(
            &mut self,
            authority: &PowerAuthority,
            expected: Profile,
            profile: Profile,
            _deadline: Instant,
        ) -> Result<(), WriteError> {
            assert_eq!(authority.owner, self.active_owner);
            assert_eq!(expected, self.power);
            if let Some(external) = self.external_on_set.take() {
                self.power = external;
                return Err(WriteError {
                    message: "fixture changes profile before write".into(),
                    sent: false,
                    pending: false,
                    external: true,
                });
            }
            self.power = profile;
            self.writes.push(profile.service_name().into());
            if self.fail_profile == Some(profile) {
                Err(WriteError {
                    message: "fixture loses profile confirmation after write".into(),
                    sent: true,
                    pending: true,
                    external: false,
                })
            } else {
                Ok(())
            }
        }
        fn frames(&mut self) -> Result<(FrameAuthority, bool), String> {
            Ok((
                FrameAuthority {
                    boot: "fake-boot".into(),
                    device: 1,
                    inode: 2,
                    uid: 1000,
                    pid: 37,
                    start_time: 500,
                },
                self.frames != 0,
            ))
        }
        fn focus(&mut self, target: GameTarget) -> Result<(), String> {
            if target.app_id == self.focus {
                Ok(())
            } else {
                Err("foreground changed".into())
            }
        }
        fn set_fps(&mut self, _: &FrameAuthority, value: u32) -> Result<(), String> {
            self.frames = value;
            self.writes.push(value.to_string());
            if self.fail_fps && value != 0 {
                Err("fixture loses confirmation after write".into())
            } else {
                Ok(())
            }
        }
    }

    fn setup(mut backend: Fake) -> (tempfile::TempDir, Controller<Fake>) {
        let directory = tempfile::tempdir().unwrap();
        backend.writes.clear();
        let store = Store::open(directory.path().join("journal.json")).unwrap();
        let mut controller = Controller::new(backend, store).unwrap();
        controller.poll_profiles(&mpsc::channel().0);
        (directory, controller)
    }

    fn settings() -> Settings {
        Settings {
            frame_limit: Some(40),
            profile: Some(Profile::Balanced),
        }
    }
    const GAME: Option<GameTarget> = Some(GameTarget { app_id: 123 });

    #[test]
    fn independent_recovery_after_process_owned_settings_and_concurrent_lock() {
        let (directory, mut controller) = setup(Fake::default());
        let state = controller.apply(Some(1), GAME, settings()).unwrap();
        assert_eq!(
            state,
            State {
                requested_fps: Some(40),
                limiter_active: Some(true),
                profile: Some(Profile::Balanced)
            }
        );
        let path = controller.store.path.clone();
        assert!(Store::open(path.clone()).is_err());
        let Controller { backend, store, .. } = controller;
        drop(store);
        let mut replacement = Controller::new(backend, Store::open(path.clone()).unwrap()).unwrap();
        replacement.restore().unwrap();
        assert_eq!(
            replacement.backend.writes,
            ["Balanced", "40", "0", "Performance"]
        );
        assert!(!path.exists());
        drop(directory);
    }

    #[test]
    fn frame_restore_holds_the_profile_lease_across_base_changes() {
        let (_directory, mut controller) = setup(Fake::default());
        controller.apply(Some(1), GAME, settings()).unwrap();
        controller.restore_fps().unwrap();
        assert!(controller.store.path.exists());
        assert_eq!(controller.backend.writes, ["Balanced", "40", "0"]);
        controller
            .apply(
                Some(1),
                None,
                Settings {
                    profile: Some(Profile::Eco),
                    frame_limit: None,
                },
            )
            .unwrap();
        controller.restore().unwrap();
        assert_eq!(
            controller.backend.writes,
            ["Balanced", "40", "0", "Eco", "Performance"]
        );
        assert!(!controller.store.path.exists());
    }

    #[test]
    fn frame_failure_recovers_the_limiter_and_holds_the_profile_until_exit() {
        let (_directory, mut controller) = setup(Fake {
            fail_fps: true,
            ..Fake::default()
        });
        assert!(controller.apply(Some(1), GAME, settings()).is_err());
        assert_eq!(controller.backend.writes, ["Balanced", "40", "0"]);
        assert!(controller.store.path.exists());
        controller.restore().unwrap();
        assert_eq!(
            controller.backend.writes,
            ["Balanced", "40", "0", "Performance"]
        );
        assert!(!controller.store.path.exists());
    }

    #[test]
    fn profile_failure_preserves_an_existing_frame_limiter() {
        let (_directory, mut controller) = setup(Fake::default());
        controller.apply(Some(1), GAME, settings()).unwrap();
        controller.backend.fail_profile = Some(Profile::Eco);
        let result = controller.apply(
            Some(1),
            GAME,
            Settings {
                profile: Some(Profile::Eco),
                ..settings()
            },
        );
        assert!(result.unwrap_err().contains("profile confirmation"));
        controller.restore_profile().unwrap();
        assert_eq!(
            controller.backend.writes,
            ["Balanced", "40", "Eco", "Performance"]
        );
        assert_eq!(controller.backend.frames, 40);
        let journal = controller.store.read().unwrap();
        assert!(journal.power.is_none());
        assert_eq!(journal.frames.unwrap().value, 40);
        controller.restore().unwrap();
        assert_eq!(controller.backend.frames, 0);
    }

    #[test]
    fn profile_failure_still_applies_the_first_frame_limit() {
        let (_directory, mut controller) = setup(Fake {
            fail_profile: Some(Profile::Balanced),
            ..Fake::default()
        });
        let result = controller.apply(Some(1), GAME, settings());
        assert!(result.unwrap_err().contains("profile confirmation"));
        controller.restore_profile().unwrap();
        assert_eq!(controller.backend.writes, ["Balanced", "40", "Performance"]);
        assert_eq!(controller.backend.power, Profile::Performance);
        assert_eq!(controller.backend.frames, 40);
    }

    #[test]
    fn independent_apply_failures_are_both_reported_and_recovered() {
        let (_directory, mut controller) = setup(Fake {
            fail_profile: Some(Profile::Balanced),
            fail_fps: true,
            ..Fake::default()
        });
        let error = controller.apply(Some(1), GAME, settings()).unwrap_err();
        assert!(error.contains("profile confirmation"));
        assert!(error.contains("fixture loses confirmation after write"));
        controller.restore_profile().unwrap();
        assert_eq!(
            controller.backend.writes,
            ["Balanced", "40", "0", "Performance"]
        );
        assert!(!controller.store.path.exists());
    }

    #[test]
    fn external_profile_change_is_preserved_and_service_replacement_is_fenced() {
        let (_directory, mut controller) = setup(Fake::default());
        controller.apply(Some(1), GAME, settings()).unwrap();
        controller.backend.power = Profile::Eco;
        controller.backend.active_owner = ":1.99".into();
        assert!(controller.restore().is_err());
        assert_eq!(controller.backend.writes, ["Balanced", "40", "0"]);
        assert!(controller.store.path.exists());
        controller.backend.active_owner = ":1.30".into();
        controller.restore().unwrap();
        assert_eq!(controller.backend.power, Profile::Eco);
        assert!(!controller.store.path.exists());
    }

    #[test]
    fn stale_foreground_or_preexisting_limiter_causes_no_write() {
        let (_directory, mut controller) = setup(Fake {
            focus: 999,
            ..Fake::default()
        });
        assert!(controller.apply(Some(1), GAME, settings()).is_err());
        assert!(controller.backend.writes.is_empty());
        let (_other, mut controller) = setup(Fake {
            frames: 60,
            ..Fake::default()
        });
        assert!(controller.apply(Some(1), GAME, settings()).is_err());
        assert!(controller.backend.writes.is_empty());
        assert_eq!(controller.backend.frames, 60);
    }

    #[test]
    fn external_profile_change_invalidates_old_writes_and_disarms_reapply_even_across_an_outage() {
        let (_directory, mut controller) = setup(Fake::default());
        let (events, rx) = mpsc::channel();
        controller
            .apply(
                Some(1),
                None,
                Settings {
                    profile: Some(Profile::Performance),
                    frame_limit: None,
                },
            )
            .unwrap();
        assert!(!controller.store.path.exists());
        controller.backend.absent = true;
        controller.poll_profiles(&events);
        assert!(matches!(
            rx.recv().unwrap(),
            Event::Profiles {
                generation: 2,
                status: ProfileStatus::Unavailable,
                ..
            }
        ));
        controller.backend.power = Profile::Eco;
        controller.backend.absent = false;
        controller.poll_profiles(&events);
        assert!(matches!(
            rx.recv().unwrap(),
            Event::Profiles {
                generation: 3,
                status: ProfileStatus::Ready {
                    current: Profile::Eco,
                    ..
                },
                reapply: false,
            }
        ));
        assert!(controller.apply(Some(1), GAME, settings()).is_err());
        assert_eq!(controller.backend.writes, ["40"]);

        controller.apply(Some(3), GAME, settings()).unwrap();
        assert_eq!(controller.backend.writes, ["40", "Balanced"]);
        controller.restore().unwrap();
        assert_eq!(controller.backend.power, Profile::Eco);
    }

    #[test]
    fn stale_owner_cannot_apply_or_restore_and_frames_continue() {
        let (_directory, mut controller) = setup(Fake::default());
        let (events, rx) = mpsc::channel();
        controller.apply(Some(1), GAME, settings()).unwrap();
        controller.backend.active_owner = ":1.99".into();
        controller.poll_profiles(&events);
        let _ = rx.recv().unwrap();
        assert!(matches!(
            rx.recv().unwrap(),
            Event::Profiles {
                generation: 2,
                status: ProfileStatus::Unavailable,
                reapply: false,
            }
        ));
        assert!(controller.apply(Some(1), GAME, settings()).is_err());
        assert!(controller.apply(None, None, Settings::default()).is_ok());
        assert!(controller.restore().is_err());
        assert_eq!(controller.backend.writes, ["Balanced", "40", "0"]);
        assert!(controller.store.path.exists());
    }

    #[test]
    fn replacing_the_owner_disarms_policy_even_without_an_old_write() {
        let (_directory, mut controller) = setup(Fake::default());
        assert!(!controller.store.path.exists());
        let (tx, rx) = mpsc::channel();
        controller.backend.active_owner = ":1.99".into();
        controller.poll_profiles(&tx);
        assert!(matches!(
            rx.recv().unwrap(),
            Event::Profiles {
                generation: 2,
                status: ProfileStatus::Ready {
                    current: Profile::Performance,
                    ..
                },
                reapply: false,
            }
        ));
        assert!(controller
            .apply(
                Some(1),
                None,
                Settings {
                    profile: Some(Profile::Balanced),
                    frame_limit: None
                }
            )
            .is_err());
        assert!(controller.backend.writes.is_empty());
        controller
            .apply(
                Some(2),
                None,
                Settings {
                    profile: Some(Profile::Balanced),
                    frame_limit: None,
                },
            )
            .unwrap();
        assert_eq!(controller.backend.writes, ["Balanced"]);
    }

    #[test]
    fn unresolved_profile_at_start_does_not_block_frame_policy() {
        let (_directory, mut controller) = setup(Fake::default());
        controller.apply(Some(1), GAME, settings()).unwrap();
        let Controller {
            mut backend, store, ..
        } = controller;
        backend.absent = true;
        let mut replacement = Controller::new(backend, store).unwrap();
        replacement.poll_profiles(&mpsc::channel().0);
        let state = replacement.apply(None, GAME, settings()).unwrap();
        assert_eq!(state.requested_fps, Some(40));
        assert_eq!(state.profile, None);
        assert!(replacement.restore().is_err());
        assert_eq!(
            replacement.backend.writes,
            ["Balanced", "40", "0", "40", "0"]
        );
        assert!(replacement.store.path.exists());
    }

    #[test]
    fn queued_fan_renewal_precedes_coalesced_apply_without_crossing_restore() {
        let apply = |generation| Command::Apply {
            generation,
            profile_generation: Some(1),
            target: None,
            settings: Settings::default(),
        };
        let fan = Command::Fan(fan::Request {
            ticket: 3,
            lease: 1,
            action: fan::Action::Renew { epoch: 1 },
        });
        let (send, queue) = mpsc::channel();
        send.send(apply(2)).unwrap();
        send.send(apply(3)).unwrap();
        send.send(fan.clone()).unwrap();
        send.send(Command::RestoreFrames).unwrap();
        send.send(apply(4)).unwrap();
        let mut deferred = None;
        assert_eq!(schedule_apply(apply(1), &queue, &mut deferred, None), fan);
        assert_eq!(deferred.take(), Some(apply(3)));
        assert_eq!(
            schedule_apply(queue.recv().unwrap(), &queue, &mut deferred, None),
            Command::RestoreFrames
        );
        assert_eq!(queue.recv().unwrap(), apply(4));
    }

    #[test]
    fn observed_pending_profile_revokes_prior_if_recovery_loses_the_current_value() {
        let (_directory, mut controller) = setup(Fake {
            power: Profile::Balanced,
            ..Fake::default()
        });
        let settings = |profile| Settings {
            profile: Some(profile),
            frame_limit: None,
        };
        controller
            .apply(Some(1), None, settings(Profile::Eco))
            .unwrap();
        controller.backend.fail_profile = Some(Profile::Performance);
        assert!(controller
            .apply(Some(1), None, settings(Profile::Performance))
            .is_err());

        controller.backend.external_on_set = Some(Profile::Eco);
        assert!(controller.restore_profile().is_err());
        let disk: serde_json::Value =
            serde_json::from_slice(&fs::read(&controller.store.path).unwrap()).unwrap();
        assert_eq!(disk["power"]["value"], "performance");
        assert!(disk["power"]["prior"].is_null());
        assert_eq!(disk["power"]["pending"], false);

        let Controller { backend, store, .. } = controller;
        let path = store.path.clone();
        drop(store);
        let mut independent = Controller::new(backend, Store::open(path.clone()).unwrap()).unwrap();
        independent.restore().unwrap();
        assert_eq!(independent.backend.power, Profile::Eco);
        assert_eq!(independent.backend.writes, ["Eco", "Performance"]);
        assert!(!path.exists());
    }
}
