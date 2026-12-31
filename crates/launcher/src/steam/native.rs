//! Native Steam ownership for the optional x86 Gamescope entry.
use super::{main_candidate, SteamSettings, SteamStatus, STEAM_SHUTDOWN_TIMEOUT};
use crate::{
    process::{self, Process, ProcessIdentity, STEAM_TOKEN},
    steam_paths::{native_client_binary, NATIVE_STEAM_ENTRIES},
    steam_root_state, LauncherError, Result, SteamRoot,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Instant,
};

pub(super) fn system_launcher() -> Result<PathBuf> {
    let mut installed = BTreeSet::new();
    for path in NATIVE_STEAM_ENTRIES.map(Path::new) {
        match fs::symlink_metadata(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err(LauncherError::SteamUnavailable),
            _ => {}
        }
        let executable =
            crate::game::executable(path).map_err(|_| LauncherError::SteamUnavailable)?;
        let metadata = executable
            .metadata()
            .map_err(|_| LauncherError::SteamUnavailable)?;
        // The two supported package entries may be aliases of their
        // distribution launcher. Never follow an entry to home or Flatpak.
        let allowed = NATIVE_STEAM_ENTRIES
            .iter()
            .any(|path| executable == Path::new(path))
            || executable == Path::new("/usr/lib/steam/bin_steam.sh")
            || executable == Path::new("/usr/lib/steam/steam");
        if !allowed || metadata.uid() != 0 || metadata.permissions().mode() & 0o022 != 0 {
            return Err(LauncherError::SteamUnavailable);
        }
        installed.insert(executable);
    }
    if installed.len() != 1 {
        return Err(LauncherError::SteamUnavailable);
    }
    Ok(installed.pop_first().unwrap())
}

#[derive(Clone)]
pub(crate) struct NativeSession {
    // Shared with the broker, but assigned only by the Steam launch worker.
    state: Arc<Mutex<NativeEvidence>>,
    pub(crate) root: SteamRoot,
}

#[derive(Default)]
struct NativeEvidence {
    bootstrap: Option<ProcessIdentity>,
    owner: Option<(ProcessIdentity, Binary)>,
    alongside: Option<(ProcessIdentity, Binary)>,
    controls: Vec<(ProcessIdentity, Instant)>,
    retired: bool,
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct Binary {
    device: u64,
    inode: u64,
}

impl Binary {
    fn at(path: &Path) -> Option<Self> {
        let metadata = path.metadata().ok()?;
        metadata.is_file().then_some(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }

    fn for_process(process: &Process) -> Option<Self> {
        let binary = Self::at(Path::new(&format!("/proc/{}/exe", process.identity.pid)))?;
        process::same_process(process.identity).then_some(binary)
    }
}

impl NativeSession {
    pub(super) fn new(root: SteamRoot) -> Self {
        Self {
            root,
            state: Arc::new(Mutex::new(NativeEvidence::default())),
        }
    }

    pub(super) fn reset(&self) {
        *self.state.lock().unwrap() = NativeEvidence::default();
    }

    pub(super) fn had_owner(&self) -> bool {
        self.state.lock().unwrap().owner.is_some()
    }

    pub(super) fn retire(&self) {
        let mut state = self.state.lock().unwrap();
        state.retired = true;
        state.alongside = None;
    }

    pub(super) fn set_bootstrap(&self, pid: u32) {
        let mut state = self.state.lock().unwrap();
        state.bootstrap = process::inspect_process(pid).ok();
        if state.bootstrap.is_none() {
            state.retired = true;
        }
    }

    pub(super) fn control_started(&self, identity: ProcessIdentity) {
        let mut state = self.state.lock().unwrap();
        state
            .controls
            .retain(|(_, time)| time.elapsed() < STEAM_SHUTDOWN_TIMEOUT);
        if state.controls.len() >= 32 {
            state.controls.remove(0);
        }
        state.controls.push((identity, Instant::now()));
    }

    pub(crate) fn root_is_current(&self) -> bool {
        steam_root_state().ready() == Some(&self.root)
    }

    pub(super) fn classify(
        &self,
        processes: &BTreeMap<u32, Process>,
        settings: &SteamSettings,
        token: &str,
        stopping: bool,
    ) -> SteamStatus {
        let mut state = self.state.lock().unwrap();
        let modern = self.modern_client();
        let clients: Vec<_> = processes
            .values()
            .filter(|process| {
                main_candidate(process)
                    && (state.owner.is_some_and(|(id, _)| id == process.identity)
                        || !state.bootstrap.is_some_and(|boot| {
                            self.waiting_wrapper(processes, process, boot, settings, token, modern)
                        }))
            })
            .collect();
        if state.retired {
            return if clients.is_empty() && stopping {
                SteamStatus::Stopping
            } else {
                SteamStatus::External
            };
        }
        if let Some((expected, original)) = state.owner {
            let valid = clients.len() == 1
                && clients[0].identity == expected
                && self.client_binary(clients[0], settings, token) == Some(original);
            if !valid {
                state.alongside = None;
                return if clients.is_empty() && process::exited(expected) {
                    if stopping {
                        SteamStatus::Stopping
                    } else {
                        SteamStatus::Stopped
                    }
                } else {
                    SteamStatus::External
                };
            }
            if !stopping {
                state.alongside = state
                    .bootstrap
                    .and_then(|boot| self.find_service(processes, boot, settings, token));
            }
            return if stopping {
                SteamStatus::Stopping
            } else {
                SteamStatus::Ready { client: expected }
            };
        }
        if clients.is_empty() {
            return if stopping {
                SteamStatus::Stopping
            } else if state.bootstrap.is_some_and(|boot| {
                processes.values().any(|process| {
                    main_candidate(process)
                        && self.waiting_wrapper(processes, process, boot, settings, token, modern)
                })
            }) {
                SteamStatus::Starting
            } else {
                SteamStatus::Stopped
            };
        }
        let Some(boot) = state.bootstrap else {
            return SteamStatus::External;
        };
        if clients.iter().any(|process| {
            !in_bootstrap(processes, process, boot)
                || !session_env(process, settings, token)
                || (self.client_binary(process, settings, token).is_none()
                    && !self.expected_boot_binary(process))
        }) {
            return SteamStatus::External;
        }
        if clients.len() == 1 && !clients[0].has_args(&["-child-update-ui"]) {
            let candidate = clients[0];
            if let Some(binary) = self.client_binary(candidate, settings, token) {
                state.owner = Some((candidate.identity, binary));
                state.alongside = self.find_service(processes, boot, settings, token);
                return SteamStatus::Ready {
                    client: candidate.identity,
                };
            }
        }
        SteamStatus::Starting
    }

    pub(super) fn bootstrap_pending(
        &self,
        processes: &BTreeMap<u32, Process>,
        settings: &SteamSettings,
        token: &str,
    ) -> bool {
        let state = self.state.lock().unwrap();
        !state.retired
            && state.owner.is_none()
            && state.bootstrap.is_some_and(|boot| {
                processes.values().any(|process| {
                    !process.dead()
                        && in_bootstrap(processes, process, boot)
                        && session_env(process, settings, token)
                })
            })
    }

    pub(super) fn verified_updater(
        &self,
        processes: &BTreeMap<u32, Process>,
        settings: &SteamSettings,
        token: &str,
    ) -> bool {
        let state = self.state.lock().unwrap();
        !state.retired
            && state.owner.is_none()
            && state.bootstrap.is_some_and(|boot| {
                processes.values().any(|process| {
                    main_candidate(process)
                        && in_bootstrap(processes, process, boot)
                        && session_env(process, settings, token)
                        && self.expected_boot_binary(process)
                })
            })
    }

    pub(crate) fn owns_client(
        &self,
        settings: &SteamSettings,
        token: &str,
        process: &Process,
    ) -> bool {
        let state = self.state.lock().unwrap();
        !state.retired
            && state.owner.is_some_and(|(id, binary)| {
                id == process.identity
                    && self.client_binary(process, settings, token) == Some(binary)
            })
    }

    pub(crate) fn startup_helper(
        &self,
        processes: &BTreeMap<u32, Process>,
        settings: &SteamSettings,
        token: &str,
        process: &Process,
    ) -> bool {
        let state = self.state.lock().unwrap();
        !state.retired
            && state
                .owner
                .is_some_and(|(owner, _)| owner != process.identity)
            && state.bootstrap.is_some_and(|boot| {
                self.waiting_wrapper(
                    processes,
                    process,
                    boot,
                    settings,
                    token,
                    self.modern_client(),
                )
            })
    }

    pub(crate) fn control_process(
        &self,
        processes: &BTreeMap<u32, Process>,
        settings: &SteamSettings,
        token: &str,
        process: &Process,
    ) -> bool {
        let state = self.state.lock().unwrap();
        state.controls.iter().any(|(root, started)| {
            started.elapsed() < STEAM_SHUTDOWN_TIMEOUT && in_bootstrap(processes, process, *root)
        }) && process.has_args(&["-ifrunning"])
            && session_env(process, settings, token)
            && (wrapper_script(process, settings)
                || self
                    .known_client_binary(process, "steamrt64/steam")
                    .is_some()
                || self
                    .known_client_binary(process, "ubuntu12_32/steam")
                    .is_some())
    }

    /// An existing game usually descends from the real client. A current,
    /// verified Valve host service can also be the parent in SteamRT3.
    pub(crate) fn game_ancestry(
        &self,
        processes: &BTreeMap<u32, Process>,
        member: &Process,
        owner: ProcessIdentity,
        settings: &SteamSettings,
        token: &str,
    ) -> bool {
        let state = self.state.lock().unwrap();
        !state.retired
            && state.owner.is_some_and(|(id, _)| id == owner)
            && (process::is_descendant(processes, member, owner)
                || state.alongside.is_some_and(|(id, binary)| {
                    processes.get(&id.pid).is_some_and(|service| {
                        service.identity == id
                            && self.service_binary(service, settings, token) == Some(binary)
                            && process::is_descendant(processes, member, id)
                    })
                }))
    }

    pub(crate) fn bootstrap_peer(
        &self,
        processes: &BTreeMap<u32, Process>,
        peer: &Process,
        settings: &SteamSettings,
        token: &str,
    ) -> bool {
        let state = self.state.lock().unwrap();
        !state.retired
            && state.owner.is_none()
            && state.bootstrap.is_some_and(|boot| {
                in_bootstrap(processes, peer, boot)
                    && processes
                        .values()
                        .filter(|process| main_candidate(process))
                        .all(|process| {
                            in_bootstrap(processes, process, boot)
                                && session_env(process, settings, token)
                                && (wrapper_script(process, settings)
                                    || self.expected_boot_binary(process))
                        })
            })
            && session_env(peer, settings, token)
    }

    fn waiting_wrapper(
        &self,
        processes: &BTreeMap<u32, Process>,
        process: &Process,
        boot: ProcessIdentity,
        settings: &SteamSettings,
        token: &str,
        modern: bool,
    ) -> bool {
        in_bootstrap(processes, process, boot)
            && session_env(process, settings, token)
            && (wrapper_script(process, settings)
                || (modern
                    && self
                        .known_client_binary(process, "ubuntu12_32/steam")
                        .is_some()))
    }

    fn expected_boot_binary(&self, process: &Process) -> bool {
        let Some(path) = process.exe() else {
            return false;
        };
        if let Some(clean) = path
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .and_then(|name| name.strip_suffix(" (deleted)"))
        {
            return path
                .parent()
                .is_some_and(|parent| native_client_binary(&self.root, Some(&parent.join(clean))));
        }
        native_client_binary(&self.root, Some(&path))
    }

    fn modern_client(&self) -> bool {
        let path = self.root.path().join("steamrt64/steam");
        if crate::game::executable(&path).as_ref().ok() != Some(&path) {
            return false;
        }
        let mut header = [0; 20];
        fs::File::open(path)
            .and_then(|mut file| file.read_exact(&mut header))
            .is_ok()
            && header.starts_with(b"\x7fELF\x02\x01\x01")
            && header[18..20] == [62, 0]
    }

    fn client_binary(
        &self,
        process: &Process,
        settings: &SteamSettings,
        token: &str,
    ) -> Option<Binary> {
        if !session_env(process, settings, token) {
            return None;
        }
        let relative = if self.modern_client() {
            "steamrt64/steam"
        } else {
            "ubuntu12_32/steam"
        };
        self.known_client_binary(process, relative)
    }

    fn known_client_binary(&self, process: &Process, relative: &str) -> Option<Binary> {
        client_binary_at(&self.root, process, relative)
    }

    fn find_service(
        &self,
        processes: &BTreeMap<u32, Process>,
        boot: ProcessIdentity,
        settings: &SteamSettings,
        token: &str,
    ) -> Option<(ProcessIdentity, Binary)> {
        let mut candidates = processes.values().filter_map(|process| {
            if !in_bootstrap(processes, process, boot) {
                return None;
            }
            self.service_binary(process, settings, token)
                .map(|binary| (process.identity, binary))
        });
        let service = candidates.next()?;
        candidates.next().is_none().then_some(service)
    }

    fn service_binary(
        &self,
        process: &Process,
        settings: &SteamSettings,
        token: &str,
    ) -> Option<Binary> {
        let path = self.root.path().join(
            "steamrt64/pv-runtime/steam-runtime-steamrt/pressure-vessel/bin/steam-runtime-launcher-service",
        );
        if process.comm != "steam-runtime-l"
            || !process.has_args(&["--alongside-steam"])
            || !session_env(process, settings, token)
        {
            return None;
        }
        let executable = process.exe()?;
        let expected = path.canonicalize().ok()?;
        if executable != expected || !expected.starts_with(self.root.path()) {
            return None;
        }
        let binary = Binary::for_process(process)?;
        (Binary::at(&expected) == Some(binary)).then_some(binary)
    }
}

pub(crate) fn native_client_running(root: &SteamRoot, process: &Process) -> bool {
    ["steamrt64/steam", "ubuntu12_32/steam"]
        .into_iter()
        .any(|relative| client_binary_at(root, process, relative).is_some())
}

fn client_binary_at(root: &SteamRoot, process: &Process, relative: &str) -> Option<Binary> {
    let path = root.path().join(relative);
    let resolved = path
        .canonicalize()
        .ok()
        .filter(|resolved| *resolved == path)?;
    let binary = Binary::for_process(process)?;
    (Binary::at(&resolved) == Some(binary)).then_some(binary)
}

fn wrapper_script(process: &Process, settings: &SteamSettings) -> bool {
    process.exe().is_some_and(|shell| {
        matches!(
            shell.to_str(),
            Some("/bin/bash" | "/bin/dash" | "/usr/bin/bash" | "/usr/bin/dash")
        )
    }) && settings
        .wrapper
        .to_str()
        .is_some_and(|path| process.has_args(&[path]))
}

fn session_env(process: &Process, settings: &SteamSettings, token: &str) -> bool {
    process::environment(process).is_some_and(|env| {
        env.matches(STEAM_TOKEN, token) && env.matches("DISPLAY", &settings.display)
    })
}

fn in_bootstrap(
    processes: &BTreeMap<u32, Process>,
    process: &Process,
    bootstrap: ProcessIdentity,
) -> bool {
    process.identity.start_ticks >= bootstrap.start_ticks
        && (process.identity == bootstrap
            || process::is_descendant(processes, process, bootstrap)
            || process.pgrp == bootstrap.pid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Write},
        os::unix::process::CommandExt,
        process::{Child, Command, Stdio},
    };

    struct Fixture {
        _home: tempfile::TempDir,
        steam: PathBuf,
        replacement: PathBuf,
        settings: SteamSettings,
        session: NativeSession,
    }

    const TOKEN: &str = "native-steam-test-session";

    impl Fixture {
        fn new() -> Self {
            let home = tempfile::tempdir().unwrap();
            let steam = home.path().join("steamrt64/steam");
            let replacement = home.path().join("ubuntu12_32/steam");
            for path in [&steam, &replacement] {
                fs::create_dir(path.parent().unwrap()).unwrap();
                fs::copy("/bin/bash", path).unwrap();
            }
            let root = SteamRoot::capture(home.path()).unwrap();
            let settings = SteamSettings {
                steam_root: root.path().into(),
                display: ":199".into(),
                wrapper: PathBuf::from("/bin/bash"),
            };
            Self {
                _home: home,
                steam,
                replacement,
                session: NativeSession::new(root),
                settings,
            }
        }

        fn launch(
            &self,
            program: &Path,
            script: &str,
        ) -> (Child, BufReader<std::process::ChildStdout>) {
            let mut child = Command::new(program)
                .args(["-c", script, "fixture"])
                .arg(&self.steam)
                .arg(&self.replacement)
                .env("DISPLAY", &self.settings.display)
                .env(STEAM_TOKEN, TOKEN)
                .process_group(0)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let output = BufReader::new(child.stdout.take().unwrap());
            (child, output)
        }

        fn classify(&self, sample: &BTreeMap<u32, Process>, stopping: bool) -> SteamStatus {
            self.session
                .classify(sample, &self.settings, TOKEN, stopping)
        }
    }

    fn line(output: &mut impl BufRead) -> String {
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        line.trim_end().into()
    }

    #[test]
    fn same_pid_exec_cannot_reuse_the_client_approval() {
        if !crate::isolated_test() {
            return;
        }
        let fixture = Fixture::new();
        let (mut child, mut output) = fixture.launch(
            &fixture.steam,
            r#"echo ready; read -r go; exec "$2" -c 'echo replaced; read -r go'"#,
        );
        assert_eq!(line(&mut output), "ready");
        fixture.session.set_bootstrap(child.id());
        let first = process::info(child.id()).unwrap();
        let id = first.identity;
        assert_eq!(
            fixture.classify(&BTreeMap::from([(child.id(), first)]), false),
            SteamStatus::Ready { client: id }
        );

        child.stdin.as_mut().unwrap().write_all(b"go\n").unwrap();
        assert_eq!(line(&mut output), "replaced");
        let replacement = process::info(child.id()).unwrap();
        assert_eq!(replacement.identity, id);
        let sample = BTreeMap::from([(child.id(), replacement)]);
        assert_eq!(fixture.classify(&sample, false), SteamStatus::External);
        assert_eq!(fixture.classify(&sample, true), SteamStatus::External);
        drop(child.stdin.take());
        child.wait().unwrap();
    }

    #[test]
    fn named_shebang_waits_then_execs_the_known_client() {
        if !crate::isolated_test() {
            return;
        }
        let mut fixture = Fixture::new();
        let wrapper = fixture._home.path().join("steam");
        fs::write(
            &wrapper,
            br#"#!/bin/bash
echo wrapper; read -r go; exec "$1" -c 'echo client; read -r go'
"#,
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
        fixture.settings.wrapper = wrapper.clone();
        let mut child = Command::new(&wrapper)
            .arg(&fixture.steam)
            .env("DISPLAY", &fixture.settings.display)
            .env(STEAM_TOKEN, TOKEN)
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        assert_eq!(line(&mut output), "wrapper");
        fixture.session.set_bootstrap(child.id());
        let process = process::info(child.id()).unwrap();
        assert!(main_candidate(&process));
        assert_eq!(
            fixture.classify(&BTreeMap::from([(child.id(), process)]), false),
            SteamStatus::Starting
        );
        child.stdin.as_mut().unwrap().write_all(b"go\n").unwrap();
        assert_eq!(line(&mut output), "client");
        let client = process::info(child.id()).unwrap();
        let id = client.identity;
        assert_eq!(
            fixture.classify(&BTreeMap::from([(child.id(), client)]), false),
            SteamStatus::Ready { client: id }
        );
        drop(child.stdin.take());
        child.wait().unwrap();
    }

    #[test]
    fn verified_process_group_survives_bootstrap_parent_exit() {
        if !crate::isolated_test() {
            return;
        }
        let fixture = Fixture::new();
        let gate = fixture._home.path().join("start-client");
        let mut boot = Command::new("/bin/bash")
            .args(["-c", r#"echo ready; read -r go; /bin/bash -c 'echo "$$"; for i in {1..100}; do if test -e "$2"; then exec "$1" -c "echo client; sleep 1; :"; fi; sleep .02; done' fixture "$1" "$2" &"#, "fixture"])
            .arg(&fixture.steam).arg(&gate).env("DISPLAY", &fixture.settings.display).env(STEAM_TOKEN, TOKEN)
            .process_group(0).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let mut output = BufReader::new(boot.stdout.take().unwrap());
        assert_eq!(line(&mut output), "ready");
        let boot_id = boot.id();
        fixture.session.set_bootstrap(boot_id);
        boot.stdin.as_mut().unwrap().write_all(b"go\n").unwrap();
        let client_pid = line(&mut output).parse::<u32>().unwrap();
        assert!(boot.wait().unwrap().success());
        let before = process::info(client_pid).unwrap();
        assert!(!main_candidate(&before));
        let census = BTreeMap::from([(client_pid, before)]);
        assert!(fixture
            .session
            .bootstrap_pending(&census, &fixture.settings, TOKEN));
        assert!(!fixture
            .session
            .verified_updater(&census, &fixture.settings, TOKEN));
        fs::write(&gate, b"go").unwrap();
        assert_eq!(line(&mut output), "client");
        let client = process::info(client_pid).unwrap();
        let client_id = client.identity;
        assert_eq!(client.pgrp, boot_id);
        assert_ne!(client.ppid, boot_id);
        let census = BTreeMap::from([(client_pid, client)]);
        assert_eq!(
            fixture.classify(&census, false),
            SteamStatus::Ready { client: client_id }
        );
        assert_eq!(fixture.classify(&census, true), SteamStatus::Stopping);
        assert!(line(&mut output).is_empty());
    }

    #[test]
    fn control_descendant_is_recognized_after_its_recorded_helper_exits() {
        if !crate::isolated_test() {
            return;
        }
        let fixture = Fixture::new();
        let (mut wrapper, mut output) = fixture.launch(
            Path::new("/bin/bash"),
            r#"echo ready; read -r go; "$1" -c 'echo "$$"; sleep 1; :' fixture -ifrunning &"#,
        );
        assert_eq!(line(&mut output), "ready");
        fixture
            .session
            .control_started(process::inspect_process(wrapper.id()).unwrap());
        wrapper.stdin.as_mut().unwrap().write_all(b"go\n").unwrap();
        let pid = line(&mut output).parse::<u32>().unwrap();
        assert!(wrapper.wait().unwrap().success());
        let control = process::info(pid).unwrap();
        assert!(main_candidate(&control));
        let census = BTreeMap::from([(pid, control.clone())]);
        assert!(fixture
            .session
            .control_process(&census, &fixture.settings, TOKEN, &control));
        fixture.session.reset();
        assert!(!fixture
            .session
            .control_process(&census, &fixture.settings, TOKEN, &control));
        assert!(line(&mut output).is_empty());
    }

    #[test]
    fn client_and_broker_share_proof_for_a_waiting_wrapper_and_host_service() {
        if !crate::isolated_test() {
            return;
        }
        let mut fixture = Fixture::new();
        let service = fixture.session.root.path().join(
            "steamrt64/pv-runtime/steam-runtime-steamrt/pressure-vessel/bin/steam-runtime-launcher-service",
        );
        fs::create_dir_all(service.parent().unwrap()).unwrap();
        fs::copy("/bin/bash", &service).unwrap();
        let wrapper = fixture._home.path().join("steam");
        fs::write(&wrapper, br#"#!/bin/bash
echo ready
read -r go
"$1" -c 'echo "client $$"; sleep 1; :' &
"$2" -c 'echo "service $$"; /bin/bash -c "$1"; :' fixture 'echo "game $$"; sleep 1; :' --alongside-steam &
wait
"#).unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
        fixture.settings.wrapper = wrapper.clone();
        let mut child = Command::new(&wrapper)
            .arg(&fixture.steam)
            .arg(&service)
            .env("DISPLAY", &fixture.settings.display)
            .env(STEAM_TOKEN, TOKEN)
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        assert_eq!(line(&mut output), "ready");
        fixture.session.set_bootstrap(child.id());
        child.stdin.as_mut().unwrap().write_all(b"go\n").unwrap();
        let mut tagged = BTreeMap::new();
        for value in [line(&mut output), line(&mut output), line(&mut output)] {
            let (tag, pid) = value.split_once(' ').unwrap();
            tagged.insert(tag.to_owned(), pid.parse::<u32>().unwrap());
        }
        let census: BTreeMap<_, _> = [
            child.id(),
            tagged["client"],
            tagged["service"],
            tagged["game"],
        ]
        .into_iter()
        .map(|pid| (pid, process::info(pid).unwrap()))
        .collect();
        let owner = census[&tagged["client"]].identity;
        let game = &census[&tagged["game"]];
        assert!(!process::is_descendant(&census, game, owner));
        assert_eq!(
            fixture.classify(&census, false),
            SteamStatus::Ready { client: owner }
        );
        assert!(fixture.session.startup_helper(
            &census,
            &fixture.settings,
            TOKEN,
            &census[&child.id()]
        ));
        assert!(fixture
            .session
            .game_ancestry(&census, game, owner, &fixture.settings, TOKEN));
        child.wait().unwrap();
    }

    #[test]
    fn another_process_group_with_the_same_token_is_external() {
        if !crate::isolated_test() {
            return;
        }
        let fixture = Fixture::new();
        let (mut boot, mut boot_output) =
            fixture.launch(Path::new("/bin/bash"), "echo boot; read -r go");
        assert_eq!(line(&mut boot_output), "boot");
        fixture.session.set_bootstrap(boot.id());
        let (mut outside, mut outside_output) =
            fixture.launch(&fixture.steam, "echo outside; read -r go");
        assert_eq!(line(&mut outside_output), "outside");
        let outside_process = process::info(outside.id()).unwrap();
        assert_eq!(
            fixture.classify(&BTreeMap::from([(outside.id(), outside_process)]), false),
            SteamStatus::External
        );
        drop(outside.stdin.take());
        outside.wait().unwrap();
        drop(boot.stdin.take());
        boot.wait().unwrap();
    }
}
