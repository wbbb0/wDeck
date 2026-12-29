use crate::{
    linux::{cpu, Backend, FrameAuthority, PowerAuthority, System},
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
};

const SCHEMA: u32 = 1;
static SERIAL: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, Deserialize, Serialize)]
struct ProfileLease {
    authority: PowerAuthority,
    original: Profile,
    value: Profile,
    prior: Option<Profile>,
}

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
            schema: SCHEMA,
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
        let journal: Journal = serde_json::from_slice(&data)
            .map_err(|error| format!("invalid performance recovery record: {error}"))?;
        if journal.schema != SCHEMA {
            return Err("unsupported performance recovery record version".into());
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
    clean_start: bool,
    capabilities: Option<Capabilities>,
}

impl<B: Backend> Controller<B> {
    fn new(backend: B, store: Store) -> Result<Self, String> {
        let journal = store.read()?;
        Ok(Self {
            backend,
            store,
            journal,
            clean_start: false,
            capabilities: None,
        })
    }

    fn probe(&mut self) -> Capabilities {
        let mut capabilities = self.backend.capabilities();
        if self.journal.frames.is_none() && !self.backend.frames().is_ok_and(|(_, active)| !active)
        {
            capabilities.frame_limits.clear();
        }
        self.capabilities = Some(capabilities.clone());
        capabilities
    }

    fn apply(&mut self, target: Option<GameTarget>, settings: Settings) -> Result<State, String> {
        if !self.clean_start {
            self.restore()?;
            self.clean_start = true;
        }
        if target.is_none() && settings.frame_limit.is_some() {
            return Err("frame limits require a verified foreground game".into());
        }
        let capabilities = self.capabilities.clone().unwrap_or_else(|| self.probe());
        if settings
            .frame_limit
            .is_some_and(|fps| !capabilities.frame_limits.contains(&fps))
        {
            return Err("requested frame limit is unsupported in this session".into());
        }
        if let Some(target) = target.filter(|_| settings.frame_limit.is_some()) {
            self.backend.focus(target)?;
        }
        let profile = if settings
            .profile
            .is_some_and(|profile| !capabilities.profiles.contains(&profile))
        {
            Err("requested performance profile is unavailable".into())
        } else {
            self.apply_profile(settings.profile)
                .map_err(|message| recovery_error(message, self.restore_profile()))
        };
        let frames = self
            .apply_fps(target, settings.frame_limit)
            .map_err(|message| recovery_error(message, self.restore_fps()));
        combined_result(profile, frames)?;
        Ok(State {
            requested_fps: self.journal.frames.as_ref().map(|lease| lease.value),
            limiter_active: self.backend.frames().ok().map(|(_, active)| active),
            profile: self.backend.power().ok().map(|(_, profile)| profile),
        })
    }

    fn apply_profile(&mut self, profile: Option<Profile>) -> Result<(), String> {
        if let Some(value) = profile {
            let (authority, current) = self.backend.power()?;
            if let Some(prior) = &self.journal.power {
                if prior.authority != authority || prior.value != current {
                    return Err("profile was changed outside wDeck".into());
                }
            }
            if current != value {
                let original = self
                    .journal
                    .power
                    .as_ref()
                    .map_or(current, |lease| lease.original);
                let prior = self.journal.power.as_ref().map(|lease| lease.value);
                self.journal.power = Some(ProfileLease {
                    authority: authority.clone(),
                    original,
                    value,
                    prior,
                });
                self.store.save(&self.journal)?;
                self.backend.set_profile(&authority, value)?;
                self.journal
                    .power
                    .as_mut()
                    .expect("saved profile lease")
                    .prior = None;
                self.store.save(&self.journal)?;
            }
        } else {
            self.restore_profile()?;
        }
        Ok(())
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

    fn restore_profile(&mut self) -> Result<(), String> {
        let Some(lease) = &self.journal.power else {
            return Ok(());
        };
        let (authority, actual) = self.backend.power()?;
        if authority != lease.authority {
            return Err("recorded power service owner no longer matches".into());
        }
        if actual != lease.original && (actual == lease.value || lease.prior == Some(actual)) {
            self.backend.set_profile(&authority, lease.original)?;
        }
        self.journal.power = None;
        self.store.save(&self.journal)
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
            for command in command_rx {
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
                            .map(Controller::probe)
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
                        target,
                        settings,
                    } => {
                        if current.is_some_and(|(last, old)| {
                            generation < last || generation == last && target != old
                        }) {
                            continue;
                        }
                        current = Some((generation, target));
                        let result = controller
                            .as_mut()
                            .ok_or_else(|| UNSUPPORTED_CONTROLS.to_owned())
                            .and_then(|controller| controller.apply(target, settings));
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
                        if current.is_some_and(|(last, old)| {
                            generation < last || generation == last && old != Some(target)
                        }) {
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
                            controller.clean_start = true;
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

    struct Fake {
        power: Profile,
        frames: u32,
        focus: u32,
        active_owner: String,
        fail_profile: Option<Profile>,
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
                fail_fps: false,
                writes: Vec::new(),
            }
        }
    }

    impl Backend for Fake {
        fn capabilities(&mut self) -> Capabilities {
            Capabilities {
                frame_limits: vec![30, 40, 60],
                profiles: Profile::ALL.to_vec(),
                ..Default::default()
            }
        }
        fn power(&mut self) -> Result<(PowerAuthority, Profile), String> {
            Ok((
                PowerAuthority {
                    bus: "fake-bus".into(),
                    owner: self.active_owner.clone(),
                },
                self.power,
            ))
        }
        fn set_profile(
            &mut self,
            authority: &PowerAuthority,
            profile: Profile,
        ) -> Result<(), String> {
            assert_eq!(authority.owner, self.active_owner);
            self.power = profile;
            self.writes.push(profile.service_name().into());
            if self.fail_profile == Some(profile) {
                Err("fixture loses profile confirmation after write".into())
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
        let controller = Controller::new(backend, store).unwrap();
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
        let state = controller.apply(GAME, settings()).unwrap();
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
        controller.apply(GAME, settings()).unwrap();
        controller.restore_fps().unwrap();
        assert!(controller.store.path.exists());
        assert_eq!(controller.backend.writes, ["Balanced", "40", "0"]);
        controller
            .apply(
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
        assert!(controller.apply(GAME, settings()).is_err());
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
        controller.apply(GAME, settings()).unwrap();
        controller.backend.fail_profile = Some(Profile::Eco);
        let result = controller.apply(
            GAME,
            Settings {
                profile: Some(Profile::Eco),
                ..settings()
            },
        );
        assert!(result.unwrap_err().contains("profile confirmation"));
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
        let result = controller.apply(GAME, settings());
        assert!(result.unwrap_err().contains("profile confirmation"));
        assert_eq!(controller.backend.writes, ["Balanced", "Performance", "40"]);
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
        let error = controller.apply(GAME, settings()).unwrap_err();
        assert!(error.contains("profile confirmation"));
        assert!(error.contains("fixture loses confirmation after write"));
        assert_eq!(
            controller.backend.writes,
            ["Balanced", "Performance", "40", "0"]
        );
        assert!(!controller.store.path.exists());
    }

    #[test]
    fn external_profile_change_is_preserved_and_service_replacement_is_fenced() {
        let (_directory, mut controller) = setup(Fake::default());
        controller.apply(GAME, settings()).unwrap();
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
        assert!(controller.apply(GAME, settings()).is_err());
        assert!(controller.backend.writes.is_empty());
        let (_other, mut controller) = setup(Fake {
            frames: 60,
            ..Fake::default()
        });
        assert!(controller.apply(GAME, settings()).is_err());
        assert!(controller.backend.writes.is_empty());
        assert_eq!(controller.backend.frames, 60);
    }
}
