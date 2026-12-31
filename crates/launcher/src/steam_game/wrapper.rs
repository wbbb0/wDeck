use super::PrivateNode;
use crate::process::{GAME_TOKEN, STEAM_TOKEN};
use std::{
    ffi::{OsStr, OsString},
    fs::{self, OpenOptions, Permissions},
    io::{self, Read, Write},
    mem,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
            net::UnixStream,
            process::CommandExt,
        },
    },
    path::{Component, Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};
use uuid::Uuid;

pub(super) const BWRAP: &str = "/usr/bin/bwrap";
pub(super) const BROKER: &str = "WDECK_STEAM_GAME_SOCKET";
pub(super) const WRAPPER_MODE: &str = "--game-bwrap";
pub(super) const BOOTSTRAP_REPLY: &[u8] = b"bootstrap\n";
pub(super) const SCOPE_TOKEN: &str = "WDECK_STEAM_SCOPE_ID";
const REPLY_TIMEOUT: Duration = Duration::from_secs(3);
const REPLY_LIMIT: usize = 1024;

/// Steam Runtime issues other Bubblewrap invocations to probe host capabilities.
/// Only the observed serialized argument vector followed by pv-adverb starts a game.
pub(super) fn game_invocation<T: AsRef<OsStr>>(args: &[T]) -> Option<i32> {
    let [flag, fd, program, ..] = args else {
        return None;
    };
    let program = Path::new(program);
    if flag.as_ref() != "--args" || !program.is_absolute() || program.file_name()? != "pv-adverb" {
        return None;
    }
    let fd = fd.as_ref().to_str()?.parse().ok()?;
    (fd >= 3).then_some(fd)
}

pub(super) fn install_script(path: &Path, executable: &Path) -> io::Result<()> {
    let mut script = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(path)?;
    script.write_all(b"#!/bin/sh\nexec '")?;
    for &byte in executable.as_os_str().as_bytes() {
        if byte == b'\'' {
            script.write_all(b"'\\''")?;
        } else {
            script.write_all(&[byte])?;
        }
    }
    writeln!(script, "' {WRAPPER_MODE} \"$@\"")?;
    fs::set_permissions(path, Permissions::from_mode(0o700))
}

pub(super) fn event_node(path: &Path) -> bool {
    path.parent() == Some(Path::new("/dev/input"))
        && path.file_name().is_some_and(|name| {
            name.as_bytes()
                .strip_prefix(b"event")
                .is_some_and(|n| !n.is_empty() && n.iter().all(u8::is_ascii_digit))
        })
}

pub(super) struct Permit {
    pub(super) id: Uuid,
    pub(super) node: PathBuf,
    pub(super) device_identity: [u64; 3],
    pub(super) scope_procs: Option<PathBuf>,
}

enum Reply {
    Bootstrap(PathBuf),
    Game(Permit),
}

impl Permit {
    pub(super) fn send(&self, stream: &mut UnixStream) -> io::Result<()> {
        stream.set_write_timeout(Some(Duration::from_millis(100)))?;
        write!(
            stream,
            "{}\n{}\n{}\n{}\n{}\n{}\n",
            self.id,
            self.node.to_str().ok_or(io::ErrorKind::InvalidData)?,
            self.device_identity[0],
            self.device_identity[1],
            self.device_identity[2],
            self.scope_procs
                .as_deref()
                .map(Path::to_str)
                .unwrap_or(Some(""))
                .ok_or(io::ErrorKind::InvalidData)?,
        )
    }

    fn decode(data: &[u8]) -> Option<Self> {
        let data = std::str::from_utf8(data).ok()?.strip_suffix('\n')?;
        let mut fields = data.split('\n');
        let id = Uuid::parse_str(fields.next()?).ok()?;
        let node = PathBuf::from(fields.next()?);
        let device_identity = [
            fields.next()?.parse().ok()?,
            fields.next()?.parse().ok()?,
            fields.next()?.parse().ok()?,
        ];
        let scope_procs = fields.next()?;
        if fields.next().is_some() || !event_node(&node) {
            return None;
        }
        let scope_procs = if scope_procs.is_empty() {
            None
        } else {
            let path = PathBuf::from(scope_procs);
            let scope = path.parent()?;
            if path.file_name()? != "cgroup.procs"
                || scope.file_name()? != OsStr::new(&format!("wdeck-{id}.scope"))
                || scope
                    .strip_prefix("/sys/fs/cgroup")
                    .ok()?
                    .components()
                    .any(|part| !matches!(part, Component::Normal(_)))
            {
                return None;
            }
            Some(path)
        };
        Some(Self {
            id,
            node,
            device_identity,
            scope_procs,
        })
    }

    fn request() -> Option<Reply> {
        let socket = std::env::var_os(BROKER)?;
        let mut stream = connect(Path::new(&socket)).ok()?;
        let server = peer_pid(&stream)?;
        let expected = fs::metadata("/proc/self/exe").ok()?;
        let actual = fs::metadata(format!("/proc/{server}/exe")).ok()?;
        if actual.dev() != expected.dev() || actual.ino() != expected.ino() {
            return None;
        }
        let deadline = Instant::now() + REPLY_TIMEOUT;
        let mut data = [0; REPLY_LIMIT];
        let mut length = 0;
        while length < data.len() {
            let remaining = deadline.checked_duration_since(Instant::now())?;
            stream
                .set_read_timeout(Some(remaining.max(Duration::from_micros(1))))
                .ok()?;
            match stream.read(&mut data[length..]) {
                Ok(0) => {
                    return if &data[..length] == BOOTSTRAP_REPLY {
                        Some(Reply::Bootstrap(PathBuf::from(socket)))
                    } else {
                        Self::decode(&data[..length]).map(Reply::Game)
                    }
                }
                Ok(count) => length += count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return None,
            }
        }
        None
    }

    fn join(&self) -> bool {
        let Some(scope_procs) = &self.scope_procs else {
            return false;
        };
        // Moving our own task with "0" cannot accidentally adopt a recycled PID.
        // This runs before exec and therefore before Bubblewrap forks descendants.
        OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(scope_procs)
            .and_then(|mut file| file.write_all(b"0"))
            .is_ok()
    }

    fn node_matches(&self) -> bool {
        PrivateNode::capture(&self.node).is_some_and(|node| node.identity() == self.device_identity)
    }
}

fn connect(path: &Path) -> io::Result<UnixStream> {
    let bytes = path.as_os_str().as_bytes();
    let mut address: libc::sockaddr_un = unsafe { mem::zeroed() };
    if bytes.len() >= address.sun_path.len() || bytes.is_empty() || bytes.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (target, byte) in address.sun_path.iter_mut().zip(bytes) {
        *target = *byte as libc::c_char;
    }
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if fd == -1 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let len = mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1;
    if unsafe {
        libc::connect(
            fd.as_raw_fd(),
            (&raw const address).cast(),
            len as libc::socklen_t,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    let stream = UnixStream::from(fd);
    stream.set_nonblocking(false)?;
    Ok(stream)
}

pub(super) fn peer_pid(stream: &UnixStream) -> Option<u32> {
    let mut credentials: libc::ucred = unsafe { mem::zeroed() };
    let mut length = mem::size_of::<libc::ucred>() as libc::socklen_t;
    let ok = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut credentials).cast(),
            &mut length,
        )
    } == 0;
    (ok && length as usize == mem::size_of::<libc::ucred>()
        && credentials.uid == unsafe { libc::geteuid() }
        && credentials.pid > 1)
        .then_some(credentials.pid as u32)
}

pub(super) struct Peer {
    pub(super) pid: u32,
    pidfd: Option<OwnedFd>,
}

impl Peer {
    pub(super) fn inspect(stream: &UnixStream) -> Option<Self> {
        let pid = peer_pid(stream)?;
        // SO_PEERPIDFD (Linux 6.5) pins the process that connected the socket,
        // even if its numeric PID has already been reused before accept().
        const SO_PEERPIDFD: libc::c_int = 77;
        let mut fd: libc::c_int = -1;
        let mut length = mem::size_of_val(&fd) as libc::socklen_t;
        let result = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                SO_PEERPIDFD,
                (&raw mut fd).cast(),
                &mut length,
            )
        };
        let pidfd = if result == 0 && fd >= 0 {
            Some(unsafe { OwnedFd::from_raw_fd(fd) })
        } else if io::Error::last_os_error().raw_os_error() == Some(libc::ENOPROTOOPT) {
            None
        } else {
            return None;
        };
        let peer = Self { pid, pidfd };
        peer.connected(stream).then_some(peer)
    }

    pub(super) fn connected(&self, stream: &UnixStream) -> bool {
        if let Some(pidfd) = &self.pidfd {
            let mut poll = libc::pollfd {
                fd: pidfd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            if unsafe { libc::poll(&mut poll, 1, 0) } != 0 {
                return false;
            }
        }
        // The wrapper sends no bytes. EOF means it abandoned the reservation,
        // including on kernels where peer pidfds are unavailable.
        let mut byte = 0u8;
        let size = unsafe {
            libc::recv(
                stream.as_raw_fd(),
                (&raw mut byte).cast(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        size < 0 && io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock
    }
}

fn bwrap_command(args: &[OsString], isolated: bool, permit: Option<(&Permit, bool)>) -> Command {
    let mut command = Command::new(BWRAP);
    command
        .env_remove(BROKER)
        .env_remove(GAME_TOKEN)
        .env_remove(SCOPE_TOKEN);
    if isolated {
        // The original FD and the bytes stored in it are untouched. Bubblewrap
        // consumes that argv first, then applies these final /dev/input mounts.
        command.args(&args[..2]).args(["--tmpfs", "/dev/input"]);
        if let Some((permit, joined)) = permit {
            command
                .arg("--dev-bind")
                .arg(&permit.node)
                .arg(&permit.node)
                .env(GAME_TOKEN, permit.id.to_string());
            if joined {
                command.env(SCOPE_TOKEN, permit.id.to_string());
            }
        }
        command.args(&args[2..]);
    } else {
        command.args(args);
    }
    command
}

fn client_bwrap(args: &[OsString], socket: &Path, token: &OsStr) -> Option<Command> {
    let directory = socket.parent().filter(|dir| dir.is_absolute())?;
    if socket.file_name()? != "games.sock"
        || !directory
            .file_name()?
            .as_bytes()
            .starts_with(b"wdeck-steam-")
    {
        return None;
    }
    let mut command = Command::new(BWRAP);
    command
        .env_remove(GAME_TOKEN)
        .env_remove(SCOPE_TOKEN)
        .args(&args[..2])
        .arg("--ro-bind")
        .arg(directory)
        .arg(directory)
        .args(["--setenv", BROKER])
        .arg(socket)
        .args(["--setenv", "PRESSURE_VESSEL_BWRAP"])
        .arg(directory.join("bwrap"))
        .args(["--setenv", STEAM_TOKEN])
        .arg(token)
        .args(["--unsetenv", GAME_TOKEN, "--unsetenv", SCOPE_TOKEN])
        .args(&args[2..]);
    Some(command)
}

pub fn game_bwrap() -> ! {
    let args: Vec<_> = std::env::args_os().skip(2).collect();
    let invocation = game_invocation(&args);
    let reply = invocation
        .filter(|fd| {
            let flags = unsafe { libc::fcntl(*fd, libc::F_GETFD) };
            flags >= 0 && flags & libc::FD_CLOEXEC == 0
        })
        .and_then(|_| Permit::request());
    if let Some(Reply::Bootstrap(socket)) = &reply {
        if let Some(mut command) =
            std::env::var_os(STEAM_TOKEN).and_then(|token| client_bwrap(&args, socket, &token))
        {
            let error = command.exec();
            eprintln!("wDeck could not execute the Steam client container: {error}");
            std::process::exit(126);
        }
    }
    let permit = match reply {
        Some(Reply::Game(permit)) if permit.node_matches() => Some(permit),
        _ => None,
    };
    let permit = permit.as_ref().and_then(|permit| {
        // A failed migration disables freezing. The verified node can still
        // be isolated by Bubblewrap independently of cgroup delegation.
        let joined = permit.join();
        permit.node_matches().then_some((permit, joined))
    });
    let error = bwrap_command(&args, invocation.is_some(), permit).exec();
    eprintln!("wDeck could not execute Bubblewrap: {error}");
    std::process::exit(126)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_container_preserves_the_broker_without_a_game_device_or_scope() {
        let args = [
            "--args",
            "23",
            "/runtime/pv-adverb",
            "--",
            "/steam/steamrt64/steam",
        ]
        .map(OsString::from);
        let socket = Path::new("/run/user/1000/wdeck-steam-case/games.sock");
        let command = client_bwrap(&args, socket, OsStr::new("session-token")).unwrap();
        let actual: Vec<_> = command.get_args().collect();
        assert_eq!(
            actual,
            [
                "--args",
                "23",
                "--ro-bind",
                "/run/user/1000/wdeck-steam-case",
                "/run/user/1000/wdeck-steam-case",
                "--setenv",
                BROKER,
                socket.to_str().unwrap(),
                "--setenv",
                "PRESSURE_VESSEL_BWRAP",
                "/run/user/1000/wdeck-steam-case/bwrap",
                "--setenv",
                STEAM_TOKEN,
                "session-token",
                "--unsetenv",
                GAME_TOKEN,
                "--unsetenv",
                SCOPE_TOKEN,
                "/runtime/pv-adverb",
                "--",
                "/steam/steamrt64/steam",
            ]
        );
        assert!(client_bwrap(
            &args,
            Path::new("/tmp/unrelated/games.sock"),
            OsStr::new("session-token")
        )
        .is_none());
    }

    #[test]
    fn only_the_serialized_game_invocation_masks_input() {
        for probe in [
            &["--version"][..],
            &["--ro-bind", "/", "/", "--", "/usr/bin/true"],
            &["--args", "23", "/host/not-pv-adverb"],
            &["--args", "2", "/host/pv-adverb"],
            &["--args", "23", "pv-adverb"],
        ] {
            assert_eq!(game_invocation(probe), None);
            let args: Vec<_> = probe.iter().map(OsString::from).collect();
            let command = bwrap_command(&args, false, None);
            assert_eq!(command.get_args().collect::<Vec<_>>(), args);
        }
        let original = [
            "--args",
            "23",
            "/runtime/pv-adverb",
            "--",
            "/runtime/proton",
        ];
        let args: Vec<_> = original.iter().map(OsString::from).collect();
        assert_eq!(game_invocation(&args), Some(23));
        let empty = bwrap_command(&args, true, None);
        assert_eq!(
            empty.get_args().collect::<Vec<_>>(),
            [
                "--args",
                "23",
                "--tmpfs",
                "/dev/input",
                "/runtime/pv-adverb",
                "--",
                "/runtime/proton"
            ]
        );
        let permit = Permit {
            id: Uuid::new_v4(),
            node: "/dev/input/event14".into(),
            device_identity: [0; 3],
            scope_procs: None,
        };
        let attached = bwrap_command(&args, true, Some((&permit, false)));
        assert_eq!(
            attached.get_args().collect::<Vec<_>>(),
            [
                "--args",
                "23",
                "--tmpfs",
                "/dev/input",
                "--dev-bind",
                "/dev/input/event14",
                "/dev/input/event14",
                "/runtime/pv-adverb",
                "--",
                "/runtime/proton"
            ]
        );
        assert!(attached.get_envs().any(|(key, value)| {
            key == GAME_TOKEN && value == Some(OsStr::new(&permit.id.to_string()))
        }));
        assert!(attached
            .get_envs()
            .any(|(key, value)| key == SCOPE_TOKEN && value.is_none()));
        assert!(bwrap_command(&args, true, Some((&permit, true)))
            .get_envs()
            .any(|(key, value)| {
                key == SCOPE_TOKEN && value == Some(OsStr::new(&permit.id.to_string()))
            }));
    }

    #[test]
    fn reply_rejects_a_non_event_node_or_unrelated_cgroup() {
        let id = Uuid::new_v4();
        let reply = |node, parent, scope: &str| {
            format!("{id}\n{node}\n1\n2\n3\n{parent}/{scope}/cgroup.procs\n")
        };
        let scope = format!("wdeck-{id}.scope");
        let permit = reply("/dev/input/event40", "/sys/fs/cgroup/unit", &scope);
        assert!(Permit::decode(permit.as_bytes()).is_some());
        assert!(
            Permit::decode(format!("{id}\n/dev/input/event40\n1\n2\n3\n\n").as_bytes())
                .is_some_and(|permit| permit.scope_procs.is_none())
        );
        for invalid in [
            reply("/dev/input/js0", "/sys/fs/cgroup/unit", &scope),
            reply("/dev/input/event0", "/sys/fs/cgroup/../other", &scope),
            reply("/dev/input/event0", "/sys/fs/cgroupother", &scope),
            reply(
                "/dev/input/event0",
                "/sys/fs/cgroup/unit",
                "unrelated.scope",
            ),
        ] {
            assert!(Permit::decode(invalid.as_bytes()).is_none());
        }
    }

    #[test]
    fn peer_dies_or_disconnects_before_a_reservation_is_sent() {
        if !crate::isolated_test() {
            return;
        }
        let (server, client) = UnixStream::pair().unwrap();
        let peer = Peer::inspect(&server).unwrap();
        assert_eq!(peer.pid, std::process::id());
        assert!(peer.connected(&server));
        drop(client);
        assert!(!peer.connected(&server));
    }
}
